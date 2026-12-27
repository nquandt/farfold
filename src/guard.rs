//! Slows a program that loads many files of a drive, and then stops it. A scan or a backup of the whole computer would
//! else load all files of the server: that fills the network and the disk, and cloud storage costs money.
use std::collections::{BTreeSet, HashMap, HashSet};
use serde::{Deserialize, Serialize};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// So many files are free. Then a program gets some each minute, because an error would leave holes
/// in a copy.
const FREE: f64 = 100.0;
const EACH_MINUTE: f64 = 100.0;
/// Each one that waits has a thread of the drive, and the other programs need some too.
const WAITING: usize = 20;
/// The end, in one hour. All of this is only about files that are not on this computer.
const FILES: usize = 1000;
const BYTES: u64 = 50 << 30;
/// How long the status shows a slow one after its last file.
const SHOW: Duration = Duration::from_secs(60);
const TIME: Duration = Duration::from_secs(3600);
/// With them, a person copies files, and sees what happens.
const PEOPLE: [&str; 4] = ["explorer.exe", "nautilus", "dolphin", "thunar"];

struct Use {
    since: Instant,
    files: HashSet<String>,
    bytes: u64,
    stopped: bool,
    /// How many files it can load now without a wait. Less than 0: others wait before it.
    free: f64,
    last: Instant,
    slow: Option<Instant>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Held {
    pub program: String,
    /// False: it only gets less.
    pub stopped: bool,
}

#[derive(Default)]
pub struct Guard {
    uses: Mutex<HashMap<String, Use>>,
    allowed: Mutex<BTreeSet<String>>,
    waiting: AtomicUsize,
}

impl Guard {
    pub fn allow(&self, who: &BTreeSet<String>) {
        let mut a = self.allowed.lock().unwrap();
        if *a != *who {
            self.uses.lock().unwrap().retain(|n, _| !who.contains(n));
            a.clone_from(who);
        }
    }

    /// `who` wants bytes that are not here. False: not now.
    pub fn may(&self, who: &str, path: &str, bytes: u64) -> bool {
        let Some(wait) = self.count(who, path, bytes, FILES, BYTES) else { return false };
        if wait.is_zero() {
            return true;
        }
        let few = self.waiting.fetch_add(1, Ordering::SeqCst) < WAITING;
        if few {
            std::thread::sleep(wait);
        }
        self.waiting.fetch_sub(1, Ordering::SeqCst);
        // It got nothing, so it does not count.
        if !few && let Some(u) = self.uses.lock().unwrap().get_mut(who) {
            u.files.remove(path);
            u.free += 1.0;
        }
        few
    }

    /// How long it must wait. None: it gets nothing.
    fn count(&self, who: &str, path: &str, bytes: u64, most_files: usize, most_bytes: u64) -> Option<Duration> {
        if PEOPLE.contains(&who) || self.allowed.lock().unwrap().contains(who) {
            return Some(Duration::ZERO);
        }
        let mut uses = self.uses.lock().unwrap();
        uses.retain(|_, u| u.since.elapsed() < TIME);
        let u = uses.entry(who.into()).or_insert_with(|| Use { since: Instant::now(), files: HashSet::new(), bytes: 0, stopped: false, free: FREE, last: Instant::now(), slow: None });
        if u.stopped {
            return None;
        }
        let mut wait = Duration::ZERO;
        if !u.files.contains(path) {
            u.files.insert(path.into());
            u.free = (u.free + u.last.elapsed().as_secs_f64() * EACH_MINUTE / 60.0).min(FREE) - 1.0;
            u.last = Instant::now();
            if u.free < 0.0 {
                wait = Duration::from_secs_f64((-u.free * 60.0 / EACH_MINUTE).min(15.0));
                if u.slow.is_none_or(|t| t.elapsed() > SHOW) {
                    log!("{who} loads many files, so it gets fewer of them now");
                }
                u.slow = Some(Instant::now());
            }
        }
        u.bytes += bytes;
        if u.files.len() > most_files || u.bytes > most_bytes {
            log!("{who} loads too much: {} files, {:.1} GB in {} minutes. It gets no more for now", u.files.len(), u.bytes as f64 / (1u64 << 30) as f64, u.since.elapsed().as_secs() / 60);
            (u.stopped, u.files) = (true, HashSet::new());
        }
        (!u.stopped).then_some(wait)
    }

