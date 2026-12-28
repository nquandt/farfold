//! What is in a share, by content: to say if a file is here already, where, and where it was before.
//!
//! The list is a database on the disk of the server, one for each share. SQLite needs a fast disk, and
//! a share can be on a slow one. So the share gets a whole copy of it from time to time, in its own
//! folder. What is there now can be found again by reading everything. What was there before cannot.
use crate::state::now;
use crate::disk::{Answer, File, How, Meta, What};
use crate::proto::{Fault, Found, How as Where, Want, name_key};
use crate::server::{OWN, Share};
use crate::vfs::join;
use anyhow::{Context, Result};
use md5::Digest;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

const COPY: &str = "index.db";
/// Several steps of a program are one change: it writes a new file, and then gives it the old name.
const QUIET: Duration = Duration::from_millis(if cfg!(test) { 300 } else { 2000 });
const SOON: Duration = Duration::from_secs(20);
/// How often the share gets a copy. A large one is a large upload.
const OFTEN: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 3600 });
const SELDOM: Duration = Duration::from_secs(86400);
const LARGE: u64 = 20 << 20;
/// Without news of the system, it looks at everything after this time.
const BLIND: Duration = Duration::from_secs(1800);
/// Seconds, after a file could not be read.
const AGAIN: i64 = 600;

pub struct Index {
    db: Mutex<Connection>,
    file: PathBuf,
    new: AtomicBool,
    /// It saw all names since the start.
    seen: AtomicBool,
    /// There is news that it did not look at yet.
    news: AtomicBool,
}

/// One content at one place. The same numbers mean that nobody changed it.
#[derive(Clone, Copy, PartialEq)]
struct Same {
    id: i64,
    size: i64,
    mtime: i64,
    changed: i64,
}
impl Same {
    fn of(m: &Meta) -> Self {
        Same { id: m.id as i64, size: m.size as i64, mtime: m.time(), changed: m.changed.0.wrapping_mul(1_000_000_000).wrapping_add(m.changed.1) }
    }
    fn read(r: &Row) -> rusqlite::Result<Self> {
        Ok(Same { id: r.get("id")?, size: r.get("size")?, mtime: r.get("mtime")?, changed: r.get("changed")? })
    }
    /// A new name changes only `changed`.
    fn moved(&self, o: &Same) -> bool {
        (self.id, self.size, self.mtime) == (o.id, o.size, o.mtime)
    }
}
type Sums = ([u8; 32], [u8; 16]);

fn last(path: &str) -> String {
    name_key(path.rsplit('/').next().unwrap_or(path))
}

impl Index {
    /// `dir`: the folder of the server for all of them. A new server takes the copy that is in the share.
    pub fn open(dir: &Path, share: &Share) -> Result<Self> {
        std::fs::create_dir_all(dir)?;
        let name = blake3::hash(share.place().as_os_str().as_encoded_bytes()).to_hex();
        let file = dir.join(format!("{}.db", &name[..16]));
        if !file.exists()
            && let Ok(f) = share.root().folder_in(OWN).and_then(|o| o.file(COPY, How::Read))
        {
            let part = file.with_extension("part");
            let to = std::fs::File::create(&part)?;
            let mut at = 0;
            loop {
                let d = f.read_all(at, 1 << 20).map_err(anyhow::Error::from)?;
                if d.is_empty() {
                    break;
                }
                std::os::unix::fs::FileExt::write_all_at(&to, &d, at)?;
                at += d.len() as u64;
            }
            to.sync_all()?;
            std::fs::rename(part, &file)?;
        }
        let db = match Self::base(&file) {
            Ok(db) => db,
            Err(e) => {
                log!("{}: the index is damaged, a new one begins: {e:#}", share.name);
                for end in ["db", "db-wal", "db-shm"] {
                    let f = file.with_extension(end);
                    if f.exists() {
                        std::fs::rename(&f, file.with_extension(format!("{end}.damaged")))?;
                    }
                }
                Self::base(&file)?
            }
        };
        // It can have changes from before a restart that the copy does not have.
        Ok(Index { db: Mutex::new(db), file, new: AtomicBool::new(true), seen: AtomicBool::new(false), news: AtomicBool::new(true) })
    }

