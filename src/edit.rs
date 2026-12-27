//! A file that a program on this computer changes. All programs here see the changes at once.
//! The others see them after the save.
use crate::here::Here;
use crate::client::Remote;
use crate::local::Local;
use crate::proto::*;
use crate::stage::Stage;
use crate::vfs::{BLOCK, Vfs, join};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const CHUNK: usize = MAX_READ as usize;
const FLYING: usize = 8;
/// A program waits this long. After it, the program gets an error, but the bytes stay here.
const PROGRAM: Duration = Duration::from_secs(if cfg!(test) { 10 } else { 30 });
/// This long, farfold tries to bring the bytes to the server. A little less than the server waits.
const STUBBORN: Duration = Duration::from_secs(540);

/// The same if the bytes are on the disk here too: then the program can go on without the server.
const SOON: Duration = Duration::from_secs(10);
/// And if the server is there, but its storage is busy. Cloud storage stops for 10 seconds and more
/// when it gets much data. The other way would send all bytes again.
const BUSY: Duration = Duration::from_secs(60);

/// The path of something that is open. It follows a rename.
pub type Spot = Mutex<Arc<str>>;

pub fn new_id() -> Id {
    let mut id = [0; 16];
    getrandom::fill(&mut id).expect("the system gives random numbers");
    id
}

pub fn time_now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos() as i64)
}

pub struct Edit {
    pub spot: Arc<Spot>,
    pub id: Id,
    now: Mutex<Now>,
    changed: Condvar,
    /// The file is only on this computer. Then all goes directly to it.
    here: Option<std::fs::File>,
}

struct Now {
    attr: Attr,
    /// The server knows about the change.
    begun: bool,
    /// Something is not saved.
    unsaved: bool,
    /// There are bytes, and not only an empty file. `flush` saves only then.
    wrote: bool,
    mtime: Option<i64>,
    seq: u64,
    /// Bytes that did not start to the server.
    wait: (u64, Vec<u8>),
    /// The parts that are on the way.
    flying: Vec<(u64, u64)>,
    error: Option<Fault>,
    /// The bytes on the disk of this computer.
    stage: Option<(Id, Arc<Stage>)>,
    /// The server is not there. All goes to the stage, and later to the server.
    away: bool,
    /// The version that the file had, for a change without the server.
    from: FileVersion,
    /// The version that the stage started from.
    old: FileVersion,
    /// Saves that the server can have, without an answer.
    mine: Vec<(u64, i64)>,
    users: usize,
    end: bool,
    gone: bool,
}

/// One part for the server.
pub struct Part {
    edit: Arc<Edit>,
    seq: u64,
    at: u64,
    data: Vec<u8>,
}

impl Part {
    pub fn send(self, remote: &Remote) {
        let start = Instant::now();
        let error = loop {
            let q = Request::Write { id: self.edit.id, seq: self.seq, offset: self.at, len: self.data.len() as u32 };
            match remote.change_with(q, &self.data) {
                Ok(_) => break None,
                // The bytes are on the disk here, and go another way.
                Err(Fault::Offline(_)) if self.edit.now.lock().unwrap().away => return,
                Err(Fault::Offline(_)) if start.elapsed() < STUBBORN => std::thread::sleep(Duration::from_millis(500)),
                Err(e) => break Some(e),
            }
        };
        let mut n = self.edit.now.lock().unwrap();
        if n.away {
            return;
        }
        n.flying.retain(|f| f.0 != self.at);
        n.error = n.error.take().or(error);
        self.edit.changed.notify_all();
    }
}

impl Edit {
    fn new(path: &Arc<Spot>, attr: Attr, new: bool, id: Id) -> Arc<Self> {
        Arc::new(Edit {
            spot: path.clone(),
            id,
            now: Mutex::new(Now {
                attr,
                begun: new,
                unsaved: new,
                wrote: false,
                mtime: None,
                seq: 0,
                wait: (0, vec![]),
                flying: vec![],
                error: None,
                stage: None,
                away: false,
                from: attr.version,
                old: attr.version,
                mine: vec![],
                users: 1,
                end: false,
                gone: false,
            }),
            changed: Condvar::new(),
            here: None,
        })
    }

    fn of_here(path: &Arc<Spot>, attr: Attr, f: std::fs::File) -> Arc<Self> {
        let mut e = Self::new(path, attr, false, new_id());
        Arc::get_mut(&mut e).unwrap().here = Some(f);
        e
    }

    /// The file is only on this computer.
    #[cfg_attr(windows, allow(dead_code))]
    pub fn is_here(&self) -> bool {
        self.here.is_some()
    }

    pub fn path(&self) -> Arc<str> {
        self.spot.lock().unwrap().clone()
    }

    /// The attributes, if there is a change that others do not see yet.
    pub fn attr(&self) -> Option<Attr> {
        let n = self.now.lock().unwrap();
        (n.begun && !n.gone).then_some(n.attr)
    }

    pub fn delete(&self) {
        self.now.lock().unwrap().gone = true;
    }

    /// The last program closed it.
    pub fn ends(&self) -> bool {
        self.now.lock().unwrap().end
    }

    pub fn is_gone(&self) -> bool {
        self.now.lock().unwrap().gone
    }

