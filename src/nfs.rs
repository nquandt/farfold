//! The share as an NFS 3 server, only for this computer. macOS has a client for it, so a Mac needs
//! no driver. RFC 1813 has the numbers.
//!
//! Every program of the computer can reach a local port. So the way in works one time, for our own
//! mount, and all handles have a secret in them that only the system knows.
use crate::edit::Edit;
use crate::inodes::Inodes;
use crate::lock;
use crate::proto::{Attr, Entry, Fault, Kind};
use crate::side::{Known, Side, is_side};
use crate::vfs::{Handle, Vfs, join};
use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak, mpsc};
use std::time::{Duration, Instant};

const NFS: u32 = 100003;
const MOUNT: u32 = 100005;
/// The largest read and write.
pub const MOST: u32 = 1 << 20;
const THREADS: usize = 24;
/// The same for reads, writes and commits. They have their own threads: while a large file goes to a
/// slow server, the folders must still open.
const HEAVY: usize = 16;
/// Files that close at the same time. The programs need the connection too.
const CLOSERS: usize = 4;
/// So long, a folder has the time of the last change from here, without a question to the server.
const OURS: Duration = Duration::from_secs(1);
/// The system asks for the free space after each change.
const SPACE: Duration = Duration::from_secs(5);
/// macOS throws a drive away if one answer takes 45 seconds (`deadtimeout`). After this time it gets
/// "ask again". The work goes on, and the same question again gets its answer.
const PATIENT: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 25 });
/// There is no `open` and `close` in NFS 3. After a commit, a change stays open for this long,
/// because many programs save a file in small steps.
const REST: Duration = Duration::from_secs(2);
/// The same without a commit. The client sends one when a program closes the file.
const LONG: Duration = Duration::from_secs(60);

const STALE: u32 = 70;
const BAD_COOKIE: u32 = 10003;
/// As macOS calls it. It shows the official number 10004 as an input or output error.
const NOT_SUPPORTED: u32 = 45;
const NOT_SYNC: u32 = 10002;
const TOO_SMALL: u32 = 10005;
const LATER: u32 = 10008;

enum No {
    Code(u32),
    /// The message makes no sense.
    Garbage,
}
type Done = Result<(), No>;
impl From<Fault> for No {
    fn from(f: Fault) -> Self {
        No::Code(match f {
            Fault::NotFound => 2,
            Fault::AccessDenied | Fault::NoAccess | Fault::BadInvite | Fault::Locked | Fault::TooMuch | Fault::WrongPassword | Fault::Wait(_) => 13,
            Fault::Busy => 16,
            Fault::Exists => 17,
            Fault::Apart => 18,
            Fault::NotADirectory => 20,
            Fault::IsADirectory => 21,
            Fault::BadRequest => 22,
            Fault::Full => 28,
            Fault::ReadOnly => 30,
            Fault::NameTooLong => 63,
            Fault::NotEmpty => 66,
            Fault::Stale => STALE,
            Fault::BadVersion | Fault::Lost | Fault::Offline(_) => 5,
            Fault::Io(e) => {
                log!("{e}");
                5
            }
        })
    }
}

/// The answer of a request that did not work.
fn failed(what: u32, code: u32, o: &mut Out) {
    o.u32(code);
    // No attributes. How many could be there depends on the request.
    let n = match what {
        1 => 0,
        2 | 7..=13 | 21 => 2,
        14 => 4,
        15 => 3,
        _ => 1,
    };
    for _ in 0..n {
        o.u32(0);
    }
}

/// The length goes to the start.
fn end(o: &mut Out) {
    let n = o.0.len() as u32 - 4;
    o.0[..4].copy_from_slice(&(n | 1 << 31).to_be_bytes());
}

fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

/// Bytes as they are in a message.
fn bytes(b: &[u8]) -> Vec<u8> {
    let mut o = Out::default();
    o.bytes(b);
    o.0
}

struct In<'a>(&'a [u8]);
impl<'a> In<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], No> {
        let (a, b) = self.0.split_at_checked(n).ok_or(No::Garbage)?;
        self.0 = b;
        Ok(a)
    }
    fn u32(&mut self) -> Result<u32, No> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> Result<u64, No> {
        Ok(u64::from_be_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn yes(&mut self) -> Result<bool, No> {
        Ok(self.u32()? != 0)
    }
    fn bytes(&mut self) -> Result<&'a [u8], No> {
        let n = self.u32()? as usize;
        let b = self.take(n)?;
        self.take(n.next_multiple_of(4) - n)?;
        Ok(b)
    }
    /// Mac programs take accents apart (`e` and the accent). In the share, each letter is one, as
    /// Linux and Windows write it.
    fn name(&mut self) -> Result<String, No> {
        use unicode_normalization::UnicodeNormalization;
        let n = std::str::from_utf8(self.bytes()?).map_err(|_| No::Code(22))?;
        if n.is_empty() || n == "." || n == ".." || n.contains(['/', '\0']) { Err(No::Code(22)) } else { Ok(n.nfc().collect()) }
    }
}

#[derive(Default)]
struct Out(Vec<u8>);
impl Out {
    fn u32(&mut self, n: u32) {
        self.0.extend(n.to_be_bytes());
    }
    fn u64(&mut self, n: u64) {
        self.0.extend(n.to_be_bytes());
    }
    fn bytes(&mut self, b: &[u8]) {
        self.u32(b.len() as u32);
        self.0.extend(b);
        self.0.resize(self.0.len().next_multiple_of(4), 0);
    }
    fn time(&mut self, ns: i64) {
        let ns = ns.max(0) as u64;
        self.u32((ns / 1_000_000_000) as u32);
        self.u32((ns % 1_000_000_000) as u32);
    }
}

/// A change that is open for a file.
#[derive(Default)]
struct Change {
    edit: Option<Arc<Edit>>,
    /// There are bytes without a commit.
    dirty: bool,
    last: Option<Instant>,
    /// This one is not in the list any more.
    gone: bool,
}

