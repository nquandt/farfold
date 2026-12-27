//! Files that are only on this computer, but show in the drive: packages, results of a build, git projects.
//! Each such folder or file is a "root". It has its own place on the disk here, and a path in the drive.
use crate::ignore::Rules;
use crate::proto::{Attr, Entry, Fault, FileVersion, Kind, name_key};
use std::collections::BTreeMap;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const LIST: &str = "list.json";

pub struct Here {
    dir: PathBuf,
    /// The path in the drive, and the name in `dir`. The key is the path for any upper and lower case.
    roots: Mutex<BTreeMap<String, (String, String)>>,
    pub rules: RwLock<Rules>,
    /// This root goes to the server just now. Its path means the server.
    free: Mutex<Option<String>>,
}

pub fn fault(e: io::Error) -> Fault {
    use io::ErrorKind as K;
    match e.kind() {
        K::NotFound => Fault::NotFound,
        K::AlreadyExists => Fault::Exists,
        K::DirectoryNotEmpty => Fault::NotEmpty,
        K::IsADirectory => Fault::IsADirectory,
        K::NotADirectory => Fault::NotADirectory,
        K::StorageFull => Fault::Full,
        K::PermissionDenied => Fault::AccessDenied,
        _ => Fault::Io(format!("the disk of this computer: {e}")),
    }
}

fn nanos(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH).map_or_else(|e| -(e.duration().as_nanos() as i64), |d| d.as_nanos() as i64)
}
fn time(n: i64) -> SystemTime {
    let d = Duration::from_nanos(n.unsigned_abs());
    if n < 0 { UNIX_EPOCH - d } else { UNIX_EPOCH + d }
}

pub fn attr(m: &Metadata) -> Attr {
    let mtime = m.modified().map_or(0, nanos);
    let size = if m.is_dir() { 0 } else { m.len() };
    #[cfg(unix)]
    let exec = m.is_file() && std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o100 != 0;
    #[cfg(not(unix))]
    let exec = false;
    let mut h = blake3::Hasher::new();
    h.update(&size.to_le_bytes()).update(&mtime.to_le_bytes()).update(&m.created().map_or(0, nanos).to_le_bytes());
    #[cfg(unix)]
    h.update(&std::os::unix::fs::MetadataExt::ino(m).to_le_bytes());
    let version = FileVersion(h.finalize().as_bytes()[..16].try_into().unwrap());
    Attr { kind: if m.is_dir() { Kind::Dir } else if m.is_symlink() { Kind::Link } else { Kind::File }, size, mtime, exec, version }
}

pub fn read_at(f: &File, b: &mut [u8], at: u64) -> io::Result<usize> {
    #[cfg(unix)]
    return std::os::unix::fs::FileExt::read_at(f, b, at);
    #[cfg(windows)]
    return std::os::windows::fs::FileExt::seek_read(f, b, at);
}
pub fn read(f: &File, mut at: u64, len: u32) -> Result<Vec<u8>, Fault> {
    let mut b = vec![0; len as usize];
    let mut n = 0;
    while n < b.len() {
        match read_at(f, &mut b[n..], at).map_err(fault)? {
            0 => break,
            k => (n, at) = (n + k, at + k as u64),
        }
    }
    b.truncate(n);
    Ok(b)
}
pub fn write_at(f: &File, mut b: &[u8], mut at: u64) -> io::Result<()> {
    while !b.is_empty() {
        #[cfg(unix)]
        let n = std::os::unix::fs::FileExt::write_at(f, b, at)?;
        #[cfg(windows)]
        let n = std::os::windows::fs::FileExt::seek_write(f, b, at)?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        (b, at) = (&b[n..], at + n as u64);
    }
    Ok(())
}

fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}
/// What is after `top` in `path`, if it is in it.
fn below<'a>(path: &'a str, top: &str) -> Option<&'a str> {
    let rest = path.strip_prefix(top)?;
    if rest.is_empty() { Some("") } else { rest.strip_prefix('/') }
}

/// The real place of a name, for any upper and lower case.
fn real(dir: PathBuf, rest: &str) -> PathBuf {
    rest.split('/').filter(|n| !n.is_empty()).fold(dir, |d, n| {
        let exact = d.join(n);
        if cfg!(windows) || fs::symlink_metadata(&exact).is_ok() {
            return exact;
        }
        let key = name_key(n);
        let other = fs::read_dir(&d).into_iter().flatten().flatten().find(|e| e.file_name().to_str().is_some_and(|x| name_key(x) == key));
        other.map_or(exact, |e| e.path())
    })
}