    fn begin(&self, n: &mut Now, v: &Vfs) -> Result<(), Fault> {
        if let Some(e) = &n.error {
            return Err(e.clone());
        }
        if n.begun {
            return Ok(());
        }
        let path = self.path().to_string();
        let local = v.local();
        let r = match local {
            Some(l) if l.pending() > 0 || v.here_first(l, &path, n.attr.size) => Err(Fault::Offline(String::new())),
            _ => v.remote().change(Request::Begin { id: self.id, path: path.clone(), new: false, exec: false }),
        };
        match (r, local) {
            (Ok(Response::Attr(a)), _) => {
                n.attr = a;
                (n.from, n.old) = (a.version, a.version);
                n.mine = vec![(a.size, a.mtime)];
                self.spare(n, v);
            }
            (Err(Fault::Offline(_)), Some(l)) => {
                let a = l.find(&path)?.1;
                let id = new_id();
                let to = l.stage_path(&id);
                let s = match l.stage_of(&a.version) {
                    // A change of a change.
                    Some(old) => old.copy_to(&to).and_then(|_| Stage::open(&to, &l.shelf, a.size)),
                    None => Stage::new(&to, &l.shelf, a.size),
                };
                l.use_stage(id);
                n.stage = Some((id, Arc::new(s.map_err(here)?)));
                (n.attr, n.from, n.away) = (a, a.version, true);
                n.mine = vec![(a.size, a.mtime)];
            }
            (Ok(_), _) => return Err(Fault::BadVersion),
            (Err(e), _) => return Err(e),
        }
        n.begun = true;
        Ok(())
    }

    /// The bytes also go to the disk here, if there is space.
    fn spare(&self, n: &mut Now, v: &Vfs) {
        if let Some(l) = v.local()
            && l.shelf.has_space(n.attr.size)
        {
            let id = new_id();
            l.use_stage(id);
            match Stage::new(&l.stage_path(&id), &l.shelf, n.attr.size) {
                Ok(s) => n.stage = Some((id, Arc::new(s))),
                Err(_) => l.leave_stage(&id),
            }
        }
    }
    fn no_spare(&self, n: &mut Now, l: &Local) {
        if let Some((id, s)) = n.stage.take() {
            drop(s);
            l.leave_stage(&id);
        }
    }

    /// Gets the parts of the file from before that the stage does not have.
    fn fill(&self, n: &Now, v: &Vfs) -> Result<(), Fault> {
        let s = &n.stage.as_ref().ok_or(Fault::Lost)?.1;
        while let Some((a, b)) = s.gap() {
            let b = b.min((a / BLOCK + 1) * BLOCK);
            let d = v.old_bytes(&self.path(), n.old, a, (b - a) as u32)?;
            if d.is_empty() {
                return Err(Fault::Lost);
            }
            s.fill(a, &d).map_err(here)?;
        }
        Ok(())
    }

    /// The server does not answer. From now on, the change lives on this computer.
    fn go_away(&self, v: &Vfs) -> Result<(), Fault> {
        let mut n = self.now.lock().unwrap();
        if n.away {
            return Ok(());
        }
        if n.error.as_ref().is_some_and(|e| !matches!(e, Fault::Offline(_) | Fault::Lost)) {
            return Err(Fault::Lost);
        }
        self.fill(&n, v)?;
        n.away = true;
        n.error = None;
        n.wait.1.clear();
        n.flying.clear();
        self.changed.notify_all();
        Ok(())
    }

    /// Puts the content in the queue for the server.
    fn commit(&self, n: &mut Now, v: &Vfs) -> Result<Attr, Fault> {
        let l = v.local().ok_or(Fault::Lost)?;
        self.fill(n, v)?;
        let (id, s) = n.stage.as_ref().ok_or(Fault::Lost)?;
        s.sync().map_err(here)?;
        n.attr.size = s.size();
        let path = self.path();
        n.attr = l.commit(&path, n.from, *id, n.attr, &n.mine)?;
        n.from = n.attr.version;
        n.unsaved = false;
        n.wrote = false;
        v.changed(&path, Some(n.attr));
        Ok(n.attr)
    }

    pub fn has_stage(&self, id: &Id) -> bool {
        self.now.lock().unwrap().stage.as_ref().is_some_and(|s| s.0 == *id)
    }

    /// For the queue: a copy of a file that a program still has open. None: it changes just now.
    pub fn copy_stage(&self, id: &Id, to: &std::path::Path) -> Option<std::io::Result<()>> {
        let n = self.now.lock().unwrap();
        let (have, s) = n.stage.as_ref()?;
        (have == id && !n.unsaved).then(|| s.copy_to(to))
    }

    /// Waits until `ok`. The bytes that are on the way stay on the way after an error.
    fn wait<'a>(&'a self, mut n: MutexGuard<'a, Now>, v: &Vfs, long: Duration, ok: impl Fn(&Now) -> bool) -> Result<MutexGuard<'a, Now>, Fault> {
        let start = Instant::now();
        while !ok(&n) {
            let most = if long == SOON && v.is_live() { BUSY } else { long };
            let left = most.saturating_sub(start.elapsed()).min(Duration::from_secs(1));
            if left.is_zero() {
                return Err(Fault::Offline("the bytes wait for the connection".into()));
            }
            n = self.changed.wait_timeout(n, left).unwrap().0;
        }
        match &n.error {
            Some(e) => Err(e.clone()),
            None => Ok(n),
        }
    }

