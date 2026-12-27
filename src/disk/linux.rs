//! Linux. The kernel keeps each path in the folder: `openat2` with `RESOLVE_BENEATH` and
//! `RESOLVE_NO_SYMLINKS`.
use super::{Answer, How, Meta, What};
use crate::proto::Fault;
use crate::vfs::join;
use rustix::event::{PollFd, PollFlags, poll};
use rustix::fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags};
use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, RenameFlags, ResolveFlags, Stat, StatVfs, Timespec, Timestamps, UTIME_OMIT};
use rustix::io::Errno;
use std::collections::HashMap;
use std::io::Write;
use std::mem::MaybeUninit;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub struct Folder(OwnedFd);
pub struct File(OwnedFd);

fn fault(e: Errno) -> Fault {
    match e {
        Errno::NOENT => Fault::NotFound,
        Errno::NOTDIR => Fault::NotADirectory,
        Errno::ISDIR => Fault::IsADirectory,
        Errno::EXIST => Fault::Exists,
        Errno::NOTEMPTY => Fault::NotEmpty,
        Errno::ROFS => Fault::ReadOnly,
        Errno::NOSPC | Errno::DQUOT => Fault::Full,
        Errno::NAMETOOLONG => Fault::NameTooLong,
        // LOOP: a link in the path. XDEV: the path leaves the folder.
        Errno::ACCESS | Errno::PERM | Errno::LOOP | Errno::XDEV => Fault::AccessDenied,
        e => Fault::Io(e.to_string()),
    }
}
/// For two folders.
fn fault2(e: Errno) -> Fault {
    if e == Errno::XDEV { Fault::Apart } else { fault(e) }
}

fn what(t: FileType) -> What {
    match t {
        FileType::RegularFile => What::File,
        FileType::Directory => What::Folder,
        _ => What::Other,
    }
}
fn meta(s: Stat) -> Meta {
    Meta {
        what: what(FileType::from_raw_mode(s.st_mode)),
        id: s.st_ino as u64,
        disk: s.st_dev as u64,
        size: s.st_size as u64,
        mtime: (s.st_mtime as i64, s.st_mtime_nsec as i64),
        changed: (s.st_ctime as i64, s.st_ctime_nsec as i64),
        links: s.st_nlink as u64,
        exec: s.st_mode & 0o100 != 0,
        rights: s.st_mode & 0o777,
    }
}
fn space(s: StatVfs) -> (u64, u64) {
    (s.f_blocks.saturating_mul(s.f_frsize), s.f_bavail.saturating_mul(s.f_frsize))
}

const FOLDER: OFlags = OFlags::RDONLY.union(OFlags::DIRECTORY).union(OFlags::CLOEXEC);

impl Folder {
    pub fn open(at: &Path) -> Answer<Folder> {
        rustix::fs::open(at, FOLDER, Mode::empty()).map(Folder).map_err(fault)
    }

    // ---- with a path ----

    fn at(&self, path: &str, flags: OFlags) -> Answer<OwnedFd> {
        let path = if path.is_empty() { "." } else { path };
        rustix::fs::openat2(&self.0, path, flags | OFlags::CLOEXEC, Mode::empty(), ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS).map_err(fault)
    }
    pub fn folder_in(&self, path: &str) -> Answer<Folder> {
        self.at(path, FOLDER).map(Folder)
    }
    /// To read it, or to set its time and rights. It can also be a folder.
    pub fn file_in(&self, path: &str) -> Answer<File> {
        // NONBLOCK: a pipe that replaced the file cannot stop this thread.
        self.at(path, OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY).map(File)
    }
    pub fn meta_in(&self, path: &str) -> Answer<Meta> {
        // PATH opens the name only. It cannot block on a pipe or start a device.
        let fd = self.at(path, OFlags::PATH | OFlags::NOFOLLOW)?;
        rustix::fs::fstat(&fd).map(meta).map_err(fault)
    }

    // ---- with one name ----

