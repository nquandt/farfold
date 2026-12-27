//! What this computer knows about a drive without the server: the lists of its folders, and the
//! changes that the server does not have yet. Everything is encrypted with the key of the drive.
//!
//! While changes wait, the programs here see the lists with these changes in them. The changes go
//! to the server one after the other. The lists can get lost without harm. The changes cannot.
use crate::proto::*;
use crate::stage::Stage;
use crate::store::Shelf;
use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const LISTS: usize = 2000;
/// So many names that changed here are known. An answer from before all of them is not used.
const TOUCHED: usize = 4096;

/// One change for the server.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Job {
    Put(Put),
    MakeDir { path: String },
    /// `version`: of the file that moves. The move changes it.
    Rename { from: String, to: String, replace: bool, version: Option<FileVersion> },
    /// `version`: do not delete another one.
    Remove { path: String, dir: bool, version: Option<FileVersion>, mine: Vec<(u64, i64)> },
    Set { path: String, mtime: Option<i64>, exec: Option<bool>, version: FileVersion },
}

/// The new content of a file.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Put {
    pub path: String,
    /// The version on the server that the change comes from. None: the file is new.
    pub base: Option<FileVersion>,
    /// The version that the programs here see until the server has it.
    pub version: FileVersion,
    /// The file with the bytes.
    pub stage: Id,
    pub size: u64,
    pub mtime: i64,
    pub exec: bool,
    /// Sizes and times of saves before, that the server can have.
    pub mine: Vec<(u64, i64)>,
}

impl Job {
    fn versions(&mut self) -> Option<&mut FileVersion> {
        match self {
            Job::Put(p) => p.base.as_mut(),
            Job::Rename { version, .. } | Job::Remove { version, .. } => version.as_mut(),
            Job::Set { version, .. } => Some(version),
            Job::MakeDir { .. } => None,
        }
    }
    /// The names that it needs, the same for all computers.
    fn names(&self) -> Vec<String> {
        let mut all = vec![crate::proto::name_key(self.path())];
        if let Job::Rename { to, .. } = self {
            all.push(crate::proto::name_key(to));
        }
        all
    }
    pub fn path(&self) -> &str {
        match self {
            Job::Put(p) => &p.path,
            Job::MakeDir { path } | Job::Remove { path, .. } | Job::Set { path, .. } => path,
            Job::Rename { from, .. } => from,
        }
    }
}

/// The jobs of a group. If all of them go again in the same order, the result is the same. So no name can
/// be there two times, and no folder together with something in it. Only a new folder can.
#[derive(Default)]
struct Group {
    /// True: a new folder.
    names: HashMap<String, bool>,
    /// The folders around the names.
    around: HashSet<String>,
}
impl Group {
    fn fits(&self, j: &Job) -> bool {
        j.names().iter().all(|n| {
            !self.names.contains_key(n) && !self.around.contains(n) && n.match_indices('/').all(|(i, _)| self.names.get(&n[..i]).is_none_or(|new| *new))
        })
    }
    /// `sent`: it is on the server. If not, nothing that needs its names can go before it.
    fn add(&mut self, j: &Job, sent: bool) {
        for n in j.names() {
            self.around.extend(n.match_indices('/').map(|(i, _)| n[..i].to_string()));
            let new = sent && matches!(j, Job::MakeDir { .. });
            self.names.entry(n).and_modify(|o| *o &= new).or_insert(new);
        }
    }
}

enum Step {
    Add(Job),
    Replace(i64, Job),
    Del(i64),
}

pub struct Local {
    dir: PathBuf,
    pub shelf: Shelf,
    q: Mutex<Queue>,
    count: AtomicUsize,
    pub wake: Condvar,
}

struct Queue {
    db: Connection,
    jobs: Vec<(i64, Job)>,
    /// These are on the way to the server.
    busy: HashSet<i64>,
    /// Stages that an open file still uses.
    live: HashSet<Id>,
    open: HashMap<Id, Arc<Stage>>,
    /// It grows with each change from here. A list from before must not get in.
    age: u64,
    /// The names that changed here, with the age. An older answer of the server says nothing about them.
    touched: VecDeque<(u64, String)>,
    /// The versions that the server gave to our changes.
    became: HashMap<FileVersion, FileVersion>,
    lists: HashMap<String, Arc<Vec<Entry>>>,
    /// Lists that are newer in memory than on the disk.
    newer: HashSet<String>,
    /// Versions that nobody needs soon. Not at once: the answer to a change from here can still
    /// be on the way, and it says that the content has another version now.
    old: Vec<(Instant, FileVersion, u64)>,
    /// The server has the change already. Only the lists change.
    mirror: bool,
}

fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}
fn away(what: &str) -> Fault {
    Fault::Offline(format!("{what} is not on this computer"))
}
fn broken(e: impl std::fmt::Display) -> Fault {
    Fault::Io(format!("cannot keep the change on this computer: {e}"))
}
/// The path after a move.
fn moved(path: &str, from: &str, to: &str) -> Option<String> {
    let rest = path.strip_prefix(from)?;
    (rest.is_empty() || rest.starts_with('/')).then(|| format!("{to}{rest}"))
}

impl Queue {
    fn touch(&mut self, path: &str) {
        if self.touched.len() >= TOUCHED {
            self.touched.pop_front();
        }
        self.touched.push_back((self.age, crate::proto::name_key(path)));
    }
    /// The names in this folder that this computer knows better than an answer to a question from
    /// `age`. True: the change is of this name itself, and not of something in it.
    /// None: that is so for the whole folder.
    fn ours(&self, dir: &str, age: u64) -> Option<HashMap<String, bool>> {
        let dir = crate::proto::name_key(dir);
        if self.age != age && self.touched.len() >= TOUCHED && self.touched[0].0 > age {
            return None;
        }
        let mut out = HashMap::new();
        let mut add = |k: String| {
            let rest = if dir.is_empty() { Some(&k[..]) } else { k.strip_prefix(&dir).and_then(|r| r.strip_prefix('/')) };
            if let Some(r) = rest.filter(|r| !r.is_empty()) {
                let (name, itself) = r.split_once('/').map_or((r, true), |r| (r.0, false));
                *out.entry(name.to_string()).or_default() |= itself;
            }
            moved(&dir, &k, "").is_none()
        };
        for (_, j) in &self.jobs {
            // A new time of a folder changes nothing in it.
            let whole = !matches!(j, Job::Set { .. });
            if !add(crate::proto::name_key(j.path())) && whole {
                return None;
            }
            if let Job::Rename { to, .. } = j
                && !add(crate::proto::name_key(to))
            {
                return None;
            }
        }
        for (_, k) in self.touched.iter().rev().take_while(|t| t.0 > age) {
            if !add(k.clone()) {
                return None;
            }
        }
        Some(out)
    }

