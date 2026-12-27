//! Two threads of a drive. One brings the changes that wait to the server. The other one keeps
//! the lists of folders new, and the folders that the person wants to have on this computer.
use crate::edit::new_id;
use crate::local::{Job, Local, Put};
use crate::proto::*;
use crate::vfs::{BLOCK, Vfs, join};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

const PART: u64 = MAX_READ as u64;
/// Streams for the changes, and for the kept folders. The programs need some too.
const HANDS: usize = 4;
/// Small files that go to the server at the same time.
const TOGETHER: usize = 12;

/// How far the kept folders are.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Keeping {
    pub files: u64,
    pub bytes: u64,
    /// The bytes that are on this computer.
    pub here: u64,
    /// All of it is here, as far as we know.
    pub done: bool,
    pub problem: Option<String>,
}

#[derive(Default)]
pub struct Sync {
    now: Mutex<Work>,
    wake: Condvar,
    /// How long the lists took since the last rest, in microseconds.
    lists: AtomicU64,
}
#[derive(Default)]
struct Work {
    keep: Vec<String>,
    full: bool,
    /// Folders with a change. With `/` at the end: and everything in it.
    dirty: BTreeSet<String>,
    /// Folders that are new for this computer.
    learn: BTreeSet<String>,
    state: Keeping,
    /// The parts of large files that the server has already, for the next try.
    sent: HashMap<Id, BTreeSet<u64>>,
}

pub fn inside(path: &str, keep: &str) -> bool {
    keep.is_empty() || path.strip_prefix(keep).is_some_and(|r| r.is_empty() || r.starts_with('/'))
}

impl Sync {
    pub fn set_keep(&self, keep: Vec<String>) {
        let mut n = self.now.lock().unwrap();
        if n.keep != keep {
            n.keep = keep;
            n.full = true;
            n.state.done = false;
            self.wake.notify_all();
        }
    }
    pub fn learn(&self, dir: &str) {
        let mut n = self.now.lock().unwrap();
        for (i, _) in dir.match_indices('/') {
            n.learn.insert(dir[..i].into());
        }
        n.learn.insert(String::new());
        n.learn.insert(dir.into());
        self.wake.notify_all();
    }
    pub fn state(&self) -> Option<Keeping> {
        let n = self.now.lock().unwrap();
        (!n.keep.is_empty()).then(|| n.state.clone())
    }
    pub fn news(&self, all: bool, paths: &[String]) {
        let mut n = self.now.lock().unwrap();
        n.full |= all;
        for p in paths {
            if let Some(d) = p.strip_suffix('/') {
                n.dirty.insert(format!("{d}/"));
            }
            let p = p.trim_end_matches('/');
            n.dirty.insert(p.rsplit_once('/').map_or("", |p| p.0).into());
        }
        // Too many: look at everything one time.
        if n.dirty.len() > 20_000 {
            n.dirty.clear();
            n.full = true;
        }
        self.wake.notify_all();
    }
}

pub fn start(v: &Arc<Vfs>, l: Arc<Local>) {
    let (weak, l2) = (Arc::downgrade(v), l.clone());
    std::thread::spawn(move || sender(&weak, &l2));
    let weak = Arc::downgrade(v);
    std::thread::spawn(move || keeper(&weak, &l));
}

// ---- the changes ----

/// Jobs that the server did, but that are maybe not on its disk. A power cut there would lose them, so
/// they and their bytes stay here until the server says that it stored them.
#[derive(Default)]
struct Held {
    jobs: Vec<(i64, Moved, String)>,
    bytes: u64,
    since: Option<Instant>,
    /// The `run` of the server before these jobs. The inner `None`: an old server, that cannot say it.
    run: Option<Option<Id>>,
}
/// Then farfold asks for the disk also if there is more to send. It takes a second or more.
const HELD: (usize, u64, Duration) = (500, 512 << 20, Duration::from_secs(5));