    /// Starts the bytes that wait here.
    fn start<'a>(self: &'a Arc<Self>, n: MutexGuard<'a, Now>, v: &Vfs, long: Duration) -> Result<MutexGuard<'a, Now>, Fault> {
        if n.away || n.wait.1.is_empty() {
            return Ok(n);
        }
        let (a, b) = (n.wait.0, n.wait.0 + n.wait.1.len() as u64);
        // Two writes to one place must arrive in order.
        let mut n = self.wait(n, v, long, |n| n.flying.len() < FLYING && n.flying.iter().all(|f| f.1 <= a || b <= f.0))?;
        // Another thread can have started them.
        if n.wait.0 != a || n.wait.1.is_empty() {
            return Ok(n);
        }
        let data = std::mem::take(&mut n.wait.1);
        n.flying.push((a, a + data.len() as u64));
        let seq = n.seq;
        n.seq += 1;
        v.send_part(Part { edit: self.clone(), seq, at: a, data });
        Ok(n)
    }

    fn all_there<'a>(self: &'a Arc<Self>, mut n: MutexGuard<'a, Now>, v: &Vfs, long: Duration) -> Result<MutexGuard<'a, Now>, Fault> {
        loop {
            n = self.start(n, v, long)?;
            n = self.wait(n, v, long, |n| n.flying.is_empty())?;
            if n.wait.1.is_empty() {
                return Ok(n);
            }
        }
    }

    /// A program that gets an error stops in the middle. Such a file must never replace the good one,
    /// also when the connection comes back.
    fn torn<T>(&self, r: Result<T, Fault>) -> Result<T, Fault> {
        if r.is_err() {
            let mut n = self.now.lock().unwrap();
            if n.begun && n.error.is_none() {
                n.error = Some(Fault::Io("a program could not write all of it. The file from before stays".into()));
            }
        }
        r
    }

    /// None as the place: at the end of the file.
    pub fn write(self: &Arc<Self>, v: &Vfs, at: Option<u64>, data: &[u8]) -> Result<Attr, Fault> {
        if let Some(f) = &self.here {
            let r = at.map_or_else(|| f.metadata().map(|m| m.len()), Ok).and_then(|at| crate::here::write_at(f, data, at));
            return r.and_then(|_| Ok(crate::here::attr(&f.metadata()?))).map_err(crate::here::fault);
        }
        let r = match self.write_it(v, at, data) {
            // The stage has the bytes already.
            Err(Fault::Offline(_) | Fault::Lost) if self.begun() && self.go_away(v).is_ok() => Ok(self.now.lock().unwrap().attr),
            r => r,
        };
        self.torn(r)
    }

    pub fn resize(self: &Arc<Self>, v: &Vfs, size: u64) -> Result<Attr, Fault> {
        if let Some(f) = &self.here {
            return f.set_len(size).and_then(|_| Ok(crate::here::attr(&f.metadata()?))).map_err(crate::here::fault);
        }
        let r = match self.resize_it(v, size) {
            Err(Fault::Offline(_) | Fault::Lost) if self.begun() && self.go_away(v).is_ok() => self.resize_it(v, size),
            r => r,
        };
        self.torn(r)
    }

    fn begun(&self) -> bool {
        self.now.lock().unwrap().begun
    }
    fn long(n: &Now) -> Duration {
        if n.stage.is_some() { SOON } else { PROGRAM }
    }

    fn write_it(self: &Arc<Self>, v: &Vfs, at: Option<u64>, data: &[u8]) -> Result<Attr, Fault> {
        let mut n = self.now.lock().unwrap();
        self.begin(&mut n, v)?;
        let mut at = at.unwrap_or(n.attr.size);
        let end = at.checked_add(data.len() as u64).ok_or(Fault::Full)?;
        if n.away {
            // Without the bytes from before, the program must hear it now and not at the end.
            self.fill(&n, v)?;
        }
        if let Some((_, s)) = &n.stage {
            let r = s.write(at, data);
            if n.away {
                r.map_err(here)?;
            } else if r.is_err() || (at / SPARE != end / SPARE && !v.local().is_some_and(|l| l.shelf.has_space(0))) {
                // The disk here is full. It goes on without the spare copy.
                v.local().inspect(|l| self.no_spare(&mut n, l));
            }
        }
        n.attr.size = n.attr.size.max(end);
        n.attr.mtime = time_now();
        n.mtime = None;
        n.unsaved = true;
        n.wrote = true;
        if n.away {
            return Ok(n.attr);
        }
        let long = Self::long(&n);
        for d in data.chunks(CHUNK) {
            loop {
                let w = &n.wait;
                if w.1.is_empty() || (w.0 + w.1.len() as u64 == at && w.1.len() + d.len() <= CHUNK) {
                    break;
                }
                n = self.start(n, v, long)?;
            }
            if n.wait.1.is_empty() {
                n.wait.0 = at;
            }
            n.wait.1.extend_from_slice(d);
            at += d.len() as u64;
        }
        if n.wait.1.len() >= CHUNK {
            return self.start(n, v, long).map(|n| n.attr);
        }
        Ok(n.attr)
    }