impl Here {
    pub fn open(dir: &Path) -> io::Result<Self> {
        fs::create_dir_all(dir)?;
        let roots = match fs::read(dir.join(LIST)) {
            Ok(b) => serde_json::from_slice(&b).map_err(io::Error::other)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(e),
        };
        Ok(Here { dir: dir.into(), roots: Mutex::new(roots), rules: Default::default(), free: Default::default() })
    }

    /// First the new list is on the disk, then it counts.
    fn change(&self, f: impl FnOnce(&mut BTreeMap<String, (String, String)>)) -> Result<(), Fault> {
        let mut r = self.roots.lock().unwrap();
        let mut new = r.clone();
        f(&mut new);
        let part = self.dir.join("list.new");
        let mut w = File::create(&part).map_err(fault)?;
        io::Write::write_all(&mut w, &serde_json::to_vec_pretty(&new).unwrap()).and_then(|_| w.sync_all()).and_then(|_| fs::rename(&part, self.dir.join(LIST))).map_err(fault)?;
        *r = new;
        Ok(())
    }

    /// The path of each root in the drive, and its place on the disk.
    pub fn roots(&self) -> Vec<(String, PathBuf)> {
        self.roots.lock().unwrap().values().map(|(p, id)| (p.clone(), self.dir.join(id))).collect()
    }