impl Held {
    fn full(&self) -> bool {
        self.jobs.len() >= HELD.0 || self.bytes >= HELD.1 || self.since.is_some_and(|s| s.elapsed() > HELD.2)
    }
    fn put_back(&mut self, l: &Local) {
        self.jobs.drain(..).for_each(|j| l.put_back(j.0));
        (self.bytes, self.since) = (0, None);
    }
    fn store(&mut self, v: &Arc<Vfs>, l: &Local) -> Result<(), Fault> {
        let now = match v.remote().store() {
            Ok(r) => Some(r),
            // Maybe it works later, and then nothing has to go again.
            Err(f @ Fault::Offline(_)) => return Err(f),
            Err(f) => {
                self.put_back(l);
                return Err(f);
            }
        };
        if self.run != now {
            if !self.jobs.is_empty() {
                log!("the server started again. {} changes go to it one more time", self.jobs.len());
            }
            self.run = now;
            self.put_back(l);
            return Ok(());
        }
        (self.bytes, self.since) = (0, None);
        let mut paths = vec![];
        while let Some((n, moved, path)) = self.jobs.pop() {
            if let Err(e) = l.done(n, moved) {
                l.put_back(n);
                self.put_back(l);
                return Err(e);
            }
            paths.push(path);
        }
        if l.pending() == 0 && !paths.is_empty() {
            v.forget_all();
            v.sync.news(false, &paths);
        }
        Ok(())
    }
}

fn sender(weak: &Weak<Vfs>, l: &Local) {
    let mut told: Option<String> = None;
    let mut held = Held::default();
    loop {
        if l.pending() == 0 {
            l.wait(Duration::from_secs(1));
        }
        let Some(v) = weak.upgrade() else { return };
        if l.pending() == 0 {
            continue;
        }
        let mut bad = Mutex::new(None);
        let jobs = if held.full() || held.run.is_none() { vec![] } else { l.next() };
        if jobs.is_empty() {
            if let Err(e) = held.store(&v, l) {
                *bad.get_mut().unwrap() = Some((e, "a change".to_string()));
            }
        } else {
            let (next, sent) = (AtomicUsize::new(0), Mutex::new(vec![]));
            std::thread::scope(|t| {
                for _ in 0..TOGETHER.min(jobs.len()) {
                    t.spawn(|| {
                        while let Some((n, job)) = jobs.get(next.fetch_add(1, Ordering::Relaxed)) {
                            if bad.lock().unwrap().is_some() {
                                l.put_back(*n);
                                continue;
                            }
                            match send(&v, l, *n, job) {
                                Ok(moved) => sent.lock().unwrap().push((*n, moved, job.path().to_string())),
                                Err(e) => {
                                    l.put_back(*n);
                                    bad.lock().unwrap().get_or_insert((e, job.path().to_string()));
                                }
                            }
                        }
                    });
                }
            });
            held.jobs.append(&mut sent.into_inner().unwrap());
            held.bytes += jobs.iter().map(|j| if let Job::Put(p) = &j.1 { p.size } else { 0 }).sum::<u64>();
            held.since.get_or_insert_with(Instant::now);
        }
        let Some((e, path)) = bad.into_inner().unwrap() else {
            if let Some(t) = told.take() {
                v.not_any_more(&t);
            }
            continue;
        };
        let text = format!("{path} cannot go to the server now: {e}. It stays on this computer, and farfold tries again");
        let quiet = matches!(e, Fault::Offline(_) | Fault::Lost);
        if !quiet && told.as_ref() != Some(&text) {
            v.note(text.clone());
            if let Some(t) = told.replace(text) {
                v.not_any_more(&t);
            }
        }
        drop(v);
        std::thread::sleep(Duration::from_millis(if quiet { 500 } else { 5000 }));
    }
}

type Moved = Option<(FileVersion, FileVersion)>;