struct Drive {
    me: Weak<Drive>,
    vfs: Arc<Vfs>,
    secret: [u8; 16],
    /// None after the mount.
    way: Mutex<Option<String>>,
    owner: (u32, u32),
    /// The client sends its bytes again if this changes.
    start: [u8; 8],
    inodes: Mutex<Inodes>,
    changes: Mutex<HashMap<u64, Arc<Mutex<Change>>>>,
    reads: Mutex<HashMap<u64, (Arc<Handle>, Attr, Instant)>>,
    /// A long folder needs more than one answer. All of them come from the same list.
    lists: Mutex<VecDeque<(u64, [u8; 8], Arc<Vec<Entry>>)>>,
    /// The last file that was made with a number, so the same request again is no error.
    made: Mutex<Option<(u64, [u8; 8])>>,
    /// Files that only this Mac needs.
    side: Mutex<Side>,
    known: Mutex<Known>,
    /// Folders that changed from here just now.
    ours: Mutex<HashMap<String, (Attr, Instant)>>,
    space: Mutex<Option<((u64, u64), Instant)>>,
    closing: AtomicUsize,
    jobs: Mutex<Vec<Job>>,
    unmounted: AtomicBool,
    connections: AtomicUsize,
    stop: AtomicBool,
}

pub struct Server {
    drive: Arc<Drive>,
    pub port: u16,
    /// The path for the mount.
    pub way: String,
}

impl Server {
    /// `name`: Finder shows the end of the path as the name of the drive.
    pub fn new(vfs: Arc<Vfs>, name: &str, owner: (u32, u32)) -> std::io::Result<Server> {
        let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let port = l.local_addr()?.port();
        let way = format!("/{}/{name}", lock::text(&lock::random::<16>()));
        let drive = Arc::new_cyclic(|me| Drive {
            me: me.clone(),
            known: Mutex::new(Known::new(vfs.hear())),
            side: Default::default(),
            ours: Default::default(),
            space: Default::default(),
            closing: AtomicUsize::new(0),
            jobs: Default::default(),
            vfs,
            secret: lock::random(),
            way: Mutex::new(Some(way.clone())),
            owner,
            start: lock::random(),
            inodes: Mutex::new(Inodes::new()),
            changes: Default::default(),
            reads: Default::default(),
            lists: Default::default(),
            made: Default::default(),
            unmounted: AtomicBool::new(false),
            connections: AtomicUsize::new(0),
            stop: AtomicBool::new(false),
        });
        let d = drive.clone();
        std::thread::spawn(move || {
            for s in l.incoming() {
                if d.stop.load(Ordering::Relaxed) {
                    return;
                }
                let (Ok(s), d) = (s, d.clone()) else { continue };
                std::thread::spawn(move || {
                    d.connections.fetch_add(1, Ordering::Relaxed);
                    let _ = d.clone().serve(s);
                    d.connections.fetch_sub(1, Ordering::Relaxed);
                });
            }
        });
        let d = Arc::downgrade(&drive);
        std::thread::spawn(move || {
            while let Some(d) = d.upgrade().filter(|d| !d.stop.load(Ordering::Relaxed)) {
                d.ask_again();
                d.rest();
                drop(d);
                std::thread::sleep(Duration::from_millis(500));
            }
        });
        Ok(Server { drive, port, way })
    }

    /// False after someone unmounted the folder.
    pub fn alive(&self) -> bool {
        !self.drive.unmounted.load(Ordering::Relaxed)
    }

    /// The system keeps a connection while the folder is mounted.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn is_used(&self) -> bool {
        self.drive.connections.load(Ordering::Relaxed) > 0
    }
}

impl Drop for Server {
    /// The folder is unmounted already. All that is open gets saved.
    fn drop(&mut self) {
        self.drive.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port));
        let all: Vec<_> = self.drive.changes.lock().unwrap().values().cloned().collect();
        for c in all {
            self.drive.close(&mut c.lock().unwrap());
        }
    }
}

/// A request without an answer.
struct Job {
    call: Arc<Vec<u8>>,
    to: Arc<Mutex<TcpStream>>,
    /// The number that the answer must have. The same question again has a new one.
    id: [u8; 4],
    since: Instant,
    /// The client knows that it must ask again.
    told: bool,
    answer: Option<Vec<u8>>,
}

impl Job {
    fn send(&self, mut answer: Vec<u8>) {
        answer[4..8].copy_from_slice(&self.id);
        let mut s = self.to.lock().unwrap();
        if s.write_all(&answer).is_err() {
            let _ = s.shutdown(Shutdown::Both);
        }
    }
}

/// Threads that answer requests.
struct Crew {
    drive: Arc<Drive>,
    to: Arc<Mutex<TcpStream>>,
    send: mpsc::SyncSender<Arc<Vec<u8>>>,
    jobs: Arc<Mutex<mpsc::Receiver<Arc<Vec<u8>>>>>,
    busy: Arc<AtomicUsize>,
    threads: usize,
    most: usize,
}

impl Crew {
    fn new(drive: Arc<Drive>, to: Arc<Mutex<TcpStream>>, most: usize) -> Self {
        // Never without a limit: with 90 writes that have no answer, the client of macOS stops for half
        // a minute.
        let (send, jobs) = mpsc::sync_channel(4);
        Crew { drive, to, send, jobs: Arc::new(Mutex::new(jobs)), busy: Default::default(), threads: 0, most }
    }