    /// The programs that get less or nothing now.
    pub fn held(&self) -> Vec<Held> {
        let uses = self.uses.lock().unwrap();
        let is = |u: &Use| u.since.elapsed() < TIME && (u.stopped || u.slow.is_some_and(|t| t.elapsed() < SHOW));
        let mut all: Vec<_> = uses.iter().filter(|(_, u)| is(u)).map(|(n, u)| Held { program: n.clone(), stopped: u.stopped }).collect();
        all.sort_by(|a, b| a.program.cmp(&b.program));
        all
    }
}

/// The name of a program, in small letters.
#[cfg(target_os = "linux")]
pub fn program(id: u32) -> Option<String> {
    // The first line is short, but a script has its own name there.
    let n = std::fs::read_to_string(format!("/proc/{id}/comm")).ok()?;
    Some(n.trim().to_lowercase()).filter(|n| !n.is_empty())
}
#[cfg(windows)]
pub fn program(id: u32) -> Option<String> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW};
    use windows::core::PWSTR;
    if id == 0 {
        return None;
    }
    let (mut name, mut len) = ([0u16; 1024], 1024);
    // SAFETY: the buffer has `len` places, and the handle closes once.
    unsafe {
        let p = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, id).ok()?;
        let r = QueryFullProcessImageNameW(p, PROCESS_NAME_WIN32, PWSTR(name.as_mut_ptr()), &mut len);
        let _ = CloseHandle(p);
        r.ok()?;
    }
    let all = String::from_utf16_lossy(&name[..len as usize]);
    Some(all.rsplit('\\').next()?.to_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_program_cannot_load_all_of_a_drive() {
        let g = Guard::default();
        let may = |who: &str, path: &str, bytes| g.count(who, path, bytes, 3, 1000).is_some();
        let stopped = || g.held().into_iter().filter(|h| h.stopped).map(|h| h.program).collect::<Vec<_>>();
        for n in 0..3 {
            // The same file again counts one time.
            assert!(may("scan", &format!("f{n}"), 10));
            assert!(may("scan", &format!("f{n}"), 10));
        }
        assert!(!may("scan", "f3", 10));
        assert!(!may("scan", "f0", 10));
        assert_eq!(stopped(), ["scan"]);
        // The others go on, also with a large film. But not without an end.
        assert!(may("player", "film", 900));
        assert!(!may("player", "film", 200));
        for n in 0..9 {
            assert!(may("explorer.exe", &format!("f{n}"), 500));
        }
        g.allow(&["scan".to_string()].into());
        assert!(may("scan", "f4", 10));
        assert_eq!(stopped(), ["player"]);
    }

    #[test]
    fn many_files_make_a_program_slow_before_it_stops() {
        let g = Guard::default();
        let wait = |n: usize| g.count("scan", &format!("f{n}"), 1, FILES, BYTES).unwrap();
        assert!((0..100).all(|n| wait(n).is_zero()));
        assert!(g.held().is_empty());
        // One each 0.6 seconds, and those that come together wait one after the other.
        let (a, b) = (wait(100).as_secs_f64(), wait(101).as_secs_f64());
        assert!(a > 0.5 && a < 0.7 && b > 1.0 && b < 1.3, "{a} {b}");
        // More of the same file is free.
        assert!(wait(101).is_zero());
        assert_eq!(g.held(), [Held { program: "scan".into(), stopped: false }]);
    }

    /// Programs with many threads: those that find no place to wait do not use up the limit.
    #[test]
    fn a_refused_file_does_not_count() {
        let g = Guard::default();
        for n in 0..100 {
            assert!(g.may("copy", &format!("f{n}"), 1));
        }
        g.waiting.store(WAITING, Ordering::SeqCst);
        assert!((0..2000).all(|n| !g.may("copy", &format!("g{n}"), 1)));
        g.waiting.store(0, Ordering::SeqCst);
        assert!(g.may("copy", "g0", 1));
        assert_eq!(g.held(), [Held { program: "copy".into(), stopped: false }]);
    }
}