/// Only for a fault that can go away. All others end here, with a note.
fn send(v: &Arc<Vfs>, l: &Local, n: i64, job: &Job) -> Result<Moved, Fault> {
    let r = v.remote();
    let later = |f: &Fault| matches!(f, Fault::Offline(_) | Fault::Lost | Fault::Full | Fault::NoAccess | Fault::ReadOnly | Fault::BadVersion | Fault::Io(_));
    let version_of = |path: &str| -> Result<Option<FileVersion>, Fault> {
        match r.find(path) {
            Ok((a, _)) => Ok(Some(a.version)),
            Err(f @ Fault::Offline(_)) => Err(f),
            Err(_) => Ok(None),
        }
    };
    // Another computer can have changed the file before. Then the new version is not the content that
    // this computer knows, and a later change from here must not replace it.
    let same = |old: FileVersion, was: FileVersion, new: FileVersion| (l.shelf.newest(old) == was).then_some((old, new));
    match job {
        Job::Put(p) => return put(v, l, n, p),
        Job::MakeDir { path } => match r.change(Request::MakeDir { op: new_id(), path: path.clone() }) {
            Ok(_) | Err(Fault::Exists) => {}
            Err(Fault::NotFound | Fault::NotADirectory) => parents(v, &join(path, "x"))?,
            Err(f) if later(&f) => return Err(f),
            Err(f) => v.note(format!("the new folder {path} is not on the server: {f}")),
        },
        Job::Rename { from, to, replace, version } => {
            let mut done = r.change(Request::Rename { op: new_id(), from: from.clone(), to: to.clone(), replace: *replace });
            if done.as_ref().is_err_and(|f| *f == Fault::NotFound) && version_of(from)?.is_some() {
                parents(v, to)?;
                done = r.change(Request::Rename { op: new_id(), from: from.clone(), to: to.clone(), replace: *replace });
            }
            match done {
                Ok(Response::Changed { attr, was }) => {
                    l.shelf.renew(was, attr.version, attr.size.div_ceil(BLOCK));
                    return Ok(version.and_then(|old| same(old, was, attr.version)));
                }
                Ok(_) => {}
                // It is there already, if the answer got lost. Is it our file?
                Err(Fault::NotFound) if version_of(to)?.is_some() => {
                    if let (Some(old), Ok((a, _))) = (*version, r.find(to))
                        && l.find(to).is_ok_and(|(_, h)| h.version == old && (h.size, h.mtime) == (a.size, a.mtime))
                    {
                        return Ok(Some((old, a.version)));
                    }
                }
                Err(f) if later(&f) => return Err(f),
                Err(f) => v.note(format!("{from} did not get the new name {to}: {f}. Another computer changed it")),
            }
        }
        Job::Remove { path, dir, version, mine } => match r.change(Request::Remove { op: new_id(), path: path.clone(), dir: *dir, version: *version, mine: mine.clone() }) {
            Ok(_) | Err(Fault::NotFound) => {}
            Err(f) if later(&f) => return Err(f),
            Err(Fault::Stale | Fault::NotEmpty) => v.note(format!("{path} is not deleted: another computer changed it in the meantime")),
            Err(f) => v.note(format!("{path} is not deleted: {f}")),
        },
        Job::Set { path, mtime, exec, version } => match r.change(Request::Set { path: path.clone(), mtime: *mtime, exec: *exec }) {
            Ok(Response::Changed { attr, was }) => {
                l.shelf.renew(was, attr.version, attr.size.div_ceil(BLOCK));
                return Ok(same(*version, was, attr.version));
            }
            Err(f) if later(&f) => return Err(f),
            // The file is gone. Its time does not matter.
            _ => {}
        },
    }
    Ok(None)
}

/// Makes the folders of a path. Another computer can have deleted them.
fn parents(v: &Vfs, path: &str) -> Result<(), Fault> {
    for (i, _) in path.match_indices('/') {
        match v.remote().change(Request::MakeDir { op: new_id(), path: path[..i].into() }) {
            Err(f @ Fault::Offline(_)) => return Err(f),
            // Then the file itself does not work, and says why.
            _ => {}
        }
    }
    Ok(())
}