    /// No change that waits has to do with these paths. Then an answer of the server about them is
    /// true here also. A change of another file can start to wait while the server works.
    fn apart(&self, paths: &[&str]) -> bool {
        let paths: Vec<String> = paths.iter().map(|p| crate::proto::name_key(p)).collect();
        let near = |p: &str| {
            let k = crate::proto::name_key(p);
            paths.iter().any(|p| moved(p, &k, "").is_some() || moved(&k, p, "").is_some())
        };
        !self.jobs.iter().any(|(_, j)| near(j.path()) || matches!(j, Job::Rename { to, .. } if near(to)))
    }
}

impl Local {
    pub fn open(dir: &Path, shelf: Shelf) -> Result<Arc<Self>> {
        std::fs::create_dir_all(dir.join("files"))?;
        #[cfg(unix)]
        std::fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
        let file = dir.join("drive.db");
        let (db, jobs) = match Self::read(&file, &shelf) {
            Ok(r) => r,
            Err(e) => {
                // It can have changes in it that nobody else has. So it stays, under another name.
                let old = dir.join(format!("damaged-{}", crate::state::now()));
                log!("{} is damaged: {e:#}. It is in {} now", file.display(), old.display());
                std::fs::create_dir_all(&old)?;
                for n in ["drive.db", "drive.db-wal", "drive.db-shm", "files"] {
                    let _ = std::fs::rename(dir.join(n), old.join(n));
                }
                std::fs::create_dir_all(dir.join("files"))?;
                Self::read(&file, &shelf)?
            }
        };
        let used: HashSet<String> = jobs.iter().filter_map(|(_, j)| if let Job::Put(p) = j { Some(hex(&p.stage)) } else { None }).collect();
        // Changes that did not end before a crash.
        for f in std::fs::read_dir(dir.join("files"))?.flatten() {
            if !f.file_name().to_str().is_some_and(|n| used.contains(n)) {
                let _ = std::fs::remove_file(f.path());
            }
        }
        let count = AtomicUsize::new(jobs.len());
        let q = Queue { db, jobs, busy: HashSet::new(), live: HashSet::new(), open: HashMap::new(), age: 0, touched: VecDeque::new(), became: HashMap::new(), lists: HashMap::new(), newer: HashSet::new(), old: vec![], mirror: false };
        Ok(Arc::new(Local { dir: dir.into(), shelf, q: Mutex::new(q), count, wake: Condvar::new() }))
    }

