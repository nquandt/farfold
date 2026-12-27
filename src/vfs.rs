//! The share as the drivers see it: short caches for names, and blocks of file data in memory.
use crate::here::Here;
use crate::ignore::Rules;
use crate::client::Remote;
use crate::local::Local;
use crate::sync::Sync;
use crate::transport::Stop;
use crate::edit::{Edit, Part, Spot};
use crate::proto::*;
use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{OnceLock, Arc, Condvar, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

/// A change on the other computer shows after this time at most (plus the time of the system).
pub const FRESH: Duration = Duration::from_secs(1);
/// The same while the server tells us each change. Not for ever: some disks can change unseen.
const LIVE: Duration = Duration::from_secs(30);
pub const BLOCK: u64 = 512 * 1024;
const CACHE_BLOCKS: usize = 512; // 256 MB
const AHEAD: u64 = 16; // 8 MB
const FETCHERS: usize = 16;
const MAX_NAMES: usize = 200_000;

#[derive(Clone, PartialEq, Eq, Hash)]
struct BlockKey {
    path: Arc<str>,
    version: FileVersion,
    index: u64,
}

#[derive(Default)]
struct Block {
    data: Mutex<Option<Result<Arc<Vec<u8>>, Fault>>>,
    ready: Condvar,
}

impl Block {
    fn wait(&self) -> Result<Arc<Vec<u8>>, Fault> {
        let mut d = self.data.lock().unwrap();
        while d.is_none() {
            d = self.ready.wait(d).unwrap();
        }
        d.clone().unwrap()
    }
    fn set(&self, r: Result<Arc<Vec<u8>>, Fault>) {
        *self.data.lock().unwrap() = Some(r);
        self.ready.notify_all();
    }
}

#[derive(Default)]
struct Blocks {
    map: HashMap<BlockKey, (Arc<Block>, u64)>,
    clock: u64,
}

#[derive(Default)]
struct Names {
    attrs: HashMap<String, (Instant, Attr)>,
    /// Names that do not exist, in any upper and lower case.
    missing: HashMap<String, Instant>,
    lists: HashMap<String, (Instant, Arc<Vec<Entry>>)>,
    /// It grows with each change from here. An answer from before must not get in.
    age: u64,
    /// While changes wait, the lists of this computer answer. These are as the server has them, but
    /// for the changes from here.
    seen: HashSet<String>,
    /// When the others were asked for, and how long it took.
    asked: HashMap<String, (Instant, Duration)>,
    /// It grows with each news of the server.
    heard: u64,
}

enum Job {
    Get(BlockKey, Arc<Block>),
    Put(Part),
}

struct Inner {
    remote: Remote,
    blocks: Mutex<Blocks>,
    /// The most blocks in memory.
    most: usize,
    /// The copies on the disk of this computer.
    local: Option<Arc<Local>>,
}

pub struct Vfs {
    inner: Arc<Inner>,
    names: Mutex<Names>,
    jobs: Mutex<Sender<Job>>,
    edits: Mutex<Vec<Arc<Edit>>>,
    spots: Mutex<Vec<Weak<Spot>>>,
    /// Files that wait for the connection.
    unsaved: AtomicIsize,
    notes: Arc<Mutex<Vec<String>>>,
    live: AtomicBool,
    /// Who else wants to know about changes. True: anything can be different.
    hear: Mutex<Option<Sender<(bool, Vec<String>)>>>,
    pub sync: Sync,
    pub guard: crate::guard::Guard,
    /// What is only on this computer.
    here: OnceLock<Arc<Here>>,
    /// Someone changed the rules of the drive.
    rules_old: AtomicBool,
    /// The last known top folder and space. The drive stays there when the share is offline.
    root: Mutex<Attr>,
    space: Mutex<(u64, u64)>,
}

/// An open file. It knows what the reader will probably want next.
pub struct Handle {
    pub spot: Arc<Spot>,
    state: Mutex<HandleState>,
    /// The program that opened it, if the system says it.
    who: Option<String>,
    /// It is only on this computer.
    here: Option<std::fs::File>,
}
impl Handle {
    #[cfg_attr(windows, allow(dead_code))]
    pub fn is_here(&self) -> bool {
        self.here.is_some()
    }
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    pub fn by(mut self, who: Option<String>) -> Self {
        self.who = who;
        self
    }
}
struct HandleState {
    attr: Attr,
    next: u64,
    window: u64,
    /// The file was not all here at the first read.
    away: Option<bool>,
}

pub fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() { name.into() } else { format!("{dir}/{name}") }
}