    fn resize_it(self: &Arc<Self>, v: &Vfs, size: u64) -> Result<Attr, Fault> {
        let mut n = self.now.lock().unwrap();
        self.begin(&mut n, v)?;
        if n.attr.size == size {
            return Ok(n.attr);
        }
        if !n.away {
            let long = Self::long(&n);
            n = self.all_there(n, v, long)?;
            let seq = n.seq;
            v.remote().change(Request::Resize { id: self.id, seq, size })?;
            n.seq += 1;
        }
        if let Some((_, s)) = &n.stage {
            let r = s.resize(size);
            if n.away {
                r.map_err(here)?;
            } else if r.is_err() {
                v.local().inspect(|l| self.no_spare(&mut n, l));
            }
        }
        n.attr.size = size;
        n.attr.mtime = time_now();
        n.mtime = None;
        n.unsaved = true;
        n.wrote |= size > 0;
        Ok(n.attr)
    }

    /// True if the edit takes the time. If not, there is no change yet.
    pub fn set_time(&self, mtime: i64) -> bool {
        let mut n = self.now.lock().unwrap();
        if n.begun && !n.gone {
            n.mtime = Some(mtime);
            n.attr.mtime = mtime;
            n.unsaved = true;
        }
        n.begun && !n.gone
    }

    /// None if there is no change: then the normal way is faster.
    pub fn read(self: &Arc<Self>, v: &Vfs, at: u64, len: u32) -> Option<Result<Vec<u8>, Fault>> {
        if let Some(f) = &self.here {
            return Some(crate::here::read(f, at, len));
        }
        let n = self.now.lock().unwrap();
        if !n.begun {
            return None;
        }
        let away = |n: MutexGuard<'_, Now>| {
            if let Err(e) = self.fill(&n, v) {
                return Err(e);
            }
            n.stage.as_ref().unwrap().1.read(at, len as usize).map_err(here)
        };
        if n.away {
            return Some(away(n));
        }
        let long = Self::long(&n);
        match self.all_there(n, v, long) {
            Ok(n) => drop(n),
            Err(Fault::Offline(_) | Fault::Lost) if !self.ends() && self.go_away(v).is_ok() => return Some(away(self.now.lock().unwrap())),
            Err(e) => return Some(Err(e)),
        };
        let mut out = Vec::with_capacity(len as usize);
        while out.len() < len as usize {
            let want = (len as usize - out.len()).min(CHUNK) as u32;
            match v.remote().read_open(self.id, at + out.len() as u64, want) {
                Ok(d) if d.is_empty() => break,
                Ok(d) => out.extend(d),
                Err(Fault::Offline(_) | Fault::Lost) if !self.ends() && self.go_away(v).is_ok() => return Some(away(self.now.lock().unwrap())),
                Err(e) => return Some(Err(e)),
            }
        }
        Some(Ok(out))
    }

    fn send_time(&self, n: &mut Now, v: &Vfs) -> Result<(), Fault> {
        // With a time from here, the server knows the change again if its answer gets lost.
        if let Some(mtime) = n.mtime.or((n.stage.is_some() && n.unsaved && n.wrote).then_some(n.attr.mtime)) {
            v.remote().change(Request::Time { id: self.id, mtime })?;
            n.mtime = None;
            let now = (n.attr.size, mtime);
            n.mine.push(now);
        }
        Ok(())
    }

    /// `disk`: a program asked for it with `fsync`. If not, only when there are bytes.
    pub fn save(self: &Arc<Self>, v: &Vfs, disk: bool) -> Result<Option<Attr>, Fault> {
        if let Some(f) = &self.here {
            return if disk { f.sync_all().map(|_| None).map_err(crate::here::fault) } else { Ok(None) };
        }
        match self.save_it(v, disk) {
            Err(Fault::Offline(_) | Fault::Lost) if self.begun() && self.go_away(v).is_ok() => self.save_it(v, disk),
            r => r,
        }
    }

    fn save_it(self: &Arc<Self>, v: &Vfs, disk: bool) -> Result<Option<Attr>, Fault> {
        let n = self.now.lock().unwrap();
        if let Some(e) = &n.error {
            return Err(e.clone());
        }
        if n.away {
            let mut n = n;
            return if n.unsaved && (disk || n.wrote) { self.commit(&mut n, v).map(Some) } else { Ok(None) };
        }
        if !n.begun || !n.unsaved || !(disk || n.wrote) {
            // `fsync` after a save: the save alone did not wait for the disk.
            if !(disk && n.begun) {
                return Ok(None);
            }
        }
        let long = Self::long(&n);
        let mut n = self.start(n, v, long)?;
        // The time goes with the last bytes. A small file then waits one time less for the server.
        let early = if n.flying.is_empty() { None } else { self.send_time(&mut n, v)?; Some(n.attr.mtime) };
        let mut n = self.all_there(n, v, long)?;
        // Another program can write while this one waits.
        if early != Some(n.attr.mtime) || n.mtime.is_some() {
            self.send_time(&mut n, v)?;
        }
        let Response::Saved { attr, other } = v.remote().change(Request::Save { id: self.id, disk })? else {
            return Err(Fault::BadVersion);
        };
        n.attr = attr;
        n.from = attr.version;
        n.mine = vec![(attr.size, attr.mtime)];
        n.unsaved = false;
        n.wrote = false;
        drop(n);
        self.saved(v, attr, other);
        Ok(Some(attr))
    }

    fn saved(&self, v: &Vfs, attr: Attr, other: Option<String>) {
        let path = self.path();
        if let Some(o) = other {
            v.note(format!("{path} changed on two computers. The change of this one is in {o}"));
            v.changed(&o, None);
            v.sync.news(false, &[o.clone()]);
            *self.spot.lock().unwrap() = o.as_str().into();
            v.changed(&path, None);
        } else {
            // A delete or a rename can come at the same time. It waits for these two locks, and forgets the
            // name after that. Without them, a deleted file is there again for the next program.
            let n = self.now.lock().unwrap();
            let path = self.spot.lock().unwrap();
            if !n.gone {
                v.local().inspect(|l| l.saved(&path, attr));
                v.changed(&path, Some(attr));
            }
        }
    }

    fn finish(self: &Arc<Self>, v: &Vfs, long: Duration) -> Result<(), Fault> {
        let n = self.now.lock().unwrap();
        if !n.begun {
            return Ok(());
        }
        if n.away {
            let mut n = n;
            return if n.unsaved && !n.gone { self.commit(&mut n, v).map(drop) } else { Ok(()) };
        }
        let (gone, r) = (n.gone, self.all_there(n, v, long));
        let keep = match r {
            // An old file is better than one with a hole. The server puts the bytes aside.
            _ if gone => true,
            Err(e @ Fault::Offline(_)) => return Err(e),
            // The server started again. With the stage, nothing is lost.
            Err(Fault::Lost) if self.now.lock().unwrap().stage.is_some() => return Err(Fault::Lost),
            Err(_) => false,
            Ok(mut n) => {
                self.send_time(&mut n, v)?;
                true
            }
        };
        match v.remote().change(Request::End { id: self.id, keep })? {
            Response::Saved { attr, other } => {
                self.saved(v, attr, other);
                self.now.lock().unwrap().from = attr.version;
            }
            _ => v.changed(&self.path(), None),
        }
        if !keep {
            return Err(self.now.lock().unwrap().error.clone().unwrap_or(Fault::Lost));
        }
        Ok(())
    }
}

