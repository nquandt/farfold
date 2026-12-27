//! The share as a FUSE file system.
use crate::proto::{Attr, Fault, Kind};
use crate::edit::Edit;
use crate::inodes::Inodes;
use crate::vfs::{FRESH, Handle, Vfs, join};
use anyhow::{Context, Result, bail};
use fuser::*;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

struct Drive {
    vfs: Arc<Vfs>,
    inodes: Mutex<Inodes>,
    files: Mutex<HashMap<u64, Arc<File>>>,
    dirs: Mutex<HashMap<u64, Arc<Vec<crate::proto::Entry>>>>,
    next: AtomicU64,
    owner: (u32, u32),
    _end: End,
}

/// An open file. `edit` is there if the program can write.
struct File {
    read: Handle,
    edit: Option<Arc<Edit>>,
    /// The programs that wrote, by the number of their thread. None: we cannot see the program.
    writers: Mutex<HashMap<u32, Option<u32>>>,
}

/// The program of a thread.
fn program(thread: u32) -> Option<u32> {
    let s = std::fs::read_to_string(format!("/proc/{thread}/status")).ok()?;
    s.lines().find_map(|l| l.strip_prefix("Tgid:")?.trim().parse().ok())
}

impl File {
    fn wrote(&self, thread: u32) {
        self.writers.lock().unwrap().entry(thread).or_insert_with(|| program(thread));
    }

    /// A program that starts another one gives it a copy of its open files, and that copy closes too.
    /// This is not the end of the file: the first program still writes.
    fn is_copy(&self, thread: u32) -> bool {
        let w = self.writers.lock().unwrap();
        !w.is_empty() && w.values().all(Option::is_some) && program(thread).is_some_and(|p| !w.values().any(|v| *v == Some(p)))
    }
}

fn errno(f: &Fault) -> Errno {
    match f {
        Fault::NotFound => Errno::ENOENT,
        Fault::NotADirectory => Errno::ENOTDIR,
        Fault::IsADirectory => Errno::EISDIR,
        Fault::AccessDenied | Fault::NoAccess | Fault::BadInvite | Fault::Locked | Fault::TooMuch | Fault::WrongPassword | Fault::Wait(_) => Errno::EACCES,
        Fault::BadVersion => Errno::EPROTO,
        Fault::Busy => Errno::EBUSY,
        Fault::Apart => Errno::EXDEV,
        Fault::Exists => Errno::EEXIST,
        Fault::NotEmpty => Errno::ENOTEMPTY,
        Fault::ReadOnly => Errno::EROFS,
        Fault::Full => Errno::ENOSPC,
        Fault::NameTooLong => Errno::ENAMETOOLONG,
        Fault::Lost => Errno::EIO,
        Fault::Offline(_) => Errno::EIO,
        Fault::Stale => Errno::ESTALE,
        Fault::BadRequest => Errno::EINVAL,
        Fault::Io(e) => {
            eprintln!("{e}");
            Errno::EIO
        }
    }
}

fn time(ns: i64) -> SystemTime {
    let d = Duration::from_nanos(ns.unsigned_abs());
    if ns >= 0 { UNIX_EPOCH + d } else { UNIX_EPOCH - d }
}

fn file_type(k: Kind) -> FileType {
    match k {
        Kind::Dir => FileType::Directory,
        Kind::File => FileType::RegularFile,
        Kind::Link => FileType::Symlink,
    }
}

macro_rules! ok {
    ($e:expr, $reply:expr) => {
        match $e {
            Ok(v) => v,
            Err(e) => return $reply.error(errno(&e)),
        }
    };
}

impl Drive {
    /// The path of something that must be there.
    fn there(&self, dir: INodeNo, name: &OsStr) -> Result<String, Fault> {
        Ok(self.vfs.find(&self.child(dir, name)?)?.0)
    }

    fn child(&self, dir: INodeNo, name: &OsStr) -> Result<String, Fault> {
        Ok(join(&*self.path(dir)?, name.to_str().ok_or(Fault::BadRequest)?))
    }

    fn file(&self, fh: FileHandle) -> Result<Arc<File>, Fault> {
        self.files.lock().unwrap().get(&fh.0).cloned().ok_or(Fault::Lost)
    }