impl Inner {
    fn fetch(&self, key: &BlockKey, block: &Block) {
        if let Some(d) = self.saved(key.version, key.index) {
            return block.set(d.map(Arc::new));
        }
        let r = self.remote.read(&key.path, key.version, key.index * BLOCK, BLOCK as u32).map(Arc::new);
        if let (Some(l), Ok(d)) = (&self.local, &r) {
            l.shelf.put(key.version, key.index, d);
        }
        if r.is_err() {
            // The next reader tries again.
            let mut b = self.blocks.lock().unwrap();
            if b.map.get(key).is_some_and(|(have, _)| std::ptr::eq(&**have, block)) {
                b.map.remove(key);
            }
        }
        block.set(r);
    }

    /// The bytes that are on this computer.
    fn saved(&self, version: FileVersion, index: u64) -> Option<Result<Vec<u8>, Fault>> {
        let l = self.local.as_ref()?;
        match l.stage_of(&version) {
            Some(s) => Some(s.read(index * BLOCK, BLOCK as usize).map_err(|e| Fault::Io(e.to_string()))),
            None => l.shelf.get(version, index).map(Ok),
        }
    }
}

impl Vfs {
    #[cfg(test)]
    pub fn new(remote: Remote) -> Self {
        Self::with(remote, None, CACHE_BLOCKS)
    }

    fn with(remote: Remote, local: Option<Arc<Local>>, most: usize) -> Self {
        let inner = Arc::new(Inner { remote, blocks: Default::default(), most, local });
        let (jobs, rx) = channel::<Job>();
        let rx: Arc<Mutex<Receiver<_>>> = Arc::new(Mutex::new(rx));
        for _ in 0..FETCHERS {
            let (rx, inner) = (rx.clone(), inner.clone());
            std::thread::spawn(move || {
                loop {
                    let job = rx.lock().unwrap().recv();
                    match job {
                        Ok(Job::Get(key, block)) => inner.fetch(&key, &block),
                        Ok(Job::Put(part)) => part.send(&inner.remote),
                        Err(_) => return,
                    }
                }
            });
        }
        let root = Attr { kind: Kind::Dir, size: 0, mtime: 0, exec: false, version: FileVersion([0; 16]) };
        Vfs {
            inner,
            names: Default::default(),
            jobs: Mutex::new(jobs),
            edits: Default::default(),
            spots: Default::default(),
            unsaved: AtomicIsize::new(0),
            notes: Default::default(),
            live: AtomicBool::new(false),
            hear: Default::default(),
            sync: Default::default(),
            guard: Default::default(),
            here: OnceLock::new(),
            rules_old: AtomicBool::new(true),
            root: Mutex::new(root),
            space: Mutex::new((1 << 40, 1 << 40)),
        }
    }