    /// False: this is not our client.
    fn give(&mut self, call: Vec<u8>) -> bool {
        let Some(id) = call.get(..4).map(|i| i.try_into().unwrap()) else { return false };
        let call = Arc::new(call);
        {
            let mut jobs = self.drive.jobs.lock().unwrap();
            let (to, since) = (self.to.clone(), Instant::now());
            if let Some(i) = jobs.iter().position(|j| j.told && j.call[4..] == call[4..]) {
                let j = &mut jobs[i];
                (j.id, j.to, j.since, j.told) = (id, to, since, false);
                if let Some(a) = j.answer.take() {
                    let j = jobs.remove(i);
                    drop(jobs);
                    j.send(a);
                }
                return true;
            }
            jobs.push(Job { call: call.clone(), to, id, since, told: false, answer: None });
        }
        // A thread more, only if all have work.
        if self.busy.fetch_add(1, Ordering::Relaxed) >= self.threads && self.threads < self.most {
            self.threads += 1;
            let (me, jobs, to, busy) = (self.drive.clone(), self.jobs.clone(), self.to.clone(), self.busy.clone());
            std::thread::spawn(move || {
                loop {
                    let Ok(call) = jobs.lock().unwrap().recv() else { return };
                    let r = me.answer(&call);
                    if r.is_none() {
                        let _ = to.lock().unwrap().shutdown(Shutdown::Both);
                    }
                    me.done(&call, r);
                    busy.fetch_sub(1, Ordering::Relaxed);
                }
            });
        }
        self.send.send(call).is_ok()
    }
}

impl Drive {
    fn serve(self: Arc<Self>, mut s: TcpStream) -> std::io::Result<()> {
        s.set_nodelay(true)?;
        let to = Arc::new(Mutex::new(s.try_clone()?));
        let mut quick = Crew::new(self.clone(), to.clone(), THREADS);
        let mut heavy = Crew::new(self, to, HEAVY);
        loop {
            let mut call = vec![];
            loop {
                let mut h = [0; 4];
                s.read_exact(&mut h)?;
                let h = u32::from_be_bytes(h);
                let n = (h & 0x7fff_ffff) as usize;
                if call.len() + n > MOST as usize + 4096 {
                    return Ok(());
                }
                let at = call.len();
                call.resize(at + n, 0);
                s.read_exact(&mut call[at..])?;
                if h >> 31 == 1 {
                    break;
                }
            }
            // The program and the number of the request.
            let what = |i: usize| call.get(i..i + 4).map(|b| u32::from_be_bytes(b.try_into().unwrap()));
            let ok = if what(12) == Some(NFS) && matches!(what(20), Some(6 | 7 | 21)) { heavy.give(call) } else { quick.give(call) };
            if !ok {
                return Ok(());
            }
        }
    }

    fn done(&self, call: &Arc<Vec<u8>>, answer: Option<Vec<u8>>) {
        let mut jobs = self.jobs.lock().unwrap();
        let Some(i) = jobs.iter().position(|j| Arc::ptr_eq(&j.call, call)) else { return };
        if jobs[i].told && answer.is_some() {
            (jobs[i].answer, jobs[i].since) = (answer, Instant::now());
            return;
        }
        let j = jobs.remove(i);
        drop(jobs);
        if let Some(a) = answer {
            j.send(a);
        }
    }

    /// Tells the client to ask again, if an answer takes long.
    fn ask_again(&self) {
        let mut jobs = self.jobs.lock().unwrap();
        // The program that asked can be gone.
        jobs.retain(|j| j.answer.is_none() || j.since.elapsed() < Duration::from_secs(300));
        for j in jobs.iter_mut().filter(|j| !j.told && j.since.elapsed() > PATIENT) {
            let n = |i: usize| u32::from_be_bytes(j.call[i..i + 4].try_into().unwrap());
            if j.call.len() < 24 || n(12) != NFS || n(20) == 0 {
                continue;
            }
            let mut o = Out(vec![0; 4]);
            for n in [0, 1, 0, 0, 0, 0] {
                o.u32(n);
            }
            failed(n(20), LATER, &mut o);
            end(&mut o);
            j.told = true;
            j.send(o.0);
        }
    }

    /// None: this is not our client.
    fn answer(&self, call: &[u8]) -> Option<Vec<u8>> {
        let mut q = In(call);
        let mut head = || -> Result<_, No> {
            let (id, kind, rpc) = (q.u32()?, q.u32()?, q.u32()?);
            let what = (q.u32()?, q.u32()?, q.u32()?);
            let flavor = q.u32()?;
            let who = q.bytes()?;
            q.u32()?;
            q.bytes()?;
            // The user, after a number and the name of the computer.
            let mut w = In(who);
            let user = if flavor == 1 {
                w.u32()?;
                w.bytes()?;
                Some(w.u32()?)
            } else {
                None
            };
            Ok((id, kind, rpc, what, user))
        };
        let Ok((id, 0, 2, (program, version, what), user)) = head() else { return None };
        let mut o = Out(vec![0; 4]);
        for n in [id, 1, 0, 0, 0] {
            o.u32(n);
        }
        let at = o.0.len();
        o.u32(0);
        let r = match (program, version) {
            (NFS, 3) => self.nfs(what, user, &mut q, &mut o),
            (MOUNT, 3) => self.mount(what, &mut q, &mut o),
            (NFS | MOUNT, _) => {
                o.0.truncate(at);
                for n in [2, 3, 3] {
                    o.u32(n);
                }
                Ok(())
            }
            _ => Err(1),
        };
        if let Err(code) = r {
            o.0.truncate(at);
            o.u32(code);
        }
        end(&mut o);
        Some(o.0)
    }

    fn mount(&self, what: u32, q: &mut In, o: &mut Out) -> Result<(), u32> {
        match what {
            0 => {}
            1 => {
                let way = q.bytes().map_err(|_| 4u32)?;
                let mut w = self.way.lock().unwrap();
                if w.take_if(|w| w.as_bytes() == way).is_none() {
                    o.u32(13);
                    return Ok(());
                }
                o.u32(0);
                o.bytes(&self.handle(1));
                // The ways to say who the user is: one, by number.
                o.u32(1);
                o.u32(1);
            }
            // Someone without the way in could send this too. The mount then opens again.
            3 | 4 => self.unmounted.store(true, Ordering::Relaxed),
            2 | 5 => o.u32(0),
            _ => return Err(3),
        }
        Ok(())
    }

