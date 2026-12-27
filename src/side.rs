//! Two things that make a share pleasant on a Mac: a place for the small files that only a Mac makes,
//! and the names that a folder has, so that a new name needs no question to the server.
use crate::proto::{Attr, Fault, FileVersion, Kind, name_key};
use std::collections::{HashMap, HashSet};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

/// NFS 3 has no extended attributes. macOS then writes the tags, the mark of a download and the like
/// of `x` to a file `._x`, and Finder writes `.DS_Store`. They are never on the server, because
/// other systems would see them. The first folder has a file that tells Spotlight not to read
/// all files.
pub fn is_side(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap();
    name.starts_with("._") || name == ".DS_Store" || path == NO_INDEX
}
const NO_INDEX: &str = ".metadata_never_index";

/// The most for one of them. They nearly always have 4 KB.
const ONE: u64 = 64 << 20;
/// Above this, the ones that nobody used for a while go away. The files themselves do not change.
const ALL: usize = 128 << 20;
const IDLE: Duration = Duration::from_secs(60);

/// The files of this Mac, in memory, until the drive closes.
pub struct Side {
    files: HashMap<String, Small>,
    bytes: usize,
    looked: Instant,
}
struct Small {
    path: String,
    data: Vec<u8>,
    mtime: i64,
    used: Instant,
}

impl Default for Side {
    fn default() -> Self {
        let mut s = Side { files: HashMap::new(), bytes: 0, looked: Instant::now() };
        let _ = s.put(NO_INDEX, vec![], crate::edit::time_now());
        s
    }
}

impl Side {
    fn get(&mut self, path: &str) -> Option<&mut Small> {
        let f = self.files.get_mut(&name_key(path))?;
        f.used = Instant::now();
        Some(f)
    }

    /// Also the path as it was made.
    pub fn attr(&mut self, path: &str) -> Option<(String, Attr)> {
        self.get(path).map(|f| (f.path.clone(), Attr { kind: Kind::File, size: f.data.len() as u64, mtime: f.mtime, exec: false, version: FileVersion([0; 16]) }))
    }

    pub fn read(&mut self, path: &str, at: u64, len: usize) -> &[u8] {
        let Some(f) = self.get(path) else { return &[] };
        let from = (at as usize).min(f.data.len());
        &f.data[from..from.saturating_add(len).min(f.data.len())]
    }

    pub fn put(&mut self, path: &str, data: Vec<u8>, mtime: i64) -> Result<(), Fault> {
        if data.len() as u64 > ONE {
            return Err(Fault::Full);
        }
        self.gone(path);
        self.bytes += data.len();
        self.files.insert(name_key(path), Small { path: path.into(), data, mtime, used: Instant::now() });
        self.make_room();
        Ok(())
    }

    pub fn write(&mut self, path: &str, at: u64, data: &[u8]) -> Result<(), Fault> {
        let end = at.saturating_add(data.len() as u64);
        if self.get(path).ok_or(Fault::Stale)?.data.len() < end as usize {
            self.resize(path, end)?;
        }
        let f = self.get(path).unwrap();
        f.data[at as usize..end as usize].copy_from_slice(data);
        f.mtime = crate::edit::time_now();
        self.make_room();
        Ok(())
    }

    pub fn resize(&mut self, path: &str, size: u64) -> Result<(), Fault> {
        if size > ONE {
            return Err(Fault::Full);
        }
        let f = self.get(path).ok_or(Fault::Stale)?;
        let old = f.data.len();
        f.data.resize(size as usize, 0);
        f.mtime = crate::edit::time_now();
        self.bytes = self.bytes + size as usize - old;
        Ok(())
    }

    pub fn set_time(&mut self, path: &str, mtime: i64) {
        if let Some(f) = self.get(path) {
            f.mtime = mtime;
        }
    }

    /// The file, or the folder with all that is in it.
    pub fn gone(&mut self, path: &str) {
        let (key, below) = (name_key(path), name_key(path) + "/");
        if let Some(f) = self.files.remove(&key) {
            self.bytes -= f.data.len();
        }
        if !is_side(path) {
            self.files.retain(|k, f| {
                let go = k.starts_with(&below);
                self.bytes -= if go { f.data.len() } else { 0 };
                !go
            });
        }
    }

    pub fn moved(&mut self, from: &str, to: &str) {
        let (key, below) = (name_key(from), name_key(from) + "/");
        let all: Vec<String> = self.files.keys().filter(|k| **k == key || k.starts_with(&below)).cloned().collect();
        let all: Vec<Small> = all.iter().filter_map(|k| self.files.remove(k)).collect();
        for mut f in all {
            self.bytes -= f.data.len();
            // Upper and lower case can differ, but not the number of the folders.
            let rest: Vec<&str> = f.path.split('/').skip(from.split('/').count()).collect();
            f.path = [&[to], &rest[..]].concat().join("/");
            let _ = self.put(&f.path.clone(), f.data, f.mtime);
        }
    }

    fn make_room(&mut self) {
        if self.bytes <= ALL || self.looked.elapsed() < Duration::from_secs(1) {
            return;
        }
        self.looked = Instant::now();
        let mut old: Vec<_> = self.files.iter().filter(|(_, f)| f.used.elapsed() > IDLE && f.path != NO_INDEX).map(|(k, f)| (f.used, k.clone())).collect();
        old.sort();
        for (_, k) in old {
            if self.bytes <= ALL / 2 {
                return;
            }
            self.bytes -= self.files.remove(&k).map_or(0, |f| f.data.len());
        }
    }
}

