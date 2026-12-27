//! The computer that has the folder.
//!
//! The kernel keeps each path in the folder: `openat2` with `RESOLVE_BENEATH` and
//! `RESOLVE_NO_SYMLINKS`. Links, devices, sockets and pipes are not in the share.
use crate::change::{Caller, Changes};
use crate::proto::*;
use crate::state::Access;
use anyhow::{Context, Result, bail};
use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, ResolveFlags, Stat};
use rustix::io::Errno;
use std::io::{self, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const MAX_STREAMS: usize = 256;

/// farfold keeps its own files here, in the shared folder: a file can only move in one step on
/// one disk. The share does not show it.
pub const OWN: &str = ".farfold";

pub struct Share {
    dir: PathBuf,
    disk: Option<PathBuf>,
    root: RwLock<Arc<OwnedFd>>,
    pub name: String,
    pub changes: Changes,
    pub links: crate::link::Links,
    keys: Mutex<HashMap<String, Keys>>,
    pub feed: crate::feed::Feed,
    root_age: AtomicU64,
}

/// The names of a folder, by their keys.
struct Keys {
    version: FileVersion,
    names: HashMap<String, Vec<String>>,
    /// Read the folder again after this time, also if it looks the same.
    until: Option<Instant>,
}
const TRUST: Duration = Duration::from_secs(5);

/// Another share of this server, and what the computer may do there.
pub type Other<'a> = dyn Fn(&str, &Option<Id>) -> Answer<(Arc<Share>, Access)> + 'a;
pub type Answer<T> = std::result::Result<T, Fault>;

pub fn fault(e: Errno) -> Fault {
    match e {
        Errno::NOENT => Fault::NotFound,
        Errno::NOTDIR => Fault::NotADirectory,
        Errno::ISDIR => Fault::IsADirectory,
        Errno::EXIST => Fault::Exists,
        Errno::NOTEMPTY => Fault::NotEmpty,
        Errno::ROFS => Fault::ReadOnly,
        Errno::NOSPC | Errno::DQUOT => Fault::Full,
        Errno::NAMETOOLONG => Fault::NameTooLong,
        // LOOP: a link in the path. XDEV: the path leaves the folder.
        Errno::ACCESS | Errno::PERM | Errno::LOOP | Errno::XDEV => Fault::AccessDenied,
        e => Fault::Io(e.to_string()),
    }
}

/// FNV-1a, 128 bits. It finds changes. It is no protection against an attacker.
pub fn version(s: &Stat) -> FileVersion {
    let mut h: u128 = 0x6c62272e07bb014262b821756295c58d;
    for v in [
        s.st_ino as u64,
        s.st_size as u64,
        s.st_mtime as u64,
        s.st_mtime_nsec as u64,
        s.st_ctime as u64,
        s.st_ctime_nsec as u64,
    ] {
        for b in v.to_le_bytes() {
            h = (h ^ b as u128).wrapping_mul(0x0000000001000000000000000000013b);
        }
    }
    FileVersion(h.to_le_bytes())
}

/// None for something that the share does not show.
pub fn attr(s: &Stat) -> Option<Attr> {
    let kind = match FileType::from_raw_mode(s.st_mode) {
        FileType::RegularFile => Kind::File,
        FileType::Directory => Kind::Dir,
        _ => return None,
    };
    Some(Attr {
        kind,
        size: if kind == Kind::File { s.st_size as u64 } else { 0 },
        mtime: (s.st_mtime as i64)
            .saturating_mul(1_000_000_000)
            .saturating_add(s.st_mtime_nsec as i64),
        exec: s.st_mode & 0o100 != 0,
        version: version(s),
    })
}

fn open_root(dir: &Path) -> rustix::io::Result<OwnedFd> {
    rustix::fs::open(dir, OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty())
}

/// Where the disk of this folder is mounted. None: it is the system disk.
pub fn disk_of(folder: &Path) -> Option<PathBuf> {
    folder.ancestors().find(|p| is_mounted(p)).filter(|p| p.parent().is_some()).map(PathBuf::from)
}

/// A folder where no disk is mounted is on the same disk as the folder around it.
pub fn is_mounted(p: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Some(up) = p.parent() else { return true };
    let dev = |p: &Path| std::fs::metadata(p).map(|m| m.dev());
    matches!((dev(p), dev(up)), (Ok(a), Ok(b)) if a != b)
}

impl Share {
    /// Without its disk, the folder can be there but empty. Files must not go to the wrong disk.
    pub fn on_disk(mut self, disk: Option<PathBuf>) -> Result<Self> {
        if let Some(d) = &disk
            && !is_mounted(d)
        {
            anyhow::bail!("the disk at {} is not there", d.display());
        }
        self.disk = disk;
        Ok(self)
    }

    pub fn new(dir: &Path, name: Option<String>) -> Result<Self> {
        let root = open_root(dir).with_context(|| format!("cannot open the folder {}", dir.display()))?;
        let name = name
            .or_else(|| dir.canonicalize().ok()?.file_name()?.to_str().map(String::from))
            .unwrap_or_else(|| "share".into());
        Ok(Share { dir: dir.into(), disk: None, root: RwLock::new(Arc::new(root)), name, changes: Changes::default(), links: Default::default(), keys: Default::default(), feed: Default::default(), root_age: AtomicU64::new(0) })
    }

    pub fn place(&self) -> &Path {
        &self.dir
    }

    /// It grows when the folder is a new one.
    pub fn root_age(&self) -> u64 {
        self.root_age.load(Ordering::SeqCst)
    }

    /// The names of the folders in a folder. Links are not folders.
    pub fn folders_in(&self, dir: &str) -> Vec<String> {
        let Ok(fd) = self.open_exact(dir, OFlags::RDONLY | OFlags::DIRECTORY) else { return vec![] };
        let Ok(all) = Dir::read_from(&fd) else { return vec![] };
        all.flatten()
            .filter_map(|e| {
                let n = e.file_name().to_str().ok().filter(|n| *n != "." && *n != "..")?;
                let dir = match e.file_type() {
                    FileType::Unknown => rustix::fs::statat(&fd, n, AtFlags::SYMLINK_NOFOLLOW).is_ok_and(|s| FileType::from_raw_mode(s.st_mode) == FileType::Directory),
                    t => t == FileType::Directory,
                };
                dir.then(|| n.to_string())
            })
            .collect()
    }

    pub fn is_at(&self, dir: &Path) -> bool {
        self.dir == dir
    }

    pub fn root(&self) -> Arc<OwnedFd> {
        self.root.read().unwrap().clone()
    }

    /// The disk of the folder can go away and come back. The old handle then stays broken.
    pub fn refresh(&self) {
        if self.disk.as_deref().is_some_and(|d| !is_mounted(d)) {
            return;
        }
        let id = |s: Stat| (s.st_dev, s.st_ino);
        let Ok(new) = open_root(&self.dir) else { return };
        let old = rustix::fs::fstat(&*self.root()).map(id);
        if rustix::fs::fstat(&new).map(id) != old {
            log!("{}: the folder is a new one", self.name);
            *self.root.write().unwrap() = Arc::new(new);
            self.forget_links();
            self.root_age.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// The names in a folder with the key of `name`. The list of a folder stays in memory:
    /// a copy of many files would read it again for each file.
    fn alike(&self, dir: &str, name: &str) -> Answer<Vec<String>> {
        let fd = self.open_exact(dir, OFlags::RDONLY | OFlags::DIRECTORY)?;
        let s = rustix::fs::fstat(&fd).map_err(fault)?;
        let v = version(&s);
        let key = name_key(name);
        let mut all = self.keys.lock().unwrap();
        if let Some(k) = all.get(dir)
            && k.version == v
            && k.until.is_none_or(|t| Instant::now() < t)
        {
            return Ok(k.names.get(&key).cloned().unwrap_or_default());
        }
        let mut names: HashMap<String, Vec<String>> = HashMap::new();
        for e in Dir::read_from(&fd).map_err(fault)? {
            if let Ok(n) = e.map_err(fault)?.file_name().to_str() {
                names.entry(name_key(n)).or_default().push(n.into());
            }
        }
        let found = names.get(&key).cloned().unwrap_or_default();
        // The clock of a disk has steps. A folder that changed just now can change again unseen.
        let fresh = crate::state::now() as i64 - (s.st_mtime as i64) < 2;
        if all.len() > 200 {
            all.clear();
        }
        all.insert(dir.into(), Keys { version: v, names, until: fresh.then(|| Instant::now() + TRUST) });
        Ok(found)
    }

    /// Does a change of names in one folder, and changes the list in memory too.
    pub fn in_dir<T>(&self, dir: &str, fd: &OwnedFd, add: Option<&str>, del: Option<&str>, f: impl FnOnce() -> Answer<T>) -> Answer<T> {
        let now = || rustix::fs::fstat(fd).map(|s| version(&s)).ok();
        let before = now();
        let r = f()?;
        let after = now();
        let mut all = self.keys.lock().unwrap();
        match (all.get_mut(dir), after) {
            (Some(k), Some(after)) if Some(k.version) == before => {
                if let Some(d) = del
                    && let Some(l) = k.names.get_mut(&name_key(d))
                {
                    l.retain(|n| n != d);
                }
                if let Some(a) = add {
                    let l = k.names.entry(name_key(a)).or_default();
                    if !l.iter().any(|n| n == a) {
                        l.push(a.into());
                    }
                }
                k.version = after;
                // Another program, for example Samba, can make a name in the same moment.
                k.until.get_or_insert(Instant::now() + TRUST);
            }
            _ => {
                all.remove(dir);
            }
        }
        Ok(r)
    }

    /// The path as it is on the disk. The exact name wins. If the last name does not exist,
    /// it stays as it is.
    pub fn real(&self, path: &str) -> Answer<String> {
        match self.open_exact(path, OFlags::PATH | OFlags::NOFOLLOW) {
            Err(Fault::NotFound) => {}
            _ => return Ok(path.into()),
        }
        if path.is_empty() || path.split('/').next() == Some(OWN) {
            return Err(Fault::NotFound);
        }
        let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
        let dir = self.real(dir)?;
        let mut same = self.alike(&dir, name)?;
        same.sort();
        Ok(crate::vfs::join(&dir, same.first().filter(|n| !(dir.is_empty() && *n == OWN)).map_or(name, |n| n)))
    }

    pub fn open(&self, path: &str, flags: OFlags) -> Answer<OwnedFd> {
        match self.open_exact(path, flags) {
            Err(Fault::NotFound) => {}
            r => return r,
        }
        let real = self.real(path)?;
        if real == path { Err(Fault::NotFound) } else { self.open_exact(&real, flags) }
    }

    fn open_exact(&self, path: &str, flags: OFlags) -> Answer<OwnedFd> {
        if !good_path(path) {
            return Err(Fault::BadRequest);
        }
        if path.split('/').next() == Some(OWN) {
            return Err(Fault::NotFound);
        }
        let path = if path.is_empty() { "." } else { path };
        rustix::fs::openat2(
            &*self.root(),
            path,
            flags | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS,
        )
        .map_err(fault)
    }

    pub fn stat(&self, path: &str) -> Answer<Attr> {
        // PATH opens the name only. It cannot block on a pipe or start a device.
        let fd = self.open(path, OFlags::PATH | OFlags::NOFOLLOW)?;
        attr(&rustix::fs::fstat(&fd).map_err(fault)?).ok_or(Fault::AccessDenied)
    }

    fn find(&self, path: &str) -> Answer<Response> {
        match self.open_exact(path, OFlags::PATH | OFlags::NOFOLLOW) {
            Err(Fault::NotFound) => {
                let real = self.real(path)?;
                Ok(Response::Found { attr: self.stat(&real)?, name: (real != path).then_some(real) })
            }
            _ => Ok(Response::Found { attr: self.stat(path)?, name: None }),
        }
    }

    fn list(&self, path: &str, after: Option<&str>) -> Answer<(Vec<Entry>, bool)> {
        let fd = self.open(path, OFlags::RDONLY | OFlags::DIRECTORY)?;
        let mut names = Vec::new();
        for e in Dir::read_from(&fd).map_err(fault)? {
            let e = e.map_err(fault)?;
            // A name that is not UTF-8 cannot go to Windows. It stays hidden for now.
            let Ok(name) = e.file_name().to_str() else {
                continue;
            };
            if name != "." && name != ".." && !(path.is_empty() && name == OWN) && after.is_none_or(|a| name > a) {
                names.push(name.to_string());
            }
        }
        names.sort_unstable();
        let more = names.len() > PAGE;
        names.truncate(PAGE);
        let mut entries = Vec::with_capacity(names.len());
        for name in names {
            match rustix::fs::statat(&fd, &name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(s) => entries.extend(attr(&s).map(|attr| Entry { name, attr })),
                // Another program deleted it a moment ago.
                Err(Errno::NOENT) => {}
                Err(e) => return Err(fault(e)),
            }
        }
        Ok((entries, more))
    }

    fn read(&self, path: &str, want: FileVersion, offset: u64, len: u32) -> Answer<Vec<u8>> {
        if len > MAX_READ {
            return Err(Fault::BadRequest);
        }
        // NONBLOCK: a pipe that replaced the file cannot stop this thread.
        let fd = self.open(path, OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY)?;
        let check = || match attr(&rustix::fs::fstat(&fd).map_err(fault)?) {
            Some(a) if a.kind == Kind::Dir => Err(Fault::IsADirectory),
            Some(a) if a.version == want => Ok(a),
            Some(_) => Err(Fault::Stale),
            None => Err(Fault::AccessDenied),
        };
        let a = check()?;
        let len = a.size.saturating_sub(offset).min(len as u64) as usize;
        let mut buf = vec![0; len];
        let mut done = 0;
        while done < len {
            match rustix::io::pread(&fd, &mut buf[done..], offset + done as u64) {
                Ok(0) => break,
                Ok(n) => done += n,
                Err(Errno::INTR) => {}
                Err(e) => return Err(fault(e)),
            }
        }
        buf.truncate(done);
        // The bytes are of this version only if it is still the same after the read.
        check()?;
        Ok(buf)
    }

    fn space(&self) -> Answer<Response> {
        let fd = self.open("", OFlags::RDONLY | OFlags::DIRECTORY)?;
        let s = rustix::fs::fstatvfs(&fd).map_err(fault)?;
        Ok(Response::Space {
            total: s.f_blocks.saturating_mul(s.f_frsize),
            free: s.f_bavail.saturating_mul(s.f_frsize),
        })
    }

    /// Answers requests until the other side closes the stream, or until `allowed` says no.
    /// `allowed` is asked before each request. With `Offline`, the stream ends without an answer, and
    /// the other computer asks again on a new one. `other` opens another share for the same computer.
    pub fn answer(
        &self,
        r: &mut dyn Read,
        w: &mut dyn Write,
        caller: &Caller,
        allowed: &dyn Fn() -> Result<Access, Fault>,
        other: &Other,
    ) -> io::Result<()> {
        loop {
            let request = match receive(r) {
                Ok(q) => q,
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
                Err(e) => return Err(e),
            };
            // The bytes are on the stream, also when the answer is no.
            let data = if let Request::Write { len, .. } = request {
                if len > MAX_READ {
                    return send(w, &Response::Error(Fault::BadRequest));
                }
                let mut d = vec![0; len as usize];
                r.read_exact(&mut d)?;
                d
            } else {
                Vec::new()
            };
            let access = match allowed() {
                Ok(a) => a,
                Err(Fault::Offline(_)) => return Err(io::ErrorKind::ConnectionAborted.into()),
                Err(f) => return send(w, &Response::Error(f)),
            };
            let write = access == Access::Write;
            let send_data = |w: &mut dyn Write, data: &[u8]| {
                // One write: a small file then fits in one packet.
                let mut all = Vec::with_capacity(data.len() + 16);
                send(&mut all, &Response::Data { len: data.len() as u32 })?;
                all.extend_from_slice(data);
                w.write_all(&all)
            };
            let answer = match request {
                Request::Read { path, version, offset, len } => {
                    match self.read(&path, version, offset, len) {
                        Ok(data) => {
                            send_data(w, &data)?;
                            continue;
                        }
                        Err(e) => Err(e),
                    }
                }
                #[cfg(target_os = "linux")]
                Request::Small { path, version } => match self.small(&path, version) {
                    Ok(data) => {
                        send_data(w, &data)?;
                        continue;
                    }
                    Err(e) => Err(e),
                },
                Request::Stat { path } => self.find(&path),
                Request::List { path, after } => self
                    .list(&path, after.as_deref())
                    .map(|(entries, more)| Response::List { entries, more }),
                Request::Space => self.space(),
                Request::Old { under } => self.old().map(|l| {
                    let inside = |p: &str| under.is_empty() || p.strip_prefix(under.as_str()).is_some_and(|r| r.is_empty() || r.starts_with('/'));
                    Response::Old(l.into_iter().rev().filter(|o| inside(&o.path)).take(2000).collect())
                }),
                Request::Trash => self.old().map(|l| {
                    let l: Vec<_> = l.into_iter().rev().filter(|o| o.why == "deleted").collect();
                    let (count, size) = (l.len() as u64, l.iter().map(|o| o.size).sum());
                    let mut room = MAX_MESSAGE / 2;
                    let files = l.into_iter().take_while(|o| {
                        let n = o.path.len() + o.by.len() + 80;
                        let fits = n <= room;
                        room = room.saturating_sub(n);
                        fits
                    });
                    Response::Trash { files: files.take(5000).collect(), count, size }
                }),
                Request::Places { path } => self.places(&path).map(|mut l| {
                    l.retain(|(s, _)| *s == self.name || other(s, &None).is_ok());
                    Response::Places(l)
                }),
                Request::Changes { epoch, since } => return self.tell(w, epoch, since, allowed),
                Request::Hello { .. } | Request::Pair { .. } | Request::Drives { .. } | Request::Unlock { .. } => Err(Fault::BadRequest),
                _ if !write => Err(Fault::ReadOnly),
                Request::ReadOpen { id, offset, len } => match self.read_open(caller, id, offset, len) {
                    Ok(data) => {
                        send_data(w, &data)?;
                        continue;
                    }
                    Err(e) => Err(e),
                },
                Request::MoveTo { op, path, share, token, to, link } => match other(&share, &token) {
                    Ok((there, Access::Write)) => self.once(caller, op, || self.move_to(caller, &path, &there, &to, link)),
                    Ok(_) => Err(Fault::ReadOnly),
                    // `Locked` alone would mean this share, and end the stream.
                    Err(Fault::Locked) => Err(Fault::Io(format!("{share} is locked"))),
                    Err(e) => Err(e),
                },
                change => self.change(caller, change, &data),
            };
            send(w, &answer.unwrap_or_else(Response::Error))?;
        }
    }

    /// Sends the changes for as long as the client listens.
    fn tell(&self, w: &mut dyn Write, mut epoch: u64, mut since: u64, allowed: &dyn Fn() -> Result<Access, Fault>) -> io::Result<()> {
        let mut first = true;
        loop {
            // The time is only to look if the client is still there. It sends nothing.
            let n = self.feed.wait(epoch, since, Duration::from_secs(if first { 0 } else { 5 }));
            match allowed() {
                Ok(_) => {}
                Err(Fault::Offline(_)) => return Err(io::ErrorKind::ConnectionAborted.into()),
                Err(f) => return send(w, &Response::Error(f)),
            }
            if first || n.epoch != epoch || n.next != since {
                (epoch, since, first) = (n.epoch, n.next, false);
                send(w, &Response::Changes { epoch, next: since, all: n.all, paths: n.paths })?;
            } else {
                w.flush()?;
            }
        }
    }

    pub fn hello(&self, access: Access) -> Response {
        Response::Hello { version: VERSION, name: self.name.clone(), write: access == Access::Write }
    }

    /// One stream of the local port. mush, or the person at this computer, decides who comes.
    fn serve_local(&self, stream: TcpStream) -> io::Result<()> {
        stream.set_nodelay(true)?;
        // Other programs can connect to a local port. They must say hello soon.
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        stream.set_write_timeout(Some(Duration::from_secs(60)))?;
        let mut r = BufReader::new(stream.try_clone()?);
        let mut w = stream;
        match receive(&mut r)? {
            Request::Hello { magic: MAGIC, version: VERSION, share, .. } if share.is_empty() => {
                send(&mut w, &self.hello(Access::Read))?
            }
            Request::Hello { magic: MAGIC, version: VERSION, .. } => {
                return send(&mut w, &Response::Error(Fault::NoAccess));
            }
            _ => return send(&mut w, &Response::Error(Fault::BadVersion)),
        }
        w.set_read_timeout(None)?;
        self.answer(&mut r, &mut w, &Caller::default(), &|| Ok(Access::Read), &|_, _| Err(Fault::NoAccess))
    }
}

pub fn listen(addr: SocketAddr) -> Result<TcpListener> {
    // The local port has no login. mush decides who can reach it.
    if !addr.ip().is_loopback() {
        bail!("{addr} is not a local address. The local port has no login, so it listens only on 127.0.0.1");
    }
    TcpListener::bind(addr).with_context(|| format!("cannot listen on {addr}"))
}

pub fn run(share: Arc<Share>, listener: TcpListener) -> Result<()> {
    let open = Arc::new(AtomicUsize::new(0));
    loop {
        let (stream, from) = match listener.accept() {
            Ok(s) => s,
            Err(e) => {
                log!("cannot accept a stream: {e}");
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
        };
        if open.fetch_add(1, Ordering::SeqCst) >= MAX_STREAMS {
            open.fetch_sub(1, Ordering::SeqCst);
            log!("too many streams. {from} is refused");
            continue;
        }
        let (share, count) = (share.clone(), open.clone());
        std::thread::spawn(move || {
            if let Err(e) = share.serve_local(stream) {
                log!("the stream from {from} stopped: {e}");
            }
            count.fetch_sub(1, Ordering::SeqCst);
        });
    }
}
