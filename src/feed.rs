//! What changed in the shared folder, also through other programs such as Samba.
//!
//! `disk::Watcher` tells us. A client says one time which
//! number it has, and then the server sends each change. So a client that was away also gets all
//! changes, if they are still in the list. If not, it forgets everything that it knows.
use crate::disk::{Answer, Watcher};
use crate::proto::News;
use crate::server::{OWN, Share};
use std::collections::VecDeque;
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
            let (name, seen, at) = (s.name.clone(), s.root_age(), s.place().to_path_buf());
            drop(s);
            let r = Watcher::new(&at, OWN).and_then(|w| run(&weak, seen, w));
            let Some(s) = weak.upgrade() else { return };
            s.feed.reset(false);
            if let Err(e) = r {
                log!("{name}: cannot see changes of other programs at once: {e}");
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

/// Ends when it must begin again from the start. `seen`: the root of the share when this began. The
/// disk can go away and come back.
fn run(share: &Weak<Share>, seen: u64, mut w: Watcher) -> Answer<()> {
    if let Some(s) = share.upgrade() {
        s.feed.reset(true);
    }
    loop {
        let news = w.next(Duration::from_secs(1))?;
        let Some(s) = share.upgrade() else { return Ok(()) };
        let Some(news) = news.filter(|_| s.root_age() == seen) else { return Ok(()) };
        news.into_iter().for_each(|p| s.feed.push(p));
    }
}
