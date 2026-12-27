//! Changes to the shared folder.
//!
//! A change goes to a hidden file. When the client saves it, that file takes the name of the
//! old one in one step. So the others see all of the change or nothing, also after a crash.
//! The old content stays in `.farfold/old` for some time.
//!
//! Two cases change a file in its place: a large file that a program changes in the middle
//! (a copy would take too long), and a file that stays open after the program saved it.
use crate::link::{Pool, pool};
use crate::proto::*;
use crate::server::{Answer, OWN, Share, attr, fault, version};
use crate::state::now;
use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, RenameFlags, Stat, Timespec, Timestamps, UTIME_OMIT};
use rustix::io::Errno;
use std::collections::{BTreeSet, HashMap};
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A larger file changes in its place.
const COPY_MAX: u64 = 16 << 20;
/// A change without a client ends after this time.
const AWAY: Duration = Duration::from_secs(600);
/// A program that saves often makes one old version in this time (seconds).
const OFTEN: u64 = 600;
const MAX_OPEN: usize = 4096;
const FILE: Mode = Mode::from_raw_mode(0o666);
const DIR: Mode = Mode::from_raw_mode(0o777);

/// Who asks. The name is in the names of double files.
#[derive(Clone, Default, PartialEq)]
pub struct Caller {
    pub key: [u8; 32],
    pub name: String,
}

/// The order of the locks: `Open::file`, `link::pool`, `names`, `open`, `Open::path`. Another order can stop
/// the share for ever.
#[derive(Default)]
pub struct Changes {
    open: Mutex<HashMap<Id, Arc<Open>>>,
    /// Answers for a client that asks again after its connection broke.
    done: Mutex<HashMap<Id, (Instant, Result<Response, Fault>)>>,
    /// One change of names at a time.
    names: Mutex<HashMap<String, Last>>,
    /// Something is not on the disk yet.
    dirty: AtomicBool,
}

/// The last save of a path.
pub struct Last {
    key: [u8; 32],
    same: Same,
    kept: u64,
}

/// The identity of the content. `ctime` is not in it: a move changes that.
#[derive(Clone, Copy, PartialEq)]
struct Same(u64, i64, i64, i64);
fn same(s: &Stat) -> Same {
    Same(s.st_ino as u64, s.st_size as i64, s.st_mtime as i64, s.st_mtime_nsec as i64)
}

struct Open {
    owner: Caller,
    /// It follows the file when someone moves it.
    path: Mutex<String>,
    /// The owner deleted the file while it was open.
    gone: AtomicBool,
    seen: Mutex<Instant>,
    file: Mutex<Content>,
}

enum State {
    /// No change yet.
    Clean,
    /// `fd` is a hidden file.
    Hidden,
    /// `fd` is the file itself.
    Direct,
}

struct Content {
    state: State,
    fd: Option<OwnedFd>,
    /// The file on which the change is based.
    base: Same,
    /// The client made the file. Nobody else has seen content in it.
    new: bool,
    /// The client made the change while it was away.
    brought: bool,
    /// There is a change that `save` did not see yet.
    dirty: bool,
    mtime: Option<i64>,
    /// The numbers of the writes that are done: all below `low`, and those in `high`.
    low: u64,
    high: BTreeSet<u64>,
}

impl Content {
    /// False if this write was done before.
    fn first_time(&mut self, seq: u64) -> bool {
        if seq < self.low || !self.high.insert(seq) {
            return false;
        }
        while self.high.remove(&self.low) {
            self.low += 1;
        }
        true
    }
}

fn hex(id: &Id) -> String {
    data_encoding::HEXLOWER.encode(id)
}

pub fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

fn is_file(s: &Stat) -> bool {
    FileType::from_raw_mode(s.st_mode) == FileType::RegularFile
}

pub fn write_all(fd: &OwnedFd, mut data: &[u8], mut at: u64) -> Answer<()> {
    while !data.is_empty() {
        match rustix::io::pwrite(fd, data, at) {
            Ok(0) => return Err(Fault::Full),
            Ok(n) => {
                data = &data[n..];
                at += n as u64;
            }
            Err(Errno::INTR) => {}
            Err(e) => return Err(fault(e)),
        }
    }
    Ok(())
}

pub fn read_all(fd: &OwnedFd, at: u64, len: usize) -> Answer<Vec<u8>> {
    let mut buf = vec![0; len];
    let mut done = 0;
    while done < len {
        match rustix::io::pread(fd, &mut buf[done..], at + done as u64) {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(Errno::INTR) => {}
            Err(e) => return Err(fault(e)),
        }
    }
    buf.truncate(done);
    Ok(buf)
}

fn copy(from: &OwnedFd, to: &OwnedFd) -> Answer<()> {
    let mut at = 0;
    loop {
        let d = read_all(from, at, 1 << 20)?;
        if d.is_empty() {
            return Ok(());
        }
        write_all(to, &d, at)?;
        at += d.len() as u64;
    }
}

fn times(mtime: i64) -> Timestamps {
    Timestamps {
        last_access: Timespec { tv_sec: 0, tv_nsec: UTIME_OMIT },
        last_modification: Timespec {
            tv_sec: mtime.div_euclid(1_000_000_000),
            tv_nsec: mtime.rem_euclid(1_000_000_000) as _,
        },
    }
}

/// A move that never replaces. Not all disks have that, for example ZeroFS.
pub fn place(from: &impl AsFd, a: &str, to: &impl AsFd, b: &str, dir: bool) -> rustix::io::Result<()> {
    match rustix::fs::renameat_with(from, a, to, b, RenameFlags::NOREPLACE) {
        Err(Errno::INVAL | Errno::NOSYS | Errno::OPNOTSUPP) => {}
        r => return r,
    }
    if !dir {
        // A link fails if the name exists.
        match rustix::fs::linkat(from, a, to, b, AtFlags::empty()) {
            Ok(()) => return rustix::fs::unlinkat(from, a, AtFlags::empty()),
            // The file belongs to another user, or the disk has no links. Look first, then move.
            Err(Errno::PERM | Errno::OPNOTSUPP | Errno::MLINK) => {}
            Err(e) => return Err(e),
        }
    }
    match rustix::fs::statat(to, b, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(_) => Err(Errno::EXIST),
        Err(Errno::NOENT) => rustix::fs::renameat(from, a, to, b),
        Err(e) => Err(e),
    }
}

/// The lock of the names of a share. See the order of the locks at `Changes`.
pub fn name_locks(s: &Share) -> Names<'_> {
    s.changes.names.lock().unwrap()
}
pub type Names<'a> = std::sync::MutexGuard<'a, HashMap<String, Last>>;