impl Edit {
    /// The end: the stage goes away, or its bytes become the local copy of the file.
    fn put_down(&self, v: &Arc<Vfs>, good: bool) {
        let mut n = self.now.lock().unwrap();
        let Some(l) = v.local() else { return };
        let Some((id, s)) = n.stage.take() else { return };
        // The parts that did not change can be here from before.
        let old = n.old;
        while let Some((a, b)) = s.gap().filter(|_| good && !n.away && !n.gone) {
            let b = b.min((a / BLOCK + 1) * BLOCK);
            match v.here_bytes(old, a, (b - a) as u32) {
                Some(d) if !d.is_empty() && s.fill(a, &d).is_ok() => {}
                _ => break,
            }
        }
        if n.away || !good || n.gone || s.gap().is_some() {
            drop(s);
            return l.leave_stage(&id);
        }
        let (v, version) = (v.clone(), n.from);
        if s.size() < 4 << 20 {
            l.adopt(&s, version, &|| false);
            drop(s);
            return l.leave_stage(&id);
        }
        std::thread::spawn(move || {
            let l = v.local().unwrap();
            l.adopt(&s, version, &|| false);
            drop(s);
            l.leave_stage(&id);
        });
    }
}

/// How often to look if the disk here gets full.
const SPARE: u64 = 64 << 20;

fn here(e: std::io::Error) -> Fault {
    if e.kind() == std::io::ErrorKind::StorageFull { Fault::Full } else { Fault::Io(format!("the disk of this computer: {e}")) }
}

impl Vfs {
    /// Far from the server, new and small files go to the disk here first, and then to the server. A
    /// program would wait for many round trips. A large file that exists only sends its changed parts.
    fn here_first(&self, l: &Local, path: &str, size: u64) -> bool {
        const SMALL: u64 = 1 << 20;
        const ROOM: u64 = 4 << 30;
        size <= SMALL && self.remote().slow() && self.remote().can_write() && l.knows_way(path.rsplit_once('/').map_or("", |p| p.0)) && l.shelf.has_space(ROOM)
    }

    /// Asks the server, and without it does the change here.
    fn either<T>(&self, there: impl FnOnce() -> Result<T, Fault>, here: impl FnOnce(&Local) -> Result<T, Fault>) -> Result<T, Fault> {
        let Some(l) = self.local() else { return there() };
        if l.pending() == 0 {
            match there() {
                Err(Fault::Offline(_)) => {}
                r => return r,
            }
        }
        here(l)
    }