    fn nfs(&self, what: u32, user: Option<u32>, q: &mut In, o: &mut Out) -> Result<(), u32> {
        let at = o.0.len();
        if what == 0 {
            return Ok(());
        }
        o.u32(0);
        // Other users of the computer have no access, as on Linux. root is the system.
        let r = if user.is_some_and(|u| u != self.owner.0 && u != 0) { Err(No::Code(13)) } else { self.run(what, q, o) };
        match r {
            Ok(()) => Ok(()),
            Err(No::Garbage) => Err(4),
            Err(No::Code(_)) if what > 21 => Err(3),
            Err(No::Code(c)) => {
                o.0.truncate(at);
                failed(what, c, o);
                Ok(())
            }
        }
    }

    fn handle(&self, n: u64) -> Vec<u8> {
        [&self.secret[..], &n.to_be_bytes()].concat()
    }

    fn file(&self, q: &mut In) -> Result<(u64, Arc<str>), No> {
        let h = q.bytes()?;
        let (s, n) = h.split_at_checked(16).ok_or(No::Code(10001))?;
        if s != self.secret {
            return Err(No::Code(STALE));
        }
        let n = u64::from_be_bytes(n.try_into().map_err(|_| No::Code(10001))?);
        let path = self.inodes.lock().unwrap().path(n).ok_or(No::Code(STALE))?;
        Ok((n, path))
    }

    /// The folder and the path in it.
    fn child(&self, q: &mut In) -> Result<(Arc<str>, String), No> {
        let dir = self.file(q)?.1;
        let path = join(&dir, &q.name()?);
        Ok((dir, path))
    }

    fn stat(&self, path: &str) -> Result<Attr, Fault> {
        if is_side(path) {
            return self.side.lock().unwrap().attr(path).map(|f| f.1).ok_or(Fault::Stale);
        }
        if let Some((a, at)) = self.ours.lock().unwrap().get(path)
            && at.elapsed() < OURS
        {
            return Ok(*a);
        }
        self.vfs.stat(path)
    }

    /// The real path and the attributes, as `Vfs::find`. Before a program makes a file, the system
    /// asks for its name. Most of the time, the server does not have to say that it is new.
    fn find(&self, path: &str) -> Result<(String, Attr), Fault> {
        if is_side(path) {
            return self.side.lock().unwrap().attr(path).ok_or(Fault::NotFound);
        }
        let v = &self.vfs;
        let sure = v.is_live() && v.local().map_or(0, |l| l.pending()) == 0;
        let (dir, name) = split(path);
        if self.known.lock().unwrap().is_new(dir, name, sure) {
            return Err(Fault::NotFound);
        }
        let mut r = v.find(path);
        if let Ok((p, a)) = &mut r
            && let Some((b, at)) = self.ours.lock().unwrap().get(p)
            && at.elapsed() < OURS
        {
            *a = *b;
        }
        if r == Err(Fault::NotFound) && sure && self.known.lock().unwrap().wants(dir) {
            let (v, dir, weak) = (v.clone(), dir.to_string(), self.me.clone());
            std::thread::spawn(move || {
                let l = v.list(&dir);
                if let Some(d) = weak.upgrade() {
                    d.known.lock().unwrap().learn(&dir, l.ok().map(|l| l.iter().map(|e| e.name.clone()).collect()));
                }
            });
        }
        r
    }

    /// Something in this folder changed from here. The new time tells it to the system.
    fn touch(&self, dir: &str, before: Option<Attr>) {
        let mut all = self.ours.lock().unwrap();
        if all.len() > 100 {
            all.retain(|_, o| o.1.elapsed() < OURS);
        }
        if let Some(b) = before {
            all.insert(dir.into(), (Attr { mtime: crate::edit::time_now().max(b.mtime + 1), ..b }, Instant::now()));
        }
    }

    fn number(&self, path: &str) -> u64 {
        self.inodes.lock().unwrap().number(path)
    }

    fn attr(&self, path: &str, a: &Attr, o: &mut Out) {
        let dir = a.kind == Kind::Dir;
        let write = if self.vfs.remote().can_write() { 0o200 } else { 0 };
        o.u32(match a.kind { Kind::Dir => 2, Kind::File => 1, Kind::Link => 5 });
        o.u32(if dir || a.exec { 0o555 } else { 0o444 } | write);
        o.u32(1);
        o.u32(self.owner.0);
        o.u32(self.owner.1);
        o.u64(a.size);
        o.u64(a.size);
        o.u64(0);
        o.u64(1);
        o.u64(self.number(path));
        for _ in 0..3 {
            o.time(a.mtime);
        }
    }

    fn maybe(&self, path: &str, a: Result<Attr, Fault>, o: &mut Out) {
        o.u32(a.is_ok() as u32);
        if let Ok(a) = a {
            self.attr(path, &a, o);
        }
    }

    /// The attributes before and after. With them, the client knows that nobody else changed it.
    fn both(&self, path: &str, before: Option<Attr>, after: Result<Attr, Fault>, o: &mut Out) {
        o.u32(before.is_some() as u32);
        if let Some(b) = before {
            o.u64(b.size);
            o.time(b.mtime);
            o.time(b.mtime);
        }
        self.maybe(path, after, o);
    }

    // ---- changes ----

    /// Does something with the change of a file, and opens it if there is none.
    fn with<T>(&self, n: u64, path: &str, f: impl FnOnce(&mut Change, &Arc<Edit>) -> Result<T, Fault>) -> Result<T, Fault> {
        loop {
            let c = self.changes.lock().unwrap().entry(n).or_default().clone();
            let mut c = c.lock().unwrap();
            if c.gone {
                continue;
            }
            let e = match &c.edit {
                Some(e) => e.clone(),
                None => c.edit.insert(self.vfs.edit(path)?).clone(),
            };
            c.last = Some(Instant::now());
            let r = f(&mut c, &e);
            if e.is_here() {
                // It has nothing that waits. Many small files at once must not all stay open.
                c.dirty = false;
                self.changes.lock().unwrap().remove(&n);
                self.close(&mut c);
            }
            return r;
        }
    }