    fn path(&self, ino: INodeNo) -> Result<Arc<str>, Fault> {
        self.inodes.lock().unwrap().path(ino.0).ok_or(Fault::NotFound)
    }

    fn attr(&self, path: &str, a: &Attr) -> FileAttr {
        let dir = a.kind == Kind::Dir;
        FileAttr {
            ino: INodeNo(self.inodes.lock().unwrap().number(path)),
            size: a.size,
            blocks: a.size.div_ceil(512),
            atime: time(a.mtime),
            mtime: time(a.mtime),
            ctime: time(a.mtime),
            crtime: time(a.mtime),
            kind: file_type(a.kind),
            perm: match (dir || a.kind == Kind::Link || a.exec, self.vfs.remote().can_write()) {
                (true, true) => 0o755,
                (true, false) => 0o555,
                (false, true) => 0o644,
                (false, false) => 0o444,
            },
            nlink: 1,
            uid: self.owner.0,
            gid: self.owner.1,
            rdev: 0,
            blksize: 128 * 1024,
            flags: 0,
        }
    }

    fn handle(&self) -> u64 {
        self.next.fetch_add(1, Ordering::Relaxed)
    }
}

impl Filesystem for Drive {
    fn init(&mut self, _: &Request, config: &mut KernelConfig) -> std::io::Result<()> {
        let _ = config.add_capabilities(InitFlags::FUSE_DO_READDIRPLUS | InitFlags::FUSE_READDIRPLUS_AUTO);
        if let Err(most) = config.set_max_write(1 << 20) {
            let _ = config.set_max_write(most);
        }
        if let Err(most) = config.set_max_readahead(1 << 20) {
            let _ = config.set_max_readahead(most);
        }
        Ok(())
    }

    fn lookup(&self, _: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let dir = ok!(self.path(parent), reply);
        let Some(name) = name.to_str() else { return reply.error(Errno::ENOENT) };
        let (path, a) = ok!(self.vfs.find(&join(&dir, name)), reply);
        reply.entry(&FRESH, &self.attr(&path, &a), Generation(0));
    }

    fn getattr(&self, _: &Request, ino: INodeNo, _: Option<FileHandle>, reply: ReplyAttr) {
        let path = ok!(self.path(ino), reply);
        let a = ok!(self.vfs.stat(&path), reply);
        reply.attr(&FRESH, &self.attr(&path, &a));
    }

    fn open(&self, q: &Request, ino: INodeNo, flags: OpenFlags, _: bool, reply: ReplyOpen) {
        let path = ok!(self.path(ino), reply);
        let edit = if flags.acc_mode() == OpenAccMode::O_RDONLY { None } else { Some(ok!(self.vfs.edit(&path), reply)) };
        let read = match self.vfs.open(&path).map(|h| h.by(crate::guard::program(q.pid()))) {
            Ok(h) => h,
            Err(e) => {
                if let Some(x) = edit {
                    let _ = self.vfs.close(&x);
                }
                return reply.error(errno(&e));
            }
        };
        let n = self.handle();
        self.files.lock().unwrap().insert(n, Arc::new(File { read, edit, writers: Default::default() }));
        // No KEEP_CACHE: the kernel reads the file again after each open.
        reply.opened(FileHandle(n), FopenFlags::empty());
    }