    /// The change of a file that exists. All programs of this computer share it.
    pub fn edit(&self, path: &str) -> Result<Arc<Edit>, Fault> {
        let a = self.stat(path)?;
        if a.kind == Kind::Dir {
            return Err(Fault::IsADirectory);
        }
        if !self.remote().can_write() {
            return Err(Fault::ReadOnly);
        }
        loop {
            let mut all = self.edits();
            let old = all.iter().find(|e| &*e.path() == path && !e.is_gone()).cloned();
            let Some(e) = old else {
                let e = match self.here().and_then(|h| h.open_file(path, true)) {
                    Some(f) => Edit::of_here(&self.spot(path), a, f?),
                    None => Edit::new(&self.spot(path), a, false, new_id()),
                };
                all.push(e.clone());
                return Ok(e);
            };
            let mut n = e.now.lock().unwrap();
            if !n.end {
                n.users += 1;
                drop(n);
                return Ok(e);
            }
            drop(all);
            // The last save of the file goes on. Wait for it, and then start from its result.
            let _ = e.changed.wait_timeout(n, Duration::from_millis(100));
            if e.now.lock().unwrap().end && e.now.lock().unwrap().error.is_some() {
                return Err(Fault::Io("the last change of the file is not on the server yet".into()));
            }
        }
    }

    /// True if this new file or folder stays here. A new root is then in the list.
    fn stays(&self, path: &str, dir: bool) -> Result<bool, Fault> {
        let Some(h) = self.here() else { return Ok(false) };
        if h.is_free(path) {
            return Ok(false);
        }
        if h.place(path).is_some() {
            return Ok(true);
        }
        let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
        let rules = h.rules.read().unwrap();
        // A folder that is on the server stays there, with all that is in it.
        if rules.stays(path, dir, &|d| self.list(d).map(|l| l.iter().map(|e| e.name.clone()).collect()).unwrap_or_default()) == Some(path) {
            if self.find(path).is_ok() {
                return Ok(false);
            }
            h.add(path)?;
            return Ok(true);
        }
        if rules.turns(parent, name) {
            // A new git project: its folder is on the server already, but it is empty.
            if self.list(parent)?.is_empty() {
                self.remove(parent, true)?;
                let at = h.add(parent)?;
                std::fs::create_dir(at).map_err(crate::here::fault)?;
                self.forget_all();
                return Ok(true);
            }
            self.note(format!("{parent} is a git project, and it goes to the server because it had files before. To keep it only here: farfold local"));
        }
        Ok(false)
    }

    /// Cargo and others make a folder with another name, put a little file in it, and then give it its real
    /// name. If a rule has that name, the folder comes here. Only for such a new and nearly empty one: all
    /// else that is on the server stays there.
    fn comes_here(&self, h: &Here, from: &str, to: &str) -> Result<bool, Fault> {
        const FEW: usize = 8;
        const LITTLE: u64 = 64 << 10;
        const NEW: i64 = 60_000_000_000;
        let names = |d: &str| self.list(d).map(|l| l.iter().map(|e| e.name.clone()).collect()).unwrap_or_default();
        if h.rules.read().unwrap().stays(to, true, &names) != Some(to) || h.is_in(from) || self.find(from)?.1.kind != Kind::Dir || self.find(to).is_ok() {
            return Ok(false);
        }
        let l = self.list(from)?;
        let new = |a: &Attr| (time_now() - a.mtime).abs() < NEW;
        let inside = format!("{from}/");
        if l.len() > FEW || !new(&self.stat(from)?) || l.iter().any(|e| e.attr.kind != Kind::File || e.attr.size > LITTLE || !new(&e.attr)) || self.edits().iter().any(|e| e.path().starts_with(&inside)) {
            return Ok(false);
        }
        let part = h.part()?;
        let r = (|| {
            std::fs::create_dir(&part).map_err(crate::here::fault)?;
            for e in l.iter() {
                let p = join(from, &e.name);
                let d = self.read(&self.open(&p)?, 0, LITTLE as u32)?;
                let at = part.join(&e.name);
                std::fs::write(&at, d).and_then(|_| crate::here::set(&at, Some(e.attr.mtime), Some(e.attr.exec))).map_err(crate::here::fault)?;
            }
            h.adopt(to, &part)
        })();
        if let Err(e) = r {
            crate::here::erase(&part);
            return Err(e);
        }
        for e in l.iter() {
            self.remove(&join(from, &e.name), false)?;
        }
        self.remove(from, true)?;
        self.move_spots(from, to);
        self.forget_all();
        Ok(true)
    }

    /// After a new thing here: a root without a file must not stay in the list.
    fn made_here<T>(&self, path: &str, r: Option<Result<T, Fault>>) -> Result<T, Fault> {
        let r = r.unwrap_or(Err(Fault::NotFound));
        if let Some(h) = self.here().filter(|h| r.is_err() && h.find(path).is_some_and(|f| f == Err(Fault::NotFound)) && h.is_root(path)) {
            h.drop_root(path)?;
        }
        self.changed(path, None);
        r
    }

    /// A symbolic link. Only for what stays here.
    #[cfg(unix)]
    pub fn make_link(&self, path: &str, to: &std::ffi::OsStr) -> Result<Attr, Fault> {
        match self.here().and_then(|h| h.link(path, to)) {
            Some(r) => self.made_here(path, Some(r)),
            None => Err(Fault::AccessDenied),
        }
    }
    #[cfg(unix)]
    pub fn read_link(&self, path: &str) -> Result<std::path::PathBuf, Fault> {
        self.here().and_then(|h| h.read_link(path)).unwrap_or(Err(Fault::BadRequest))
    }

