//! Parts of files on the disk of this computer. They are copies: the server has the original.
//!
//! Each part is one file, encrypted with the key of its drive. The database knows only a hash of
//! the name, so it tells nothing about the files. The key check also finds damaged parts.
//! When the space is full, parts that were read only on one occasion go first. So a backup or a
//! virus scan that reads everything does not push out the files of every day.
//! Losing any of this is no problem: farfold then asks the server again.
use crate::proto::FileVersion;
use anyhow::{Context, Result};
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

const GB: u64 = 1 << 30;
/// Parts that wait for the disk. When there are more, the new ones do not go to the disk.
const QUEUE: usize = 128;
const NONCE: usize = 24;
/// On a disk that is nearly full, this much is still there: without it, no opened file would work
/// without the server.
const SMALL: u64 = if cfg!(test) { 300_000 } else { GB };
/// But never less free space than this.
const LAST: u64 = 2 * GB;
/// A read this long after the first one shows that somebody came back to the file (seconds).
const LATER: u64 = if cfg!(test) { 2 } else { 60 };
/// The part of the space for files that somebody came back to, in percent.
const LOVED: u64 = 80;
/// Another number: the old list goes away.
const FORMAT: i64 = 3;
/// The classes of parts: read on one occasion, came back to, and kept because a person wants that.
const KEPT: i64 = 2;

/// How much of the disk farfold may use.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub most: u64,
    /// Always leave this much free for other programs.
    pub leave: u64,
}

impl Limits {
    /// 10% of the disk, but not more than 50 GB. A small disk keeps 10% free, a large one 10 GB.
    pub fn of(dir: &Path) -> Self {
        let total = fs4::total_space(dir).unwrap_or(0);
        Limits { most: (total / 10).min(50 * GB), leave: (total / 10).min(10 * GB) }
    }
}

type Key = [u8; 16];

pub struct Store {
    dir: PathBuf,
    db: Mutex<Connection>,
    limits: Mutex<Limits>,
    /// All bytes of all parts.
    size: AtomicU64,
    /// The bytes of the kept parts. They do not count for the most.
    kept: AtomicU64,
    used: Mutex<HashMap<Key, u64>>,
    write: SyncSender<([u8; 8], Key, Vec<u8>, Arc<XChaCha20Poly1305>)>,
}

/// The parts of one drive.
#[derive(Clone)]
pub struct Shelf {
    store: Arc<Store>,
    id: [u8; 8],
    names: [u8; 32],
    cipher: Arc<XChaCha20Poly1305>,
    /// Versions with the same content: the first one became the second one.
    same: Arc<Mutex<HashMap<FileVersion, FileVersion>>>,
    /// The folder on this computer has the bytes itself. A second copy is a waste.
    thin: Arc<AtomicBool>,
}

fn now() -> u64 {
    crate::state::now()
}

impl Store {
    pub fn open(dir: &Path, limits: Option<Limits>) -> Result<Arc<Self>> {
        std::fs::create_dir_all(dir)?;
        #[cfg(unix)]
        std::fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
        #[cfg(windows)]
        crate::service::no_index(dir);
        let db = match Self::database(dir) {
            Ok(d) => d,
            // It is only a list of copies. Start again with an empty one.
            Err(e) => {
                log!("the local copies start again: {e:#}");
                for n in ["parts.db", "parts.db-wal", "parts.db-shm"] {
                    let _ = std::fs::remove_file(dir.join(n));
                }
                Self::database(dir)?
            }
        };
        let size: i64 = db.query_row("SELECT coalesce(sum(size), 0) FROM part", [], |r| r.get(0))?;
        let (write, rx) = sync_channel(QUEUE);
        let s = Arc::new(Store {
            dir: dir.into(),
            db: Mutex::new(db),
            limits: Mutex::new(limits.unwrap_or_else(|| Limits::of(dir))),
            size: AtomicU64::new(size as u64),
            kept: AtomicU64::new(0),
            used: Default::default(),
            write,
        });
        s.count_kept()?;
        let weak = Arc::downgrade(&s);
        std::thread::spawn(move || Self::work(&weak, &rx));
        Ok(s)
    }