    fn base(file: &Path) -> Result<Connection> {
        let db = Connection::open(file)?;
        db.busy_timeout(Duration::from_secs(5))?;
        // `sure`: 1: the sums are right. 0: read it. Below 0: it could not be read at this time.
        db.execute_batch(
            "PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;
             CREATE TABLE IF NOT EXISTS file (path TEXT PRIMARY KEY, name TEXT NOT NULL, hash BLOB, md5 BLOB, id INTEGER NOT NULL, size INTEGER NOT NULL, mtime INTEGER NOT NULL, changed INTEGER NOT NULL, sure INTEGER NOT NULL) WITHOUT ROWID;
             CREATE INDEX IF NOT EXISTS file_hash ON file (hash);
             CREATE INDEX IF NOT EXISTS file_md5 ON file (md5);
             CREATE INDEX IF NOT EXISTS file_name ON file (name);
             CREATE INDEX IF NOT EXISTS file_id ON file (id);
             CREATE INDEX IF NOT EXISTS file_sure ON file (sure, size);
             CREATE TABLE IF NOT EXISTS was (hash BLOB NOT NULL, path TEXT NOT NULL, md5 BLOB, id INTEGER NOT NULL, size INTEGER NOT NULL, mtime INTEGER NOT NULL, changed INTEGER NOT NULL, until INTEGER NOT NULL, why TEXT NOT NULL, next TEXT, PRIMARY KEY (hash, path)) WITHOUT ROWID;
             CREATE INDEX IF NOT EXISTS was_id ON was (id);
             CREATE INDEX IF NOT EXISTS was_md5 ON was (md5);
             CREATE INDEX IF NOT EXISTS was_path ON was (path);",
        )?;
        let ok: String = db.query_row("PRAGMA quick_check(1)", [], |r| r.get(0))?;
        anyhow::ensure!(ok == "ok", "{ok}");
        Ok(db)
    }

    // ---- names ----

    /// Takes what the disk says about these paths, and all that is in them. An empty path: everything.
    fn look(&self, share: &Share, paths: &BTreeSet<String>) -> Result<()> {
        let root = share.root();
        let (mut here, mut gone) = (vec![], vec![]);
        for p in paths {
            let p = p.trim_end_matches('/');
            if p == OWN || p.starts_with(&format!("{OWN}/")) {
                continue;
            }
            let from = here.len();
            match root.meta_in(p) {
                Ok(m) if m.is_file() => here.push((p.to_string(), Same::of(&m))),
                Ok(m) if m.what == What::Folder => walk(share, p, &mut here)?,
                Ok(_) | Err(Fault::NotFound | Fault::NotADirectory | Fault::AccessDenied) => {}
                Err(e) => return Err(e.into()),
            }
            let there: HashSet<&str> = here[from..].iter().map(|h| &*h.0).collect();
            gone.extend(self.under(p)?.into_iter().filter(|g| !there.contains(&**g)));
        }
        // A disk that goes away can look like an empty folder.
        if paths.contains("") && here.is_empty() && !gone.is_empty() && root.meta(OWN).is_err() {
            anyhow::bail!("the folder is empty suddenly");
        }
        let mut db = self.db.lock().unwrap();
        let t = db.transaction()?;
        let mut n = 0;
        for (p, s) in &here {
            n += name(&t, p, s)? as usize;
        }
        for p in &gone {
            lose(&t, p)?;
        }
        t.commit()?;
        if n + gone.len() > 0 {
            self.new.store(true, Ordering::Relaxed);
        }
        Ok(())
    }