    fn close(&self, c: &mut Change) {
        c.gone = true;
        // The drive tells the person about an error.
        if let Some(e) = c.edit.take()
            && let Err(f) = self.vfs.close(&e)
        {
            log!("{}: {f}", e.path());
        }
    }

    /// Closes a change now, if all of it is saved. A rename or a delete must not meet a file that is
    /// still open only because it could change again.
    fn settle(&self, path: &str, all: bool) {
        let n = self.number(path);
        let Some(c) = self.changes.lock().unwrap().get(&n).cloned() else { return };
        let mut c = c.lock().unwrap();
        if !c.gone && (all || !c.dirty) {
            self.changes.lock().unwrap().remove(&n);
            self.close(&mut c);
        }
    }

    /// Closes what nobody used for a while.
    fn rest(self: &Arc<Self>) {
        self.known.lock().unwrap().hear();
        self.reads.lock().unwrap().retain(|_, r| r.2.elapsed() < Duration::from_secs(20));
        let all = self.changes.lock().unwrap();
        let old: Vec<u64> = all
            .iter()
            .filter(|(_, c)| {
                // One that has a lock is in use.
                let Ok(c) = c.try_lock() else { return false };
                c.last.is_none_or(|l| l.elapsed() > if c.dirty { LONG } else { REST })
            })
            .map(|(n, _)| *n)
            .collect();
        let old: Vec<_> = old.into_iter().map(|n| (n, all[&n].clone())).collect();
        drop(all);
        // The ones from before first.
        if old.is_empty() || self.closing.load(Ordering::Relaxed) > 0 {
            return;
        }
        let old = Arc::new(Mutex::new(old));
        for _ in 0..CLOSERS {
            let (me, old) = (self.clone(), old.clone());
            me.closing.fetch_add(1, Ordering::Relaxed);
            std::thread::spawn(move || {
                loop {
                    let Some((n, c)) = old.lock().unwrap().pop() else { break };
                    me.close_old(n, &c);
                }
                me.closing.fetch_sub(1, Ordering::Relaxed);
            });
        }
    }

    fn close_old(&self, n: u64, c: &Arc<Mutex<Change>>) {
        let mut now = c.lock().unwrap();
        if now.gone || now.last.is_some_and(|l| l.elapsed() < REST) {
            return;
        }
        // First closed, then out of the list: a new change of the file waits for this one.
        self.close(&mut now);
        self.changes.lock().unwrap().retain(|k, x| *k != n || !Arc::ptr_eq(x, c));
    }

    /// The attributes that a new file or a `setattr` asks for: exec, size, time.
    fn wish(q: &mut In) -> Result<(Option<bool>, Option<u64>, Option<i64>, Option<u32>), No> {
        let exec = if q.yes()? { Some(q.u32()? & 0o100 != 0) } else { None };
        let user = if q.yes()? { Some(q.u32()?) } else { None };
        // The client wants the group of the folder for a new file. It is always ours.
        if q.yes()? {
            q.u32()?;
        }
        let size = if q.yes()? { Some(q.u64()?) } else { None };
        let mut time = || -> Result<Option<i64>, No> {
            Ok(match q.u32()? {
                0 => None,
                1 => Some(crate::edit::time_now()),
                _ => Some(q.u32()? as i64 * 1_000_000_000 + q.u32()? as i64),
            })
        };
        time()?;
        Ok((exec, size, time()?, user))
    }