    /// The normal way for a drive: with a thread that tells the server which files are open.
    pub fn start(remote: Remote, local: Option<Arc<Local>>) -> Arc<Self> {
        Self::go(remote, local, CACHE_BLOCKS)
    }
    /// For the page of the server: it needs little memory, and has the files itself.
    #[cfg(target_os = "linux")]
    pub fn start_small(remote: Remote) -> Arc<Self> {
        Self::go(remote, None, 64)
    }
    fn go(remote: Remote, local: Option<Arc<Local>>, most: usize) -> Arc<Self> {
        let v = Arc::new(Self::with(remote, local.clone(), most));
        if let Some(l) = local {
            crate::sync::start(&v, l);
        }
        let weak = Arc::downgrade(&v);
        std::thread::spawn(move || {
            loop {
                for n in 0..60 {
                    std::thread::sleep(Duration::from_secs(1));
                    let Some(v) = weak.upgrade() else { return };
                    if n % 5 == 4 {
                        v.remote().trim();
                    }
                }
                let Some(v) = weak.upgrade() else { return };
                v.alive();
            }
        });
        let (weak, inner) = (Arc::downgrade(&v), v.inner.clone());
        std::thread::spawn(move || {
            let (mut epoch, mut since) = (0, 0);
            let w = weak.clone();
            let stop: Stop = Arc::new(move || w.strong_count() == 0);
            while !stop() {
                let _ = inner.remote.watch(epoch, since, stop.clone(), |n| {
                    (epoch, since) = (n.epoch, n.next);
                    if let Some(v) = weak.upgrade() {
                        v.news(n.all, &n.paths);
                        v.sync.news(n.all, &n.paths);
                        if let Some(h) = &*v.hear.lock().unwrap() {
                            let _ = h.send((n.all, n.paths));
                        }
                        v.live.store(n.epoch != 0, Ordering::SeqCst);
                    }
                });
                let Some(v) = weak.upgrade() else { return };
                v.live.store(false, Ordering::SeqCst);
                drop(v);
                std::thread::sleep(Duration::from_millis(500));
            }
        });
        v
    }

    #[cfg_attr(not(any(windows, test)), allow(dead_code))]
    pub fn hear(&self) -> Receiver<(bool, Vec<String>)> {
        let (tx, rx) = channel();
        *self.hear.lock().unwrap() = Some(tx);
        rx
    }

    pub fn here(&self) -> Option<&Arc<Here>> {
        self.here.get()
    }

    /// From now on, what the rules name stays on this computer, in `dir`. Not for a drive with a
    /// password: the files in `dir` are not encrypted.
    pub fn stay_here(self: &Arc<Self>, dir: &std::path::Path) -> std::io::Result<()> {
        let h = Arc::new(Here::open(dir)?);
        let saved = dir.join("rules.txt");
        let mut texts = (std::fs::read_to_string(&saved).unwrap_or_default(), String::new());
        *h.rules.write().unwrap() = Rules::new(&[&texts.0]).0;
        if self.here.set(h).is_err() {
            return Ok(());
        }
        self.load_rules(&mut texts, &saved);
        let weak = Arc::downgrade(self);
        std::thread::spawn(move || {
            for n in 1.. {
                std::thread::sleep(Duration::from_secs(1));
                let Some(v) = weak.upgrade() else { return };
                if n % 60 == 0 || v.rules_old.load(Ordering::SeqCst) {
                    v.load_rules(&mut texts, &saved);
                }
            }
        });
        Ok(())
    }

    fn load_rules(&self, texts: &mut (String, String), saved: &std::path::Path) {
        self.rules_old.store(false, Ordering::SeqCst);
        let old = texts.clone();
        match self.remote().ignore() {
            Ok(t) => texts.0 = t,
            // An older server, or no connection: the last list stays.
            Err(_) => self.rules_old.store(texts.0.is_empty() && !self.is_live(), Ordering::SeqCst),
        }
        let own = self.open(crate::ignore::FILE).and_then(|h| self.read(&h, 0, 256 << 10));
        match own {
            Ok(b) => texts.1 = String::from_utf8_lossy(&b).into(),
            Err(Fault::NotFound) => texts.1.clear(),
            Err(_) => {}
        }
        if *texts == old {
            return;
        }
        let (rules, bad) = Rules::new(&[&texts.0, &texts.1]);
        for b in bad {
            self.note(format!("{}: {b}", crate::ignore::FILE));
        }
        if let Some(h) = self.here() {
            *h.rules.write().unwrap() = rules;
        }
        let _ = std::fs::write(saved, &texts.0);
    }

    /// The server tells us each change now.
    pub fn is_live(&self) -> bool {
        self.live.load(Ordering::SeqCst)
    }
    fn fresh(&self) -> Duration {
        if self.is_live() { LIVE } else { FRESH }
    }

