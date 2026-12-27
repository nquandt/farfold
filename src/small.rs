//! Small pictures that the server makes when a photo arrives. Its bytes are here at that time. Later,
//! they can be far away and cost money, and nobody should load a large photo only for a small picture.
//! They are in `.farfold/small` of the share.
use crate::change::read_all;
use crate::proto::{FileVersion, MAX_READ};
use crate::server::{Answer, Share, fault, version};
use crate::thumb;
use rustix::fs::{AtFlags, Mode, OFlags, Stat};
use std::path::PathBuf;
use std::sync::mpsc::{Sender, channel};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const DIR: &str = "small";
/// A program can write a photo in steps. Look at it after this time.
const REST: Duration = Duration::from_secs(1);

struct Job {
    at: Instant,
    share: PathBuf,
    path: String,
    key: String,
}

/// The same after a new name, and different after a change.
pub fn key(s: &Stat) -> String {
    format!("{:x}-{:x}-{:x}-{:x}", s.st_ino, s.st_size, s.st_mtime, s.st_mtime_nsec)
}

/// The file at `path` has new content.
pub fn saved(share: &Share, path: &str, s: &Stat) {
    if !thumb::is_picture(path) || s.st_size <= 0 || s.st_size as u64 > thumb::MOST {
        return;
    }
    static QUEUE: OnceLock<Mutex<Sender<Job>>> = OnceLock::new();
    let q = QUEUE.get_or_init(|| {
        let (tx, rx) = channel::<Job>();
        std::thread::spawn(move || {
            for j in rx {
                std::thread::sleep(REST.saturating_sub(j.at.elapsed()));
                // A bad picture must not stop the others.
                let r = std::panic::catch_unwind(|| Share::new(&j.share, None).is_ok_and(|s| s.make_small(&j.path, &j.key).is_ok()));
                if r.is_err() {
                    log!("cannot make a small picture of {}", j.path);
                }
            }
        });
        Mutex::new(tx)
    });
    let _ = q.lock().unwrap().send(Job { at: Instant::now(), share: share.place().into(), path: path.into(), key: key(s) });
}

impl Share {
    fn make_small(&self, path: &str, want: &str) -> Answer<()> {
        let fd = self.open(path, OFlags::RDONLY | OFlags::NONBLOCK)?;
        let is = || rustix::fs::fstat(&fd).map_err(fault);
        // If it changed again, there is a newer job.
        let s = is()?;
        let dir = self.own(DIR)?;
        if key(&s) != want || rustix::fs::statat(&dir, want, AtFlags::SYMLINK_NOFOLLOW).is_ok() {
            return Ok(());
        }
        let all = read_all(&fd, 0, s.st_size as usize)?;
        let Some(t) = thumb::of(&all) else { return Ok(()) };
        if key(&is()?) != want {
            return Ok(());
        }
        let new = format!("{want}.new");
        let f = OFlags::WRONLY | OFlags::CREATE | OFlags::TRUNC | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let to = rustix::fs::openat(&dir, &new, f, Mode::from_raw_mode(0o600)).map_err(fault)?;
        crate::change::write_all(&to, &t, 0)?;
        rustix::fs::renameat(&dir, &new, &dir, want).map_err(fault)
    }

    /// The small picture of this version. Empty: there is none.
    pub fn small(&self, path: &str, v: FileVersion) -> Answer<Vec<u8>> {
        let fd = self.open(path, OFlags::RDONLY | OFlags::NONBLOCK)?;
        let s = rustix::fs::fstat(&fd).map_err(fault)?;
        if version(&s) != v {
            return Err(crate::proto::Fault::Stale);
        }
        if !thumb::is_picture(path) {
            return Ok(vec![]);
        }
        match rustix::fs::openat(&self.own(DIR)?, key(&s), OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty()) {
            Ok(f) => read_all(&f, 0, MAX_READ as usize),
            Err(_) => Ok(vec![]),
        }
    }

    /// The content is gone for ever, and its small picture too.
    pub fn drop_small(&self, s: &Stat) {
        if let Ok(d) = self.own(DIR) {
            let _ = rustix::fs::unlinkat(&d, key(s), AtFlags::empty());
        }
    }
}