    fn run(&self, what: u32, q: &mut In, o: &mut Out) -> Done {
        let v = &self.vfs;
        if self.run_side(what, q, o)? {
            return Ok(());
        }
        match what {
            1 => {
                let (_, path) = self.file(q)?;
                let a = self.stat(&path)?;
                self.attr(&path, &a, o);
            }
            2 => {
                let (n, path) = self.file(q)?;
                let (exec, size, time, user) = Self::wish(q)?;
                let before = self.stat(&path)?;
                if q.yes()? {
                    let mut t = Out::default();
                    t.time(before.mtime);
                    if q.take(8)? != t.0 {
                        return Err(No::Code(NOT_SYNC));
                    }
                }
                if user.is_some_and(|u| u != self.owner.0) {
                    return Err(No::Code(1));
                }
                let mut a = before;
                if let Some(s) = size {
                    a = self.with(n, &path, |_, e| e.resize(v, s))?;
                }
                let exec = exec.filter(|x| *x != a.exec && a.kind == Kind::File);
                if time.is_some() || exec.is_some() {
                    self.ours.lock().unwrap().remove(&*path);
                    a = v.set(&path, time, exec)?;
                }
                self.both(&path, Some(before), Ok(a), o);
            }
            3 => {
                let dir = self.file(q)?.1;
                let name = q.bytes()?;
                let path = match name {
                    b"." => dir.to_string(),
                    b".." => dir.rsplit_once('/').map_or("", |p| p.0).to_string(),
                    _ => join(&dir, &In(&bytes(name)).name()?),
                };
                // The name that the server has, also if this one has other upper and lower case.
                let (path, a) = self.find(&path)?;
                o.bytes(&self.handle(self.number(&path)));
                o.u32(1);
                self.attr(&path, &a, o);
                o.u32(0);
            }
            4 => {
                let (_, path) = self.file(q)?;
                let want = q.u32()?;
                let a = self.stat(&path)?;
                let mut can = 0x03;
                if a.exec {
                    can |= 0x20;
                }
                if v.remote().can_write() {
                    can |= 0x1c;
                }
                o.u32(1);
                self.attr(&path, &a, o);
                o.u32(want & can);
            }
            6 => {
                let (n, path) = self.file(q)?;
                let (at, len) = (q.u64()?, q.u32()?.min(MOST));
                let a = self.stat(&path)?;
                let old = self.reads.lock().unwrap().get(&n).filter(|r| r.1 == a).map(|r| r.0.clone());
                let h = match old {
                    Some(h) => h,
                    None => Arc::new(v.open(&path)?),
                };
                if !h.is_here() {
                    self.reads.lock().unwrap().insert(n, (h.clone(), a, Instant::now()));
                }
                let d = v.read(&h, at, len)?;
                o.u32(1);
                self.attr(&path, &a, o);
                o.u32(d.len() as u32);
                o.u32((d.len() < len as usize || at + d.len() as u64 >= a.size) as u32);
                o.bytes(&d);
            }
            7 => {
                let (n, path) = self.file(q)?;
                let (at, _, stable) = (q.u64()?, q.u32()?, q.u32()?);
                let data = q.bytes()?;
                let (before, a) = self.with(n, &path, |c, e| {
                    let before = self.stat(&path)?;
                    let mut a = e.write(v, Some(at), data)?;
                    c.dirty = true;
                    if stable != 0 {
                        a = e.save(v, false)?.unwrap_or(a);
                        c.dirty = false;
                    }
                    Ok((before, a))
                })?;
                self.both(&path, Some(before), Ok(a), o);
                o.u32(data.len() as u32);
                o.u32(stable.min(2));
                o.0.extend(self.start);
            }
            8 => {
                let (dir, path) = self.child(q)?;
                let before = self.stat(&dir).ok();
                let how = q.u32()?;
                let (mut exec, mut size, mut number) = (None, None, None);
                if how == 2 {
                    number = Some(<[u8; 8]>::try_from(q.take(8)?).unwrap());
                } else {
                    (exec, size, _, _) = Self::wish(q)?;
                }
                let (path, a) = match self.find(&path) {
                    Ok((path, a)) => {
                        let n = self.number(&path);
                        let again = number.is_some_and(|x| *self.made.lock().unwrap() == Some((n, x)));
                        if how != 0 && !again {
                            return Err(No::Code(17));
                        }
                        if a.kind == Kind::Dir {
                            return Err(No::Code(21));
                        }
                        let a = match size {
                            Some(s) => self.with(n, &path, |_, e| e.resize(v, s))?,
                            None => a,
                        };
                        (path, a)
                    }
                    Err(Fault::NotFound) => {
                        let (e, a) = v.create(&path, exec == Some(true))?;
                        let n = self.number(&path);
                        let c = Change { edit: Some(e), dirty: false, last: Some(Instant::now()), gone: false };
                        let old = self.changes.lock().unwrap().insert(n, Arc::new(Mutex::new(c)));
                        if let Some(old) = old {
                            self.close(&mut old.lock().unwrap());
                        }
                        if let Some(x) = number {
                            *self.made.lock().unwrap() = Some((n, x));
                        }
                        (path, a)
                    }
                    Err(e) => return Err(e.into()),
                };
                self.made(&dir, before, &path, &a, o);
            }
            9 => {
                let (dir, path) = self.child(q)?;
                let before = self.stat(&dir).ok();
                let a = v.make_dir(&path)?;
                self.known.lock().unwrap().new_dir(&path);
                self.made(&dir, before, &path, &a, o);
            }
            // Links are only for what stays on this computer.
            5 => {
                let (_, path) = self.file(q)?;
                let to = v.read_link(&path)?;
                self.maybe(&path, self.stat(&path), o);
                o.bytes(to.as_os_str().as_encoded_bytes());
            }
            10 => {
                let (dir, path) = self.child(q)?;
                if v.here().is_none_or(|h| h.place(&path).is_none()) {
                    return Err(No::Code(NOT_SUPPORTED));
                }
                let before = self.stat(&dir).ok();
                // The attributes of the new link say nothing that counts here.
                Self::wish(q)?;
                let to = q.bytes()?.to_vec();
                let a = v.make_link(&path, std::os::unix::ffi::OsStrExt::from_bytes(&to[..]))?;
                self.made(&dir, before, &path, &a, o);
            }
            12 | 13 => {
                let (dir, path) = self.child(q)?;
                let before = self.stat(&dir).ok();
                let path = self.find(&path)?.0;
                self.settle(&path, true);
                match v.remove(&path, what == 13) {
                    Err(Fault::NotEmpty) if self.only_side(&path)? => v.remove(&path, true)?,
                    r => r?,
                }
                self.inodes.lock().unwrap().gone(&path);
                if what == 13 {
                    self.side.lock().unwrap().gone(&path);
                    self.known.lock().unwrap().forget(&path);
                    self.ours.lock().unwrap().remove(&path);
                }
                self.touch(&dir, before);
                self.both(&dir, before, self.stat(&dir), o);
            }
            14 => {
                let (dir, from) = self.child(q)?;
                let (dir2, to) = self.child(q)?;
                let before = (self.stat(&dir).ok(), self.stat(&dir2).ok());
                let from = self.find(&from)?.0;
                // An old file keeps its name. But a rename of a file to itself changes the case.
                let to = match self.find(&to) {
                    Ok((have, _)) if have != from => have,
                    _ => to,
                };
                self.settle(&from, false);
                self.settle(&to, false);
                v.rename(&from, &to, true)?;
                if from != to {
                    self.inodes.lock().unwrap().moved(&from, &to);
                    self.side.lock().unwrap().moved(&from, &to);
                }
                {
                    let mut k = self.known.lock().unwrap();
                    k.forget(&from);
                    k.forget(&to);
                    k.add(&to);
                }
                self.ours.lock().unwrap().clear();
                self.touch(&dir, before.0);
                self.touch(&dir2, before.1);
                self.both(&dir, before.0, self.stat(&dir), o);
                self.both(&dir2, before.1, self.stat(&dir2), o);
            }
            16 | 17 => self.list(what == 17, q, o)?,
            18 => {
                let (_, path) = self.file(q)?;
                self.maybe(&path, self.stat(&path), o);
                let (total, free) = self.space()?;
                for n in [total, free, free, 1 << 32, 1 << 32, 1 << 32] {
                    o.u64(n);
                }
                o.u32(0);
            }
            19 => {
                let (_, path) = self.file(q)?;
                self.maybe(&path, self.stat(&path), o);
                for n in [MOST, MOST, 4096, MOST, MOST, 4096, 128 * 1024] {
                    o.u32(n);
                }
                o.u64(1 << 62);
                o.time(1);
                // The same for all files, and one can set the time.
                o.u32(0x18);
            }
            20 => {
                let (_, path) = self.file(q)?;
                self.maybe(&path, self.stat(&path), o);
                // Links, the longest name, no short names, only the owner, no difference between
                // upper and lower case, but it stays as it is.
                for n in [1, 255, 1, 1, 1, 1] {
                    o.u32(n);
                }
            }
            21 => {
                let (n, path) = self.file(q)?;
                let before = self.stat(&path).ok();
                let c = self.changes.lock().unwrap().get(&n).cloned();
                if let Some(c) = c {
                    let mut c = c.lock().unwrap();
                    // As with the close of a program on Linux. The server writes to its disk soon after.
                    if let Some(e) = c.edit.clone() {
                        c.last = Some(Instant::now());
                        e.save(v, false)?;
                        c.dirty = false;
                    }
                }
                self.both(&path, before, self.stat(&path), o);
                o.0.extend(self.start);
            }
            // No links and no devices.
            _ => return Err(No::Code(NOT_SUPPORTED)),
        }
        Ok(())
    }