    /// Changes from other computers and programs, and also our own.
    pub fn news(&self, all: bool, paths: &[String]) {
        if all || paths.iter().any(|p| p == crate::ignore::FILE) {
            self.rules_old.store(true, Ordering::SeqCst);
        }
        if all {
            return self.forget_all();
        }
        if paths.is_empty() {
            return;
        }
        let mut n = self.names.lock().unwrap();
        n.age += 1;
        n.missing.clear();
        for p in paths {
            let (p, whole) = p.strip_suffix('/').map_or((p.as_str(), false), |p| (p, true));
            let dir = p.rsplit_once('/').map_or("", |p| p.0);
            n.attrs.remove(p);
            n.attrs.remove(dir);
            n.lists.remove(dir);
            n.heard += 1;
            n.seen.remove(dir);
            if whole {
                let below = format!("{p}/");
                n.attrs.retain(|k, _| !k.starts_with(&below));
                n.lists.retain(|k, _| k != p && !k.starts_with(&below));
                n.seen.retain(|k| k != p && !k.starts_with(&below));
            }
        }
    }

    pub fn local(&self) -> Option<&Local> {
        self.inner.local.as_deref()
    }
    /// Bytes of an older version, in one block.
    pub fn old_bytes(&self, path: &str, version: FileVersion, at: u64, len: u32) -> Result<Vec<u8>, Fault> {
        match self.inner.saved(version, at / BLOCK) {
            Some(d) => {
                let d = d?;
                let from = (at % BLOCK) as usize;
                Ok(d.get(from..(from + len as usize).min(d.len())).unwrap_or(&[]).to_vec())
            }
            None => self.inner.remote.read(path, version, at, len),
        }
    }
    /// The same, only if they are on this computer.
    pub fn here_bytes(&self, version: FileVersion, at: u64, len: u32) -> Option<Vec<u8>> {
        let d = self.inner.saved(version, at / BLOCK)?.ok()?;
        let from = (at % BLOCK) as usize;
        d.get(from..(from + len as usize).min(d.len())).map(<[u8]>::to_vec)
    }
    /// Brings the news of other computers into the list that this computer has, while its own changes
    /// wait. False: the list can be old.
    fn renew(&self, l: &Local, dir: &str) -> bool {
        if !self.is_live() {
            return true;
        }
        // A folder that only this computer has.
        let Some(dir) = l.real_dir(dir) else { return true };
        let heard = {
            let mut n = self.names.lock().unwrap();
            if n.seen.contains(&dir) {
                return true;
            }
            // Our own changes are news too. A long list must not come again for each of them.
            if n.asked.get(&dir).is_some_and(|(at, long)| at.elapsed() < Duration::from_millis(500).max(*long * 10)) {
                return false;
            }
            if n.asked.len() > 1000 {
                n.asked.clear();
            }
            n.asked.insert(dir.clone(), (Instant::now(), Duration::ZERO));
            n.heard
        };
        let (start, age) = (Instant::now(), l.age());
        let ok = self.inner.remote.list(&dir).is_ok_and(|new| l.save_list(&dir, &Arc::new(new), age));
        let mut n = self.names.lock().unwrap();
        n.asked.insert(dir.clone(), (Instant::now(), start.elapsed()));
        let ok = ok && n.heard == heard;
        if ok {
            n.seen.insert(dir);
        }
        ok
    }

    /// The answer of this computer, if changes wait here or if the server is not there. `dir`: the
    /// folder that it is about. False: do not keep the answer.
    fn known<T>(&self, dir: &str, there: impl FnOnce() -> Result<T, Fault>, here: impl Fn(&Local) -> Result<T, Fault>) -> (Result<T, Fault>, bool) {
        let Some(l) = self.local() else { return (there(), true) };
        if l.pending() > 0 {
            let sure = self.renew(l, dir);
            match here(l) {
                Err(Fault::Offline(_)) => return (there(), true),
                r => return (r, sure),
            }
        }
        let r = match there() {
            Err(e @ Fault::Offline(_)) => match here(l) {
                Err(Fault::Offline(_)) => Err(e),
                r => r,
            },
            r => r,
        };
        (r, true)
    }