    fn database(dir: &Path) -> Result<Connection> {
        let db = Connection::open(dir.join("parts.db")).context("cannot open the list of local copies")?;
        let format: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if format != FORMAT {
            db.execute_batch(&format!("DROP TABLE IF EXISTS part; PRAGMA user_version = {FORMAT};"))?;
        }
        // A lost line after a power cut only means that a copy is not used.
        db.execute_batch(
            "PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;
             CREATE TABLE IF NOT EXISTS part (key BLOB PRIMARY KEY, size INTEGER NOT NULL, made INTEGER NOT NULL, used INTEGER NOT NULL, again INTEGER NOT NULL, shelf BLOB NOT NULL, round INTEGER NOT NULL) WITHOUT ROWID;
             CREATE INDEX IF NOT EXISTS oldest ON part (again, used);",
        )?;
        let ok: String = db.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
        anyhow::ensure!(ok == "ok", "the list of local copies is damaged");
        Ok(db)
    }

    /// `key` is the secret of the drive.
    pub fn shelf(self: &Arc<Self>, key: &[u8; 32]) -> Shelf {
        let part = |what: &str| blake3::derive_key(what, key);
        let names = part("farfold 2026 names of local copies");
        Shelf {
            store: self.clone(),
            id: blake3::hash(&names).as_bytes()[..8].try_into().unwrap(),
            names,
            cipher: Arc::new(XChaCha20Poly1305::new(&part("farfold 2026 content of local copies").into())),
            same: Default::default(),
            thin: Default::default(),
        }
    }

    /// The disk is nearly full, so there are only a few copies.
    pub fn is_tight(&self) -> bool {
        fs4::available_space(&self.dir).is_ok_and(|n| n < self.limits().leave)
    }

    pub fn size(&self) -> u64 {
        self.size.load(Ordering::Relaxed)
    }

    pub fn limits(&self) -> Limits {
        *self.limits.lock().unwrap()
    }

    /// None: the normal size. Too much goes away soon.
    pub fn set_most(&self, most: Option<u64>) {
        let most = most.unwrap_or_else(|| Limits::of(&self.dir).most);
        self.limits.lock().unwrap().most = most;
    }

    fn file(&self, key: &Key) -> PathBuf {
        let n = data_encoding::HEXLOWER.encode(key);
        self.dir.join(&n[..2]).join(n)
    }

    fn work(weak: &Weak<Store>, rx: &Receiver<([u8; 8], Key, Vec<u8>, Arc<XChaCha20Poly1305>)>) {
        let (mut last, mut told) = (Instant::now(), false);
        if let Some(s) = weak.upgrade() {
            s.sweep();
        }
        loop {
            let job = rx.recv_timeout(Duration::from_secs(5));
            let Some(s) = weak.upgrade() else { return };
            if let Ok((shelf, key, data, cipher)) = job
                && let Err(e) = s.put(&shelf, &key, &data, &cipher, None)
                && !std::mem::replace(&mut told, true)
            {
                log!("cannot keep local copies: {e:#}");
            }
            if last.elapsed() > Duration::from_secs(5) {
                last = Instant::now();
                if let Err(e) = s.tidy() {
                    log!("cannot tidy up the local copies: {e:#}");
                }
            }
        }
    }

    fn count_kept(&self) -> Result<u64> {
        let n: i64 = self.db.lock().unwrap().query_row("SELECT coalesce(sum(size), 0) FROM part WHERE again = ?1", params![KEPT], |r| r.get(0))?;
        self.kept.store(n as u64, Ordering::Relaxed);
        Ok(n as u64)
    }

    /// Bytes of the parts that can go away.
    fn loose(&self) -> u64 {
        self.size().saturating_sub(self.kept())
    }

    pub fn kept(&self) -> u64 {
        self.kept.load(Ordering::Relaxed)
    }