    fn read(file: &Path, shelf: &Shelf) -> Result<(Connection, Vec<(i64, Job)>)> {
        let db = Connection::open(file)?;
        db.busy_timeout(Duration::from_secs(5))?;
        db.execute_batch(
            "PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;
             CREATE TABLE IF NOT EXISTS list (key BLOB PRIMARY KEY, data BLOB NOT NULL) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS job (seq INTEGER PRIMARY KEY AUTOINCREMENT, data BLOB NOT NULL);
             CREATE TABLE IF NOT EXISTS number (name TEXT PRIMARY KEY, n INTEGER NOT NULL);",
        )?;
        let ok: String = db.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
        anyhow::ensure!(ok == "ok", "{ok}");
        let mut jobs = Vec::new();
        {
            let mut q = db.prepare("SELECT seq, data FROM job ORDER BY seq")?;
            for r in q.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?)))? {
                let (seq, data) = r?;
                let data = shelf.unseal(&data).context("a change has another key")?;
                jobs.push((seq, postcard::from_bytes(&data)?));
            }
        }
        Ok((db, jobs))
    }

    /// The number of changes that wait in a drive that is not open. It needs no key.
    pub fn count(dir: &Path) -> Result<usize> {
        let file = dir.join("drive.db");
        if !file.exists() {
            return Ok(0);
        }
        let n: i64 = Connection::open_with_flags(file, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?.query_row("SELECT count(*) FROM job", [], |r| r.get(0))?;
        Ok(n as usize)
    }

    /// The changes that wait.
    pub fn pending(&self) -> usize {
        self.count.load(Ordering::SeqCst)
    }
    pub fn age(&self) -> u64 {
        self.q.lock().unwrap().age
    }
    pub fn stage_path(&self, id: &Id) -> PathBuf {
        self.dir.join("files").join(hex(id))
    }

    /// Counts the rounds of the kept folders.
    pub fn next_round(&self) -> Result<i64> {
        let q = self.q.lock().unwrap();
        q.db.execute("INSERT INTO number VALUES ('round', 1) ON CONFLICT (name) DO UPDATE SET n = n + 1", [])?;
        drop(q);
        self.round()
    }
    pub fn round(&self) -> Result<i64> {
        Ok(self.q.lock().unwrap().db.query_row("SELECT coalesce(max(n), 0) FROM number WHERE name = 'round'", [], |r| r.get(0))?)
    }

    // ---- the lists ----

    fn key(&self, path: &str) -> [u8; 16] {
        self.shelf.blind("folder", path)
    }

    fn get(&self, q: &mut Queue, path: &str) -> Option<Arc<Vec<Entry>>> {
        if let Some(l) = q.lists.get(path) {
            return Some(l.clone());
        }
        if q.newer.contains(path) {
            return None;
        }
        let data: Vec<u8> = q.db.query_row("SELECT data FROM list WHERE key = ?1", params![self.key(path)], |r| r.get(0)).optional().ok()??;
        let l: Arc<Vec<Entry>> = Arc::new(postcard::from_bytes(&self.shelf.unseal(&data)?).ok()?);
        if q.lists.len() >= LISTS {
            self.flush(q);
            q.lists.clear();
        }
        q.lists.insert(path.into(), l.clone());
        Some(l)
    }

    /// Brings the lists that changed in memory to the disk.
    fn flush(&self, q: &mut Queue) {
        let all: Vec<_> = q.newer.drain().collect();
        if all.is_empty() {
            return;
        }
        let all = all.into_iter().map(|p| { let l = q.lists.get(&p).cloned(); (p, l) }).collect();
        if let Err(e) = self.write(q, all, vec![]) {
            log!("cannot keep the lists of folders: {e}");
        }
    }
    pub fn flush_lists(&self) {
        let old: Vec<_> = {
            let q = &mut *self.q.lock().unwrap();
            self.flush(q);
            let n = q.old.partition_point(|o| o.0.elapsed() > Duration::from_secs(30));
            q.old.drain(..n).collect()
        };
        for (_, v, parts) in old {
            self.shelf.drop_version(v, parts);
        }
    }

    /// The server did this change. The lists here must show it too, also if the connection
    /// breaks now. A list that is not here does not matter.
    fn mirror(&self, paths: &[&str], f: impl FnOnce(&mut Queue) -> Result<(), Fault>) {
        // The lock stays until the end: a change without the server must not get in here.
        let q = &mut *self.q.lock().unwrap();
        if q.apart(paths) {
            q.mirror = true;
            let _ = f(q);
            q.mirror = false;
        }
    }
    pub fn removed(&self, path: &str, dir: bool) {
        self.mirror(&[path], |q| self.remove_in(q, path, dir));
    }
    pub fn renamed(&self, from: &str, to: &str, new: Option<(FileVersion, Attr)>) {
        if let Some((was, a)) = new.filter(|n| n.1.kind == Kind::File) {
            self.shelf.renew(was, a.version, a.size.div_ceil(crate::vfs::BLOCK));
        }
        self.mirror(&[from, to], |q| {
            self.rename_in(q, from, to, true)?;
            if let Some((_, a)) = new.filter(|n| n.1.kind == Kind::File) {
                let (dir, name) = split(to);
                let l = self.get(q, dir).ok_or(Fault::NotFound)?;
                self.change(q, vec![(dir.into(), Some(Self::with(&l, "", Some(Entry { name: name.into(), attr: a }))))], vec![])?;
            }
            Ok(())
        });
    }
    /// The server has a new folder.
    pub fn made(&self, path: &str, attr: Attr) {
        self.saved(path, attr);
        self.mirror(&[path], |q| self.change(q, vec![(path.into(), Some(Default::default()))], vec![]));
    }
    /// The file has these attributes on the server now.
    pub fn saved(&self, path: &str, attr: Attr) {
        let q = &mut *self.q.lock().unwrap();
        let (dir, name) = split(path);
        if q.apart(&[path])
            && let Some(l) = self.get(q, dir)
        {
            q.age += 1;
            q.touch(path);
            q.lists.insert(dir.into(), Self::with(&l, "", Some(Entry { name: name.into(), attr })));
            q.newer.insert(dir.into());
        }
    }

    pub fn list(&self, path: &str) -> Result<Arc<Vec<Entry>>, Fault> {
        let q = &mut *self.q.lock().unwrap();
        let real = self.real(q, path)?;
        self.get(q, &real).ok_or_else(|| away("this folder"))
    }
    /// The folder with its real upper and lower case, if its list is here and the server can say
    /// something new about it.
    pub fn real_dir(&self, path: &str) -> Option<String> {
        let q = &mut *self.q.lock().unwrap();
        self.real(q, path).ok().filter(|d| self.get(q, d).is_some() && q.ours(d, q.age).is_some())
    }
    pub fn knows(&self, path: &str) -> bool {
        self.get(&mut self.q.lock().unwrap(), path).is_some()
    }

    /// The lists of this folder and of all folders above it are here. A program needs all of them.
    pub fn knows_way(&self, dir: &str) -> bool {
        let q = &mut *self.q.lock().unwrap();
        self.get(q, "").is_some() && (dir.is_empty() || dir.match_indices('/').map(|(i, _)| &dir[..i]).chain([dir]).all(|d| self.get(q, d).is_some()))
    }

    /// The path of a folder as it is on the server.
    fn real(&self, q: &mut Queue, dir: &str) -> Result<String, Fault> {
        if dir.is_empty() || self.get(q, dir).is_some() { Ok(dir.into()) } else { self.look(q, dir).map(|r| r.0) }
    }

    fn look(&self, q: &mut Queue, path: &str) -> Result<(String, Attr), Fault> {
        let (dir, name) = split(path);
        let dir = self.real(q, dir)?;
        let l = self.get(q, &dir).ok_or_else(|| away("this folder"))?;
        let e = l.iter().find(|e| e.name == name).or_else(|| {
            let key = name_key(name);
            l.iter().find(|e| name_key(&e.name) == key)
        });
        e.map(|e| (crate::vfs::join(&dir, &e.name), e.attr)).ok_or(Fault::NotFound)
    }

    pub fn find(&self, path: &str) -> Result<(String, Attr), Fault> {
        self.look(&mut self.q.lock().unwrap(), path)
    }

    /// The list that the server gave. `age`: from before the question.
    /// While changes wait, only the names without a change from here. False: it cannot be used.
    pub fn save_list(&self, path: &str, new: &Arc<Vec<Entry>>, age: u64) -> bool {
        let q = &mut *self.q.lock().unwrap();
        let Some(ours) = q.ours(path, age) else { return false };
        let old = self.get(q, path);
        let mixed;
        let new = if ours.is_empty() {
            new
        } else {
            // The names with a change from here stay as they are here.
            let Some(old) = &old else { return false };
            let there: HashSet<String> = new.iter().map(|e| name_key(&e.name)).collect();
            // Another computer deleted a folder, and a change in it waits. The folder comes back then.
            let mine = |e: &&Entry| {
                let k = name_key(&e.name);
                ours.get(&k).is_some_and(|itself| *itself || !there.contains(&k))
            };
            let mut l: Vec<Entry> = new.iter().filter(|e| !mine(e)).chain(old.iter().filter(mine)).cloned().collect();
            l.sort_by(|a, b| a.name.cmp(&b.name));
            mixed = Arc::new(l);
            &mixed
        };
        if old.as_ref() == Some(new) {
            return true;
        }
        let now: HashSet<FileVersion> = new.iter().map(|e| e.attr.version).collect();
        self.flush(q);
        let _ = q.db.pragma_update(None, "synchronous", "NORMAL");
        if let Err(e) = self.write(q, vec![(path.into(), Some(new.clone()))], vec![]) {
            log!("cannot keep the list of a folder: {e}");
            return false;
        }
        for e in old.iter().flat_map(|l| l.iter()).filter(|e| !now.contains(&e.attr.version)) {
            if e.attr.kind == Kind::File {
                // A file that moved gets a new version too.
                q.old.push((Instant::now(), e.attr.version, e.attr.size.div_ceil(crate::vfs::BLOCK)));
            } else if !new.iter().any(|n| n.name == e.name) {
                // The lists in it do no harm. They go when the folder is made again.
                let _ = self.write(q, vec![(crate::vfs::join(path, &e.name), None)], vec![]);
            }
        }
        true
    }

    // ---- the changes ----

    /// All of it gets on the disk, or nothing.
    fn write(&self, q: &mut Queue, lists: Vec<(String, Option<Arc<Vec<Entry>>>)>, steps: Vec<Step>) -> Result<(), Fault> {
        let mut added = vec![];
        let t = q.db.transaction().map_err(broken)?;
        for (path, l) in &lists {
            let key = self.key(path);
            match l {
                Some(l) => {
                    let data = self.shelf.seal(&postcard::to_stdvec(&**l).map_err(broken)?);
                    t.prepare_cached("INSERT OR REPLACE INTO list VALUES (?1, ?2)").and_then(|mut s| s.execute(params![key, data])).map_err(broken)?;
                }
                None => {
                    t.execute("DELETE FROM list WHERE key = ?1", params![key]).map_err(broken)?;
                }
            }
        }
        for s in &steps {
            let data = |j: &Job| postcard::to_stdvec(j).map(|d| self.shelf.seal(&d)).map_err(broken);
            match s {
                Step::Add(j) => {
                    t.execute("INSERT INTO job (data) VALUES (?1)", params![data(j)?]).map_err(broken)?;
                    added.push(t.last_insert_rowid());
                }
                Step::Replace(n, j) => {
                    t.execute("UPDATE job SET data = ?2 WHERE seq = ?1", params![n, data(j)?]).map_err(broken)?;
                }
                Step::Del(n) => {
                    t.execute("DELETE FROM job WHERE seq = ?1", params![n]).map_err(broken)?;
                }
            }
        }
        t.commit().map_err(broken)?;
        for (path, l) in lists {
            match l {
                Some(l) => q.lists.insert(path, l),
                None => q.lists.remove(&path),
            };
        }
        let mut added = added.into_iter();
        for s in steps {
            match s {
                Step::Add(j) => q.jobs.push((added.next().unwrap(), j)),
                Step::Replace(n, j) => q.jobs.iter_mut().filter(|x| x.0 == n).for_each(|x| x.1 = j.clone()),
                Step::Del(n) => q.jobs.retain(|x| x.0 != n),
            }
        }
        self.count.store(q.jobs.len(), Ordering::SeqCst);
        Ok(())
    }

    /// A change from here. After a power cut, it must still be there.
    fn change(&self, q: &mut Queue, lists: Vec<(String, Option<Arc<Vec<Entry>>>)>, steps: Vec<Step>) -> Result<(), Fault> {
        q.age += 1;
        for (path, l) in &lists {
            // The entries that are new, different or gone.
            let old = self.get(q, path);
            let old: HashMap<&str, &Attr> = old.iter().flat_map(|l| l.iter().map(|e| (e.name.as_str(), &e.attr))).collect();
            let new: HashMap<&str, &Attr> = l.iter().flat_map(|l| l.iter().map(|e| (e.name.as_str(), &e.attr))).collect();
            let names = old.iter().filter(|e| new.get(e.0) != Some(e.1)).chain(new.iter().filter(|e| !old.contains_key(e.0)));
            for n in names {
                q.touch(&crate::vfs::join(path, n.0));
            }
        }
        for s in &steps {
            // The server can have done it, and the question was before that.
            match s {
                Step::Del(n) => {
                    let all: Vec<_> = q.jobs.iter().filter(|j| j.0 == *n).flat_map(|(_, j)| [Some(j.path().to_string()), if let Job::Rename { to, .. } = j { Some(to.clone()) } else { None }]).flatten().collect();
                    all.iter().for_each(|p| q.touch(p));
                }
                Step::Add(j) | Step::Replace(_, j) => q.touch(j.path()),
            }
        }
        if q.mirror {
            for (path, l) in lists {
                q.newer.insert(path.clone());
                match l {
                    Some(l) => q.lists.insert(path, l),
                    None => q.lists.remove(&path),
                };
            }
            return Ok(());
        }
        self.flush(q);
        q.db.pragma_update(None, "synchronous", "FULL").map_err(broken)?;
        self.write(q, lists, steps)?;
        self.wake.notify_all();
        Ok(())
    }

    /// The waiting content with this version. Not if it is on the way.
    fn put_of(q: &Queue, v: &FileVersion) -> Option<(i64, Put)> {
        q.jobs.iter().filter(|j| !q.busy.contains(&j.0)).find_map(|(n, j)| match j {
            Job::Put(p) if p.version == *v => Some((*n, p.clone())),
            _ => None,
        })
    }

    fn with(l: &[Entry], out: &str, add: Option<Entry>) -> Arc<Vec<Entry>> {
        let mut l: Vec<Entry> = l.iter().filter(|e| e.name != out && add.as_ref().is_none_or(|a| a.name != e.name)).cloned().collect();
        if let Some(a) = add {
            let i = l.partition_point(|e| e.name < a.name);
            l.insert(i, a);
        }
        Arc::new(l)
    }

    /// The folder and the name for something new.
    fn place(&self, q: &mut Queue, path: &str) -> Result<(String, String, Arc<Vec<Entry>>), Fault> {
        if !good_path(path) || path.is_empty() || path.split('/').next() == Some(".farfold") {
            return Err(Fault::AccessDenied);
        }
        let (dir, name) = split(path);
        let dir = self.real(q, dir)?;
        let l = self.get(q, &dir).ok_or_else(|| away("this folder"))?;
        Ok((dir, name.into(), l))
    }

    pub fn make_dir(&self, path: &str) -> Result<Attr, Fault> {
        let q = &mut *self.q.lock().unwrap();
        if self.look(q, path).is_ok() {
            return Err(Fault::Exists);
        }
        let (dir, name, l) = self.place(q, path)?;
        let attr = Attr { kind: Kind::Dir, size: 0, mtime: crate::edit::time_now(), exec: true, version: FileVersion(crate::edit::new_id()) };
        let real = crate::vfs::join(&dir, &name);
        let lists = vec![(dir, Some(Self::with(&l, "", Some(Entry { name, attr })))), (real.clone(), Some(Default::default()))];
        self.change(q, lists, vec![Step::Add(Job::MakeDir { path: real })])?;
        Ok(attr)
    }

    /// A new empty file. `stage` is its file with the bytes.
    pub fn create(&self, path: &str, exec: bool, stage: Id) -> Result<Attr, Fault> {
        let q = &mut *self.q.lock().unwrap();
        if self.look(q, path).is_ok() {
            return Err(Fault::Exists);
        }
        let (dir, name, l) = self.place(q, path)?;
        let attr = Attr { kind: Kind::File, size: 0, mtime: crate::edit::time_now(), exec, version: FileVersion(crate::edit::new_id()) };
        let path = crate::vfs::join(&dir, &name);
        let put = Put { path, base: None, version: attr.version, stage, size: 0, mtime: attr.mtime, exec, mine: vec![] };
        q.live.insert(stage);
        self.change(q, vec![(dir, Some(Self::with(&l, "", Some(Entry { name, attr }))))], vec![Step::Add(Job::Put(put))])?;
        Ok(attr)
    }

    /// The new content of a file. `from`: the version that it started from. The attributes get
    /// a new version.
    pub fn commit(&self, path: &str, from: FileVersion, stage: Id, attr: Attr, mine: &[(u64, i64)]) -> Result<Attr, Fault> {
        self.commit_in(&mut self.q.lock().unwrap(), path, Some(from), stage, attr, mine)
    }
    /// The same for a whole file that is ready. `from`: None if it is new. If another file has its
    /// name on the server then, both stay.
    #[cfg_attr(not(any(windows, test)), allow(dead_code))]
    pub fn bring(&self, path: &str, from: Option<FileVersion>, stage: Id, attr: Attr) -> Result<Attr, Fault> {
        let q = &mut *self.q.lock().unwrap();
        let path = match self.look(q, path) {
            Ok((_, a)) if a.kind == Kind::Dir => return Err(Fault::IsADirectory),
            Ok((real, _)) => real,
            Err(_) => path.to_string(),
        };
        self.commit_in(q, &path, from, stage, attr, &[])
    }
    fn commit_in(&self, q: &mut Queue, path: &str, from: Option<FileVersion>, stage: Id, mut attr: Attr, mine: &[(u64, i64)]) -> Result<Attr, Fault> {
        attr.version = FileVersion(crate::edit::new_id());
        let (dir, name) = split(path);
        let lists = match self.get(q, dir) {
            Some(l) => vec![(dir.to_string(), Some(Self::with(&l, "", Some(Entry { name: name.into(), attr }))))],
            None => vec![],
        };
        let mut put = Put { path: path.into(), base: from, version: attr.version, stage, size: attr.size, mtime: attr.mtime, exec: attr.exec, mine: mine.to_vec() };
        let mut out = None;
        let step = if let Some((n, old)) = from.and_then(|f| Self::put_of(q, &f)) {
            // The later changes in the queue come after it, for example a new name.
            (put.path, put.base) = (old.path, old.base);
            // The answer for the old one can be lost too.
            put.mine.extend(old.mine.into_iter().chain([(old.size, old.mtime)]));
            out = Some(old.stage);
            Step::Replace(n, Job::Put(put))
        } else {
            while let Some(b) = put.base.and_then(|b| q.became.get(&b)) {
                put.base = Some(*b);
            }
            Step::Add(Job::Put(put))
        };
        let step = match step {
            // Only the last ones matter: before them, the server had an answer for us.
            Step::Replace(n, Job::Put(mut p)) => {
                let more = p.mine.len().saturating_sub(64);
                p.mine.drain(more.min(1)..more);
                Step::Replace(n, Job::Put(p))
            }
            s => s,
        };
        self.change(q, lists, vec![step])?;
        if let Some(s) = out {
            self.discard(q, &s);
        }
        Ok(attr)
    }

    pub fn remove(&self, path: &str, dir: bool) -> Result<(), Fault> {
        self.remove_in(&mut self.q.lock().unwrap(), path, dir)
    }
    fn remove_in(&self, q: &mut Queue, path: &str, dir: bool) -> Result<(), Fault> {
        let (real, a) = self.look(q, path)?;
        match (a.kind, dir) {
            (Kind::Dir, false) => return Err(Fault::IsADirectory),
            (Kind::File, true) => return Err(Fault::NotADirectory),
            _ => {}
        }
        let (d, name) = split(&real);
        let l = self.get(q, d).ok_or_else(|| away("this folder"))?;
        let mut lists = vec![(d.to_string(), Some(Self::with(&l, name, None)))];
        let mut steps = vec![];
        let mut out = None;
        let mut version = (!dir).then_some(a.version);
        let mut mine = vec![(a.size, a.mtime)];
        if dir {
            if !self.get(q, &real).ok_or_else(|| away("this folder"))?.is_empty() {
                return Err(Fault::NotEmpty);
            }
            lists.push((real.clone(), None));
        } else if let Some((n, p)) = Self::put_of(q, &a.version)
            && p.path == real
        {
            steps.push(Step::Del(n));
            out = Some(p.stage);
            // The server can have a new file too, if its answer got lost.
            version = p.base.or(version);
            mine.extend(p.mine);
        }
        steps.push(Step::Add(Job::Remove { path: real, dir, version, mine }));
        self.change(q, lists, steps)?;
        if let Some(s) = out {
            self.discard(q, &s);
        }
        Ok(())
    }

    pub fn rename(&self, from: &str, to: &str, replace: bool) -> Result<(), Fault> {
        self.rename_in(&mut self.q.lock().unwrap(), from, to, replace)
    }
    fn rename_in(&self, q: &mut Queue, from: &str, to: &str, replace: bool) -> Result<(), Fault> {
        let (from, a) = self.look(q, from)?;
        let (dir, name, l) = self.place(q, to)?;
        let mut to = crate::vfs::join(&dir, &name);
        if from == to {
            return Ok(());
        }
        if a.kind == Kind::Dir && moved(&to, &from, "").is_some() {
            return Err(Fault::BadRequest);
        }
        // Only other upper and lower case is the same file.
        let old = self.look(q, &to).ok().filter(|o| o.0 != from);
        let mut lists = vec![];
        let (mut steps, mut out) = (vec![], vec![]);
        if let Some((real, o)) = &old {
            if !replace {
                return Err(Fault::Exists);
            }
            match (a.kind, o.kind) {
                (Kind::Dir, Kind::File) => return Err(Fault::NotADirectory),
                (Kind::File, Kind::Dir) => return Err(Fault::IsADirectory),
                (Kind::Dir, Kind::Dir) if !self.get(q, real).ok_or_else(|| away("this folder"))?.is_empty() => return Err(Fault::NotEmpty),
                _ => {}
            }
            // The file keeps its name, as on the server.
            to = real.clone();
        }
        let name = split(&to).1.to_string();
        // The names.
        let (fd, fname) = split(&from);
        let entry = Entry { name: name.clone(), attr: a };
        if fd == dir {
            lists.push((dir.clone(), Some(Self::with(&l, fname, Some(entry)))));
        } else {
            let fl = self.get(q, fd).ok_or_else(|| away("this folder"))?;
            lists.push((fd.into(), Some(Self::with(&fl, fname, None))));
            lists.push((dir.clone(), Some(Self::with(&l, "", Some(entry)))));
        }
        if a.kind == Kind::Dir {
            let mut todo = vec![from.clone()];
            while let Some(d) = todo.pop() {
                let Some(l) = self.get(q, &d) else { continue };
                todo.extend(l.iter().filter(|e| e.attr.kind == Kind::Dir).map(|e| crate::vfs::join(&d, &e.name)));
                lists.push((d.clone(), None));
                lists.push((moved(&d, &from, &to).unwrap(), Some(l)));
            }
        }
        // The changes. The one that goes away does not have to get to the server.
        let mut base = old.as_ref().map(|o| o.1.version);
        let mut mine: Vec<_> = old.iter().map(|o| (o.1.size, o.1.mtime)).collect();
        if let Some((n, p)) = base.and_then(|v| Self::put_of(q, &v))
            && p.path == to
        {
            steps.push(Step::Del(n));
            out.push(p.stage);
            base = p.base;
            mine.extend(p.mine);
        }
        match Self::put_of(q, &a.version) {
            // Many programs write a new file and give it the name of the old one. That is a
            // change of the old one, and the server must see it so.
            Some((n, mut p)) if p.base.is_none() && p.path == from => {
                steps.push(Step::Del(n));
                // The server can have it under the old name, if its answer got lost.
                let was = p.mine.iter().copied().chain([(p.size, p.mtime)]).collect();
                steps.push(Step::Add(Job::Remove { path: from, dir: false, version: Some(p.version), mine: was }));
                (p.path, p.base) = (to, base);
                p.mine = mine;
                steps.push(Step::Add(Job::Put(p)));
            }
            _ => {
                let version = (a.kind == Kind::File).then_some(a.version);
                steps.push(Step::Add(Job::Rename { from, to, replace: replace || old.is_some(), version }));
            }
        }
        self.change(q, lists, steps)?;
        for s in out {
            self.discard(q, &s);
        }
        Ok(())
    }

    pub fn set(&self, path: &str, mtime: Option<i64>, exec: Option<bool>) -> Result<Attr, Fault> {
        let q = &mut *self.q.lock().unwrap();
        let (real, mut a) = self.look(q, path)?;
        let version = a.version;
        a.mtime = mtime.unwrap_or(a.mtime);
        a.exec = exec.unwrap_or(a.exec);
        let (dir, name) = split(&real);
        let l = self.get(q, dir).ok_or_else(|| away("this folder"))?;
        let list = Self::with(&l, "", Some(Entry { name: name.into(), attr: a }));
        let step = match Self::put_of(q, &version) {
            Some((n, mut p)) => {
                (p.mtime, p.exec) = (a.mtime, a.exec);
                Step::Replace(n, Job::Put(p))
            }
            None => Step::Add(Job::Set { path: real.clone(), mtime, exec, version }),
        };
        self.change(q, vec![(dir.into(), Some(list))], vec![step])?;
        Ok(a)
    }

    // ---- the files with the bytes ----

    pub fn use_stage(&self, id: Id) {
        self.q.lock().unwrap().live.insert(id);
    }
    /// The open file does not need it any more.
    pub fn leave_stage(&self, id: &Id) {
        let q = &mut *self.q.lock().unwrap();
        q.live.remove(id);
        self.discard(q, id);
        self.wake.notify_all();
    }
    fn discard(&self, q: &mut Queue, id: &Id) {
        if q.live.contains(id) || q.jobs.iter().any(|j| matches!(&j.1, Job::Put(p) if p.stage == *id)) {
            return;
        }
        q.open.remove(id);
        let _ = std::fs::remove_file(self.stage_path(id));
    }

    /// The bytes of a version that the server does not have.
    pub fn stage_of(&self, v: &FileVersion) -> Option<Arc<Stage>> {
        if self.pending() == 0 {
            return None;
        }
        let q = &mut *self.q.lock().unwrap();
        let p = q.jobs.iter().find_map(|(_, j)| match j {
            Job::Put(p) if p.version == *v => Some(p.clone()),
            _ => None,
        })?;
        if let Some(s) = q.open.get(&p.stage)
            && s.size() == p.size
        {
            return Some(s.clone());
        }
        let s = Arc::new(Stage::open(&self.stage_path(&p.stage), &self.shelf, p.size).ok()?);
        // An open file writes to it. Then read it from the disk each time.
        if !q.live.contains(&p.stage) {
            if q.open.len() > 64 {
                q.open.clear();
            }
            q.open.insert(p.stage, s.clone());
        }
        Some(s)
    }

    /// The bytes of a change are the content of this version now.
    pub fn adopt(&self, s: &Stage, version: FileVersion, stop: &dyn Fn() -> bool) {
        const B: u64 = crate::vfs::BLOCK;
        for i in 0..s.size().div_ceil(B) {
            let Ok(d) = s.read(i * B, B as usize) else { return };
            if stop() || !self.shelf.put_now(version, i, &d, None).unwrap_or(false) {
                return;
            }
        }
    }

    // ---- to the server ----

    /// The next changes. They are on the way then. More than one only if their order does not matter:
    /// small new contents of different files.
    pub fn next(&self) -> Vec<(i64, Job)> {
        const MANY: usize = 64;
        const SMALL: u64 = 4 << 20;
        let q = &mut *self.q.lock().unwrap();
        let mut out: Vec<(i64, Job)> = vec![];
        let (mut group, mut size) = (Group::default(), 0);
        for (n, j) in q.jobs.iter().take(5000) {
            // It is on the server, but maybe not on its disk.
            if q.busy.contains(n) {
                group.add(j, true);
                continue;
            }
            // It must wait for that. Many programs write a new file and then rename it, so the other
            // files do not wait with it.
            if !group.fits(j) {
                group.add(j, false);
                continue;
            }
            let small = matches!(j, Job::Put(p) if p.size <= SMALL);
            if let Job::Put(p) = j {
                size += p.size;
            }
            if !out.is_empty() && (!small || size > 4 * SMALL) {
                break;
            }
            // In one batch, all go at the same time.
            group.add(j, false);
            out.push((*n, j.clone()));
            if !small || out.len() >= MANY {
                break;
            }
        }
        q.busy.extend(out.iter().map(|j| j.0));
        out
    }
    /// It did not work now. It can change again.
    pub fn put_back(&self, n: i64) {
        self.q.lock().unwrap().busy.remove(&n);
    }
    /// An open file uses the stage. `copy` is one that stays as it is.
    pub fn swap_stage(&self, n: i64, copy: Id) -> Result<(), Fault> {
        let q = &mut *self.q.lock().unwrap();
        let Some((_, Job::Put(mut p))) = q.jobs.iter().find(|j| j.0 == n).cloned() else { return Ok(()) };
        let old = std::mem::replace(&mut p.stage, copy);
        self.change(q, vec![], vec![Step::Replace(n, Job::Put(p))])?;
        // The program can have closed the file since the copy. Then nobody else throws it away.
        self.discard(q, &old);
        Ok(())
    }
    pub fn is_live(&self, stage: &Id) -> bool {
        self.q.lock().unwrap().live.contains(stage)
    }

    /// The server has it on its disk. `now`: the version there, for a change of a file.
    pub fn done(&self, n: i64, now: Option<(FileVersion, FileVersion)>) -> Result<(), Fault> {
        let q = &mut *self.q.lock().unwrap();
        q.busy.remove(&n);
        let Some(i) = q.jobs.iter().position(|j| j.0 == n) else { return Ok(()) };
        let job = q.jobs[i].1.clone();
        let (mut lists, mut steps) = (vec![], vec![Step::Del(n)]);
        if let Some((old, new)) = now {
            for (n, j) in &q.jobs[i + 1..] {
                let mut j = j.clone();
                if let Some(v) = j.versions().filter(|v| **v == old) {
                    *v = new;
                    steps.push(Step::Replace(*n, j));
                }
            }
            // Where the file is now, after the later moves.
            let mut path = if let Job::Rename { to, .. } = &job { to.clone() } else { job.path().to_string() };
            for (_, j) in &q.jobs[i + 1..] {
                if let Job::Rename { from, to, .. } = j {
                    path = moved(&path, from, to).unwrap_or(path);
                }
            }
            let (dir, name) = split(&path);
            if let Some(l) = self.get(q, dir)
                && let Some(e) = l.iter().find(|e| e.name == name && e.attr.version == old)
            {
                let mut e = e.clone();
                e.attr.version = new;
                lists.push((dir.to_string(), Some(Self::with(&l, "", Some(e)))));
            }
            q.became.insert(old, new);
            self.shelf.became(old, new);
        }
        self.change(q, lists, steps)?;
        if q.jobs.is_empty() && q.live.is_empty() {
            q.became.clear();
        }
        if let Job::Put(p) = &job {
            self.discard(q, &p.stage);
        }
        Ok(())
    }

    /// Waits for a new change.
    pub fn wait(&self, long: Duration) {
        let q = self.q.lock().unwrap();
        let _ = self.wake.wait_timeout(q, long).unwrap();
    }
}