    /// The answer for something new.
    fn made(&self, dir: &str, before: Option<Attr>, path: &str, a: &Attr, o: &mut Out) {
        if !is_side(path) {
            self.known.lock().unwrap().add(path);
            self.touch(dir, before);
        }
        o.u32(1);
        o.bytes(&self.handle(self.number(path)));
        o.u32(1);
        self.attr(path, a, o);
        self.both(dir, before, self.stat(dir), o);
    }

    fn space(&self) -> Result<(u64, u64), Fault> {
        let mut s = self.space.lock().unwrap();
        if let Some((s, at)) = *s
            && at.elapsed() < SPACE
        {
            return Ok(s);
        }
        let new = self.vfs.space()?;
        *s = Some((new, Instant::now()));
        Ok(new)
    }

    /// The person sees an empty folder, but the server has files in it that only a Mac makes. This
    /// removes them. False: there is more.
    fn only_side(&self, dir: &str) -> Result<bool, Fault> {
        self.vfs.forget_all();
        let l = self.vfs.list(dir)?;
        if l.is_empty() || !l.iter().all(|e| e.attr.kind == Kind::File && is_side(&e.name)) {
            return Ok(false);
        }
        for e in l.iter() {
            self.vfs.remove(&join(dir, &e.name), false)?;
        }
        Ok(true)
    }

    /// Requests about the files that only this Mac needs. False: it is about something else.
    fn run_side(&self, what: u32, q: &In, o: &mut Out) -> Result<bool, No> {
        let q = &mut In(q.0);
        let (dir, path, to) = match what {
            2 | 6 | 7 | 21 => (None, self.file(q)?.1.to_string(), None),
            // The normal way tells what is wrong with the name.
            8 | 9 | 10 | 12 | 13 => match self.child(q) {
                Ok((d, p)) => (Some(d), p, None),
                Err(_) => return Ok(false),
            },
            14 => match (self.child(q), self.child(q)) {
                (Ok((d, p)), Ok(to)) => (Some(d), p, Some(to)),
                _ => return Ok(false),
            },
            _ => return Ok(false),
        };
        if !is_side(&path) && !to.as_ref().is_some_and(|t| is_side(&t.1)) {
            return Ok(false);
        }
        if !self.vfs.remote().can_write() && !matches!(what, 6 | 21) {
            return Err(No::Code(30));
        }
        let gone = No::Code(if dir.is_some() { 2 } else { STALE });
        let mut side = self.side.lock().unwrap();
        match what {
            2 => {
                let (_, size, time, _) = Self::wish(q)?;
                let before = side.attr(&path).ok_or(gone)?.1;
                if let Some(s) = size {
                    side.resize(&path, s)?;
                }
                if let Some(t) = time {
                    side.set_time(&path, t);
                }
                let after = side.attr(&path).ok_or(Fault::Stale).map(|f| f.1);
                self.both(&path, Some(before), after, o);
            }
            6 => {
                let (at, len) = (q.u64()?, q.u32()?.min(MOST));
                let a = side.attr(&path).ok_or(gone)?.1;
                let d = side.read(&path, at, len as usize);
                o.u32(1);
                self.attr(&path, &a, o);
                o.u32(d.len() as u32);
                o.u32((at + d.len() as u64 >= a.size) as u32);
                o.bytes(d);
            }
            7 => {
                let (at, _, _) = (q.u64()?, q.u32()?, q.u32()?);
                let data = q.bytes()?;
                let before = side.attr(&path).ok_or(gone)?.1;
                side.write(&path, at, data)?;
                let after = side.attr(&path).ok_or(Fault::Stale).map(|f| f.1);
                self.both(&path, Some(before), after, o);
                o.u32(data.len() as u32);
                o.u32(2);
                o.0.extend(self.start);
            }
            8 => {
                let dir = dir.unwrap();
                let how = q.u32()?;
                let number = if how == 2 { Some(<[u8; 8]>::try_from(q.take(8)?).unwrap()) } else { None };
                let size = if how == 2 { None } else { Self::wish(q)?.1 };
                if let Some((have, _)) = side.attr(&path) {
                    let again = number.is_some_and(|x| *self.made.lock().unwrap() == Some((self.number(&have), x)));
                    if how != 0 && !again {
                        return Err(No::Code(17));
                    }
                    if let Some(s) = size {
                        side.resize(&path, s)?;
                    }
                } else {
                    side.put(&path, vec![], crate::edit::time_now())?;
                    if let Some(x) = number {
                        *self.made.lock().unwrap() = Some((self.number(&path), x));
                    }
                }
                let (path, a) = side.attr(&path).ok_or(No::Code(STALE))?;
                drop(side);
                self.made(&dir, self.stat(&dir).ok(), &path, &a, o);
            }
            12 => {
                let dir = dir.unwrap();
                let (path, _) = side.attr(&path).ok_or(gone)?;
                side.gone(&path);
                drop(side);
                self.inodes.lock().unwrap().gone(&path);
                let a = self.stat(&dir);
                self.both(&dir, a.clone().ok(), a, o);
            }
            14 => {
                let (dir, (dir2, to)) = (dir.unwrap(), to.unwrap());
                let before = (self.stat(&dir).ok(), self.stat(&dir2).ok());
                if is_side(&path) {
                    let (from, a) = side.attr(&path).ok_or(gone)?;
                    if is_side(&to) {
                        side.moved(&from, &to);
                        drop(side);
                        self.inodes.lock().unwrap().moved(&from, &to);
                    } else {
                        // It gets a normal name, so it is a normal file from now on.
                        let d = side.read(&from, 0, a.size as usize).to_vec();
                        drop(side);
                        self.write_whole(&to, &d)?;
                        self.side.lock().unwrap().gone(&from);
                        self.inodes.lock().unwrap().gone(&from);
                        self.known.lock().unwrap().add(&to);
                    }
                } else {
                    // Some programs write to another name first.
                    drop(side);
                    let (from, _) = self.find(&path)?;
                    self.settle(&from, true);
                    let a = self.vfs.stat(&from)?;
                    if a.kind == Kind::Dir {
                        return Err(No::Code(13));
                    }
                    let d = self.read_whole(&from, a.size)?;
                    self.side.lock().unwrap().put(&to, d, a.mtime)?;
                    self.vfs.remove(&from, false)?;
                    self.inodes.lock().unwrap().moved(&from, &to);
                }
                self.touch(&dir, before.0);
                self.touch(&dir2, before.1);
                self.both(&dir, before.0, self.stat(&dir), o);
                self.both(&dir2, before.1, self.stat(&dir2), o);
            }
            21 => {
                let a = side.attr(&path).ok_or(gone)?.1;
                self.both(&path, Some(a), Ok(a), o);
                o.0.extend(self.start);
            }
            // No folders and no links with such a name.
            _ => return Err(No::Code(13)),
        }
        Ok(true)
    }