    /// The root that has this path: its path, and the rest.
    fn root<'a>(&self, path: &'a str) -> Option<(String, PathBuf, &'a str)> {
        let r = self.roots.lock().unwrap();
        if r.is_empty() || self.is_free(path) {
            return None;
        }
        let ends = path.match_indices('/').map(|(i, _)| i).chain([path.len()]);
        ends.filter_map(|i| r.get(&name_key(&path[..i])).map(|(p, id)| (p.clone(), self.dir.join(id), path[i..].trim_start_matches('/')))).next()
    }

    pub fn free(&self, path: Option<&str>) {
        *self.free.lock().unwrap() = path.map(name_key);
    }
    pub fn is_free(&self, path: &str) -> bool {
        self.free.lock().unwrap().as_ref().is_some_and(|f| below(&name_key(path), f).is_some())
    }

    /// A new place for a copy that is not complete yet.
    pub fn part(&self) -> Result<PathBuf, Fault> {
        let p = self.dir.join("part");
        erase(&p);
        if fs::symlink_metadata(&p).is_ok() { Err(Fault::Io(format!("cannot delete {}", p.display()))) } else { Ok(p) }
    }
    /// The copy is complete, and is a root from now on.
    pub fn adopt(&self, path: &str, part: &Path) -> Result<(), Fault> {
        let id: String = crate::edit::new_id().iter().map(|b| format!("{b:02x}")).collect();
        fs::rename(part, self.dir.join(&id)).map_err(fault)?;
        self.change(|r| drop(r.insert(name_key(path), (path.into(), id.clone()))))
    }

    /// The place on the disk, if the path is in a root. The file does not have to exist.
    pub fn place(&self, path: &str) -> Option<PathBuf> {
        self.root(path).map(|(_, at, rest)| real(at, rest))
    }

    /// True if the folder has a root somewhere in it, or is one.
    pub fn is_in(&self, dir: &str) -> bool {
        let key = name_key(dir);
        self.roots.lock().unwrap().keys().any(|k| dir.is_empty() || below(k, &key).is_some())
    }

    /// None: it is not here. Then the server knows.
    pub fn find(&self, path: &str) -> Option<Result<(String, Attr), Fault>> {
        let (top, dir, rest) = self.root(path)?;
        let at = real(dir.clone(), rest);
        Some(fs::symlink_metadata(&at).map_err(fault).map(|m| {
            let tail = at.strip_prefix(&dir).unwrap_or(Path::new("")).to_str().unwrap_or(rest).replace('\\', "/");
            (if tail.is_empty() { top } else { format!("{top}/{tail}") }, attr(&m))
        }))
    }

    pub fn list(&self, path: &str) -> Option<Result<Vec<Entry>, Fault>> {
        let at = self.place(path)?;
        Some(fs::read_dir(&at).map_err(fault).map(|l| {
            let one = |e: fs::DirEntry| Some(Entry { name: e.file_name().into_string().ok()?, attr: attr(&fs::symlink_metadata(e.path()).ok()?) });
            let mut l: Vec<_> = l.flatten().filter_map(one).collect();
            l.sort_by(|a, b| a.name.cmp(&b.name));
            l
        }))
    }

    /// The roots that are directly in this folder of the server.
    pub fn beside(&self, dir: &str) -> Vec<Entry> {
        let key = name_key(dir);
        let r = self.roots.lock().unwrap();
        let free = self.free.lock().unwrap().clone();
        let all = r.iter().filter(|(k, _)| split(k).0 == key && Some(*k) != free.as_ref());
        all.filter_map(|(_, (p, id))| {
            let at = self.dir.join(id);
            Some(Entry { name: split(p).1.into(), attr: attr(&fs::symlink_metadata(&at).ok()?) })
        }).collect()
    }

    /// A new root. Its file or folder does not exist yet.
    pub fn add(&self, path: &str) -> Result<PathBuf, Fault> {
        let id: String = crate::edit::new_id().iter().map(|b| format!("{b:02x}")).collect();
        self.change(|r| drop(r.insert(name_key(path), (path.into(), id.clone()))))?;
        Ok(self.dir.join(id))
    }

    /// The root goes away, when its file or folder is gone.
    pub fn drop_root(&self, path: &str) -> Result<(), Fault> {
        self.change(|r| drop(r.remove(&name_key(path))))
    }

    pub fn create(&self, path: &str, exec: bool) -> Option<Result<(File, Attr), Fault>> {
        let at = self.place(path)?;
        let f = OpenOptions::new().read(true).write(true).create_new(true).open(&at).and_then(|f| {
            set_exec(&at, exec)?;
            let m = f.metadata()?;
            Ok((f, attr(&m)))
        });
        Some(f.map_err(fault))
    }

    pub fn make_dir(&self, path: &str) -> Option<Result<Attr, Fault>> {
        let at = self.place(path)?;
        Some(fs::create_dir(&at).and_then(|_| Ok(attr(&fs::symlink_metadata(&at)?))).map_err(fault))
    }

    pub fn remove(&self, path: &str, dir: bool) -> Option<Result<(), Fault>> {
        let (_, _, rest) = self.root(path)?;
        let at = self.place(path)?;
        let r = if dir { fs::remove_dir(&at) } else { fs::remove_file(&at) };
        Some(r.map_err(fault).and_then(|_| if rest.is_empty() { self.drop_root(path) } else { Ok(()) }))
    }

    /// None: nothing of it is only here. `Apart`: it goes between here and the server. The program then copies.
    pub fn rename(&self, from: &str, to: &str, replace: bool) -> Option<Result<(), Fault>> {
        let (a, b) = (self.root(from), self.root(to));
        let (_, _, rest) = match (&a, &b) {
            (None, None) => return None,
            (None, _) => return Some(Err(Fault::Apart)),
            (Some(a), _) => a,
        };
        let whole = rest.is_empty();
        let Some((_, _, left)) = b else {
            // A whole root keeps its place on the disk, and only gets a new path.
            return Some(if whole { self.moved(from, to) } else { Err(Fault::Apart) });
        };
        let (from_at, to_at) = (self.place(from)?, self.place(to)?);
        let same = name_key(from) == name_key(to);
        if whole && same {
            return Some(self.moved(from, to));
        }
        if whole && left.is_empty() {
            if !replace {
                return Some(Err(Fault::Exists));
            }
            // One root takes the place of another.
            let gone = if to_at.is_dir() { fs::remove_dir(&to_at) } else { fs::remove_file(&to_at) };
            return Some(gone.map_err(fault).and_then(|_| self.moved(from, to)));
        }
        let to_at = if same { to_at.with_file_name(split(to).1) } else { to_at };
        if !replace && !same && fs::symlink_metadata(&to_at).is_ok() {
            return Some(Err(Fault::Exists));
        }
        Some(fs::rename(from_at, to_at).map_err(fault).and_then(|_| if whole { self.drop_root(from) } else { Ok(()) }))
    }

    /// A folder has a new path, on the server or here. The roots in it go with it.
    pub fn moved(&self, from: &str, to: &str) -> Result<(), Fault> {
        if !self.is_in(from) {
            return Ok(());
        }
        let key = name_key(from);
        self.change(|r| {
            let all: Vec<_> = r.keys().filter(|k| below(k, &key).is_some()).cloned().collect();
            for k in all {
                let (p, id) = r.remove(&k).unwrap();
                // Both have the same number of parts, but the name can be longer in lower case.
                let tail: Vec<_> = p.split('/').skip(from.split('/').count()).collect();
                let new = [to].into_iter().chain(tail).collect::<Vec<_>>().join("/");
                r.insert(name_key(&new), (new, id));
            }
        })
    }

    pub fn set(&self, path: &str, mtime: Option<i64>, exec: Option<bool>) -> Option<Result<Attr, Fault>> {
        let at = self.place(path)?;
        Some(set(&at, mtime, exec).map_err(fault))
    }

    /// A symbolic link. Package managers need them.
    #[cfg(unix)]
    pub fn link(&self, path: &str, to: &std::ffi::OsStr) -> Option<Result<Attr, Fault>> {
        let at = self.place(path)?;
        Some(std::os::unix::fs::symlink(to, &at).and_then(|_| Ok(attr(&fs::symlink_metadata(&at)?))).map_err(fault))
    }
    #[cfg(unix)]
    pub fn read_link(&self, path: &str) -> Option<Result<PathBuf, Fault>> {
        Some(fs::read_link(self.place(path)?).map_err(fault))
    }

    pub fn is_root(&self, path: &str) -> bool {
        self.root(path).is_some_and(|r| r.2.is_empty())
    }
    /// True if `path` is itself a root that is one file.
    pub fn is_file_root(&self, path: &str) -> bool {
        self.root(path).is_some_and(|(_, at, rest)| rest.is_empty() && at.is_file())
    }

    pub fn open_file(&self, path: &str, write: bool) -> Option<Result<File, Fault>> {
        Some(OpenOptions::new().read(true).write(write).open(self.place(path)?).map_err(fault))
    }
}