    /// Of the folder itself.
    pub fn own_meta(&self) -> Answer<Meta> {
        rustix::fs::fstat(&self.0).map(meta).map_err(fault)
    }
    pub fn meta(&self, name: &str) -> Answer<Meta> {
        rustix::fs::statat(&self.0, name, AtFlags::SYMLINK_NOFOLLOW).map(meta).map_err(fault)
    }
    /// All names that are UTF-8. Others cannot go to all systems, so they stay hidden for now.
    /// Not all disks say at once what it is.
    pub fn list(&self) -> Answer<Vec<(String, Option<What>)>> {
        let mut all = vec![];
        for e in Dir::read_from(&self.0).map_err(fault)? {
            let e = e.map_err(fault)?;
            if let Ok(n) = e.file_name().to_str()
                && n != "."
                && n != ".."
            {
                all.push((n.to_string(), Some(e.file_type()).filter(|t| *t != FileType::Unknown).map(what)));
            }
        }
        Ok(all)
    }
    pub fn file(&self, name: &str, how: How) -> Answer<File> {
        let (f, mode) = match how {
            How::Read => (OFlags::RDONLY | OFlags::NONBLOCK, 0),
            How::Change => (OFlags::RDWR | OFlags::NONBLOCK, 0),
            How::New => (OFlags::RDWR | OFlags::CREATE | OFlags::EXCL, 0o666),
            How::Empty => (OFlags::RDWR | OFlags::CREATE | OFlags::TRUNC, 0o666),
            How::Private => (OFlags::RDWR | OFlags::CREATE | OFlags::TRUNC, 0o600),
            How::Append => (OFlags::WRONLY | OFlags::CREATE | OFlags::APPEND, 0o600),
        };
        rustix::fs::openat(&self.0, name, f | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::from_raw_mode(mode)).map(File).map_err(fault)
    }
    pub fn make(&self, name: &str) -> Answer<()> {
        rustix::fs::mkdirat(&self.0, name, Mode::from_raw_mode(0o777)).map_err(fault)
    }
    /// Makes it if it is not there. Other users of the computer cannot look into it.
    pub fn private(&self, name: &str) -> Answer<Folder> {
        match rustix::fs::mkdirat(&self.0, name, Mode::from_raw_mode(0o700)) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(e) => return Err(fault(e)),
        }
        rustix::fs::openat(&self.0, name, FOLDER | OFlags::NOFOLLOW, Mode::empty()).map(Folder).map_err(fault)
    }
    pub fn remove(&self, name: &str) -> Answer<()> {
        rustix::fs::unlinkat(&self.0, name, AtFlags::empty()).map_err(fault)
    }
    /// Only an empty one.
    pub fn remove_folder(&self, name: &str) -> Answer<()> {
        rustix::fs::unlinkat(&self.0, name, AtFlags::REMOVEDIR).map_err(fault)
    }
    /// It replaces what is there, in one step.
    pub fn rename(&self, name: &str, to: &Folder, new: &str) -> Answer<()> {
        rustix::fs::renameat(&self.0, name, &to.0, new).map_err(fault2)
    }
    /// One more name for a file. It must be free.
    pub fn link(&self, name: &str, to: &Folder, new: &str) -> Answer<()> {
        rustix::fs::linkat(&self.0, name, &to.0, new, AtFlags::empty()).map_err(fault2)
    }
    /// On a disk without links, it moves the file. The old name then does not exist.
    pub fn link_or_rename(&self, name: &str, to: &Folder, new: &str) -> Answer<()> {
        match rustix::fs::linkat(&self.0, name, &to.0, new, AtFlags::empty()) {
            Err(Errno::PERM | Errno::OPNOTSUPP | Errno::MLINK) => self.rename(name, to, new),
            r => r.map_err(fault2),
        }
    }
    /// A move that never replaces.
    pub fn place(&self, name: &str, to: &Folder, new: &str, folder: bool) -> Answer<()> {
        match rustix::fs::renameat_with(&self.0, name, &to.0, new, RenameFlags::NOREPLACE) {
            // Not all disks have that, for example ZeroFS.
            Err(Errno::INVAL | Errno::NOSYS | Errno::OPNOTSUPP) => {}
            r => return r.map_err(fault2),
        }
        if !folder {
            // A link fails if the name exists.
            match rustix::fs::linkat(&self.0, name, &to.0, new, AtFlags::empty()) {
                Ok(()) => return self.remove(name),
                // The file belongs to another user, or the disk has no links. Look first, then move.
                Err(Errno::PERM | Errno::OPNOTSUPP | Errno::MLINK) => {}
                Err(e) => return Err(fault2(e)),
            }
        }
        match to.meta(new) {
            Ok(_) => Err(Fault::Exists),
            Err(Fault::NotFound) => self.rename(name, to, new),
            Err(e) => Err(e),
        }
    }

    /// The names in the folder are on the disk.
    pub fn sync(&self) -> Answer<()> {
        rustix::fs::fsync(&self.0).map_err(fault)
    }
    /// Everything on the disk of this folder is on the disk.
    pub fn sync_all(&self) -> Answer<()> {
        rustix::fs::syncfs(&self.0).map_err(fault)
    }
    /// The size of the disk, and what is free.
    pub fn space(&self) -> Answer<(u64, u64)> {
        rustix::fs::fstatvfs(&self.0).map(space).map_err(fault)
    }
}

