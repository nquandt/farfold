//! What changed in the shared folder, also through other programs such as Samba.
//!
//! The kernel tells us (inotify). Each folder needs its own watch. A client says one time which
//! number it has, and then the server sends each change. So a client that was away also gets all
//! changes, if they are still in the list. If not, it forgets everything that it knows.
use crate::proto::News;
use crate::server::{OWN, Share};
use crate::vfs::join;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags};
use rustix::io::Errno;
use std::collections::{HashMap, VecDeque};
use std::mem::MaybeUninit;
use std::os::fd::OwnedFd;
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

/// The changes that stay in memory.
const KEEP: usize = 50_000;
/// More than this in one answer: the client forgets everything. That is faster.
const MANY: usize = 5_000;
/// Several changes at one moment give one answer.
const GATHER: Duration = Duration::from_millis(15);

#[derive(Default)]
pub struct Feed {
    now: Mutex<Now>,
    news: Condvar,
}

#[derive(Default)]
struct Now {
    /// 0: we do not see changes now. It is new after each start and each gap.
    epoch: u64,
    /// The number of the next change.
    next: u64,
    log: VecDeque<String>,
    /// Somebody has the changes before this number.
    told: u64,
}

impl Feed {
    pub fn push(&self, path: String) {
        let mut n = self.now.lock().unwrap();
        // A program that writes a large file changes it very often.
        if n.told < n.next && n.log.back() == Some(&path) {
            return;
        }
        n.log.push_back(path);
        n.next += 1;
        if n.log.len() > KEEP {
            n.log.pop_front();
        }
        self.news.notify_all();
    }

    fn reset(&self, sees: bool) {
        let mut r = [0; 8];
        let _ = getrandom::fill(&mut r);
        let epoch = if sees { u64::from_le_bytes(r).max(1) } else { 0 };
        *self.now.lock().unwrap() = Now { epoch, ..Default::default() };
        self.news.notify_all();
    }

    /// Waits up to `long` for a change after `since`.
    pub fn wait(&self, epoch: u64, since: u64, long: Duration) -> News {
        let end = Instant::now() + long;
        let mut n = self.now.lock().unwrap();
        while n.epoch == epoch && since == n.next {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            n = self.news.wait_timeout(n, left).unwrap().0;
        }
        if n.epoch == epoch && since < n.next {
            drop(n);
            std::thread::sleep(GATHER);
            n = self.now.lock().unwrap();
        }
        let first = n.next - n.log.len() as u64;
        n.told = n.next;
        let mut news = News { epoch: n.epoch, next: n.next, all: false, paths: vec![] };
        if n.epoch != epoch || since < first || since > n.next || n.next - since > MANY as u64 {
            news.all = true;
        } else {
            news.paths = n.log.iter().skip((since - first) as usize).cloned().collect();
            news.paths.sort();
            news.paths.dedup();
        }
        news
    }
}

/// Watches the folder until the share goes away.
pub fn start(share: &Arc<Share>) {
    let weak = Arc::downgrade(share);
    std::thread::spawn(move || {
        while let Some(s) = weak.upgrade() {
            let (name, seen) = (s.name.clone(), s.root_age());
            drop(s);
            let r = Watch::new(&weak, seen).and_then(|mut w| w.run());
            let Some(s) = weak.upgrade() else { return };
            s.feed.reset(false);
            if let Err(e) = r {
                let why = if e == Errno::NOSPC { "too many folders for fs.inotify.max_user_watches".into() } else { e.to_string() };
                log!("{name}: cannot see changes of other programs at once: {why}");
                drop(s);
                for _ in 0..60 {
                    std::thread::sleep(Duration::from_secs(1));
                    match weak.upgrade() {
                        None => return,
                        Some(s) if s.root_age() != seen => break,
                        _ => {}
                    }
                }
            }
        }
    });
}

struct Watch {
    share: Weak<Share>,
    /// The root of the share when this began. The disk can go away and come back.
    seen: u64,
    fd: OwnedFd,
    dirs: HashMap<i32, String>,
}

impl Watch {
    fn new(share: &Weak<Share>, seen: u64) -> Result<Self, Errno> {
        let fd = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?;
        let mut w = Watch { share: share.clone(), seen, fd, dirs: HashMap::new() };
        w.add("")?;
        if let Some(s) = share.upgrade() {
            s.feed.reset(true);
        }
        Ok(w)
    }

    /// A folder and all folders in it.
    fn add(&mut self, top: &str) -> Result<(), Errno> {
        let mut todo = vec![top.to_string()];
        while let Some(dir) = todo.pop() {
            let Some(s) = self.share.upgrade() else { return Ok(()) };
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
            match inotify::add_watch(&self.fd, s.place().join(&dir), flags) {
                Ok(wd) => self.dirs.insert(wd, dir.clone()),
                // It went away in the meantime.
                Err(Errno::NOENT | Errno::NOTDIR | Errno::ACCESS) if !dir.is_empty() => continue,
                Err(e) => return Err(e),
            };
            for name in s.folders_in(&dir) {
                if !(dir.is_empty() && name == OWN) {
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

    /// Ends when it must begin again from the start.
    fn run(&mut self) -> Result<(), Errno> {
        let mut buf = vec![MaybeUninit::uninit(); 64 << 10];
        loop {
            let wait = Timespec { tv_sec: 1, tv_nsec: 0 };
            match poll(&mut [PollFd::new(&self.fd, PollFlags::IN)], Some(&wait)) {
                Ok(_) | Err(Errno::INTR) => {}
                Err(e) => return Err(e),
            }
            let Some(share) = self.share.upgrade() else { return Ok(()) };
            if share.root_age() != self.seen {
                return Ok(());
            }
            let mut all = Vec::new();
            let mut r = inotify::Reader::new(&self.fd, &mut buf);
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
                    Err(e) => return Err(e),
                }
            }
            for (wd, what, name) in all {
                if what.intersects(ReadFlags::QUEUE_OVERFLOW | ReadFlags::UNMOUNT) {
                    return Ok(());
                }
                if what.contains(ReadFlags::IGNORED) {
                    if self.dirs.remove(&wd).is_some_and(|d| d.is_empty()) {
                        return Ok(());
                    }
                    continue;
                }
                let (Some(dir), Some(name)) = (self.dirs.get(&wd), name) else { continue };
                if dir.is_empty() && name == OWN {
                    continue;
                }
                let path = join(dir, &name);
                if !what.contains(ReadFlags::ISDIR) {
                    share.feed.push(path);
                    continue;
                }
                if what.intersects(ReadFlags::MOVED_FROM | ReadFlags::DELETE) {
                    self.drop_tree(&path);
                }
                if what.intersects(ReadFlags::MOVED_TO | ReadFlags::CREATE) {
                    self.add(&path)?;
                }
                // The end `/`: and everything in it.
                let whole = !what.contains(ReadFlags::ATTRIB);
                share.feed.push(if whole { path + "/" } else { path });
            }
        }
    }
}
