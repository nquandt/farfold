//! `farfold have`: which files from outside are in the drives already, and where. The files stay where
//! they are, and only their fingerprints go to the server.
use crate::control;
use crate::proto::{Found, How, MANY, Want};
use crate::state::Dir;
use anyhow::{Context, Result, bail};
use std::fs;
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// So long it waits for a server that still reads new files.
const PATIENCE: Duration = Duration::from_secs(25);

pub fn run(dir: &Dir, what: &[PathBuf], new: bool) -> Result<()> {
    let c = control::drives(dir)?.0;
    let drives: Vec<(String, PathBuf)> = c.shares.keys().filter_map(|n| Some((n.clone(), c.at(n)?))).collect();
    if drives.is_empty() {
        bail!("this computer has no drives");
    }
    let mut skip: Vec<PathBuf> = drives.iter().map(|d| d.1.clone()).collect();
    skip.extend(c.parent.as_ref().map(PathBuf::from));
    let (mut files, mut bad) = (vec![], 0);
    for w in what {
        let full = std::path::absolute(w)?;
        // Each read there is a download.
        if skip.iter().any(|s| full.starts_with(s)) {
            bail!("{} is in a drive. This command is for files that are somewhere else", w.display());
        }
        let m = fs::metadata(w).with_context(|| format!("cannot find {}", w.display()))?;
        if m.is_dir() { walk(w, &skip, &mut files, &mut bad) } else { files.push(w.clone()) }
    }
    files.sort();
    files.dedup();

    let live = std::io::stderr().is_terminal();
    let (mut empty, mut here, mut before, mut none) = (0, 0, 0, 0);
    let (mut left, mut failed) = (0, vec![]);
    let end = Instant::now() + PATIENCE;
    let mut part = vec![];
    for (i, f) in files.iter().enumerate() {
        if live {
            eprint!("\r\x1b[K{} of {}", i + 1, files.len());
        }
        match fingerprint(f) {
            Ok(w) if w.size == 0 => empty += 1,
            Ok(w) => part.push((f, w)),
            Err(e) => {
                bad += 1;
                eprintln!("{}cannot read {}: {e}", if live { "\r\x1b[K" } else { "" }, f.display());
            }
        }
        if part.is_empty() || (part.len() < MANY && i + 1 < files.len()) {
            continue;
        }
        let answers = ask(dir, &drives, &part, end, &mut left, &mut failed)?;
        if live {
            eprint!("\r\x1b[K");
        }
        let mut out = std::io::stdout().lock();
        for ((f, _), found) in part.drain(..).zip(answers) {
            let is = |h: How| found.iter().filter(move |x| x.1.how == h);
            let old = found.iter().filter(|x| matches!(x.1.how, How::Changed | How::Deleted | How::Moved)).max_by_key(|x| x.1.time);
            let lines: Vec<String> = if is(How::Here).next().is_some() {
                here += 1;
                is(How::Here).map(|x| x.0.display().to_string()).collect()
            } else if let Some((at, x, drive)) = old {
                before += 1;
                let day = crate::state::day(x.time)[..10].to_string();
                let back = x.id.as_ref().map(|id| format!(" (farfold restore {drive} {id})")).unwrap_or_else(|| " (NOT kept: this copy can be the last one)".into());
                vec![match x.how {
                    How::Changed => format!("an older version of {}, until {day}{back}", at.display()),
                    How::Deleted => format!("deleted {day}: {}{back}", at.display()),
                    _ => format!("it was at {} until {day} (NOT kept: this copy can be the last one)", at.display()),
                }]
            } else {
                none += 1;
                // Names such as README.md are everywhere.
                let (all, most) = (is(How::Name).count(), 2);
                let mut l: Vec<_> = is(How::Name).take(most).map(|x| format!("another file with this name: {}", x.0.display())).collect();
                if all > most {
                    l.push("and more with this name".into());
                }
                l
            };
            let word = if is(How::Here).next().is_some() { "yes" } else if old.is_some() { "old" } else { "no" };
            if new {
                if word != "yes" {
                    writeln!(out, "{}", f.display())?;
                }
                continue;
            }
            writeln!(out, "{word:<4} {}", f.display())?;
            for l in lines {
                writeln!(out, "       {l}")?;
            }
        }
    }
    let mut all = std::io::stderr().lock();
    writeln!(all, "\n{here} in the drives now, {before} only before, {none} not known")?;
    if empty > 0 {
        writeln!(all, "{empty} empty files are not in the list")?;
    }
    if left > 0 {
        writeln!(all, "The server still reads files for its index (about {left}). Ask again later: until then, a \"no\" is not sure")?;
    }
    for f in &failed {
        writeln!(all, "NOT ASKED: {f}")?;
    }
    if !failed.is_empty() || bad > 0 {
        bail!("the answer is not complete{}", if bad > 0 { format!(": {bad} files or folders could not be read") } else { String::new() });
    }
    // A script must not take these files for new ones.
    if new && left > 0 {
        bail!("the list can have files that are in a drive");
    }
    Ok(())
}