impl File {
    pub fn meta(&self) -> Answer<Meta> {
        rustix::fs::fstat(&self.0).map(meta).map_err(fault)
    }
    pub fn read_at(&self, buf: &mut [u8], at: u64) -> Answer<usize> {
        rustix::io::retry_on_intr(|| rustix::io::pread(&self.0, &mut *buf, at)).map_err(fault)
    }
    pub fn write_at(&self, data: &[u8], at: u64) -> Answer<usize> {
        rustix::io::retry_on_intr(|| rustix::io::pwrite(&self.0, data, at)).map_err(fault)
    }
    /// All of it at the end, or nothing.
    pub fn append(self, data: &[u8]) -> Answer<()> {
        let end = self.meta()?.size;
        let mut f = std::fs::File::from(self.0);
        f.write_all(data).map_err(|e| {
            // Half a line would also break the next one.
            let _ = f.set_len(end);
            e.raw_os_error().map_or_else(|| Fault::Io(e.to_string()), |n| fault(Errno::from_raw_os_error(n)))
        })
    }
    pub fn resize(&self, size: u64) -> Answer<()> {
        rustix::fs::ftruncate(&self.0, size).map_err(fault)
    }
    /// Nanoseconds since 1970.
    pub fn set_time(&self, mtime: i64) -> Answer<()> {
        let t = Timestamps {
            last_access: Timespec { tv_sec: 0, tv_nsec: UTIME_OMIT },
            last_modification: Timespec { tv_sec: mtime.div_euclid(1_000_000_000), tv_nsec: mtime.rem_euclid(1_000_000_000) as _ },
        };
        rustix::fs::futimens(&self.0, &t).map_err(fault)
    }
    /// The same rights as `like`. `exec`: a program can start it, or not. `None`: as there.
    pub fn set_rights(&self, like: &Meta, exec: Option<bool>) -> Answer<()> {
        let m = like.rights;
        let m = match exec {
            None => m,
            // Everybody who can read it can start it.
            Some(true) => m | ((m & 0o444) >> 2),
            Some(false) => m & !0o111,
        };
        rustix::fs::fchmod(&self.0, Mode::from_raw_mode(m)).map_err(fault)
    }
    pub fn sync(&self) -> Answer<()> {
        rustix::fs::fsync(&self.0).map_err(fault)
    }
}

/// Where the disk of this folder is mounted. None: it is the system disk.
pub fn disk_of(folder: &Path) -> Option<PathBuf> {
    folder.ancestors().find(|p| is_mounted(p)).filter(|p| p.parent().is_some()).map(PathBuf::from)
}
/// A folder where no disk is mounted is on the same disk as the folder around it.
pub fn is_mounted(p: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Some(up) = p.parent() else { return true };
    let dev = |p: &Path| std::fs::metadata(p).map(|m| m.dev());
    matches!((dev(p), dev(up)), (Ok(a), Ok(b)) if a != b)
}
pub fn space_at(p: &Path) -> Answer<(u64, u64)> {
    rustix::fs::statvfs(p).map(space).map_err(fault)
}

/// The kernel tells us (inotify). Each folder needs its own watch.
pub struct Watcher {
    top: PathBuf,
    /// A folder at the top that does not count.
    skip: String,
    fd: OwnedFd,
    dirs: HashMap<i32, String>,
    buf: Vec<MaybeUninit<u8>>,
}