/// The names that a folder can have. One that is not here does not exist: the server tells each new
/// name at once. A name that is here can be gone.
pub struct Known {
    news: Receiver<(bool, Vec<String>)>,
    dirs: HashMap<String, Names>,
    missed: HashMap<String, Instant>,
}
#[derive(Default)]
struct Names {
    all: HashSet<String>,
    ready: bool,
}
/// Longer folders use too much memory.
const LONG: usize = 100_000;

fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

impl Known {
    pub fn new(news: Receiver<(bool, Vec<String>)>) -> Self {
        Known { news, dirs: HashMap::new(), missed: HashMap::new() }
    }

    /// Takes the news of the server.
    pub fn hear(&mut self) {
        while let Ok((all, paths)) = self.news.try_recv() {
            if all {
                self.dirs.clear();
            }
            for p in paths {
                // With `/` at the end: and everything in it.
                if let Some(d) = p.strip_suffix('/') {
                    self.forget(d);
                }
                self.add(p.trim_end_matches('/'));
            }
        }
    }

    /// True if this name does not exist. `sure`: the server tells each change now.
    pub fn is_new(&mut self, dir: &str, name: &str, sure: bool) -> bool {
        self.hear();
        if !sure {
            self.dirs.clear();
            return false;
        }
        self.dirs.get(dir).is_some_and(|n| n.ready && !n.all.contains(&name_key(name)))
    }

    /// A name did not exist. The second time in a short while, it is good to know all names. Then
    /// `learn` must follow.
    pub fn wants(&mut self, dir: &str) -> bool {
        if self.dirs.contains_key(dir) {
            return false;
        }
        if self.missed.len() > 100 {
            self.missed.clear();
        }
        let again = self.missed.insert(dir.into(), Instant::now()).is_some_and(|t| t.elapsed() < Duration::from_secs(10));
        if again {
            self.insert(dir, Names::default());
        }
        again
    }

    pub fn learn(&mut self, dir: &str, names: Option<Vec<String>>) {
        self.hear();
        match (names, self.dirs.get_mut(dir)) {
            // It stays in the list, so nobody asks again.
            (Some(l), _) if l.len() > LONG => {}
            (Some(l), Some(n)) => {
                n.all.extend(l.iter().map(|n| name_key(n)));
                n.ready = true;
            }
            _ => drop(self.dirs.remove(dir)),
        }
    }

    fn insert(&mut self, dir: &str, n: Names) {
        if self.dirs.len() > 500 {
            self.dirs.clear();
        }
        self.dirs.insert(dir.into(), n);
    }

    pub fn add(&mut self, path: &str) {
        let (dir, name) = split(path);
        if let Some(n) = self.dirs.get_mut(dir) {
            n.all.insert(name_key(name));
        }
    }

    /// A folder that this computer made just now.
    pub fn new_dir(&mut self, path: &str) {
        self.forget(path);
        self.insert(path, Names { all: HashSet::new(), ready: true });
    }

    pub fn forget(&mut self, dir: &str) {
        let below = format!("{dir}/");
        self.dirs.retain(|d, _| d != dir && !d.starts_with(&below));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_files_of_a_mac() {
        let mut s = Side::default();
        assert!(is_side("a/._b") && is_side(".DS_Store") && is_side(NO_INDEX) && !is_side("a/b") && !is_side("._a/b"));
        s.put("Dir/._Ä", b"tag".to_vec(), 5).unwrap();
        assert_eq!(s.attr("dir/._ä").unwrap().0, "Dir/._Ä");
        s.write("Dir/._Ä", 5, b"xy").unwrap();
        assert_eq!(s.read("Dir/._Ä", 1, 100), b"ag\0\0xy");
        s.moved("dir", "new/place");
        assert_eq!(s.read("new/place/._ä", 0, 3), b"tag");
        assert_eq!(s.attr("Dir/._Ä"), None);
        s.moved("new/place/._ä", "._b");
        assert_eq!(s.attr("._B").unwrap().1.size, 7);
        assert_eq!(s.resize("._b", ONE + 1), Err(Fault::Full));
        s.put("x/y/._c", vec![1; 10], 5).unwrap();
        s.gone("x");
        assert_eq!((s.bytes, s.files.len()), (7, 2));
    }

    #[test]
    fn a_new_name_is_known() {
        let (tell, news) = std::sync::mpsc::channel();
        let mut k = Known::new(news);
        assert!(!k.is_new("d", "x", true) && !k.wants("d") && k.wants("d") && !k.wants("d"));
        // Not before the list is there. And a change that comes before the list counts.
        assert!(!k.is_new("d", "x", true));
        tell.send((false, vec!["d/Early".into()])).unwrap();
        k.learn("d", Some(vec!["File".into()]));
        assert!(k.is_new("d", "x", true) && !k.is_new("d", "fILE", true) && !k.is_new("d", "early", true));
        tell.send((false, vec!["d/x".into()])).unwrap();
        assert!(!k.is_new("d", "x", true));
        k.new_dir("d/new");
        assert!(k.is_new("d/new", "a", true));
        tell.send((false, vec!["d/new/".into()])).unwrap();
        assert!(!k.is_new("d/new", "a", true) && k.is_new("d", "y", true));
        tell.send((true, vec![])).unwrap();
        assert!(!k.is_new("d", "y", true));
        k.new_dir("e");
        // Without news, nothing is sure.
        assert!(!k.is_new("e", "y", false) && !k.is_new("e", "y", true));
    }
}