    /// False if there is no space for it. `keep`: it stays until a later round does not want it.
    fn put(&self, shelf: &[u8; 8], key: &Key, data: &[u8], cipher: &XChaCha20Poly1305, keep: Option<i64>) -> Result<bool> {
        let len = (data.len() + NONCE + 16) as u64;
        let l = self.limits();
        let free = fs4::available_space(&self.dir)?;
        if keep.is_some() {
            if free < l.leave + len {
                self.shrink(l.leave + len - free)?;
                if fs4::available_space(&self.dir)? < l.leave + len {
                    return Ok(false);
                }
            }
        } else if len > l.most || free < l.leave.min(LAST) + len {
            return Ok(false);
        } else if free < l.leave + len {
            if self.loose() + len > SMALL {
                self.shrink(self.loose() + len - SMALL + SMALL / 20)?;
            }
        } else if self.loose() + len > l.most {
            // Some more, so that this does not happen for each part.
            self.shrink((self.loose() + len - l.most) + l.most / 20)?;
        }
        let mut nonce = [0; NONCE];
        getrandom::fill(&mut nonce).map_err(|e| anyhow::anyhow!("{e}"))?;
        let mut all = nonce.to_vec();
        all.extend(cipher.encrypt(&XNonce::from(nonce), data).map_err(|_| anyhow::anyhow!("cannot encrypt"))?);
        let file = self.file(key);
        std::fs::create_dir_all(file.parent().unwrap())?;
        // A reader must not see half a file: it would think that the copy is damaged, and delete it.
        // Half a file after a crash or a power cut does no harm: its check fails.
        let new = file.with_extension("new");
        std::fs::write(&new, &all)?;
        if let Err(e) = std::fs::rename(&new, &file) {
            let _ = std::fs::remove_file(&new);
            return Err(e.into());
        }
        let db = self.db.lock().unwrap();
        let old: Option<(i64, i64, i64)> = db.query_row("SELECT size, again, round FROM part WHERE key = ?1", params![key], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional()?;
        let was = old.filter(|o| o.1 == KEPT).map(|o| o.2);
        let (class, round) = keep.or(was).map_or((0, 0), |n| (KEPT, n));
        db.execute("INSERT OR REPLACE INTO part VALUES (?1, ?2, ?3, ?3, ?4, ?5, ?6)", params![key, len as i64, now() as i64, class, shelf, round])?;
        if class == KEPT && was.is_none() {
            self.kept.fetch_add(len, Ordering::Relaxed);
        }
        self.size.fetch_add(len, Ordering::Relaxed);
        self.size.fetch_sub(old.map_or(0, |o| o.0) as u64, Ordering::Relaxed);
        Ok(true)
    }

    /// Deletes the copies that nobody used for the longest time.
    fn shrink(&self, need: u64) -> Result<()> {
        self.save_used()?;
        let mut sum = 0;
        while sum < need {
            let old: Vec<(Key, i64)> = {
                let db = self.db.lock().unwrap();
                let loved: i64 = db.query_row("SELECT coalesce(sum(size), 0) FROM part WHERE again = 1", [], |r| r.get(0))?;
                let too_many = loved as u64 > self.limits().most / 100 * LOVED;
                let get = |again: bool| -> rusqlite::Result<Vec<_>> {
                    let mut q = db.prepare_cached("SELECT key, size FROM part WHERE again = ?1 ORDER BY used LIMIT 64")?;
                    q.query_map([again], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()
                };
                let first = get(too_many)?;
                if first.is_empty() { get(!too_many)? } else { first }
            };
            if old.is_empty() {
                break;
            }
            for (key, size) in old {
                if sum >= need {
                    break;
                }
                self.forget(&key)?;
                sum += size as u64;
            }
        }
        Ok(())
    }

    fn forget(&self, key: &Key) -> Result<()> {
        match std::fs::remove_file(self.file(key)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        let old: Option<(i64, i64)> = self.db.lock().unwrap().query_row("DELETE FROM part WHERE key = ?1 RETURNING size, again", params![key], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
        if let Some((n, class)) = old {
            self.size.fetch_sub(n as u64, Ordering::Relaxed);
            if class == KEPT {
                self.kept.fetch_sub(n as u64, Ordering::Relaxed);
            }
        }
        Ok(())
    }

    fn save_used(&self) -> Result<()> {
        let used = std::mem::take(&mut *self.used.lock().unwrap());
        if used.is_empty() {
            return Ok(());
        }
        let mut db = self.db.lock().unwrap();
        let t = db.transaction()?;
        for (k, at) in used {
            t.execute("UPDATE part SET used = ?2, again = CASE again WHEN 2 THEN 2 ELSE again OR ?2 >= made + ?3 END WHERE key = ?1", params![k, at as i64, LATER as i64])?;
        }
        Ok(t.commit()?)
    }

    fn tidy(&self) -> Result<()> {
        self.save_used()?;
        // Other programs need the space.
        let (free, l) = (fs4::available_space(&self.dir)?, self.limits());
        let more = if free < l.leave.min(LAST) { self.loose() } else { self.loose().saturating_sub(SMALL) };
        let need = l.leave.saturating_sub(free).min(more).max(self.loose().saturating_sub(l.most));
        if need > 0 && self.loose() > 0 {
            self.shrink(need)?;
        }
        Ok(())
    }

    /// Files without a line in the list, from a crash. One time at the start.
    fn sweep(&self) {
        for d in std::fs::read_dir(&self.dir).into_iter().flatten().flatten().filter(|d| d.file_name().len() == 2) {
            for f in std::fs::read_dir(d.path()).into_iter().flatten().flatten() {
                let key = f.file_name().to_str().and_then(|n| data_encoding::HEXLOWER.decode(n.as_bytes()).ok());
                let known = key.is_some_and(|k| self.db.lock().unwrap().query_row("SELECT 1 FROM part WHERE key = ?1", params![k], |_| Ok(())).is_ok());
                if !known {
                    let _ = std::fs::remove_file(f.path());
                }
            }
        }
    }
}

impl Shelf {
    /// The version alone says which content it is. So a folder that moves keeps its parts.
    fn key(&self, version: FileVersion, index: u64) -> Key {
        let mut h = blake3::Hasher::new_keyed(&self.names);
        h.update(&version.0).update(&index.to_le_bytes());
        h.finalize().as_bytes()[..16].try_into().unwrap()
    }

    /// A name that tells nothing.
    pub fn blind(&self, what: &str, name: &str) -> [u8; 16] {
        let mut h = blake3::Hasher::new_keyed(&self.names);
        h.update(what.as_bytes()).update(&[0]).update(name.as_bytes());
        h.finalize().as_bytes()[..16].try_into().unwrap()
    }

    pub fn seal(&self, data: &[u8]) -> Vec<u8> {
        let mut nonce = [0; NONCE];
        getrandom::fill(&mut nonce).expect("the system gives random numbers");
        let mut all = nonce.to_vec();
        all.extend(self.cipher.encrypt(&XNonce::from(nonce), data).expect("it is short enough"));
        all
    }
    pub fn unseal(&self, all: &[u8]) -> Option<Vec<u8>> {
        let (nonce, body) = all.split_at_checked(NONCE)?;
        self.cipher.decrypt(&XNonce::from(<[u8; NONCE]>::try_from(nonce).unwrap()), body).ok()
    }

    pub fn get(&self, version: FileVersion, index: u64) -> Option<Vec<u8>> {
        let key = self.key(version, index);
        let all = std::fs::read(self.store.file(&key)).ok()?;
        match self.unseal(&all) {
            Some(d) => {
                self.store.used.lock().unwrap().insert(key, now());
                Some(d)
            }
            None => {
                // Damaged. The server has it.
                let _ = self.store.forget(&key);
                None
            }
        }
    }

    /// Later, and only if the disk is fast enough.
    pub fn put(&self, version: FileVersion, index: u64, data: &[u8]) {
        if self.thin.load(Ordering::Relaxed) {
            return;
        }
        let _ = self.store.write.try_send((self.id, self.key(version, index), data.to_vec(), self.cipher.clone()));
    }
    /// At once. False if there is no space.
    pub fn put_now(&self, version: FileVersion, index: u64, data: &[u8], keep: Option<i64>) -> Result<bool> {
        if keep.is_none() && self.thin.load(Ordering::Relaxed) {
            return Ok(false);
        }
        self.store.put(&self.id, &self.key(version, index), data, &self.cipher, keep)
    }

    /// True if the part is here. Then it stays.
    pub fn keep(&self, version: FileVersion, index: u64, round: i64) -> Result<bool> {
        let key = self.key(version, index);
        if !self.store.file(&key).exists() {
            return Ok(false);
        }
        let db = self.store.db.lock().unwrap();
        let old: Option<(i64, i64)> = db.query_row("SELECT size, again FROM part WHERE key = ?1", params![key], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
        let Some((size, class)) = old else { return Ok(false) };
        db.execute("UPDATE part SET again = ?2, round = ?3 WHERE key = ?1", params![key, KEPT, round])?;
        if class != KEPT {
            self.store.kept.fetch_add(size as u64, Ordering::Relaxed);
        }
        Ok(true)
    }
    /// The kept parts of older rounds are normal ones again.
    pub fn release(&self, round: i64) -> Result<()> {
        self.store.db.lock().unwrap().execute("UPDATE part SET again = 0 WHERE shelf = ?1 AND again = ?2 AND round < ?3", params![self.id, KEPT, round])?;
        self.store.count_kept().map(drop)
    }
    /// The same content has a new version, for example after a new name.
    pub fn renew(&self, old: FileVersion, new: FileVersion, parts: u64) {
        if old == new {
            return;
        }
        self.became(old, new);
        let mut db = self.store.db.lock().unwrap();
        let Ok(t) = db.transaction() else { return };
        for i in 0..parts {
            let (a, b) = (self.key(old, i), self.key(new, i));
            let to = self.store.file(&b);
            let _ = std::fs::create_dir_all(to.parent().unwrap());
            if std::fs::rename(self.store.file(&a), &to).is_ok() {
                let _ = t.execute("UPDATE OR REPLACE part SET key = ?2 WHERE key = ?1", params![a, b]);
            }
        }
        let _ = t.commit();
    }
    pub fn became(&self, old: FileVersion, new: FileVersion) {
        let mut s = self.same.lock().unwrap();
        // Without it, a file only comes one more time over the network.
        if s.len() > 100_000 {
            s.clear();
        }
        // No circle.
        s.remove(&new);
        s.insert(old, new);
    }
    /// The newest version that has the content of this one, as far as we know.
    pub fn newest(&self, mut v: FileVersion) -> FileVersion {
        let s = self.same.lock().unwrap();
        while let Some(n) = s.get(&v) {
            v = *n;
        }
        v
    }
    #[cfg_attr(not(any(windows, test)), allow(dead_code))]
    pub fn be_thin(&self) {
        self.thin.store(true, Ordering::Relaxed);
    }
    /// Nobody can use this version any more.
    pub fn drop_version(&self, version: FileVersion, parts: u64) {
        for i in 0..parts {
            let _ = self.store.forget(&self.key(version, i));
        }
    }
    /// Space for a file that changes here, with the space for other programs left free.
    /// How much of a file is here: 0 nothing, 1 a part, 2 all. For a large file, this looks only at
    /// some places of it.
    pub fn how_much(&self, version: FileVersion, parts: u64) -> u8 {
        let n = parts.min(32);
        let here = (0..n).filter(|i| self.store.file(&self.key(version, if n < 2 { 0 } else { i * (parts - 1) / (n - 1) })).exists()).count() as u64;
        if here == n { 2 } else { (here > 0) as u8 }
    }
    pub fn has_space(&self, len: u64) -> bool {
        fs4::available_space(&self.store.dir).is_ok_and(|n| n > self.store.limits().leave.min(2 * GB) + len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wait(what: &str, mut ok: impl FnMut() -> bool) {
        let start = Instant::now();
        while !ok() {
            assert!(start.elapsed() < Duration::from_secs(20), "{what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    const V: FileVersion = FileVersion([1; 16]);
    fn open(dir: &Path, most: u64) -> Arc<Store> {
        Store::open(dir, Some(Limits { most, leave: 0 })).unwrap()
    }
    fn files(dir: &Path) -> Vec<PathBuf> {
        let sub = std::fs::read_dir(dir).unwrap().flatten().filter(|d| d.path().is_dir());
        sub.flat_map(|d| std::fs::read_dir(d.path()).unwrap().flatten()).map(|f| f.path()).collect()
    }

    #[test]
    fn copies_stay_and_only_the_right_key_reads_them() {
        let t = tempfile::tempdir().unwrap();
        let data = b"tax number 12345".repeat(1000);
        {
            let s = open(t.path(), 1 << 30);
            let shelf = s.shelf(&[1; 32]);
            assert!(shelf.get(V, 0).is_none());
            shelf.put(V, 0, &data);
            wait("put", || shelf.get(V, 0).is_some());
        }
        let s = open(t.path(), 1 << 30);
        let shelf = s.shelf(&[1; 32]);
        assert_eq!(shelf.get(V, 0).unwrap(), data);
        assert!(s.size() > data.len() as u64);
        // Another version, part, name or drive is not the same.
        assert!(shelf.get(FileVersion([2; 16]), 0).is_none());
        assert!(shelf.get(V, 1).is_none());
        assert!(s.shelf(&[2; 32]).get(V, 0).is_none());
        // Nothing readable is on the disk, also not in the list.
        for f in files(t.path()).into_iter().chain(["parts.db", "parts.db-wal"].map(|n| t.path().join(n))) {
            let b = std::fs::read(&f).unwrap_or_default();
            assert!(!b.windows(5).any(|w| w == b"taxes" || w == b"12345"), "{f:?}");
        }
        // A damaged copy goes away.
        let f = files(t.path()).pop().unwrap();
        let mut b = std::fs::read(&f).unwrap();
        b[100] ^= 1;
        std::fs::write(&f, b).unwrap();
        assert!(shelf.get(V, 0).is_none() && !f.exists());
        assert_eq!(s.size(), 0);
    }

    #[test]
    fn a_reader_at_the_same_time_does_not_delete_a_new_copy() {
        let t = tempfile::tempdir().unwrap();
        let s = open(t.path(), 1 << 30);
        let shelf = s.shelf(&[1; 32]);
        let done = std::sync::atomic::AtomicBool::new(false);
        let at = AtomicU64::new(0);
        std::thread::scope(|c| {
            for _ in 0..2 {
                c.spawn(|| while !done.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_micros(20));
                    shelf.get(V, at.load(Ordering::Relaxed));
                });
            }
            let lost = (0..60u64).filter(|n| {
                // A new part each time, and the readers ask for it before it is there.
                at.store(*n, Ordering::Relaxed);
                s.put(&shelf.id, &shelf.key(V, *n), &[*n as u8; 200_000], &shelf.cipher, None).unwrap();
                std::thread::sleep(Duration::from_millis(10));
                !s.file(&shelf.key(V, *n)).exists()
            });
            let lost = lost.count();
            done.store(true, Ordering::Relaxed);
            assert_eq!(lost, 0);
        });
        assert_eq!(files(t.path()).len(), 60);
    }

    #[test]
    fn one_scan_of_everything_does_not_push_out_the_files_of_every_day() {
        let t = tempfile::tempdir().unwrap();
        let s = open(t.path(), 2_000_000);
        let shelf = s.shelf(&[1; 32]);
        let put = |name: FileVersion, i: u64| {
            shelf.put(name, i, &[7; 50_000]);
            wait("put", || s.db.lock().unwrap().query_row("SELECT 1 FROM part WHERE key = ?1", params![shelf.key(name, i)], |_| Ok(())).is_ok());
        };
        let there = |name: FileVersion, n: u64| (0..n).filter(|i| s.file(&shelf.key(name, *i)).exists()).count();
        (0..10).for_each(|i| put(FileVersion([3; 16]), i));
        std::thread::sleep(Duration::from_millis(3100));
        (0..10).for_each(|i| assert!(shelf.get(FileVersion([3; 16]), i).is_some()));
        // Ten times the space. Each part is new, and nobody reads it again.
        (0..400).for_each(|i| put(FileVersion([4; 16]), i));
        assert_eq!(there(FileVersion([3; 16]), 10), 10);
        assert!(s.size() <= 2_000_000 && there(FileVersion([4; 16]), 400) >= 20);
        // But they cannot fill all of it for ever: the oldest of them go.
        // The list knows only seconds. In one second, it does not matter which one goes first.
        std::thread::sleep(Duration::from_millis(1100));
        (0..60).for_each(|i| put(FileVersion([5; 16]), i));
        std::thread::sleep(Duration::from_millis(3100));
        (0..60).for_each(|i| drop(shelf.get(FileVersion([5; 16]), i)));
        s.save_used().unwrap();
        (400..440).for_each(|i| put(FileVersion([4; 16]), i));
        assert!(there(FileVersion([3; 16]), 10) < 10 && there(FileVersion([5; 16]), 60) >= 20 && there(FileVersion([4; 16]), 440) > 0);
    }

    #[test]
    fn old_copies_make_place_for_new_ones() {
        let t = tempfile::tempdir().unwrap();
        let s = open(t.path(), 1_000_000);
        let shelf = s.shelf(&[1; 32]);
        for i in 0..50 {
            shelf.put(V, i, &[i as u8; 50_000]);
            wait("put", || shelf.get(V, i).is_some());
            assert!(s.size() <= 1_000_000);
        }
        wait("the last line", || s.size() > 500_000);
        assert!(files(t.path()).len() <= 20 && shelf.get(V, 49).is_some());
        // Files that the list does not know go away at the next start.
        std::fs::create_dir_all(t.path().join("ab")).unwrap();
        let lost = t.path().join("ab").join("ab".repeat(16));
        std::fs::write(&lost, "x").unwrap();
        drop((shelf, s));
        std::thread::sleep(Duration::from_millis(100));
        let s = open(t.path(), 1_000_000);
        wait("sweep", || !lost.exists());
        // Less space: too much goes away. A broken list starts again.
        s.set_most(Some(200_000));
        wait("smaller", || s.size() <= 200_000);
        drop(s);
        std::thread::sleep(Duration::from_millis(5100));
        for n in ["parts.db-wal", "parts.db-shm"] {
            let _ = std::fs::remove_file(t.path().join(n));
        }
        std::fs::write(t.path().join("parts.db"), "nonsense".repeat(1000)).unwrap();
        let s = open(t.path(), 1_000_000);
        assert_eq!(s.size(), 0);
        wait("nothing is left", || files(t.path()).is_empty());
    }

    #[test]
    fn a_nearly_full_disk_still_has_a_few_copies() {
        let t = tempfile::tempdir().unwrap();
        let free = fs4::available_space(t.path()).unwrap();
        assert!(free > 3 * GB, "this test needs some free space");
        let s = Store::open(t.path(), Some(Limits { most: 1 << 30, leave: free * 2 })).unwrap();
        let shelf = s.shelf(&[1; 32]);
        (0..20).for_each(|i| assert!(shelf.put_now(V, i, &[1; 50_000], None).unwrap()));
        assert!(s.is_tight() && s.size() <= SMALL && s.size() > SMALL / 2);
        s.tidy().unwrap();
        assert!(shelf.get(V, 19).is_some() && !shelf.put_now(V, 50, &[1; 50_000], Some(1)).unwrap());
    }

    #[test]
    fn kept_parts_stay_until_nobody_wants_them() {
        let t = tempfile::tempdir().unwrap();
        let s = open(t.path(), 1_000_000);
        let shelf = s.shelf(&[1; 32]);
        shelf.put_now(V, 0, &[1; 50_000], None).unwrap();
        assert!(shelf.keep(V, 0, 1).unwrap() && !shelf.keep(V, 1, 1).unwrap());
        // More than the most: kept parts do not count.
        (1..40).for_each(|i| assert!(shelf.put_now(V, i, &[1; 50_000], Some(1)).unwrap()));
        let other = FileVersion([9; 16]);
        (0..40).for_each(|i| assert!(shelf.put_now(other, i, &[2; 50_000], None).unwrap()));
        assert!((0..40).all(|i| shelf.get(V, i).is_some()) && shelf.get(other, 39).is_some());
        assert!(s.kept() > 2_000_000 && s.loose() <= 1_000_000);
        // The next round wants only half of them.
        assert!((0..20).all(|i| shelf.keep(V, i, 2).unwrap()));
        shelf.release(2).unwrap();
        s.tidy().unwrap();
        assert!((0..20).all(|i| shelf.get(V, i).is_some()) && s.size() < 2_100_000);
    }
}