fn put(v: &Arc<Vfs>, l: &Local, n: i64, p: &Put) -> Result<Moved, Fault> {
    let mut p = p.clone();
    if l.is_live(&p.stage) {
        // A program has it open. It gets a copy, but only between two saves.
        let copy = new_id();
        let e = v.edits().iter().find(|e| *e.path() == *p.path || e.has_stage(&p.stage)).cloned();
        let to = l.stage_path(&copy);
        let r = match e.and_then(|e| e.copy_stage(&p.stage, &to)) {
            Some(Ok(())) => l.swap_stage(n, copy),
            Some(Err(e)) => Err(Fault::Io(format!("the disk of this computer: {e}"))),
            None => Err(Fault::Lost),
        };
        if r.is_err() {
            let _ = std::fs::remove_file(&to);
        }
        r?;
        p.stage = copy;
    }
    let Some(s) = l.stage_of(&p.version) else {
        v.note(format!("the change of {} is lost: its bytes are not on the disk of this computer any more", p.path));
        return Ok(None);
    };
    let r = v.remote();
    let id = p.version.0;
    let begin = |path: &str| r.change(Request::Bring { id, path: path.into(), base: p.base, exec: p.exec, mine: p.mine.clone() });
    let mut b = begin(&p.path);
    if matches!(b, Err(Fault::NotFound | Fault::NotADirectory)) {
        parents(v, &p.path)?;
        b = begin(&p.path);
    }
    if matches!(b, Err(Fault::NotFound | Fault::NotADirectory | Fault::AccessDenied | Fault::NameTooLong | Fault::BadRequest)) {
        // The place does not exist any more. The bytes must not get lost.
        let name = p.path.rsplit('/').next().unwrap();
        b = begin(name);
        if b.is_ok() {
            v.note(format!("{} is in the top folder now: its own folder is not there any more", p.path));
        }
    }
    b?;
    let parts = p.size.div_ceil(PART);
    let mut sent = v.sync.now.lock().unwrap().sent.remove(&id).unwrap_or_default();
    // After a new start of the server, its file is empty. All of it must go again.
    if let Some(i) = sent.last().copied() {
        let len = (p.size - i * PART).min(4096) as u32;
        let have = r.read_open(id, i * PART, len)?;
        if have.is_empty() || Some(have) != s.read(i * PART, len as usize).ok() {
            sent.clear();
        } else {
            log!("{}: {} of {parts} parts are on the server already", p.path, sent.len());
        }
    }
    let sent = Mutex::new(sent);
    let (next, bad) = (AtomicU64::new(0), Mutex::new(None));
    std::thread::scope(|t| {
        for _ in 0..HANDS.min(parts as usize) {
            t.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= parts || bad.lock().unwrap().is_some() {
                        return;
                    }
                    if sent.lock().unwrap().contains(&i) {
                        continue;
                    }
                    let one = s.read(i * PART, PART as usize).map_err(|e| Fault::Io(e.to_string())).and_then(|d| {
                        r.change_with(Request::Write { id, seq: i, offset: i * PART, len: d.len() as u32 }, &d)
                    });
                    if let Err(e) = one {
                        bad.lock().unwrap().get_or_insert(e);
                        return;
                    }
                    sent.lock().unwrap().insert(i);
                }
            });
        }
    });
    if let Some(e) = bad.into_inner().unwrap() {
        let sent = sent.into_inner().unwrap();
        // Lost: the server does not know this change any more.
        if e != Fault::Lost && !sent.is_empty() {
            let mut n = v.sync.now.lock().unwrap();
            if n.sent.len() > 100 {
                n.sent.clear();
            }
            n.sent.insert(id, sent);
        }
        return Err(e);
    }
    r.change(Request::Time { id, mtime: p.mtime })?;
    let Response::Saved { attr, other } = r.change(Request::End { id, keep: true })? else { return Err(Fault::BadVersion) };
    if let Some(o) = other {
        v.note(format!("{} changed on two computers. The change of this one is in {o}", p.path));
    }
    l.adopt(&s, attr.version, &|| false);
    Ok(Some((p.version, attr.version)))
}

// ---- the kept folders ----