    pub fn create(&self, path: &str, exec: bool) -> Result<(Arc<Edit>, Attr), Fault> {
        if self.stays(path, false)? {
            let (f, a) = self.made_here(path, self.here().unwrap().create(path, exec))?;
            let e = Edit::of_here(&self.spot(path), a, f);
            self.edits().push(e.clone());
            return Ok((e, a));
        }
        let id = new_id();
        let (a, stage) = self.either(
            || if self.local().is_some_and(|l| self.here_first(l, path, 0)) { Err(Fault::Offline(String::new())) } else { match self.remote().change(Request::Begin { id, path: path.into(), new: true, exec })? {
                Response::Attr(a) => {
                    self.local().inspect(|l| l.saved(path, a));
                    Ok((a, None))
                }
                _ => Err(Fault::BadVersion),
            } },
            |l| {
                let s = Stage::new(&l.stage_path(&id), &l.shelf, 0).map_err(here)?;
                s.sync().map_err(here)?;
                match l.create(path, exec, id) {
                    Ok(a) => Ok((a, Some((id, Arc::new(s))))),
                    Err(e) => {
                        drop(s);
                        l.leave_stage(&id);
                        Err(e)
                    }
                }
            },
        )?;
        let e = Edit::new(&self.spot(path), a, true, id);
        {
            let mut n = e.now.lock().unwrap();
            n.away = stage.is_some();
            // The empty file is in the queue already.
            n.unsaved = !n.away;
            n.stage = stage;
            if !n.away {
                e.spare(&mut n, self);
            }
        }
        self.edits().push(e.clone());
        self.way(path.rsplit_once('/').map_or("", |p| p.0));
        self.changed(path, Some(a));
        Ok((e, a))
    }

    /// A whole file that a folder on this computer has already. It goes to the server through the
    /// queue, also without a connection. `from`: the version that the change started from.
    #[cfg_attr(not(any(windows, test)), allow(dead_code))]
    pub fn bring(&self, path: &str, from: Option<FileVersion>, size: u64, mtime: i64, data: &mut dyn std::io::Read) -> Result<Attr, Fault> {
        if !self.remote().can_write() {
            return Err(Fault::ReadOnly);
        }
        let l = self.local().ok_or(Fault::Lost)?;
        if !l.shelf.has_space(size) {
            return Err(Fault::Full);
        }
        let old = self.find(path).ok();
        let exec = old.as_ref().is_some_and(|(_, a)| a.kind == Kind::File && a.exec);
        // The other names of this file must not keep the old answer.
        let path = old.as_ref().map_or(path, |o| &o.0);
        let id = new_id();
        let to = l.stage_path(&id);
        let r = (|| {
            let s = Stage::new(&to, &l.shelf, 0).map_err(here)?;
            let mut b = vec![0; 1 << 20];
            let mut at = 0;
            loop {
                match data.read(&mut b).map_err(here)? {
                    0 => break,
                    n => s.write(at, &b[..n]).map_err(here)?,
                }
                at = s.size();
            }
            // It changed while we read it.
            if at != size {
                return Err(Fault::Stale);
            }
            s.sync().map_err(here)?;
            let attr = Attr { kind: Kind::File, size, mtime, exec, version: FileVersion(id) };
            l.bring(path, from.map(|f| l.shelf.newest(f)), id, attr)
        })();
        match &r {
            Ok(a) => self.changed(path, Some(*a)),
            Err(_) => drop(std::fs::remove_file(&to)),
        }
        r
    }

    /// Each `edit` and `create` needs one `close`. The last one saves the file.
    pub fn close(self: &Arc<Self>, e: &Arc<Edit>) -> Result<(), Fault> {
        {
            let mut n = e.now.lock().unwrap();
            n.users -= 1;
            if n.users > 0 {
                return Ok(());
            }
            n.end = true;
        }
        let end = |v: &Arc<Vfs>, r: &Result<(), Fault>| {
            if let Err(f) = r {
                v.note(format!("{} is NOT saved: {f}", e.path()));
            }
            // First the local copy: the next program can need it at once.
            e.put_down(v, r.is_ok());
            v.edits().retain(|x| !Arc::ptr_eq(x, e));
            e.changed.notify_all();
        };
        let mut r = e.finish(self, Duration::from_secs(10));
        if matches!(r, Err(Fault::Offline(_) | Fault::Lost)) && e.go_away(self).is_ok() {
            r = e.finish(self, Duration::ZERO);
        }
        let Err(Fault::Offline(_)) = r else {
            end(self, &r);
            return r;
        };
        // The program does not have to wait. This goes on until the connection is back.
        self.unsaved(1);
        let (v, e2) = (self.clone(), e.clone());
        std::thread::spawn(move || {
            let start = Instant::now();
            let r = loop {
                match e2.finish(&v, Duration::from_secs(10)) {
                    Err(Fault::Offline(_)) if start.elapsed() < STUBBORN => std::thread::sleep(Duration::from_millis(500)),
                    r => break r,
                }
            };
            if let Err(f) = &r {
                v.note(format!("{} is NOT saved: {f}", e2.path()));
            }
            v.edits().retain(|x| !Arc::ptr_eq(x, &e2));
            e2.changed.notify_all();
            e2.put_down(&v, false);
            v.unsaved(-1);
        });
        r
    }