pub fn set(at: &Path, mtime: Option<i64>, exec: Option<bool>) -> io::Result<Attr> {
    let m = fs::symlink_metadata(at)?;
    if m.is_symlink() {
        return Ok(attr(&m));
    }
    if let Some(x) = exec {
        set_exec(at, x)?;
    }
    if let Some(t) = mtime {
        let dir = at.is_dir();
        let f = if dir { File::open(at) } else { OpenOptions::new().write(true).open(at) };
        match f.and_then(|f| f.set_modified(time(t))) {
            // Windows does not open a folder like this. Its time is not important.
            Err(e) if !(dir && cfg!(windows)) => return Err(e),
            _ => {}
        }
    }
    Ok(attr(&fs::symlink_metadata(at)?))
}

/// Deletes what is at this place. Links in it are only deleted, not followed.
pub fn erase(at: &Path) {
    let _ = if at.is_dir() && !at.is_symlink() { fs::remove_dir_all(at) } else { fs::remove_file(at) };
}

fn set_exec(at: &Path, exec: bool) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let m = fs::metadata(at)?;
        let old = m.permissions().mode();
        let new = if exec { old | (old & 0o444) >> 2 } else { old & !0o111 };
        if m.is_file() && new != old {
            fs::set_permissions(at, fs::Permissions::from_mode(new))?;
        }
    }
    let _ = (at, exec);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roots_keep_their_files_through_renames_and_a_restart() {
        let t = tempfile::tempdir().unwrap();
        let h = Here::open(t.path()).unwrap();
        assert!(h.find("app/target").is_none());
        fs::create_dir(h.add("App/target").unwrap()).unwrap();
        h.make_dir("App/target/Debug").unwrap().unwrap();
        let (f, _) = h.create("App/target/Debug/x", true).unwrap().unwrap();
        write_at(&f, b"hello", 0).unwrap();
        assert_eq!(h.create("app/target/debug/X", false).unwrap().unwrap_err(), Fault::Exists);
        let (name, a) = h.find("app/TARGET/debug/X").unwrap().unwrap();
        assert_eq!((name.as_str(), a.size, a.exec), ("App/target/Debug/x", 5, cfg!(unix)));
        assert_eq!(h.beside("app").len(), 1);
        assert!(h.is_in("app") && h.is_in("") && !h.is_in("ap"));
        // Between here and the server, the program must copy.
        assert_eq!(h.rename("App/target/Debug/x", "App/x", true), Some(Err(Fault::Apart)));
        assert_eq!(h.rename("App/y", "App/target/y", true), Some(Err(Fault::Apart)));
        assert_eq!(h.rename("App/y", "App/z", true), None);
        h.rename("App/target/Debug/x", "App/target/y", false).unwrap().unwrap();
        // The folder of the server that has it gets another name.
        h.moved("App", "Old/App 2").unwrap();
        drop(h);
        let h = Here::open(t.path()).unwrap();
        assert!(h.find("App/target").is_none());
        let mut b = [0; 9];
        assert_eq!(read_at(&h.open_file("Old/App 2/target/y", false).unwrap().unwrap(), &mut b, 0).unwrap(), 5);
        assert_eq!(h.set("Old/App 2/target/y", Some(1_500_000_000_000_000_000), None).unwrap().unwrap().mtime, 1_500_000_000_000_000_000);
        // A folder with something in it does not go away.
        assert_eq!(h.remove("Old/App 2/target", true).unwrap().unwrap_err(), Fault::NotEmpty);
        h.rename("Old/App 2/target", "Old/App 2/Target", false).unwrap().unwrap();
        assert_eq!(h.beside("Old/App 2")[0].name, "Target");
        h.remove("Old/App 2/target/y", false).unwrap().unwrap();
        h.remove("Old/App 2/target/debug", true).unwrap().unwrap();
        h.remove("Old/App 2/target", true).unwrap().unwrap();
        assert!(h.roots().is_empty() && h.find("Old/App 2/target").is_none());
    }
}