    pub fn remote(&self) -> &Remote {
        &self.inner.remote
    }
    pub fn send_part(&self, p: Part) {
        let _ = self.jobs.lock().unwrap().send(Job::Put(p));
    }
    pub fn edits(&self) -> MutexGuard<'_, Vec<Arc<Edit>>> {
        self.edits.lock().unwrap()
    }
    pub fn edit_at(&self, path: &str) -> Option<Arc<Edit>> {
        self.edits().iter().find(|e| &*e.path() == path && !e.is_gone()).cloned()
    }
    pub fn wait_end(&self, e: &Arc<Edit>) {
        let start = Instant::now();
        while self.edits().iter().any(|x| Arc::ptr_eq(x, e)) && start.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    pub fn unsaved(&self, n: isize) {
        self.unsaved.fetch_add(n, Ordering::Relaxed);
    }
    /// At the end of the program: gives the last files some time.
    pub fn wait_saved(&self, long: Duration) {
        let start = Instant::now();
        while self.unsaved.load(Ordering::Relaxed) > 0 && start.elapsed() < long {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    /// The changed files that wait for the server.
    pub fn waiting(&self) -> isize {
        self.unsaved.load(Ordering::Relaxed) + self.local().map_or(0, |l| l.pending() as isize)
    }
    /// Things that the person should know.
    pub fn notes(&self) -> Arc<Mutex<Vec<String>>> {
        self.notes.clone()
    }
    pub fn note(&self, text: String) {
        log!("{text}");
        let mut n = self.notes.lock().unwrap();
        n.push(text);
        if n.len() > 20 {
            n.remove(0);
        }
    }

    /// The problem of this note is over.
    pub fn not_any_more(&self, text: &str) {
        self.notes.lock().unwrap().retain(|n| n != text);
    }

    pub fn spot(&self, path: &str) -> Arc<Spot> {
        let s = Arc::new(Mutex::new(Arc::from(path)));
        let mut all = self.spots.lock().unwrap();
        if all.len() == all.capacity() {
            all.retain(|w| w.strong_count() > 0);
        }
        all.push(Arc::downgrade(&s));
        s
    }
    pub fn move_spots(&self, from: &str, to: &str) {
        for s in self.spots.lock().unwrap().iter().filter_map(|w| w.upgrade()) {
            let mut p = s.lock().unwrap();
            if let Some(rest) = p.strip_prefix(from)
                && (rest.is_empty() || rest.starts_with('/'))
            {
                *p = format!("{to}{rest}").into();
            }
        }
    }

    /// After a change from here: the old answers are wrong.
    pub fn changed(&self, path: &str, now: Option<Attr>) {
        let mut n = self.names.lock().unwrap();
        n.age += 1;
        n.missing.clear();
        n.attrs.remove(path);
        n.lists.remove(path.rsplit_once('/').map_or("", |p| p.0));
        if let Some(a) = now {
            n.attrs.insert(path.into(), (Instant::now(), a));
        }
    }
    /// A file has this name now. An old one can have it with other upper and lower case, and the
    /// server keeps that name. So the next question about it goes to the server.
    pub fn renamed_to(&self, to: &str) {
        self.changed(to, None);
        self.names.lock().unwrap().attrs.retain(|p, _| p.len() != to.len() || !p.eq_ignore_ascii_case(to));
    }
    pub fn forget_all(&self) {
        let mut n = self.names.lock().unwrap();
        n.age += 1;
        n.missing.clear();
        n.attrs.clear();
        n.lists.clear();
        n.heard += 1;
        n.seen.clear();
    }

    pub fn space(&self) -> Result<(u64, u64), Fault> {
        let mut last = self.space.lock().unwrap();
        match self.inner.remote.space() {
            Ok(s) => *last = s,
            Err(Fault::Offline(_) | Fault::NoAccess) => {}
            Err(e) => return Err(e),
        }
        Ok(*last)
    }

    pub fn stat(&self, path: &str) -> Result<Attr, Fault> {
        self.find(path).map(|f| f.1)
    }

    /// The real path for any upper and lower case, and the attributes.
    pub fn find(&self, path: &str) -> Result<(String, Attr), Fault> {
        self.steady(|| self.find_once(path))
    }

    /// While a change ends, its file is for a moment not in `edits` and not in the answer
    /// that the server gave before. Then ask again.
    fn steady<T>(&self, f: impl Fn() -> Result<T, Fault>) -> Result<T, Fault> {
        let mut n = 0;
        loop {
            let age = self.names.lock().unwrap().age;
            let r = f();
            n += 1;
            if n == 10 || self.names.lock().unwrap().age == age {
                return r;
            }
        }
    }

    fn find_once(&self, path: &str) -> Result<(String, Attr), Fault> {
        if let Some(r) = self.here().and_then(|h| h.find(path)) {
            return r;
        }
        if let Some(a) = self.edit_at(path).and_then(|e| e.attr()) {
            return Ok((path.into(), a));
        }
        {
            let n = self.names.lock().unwrap();
            if let Some((at, r)) = n.attrs.get(path)
                && at.elapsed() < self.fresh()
            {
                return Ok((path.into(), *r));
            }
            if n.missing.get(path).is_some_and(|at| at.elapsed() < self.fresh()) {
                return Err(Fault::NotFound);
            }
        }
        let (real, a) = self.find_now(path)?;
        // A program can change it, under its real name.
        let a = self.edit_at(&real).and_then(|e| e.attr()).unwrap_or(a);
        Ok((real, a))
    }

    fn find_now(&self, path: &str) -> Result<(String, Attr), Fault> {
        let age = self.names.lock().unwrap().age;
        let (r, sure) = if path.is_empty() {
            (self.inner.remote.find(path), true)
        } else {
            self.known(path.rsplit_once('/').map_or("", |p| p.0), || self.inner.remote.find(path), |l| l.find(path).map(|(real, a)| (a, (real != path).then_some(real))))
        };
        if path.is_empty() {
            let mut root = self.root.lock().unwrap();
            match &r {
                Ok((a, _)) => *root = *a,
                Err(Fault::Offline(_) | Fault::NoAccess) => return Ok((String::new(), *root)),
                Err(_) => {}
            }
        }
        let mut n = self.names.lock().unwrap();
        let same_age = n.age == age && sure;
        n.trim(self.fresh());
        match r {
            Ok((a, name)) => {
                let real = name.unwrap_or_else(|| path.into());
                if same_age {
                    n.attrs.insert(real.clone(), (Instant::now(), a));
                }
                Ok((real, a))
            }
            Err(e) => {
                if same_age && e == Fault::NotFound {
                    n.missing.insert(path.into(), Instant::now());
                }
                Err(e)
            }
        }
    }

    /// The list also gives the attributes, so the system does not ask for each file.
    pub fn list(&self, path: &str) -> Result<Arc<Vec<Entry>>, Fault> {
        self.steady(|| self.list_once(path))
    }

    fn list_once(&self, path: &str) -> Result<Arc<Vec<Entry>>, Fault> {
        if let Some(r) = self.here().and_then(|h| h.list(path)) {
            return r.map(Arc::new);
        }
        let mut l = self.list_saved(path)?;
        let own = self.here().map(|h| h.beside(path)).unwrap_or_default();
        if !own.is_empty() {
            let all = Arc::make_mut(&mut l);
            all.retain(|e| !own.iter().any(|o| name_key(&o.name) == name_key(&e.name)));
            all.extend(own);
            all.sort_by(|a, b| a.name.cmp(&b.name));
        }
        // The files that programs change now.
        let mut open = Vec::new();
        for e in self.edits().iter() {
            let p = e.path();
            let (dir, name) = p.rsplit_once('/').unwrap_or(("", &p));
            if dir == path
                && let Some(a) = e.attr()
            {
                open.push((name.to_string(), a));
            }
        }
        if open.is_empty() {
            return Ok(l);
        }
        let mut l = (*l).clone();
        for (name, a) in open {
            if let Some(e) = l.iter_mut().find(|e| e.name == name) {
                e.attr = a;
            }
        }
        Ok(Arc::new(l))
    }

    fn list_saved(&self, path: &str) -> Result<Arc<Vec<Entry>>, Fault> {
        if let Some((at, l)) = self.names.lock().unwrap().lists.get(path)
            && at.elapsed() < self.fresh()
        {
            return Ok(l.clone());
        }
        let age = self.names.lock().unwrap().age;
        let (l, sure) = self.known(
            path,
            || {
                let heard = self.names.lock().unwrap().heard;
                let before = self.local().map(|l| l.age());
                let new = Arc::new(self.inner.remote.list(path)?);
                if let (Some(l), Some(age)) = (self.local(), before) {
                    let ok = l.save_list(path, &new, age);
                    let mut n = self.names.lock().unwrap();
                    if ok && n.heard == heard && self.is_live() {
                        n.seen.insert(path.into());
                    }
                }
                Ok(new)
            },
            |l| l.list(path),
        );
        let l = l?;
        self.way(path);
        let now = Instant::now();
        let mut n = self.names.lock().unwrap();
        if n.age != age || !sure {
            return Ok(l);
        }
        n.trim(self.fresh());
        for e in l.iter() {
            n.attrs.insert(join(path, &e.name), (now, e.attr));
        }
        n.lists.insert(path.into(), (now, l.clone()));
        Ok(l)
    }

    /// A program uses this folder. It must be able to come back here without the server.
    pub fn way(&self, dir: &str) {
        if let Some(l) = self.local()
            && l.pending() == 0
            && !l.knows_way(dir)
        {
            self.sync.learn(dir);
        }
    }

    /// Windows writes late, and then nobody hears of an error. So look at the open: can the change
    /// of this file work, with the server or without it?
    #[cfg_attr(not(any(windows, test)), allow(dead_code))]
    pub fn can_change(&self, path: &str, a: &Attr) -> Result<(), Fault> {
        let Some(l) = self.local() else { return Ok(()) };
        let there = |i| l.stage_of(&a.version).is_some() || l.shelf.get(a.version, i).is_some();
        if (l.pending() == 0 && self.is_live()) || self.edit_at(path).is_some() || (0..a.size.div_ceil(BLOCK)).all(there) {
            return Ok(());
        }
        self.inner.remote.find(path).map(drop)
    }

    pub fn open(&self, path: &str) -> Result<Handle, Fault> {
        let attr = self.stat(path)?;
        let here = self.here().and_then(|h| h.open_file(path, false)).transpose()?;
        if here.is_none() {
            self.way(path.rsplit_once('/').map_or("", |p| p.0));
        }
        Ok(Handle {
            spot: self.spot(path),
            state: Mutex::new(HandleState { attr, next: 0, window: 1, away: None }),
            who: None,
            here,
        })
    }

    #[cfg(test)]
    pub fn ahead(&self, h: &Handle) -> u64 {
        h.state.lock().unwrap().window
    }

    pub fn read(&self, h: &Handle, offset: u64, len: u32) -> Result<Vec<u8>, Fault> {
        if let Some(f) = &h.here {
            return crate::here::read(f, offset, len);
        }
        for n in 0..8 {
            let path = h.spot.lock().unwrap().clone();
            if let Some(e) = self.edit_at(&path)
                && let Some(r) = e.read(self, offset, len)
            {
                // The last program closed it at the same time. Then read the saved file.
                if r == Err(Fault::Lost) && e.ends() {
                    self.wait_end(&e);
                    continue;
                }
                return r;
            }
            let (attr, ahead) = {
                let mut s = h.state.lock().unwrap();
                // The system sends the parts of one long read in any order.
                if offset.abs_diff(s.next) <= 2 * BLOCK {
                    // After a jump it is 0, and must grow again.
                    s.window = (s.window * 2).clamp(1, AHEAD);
                } else {
                    s.window = 0;
                }
                s.next = offset + len as u64;
                (s.attr, s.window)
            };
            if let Some(who) = &h.who
                && offset < attr.size
                && *h.state.lock().unwrap().away.get_or_insert_with(|| !self.is_here(&attr))
                && !self.guard.may(who, &path, (attr.size - offset).min(len as u64))
            {
                return Err(Fault::TooMuch);
            }
            match self.read_version(&path, attr, offset, len, ahead) {
                // The file changed after the open. Go on with the new content, as SMB does.
                Err(Fault::Stale) => {
                    // Its save can be on the way to the server just now.
                    if n > 0 {
                        std::thread::sleep(Duration::from_millis(10 << n));
                    }
                    let new = self.find_now(&path)?.1;
                    h.state.lock().unwrap().attr = new;
                }
                r => return r,
            }
        }
        Err(Fault::Io("the file changes too fast to read it".into()))
    }

    /// True if this computer has all of the file.
    pub fn is_here(&self, a: &Attr) -> bool {
        self.local().is_some_and(|l| l.stage_of(&a.version).is_some() || l.shelf.how_much(a.version, a.size.div_ceil(BLOCK)) == 2)
    }

    /// Bytes of one version, with a good speed for long reads.
    #[cfg_attr(not(any(windows, test)), allow(dead_code))]
    pub fn read_of(&self, path: &str, mut attr: Attr, offset: u64, len: u32) -> Result<Vec<u8>, Fault> {
        if let Some(l) = self.local() {
            attr.version = l.shelf.newest(attr.version);
        }
        self.read_version(&path.into(), attr, offset, len, AHEAD)
    }

    fn read_version(&self, path: &Arc<str>, attr: Attr, offset: u64, len: u32, ahead: u64) -> Result<Vec<u8>, Fault> {
        let end = (offset + len as u64).min(attr.size);
        if offset >= end {
            return Ok(Vec::new());
        }
        let (first, last) = (offset / BLOCK, (end - 1) / BLOCK);
        let file_last = (attr.size - 1) / BLOCK;
        let key = |index| BlockKey { path: path.clone(), version: attr.version, index };
        // Start all blocks before the wait for the first one.
        let (mut mine, mut want) = (None, Vec::new());
        for i in first..=(last + ahead).min(file_last) {
            let (block, new) = self.block(key(i));
            if new {
                if i == first {
                    mine = Some(block.clone());
                } else {
                    let _ = self.jobs.lock().unwrap().send(Job::Get(key(i), block.clone()));
                }
            }
            if i <= last {
                want.push(block);
            }
        }
        if let Some(b) = mine {
            self.inner.fetch(&key(first), &b);
        }
        let mut out = Vec::with_capacity((end - offset) as usize);
        for (i, block) in (first..).zip(want) {
            let data = block.wait()?;
            let from = offset.saturating_sub(i * BLOCK) as usize;
            let to = ((end - i * BLOCK).min(BLOCK) as usize).min(data.len());
            if from >= to {
                return Err(Fault::Io("the share sent less than the file has".into()));
            }
            out.extend_from_slice(&data[from..to]);
        }
        Ok(out)
    }

    /// The block, and true if the caller must fetch it.
    fn block(&self, key: BlockKey) -> (Arc<Block>, bool) {
        let mut b = self.inner.blocks.lock().unwrap();
        b.clock += 1;
        let now = b.clock;
        if let Some((block, used)) = b.map.get_mut(&key) {
            *used = now;
            return (block.clone(), false);
        }
        if b.map.len() >= self.inner.most {
            // A reader that still waits for a block has its own reference to it.
            let mut ages: Vec<u64> = b.map.values().map(|v| v.1).collect();
            let n = ages.len() / 8;
            let limit = *ages.select_nth_unstable(n).1;
            b.map.retain(|_, v| v.1 > limit);
        }
        let block = Arc::new(Block::default());
        b.map.insert(key, (block.clone(), now));
        (block, true)
    }
}

impl Names {
    fn trim(&mut self, fresh: Duration) {
        if self.attrs.len() > MAX_NAMES {
            self.attrs.retain(|_, v| v.0.elapsed() < fresh);
            // They can all be fresh.
            if self.attrs.len() > MAX_NAMES {
                self.attrs.clear();
            }
        }
        if self.missing.len() > MAX_NAMES {
            self.missing.clear();
        }
        if self.lists.len() > 256 {
            self.lists.retain(|_, v| v.0.elapsed() < fresh);
            if self.lists.len() > 256 {
                self.lists.clear();
            }
        }
    }
}