    fn create(&self, _: &Request, parent: INodeNo, name: &OsStr, mode: Mode, umask: Mode, _: OpenFlags, _: bool, _: Owner, _: &[SecurityContext<'_>], reply: ReplyCreate) {
        let path = ok!(self.child(parent, name), reply);
        let (edit, a) = ok!(self.vfs.create(&path, mode.bits() & !umask.bits() & 0o100 != 0), reply);
        let read = match self.vfs.open(&path) {
            Ok(h) => h,
            Err(e) => {
                let _ = self.vfs.close(&edit);
                return reply.error(errno(&e));
            }
        };
        let n = self.handle();
        self.files.lock().unwrap().insert(n, Arc::new(File { read, edit: Some(edit), writers: Default::default() }));
        reply.created(&FRESH, &self.attr(&path, &a), Generation(0), FileHandle(n), FopenFlags::empty());
    }

    fn read(&self, _: &Request, _: INodeNo, fh: FileHandle, offset: u64, size: u32, _: OpenFlags, _: Option<LockOwner>, reply: ReplyData) {
        let h = ok!(self.file(fh), reply);
        // A file that is deleted has no path. Its change still has the bytes.
        let own = h.edit.as_ref().filter(|e| e.is_gone()).and_then(|e| e.read(&self.vfs, offset, size));
        let data = ok!(own.unwrap_or_else(|| self.vfs.read(&h.read, offset, size)), reply);
        reply.data(&data);
    }

    fn write(&self, q: &Request, _: INodeNo, fh: FileHandle, offset: u64, data: &[u8], _: WriteFlags, _: OpenFlags, _: Option<LockOwner>, reply: ReplyWrite) {
        let h = ok!(self.file(fh), reply);
        let Some(e) = &h.edit else { return reply.error(Errno::EBADF) };
        h.wrote(q.pid());
        ok!(e.write(&self.vfs, Some(offset), data), reply);
        reply.written(data.len() as u32);
    }

    /// Each `close` of a program comes here, so it can see an error.
    fn flush(&self, q: &Request, _: INodeNo, fh: FileHandle, _: LockOwner, reply: ReplyEmpty) {
        let h = ok!(self.file(fh), reply);
        if let Some(e) = &h.edit
            && !h.is_copy(q.pid())
        {
            ok!(e.save(&self.vfs, false), reply);
        }
        reply.ok();
    }

    fn fsync(&self, _: &Request, _: INodeNo, fh: FileHandle, _: bool, reply: ReplyEmpty) {
        let h = ok!(self.file(fh), reply);
        if let Some(e) = &h.edit {
            ok!(e.save(&self.vfs, true), reply);
        }
        reply.ok();
    }

    fn release(&self, _: &Request, _: INodeNo, fh: FileHandle, _: OpenFlags, _: Option<LockOwner>, _: bool, reply: ReplyEmpty) {
        let f = self.files.lock().unwrap().remove(&fh.0);
        if let Some(e) = f.as_ref().and_then(|f| f.edit.as_ref()) {
            ok!(self.vfs.close(e), reply);
        }
        reply.ok();
    }

    fn setattr(&self, _: &Request, ino: INodeNo, c: SetAttr, fh: Option<FileHandle>, _: bool, reply: ReplyAttr) {
        let path = ok!(self.path(ino), reply);
        if c.uid.is_some_and(|u| u != self.owner.0) || c.gid.is_some_and(|g| g != self.owner.1) {
            return reply.error(Errno::EPERM);
        }
        let mut now = None;
        if let Some(size) = c.size {
            let open = fh.and_then(|f| self.file(f).ok()).and_then(|f| f.edit.clone());
            now = Some(match open {
                Some(e) => ok!(e.resize(&self.vfs, size), reply),
                None => {
                    let e = ok!(self.vfs.edit(&path), reply);
                    let r = e.resize(&self.vfs, size);
                    let end = self.vfs.close(&e);
                    let a = ok!(r, reply);
                    ok!(end, reply);
                    a
                }
            });
        }
        let mtime = c.mtime.map(|t| {
            let t = match t {
                TimeOrNow::SpecificTime(t) => t,
                TimeOrNow::Now => SystemTime::now(),
            };
            match t.duration_since(UNIX_EPOCH) {
                Ok(d) => d.as_nanos() as i64,
                Err(e) => -(e.duration().as_nanos() as i64),
            }
        });
        let a = ok!(self.vfs.stat(&path).or_else(|e| now.ok_or(e)), reply);
        let exec = c.mode.map(|m| m.bits() & 0o100 != 0).filter(|x| *x != a.exec && a.kind == Kind::File);
        let a = if mtime.is_some() || exec.is_some() { ok!(self.vfs.set(&path, mtime, exec), reply) } else { a };
        reply.attr(&FRESH, &self.attr(&path, &a));
    }

    fn mkdir(&self, _: &Request, parent: INodeNo, name: &OsStr, _: Mode, _: Mode, _: Owner, _: &[SecurityContext<'_>], reply: ReplyEntry) {
        let path = ok!(self.child(parent, name), reply);
        let a = ok!(self.vfs.make_dir(&path), reply);
        reply.entry(&FRESH, &self.attr(&path, &a), Generation(0));
    }

    /// Only for what stays on this computer: the server has no links.
    fn symlink(&self, _: &Request, parent: INodeNo, name: &OsStr, target: &Path, _: Owner, _: &[SecurityContext<'_>], reply: ReplyEntry) {
        let path = ok!(self.child(parent, name), reply);
        let a = ok!(self.vfs.make_link(&path, target.as_os_str()), reply);
        reply.entry(&FRESH, &self.attr(&path, &a), Generation(0));
    }

    fn readlink(&self, _: &Request, ino: INodeNo, reply: ReplyData) {
        let path = ok!(self.path(ino), reply);
        let to = ok!(self.vfs.read_link(&path), reply);
        reply.data(std::os::unix::ffi::OsStrExt::as_bytes(to.as_os_str()));
    }

    fn unlink(&self, _: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let path = ok!(self.there(parent, name), reply);
        ok!(self.vfs.remove(&path, false), reply);
        self.inodes.lock().unwrap().gone(&path);
        reply.ok();
    }

    fn rmdir(&self, _: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let path = ok!(self.there(parent, name), reply);
        ok!(self.vfs.remove(&path, true), reply);
        self.inodes.lock().unwrap().gone(&path);
        reply.ok();
    }

    fn rename(&self, _: &Request, parent: INodeNo, name: &OsStr, newparent: INodeNo, newname: &OsStr, flags: RenameFlags, _: Option<Owner>, reply: ReplyEmpty) {
        let from = ok!(self.there(parent, name), reply);
        let to = ok!(self.child(newparent, newname), reply);
        // An old file keeps its name. But a rename of a file to itself changes the case.
        let to = match self.vfs.find(&to) {
            Ok((have, _)) if have != from => have,
            _ => to,
        };
        if !RenameFlags::RENAME_NOREPLACE.contains(flags) {
            return reply.error(Errno::EINVAL);
        }
        ok!(self.vfs.rename(&from, &to, flags.is_empty()), reply);
        if from != to {
            self.inodes.lock().unwrap().moved(&from, &to);
        }
        reply.ok();
    }

    fn opendir(&self, _: &Request, ino: INodeNo, _: OpenFlags, reply: ReplyOpen) {
        let path = ok!(self.path(ino), reply);
        let l = ok!(self.vfs.list(&path), reply);
        let n = self.handle();
        self.dirs.lock().unwrap().insert(n, l);
        reply.opened(FileHandle(n), FopenFlags::empty());
    }

    fn readdir(&self, _: &Request, ino: INodeNo, fh: FileHandle, offset: u64, mut reply: ReplyDirectory) {
        let Some(l) = self.dirs.lock().unwrap().get(&fh.0).cloned() else { return reply.error(Errno::EBADF) };
        let path = ok!(self.path(ino), reply);
        for (i, e) in l.iter().enumerate().skip(offset as usize) {
            let n = self.inodes.lock().unwrap().number(&join(&path, &e.name));
            let kind = file_type(e.attr.kind);
            if reply.add(INodeNo(n), i as u64 + 1, kind, &e.name) {
                break;
            }
        }
        reply.ok();
    }

    fn readdirplus(&self, _: &Request, ino: INodeNo, fh: FileHandle, offset: u64, mut reply: ReplyDirectoryPlus) {
        let Some(l) = self.dirs.lock().unwrap().get(&fh.0).cloned() else { return reply.error(Errno::EBADF) };
        let path = ok!(self.path(ino), reply);
        for (i, e) in l.iter().enumerate().skip(offset as usize) {
            let a = self.attr(&join(&path, &e.name), &e.attr);
            if reply.add(i as u64 + 1, &e.name, &FRESH, &a, Generation(0)) {
                break;
            }
        }
        reply.ok();
    }

    fn releasedir(&self, _: &Request, _: INodeNo, fh: FileHandle, _: OpenFlags, reply: ReplyEmpty) {
        self.dirs.lock().unwrap().remove(&fh.0);
        reply.ok();
    }

    fn statfs(&self, _: &Request, _: INodeNo, reply: ReplyStatfs) {
        let (total, free) = ok!(self.vfs.space(), reply);
        reply.statfs(total / 4096, free / 4096, free / 4096, 0, 0, 4096, 255, 4096);
    }
}

/// An open drive. It closes when this is dropped.
pub struct Mounted(Option<fuser::BackgroundSession>, Arc<AtomicBool>);

/// Tells `Mounted` that the system does not use the drive any more.
struct End(Arc<AtomicBool>);
impl Drop for End {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

impl Mounted {
    /// False after someone unmounted the folder.
    pub fn alive(&self) -> bool {
        !self.1.load(Ordering::Relaxed)
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        // An open file keeps the drive busy. Then it goes from the folder now, and ends later.
        if let Some(Err(e)) = self.0.take().map(|s| s.umount_and_join()) {
            log!("the drive did not close cleanly: {e}");
        }
    }
}

/// After a crash, the folder of the drive gives only errors. This takes such a drive away.
fn clear(at: &Path) -> Result<()> {
    use std::io::ErrorKind;
    match std::fs::metadata(at) {
        Err(e) if e.raw_os_error() == Some(107) => {
            // Only a drive of farfold.
            let ours = std::fs::read_to_string("/proc/self/mountinfo")?
                .lines()
                .filter(|l| l.contains(" - fuse.farfold "))
                .any(|l| l.split(' ').nth(4).is_some_and(|p| Path::new(&p.replace("\\040", " ")) == at));
            if !ours {
                bail!("{} is a broken mount of another program", at.display());
            }
            let r = std::process::Command::new("fusermount3").arg("-uz").arg(at).status()?;
            if !r.success() {
                bail!("cannot take the old drive away from {}", at.display());
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            std::fs::create_dir_all(at).with_context(|| format!("cannot make {}", at.display()))?;
        }
        _ => {}
    }
    // A drive would hide the files that are there.
    if std::fs::read_dir(at).with_context(|| format!("cannot open {}", at.display()))?.next().is_some() {
        bail!("{} is not empty", at.display());
    }
    Ok(())
}

/// While the drive is closed, no program must write to its folder: such files would be on this
/// computer only, and the drive could not open again.
pub fn protect(at: &Path) {
    use std::os::unix::fs::PermissionsExt;
    // Not in a drive that is open, or in a broken one.
    if clear(at).is_ok() {
        let _ = std::fs::set_permissions(at, std::fs::Permissions::from_mode(0o555));
    }
}

/// `own`: only farfold uses the folder. It is protected while the drive is closed.
pub fn mount(vfs: Arc<Vfs>, name: &str, at: &Path, own: bool) -> Result<Mounted> {
    clear(at)?;
    let below = std::fs::File::open(at)?;
    let mode = |m| below.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(m));
    if own {
        mode(0o755)?;
    }
    use std::os::unix::fs::MetadataExt;
    let me = std::fs::metadata("/proc/self")?;
    let ended = Arc::new(AtomicBool::new(false));
    let drive = Drive {
        vfs,
        inodes: Mutex::new(Inodes::new()),
        files: Default::default(),
        dirs: Default::default(),
        next: AtomicU64::new(1),
        owner: (me.uid(), me.gid()),
        _end: End(ended.clone()),
    };
    let mut config = Config::default();
    config.mount_options = vec![
        MountOption::FSName(format!("farfold:{name}")),
        MountOption::Subtype("farfold".into()),
        MountOption::NoSuid,
        MountOption::NoDev,
        MountOption::DefaultPermissions,
    ];
    config.n_threads = Some(32);
    let s = fuser::spawn_mount(drive, at, &config).with_context(|| format!("cannot mount at {}", at.display()));
    if own {
        mode(0o555)?;
    }
    let s = s?;
    Ok(Mounted(Some(s), ended))
}

/// After the drive is gone for good. A folder that the person gave stays. This removes only an
/// empty folder.
pub fn forget(_: &str, at: &Path, own: bool) {
    let r = if own { std::fs::remove_dir(at) } else { std::fs::set_permissions(at, std::os::unix::fs::PermissionsExt::from_mode(0o755)) };
    if let Err(e) = r {
        log!("{}: {e}", at.display());
    }
}