    fn write_whole(&self, path: &str, data: &[u8]) -> Result<(), Fault> {
        let v = &self.vfs;
        let e = match v.find(path) {
            Ok((path, _)) => {
                self.settle(&path, true);
                let e = v.edit(&path)?;
                e.resize(v, 0).map(|_| e)?
            }
            Err(Fault::NotFound) => v.create(path, false)?.0,
            Err(e) => return Err(e),
        };
        let r = e.write(v, Some(0), data);
        v.close(&e).and(r.map(drop))
    }

    fn read_whole(&self, path: &str, size: u64) -> Result<Vec<u8>, Fault> {
        let h = self.vfs.open(path)?;
        let mut d = vec![];
        while (d.len() as u64) < size {
            let p = self.vfs.read(&h, d.len() as u64, MOST)?;
            if p.is_empty() {
                break;
            }
            d.extend(p);
        }
        Ok(d)
    }

    fn list(&self, plus: bool, q: &mut In, o: &mut Out) -> Done {
        let (n, dir) = self.file(q)?;
        let (from, check) = (q.u64()?, <[u8; 8]>::try_from(q.take(8)?).unwrap());
        let mut most = q.u32()?;
        if plus {
            most = q.u32()?;
        }
        let most = most.min(MOST) as usize;
        let (check, all) = if from == 0 {
            let (check, mut l) = (lock::random(), self.vfs.list(&dir)?);
            // Files of other Macs. They mean nothing here.
            if l.iter().any(|e| is_side(&e.name)) {
                l = Arc::new(l.iter().filter(|e| !is_side(&e.name)).cloned().collect());
            }
            let mut lists = self.lists.lock().unwrap();
            if lists.len() >= 64 {
                lists.pop_front();
            }
            lists.push_back((n, check, l.clone()));
            (check, l)
        } else {
            let lists = self.lists.lock().unwrap();
            let l = lists.iter().find(|l| l.0 == n && l.1 == check).ok_or(No::Code(BAD_COOKIE))?;
            (check, l.2.clone())
        };
        let start = o.0.len();
        self.maybe(&dir, self.stat(&dir), o);
        o.0.extend(check);
        let empty = o.0.len();
        let up = dir.rsplit_once('/').map_or("", |p| p.0);
        let mut i = from as usize;
        while i < all.len() + 2 {
            let at = o.0.len();
            let (name, path) = match i {
                0 => (".", dir.to_string()),
                1 => ("..", up.to_string()),
                _ => (&*all[i - 2].name, join(&dir, &all[i - 2].name)),
            };
            let id = self.number(&path);
            o.u32(1);
            o.u64(id);
            o.bytes(name.as_bytes());
            i += 1;
            o.u64(i as u64);
            if plus {
                // The client asks for the attributes of `.` and `..` itself.
                if i > 2 {
                    o.u32(1);
                    self.attr(&path, &all[i - 3].attr, o);
                    o.u32(1);
                    o.bytes(&self.handle(id));
                } else {
                    o.u32(0);
                    o.u32(0);
                }
            }
            if o.0.len() - start + 16 > most {
                if at == empty {
                    return Err(No::Code(TOO_SMALL));
                }
                o.0.truncate(at);
                o.u32(0);
                o.u32(0);
                return Ok(());
            }
        }
        o.u32(0);
        o.u32(1);
        Ok(())
    }
}