pub fn hex(id: &Id) -> String {
    data_encoding::HEXLOWER.encode(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Limits, Store};

    fn local(t: &Path) -> Arc<Local> {
        let s = Store::open(&t.join("s"), Some(Limits { most: 0, leave: 0 })).unwrap();
        Local::open(&t.join("l"), s.shelf(&[1; 32])).unwrap()
    }
    fn file(name: &str, v: u8) -> Entry {
        Entry { name: name.into(), attr: Attr { kind: Kind::File, size: 5, mtime: 1, exec: false, version: FileVersion([v; 16]) } }
    }
    fn dir(name: &str) -> Entry {
        Entry { name: name.into(), attr: Attr { kind: Kind::Dir, ..file("", 0).attr } }
    }
    #[test]
    fn a_file_that_closes_during_its_copy_leaves_nothing() {
        let t = tempfile::tempdir().unwrap();
        let l = local(t.path());
        l.save_list("", &Arc::new(vec![]), l.age());
        let (id, copy) = ([1; 16], [2; 16]);
        let s = Stage::new(&l.stage_path(&id), &l.shelf, 0).unwrap();
        s.sync().unwrap();
        l.create("f", false, id).unwrap();
        let n = l.next()[0].0;
        assert!(l.is_live(&id));
        s.copy_to(&l.stage_path(&copy)).unwrap();
        // The program closes the file now, before the job gets the copy.
        l.leave_stage(&id);
        l.swap_stage(n, copy).unwrap();
        assert!(l.stage_path(&copy).exists() && !l.stage_path(&id).exists());
        l.done(n, None).unwrap();
        assert!(!l.stage_path(&copy).exists());
    }
    fn jobs(l: &Local) -> Vec<Job> {
        l.q.lock().unwrap().jobs.iter().map(|j| j.1.clone()).collect()
    }
    fn write(l: &Local, path: &str) -> FileVersion {
        let id = crate::edit::new_id();
        let a = l.create(path, false, id).unwrap();
        Stage::new(&l.stage_path(&id), &l.shelf, 0).unwrap().sync().unwrap();
        let a = l.commit(path, a.version, id, Attr { size: 0, ..a }, &[]).unwrap();
        l.leave_stage(&id);
        a.version
    }

    #[test]
    fn changes_wait_in_order_and_survive_a_restart() {
        let t = tempfile::tempdir().unwrap();
        let l = local(t.path());
        l.save_list("", &Arc::new(vec![dir("Docs"), file("Readme.md", 1), file("b", 2)]), 0);
        l.save_list("Docs", &Arc::new(vec![file("x", 3)]), 0);
        assert_eq!(l.find("docs/X").unwrap().0, "Docs/x");
        assert_eq!(l.find("no"), Err(Fault::NotFound));
        assert!(matches!(l.list("b/c"), Err(Fault::Offline(_))));
        // A program saves: a new file takes the name of the old one. The server sees one change of it.
        write(&l, "tmp");
        l.rename("tmp", "readme.md", true).unwrap();
        let [Job::Remove { .. }, Job::Put(p)] = &jobs(&l)[..] else { panic!("{:?}", jobs(&l)) };
        assert_eq!((p.path.as_str(), p.base), ("Readme.md", Some(FileVersion([1; 16]))));
        // A file that nobody saw. Nothing is left of it.
        write(&l, "Docs/lock");
        l.remove("Docs/lock", false).unwrap();
        assert_eq!(jobs(&l).len(), 3);
        l.make_dir("new").unwrap();
        l.rename("Docs", "new/D", false).unwrap();
        assert_eq!(l.rename("b", "new", false), Err(Fault::Exists));
        assert_eq!(l.remove("new", true), Err(Fault::NotEmpty));
        l.remove("new/D/x", false).unwrap();
        let want = jobs(&l);
        assert_eq!(want.len(), 6);
        assert_eq!(want[5], Job::Remove { path: "new/D/x".into(), dir: false, version: Some(FileVersion([3; 16])), mine: vec![(5, 1)] });
        // The server's list must not hide the changes, but the changes of others come.
        let names = |l: &Local, d: &str| l.list(d).unwrap().iter().map(|e| e.name.clone()).collect::<Vec<_>>();
        let age = l.age();
        assert!(l.save_list("", &Arc::new(vec![dir("Docs"), file("Readme.md", 1), file("other", 7)]), age));
        assert_eq!(names(&l, ""), ["Readme.md", "new", "other"]);
        assert_ne!(l.find("readme.md").unwrap().1.version, FileVersion([1; 16]));
        // The server knows nothing yet about what is in the new folder.
        assert!(!l.save_list("new", &Arc::new(vec![]), age));
        drop(l);
        let l = local(t.path());
        assert_eq!(jobs(&l), want);
        assert_eq!(l.list("").unwrap().iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["Readme.md", "new", "other"]);
        assert!(l.list("new/d").unwrap().is_empty());
        assert!(l.stage_of(&l.find("README.md").unwrap().1.version).is_some());
        assert_eq!(std::fs::read_dir(t.path().join("l/files")).unwrap().count(), 1);
    }

    #[test]
    fn an_answer_of_the_server_counts_while_other_files_wait() {
        let t = tempfile::tempdir().unwrap();
        let l = local(t.path());
        l.save_list("", &Arc::new(vec![dir("d"), file("a", 1), file("b", 2), file("c", 3)]), 0);
        l.save_list("d", &Arc::new(vec![]), 0);
        // The server does the next changes. Before its answers come, "a" and "d/w" start to wait.
        l.rename("a", "a2", false).unwrap();
        l.create("d/w", false, crate::edit::new_id()).unwrap();
        let jobs = l.pending();
        l.saved("new", file("new", 5).attr);
        l.removed("b", false);
        l.renamed("c", "c2", Some((FileVersion([3; 16]), file("c2", 6).attr)));
        l.made("e", dir("e").attr);
        // These have to do with the changes that wait. The answers are older.
        l.saved("a", file("a", 7).attr);
        l.saved("A2", file("A2", 7).attr);
        l.removed("d", true);
        let names = |p: &str| l.list(p).unwrap().iter().map(|e| e.name.clone()).collect::<Vec<_>>().join(" ");
        assert_eq!((names("").as_str(), names("d").as_str(), names("e").as_str()), ("a2 c2 d e new", "w", ""));
        assert_eq!(l.find("c2").unwrap().1.version, FileVersion([6; 16]));
        assert_eq!(l.pending(), jobs);
        // It is also there after a start.
        l.flush_lists();
        drop(l);
        let l = local(t.path());
        assert!(l.find("new").is_ok() && l.find("b").is_err() && l.pending() == jobs);
    }

    #[test]
    fn only_different_files_go_together() {
        let t = tempfile::tempdir().unwrap();
        let l = local(t.path());
        l.save_list("", &Arc::new(vec![file("a", 1), file("big", 2), file("z", 3)]), 0);
        let put = |name: &str, from: u8, size: u64| {
            let id = crate::edit::new_id();
            Stage::new(&l.stage_path(&id), &l.shelf, 0).unwrap();
            l.bring(name, (from > 0).then_some(FileVersion([from; 16])), id, Attr { size, ..file(name, from).attr }).unwrap().version
        };
        put("a", 1, 5);
        put("b", 0, 5);
        let c = put("c", 0, 5);
        put("big", 2, 50 << 20);
        put("d", 0, 5);
        l.rename("z", "y", false).unwrap();
        put("e", 0, 5);
        put("E", 0, 6);
        let next = || l.next().iter().map(|(n, j)| (*n, j.path().to_string())).collect::<Vec<_>>();
        let names = |b: &[(i64, String)]| b.iter().map(|j| j.1.clone()).collect::<Vec<_>>().join(" ");
        let b = next();
        assert_eq!(names(&b), "a b c");
        // One did not work. It stays the first one, and only it can still change.
        for (n, _) in b.iter().filter(|j| j.1 != "c") {
            l.done(*n, None).unwrap();
        }
        l.put_back(b[2].0);
        l.bring("c", Some(c), crate::edit::new_id(), file("c", 9).attr).unwrap();
        for want in ["c", "big", "d", "z", "e"] {
            let b = next();
            assert_eq!(names(&b), want);
            l.done(b[0].0, None).unwrap();
        }
        // The same name for all computers.
        assert_eq!(names(&next()), "e");
        assert_eq!(l.pending(), 1);
    }

    #[test]
    fn what_needs_a_sent_change_waits_until_it_is_stored() {
        let t = tempfile::tempdir().unwrap();
        let l = local(t.path());
        l.save_list("", &Arc::new(vec![]), 0);
        let put = |name: &str| {
            let id = crate::edit::new_id();
            Stage::new(&l.stage_path(&id), &l.shelf, 0).unwrap();
            l.bring(name, None, id, file("x", 9).attr).unwrap();
        };
        let next = || l.next().iter().map(|(n, j)| (*n, j.path().to_string())).collect::<Vec<_>>();
        let names = |b: &[(i64, String)]| b.iter().map(|j| j.1.clone()).collect::<Vec<_>>().join(" ");
        // As rsync does it.
        put("t1");
        let first = next();
        assert_eq!(names(&first), "t1");
        l.rename("t1", "f1", true).unwrap();
        l.make_dir("d").unwrap();
        put("d/x");
        put("T1");
        put("other");
        // The rename needs t1, and the new T1 needs the rename. The folder does not wait, and it can
        // get files before it is stored.
        let dir = next();
        assert_eq!(names(&dir), "d");
        let files = next();
        assert_eq!(names(&files), "d/x other");
        assert_eq!(names(&next()), "");
        // The server lost all of it: the same again, in the same order.
        for (n, _) in first.iter().chain(&dir).chain(&files) {
            l.put_back(*n);
        }
        assert_eq!(names(&next()), "t1");
        assert_eq!(names(&next()), "d");
        assert_eq!(names(&next()), "d/x other");
        l.done(first[0].0, None).unwrap();
        assert_eq!(names(&next()), "t1", "the rename");
        assert_eq!(names(&next()), "");
        assert_eq!(l.pending(), 5);
    }

    #[test]
    fn later_changes_follow_the_version_of_the_server() {
        let t = tempfile::tempdir().unwrap();
        let l = local(t.path());
        l.save_list("", &Arc::new(vec![file("a", 1)]), 0);
        let id = crate::edit::new_id();
        Stage::new(&l.stage_path(&id), &l.shelf, 0).unwrap();
        let v = l.commit("a", FileVersion([1; 16]), id, file("a", 1).attr, &[]).unwrap().version;
        l.rename("a", "b", false).unwrap();
        // The first change is on the way when the program saves again.
        let (n, _) = l.next().remove(0);
        let id2 = crate::edit::new_id();
        Stage::new(&l.stage_path(&id2), &l.shelf, 0).unwrap();
        l.commit("b", v, id2, file("b", 1).attr, &[]).unwrap();
        let (s1, s2) = (FileVersion([11; 16]), FileVersion([12; 16]));
        l.done(n, Some((v, s1))).unwrap();
        let (n, j) = l.next().remove(0);
        assert_eq!(j, Job::Rename { from: "a".into(), to: "b".into(), replace: false, version: Some(s1) });
        l.done(n, Some((s1, s2))).unwrap();
        let (n, Job::Put(p)) = l.next().remove(0) else { panic!() };
        assert_eq!((p.path.as_str(), p.base), ("b", Some(s2)));
        l.done(n, Some((p.version, FileVersion([13; 16])))).unwrap();
        assert_eq!(l.pending(), 0);
        assert_eq!(l.find("b").unwrap().1.version, FileVersion([13; 16]));
        assert_eq!(std::fs::read_dir(t.path().join("l/files")).unwrap().count(), 0);
    }
}
