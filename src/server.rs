//! The computer that has the folder.
//!
//! `disk` keeps each path in the folder. Links, devices, sockets and pipes are not in the share.
use crate::change::{Caller, Changes};
use crate::disk::{File, Folder, Meta, What, is_mounted};
use crate::proto::*;
use crate::state::Access;
use anyhow::{Context, Result, bail};
use std::io::{self, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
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
    root: RwLock<Arc<Folder>>,
    pub name: String,
    pub changes: Changes,
    pub links: crate::link::Links,
    keys: Mutex<HashMap<String, Keys>>,
    pub feed: crate::feed::Feed,
    pub index: std::sync::OnceLock<Arc<crate::index::Index>>,
    root_age: AtomicU64,
    /// For `Response::Stored`.
    #[cfg(target_os = "linux")]
    pub run: Id,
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
pub use crate::disk::Answer;

/// FNV-1a, 128 bits. It finds changes. It is no protection against an attacker.
pub fn version(s: &Meta) -> FileVersion {
    let mut h: u128 = 0x6c62272e07bb014262b821756295c58d;
    for v in [
        s.id,
        s.size,
        s.mtime.0 as u64,
        s.mtime.1 as u64,
        s.changed.0 as u64,
        s.changed.1 as u64,
    ] {
        for b in v.to_le_bytes() {
            h = (h ^ b as u128).wrapping_mul(0x0000000001000000000000000000013b);
        }
    }
    FileVersion(h.to_le_bytes())
}

/// None for something that the share does not show.
pub fn attr(s: &Meta) -> Option<Attr> {
    let kind = match s.what {
        What::File => Kind::File,
        What::Folder => Kind::Dir,
        What::Other => return None,
    };
    Some(Attr {
        kind,
        size: if kind == Kind::File { s.size } else { 0 },
        mtime: s.time(),
        exec: s.exec,
        version: version(s),
    })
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
        let root = Folder::open(dir).with_context(|| format!("cannot open the folder {}", dir.display()))?;
        let name = name
            .or_else(|| dir.canonicalize().ok()?.file_name()?.to_str().map(String::from))
            .unwrap_or_else(|| "share".into());
        Ok(Share { dir: dir.into(), disk: None, root: RwLock::new(Arc::new(root)), name, changes: Changes::default(), links: Default::default(), keys: Default::default(), feed: Default::default(), index: Default::default(), root_age: AtomicU64::new(0), run: crate::lock::random() })
    }

    pub fn place(&self) -> &Path {
        &self.dir
    }

    /// It grows when the folder is a new one.
    pub fn root_age(&self) -> u64 {
        self.root_age.load(Ordering::SeqCst)
    }

    pub fn is_at(&self, dir: &Path) -> bool {
        self.dir == dir
    }

    pub fn root(&self) -> Arc<Folder> {
        self.root.read().unwrap().clone()
    }

    /// The disk of the folder can go away and come back. The old handle then stays broken.
    pub fn refresh(&self) {
        if self.disk.as_deref().is_some_and(|d| !is_mounted(d)) {
            return;
        }
        let id = |s: Meta| (s.disk, s.id);
        let Ok(new) = Folder::open(&self.dir) else { return };
        let old = self.root().own_meta().ok().map(id);
        if new.own_meta().ok().map(id) != old {
            log!("{}: the folder is a new one", self.name);
            *self.root.write().unwrap() = Arc::new(new);
            self.forget_links();
            // The answers from before are not true any more.
            self.changes.forget_done();
            self.root_age.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// The names in a folder with the key of `name`. The list of a folder stays in memory:
    /// a copy of many files would read it again for each file.
    fn alike(&self, dir: &str, name: &str) -> Answer<Vec<String>> {
        let fd = self.exact(dir, Folder::folder_in)?;
        let s = fd.own_meta()?;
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
        for (n, _) in fd.list()? {
            names.entry(name_key(&n)).or_default().push(n);
        }
        let found = names.get(&key).cloned().unwrap_or_default();
        // The clock of a disk has steps. A folder that changed just now can change again unseen.
        let fresh = crate::state::now() as i64 - s.mtime.0 < 2;
        if all.len() > 200 {
            all.clear();
        }
        all.insert(dir.into(), Keys { version: v, names, until: fresh.then(|| Instant::now() + TRUST) });
        Ok(found)
    }

    /// Does a change of names in one folder, and changes the list in memory too.
    pub fn in_dir<T>(&self, dir: &str, fd: &Folder, add: Option<&str>, del: Option<&str>, f: impl FnOnce() -> Answer<T>) -> Answer<T> {
        let now = || fd.own_meta().map(|s| version(&s)).ok();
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
        match self.exact(path, Folder::meta_in) {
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

    /// The real path also counts if it has other upper and lower case.
    fn at<T>(&self, path: &str, f: impl Fn(&Folder, &str) -> Answer<T>) -> Answer<T> {
        match self.exact(path, &f) {
            Err(Fault::NotFound) => {}
            r => return r,
        }
        let real = self.real(path)?;
        if real == path { Err(Fault::NotFound) } else { self.exact(&real, f) }
    }
    fn exact<T>(&self, path: &str, f: impl Fn(&Folder, &str) -> Answer<T>) -> Answer<T> {
        if !good_path(path) {
            return Err(Fault::BadRequest);
        }
        if path.split('/').next() == Some(OWN) {
            return Err(Fault::NotFound);
        }
        f(&self.root(), path)
    }
    pub fn folder(&self, path: &str) -> Answer<Folder> {
        self.at(path, Folder::folder_in)
    }
    pub fn file(&self, path: &str) -> Answer<File> {
        self.at(path, Folder::file_in)
    }
    pub fn meta(&self, path: &str) -> Answer<Meta> {
        self.at(path, Folder::meta_in)
    }

    pub fn stat(&self, path: &str) -> Answer<Attr> {
        attr(&self.meta(path)?).ok_or(Fault::AccessDenied)
    }

    fn find(&self, path: &str) -> Answer<Response> {
        match self.exact(path, Folder::meta_in) {
            Err(Fault::NotFound) => {
                let real = self.real(path)?;
                Ok(Response::Found { attr: self.stat(&real)?, name: (real != path).then_some(real) })
            }
            m => Ok(Response::Found { attr: attr(&m?).ok_or(Fault::AccessDenied)?, name: None }),
        }
    }

    fn list(&self, path: &str, after: Option<&str>) -> Answer<(Vec<Entry>, bool)> {
        let fd = self.folder(path)?;
        let mut names = Vec::new();
        for (name, _) in fd.list()? {
            if !(path.is_empty() && name == OWN) && after.is_none_or(|a| *name > *a) {
                names.push(name);
            }
        }
        names.sort_unstable();
        let more = names.len() > PAGE;
        names.truncate(PAGE);
        let mut entries = Vec::with_capacity(names.len());
        for name in names {
            match fd.meta(&name) {
                Ok(s) => entries.extend(attr(&s).map(|attr| Entry { name, attr })),
                // Another program deleted it a moment ago.
                Err(Fault::NotFound) => {}
                Err(e) => return Err(e),
            }
        }
        Ok((entries, more))
    }

    fn read(&self, path: &str, want: FileVersion, offset: u64, len: u32) -> Answer<Vec<u8>> {
        if len > MAX_READ {
            return Err(Fault::BadRequest);
        }
        let fd = self.file(path)?;
        let check = || match attr(&fd.meta()?) {
            Some(a) if a.kind == Kind::Dir => Err(Fault::IsADirectory),
            Some(a) if a.version == want => Ok(a),
            Some(_) => Err(Fault::Stale),
            None => Err(Fault::AccessDenied),
        };
        let a = check()?;
        let len = a.size.saturating_sub(offset).min(len as u64) as usize;
        let buf = fd.read_all(offset, len)?;
        // The bytes are of this version only if it is still the same after the read.
        check()?;
        Ok(buf)
    }

    /// Problems with the disk of this share.
    #[cfg(target_os = "linux")]
    pub fn notices(&self) -> Vec<crate::proto::Notice> {
        let late = self.late().and_then(|(t, failed)| crate::notice::storing(&self.name, t, failed));
        // A disk that does not answer has no size either.
        let full = if late.is_some() { None } else { self.folder("").and_then(|f| f.space()).ok().and_then(|(total, free)| crate::notice::space(&self.name, total, free)) };
        late.into_iter().chain(full).collect()
    }

    fn space(&self) -> Answer<Response> {
        let fd = self.folder("")?;
        let (total, free) = fd.space()?;
        Ok(Response::Space { total, free })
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
                Request::Have { files } if files.len() > MANY => Err(Fault::BadRequest),
                Request::Have { files } => match self.index.get() {
                    Some(i) => i.have(self, &files).map(|(found, left)| Response::Have { found, left }).map_err(|e| Fault::Io(format!("{e:#}"))),
                    None => Err(Fault::Io("the server has no index of this drive".into())),
                },
                Request::Ignore => Ok(Response::Ignore(crate::ignore::of_server())),
                Request::Changes { epoch, since } => return self.tell(w, epoch, since, allowed),
                Request::Hello { .. } | Request::Pair { .. } | Request::Drives { .. } | Request::Notices { .. } | Request::Unlock { .. } => Err(Fault::BadRequest),
                _ if !write => Err(Fault::ReadOnly),
                Request::ReadOpen { id, offset, len } => match self.read_open(caller, id, offset, len) {
                    Ok(data) => {
                        send_data(w, &data)?;
                        continue;
                    }
                    Err(e) => Err(e),
                },
                Request::MoveTo { op, path, share, token, to, link } if !self.stuck() => match other(&share, &token) {
                    Ok((there, Access::Write)) => self.once(caller, op, || self.move_to(caller, &path, &there, &to, link)),
                    Ok(_) => Err(Fault::ReadOnly),
                    // `Locked` alone would mean this share, and end the stream.
                    Err(Fault::Locked) => Err(Fault::Io(format!("{share} is locked"))),
                    Err(e) => Err(e),
                },
                // What comes now would only be in the memory of this computer, and a power cut would take
                // it. The other computer keeps it on its disk, as without a connection.
                change if self.stuck() && change.is_new() => Err(Fault::Offline("the storage of the server does not store now".into())),
                // Inside one share. Older clients do not know `Apart`.
                change => self.change(caller, change, &data).map_err(|e| if e == Fault::Apart { Fault::AccessDenied } else { e }),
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