    fn under(&self, p: &str) -> Result<Vec<String>> {
        let db = self.db.lock().unwrap();
        if p.is_empty() {
            return Ok(db.prepare("SELECT path FROM file")?.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?);
        }
        // `0` is the letter after `/`.
        Ok(db.prepare("SELECT path FROM file WHERE path = ?1 OR (path > ?1 || '/' AND path < ?1 || '0')")?.query_map([p], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
    }

    // ---- contents ----

    /// Reads one file. False: there is nothing to do.
    fn read_one(&self, share: &Share) -> Result<bool> {
        let next: Option<String> = self.db.lock().unwrap().query_row("SELECT path FROM file WHERE sure <= 0 AND sure > ?1 ORDER BY sure DESC, size LIMIT 1", [-1i64], |r| r.get(0)).optional()?;
        let next = match next {
            Some(p) => p,
            None => match self.db.lock().unwrap().query_row("SELECT path FROM file WHERE sure < 0 AND -sure < ?1 LIMIT 1", [now() as i64 - AGAIN], |r| r.get(0)).optional()? {
                Some(p) => p,
                None => return Ok(false),
            },
        };
        let r = share.root().file_in(&next).and_then(|f| sums(&f));
        let mut db = self.db.lock().unwrap();
        let t = db.transaction()?;
        match r {
            Ok(Some((s, sums))) => {
                content(&t, &next, &s, &sums)?;
                self.new.store(true, Ordering::Relaxed);
            }
            // Somebody writes to it now. It gets one more turn after the others.
            Ok(None) => drop(t.execute("UPDATE file SET sure = ?2 WHERE path = ?1", params![next, AGAIN - now() as i64 - 10])?),
            // The news about this comes too.
            Err(Fault::NotFound) => lose(&t, &next)?,
            Err(e) => {
                log!("{}: cannot read {next} for the index: {e}", share.name);
                t.execute("UPDATE file SET sure = ?2 WHERE path = ?1", params![next, -(now() as i64)])?;
            }
        }
        t.commit()?;
        Ok(true)
    }

    /// Old versions from before the index.
    fn read_old(&self, share: &Share) -> Result<()> {
        let all = share.old().map_err(anyhow::Error::from)?;
        if all.is_empty() {
            return Ok(());
        }
        let old = share.own("old").map_err(anyhow::Error::from)?;
        for o in all.iter().filter(|o| o.why != "unfinished") {
            let Ok(m) = old.meta(&o.id) else { continue };
            let known = self.db.lock().unwrap().query_row("SELECT 1 FROM was WHERE id = ?1 AND size = ?2 AND mtime = ?3", params![m.id as i64, m.size as i64, m.time()], |_| Ok(())).optional()?;
            if known.is_none()
                && let Ok(Some((s, sums))) = old.file(&o.id, How::Read).and_then(|f| sums(&f))
            {
                let mut db = self.db.lock().unwrap();
                let t = db.transaction()?;
                past(&t, &o.path, &s, &sums.0, Some(&sums.1), o.time, &o.why, None)?;
                t.commit()?;
                self.new.store(true, Ordering::Relaxed);
            }
        }
        Ok(())
    }

    // ---- the copy ----

    fn copy(&self, share: &Share) -> Result<()> {
        let part = self.file.with_extension("copy");
        let _ = std::fs::remove_file(&part);
        self.db.lock().unwrap().execute("VACUUM INTO ?1", [part.to_string_lossy()])?;
        let (from, own) = (std::fs::File::open(&part)?, share.root().private(OWN).map_err(anyhow::Error::from)?);
        let put = || -> Answer<()> {
            let to = own.file("index.new", How::Private)?;
            let (mut at, mut b) = (0, vec![0; 1 << 20]);
            loop {
                let n = std::os::unix::fs::FileExt::read_at(&from, &mut b, at).map_err(|e| Fault::Io(e.to_string()))?;
                if n == 0 {
                    break;
                }
                to.write_all(&b[..n], at)?;
                at += n as u64;
            }
            to.sync()?;
            own.rename("index.new", &own, COPY)
        };
        let r = put();
        let _ = std::fs::remove_file(&part);
        r.map_err(|e| anyhow::anyhow!("{e}"))
    }

    fn size(&self) -> u64 {
        std::fs::metadata(&self.file).map_or(0, |m| m.len())
    }

    // ---- questions ----

    /// Where each of these is. And how many files it did not read yet: a "no" is not sure until 0.
    pub fn have(&self, share: &Share, want: &[Want]) -> Result<(Vec<Vec<Found>>, u64)> {
        let root = share.root();
        let mut old = None;
        let (mut all, mut changed) = (vec![], false);
        for w in want {
            let mut found = vec![];
            let db = self.db.lock().unwrap();
            let now: Vec<(String, Same)> = db.prepare_cached("SELECT * FROM file WHERE hash = ?1 AND size = ?2 AND sure = 1 LIMIT 5")?.query_map(params![w.hash, w.size as i64], |r| Ok((r.get("path")?, Same::read(r)?)))?.collect::<rusqlite::Result<_>>()?;
            let was: Vec<(String, Same, i64, String, Option<String>)> = db.prepare_cached("SELECT * FROM was WHERE hash = ?1 AND size = ?2 ORDER BY until DESC LIMIT 5")?.query_map(params![w.hash, w.size as i64], |r| Ok((r.get("path")?, Same::read(r)?, r.get("until")?, r.get("why")?, r.get("next")?)))?.collect::<rusqlite::Result<_>>()?;
            let names: Vec<String> = db.prepare_cached("SELECT path FROM file WHERE name = ?1 LIMIT 5")?.query_map([name_key(&w.name)], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
            drop(db);
            // The person can delete a file because of this answer. So look again.
            let n = now.len();
            found.extend(now.into_iter().filter(|(p, s)| root.meta_in(p).is_ok_and(|m| Same::of(&m) == *s)).map(|(path, _)| Found { path, how: Where::Here, time: 0, id: None }));
            changed |= found.len() < n;
            for (path, s, until, why, _) in was {
                let how = match &*why {
                    "changed" => Where::Changed,
                    "moved" => Where::Moved,
                    _ => Where::Deleted,
                };
                let id = if how == Where::Moved {
                    None
                } else {
                    if old.is_none() {
                        old = Some((share.old().unwrap_or_default(), share.own("old").ok()));
                    }
                    let (list, folder) = old.as_ref().unwrap();
                    list.iter().rev().find(|o| o.path == path && o.size == s.size as u64 && folder.as_ref().is_some_and(|f| f.meta(&o.id).is_ok_and(|m| Same::of(&m).moved(&s)))).map(|o| o.id.clone())
                };
                found.push(Found { path, how, time: until as u64, id });
            }
            if !found.iter().any(|f| f.how == Where::Here) {
                found.extend(names.into_iter().map(|path| Found { path, how: Where::Name, time: 0, id: None }));
            }
            all.push(found);
        }
        let mut n: i64 = self.db.lock().unwrap().query_row("SELECT count(*) FROM file WHERE sure <= 0", [], |r| r.get(0))?;
        if changed || !self.seen.load(Ordering::Relaxed) || self.news.load(Ordering::Relaxed) {
            n = n.max(1);
        }
        Ok((all, n as u64))
    }
}

/// All files in a folder.
fn walk(share: &Share, from: &str, all: &mut Vec<(String, Same)>) -> Answer<()> {
    let root = share.root();
    let mut rest = vec![from.to_string()];
    while let Some(dir) = rest.pop() {
        let f = match root.folder_in(&dir) {
            Ok(f) => f,
            Err(Fault::NotFound | Fault::NotADirectory | Fault::AccessDenied) => continue,
            Err(e) => return Err(e),
        };
        for (n, _) in f.list()? {
            if dir.is_empty() && n == OWN {
                continue;
            }
            match f.meta(&n) {
                Ok(m) if m.is_file() => all.push((join(&dir, &n), Same::of(&m))),
                Ok(m) if m.what == What::Folder => rest.push(join(&dir, &n)),
                Ok(_) | Err(Fault::NotFound | Fault::AccessDenied) => {}
                Err(e) => return Err(e),
            }
        }
    }
    Ok(())
}

/// None: it changed in the meantime.
fn sums(f: &File) -> Answer<Option<(Same, Sums)>> {
    let before = Same::of(&f.meta()?);
    let (mut a, mut b, mut at) = (blake3::Hasher::new(), md5::Md5::new(), 0);
    loop {
        let start = Instant::now();
        let d = f.read_all(at, 1 << 20)?;
        if d.is_empty() {
            break;
        }
        a.update(&d);
        b.update(&d);
        at += d.len() as u64;
        // The people come first.
        std::thread::sleep(start.elapsed() / 4);
    }
    Ok((Same::of(&f.meta()?) == before && at == before.size as u64).then(|| (before, (*a.finalize().as_bytes(), b.finalize().into()))))
}

/// A file is at this path. True if that is new.
fn name(t: &Transaction, path: &str, s: &Same) -> rusqlite::Result<bool> {
    let old = t.prepare_cached("SELECT * FROM file WHERE path = ?1")?.query_row([path], |r| Ok((Same::read(r)?, r.get::<_, i64>("sure")?))).optional()?;
    if old.is_some_and(|(o, sure)| o == *s && sure == 1) {
        return Ok(false);
    }
    // The same file with another name: nobody must read it again.
    if old.is_none_or(|(o, _)| o.id != s.id) {
        let sums = |r: &Row| Ok((r.get::<_, String>("path")?, r.get::<_, [u8; 32]>("hash")?, r.get::<_, [u8; 16]>("md5")?));
        let key = params![s.id, s.size, s.mtime];
        let from = t.prepare_cached("SELECT * FROM file WHERE id = ?1 AND size = ?2 AND mtime = ?3 AND sure = 1 LIMIT 1")?.query_row(key, sums).optional()?;
        let from = match from {
            None => t.prepare_cached("SELECT * FROM was WHERE id = ?1 AND size = ?2 AND mtime = ?3 AND md5 IS NOT NULL ORDER BY until DESC LIMIT 1")?.query_row(key, sums).optional()?,
            f => f,
        };
        if let Some((was, hash, md5)) = from {
            // It is back, or its disk was away for a moment.
            t.execute("DELETE FROM was WHERE hash = ?1 AND path = ?2 AND id = ?3 AND why != 'changed'", params![hash, path, s.id])?;
            // The news about the old name came first.
            t.execute("UPDATE was SET why = 'moved', next = ?3 WHERE hash = ?1 AND path = ?2 AND why = 'deleted' AND until > ?4", params![hash, was, path, now() as i64 - 60])?;
            content(t, path, s, &(hash, md5))?;
            return Ok(true);
        }
    }
    match old {
        // The old numbers stay with the old sums, until somebody read the new content.
        Some(_) => t.execute("UPDATE file SET sure = 0 WHERE path = ?1", [path])?,
        None => t.execute("INSERT INTO file (path, name, id, size, mtime, changed, sure) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0)", params![path, last(path), s.id, s.size, s.mtime, s.changed])?,
    };
    Ok(true)
}

/// The path has this content now.
fn content(t: &Transaction, path: &str, s: &Same, sums: &Sums) -> rusqlite::Result<()> {
    let old = known(t, path)?;
    if let Some((o, hash, md5)) = old
        && hash != sums.0
    {
        past(t, path, &o, &hash, md5.as_ref(), now(), "changed", None)?;
    }
    t.execute(
        "INSERT INTO file (path, name, hash, md5, id, size, mtime, changed, sure) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 1)
         ON CONFLICT (path) DO UPDATE SET hash = ?3, md5 = ?4, id = ?5, size = ?6, mtime = ?7, changed = ?8, sure = 1",
        params![path, last(path), sums.0, sums.1, s.id, s.size, s.mtime, s.changed],
    )?;
    Ok(())
}

type Known = (Same, [u8; 32], Option<[u8; 16]>);
fn known(t: &Transaction, path: &str) -> rusqlite::Result<Option<Known>> {
    t.prepare_cached("SELECT * FROM file WHERE path = ?1 AND hash IS NOT NULL")?.query_row([path], |r| Ok((Same::read(r)?, r.get("hash")?, r.get("md5")?))).optional()
}

/// Nothing is at this path any more.
fn lose(t: &Transaction, path: &str) -> rusqlite::Result<()> {
    if let Some((s, hash, md5)) = known(t, path)? {
        let next: Option<String> = t.prepare_cached("SELECT path FROM file WHERE id = ?1 AND size = ?2 AND mtime = ?3 AND path != ?4 LIMIT 1")?.query_row(params![s.id, s.size, s.mtime, path], |r| r.get(0)).optional()?;
        past(t, path, &s, &hash, md5.as_ref(), now(), if next.is_some() { "moved" } else { "deleted" }, next.as_deref())?;
    }
    t.execute("DELETE FROM file WHERE path = ?1", [path])?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn past(t: &Transaction, path: &str, s: &Same, hash: &[u8; 32], md5: Option<&[u8; 16]>, until: u64, why: &str, next: Option<&str>) -> rusqlite::Result<()> {
    t.execute(
        "INSERT INTO was (hash, path, md5, id, size, mtime, changed, until, why, next) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT (hash, path) DO UPDATE SET md5 = ?3, id = ?4, mtime = ?6, changed = ?7, until = ?8, why = ?9, next = ?10 WHERE ?8 >= until",
        params![hash, path, md5, s.id, s.size, s.mtime, s.changed, until as i64, why, next],
    )?;
    Ok(())
}

/// Follows the share until it goes away.
pub fn start(share: &Arc<Share>, dir: PathBuf) {
    let index = match Index::open(&dir, share) {
        Ok(i) => Arc::new(i),
        Err(e) => return log!("{}: no index: {e:#}", share.name),
    };
    let _ = share.index.set(index.clone());
    let weak = Arc::downgrade(share);
    std::thread::spawn(move || follow(&weak, &index));
}

fn follow(weak: &Weak<Share>, index: &Index) {
    let (mut epoch, mut since) = (u64::MAX, 0);
    let mut paths = BTreeSet::from([String::new()]);
    let (mut first, mut last) = (Instant::now(), Instant::now());
    let (mut busy, mut old) = (true, true);
    // None: there is no copy yet, so make it when all files are read.
    let mut copied = weak.upgrade().filter(|s| s.root().meta_in(&join(OWN, COPY)).is_ok()).map(|_| Instant::now());
    let mut told = String::new();
    while let Some(s) = weak.upgrade() {
        let news = s.feed.wait(epoch, since, if busy { Duration::ZERO } else { Duration::from_millis(500) });
        (epoch, since) = (news.epoch, news.next);
        if news.all || !news.paths.is_empty() {
            if paths.is_empty() {
                first = Instant::now();
            }
            last = Instant::now();
            index.news.store(true, Ordering::Relaxed);
            if news.all {
                paths.insert(String::new());
            } else {
                paths.extend(news.paths);
            }
        } else if epoch == 0 && last.elapsed() > BLIND {
            paths.insert(String::new());
        }
        let r = (|| -> Result<bool> {
            if !paths.is_empty() && (last.elapsed() > QUIET || first.elapsed() > SOON) {
                let age = s.root_age();
                index.look(&s, &if paths.contains("") { BTreeSet::from([String::new()]) } else { paths.clone() })?;
                anyhow::ensure!(age == s.root_age(), "the disk went away");
                if paths.contains("") {
                    index.seen.store(true, Ordering::Relaxed);
                }
                paths.clear();
                index.news.store(false, Ordering::Relaxed);
            }
            // Large files take long. The news waits for so long.
            if index.read_one(&s)? {
                return Ok(true);
            }
            if std::mem::take(&mut old) {
                index.read_old(&s)?;
            }
            let wait = if index.size() > LARGE { SELDOM } else { OFTEN };
            if copied.is_none_or(|t| t.elapsed() > wait) && !s.stuck() && index.new.swap(false, Ordering::Relaxed) {
                copied = Some(Instant::now());
                index.copy(&s).inspect_err(|_| index.new.store(true, Ordering::Relaxed)).context("cannot put a copy of the index in the drive")?;
            }
            Ok(false)
        })();
        match r {
            Ok(b) => busy = b,
            Err(e) => {
                let text = format!("{e:#}");
                if told != text {
                    log!("{}: the index waits: {text}", s.name);
                    told = text;
                }
                busy = false;
                last = Instant::now();
                drop(s);
                std::thread::sleep(Duration::from_secs(if cfg!(test) { 1 } else { 5 }));
            }
        }
    }
}
