//! Problems that a person must know about: the server finds them and sends them to all its computers.
use crate::proto::Notice;
use crate::state::Dir;
use std::time::Duration;

/// The server writes what it found here, for its own page and `farfold status`.
pub const FILE: &str = "server-notices.json";
/// Other programs of the server, such as a backup, put a text file with a problem here. No file: no problem.
const FOLDER: &str = "notices";
/// If this file is there, a backup changes its time after each good run.
const BACKUP: &str = "backup-good";
const OLD: Duration = Duration::from_secs(3 * 86400);

fn new(id: impl Into<String>, text: impl Into<String>) -> Notice {
    Notice { id: id.into(), text: text.into() }
}

/// `waits`: for how long new changes of a share are not on its disk, and if the disk said no.
pub fn storing(share: &str, waits: Duration, failed: bool) -> Option<Notice> {
    let m = waits.as_secs() / 60;
    // A big upload can need long. An error is an error soon.
    let since = match m {
        1440.. => "a day",
        120.. => "2 hours",
        10.. => "10 minutes",
        2.. if failed => "2 minutes",
        _ => return None,
    };
    let why = if failed { "Its storage says no" } else { "Its storage does not answer, or a big upload is not ready. Your computers keep new changes on their own disks until it works again" };
    Some(new(format!("store {share} {since}"), format!("{share}: the server could not store new changes for more than {since}. {why}. Do not switch the server off now")))
}

pub fn space(share: &str, total: u64, free: u64) -> Option<Notice> {
    (total > 0 && free < (total / 33).min(10 << 30)).then(|| new(format!("space {share}"), format!("{share}: the disk of the server is nearly full")))
}

/// What other programs of the server say.
pub fn others(dir: &Dir) -> Vec<Notice> {
    let mut all: Vec<_> = std::fs::read_dir(dir.path(FOLDER)).into_iter().flatten().flatten().filter_map(|f| {
        let name = f.file_name().into_string().ok().filter(|n| n.ends_with(".txt"))?;
        let mut b = vec![];
        std::io::Read::read_to_end(&mut std::io::Read::take(std::fs::File::open(f.path()).ok()?, 500), &mut b).ok()?;
        let text = String::from_utf8_lossy(&b).trim().to_string();
        (!text.is_empty()).then(|| new(name, text))
    }).take(20).collect();
    all.sort_by(|a, b| a.id.cmp(&b.id));
    if std::fs::metadata(dir.path(BACKUP)).and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|e| e > OLD)) {
        all.push(new("backup old", "There was no good backup for more than 3 days"));
    }
    all
}

/// A message on the screen. It is only a help: the page has the same text.
pub fn show(text: &str) {
    #[cfg(target_os = "linux")]
    let r = std::process::Command::new("notify-send").args(["-a", "farfold", "-i", "farfold", "-u", "critical", "farfold", text]).status().map(|_| ());
    #[cfg(target_os = "macos")]
    let r = std::process::Command::new("/usr/bin/osascript").args(["-e", "on run a", "-e", "display notification (item 1 of a) with title \"farfold\"", "-e", "end run", text]).status().map(|_| ());
    // A service has no screen of its own.
    #[cfg(windows)]
    let r = {
        use windows::Win32::System::RemoteDesktop::{WTSGetActiveConsoleSessionId, WTSSendMessageW};
        use windows::Win32::UI::WindowsAndMessaging::{MB_ICONWARNING, MESSAGEBOX_RESULT};
        use windows::core::HSTRING;
        let (title, body) = (HSTRING::from("farfold"), HSTRING::from(text));
        // SAFETY: the texts live until the call ends, and it does not wait for an answer.
        unsafe { WTSSendMessageW(None, WTSGetActiveConsoleSessionId(), &title, title.len() as u32 * 2, &body, body.len() as u32 * 2, MB_ICONWARNING, 0, &mut MESSAGEBOX_RESULT(0), false) }.map_err(std::io::Error::other)
    };
    if let Err(e) = r {
        log!("no message on the screen: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_real_problems() {
        let min = |m: u64| Duration::from_secs(m * 60);
        assert!(storing("a", min(9), false).is_none() && storing("a", min(1), true).is_none());
        assert!(storing("a", min(11), false).is_some() && storing("a", min(3), true).unwrap().text.contains("says no"));
        // The text stays the same for a time, so that nobody hears it again each minute.
        assert_eq!(storing("a", min(40), false), storing("a", min(100), false));
        assert!(space("a", 1 << 40, 20 << 30).is_none() && space("a", 1 << 40, 5 << 30).is_some() && space("a", 100 << 30, 4 << 30).is_none() && space("a", 0, 0).is_none());
        let t = tempfile::tempdir().unwrap();
        let d = Dir::new(Some(t.path().into())).unwrap();
        assert!(others(&d).is_empty());
        std::fs::create_dir(d.path(FOLDER)).unwrap();
        std::fs::write(d.path(FOLDER).join("backup.txt"), "The backup failed\n").unwrap();
        std::fs::write(d.path(FOLDER).join("empty.txt"), "").unwrap();
        let f = std::fs::File::create(d.path(BACKUP)).unwrap();
        assert_eq!(others(&d), [new("backup.txt", "The backup failed")]);
        f.set_modified(std::time::SystemTime::now() - Duration::from_secs(4 * 86400)).unwrap();
        assert_eq!(others(&d).len(), 2);
    }
}
