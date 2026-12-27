//! Messages of the services. On Linux they go to the journal. A Windows service has no output,
//! so there they go to a file.
use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const BIGGEST: u64 = 1 << 20;

struct Log {
    file: Option<(PathBuf, File)>,
    last: Option<(String, Instant)>,
}
static LOG: Mutex<Log> = Mutex::new(Log { file: None, last: None });

macro_rules! log {
    ($($a:tt)*) => { $crate::log::write(format!($($a)*)) };
}

#[cfg_attr(not(windows), allow(dead_code))]
pub fn to_file(path: PathBuf) -> std::io::Result<()> {
    let f = File::options().create(true).append(true).open(&path)?;
    LOG.lock().unwrap().file = Some((path, f));
    Ok(())
}

pub fn write(text: String) {
    let mut l = LOG.lock().unwrap();
    // An offline share gives the same message for each request.
    if l.last.as_ref().is_some_and(|(t, at)| *t == text && at.elapsed() < Duration::from_secs(60)) {
        return;
    }
    match &mut l.file {
        None => eprintln!("{text}"),
        Some((path, f)) => {
            // One old file stays.
            if f.metadata().is_ok_and(|m| m.len() > BIGGEST) {
                let _ = std::fs::rename(&*path, path.with_extension("old.log"));
                if let Ok(new) = File::options().create(true).append(true).open(&*path) {
                    *f = new;
                }
            }
            let _ = writeln!(f, "{} {text}", crate::state::now());
        }
    }
    l.last = Some((text, Instant::now()));
}