/// The small picture of a file goes to another share too, or moves there.
pub fn copy_small(from: &OwnedFd, to: &OwnedFd, s: &Stat, take: bool) {
    let k = crate::small::key(s);
    let _ = if take { rustix::fs::renameat(from, &k, to, &k) } else { rustix::fs::linkat(from, &k, to, &k, AtFlags::empty()) };
}

impl Share {
    /// The locks for a change of names. If one of the paths has more places, also the lock for those.
    fn hold(&self, linked: impl Fn() -> bool) -> (Option<Pool>, Names<'_>) {
        loop {
            let p = linked().then(pool);
            let names = self.changes.names.lock().unwrap();
            // It can have got one more place just now.
            if p.is_some() || !linked() {
                return (p, names);
            }
        }
    }

    /// Somebody changes this file, or something in this folder.
    pub fn is_open(&self, path: &str) -> bool {
        self.changes.open.lock().unwrap().values().any(|o| !o.gone.load(Ordering::Relaxed) && moved(&o.path.lock().unwrap(), path, "").is_some())
    }

    /// The folder of a path, and the last name.
    pub fn parent<'a>(&self, path: &'a str) -> Answer<(OwnedFd, &'a str)> {
        if path.is_empty() || !good_path(path) || path.split('/').next() == Some(OWN) {
            return Err(Fault::AccessDenied);
        }
        let (dir, name) = split(path);
        Ok((self.open(dir, OFlags::RDONLY | OFlags::DIRECTORY)?, name))
    }

    /// One of our own folders: `new` or `old`.
    pub fn own(&self, name: &str) -> Answer<OwnedFd> {
        let root = self.root();
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let private = Mode::from_raw_mode(0o700);
        let make = |at: &OwnedFd, n: &str| {
            match rustix::fs::mkdirat(at, n, private) {
                Ok(()) | Err(Errno::EXIST) => {}
                Err(e) => return Err(fault(e)),
            }
            rustix::fs::openat(at, n, flags, Mode::empty()).map_err(fault)
        };
        make(&make(&root, OWN)?, name)
    }

    fn get(&self, who: &Caller, id: Id) -> Answer<Arc<Open>> {
        let o = self.changes.open.lock().unwrap().get(&id).cloned().ok_or(Fault::Lost)?;
        if o.owner.key != who.key {
            return Err(Fault::Lost);
        }
        *o.seen.lock().unwrap() = Instant::now();
        Ok(o)
    }

    pub fn change(&self, who: &Caller, q: Request, data: &[u8]) -> Answer<Response> {
        self.changes.dirty.store(true, Ordering::Relaxed);
        match q {
            Request::Begin { id, path, new, exec } => self.begin(who, id, path, new, exec),
            Request::Purge { ids, all } => self.purge(&ids, all).map(|_| Response::Done),
            Request::Restore { id } => self.put_back(&id).map(|path| Response::Restored { path }),
            Request::Bring { id, path, base, exec, mine } => self.bring(who, id, &path, base, exec, &mine),
            Request::Write { id, seq, offset, .. } => {
                if offset.checked_add(data.len() as u64).is_none_or(|e| e > i64::MAX as u64) {
                    return Err(Fault::Full);
                }
                let o = self.get(who, id)?;
                let mut c = o.file.lock().unwrap();
                self.prepare(&o, &mut c, id, false)?;
                if c.first_time(seq) {
                    c.dirty = true;
                    let fd = c.fd.as_ref().unwrap();
                    let mut r = write_all(fd, data, offset);
                    if r == Err(Fault::Full) && self.make_room(&self.changes.names.lock().unwrap())? {
                        r = write_all(fd, data, offset);
                    }
                    r?;
                }
                Ok(Response::Done)
            }
            Request::Resize { id, seq, size } => {
                let o = self.get(who, id)?;
                let mut c = o.file.lock().unwrap();
                self.prepare(&o, &mut c, id, size == 0)?;
                if c.first_time(seq) {
                    c.dirty = true;
                    rustix::fs::ftruncate(c.fd.as_ref().unwrap(), size).map_err(fault)?;
                }
                Ok(Response::Done)
            }
            Request::Time { id, mtime } => {
                let o = self.get(who, id)?;
                o.file.lock().unwrap().mtime = Some(mtime);
                Ok(Response::Done)
            }
            Request::Save { id, disk } => {
                let o = self.get(who, id)?;
                let mut c = o.file.lock().unwrap();
                self.save(&o, &mut c, id, disk)
            }
            Request::Alive { id } => self.get(who, id).map(|_| Response::Done),
            Request::End { id, keep } => self.once(who, id, || {
                let o = self.get(who, id)?;
                let mut c = o.file.lock().unwrap();
                let r = if keep && !o.gone.load(Ordering::Relaxed) {
                    self.save(&o, &mut c, id, false)
                } else {
                    Err(Fault::Lost)
                };
                if r.is_err() {
                    self.throw_away(&o, &mut c, id);
                }
                self.changes.open.lock().unwrap().remove(&id);
                if keep && o.gone.load(Ordering::Relaxed) { Ok(Response::Done) } else if keep { r } else { Ok(Response::Done) }
            }),
            Request::MakeDir { op, path } => self.once(who, op, || {
                let _names = self.changes.names.lock().unwrap();
                let path = self.real(&path)?;
                let (dir, name) = self.parent(&path)?;
                self.in_dir(split(&path).0, &dir, Some(name), None, || rustix::fs::mkdirat(&dir, name, DIR).map_err(fault))?;
                self.stat(&path).map(Response::Attr)
            }),
            Request::Rename { op, from, to, replace } => self.once(who, op, || self.rename(who, &from, &to, replace)),
            Request::Remove { op, path, dir, version, mine } => self.once(who, op, || self.remove(who, &path, dir, version, &mine)),
            Request::Set { path, mtime, exec } => {
                let fd = self.open(&path, OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW)?;
                let s = rustix::fs::fstat(&fd).map_err(fault)?;
                attr(&s).ok_or(Fault::AccessDenied)?;
                if let Some(x) = exec
                    && is_file(&s)
                {
                    rustix::fs::fchmod(&fd, with_exec(s.st_mode, x)).map_err(fault)?;
                }
                if let Some(t) = mtime {
                    rustix::fs::futimens(&fd, &times(t)).map_err(fault)?;
                }
                if let Some(g) = self.real(&path).ok().and_then(|p| self.group(&p)) {
                    self.tell_places(&g);
                }
                Ok(Response::Changed { attr: self.stat(&path)?, was: version(&s) })
            }
            _ => Err(Fault::BadRequest),
        }
    }

    /// Does it one time, also when the client asks again.
    pub fn once(&self, who: &Caller, op: Id, f: impl FnOnce() -> Answer<Response>) -> Answer<Response> {
        // Not `op` alone: another computer must not get the answer.
        let mut key = blake3::Hasher::new_keyed(&who.key);
        key.update(&op);
        let key: Id = key.finalize().as_bytes()[..16].try_into().unwrap();
        if let Some((_, r)) = self.changes.done.lock().unwrap().get(&key) {
            return r.clone();
        }
        let r = f();
        self.changes.done.lock().unwrap().insert(key, (Instant::now(), r.clone()));
        r
    }

    fn begin(&self, who: &Caller, id: Id, path: String, new: bool, exec: bool) -> Answer<Response> {
        // Only one computer at a time makes a name. If not, `a` and `A` could both be new.
        let _names = self.changes.names.lock().unwrap();
        let open = self.changes.open.lock().unwrap();
        if let Some(o) = open.get(&id) {
            // The first answer got lost.
            if o.owner.key != who.key {
                return Err(Fault::BadRequest);
            }
            let path = o.path.lock().unwrap().clone();
            return self.stat(&path).map(Response::Attr);
        }
        if open.len() >= MAX_OPEN {
            return Err(Fault::Io("too many open changes".into()));
        }
        // Writes to other files go on while the disk works.
        drop(open);
        let path = self.real(&path)?;
        let (dir, name) = self.parent(&path)?;
        if new {
            let f = OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let fd = self.in_dir(split(&path).0, &dir, Some(name), None, || rustix::fs::openat(&dir, name, f, FILE).map_err(fault))?;
            if exec {
                let s = rustix::fs::fstat(&fd).map_err(fault)?;
                rustix::fs::fchmod(&fd, with_exec(s.st_mode, true)).map_err(fault)?;
            }
        }
        let s = rustix::fs::statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW).map_err(fault)?;
        let a = attr(&s).ok_or(Fault::AccessDenied)?;
        if a.kind == Kind::Dir {
            return Err(Fault::IsADirectory);
        }
        let content = Content {
            state: State::Clean,
            fd: None,
            base: same(&s),
            new,
            brought: false,
            dirty: false,
            mtime: None,
            low: 0,
            high: BTreeSet::new(),
        };
        let o = Open {
            owner: who.clone(),
            path: Mutex::new(path.clone()),
            gone: AtomicBool::new(false),
            seen: Mutex::new(Instant::now()),
            file: Mutex::new(content),
        };
        self.changes.open.lock().unwrap().insert(id, Arc::new(o));
        Ok(Response::Attr(a))
    }

    /// The start of a change that the client made while it was away. All bytes follow.
    fn bring(&self, who: &Caller, id: Id, path: &str, base: Option<FileVersion>, exec: bool, mine: &[(u64, i64)]) -> Answer<Response> {
        let _names = self.changes.names.lock().unwrap();
        {
            let open = self.changes.open.lock().unwrap();
            if let Some(o) = open.get(&id) {
                return if o.owner.key == who.key { Ok(Response::Done) } else { Err(Fault::BadRequest) };
            }
            if open.len() >= MAX_OPEN {
                return Err(Fault::Io("too many open changes".into()));
            }
        }
        let path = self.real(path)?;
        let (dir, name) = self.parent(&path)?;
        let old = match rustix::fs::statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(s) => Some(s),
            Err(Errno::NOENT) => None,
            Err(e) => return Err(fault(e)),
        };
        if let Some(s) = &old
            && s.st_size != 0
            && !self.knows(who, s, base, mine)
        {
            log!("{}: {path} is not the file that {} knows: it has {:?}, and that computer knows {mine:?}", self.name, who.name, attr(s).map(|a| (a.size, a.mtime)));
        }
        let new = self.own("new")?;
        // What is left of a try before the server started again.
        let _ = rustix::fs::unlinkat(&new, hex(&id), AtFlags::empty());
        let f = OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let fd = rustix::fs::openat(&new, hex(&id), f, FILE).map_err(fault)?;
        let mode = old.filter(is_file).map_or(rustix::fs::fstat(&fd).map_err(fault)?.st_mode, |s| s.st_mode);
        rustix::fs::fchmod(&fd, with_exec(mode, exec)).map_err(fault)?;
        // No file has this one.
        let never = Same(u64::MAX, -1, -1, -1);
        let content = Content {
            state: State::Hidden,
            fd: Some(fd),
            // An empty file has nothing to lose.
            base: old.filter(|s| s.st_size == 0 || self.knows(who, s, base, mine)).map_or(never, |s| same(&s)),
            new: false,
            brought: true,
            dirty: true,
            mtime: None,
            low: 0,
            high: BTreeSet::new(),
        };
        let o = Open {
            owner: who.clone(),
            path: Mutex::new(path),
            gone: AtomicBool::new(false),
            seen: Mutex::new(Instant::now()),
            file: Mutex::new(content),
        };
        self.changes.open.lock().unwrap().insert(id, Arc::new(o));
        Ok(Response::Done)
    }

    /// This computer writes into the file itself. If the server stops now, the time of the file says
    /// nothing, and this computer must not find "another" change when it comes back. So it is on the disk.
    fn mark(&self, who: &Caller, s: &Stat) {
        let r = (|| {
            let at = self.own("open")?;
            let f = OFlags::WRONLY | OFlags::CREATE | OFlags::TRUNC | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let fd = rustix::fs::openat(&at, s.st_ino.to_string(), f, FILE).map_err(fault)?;
            rustix::io::write(&fd, &who.key).map_err(fault)
        })();
        // Without it, the worst is a second copy of the file.
        if let Err(e) = r {
            log!("{}: cannot remember who writes: {e}", self.name);
        }
    }
    fn unmark(&self, s: &Stat) {
        if let Ok(at) = self.own("open") {
            let _ = rustix::fs::unlinkat(&at, s.st_ino.to_string(), AtFlags::empty());
        }
    }
    /// True if `who` was the last one that wrote into it, and it was not finished.
    fn is_marked(&self, who: &Caller, s: &Stat) -> bool {
        let read = || {
            let fd = rustix::fs::openat(&self.own("open").ok()?, s.st_ino.to_string(), OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty()).ok()?;
            read_all(&fd, 0, 32).ok()
        };
        is_file(s) && read().is_some_and(|k| k == who.key)
    }
    /// The file is what this computer thinks, or one of its own saves without an answer.
    fn knows(&self, who: &Caller, s: &Stat, base: Option<FileVersion>, mine: &[(u64, i64)]) -> bool {
        base == Some(version(s)) || attr(s).is_some_and(|a| mine.contains(&(a.size, a.mtime))) || self.is_marked(who, s)
    }

    /// Makes `fd` ready for a write.
    fn prepare(&self, o: &Open, c: &mut Content, id: Id, empty: bool) -> Answer<()> {
        if let Some(fd) = &c.fd {
            if matches!(c.state, State::Direct) && !c.dirty {
                self.mark(&o.owner, &rustix::fs::fstat(fd).map_err(fault)?);
            }
            return Ok(());
        }
        let path = o.path.lock().unwrap().clone();
        let (dir, name) = self.parent(&path)?;
        let flags = OFlags::RDWR | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let old = rustix::fs::openat(&dir, name, flags, Mode::empty()).map_err(fault)?;
        let s = rustix::fs::fstat(&old).map_err(fault)?;
        if !is_file(&s) {
            return Err(Fault::AccessDenied);
        }
        // From here, the change is based on this content.
        if !empty {
            if !c.new && same(&s) != c.base {
                return Err(Fault::Stale);
            }
            if s.st_size as u64 > COPY_MAX {
                self.mark(&o.owner, &s);
                c.fd = Some(old);
                c.state = State::Direct;
                return Ok(());
            }
        }
        let f = OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let new = self.own("new")?;
        let fd = rustix::fs::openat(&new, hex(&id), f, FILE).map_err(fault)?;
        let ready = (|| {
            rustix::fs::fchmod(&fd, Mode::from_raw_mode(s.st_mode & 0o777)).map_err(fault)?;
            if empty { Ok(()) } else { copy(&old, &fd) }
        })();
        if let Err(e) = ready {
            let _ = rustix::fs::unlinkat(&new, hex(&id), AtFlags::empty());
            return Err(e);
        }
        c.fd = Some(fd);
        c.state = State::Hidden;
        Ok(())
    }

    pub fn read_open(&self, who: &Caller, id: Id, offset: u64, len: u32) -> Answer<Vec<u8>> {
        if len > MAX_READ {
            return Err(Fault::BadRequest);
        }
        let o = self.get(who, id)?;
        let c = o.file.lock().unwrap();
        if let Some(fd) = &c.fd {
            return read_all(fd, offset, len as usize);
        }
        let path = o.path.lock().unwrap().clone();
        let fd = self.open(&path, OFlags::RDONLY | OFlags::NONBLOCK)?;
        read_all(&fd, offset, len as usize)
    }

    fn save(&self, o: &Open, c: &mut Content, id: Id, disk: bool) -> Answer<Response> {
        let mut other = None;
        if let Some(fd) = &c.fd {
            if let Some(t) = c.mtime.take() {
                rustix::fs::futimens(fd, &times(t)).map_err(fault)?;
                c.dirty = true;
            }
            if disk {
                rustix::fs::fsync(fd).map_err(fault)?;
            }
            if c.dirty && !o.gone.load(Ordering::Relaxed) {
                match c.state {
                    State::Hidden => other = self.publish(o, c, &hex(&id))?,
                    State::Direct => {
                        other = self.check_direct(o, c, id)?;
                        self.unmark(&rustix::fs::fstat(c.fd.as_ref().unwrap()).map_err(fault)?);
                        let g = self.group(&o.path.lock().unwrap());
                        g.iter().for_each(|g| self.tell_places(g));
                    }
                    State::Clean => {}
                }
                c.state = State::Direct;
                c.dirty = false;
                #[cfg(target_os = "linux")]
                crate::small::saved(self, &o.path.lock().unwrap(), &rustix::fs::fstat(c.fd.as_ref().unwrap()).map_err(fault)?);
            }
            if disk {
                let path = o.path.lock().unwrap().clone();
                let (dir, _) = self.parent(&path)?;
                rustix::fs::fsync(&dir).map_err(fault)?;
            }
            let s = rustix::fs::fstat(c.fd.as_ref().unwrap()).map_err(fault)?;
            c.base = same(&s);
            c.new = false;
            return Ok(Response::Saved { attr: attr(&s).ok_or(Fault::AccessDenied)?, other });
        }
        // An empty new file, or no change.
        let path = o.path.lock().unwrap().clone();
        if let Some(t) = c.mtime.take() {
            let fd = self.open(&path, OFlags::RDONLY | OFlags::NONBLOCK)?;
            rustix::fs::futimens(&fd, &times(t)).map_err(fault)?;
        }
        Ok(Response::Saved { attr: self.stat(&path)?, other })
    }

    /// The hidden file takes the name of the old one.
    fn publish(&self, o: &Open, c: &mut Content, hidden: &str) -> Answer<Option<String>> {
        let (places, mut names) = self.hold(|| self.is_linked(&o.path.lock().unwrap().clone()));
        let path = o.path.lock().unwrap().clone();
        let (dir, name) = self.parent(&path)?;
        let group = self.group(&path);
        let new = self.own("new")?;
        let current = match rustix::fs::statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(s) => Some(s),
            Err(Errno::NOENT) => None,
            Err(e) => return Err(fault(e)),
        };
        let mut other = None;
        match current {
            Some(s) if is_file(&s) && same(&s) == c.base => {
                if !c.new {
                    self.keep(&mut names, &dir, &path, &s, &o.owner, "changed", false)?;
                }
                if let Some(g) = &group {
                    self.plan_spread(g, &path, s.st_ino)?;
                }
                self.in_dir(split(&path).0, &dir, None, None, || rustix::fs::renameat(&new, hidden, &dir, name).map_err(fault))?;
                self.unmark(&s);
            }
            // Another computer deleted it. The change is newer, so the file comes back.
            None => self.in_dir(split(&path).0, &dir, Some(name), None, || place(&new, hidden, &dir, name, false).map_err(fault))?,
            // The answer to this change got lost before.
            Some(s) if c.brought && is_file(&s) && {
                let m = rustix::fs::fstat(c.fd.as_ref().unwrap()).map_err(fault)?;
                (m.st_size, m.st_mtime, m.st_mtime_nsec) == (s.st_size, s.st_mtime, s.st_mtime_nsec)
            } => {
                let flags = OFlags::RDWR | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
                c.fd = Some(rustix::fs::openat(&dir, name, flags, Mode::empty()).map_err(fault)?);
                let _ = rustix::fs::unlinkat(&new, hidden, AtFlags::empty());
            }
            // Another computer changed it. Both stay.
            Some(_) => {
                let n = self.beside(&new, hidden, &dir, name, &o.owner)?;
                log!("{}: {path} changed on two computers. The second one is {n}", self.name);
                let full = join(split(&path).0, &n);
                *o.path.lock().unwrap() = full.clone();
                other = Some(full);
            }
        }
        let s = rustix::fs::fstat(c.fd.as_ref().unwrap()).map_err(fault)?;
        let now_at = other.clone().unwrap_or(path);
        let kept = names.get(&now_at).map_or(0, |l| l.kept);
        names.insert(now_at, Last { key: o.owner.key, same: same(&s), kept });
        drop(names);
        if let (Some(p), Some(g), None) = (&places, &group, &other) {
            self.spread(p, g);
        }
        Ok(other)
    }

    /// After a change in place: did another file take the name in the meantime?
    fn check_direct(&self, o: &Open, c: &mut Content, id: Id) -> Answer<Option<String>> {
        let mut names = self.changes.names.lock().unwrap();
        let path = o.path.lock().unwrap().clone();
        let (dir, name) = self.parent(&path)?;
        let mine = rustix::fs::fstat(c.fd.as_ref().unwrap()).map_err(fault)?;
        match rustix::fs::statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(s) if s.st_ino == mine.st_ino => {
                let kept = names.get(&path).map_or(0, |l| l.kept);
                names.insert(path, Last { key: o.owner.key, same: same(&mine), kept });
                return Ok(None);
            }
            Ok(_) | Err(Errno::NOENT) => {}
            Err(e) => return Err(fault(e)),
        }
        // Our bytes are in a file without a name now. Give it one.
        let new = self.own("new")?;
        let f = OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let fd = rustix::fs::openat(&new, hex(&id), f, FILE).map_err(fault)?;
        copy(c.fd.as_ref().unwrap(), &fd)?;
        rustix::fs::futimens(&fd, &times(attr(&mine).map_or(0, |a| a.mtime))).map_err(fault)?;
        let n = self.beside(&new, &hex(&id), &dir, name, &o.owner)?;
        log!("{}: {path} changed on two computers. The second one is {n}", self.name);
        let full = join(split(&path).0, &n);
        *o.path.lock().unwrap() = full.clone();
        c.fd = Some(fd);
        Ok(Some(full))
    }

    /// Puts the file next to `name`, with a name that says where it came from.
    fn beside(&self, from: &OwnedFd, hidden: &str, dir: &OwnedFd, name: &str, who: &Caller) -> Answer<String> {
        let (stem, end) = match name.rfind('.') {
            Some(i) if i > 0 && name.len() - i <= 16 => name.split_at(i),
            _ => (name, ""),
        };
        let who = if who.name.is_empty() { "computer" } else { &who.name };
        for n in 1..1000 {
            let more = if n == 1 { String::new() } else { format!(" {n}") };
            let tag = format!(" (from {who}, {}{more}){end}", day(now()));
            let mut cut = stem.len().min(255 - tag.len());
            while !stem.is_char_boundary(cut) {
                cut -= 1;
            }
            let name = format!("{}{tag}", &stem[..cut]);
            match place(from, hidden, dir, &name, false) {
                Ok(()) => return Ok(name),
                Err(Errno::EXIST) => {}
                Err(e) => return Err(fault(e)),
            }
        }
        Err(Fault::Exists)
    }

    /// Keeps the content that a change replaces. `take`: the name goes away too. Gives the id of the old version.
    fn keep(&self, names: &mut HashMap<String, Last>, dir: &OwnedFd, path: &str, s: &Stat, who: &Caller, why: &str, take: bool) -> Answer<Option<String>> {
        let name = split(path).1;
        // This computer wrote it a short time ago. A version from before is there already.
        let own = names.get(path).is_some_and(|l| l.key == who.key && l.same == same(s) && now().saturating_sub(l.kept) < OFTEN);
        // Programs make and delete files for a moment, for example locks.
        let short = why == "deleted" && now().saturating_sub(s.st_mtime.max(0) as u64) < 60 && names.get(path).is_some_and(|l| l.key == who.key && l.same == same(s));
        if s.st_size == 0 || own || short {
            if take {
                rustix::fs::unlinkat(dir, name, AtFlags::empty()).map_err(fault)?;
                self.drop_small(s);
            }
            return Ok(None);
        }
        let old = self.own("old")?;
        let mut r = [0; 4];
        let _ = getrandom::fill(&mut r);
        let e = Old {
            id: format!("{}-{}", now(), data_encoding::HEXLOWER.encode(&r)),
            time: now(),
            path: path.into(),
            size: s.st_size as u64,
            why: why.into(),
            by: who.name.clone(),
        };
        // The line comes first. A line without a file does no harm, but nobody finds a file without a line.
        let mut noted = self.note(&old, &e);
        if noted == Err(Fault::Full) && self.make_room(names)? {
            noted = self.note(&old, &e);
        }
        if noted == Err(Fault::Full) && take {
            // The person makes space on a full disk.
            return rustix::fs::unlinkat(dir, name, AtFlags::empty()).map(|_| None).map_err(fault);
        }
        noted?;
        if take {
            place(dir, name, &old, &e.id, false).map_err(fault)?;
        } else {
            match rustix::fs::linkat(dir, name, &old, &e.id, AtFlags::empty()) {
                Ok(()) => {}
                // A disk without links. For a moment, the name does not exist.
                Err(Errno::PERM | Errno::OPNOTSUPP | Errno::MLINK) => rustix::fs::renameat(dir, name, &old, &e.id).map_err(fault)?,
                Err(e) => return Err(fault(e)),
            }
        }
        if let Some(l) = names.get_mut(path) {
            l.kept = now();
        } else {
            names.insert(path.into(), Last { key: who.key, same: same(s), kept: now() });
        }
        Ok(Some(e.id))
    }

    fn note(&self, old: &OwnedFd, e: &Old) -> Answer<()> {
        let f = OFlags::WRONLY | OFlags::CREATE | OFlags::APPEND | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let fd = rustix::fs::openat(old, "list", f, Mode::from_raw_mode(0o600)).map_err(fault)?;
        let mut line = serde_json::to_vec(e).expect("it is only text and numbers");
        line.push(b'\n');
        let end = rustix::fs::fstat(&fd).map_err(fault)?.st_size as u64;
        let mut f = File::from(fd);
        f.write_all(&line).map_err(|e| {
            // Half a line would also break the next one.
            let _ = f.set_len(end);
            e.raw_os_error().map_or_else(|| Fault::Io(e.to_string()), |n| fault(Errno::from_raw_os_error(n)))
        })
    }

    /// On a full disk, old versions go away before their time, the oldest first.
    /// True if there is more space now.
    fn make_room(&self, _names: &HashMap<String, Last>) -> Answer<bool> {
        let s = rustix::fs::fstatvfs(&*self.root()).map_err(fault)?;
        let (total, free) = (s.f_blocks.saturating_mul(s.f_frsize), s.f_bavail.saturating_mul(s.f_frsize));
        // Some disks do not tell their size.
        let want = (total / 50).clamp(4 << 20, 2 << 30);
        if total == 0 || free >= want {
            return Ok(false);
        }
        let n = self.free_old(want - free)?;
        if n > 0 {
            log!("{}: the disk is full. {n} old versions are gone", self.name);
        }
        Ok(n > 0)
    }

    /// Deletes the oldest versions until `need` bytes are free.
    pub fn free_old(&self, need: u64) -> Answer<usize> {
        let mut sum = 0;
        self.drop_old(|o| {
            let go = sum < need;
            sum += if go { o.size } else { 0 };
            go
        })
    }

    /// The change does not become the file. But its bytes can be the only copy, so they stay.
    fn throw_away(&self, o: &Open, c: &mut Content, id: Id) {
        let path = o.path.lock().unwrap().clone();
        let gone = o.gone.load(Ordering::Relaxed);
        if let (State::Hidden, Some(fd)) = (&c.state, &c.fd) {
            let r = (|| -> Answer<()> {
                let new = self.own("new")?;
                let size = rustix::fs::fstat(fd).map_err(fault)?.st_size as u64;
                if gone || size == 0 {
                    return rustix::fs::unlinkat(&new, hex(&id), AtFlags::empty()).map_err(fault);
                }
                let _names = self.changes.names.lock().unwrap();
                let old = self.own("old")?;
                let e = Old { id: format!("{}-{}", now(), &hex(&id)[..8]), time: now(), path: path.clone(), size, why: "unfinished".into(), by: o.owner.name.clone() };
                if self.note(&old, &e) == Err(Fault::Full) {
                    // The program knows that the save failed. The part of it would only fill the disk.
                    return rustix::fs::unlinkat(&new, hex(&id), AtFlags::empty()).map_err(fault);
                }
                rustix::fs::renameat(&new, hex(&id), &old, &e.id).map_err(fault)?;
                log!("{}: the change of {path} did not finish. It is in the list of old versions", self.name);
                Ok(())
            })();
            if let Err(e) = r {
                log!("{}: cannot keep the change of {path}: {e}", self.name);
            }
        }
        // The empty file that marked the name.
        if c.new && !gone && c.dirty {
            let _names = self.changes.names.lock().unwrap();
            if let Ok((dir, name)) = self.parent(&path)
                && rustix::fs::statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW).is_ok_and(|s| same(&s) == c.base)
            {
                let _ = rustix::fs::unlinkat(&dir, name, AtFlags::empty());
            }
        }
        c.fd = None;
    }

    pub fn rename(&self, who: &Caller, from: &str, to: &str, replace: bool) -> Answer<Response> {
        let (places, mut names) = self.hold(|| self.is_linked(from) || self.is_linked(to));
        let from = &self.real(from)?;
        let have = self.real(to)?;
        // The same file: only the upper and lower case changes. The folder can have other case too.
        let to = &if have == *from { join(split(&have).0, split(to).1) } else { have };
        let (fd, fname) = self.parent(from)?;
        let (td, tname) = self.parent(to)?;
        let s = rustix::fs::statat(&fd, fname, AtFlags::SYMLINK_NOFOLLOW).map_err(fault)?;
        let a = attr(&s).ok_or(Fault::AccessDenied)?;
        if from == to {
            return Ok(Response::Done);
        }
        if to.starts_with(&format!("{from}/")) {
            return Err(Fault::BadRequest);
        }
        let target = match rustix::fs::statat(&td, tname, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(t) => Some(t),
            Err(Errno::NOENT) => None,
            Err(e) => return Err(fault(e)),
        };
        let move_it = |new: bool| -> Answer<()> {
            let go = || {
                if new {
                    place(&fd, fname, &td, tname, a.kind == Kind::Dir).map_err(fault)
                } else {
                    rustix::fs::renameat(&fd, fname, &td, tname).map_err(fault)
                }
            };
            let (a, b) = (split(from).0, split(to).0);
            if a == b {
                self.in_dir(a, &fd, Some(tname), Some(fname), go)
            } else {
                self.in_dir(a, &fd, None, Some(fname), || self.in_dir(b, &td, Some(tname), None, go))
            }
        };
        // The places of what moves. First all names are in the book, and the old ones go at the end.
        let links = self.links_in(from);
        let group = if a.kind == Kind::File && links.is_empty() { self.group(to).filter(|_| target.is_some()) } else { None };
        self.add_links(links.iter().map(|(p, g)| (moved(p, from, to).unwrap(), g.clone())).collect())?;
        match target {
            // Two places of one file. The system would do nothing, and both would stay.
            Some(t) if replace && a.kind == Kind::File && t.st_ino == s.st_ino => {
                self.in_dir(split(from).0, &fd, None, Some(fname), || rustix::fs::unlinkat(&fd, fname, AtFlags::empty()).map_err(fault))?;
            }
            Some(t) if replace => {
                attr(&t).ok_or(Fault::AccessDenied)?;
                if is_file(&t) && a.kind == Kind::File && t.st_ino != s.st_ino {
                    self.keep(&mut names, &td, to, &t, who, "changed", false)?;
                }
                if let Some(g) = &group {
                    self.plan_spread(g, to, t.st_ino)?;
                }
                move_it(false)?;
                for o in self.changes.open.lock().unwrap().values() {
                    if *o.path.lock().unwrap() == *to && o.owner.key == who.key {
                        o.gone.store(true, Ordering::Relaxed);
                    }
                }
            }
            Some(_) => return Err(Fault::Exists),
            None => move_it(true)?,
        }
        for o in self.changes.open.lock().unwrap().values() {
            if o.gone.load(Ordering::Relaxed) {
                continue;
            }
            let mut p = o.path.lock().unwrap();
            if let Some(new) = moved(&p, from, to) {
                *p = new;
            }
        }
        // The saved content goes with the name. The old versions of the target are still new.
        let kept = names.get(to).map_or(0, |l| l.kept);
        let all: Vec<_> = names.keys().filter(|k| moved(k, from, to).is_some()).cloned().collect();
        for k in all {
            let l = names.remove(&k).unwrap();
            names.insert(moved(&k, from, to).unwrap(), l);
        }
        if a.kind == Kind::File && kept > 0 {
            let l = names.entry(to.clone()).or_insert(Last { key: who.key, same: same(&s), kept });
            l.kept = l.kept.max(kept);
        }
        self.drop_links(&links);
        if a.kind == Kind::File && !links.is_empty() {
            self.renamed_link(from, to, s.st_ino);
        }
        drop(names);
        if let (Some(p), Some(g)) = (&places, &group) {
            self.spread(p, g);
        }
        // A new name gives a file a new version.
        Ok(Response::Changed { attr: self.stat(to)?, was: a.version })
    }

    fn remove(&self, who: &Caller, path: &str, is_dir: bool, only: Option<FileVersion>, mine: &[(u64, i64)]) -> Answer<Response> {
        let (places, mut names) = self.hold(|| self.is_linked(path));
        let path = &self.real(path)?;
        let group = self.group(path);
        let mut swapped = false;
        let (dir, name) = self.parent(path)?;
        let s = rustix::fs::statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW).map_err(fault)?;
        if only.is_some() && !self.knows(who, &s, only, mine) {
            return Err(Fault::Stale);
        }
        match (attr(&s).ok_or(Fault::AccessDenied)?.kind, is_dir) {
            (Kind::Dir, true) => self.in_dir(split(path).0, &dir, None, Some(name), || rustix::fs::unlinkat(&dir, name, AtFlags::REMOVEDIR).map_err(fault))?,
            (Kind::File, false) => {
                let id = self.in_dir(split(path).0, &dir, None, Some(name), || self.keep(&mut names, &dir, path, &s, who, "deleted", true))?;
                self.unmark(&s);
                if let Some(g) = &group {
                    self.drop_links(&[(path.clone(), g.clone())]);
                    if let Some((at, ino)) = self.swapped(path) {
                        self.add_links(vec![(at.clone(), g.clone())])?;
                        self.plan_spread(g, &at, ino)?;
                        swapped = true;
                    } else if let Some(id) = id {
                        self.link_gone(id, g.clone());
                    }
                }
                for o in self.changes.open.lock().unwrap().values() {
                    if *o.path.lock().unwrap() == *path && o.owner.key == who.key {
                        o.gone.store(true, Ordering::Relaxed);
                    }
                }
            }
            (Kind::Dir, false) => return Err(Fault::IsADirectory),
            (Kind::File, true) => return Err(Fault::NotADirectory),
        }
        names.remove(path);
        drop(names);
        if let (Some(p), Some(g)) = (&places, &group) {
            // Fewer places also give the file a new version.
            if swapped { self.spread(p, g) } else { self.tell_places(g) }
        }
        Ok(Response::Done)
    }

    /// Call it about every 5 seconds. It returns the time that the disk needed.
    pub fn tend(&self) {
        self.refresh();
        self.spread_rest();
        if self.changes.dirty.swap(false, Ordering::Relaxed)
            && let Err(e) = self.open("", OFlags::RDONLY | OFlags::DIRECTORY).and_then(|f| rustix::fs::syncfs(&f).map_err(fault))
        {
            // ZeroFS says "not found" when a file went away before its bytes were on the disk.
            if e != Fault::NotFound {
                log!("{}: the disk did not store everything: {e}. Trying again", self.name);
            }
            self.changes.dirty.store(true, Ordering::Relaxed);
        }
        self.changes.done.lock().unwrap().retain(|_, (t, _)| t.elapsed() < AWAY);
        let old: Vec<_> = self.changes.open.lock().unwrap().iter().filter(|(_, o)| o.seen.lock().unwrap().elapsed() > AWAY).map(|(i, o)| (*i, o.clone())).collect();
        for (id, o) in old {
            let mut c = o.file.lock().unwrap();
            self.throw_away(&o, &mut c, id);
            self.changes.open.lock().unwrap().remove(&id);
        }
        let mut names = self.changes.names.lock().unwrap();
        if let Err(e) = self.make_room(&names) {
            log!("{}: cannot delete old versions: {e}", self.name);
        }
        if names.len() > 50_000 {
            names.retain(|_, l| now().saturating_sub(l.kept) < OFTEN);
        }
    }

    /// At the start: what a crash left behind. Nobody knows the names of these files any more.
    pub fn recover(&self) -> Answer<()> {
        if rustix::fs::statat(&*self.root(), OWN, AtFlags::SYMLINK_NOFOLLOW).is_err() {
            return Ok(());
        }
        let (new, old) = (self.own("new")?, self.own("old")?);
        for e in Dir::read_from(&new).map_err(fault)? {
            let e = e.map_err(fault)?;
            let Ok(n) = e.file_name().to_str() else { continue };
            if n == "." || n == ".." {
                continue;
            }
            let s = rustix::fs::statat(&new, n, AtFlags::SYMLINK_NOFOLLOW).map_err(fault)?;
            // `link-`: one more name for a file that has its place.
            if s.st_size == 0 || n.starts_with("link-") {
                rustix::fs::unlinkat(&new, n, AtFlags::empty()).map_err(fault)?;
                continue;
            }
            let o = Old { id: format!("{}-{}", now(), &n[..n.len().min(8)]), time: now(), path: "(unknown)".into(), size: s.st_size as u64, why: "unfinished".into(), by: String::new() };
            rustix::fs::renameat(&new, n, &old, &o.id).map_err(fault)?;
            self.note(&old, &o)?;
        }
        // Computers that did not come back for a month.
        let open = self.own("open")?;
        for e in Dir::read_from(&open).map_err(fault)? {
            let e = e.map_err(fault)?;
            let s = rustix::fs::statat(&open, e.file_name(), AtFlags::SYMLINK_NOFOLLOW).map_err(fault)?;
            if is_file(&s) && now().saturating_sub(s.st_mtime as u64) > 30 * 24 * 3600 {
                rustix::fs::unlinkat(&open, e.file_name(), AtFlags::empty()).map_err(fault)?;
            }
        }
        // Files without a line, from a crash or a full disk.
        let known: std::collections::HashSet<String> = self.old()?.into_iter().map(|o| o.id).collect();
        for e in Dir::read_from(&old).map_err(fault)? {
            let e = e.map_err(fault)?;
            let Ok(n) = e.file_name().to_str() else { continue };
            if [".", "..", "list", "list.new"].contains(&n) || known.contains(n) {
                continue;
            }
            let s = rustix::fs::statat(&old, n, AtFlags::SYMLINK_NOFOLLOW).map_err(fault)?;
            if is_file(&s) {
                self.note(&old, &Old { id: n.into(), time: now(), path: "(unknown)".into(), size: s.st_size as u64, why: "unfinished".into(), by: String::new() })?;
            }
        }
        Ok(())
    }

    /// The old versions, the oldest first.
    pub fn old(&self) -> Answer<Vec<Old>> {
        if rustix::fs::statat(&*self.root(), OWN, AtFlags::SYMLINK_NOFOLLOW).is_err() {
            return Ok(vec![]);
        }
        let old = self.own("old")?;
        let fd = match rustix::fs::openat(&old, "list", OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty()) {
            Ok(f) => f,
            Err(Errno::NOENT) => return Ok(vec![]),
            Err(e) => return Err(fault(e)),
        };
        // A crash can cut the last line.
        Ok(BufReader::new(File::from(fd)).lines().map_while(Result::ok).filter_map(|l| serde_json::from_str(&l).ok()).collect())
    }

    /// Deletes the old versions from before `limit` (seconds since 1970).
    pub fn prune(&self, limit: u64) -> Answer<usize> {
        let _names = self.changes.names.lock().unwrap();
        self.drop_old(|o| o.time < limit)
    }

    /// Only with the lock of `names`.
    fn drop_old(&self, go: impl FnMut(&Old) -> bool) -> Answer<usize> {
        let (gone, stay): (Vec<_>, Vec<_>) = self.old()?.into_iter().partition(go);
        if gone.is_empty() {
            return Ok(0);
        }
        let old = self.own("old")?;
        for o in &gone {
            // The id comes from a file. It must not be a path.
            if !o.id.contains('/') {
                if let Ok(s) = rustix::fs::statat(&old, &o.id, AtFlags::SYMLINK_NOFOLLOW)
                    // Another place can still show it.
                    && s.st_nlink == 1
                {
                    self.drop_small(&s);
                }
                match rustix::fs::unlinkat(&old, &o.id, AtFlags::empty()) {
                    Ok(()) | Err(Errno::NOENT) => {}
                    Err(e) => return Err(fault(e)),
                }
            }
        }
        let f = OFlags::WRONLY | OFlags::CREATE | OFlags::TRUNC | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let fd = rustix::fs::openat(&old, "list.new", f, Mode::from_raw_mode(0o600)).map_err(fault)?;
        let mut all = Vec::new();
        for o in &stay {
            all.extend(serde_json::to_vec(o).expect("it is only text and numbers"));
            all.push(b'\n');
        }
        write_all(&fd, &all, 0)?;
        rustix::fs::fsync(&fd).map_err(fault)?;
        rustix::fs::renameat(&old, "list.new", &old, "list").map_err(fault)?;
        self.end_gone(&gone);
        Ok(gone.len())
    }

    /// Deletes deleted files for ever. Another place of the same file keeps it.
    pub fn purge(&self, ids: &[String], all: bool) -> Answer<usize> {
        let _names = self.changes.names.lock().unwrap();
        self.drop_old(|o| o.why == "deleted" && (all || ids.contains(&o.id)))
    }

    /// A deleted file goes back to its place. It is not in the trash any more. Folders that are gone come
    /// back too. Of an old version of a file that is there, it makes a copy.
    pub fn put_back(&self, id: &str) -> Answer<String> {
        let o = self.old()?.into_iter().find(|o| o.id == id && !o.id.contains('/')).ok_or(Fault::NotFound)?;
        if o.why != "deleted" || !good_path(&o.path) {
            return self.restore(id);
        }
        let _places = pool();
        let _names = self.changes.names.lock().unwrap();
        let old = self.own("old")?;
        let s = rustix::fs::statat(&old, id, AtFlags::SYMLINK_NOFOLLOW).map_err(fault)?;
        let mut path = o.path.clone();
        if self.make_way(split(&path).0).is_err() {
            // A file has the name of the folder now. Then it goes to the top.
            path = split(&o.path).1.into();
        }
        let path = self.real(&path)?;
        let (dir, name) = self.parent(&path)?;
        let new = match self.in_dir(split(&path).0, &dir, Some(name), None, || place(&old, id, &dir, name, false).map_err(fault)) {
            Ok(()) => path,
            Err(Fault::Exists) => join(split(&path).0, &self.beside(&old, id, &dir, name, &Caller { key: [0; 32], name: "deleted files".into() })?),
            Err(e) => return Err(e),
        };
        if let Some(g) = self.link_back(id) {
            self.add_links(vec![(new.clone(), g.clone())])?;
            self.tell_places(&g);
        }
        self.drop_old(|o| o.id == id)?;
        crate::small::saved(self, &new, &s);
        Ok(new)
    }

    /// Makes the folders of a path that are not there.
    fn make_way(&self, dir: &str) -> Answer<()> {
        if dir.is_empty() {
            return Ok(());
        }
        match self.stat(dir) {
            Ok(a) if a.kind == Kind::Dir => return Ok(()),
            Ok(_) => return Err(Fault::NotADirectory),
            Err(Fault::NotFound) => {}
            Err(e) => return Err(e),
        }
        self.make_way(split(dir).0)?;
        let real = self.real(dir)?;
        let (fd, name) = self.parent(&real)?;
        self.in_dir(split(&real).0, &fd, Some(name), None, || rustix::fs::mkdirat(&fd, name, DIR).map_err(fault))
    }

    /// Puts a copy of an old version next to the place where it was. It never replaces a file.
    pub fn restore(&self, id: &str) -> Answer<String> {
        let o = self.old()?.into_iter().find(|o| o.id == id && !o.id.contains('/')).ok_or(Fault::NotFound)?;
        let old = self.own("old")?;
        let from = rustix::fs::openat(&old, &o.id, OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty()).map_err(fault)?;
        let s = rustix::fs::fstat(&from).map_err(fault)?;
        let new = self.own("new")?;
        let hidden = format!("restore-{id}");
        let f = OFlags::RDWR | OFlags::CREATE | OFlags::TRUNC | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let fd = rustix::fs::openat(&new, &hidden, f, FILE).map_err(fault)?;
        copy(&from, &fd)?;
        rustix::fs::fchmod(&fd, Mode::from_raw_mode(s.st_mode & 0o777)).map_err(fault)?;
        rustix::fs::futimens(&fd, &times(attr(&s).map_or(0, |a| a.mtime))).map_err(fault)?;
        rustix::fs::fsync(&fd).map_err(fault)?;
        // The folder can be gone too. Then the file goes to the top.
        let path = if o.path == "(unknown)" { format!("unfinished {id}") } else { o.path };
        let (dir, name, place_of) = match self.parent(&path) {
            Ok((d, n)) => (d, n.to_string(), split(&path).0),
            Err(_) => (self.open("", OFlags::RDONLY | OFlags::DIRECTORY)?, split(&path).1.to_string(), ""),
        };
        match place(&new, &hidden, &dir, &name, false) {
            Ok(()) => Ok(join(place_of, &name)),
            Err(Errno::EXIST) => {
                let n = self.beside(&new, &hidden, &dir, &name, &Caller { key: [0; 32], name: "old version".into() })?;
                Ok(join(place_of, &n))
            }
            Err(e) => Err(fault(e)),
        }
    }
}

fn with_exec(mode: u32, x: bool) -> Mode {
    let m = mode & 0o777;
    // Everybody who can read it can start it.
    Mode::from_raw_mode(if x { m | ((m & 0o444) >> 2) } else { m & !0o111 })
}

fn join(dir: &str, name: &str) -> String {
    crate::vfs::join(dir, name)
}

/// The new path of something that is `from`, or in it.
pub fn moved(path: &str, from: &str, to: &str) -> Option<String> {
    let rest = path.strip_prefix(from)?;
    (rest.is_empty() || rest.starts_with('/')).then(|| format!("{to}{rest}"))
}

/// `2026-12-25 14.03`, in UTC.
pub fn day(t: u64) -> String {
    let (d, s) = ((t / 86400) as i64 + 719_468, t % 86400);
    let era = d.div_euclid(146_097);
    let doe = d.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + (m <= 2) as i64;
    format!("{y:04}-{m:02}-{:02} {:02}.{:02}", doy - (153 * mp + 2) / 5 + 1, s / 3600, s % 3600 / 60)
}
