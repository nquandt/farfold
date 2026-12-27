//! Small pictures that the server makes when a photo arrives. Its bytes are here at that time. Later,
//! they can be far away and cost money, and nobody should load a large photo only for a small picture.
//! They are in `.farfold/small` of the share.
use crate::disk::{How, Meta};
use crate::proto::{FileVersion, MAX_READ};
use crate::server::{Answer, Share, version};
use crate::thumb;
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
pub fn key(s: &Meta) -> String {
    format!("{:x}-{:x}-{:x}-{:x}", s.id, s.size, s.mtime.0, s.mtime.1)
}

/// The file at `path` has new content.
pub fn saved(share: &Share, path: &str, s: &Meta) {
    if !thumb::is_picture(path) || s.size == 0 || s.size > thumb::MOST {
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
        let fd = self.file(path)?;
        let is = || fd.meta();
        // If it changed again, there is a newer job.
        let s = is()?;
        let dir = self.own(DIR)?;
        if key(&s) != want || dir.meta(want).is_ok() {
            return Ok(());
        }
        let all = fd.read_all(0, s.size as usize)?;
        let Some(t) = thumb::of(&all) else { return Ok(()) };
        if key(&is()?) != want {
            return Ok(());
        }
        let new = format!("{want}.new");
        dir.file(&new, How::Private)?.write_all(&t, 0)?;
        dir.rename(&new, &dir, want)
    }

    /// The small picture of this version. Empty: there is none.
    pub fn small(&self, path: &str, v: FileVersion) -> Answer<Vec<u8>> {
        let fd = self.file(path)?;
        let s = fd.meta()?;
        if version(&s) != v {
            return Err(crate::proto::Fault::Stale);
        }
        if !thumb::is_picture(path) {
            return Ok(vec![]);
        }
        match self.own(DIR)?.file(&key(&s), How::Read) {
            Ok(f) => f.read_all(0, MAX_READ as usize),
            Err(_) => Ok(vec![]),
        }
    }

    /// The content is gone for ever, and its small picture too.
    pub fn drop_small(&self, s: &Meta) {
        if let Ok(d) = self.own(DIR) {
            let _ = d.remove(&key(s));
        }
    }
}