fn keeper(weak: &Weak<Vfs>, l: &Local) {
    loop {
        let Some(v) = weak.upgrade() else { return };
        l.flush_lists();
        let learn = std::mem::take(&mut v.sync.now.lock().unwrap().learn);
        for d in learn.iter().filter(|d| !l.knows(d)) {
            let _ = look(&v, l, d);
        }
        let (keep, full, dirty) = {
            let n = v.sync.now.lock().unwrap();
            let ready = (n.full || !n.dirty.is_empty()) && l.pending() == 0;
            if !ready {
                drop(v.sync.wake.wait_timeout(n, Duration::from_millis(500)).unwrap());
                continue;
            }
            let mut n = n;
            (n.keep.clone(), std::mem::take(&mut n.full), std::mem::take(&mut n.dirty))
        };
        v.sync.lists.store(0, Ordering::Relaxed);
        let r = if full { everything(&v, l, &keep) } else { some(&v, l, &keep, &dirty) };
        // Our own changes are news too. The list of a long folder must not come again for each of them.
        // The time for the files does not count: a kept folder must be complete soon.
        let rest = if full { Duration::ZERO } else { Duration::from_micros(v.sync.lists.load(Ordering::Relaxed) * 10).min(Duration::from_secs(5)) };
        let mut n = v.sync.now.lock().unwrap();
        n.state.done = r.is_ok();
        n.state.problem = None;
        if let Err(e) = r {
            n.full |= full;
            n.dirty.extend(dirty);
            let wait = match &e {
                Fault::Offline(_) => 2,
                Fault::Full => {
                    n.state.problem = Some("this computer has not enough free space for the kept folders".into());
                    60
                }
                // It changed while we looked at it.
                Fault::Stale => 1,
                e => {
                    n.state.problem = Some(e.to_string());
                    30
                }
            };
            drop(n);
            drop(v);
            for _ in 0..wait * 2 {
                std::thread::sleep(Duration::from_millis(500));
                if weak.strong_count() == 0 {
                    return;
                }
            }
            continue;
        }
        drop(n);
        drop(v);
        std::thread::sleep(rest);
    }
}

fn everything(v: &Vfs, l: &Local, keep: &[String]) -> Result<(), Fault> {
    let bad = |e: anyhow::Error| Fault::Io(format!("{e:#}"));
    let round = l.next_round().map_err(bad)?;
    let full = true;
    v.sync.now.lock().unwrap().state = Keeping::default();
    let mut again = false;
    for k in keep {
        // The way to it must work without the server too.
        for (i, _) in k.match_indices('/') {
            look(v, l, &k[..i])?;
        }
        if !k.is_empty() {
            let (dir, name) = k.rsplit_once('/').unwrap_or(("", k));
            let e = look(v, l, dir)?.iter().find(|e| e.name == name).cloned();
            match e {
                None => continue,
                Some(e) if e.attr.kind == Kind::File => {
                    again |= !fetch(v, l, dir, &[e], round, full)?;
                    continue;
                }
                _ => {}
            }
        }
        again |= !walk(v, l, k, round, full)?;
    }
    if again {
        return Err(Fault::Stale);
    }
    l.shelf.release(round).map_err(bad)
}

fn some(v: &Vfs, l: &Local, keep: &[String], dirty: &BTreeSet<String>) -> Result<(), Fault> {
    let mut again = false;
    let full = false;
    let round = l.round().map_err(|e| Fault::Io(format!("{e:#}")))?;
    for d in dirty {
        let (dir, whole) = d.strip_suffix('/').map_or((d.as_str(), false), |d| (d, true));
        let wanted = keep.iter().any(|k| inside(dir, k));
        if whole {
            if wanted {
                again |= !walk(v, l, dir, round, full)?;
            }
            continue;
        }
        if !wanted && !l.knows(dir) {
            continue;
        }
        let new = match look(v, l, dir) {
            Ok(n) => n,
            Err(Fault::NotFound | Fault::NotADirectory) => continue,
            Err(e) => return Err(e),
        };
        // A kept file in a folder that is not kept.
        let files: Vec<Entry> = new.iter().filter(|e| e.attr.kind == Kind::File && keep.iter().any(|k| inside(&join(dir, &e.name), k))).cloned().collect();
        again |= !fetch(v, l, dir, &files, round, full)?;
        for e in new.iter().filter(|e| e.attr.kind == Kind::Dir) {
            let p = join(dir, &e.name);
            if keep.iter().any(|k| inside(&p, k)) && !l.knows(&p) {
                again |= !walk(v, l, &p, round, full)?;
            }
        }
    }
    if again { Err(Fault::Stale) } else { Ok(()) }
}