type At = (PathBuf, Found, String);

/// What all drives say about these files.
fn ask(dir: &Dir, drives: &[(String, PathBuf)], part: &[(&PathBuf, Want)], end: Instant, left: &mut u64, failed: &mut Vec<String>) -> Result<Vec<Vec<At>>> {
    let files: Vec<&Want> = part.iter().map(|p| &p.1).collect();
    loop {
        let mut all: Vec<Vec<At>> = part.iter().map(|_| vec![]).collect();
        *left = 0;
        for (name, at) in drives {
            if failed.iter().any(|f| f.starts_with(&format!("{name}: "))) {
                continue;
            }
            let r = control::call(dir, "have", &serde_json::json!({ "drive": name, "files": files })).and_then(|v| {
                let found: Vec<Vec<Found>> = serde_json::from_value(v["found"].clone())?;
                anyhow::ensure!(found.len() == part.len(), "the answer is wrong");
                Ok((found, v["left"].as_u64().unwrap_or(0)))
            });
            match r {
                Ok((found, n)) => {
                    *left += n;
                    for (a, f) in all.iter_mut().zip(found) {
                        a.extend(f.into_iter().map(|f| (f.path.split('/').fold(at.clone(), |p, n| p.join(n)), f, name.clone())));
                    }
                }
                Err(e) => failed.push(format!("{name}: {e:#}")),
            }
        }
        if failed.len() == drives.len() {
            bail!("no drive gave an answer: {}", failed.join("; "));
        }
        let sure = *left == 0 || all.iter().all(|a| a.iter().any(|x| x.1.how == How::Here));
        // Many files are left after the first start. That takes too long to wait.
        if sure || *left > 20 || Instant::now() > end {
            return Ok(all);
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

fn walk(dir: &Path, skip: &[PathBuf], files: &mut Vec<PathBuf>, bad: &mut usize) {
    let all = match fs::read_dir(dir) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("cannot read {}: {e}", dir.display());
            *bad += 1;
            return;
        }
    };
    for e in all {
        let Ok((e, t)) = e.and_then(|e| e.file_type().map(|t| (e, t))) else {
            *bad += 1;
            continue;
        };
        let p = e.path();
        // Links are not followed.
        if t.is_file() {
            files.push(p);
        } else if t.is_dir() && !std::path::absolute(&p).is_ok_and(|p| skip.contains(&p)) {
            walk(&p, skip, files, bad);
        }
    }
}

fn fingerprint(f: &Path) -> std::io::Result<Want> {
    let mut from = fs::File::open(f)?;
    let (mut h, mut b, mut size) = (blake3::Hasher::new(), vec![0; 1 << 20], 0);
    loop {
        match from.read(&mut b) {
            Ok(0) => break,
            Ok(n) => {
                h.update(&b[..n]);
                size += n as u64;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(Want { name: f.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), size, hash: *h.finalize().as_bytes() })
}