    pub fn make_dir(&self, path: &str) -> Result<Attr, Fault> {
        if self.stays(path, true)? {
            return self.made_here(path, self.here().unwrap().make_dir(path));
        }
        let a = self.either(
            || match self.remote().change(Request::MakeDir { op: new_id(), path: path.into() })? {
                Response::Attr(a) => {
                    self.local().inspect(|l| l.made(path, a));
                    Ok(a)
                }
                _ => Err(Fault::BadVersion),
            },
            |l| l.make_dir(path),
        )?;
        self.way(path);
        self.changed(path, Some(a));
        Ok(a)
    }

    pub fn remove(&self, path: &str, dir: bool) -> Result<(), Fault> {
        if let Some(h) = self.here() {
            if let Some(r) = h.remove(path, dir) {
                r?;
                self.edits().iter().filter(|e| &*e.path() == path).for_each(|e| e.delete());
                self.changed(path, None);
                return Ok(());
            }
            if dir && h.is_in(path) {
                return Err(Fault::NotEmpty);
            }
        }
        self.either(|| self.remote().change(Request::Remove { op: new_id(), path: path.into(), dir, version: None, mine: vec![] }).map(|_| self.local().into_iter().for_each(|l| l.removed(path, dir))), |l| l.remove(path, dir))?;
        for e in self.edits().iter().filter(|e| &*e.path() == path) {
            e.delete();
        }
        self.changed(path, None);
        Ok(())
    }

    pub fn rename(&self, from: &str, to: &str, replace: bool) -> Result<(), Fault> {
        // A program saves a file with a rename, and the old one was only here. Then the new one goes to the server.
        let old = self.here().filter(|h| replace && h.place(from).is_none() && h.is_file_root(to));
        if let Some(h) = self.here().filter(|_| old.is_none()) {
            if h.place(from).is_some() && h.place(to).is_none() && self.find(to).is_ok() {
                return Err(if replace { Fault::Apart } else { Fault::Exists });
            }
            if h.place(from).is_none() && h.place(to).is_none() && self.comes_here(h, from, to)? {
                return Ok(());
            }
            if let Some(r) = h.rename(from, to, replace) {
                r?;
                if from != to {
                    self.edits().iter().filter(|e| &*e.path() == to).for_each(|e| e.delete());
                    self.move_spots(from, to);
                }
                self.forget_all();
                return Ok(());
            }
        }
        let file = self.either(
            || {
                let r = self.remote().change(Request::Rename { op: new_id(), from: from.into(), to: to.into(), replace })?;
                let new = if let Response::Changed { attr, was } = r { Some((was, attr)) } else { None };
                if let Some(l) = self.local() {
                    l.renamed(from, to, new);
                }
                Ok(new.map(|n| n.1).filter(|a| a.kind == Kind::File))
            },
            |l| l.rename(from, to, replace).map(|_| None),
        )?;
        if let Some(h) = old {
            h.remove(to, false).unwrap_or(Ok(()))?;
        }
        if let Some(h) = self.here() {
            h.moved(from, to)?;
        }
        if from != to {
            for e in self.edits().iter().filter(|e| &*e.path() == to) {
                e.delete();
            }
            self.move_spots(from, to);
        }
        match file {
            // Many programs save a file with a rename. The answers about all others stay right.
            Some(_) => {
                self.changed(from, None);
                self.renamed_to(to);
            }
            None => self.forget_all(),
        }
        Ok(())
    }

    pub fn set(&self, path: &str, mtime: Option<i64>, exec: Option<bool>) -> Result<Attr, Fault> {
        if let Some(r) = self.here().and_then(|h| h.set(path, mtime, exec)) {
            return r;
        }
        let mut open = self.edit_at(path);
        if let Some(e) = open.take_if(|e| e.ends()) {
            // The last save is nearly done. It does not take a time any more.
            self.wait_end(&e);
            open = self.edit_at(path);
        }
        let mut mtime = mtime;
        if let (Some(e), Some(t)) = (&open, mtime)
            && e.set_time(t)
        {
            mtime = None;
        }
        if mtime.is_none() && exec.is_none() {
            return self.stat(path);
        }
        if let Some(e) = &open {
            // The hidden file has its own mode.
            e.save(self, false)?;
        }
        let a = self.either(
            || match self.remote().change(Request::Set { path: path.into(), mtime, exec })? {
                Response::Changed { attr: a, was } => {
                    if let Some(l) = self.local() {
                        l.shelf.renew(was, a.version, a.size.div_ceil(BLOCK));
                        l.saved(path, a);
                    }
                    Ok(a)
                }
                _ => Err(Fault::BadVersion),
            },
            |l| l.set(path, mtime, exec),
        )?;
        self.changed(path, Some(a));
        self.stat(path)
    }

    /// Tells the server that the files are still open.
    pub fn alive(&self) {
        let all: Vec<_> = self.edits().iter().filter(|e| { let n = e.now.lock().unwrap(); n.begun && !n.away }).map(|e| e.id).collect();
        for id in all {
            let _ = self.remote().change(Request::Alive { id });
        }
    }
}