/// The list of a folder from the server. It is on the disk then.
fn look(v: &Vfs, l: &Local, dir: &str) -> Result<Arc<Vec<Entry>>, Fault> {
    let (age, start) = (l.age(), Instant::now());
    let new = Arc::new(v.remote().list(dir)?);
    v.sync.lists.fetch_add(start.elapsed().as_micros() as u64, Ordering::Relaxed);
    l.save_list(dir, &new, age);
    Ok(new)
}

/// False: something changed at the same time. Look again.
fn walk(v: &Vfs, l: &Local, dir: &str, round: i64, full: bool) -> Result<bool, Fault> {
    let mut all = true;
    let mut todo = vec![dir.to_string()];
    while let Some(d) = todo.pop() {
        let new = match look(v, l, &d) {
            Ok(n) => n,
            Err(Fault::NotFound | Fault::NotADirectory) => continue,
            Err(Fault::AccessDenied) => {
                log!("cannot keep {d}: access denied");
                continue;
            }
            Err(e) => return Err(e),
        };
        todo.extend(new.iter().filter(|e| e.attr.kind == Kind::Dir).map(|e| join(&d, &e.name)));
        let files: Vec<Entry> = new.iter().filter(|e| e.attr.kind == Kind::File).cloned().collect();
        all &= fetch(v, l, &d, &files, round, full)?;
    }
    Ok(all)
}

fn fetch(v: &Vfs, l: &Local, dir: &str, files: &[Entry], round: i64, full: bool) -> Result<bool, Fault> {
    let bytes: u64 = files.iter().map(|f| f.attr.size).sum();
    {
        let s = &mut v.sync.now.lock().unwrap().state;
        // Between two full rounds, only the bytes that come are new.
        if full {
            s.files += files.len() as u64;
            s.bytes += bytes;
        }
        s.done = false;
    }
    let parts: Vec<(&Entry, u64)> = files.iter().flat_map(|f| (0..f.attr.size.div_ceil(BLOCK)).map(move |i| (f, i))).collect();
    let (next, bad, same) = (AtomicUsize::new(0), Mutex::new(None), AtomicU64::new(0));
    std::thread::scope(|t| {
        for _ in 0..HANDS.min(parts.len()) {
            t.spawn(|| {
                while bad.lock().unwrap().is_none() {
                    let Some((f, i)) = parts.get(next.fetch_add(1, Ordering::Relaxed)) else { return };
                    let a = &f.attr;
                    let io = |e: anyhow::Error| Fault::Io(format!("{e:#}"));
                    let one = l.shelf.keep(a.version, *i, round).map_err(io).and_then(|here| {
                        if here {
                            return Ok(());
                        }
                        if v.sync.now.lock().unwrap().full && !full {
                            return Err(Fault::Stale);
                        }
                        let d = v.remote().read(&join(dir, &f.name), a.version, i * BLOCK, BLOCK as u32)?;
                        if l.shelf.put_now(a.version, *i, &d, Some(round)).map_err(io)? { Ok(()) } else { Err(Fault::Full) }
                    });
                    match one {
                        Ok(()) if full => v.sync.now.lock().unwrap().state.here += (a.size - i * BLOCK).min(BLOCK),
                        Ok(()) => {}
                        Err(Fault::Stale | Fault::NotFound) => drop(same.fetch_add(1, Ordering::Relaxed)),
                        Err(Fault::AccessDenied) => log!("cannot keep {}: access denied", join(dir, &f.name)),
                        Err(e) => drop(bad.lock().unwrap().get_or_insert(e)),
                    }
                }
            });
        }
    });
    match bad.into_inner().unwrap() {
        Some(e) => Err(e),
        None => Ok(same.into_inner() == 0),
    }
}