impl Watcher {
    pub fn new(top: &Path, skip: &str) -> Answer<Self> {
        let fd = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK).map_err(fault)?;
        let mut w = Watcher { top: top.into(), skip: skip.into(), fd, dirs: HashMap::new(), buf: vec![MaybeUninit::uninit(); 64 << 10] };
        w.add("")?;
        Ok(w)
    }

    /// A folder and all folders in it.
    fn add(&mut self, top: &str) -> Answer<()> {
        let root = Folder::open(&self.top)?;
        let mut todo = vec![top.to_string()];
        while let Some(dir) = todo.pop() {
            let flags = WatchFlags::CREATE
                | WatchFlags::DELETE
                | WatchFlags::MOVED_FROM
                | WatchFlags::MOVED_TO
                | WatchFlags::MODIFY
                | WatchFlags::ATTRIB
                | WatchFlags::ONLYDIR
                | WatchFlags::DONT_FOLLOW
                | WatchFlags::EXCL_UNLINK;
            // First the watch and then the list: so no new folder stays unseen.
            match inotify::add_watch(&self.fd, self.top.join(&dir), flags) {
                Ok(wd) => self.dirs.insert(wd, dir.clone()),
                // It went away in the meantime.
                Err(Errno::NOENT | Errno::NOTDIR | Errno::ACCESS) if !dir.is_empty() => continue,
                Err(Errno::NOSPC) => return Err(Fault::Io("too many folders for fs.inotify.max_user_watches".into())),
                Err(e) => return Err(fault(e)),
            };
            let Ok(f) = root.folder_in(&dir) else { continue };
            for (name, what) in f.list().unwrap_or_default() {
                let folder = what.or_else(|| f.meta(&name).ok().map(|m| m.what)) == Some(What::Folder);
                if folder && !(dir.is_empty() && name == self.skip) {
                    todo.push(join(&dir, &name));
                }
            }
        }
        Ok(())
    }

    fn drop_tree(&mut self, top: &str) {
        let below = format!("{top}/");
        let old: Vec<i32> = self.dirs.iter().filter(|(_, d)| *d == top || d.starts_with(&below)).map(|(w, _)| *w).collect();
        for wd in old {
            self.dirs.remove(&wd);
            let _ = inotify::remove_watch(&self.fd, wd);
        }
    }

    /// Waits up to `long`, and gives the paths that changed. One with `/` at the end: and everything in
    /// it. `None`: it missed something, so begin again with a new one.
    pub fn next(&mut self, long: Duration) -> Answer<Option<Vec<String>>> {
        let wait = rustix::event::Timespec { tv_sec: long.as_secs() as _, tv_nsec: long.subsec_nanos() as _ };
        match poll(&mut [PollFd::new(&self.fd, PollFlags::IN)], Some(&wait)) {
            Ok(_) | Err(Errno::INTR) => {}
            Err(e) => return Err(fault(e)),
        }
        let mut all = Vec::new();
        let mut r = inotify::Reader::new(&self.fd, &mut self.buf);
        loop {
            match r.next() {
                Ok(e) => {
                    all.push((e.wd(), e.events(), e.file_name().and_then(|n| n.to_str().ok()).map(String::from)));
                    // Not for ever, if somebody changes files without a pause.
                    if all.len() > 10_000 && r.is_buffer_empty() {
                        break;
                    }
                }
                Err(Errno::AGAIN | Errno::INTR) => break,
                Err(e) => return Err(fault(e)),
            }
        }
        let mut out = vec![];
        for (wd, what, name) in all {
            if what.intersects(ReadFlags::QUEUE_OVERFLOW | ReadFlags::UNMOUNT) {
                return Ok(None);
            }
            if what.contains(ReadFlags::IGNORED) {
                if self.dirs.remove(&wd).is_some_and(|d| d.is_empty()) {
                    return Ok(None);
                }
                continue;
            }
            let (Some(dir), Some(name)) = (self.dirs.get(&wd), name) else { continue };
            if dir.is_empty() && name == self.skip {
                continue;
            }
            let path = join(dir, &name);
            if !what.contains(ReadFlags::ISDIR) {
                out.push(path);
                continue;
            }
            if what.intersects(ReadFlags::MOVED_FROM | ReadFlags::DELETE) {
                self.drop_tree(&path);
            }
            if what.intersects(ReadFlags::MOVED_TO | ReadFlags::CREATE) {
                self.add(&path)?;
            }
            out.push(if what.contains(ReadFlags::ATTRIB) { path } else { path + "/" });
        }
        Ok(Some(out))
    }
}
