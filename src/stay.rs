//! Takes a folder off the server and keeps it on this computer, and the way back.
use crate::here::{self, Here};
use crate::proto::{Attr, Fault, Kind, Request};
use crate::vfs::{Vfs, join};
use anyhow::{Context, Result, bail};
use std::collections::HashMap;
use std::fs::{self, File};
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};

/// What the service does now, for the command that waits for it. The key is the drive and the path.
static WORK: LazyLock<Mutex<HashMap<(String, String), Work>>> = LazyLock::new(Default::default);

#[derive(Clone, Default)]
pub struct Work {
    pub bytes: u64,
    pub end: Option<Result<String, String>>,
}

/// Starts it. `state` tells how far it is.
pub fn start(v: Arc<Vfs>, drive: &str, path: &str, back: bool) -> Result<()> {
    let key = (drive.to_string(), path.to_string());
    {
        let mut w = WORK.lock().unwrap();
        w.retain(|_, w| w.end.is_none());
        if w.keys().any(|k| k.0 == key.0) {
            bail!("farfold does this for another folder of {drive} now. Try it again later");
        }
        w.insert(key.clone(), Work::default());
    }
    std::thread::spawn(move || {
        let add = |n: u64| {
            if let Some(w) = WORK.lock().unwrap().get_mut(&key) {
                w.bytes += n;
            }
        };
        let r = if back { to_server(&v, &key.1, &add) } else { to_here(&v, &key.1, &add) };
        v.forget_all();
        if let Some(w) = WORK.lock().unwrap().get_mut(&key) {
            w.end = Some(r.map_err(|e| format!("{e:#}")));
        }
    });
    Ok(())
}

pub fn state(drive: &str, path: &str) -> Option<Work> {
    WORK.lock().unwrap().get(&(drive.into(), path.into())).cloned()
}

fn store(v: &Vfs) -> Result<&Arc<Here>> {
    v.here().context("a drive with a password has all its files on the server: here they would not be encrypted")
}

/// The files and folders on the server, each folder before what is in it.
fn tree(v: &Vfs, path: &str, a: Attr, all: &mut Vec<(String, Attr)>) -> Result<(), Fault> {
    all.push((path.into(), a));
    if a.kind == Kind::Dir {
        for e in v.remote().list(path)? {
            tree(v, &join(path, &e.name), e.attr, all)?;
        }
    }
    Ok(())
}

fn to_here(v: &Arc<Vfs>, path: &str, add: &dyn Fn(u64)) -> Result<String> {
    let h = store(v)?;
    if h.place(path).is_some() {
        bail!("{path} is only on this computer already");
    }
    if h.is_in(path) {
        bail!("a folder in {path} is only on this computer already. Do this for the other folders in it one by one, or first `farfold shared` for that one");
    }
    if !v.remote().can_write() {
        bail!(Fault::ReadOnly);
    }
    if v.waiting() > 0 || v.local().is_some_and(|l| l.pending() > 0) {
        bail!("changes of this drive wait for the server. Try it again when they are there");
    }
    let below = format!("{path}/");
    if v.edits().iter().any(|e| *e.path() == *path || e.path().starts_with(&below)) {
        bail!("a program has a file in {path} open. Close it first");
    }
    let mut all = vec![];
    tree(v, path, v.remote().find(path)?.0, &mut all)?;
    let part = h.part()?;
    let copied = (|| {
        for (p, a) in &all {
            let at = if p == path { part.clone() } else { part.join(&p[below.len()..]) };
            if a.kind == Kind::Dir {
                fs::create_dir(&at).with_context(|| format!("cannot make {p} here"))?;
                continue;
            }
            let f = File::create_new(&at).with_context(|| format!("cannot make {p} here"))?;
            let mut n = 0;
            while n < a.size {
                let d = v.read_of(p, *a, n, (a.size - n).min(4 << 20) as u32).with_context(|| p.clone())?;
                if d.is_empty() {
                    bail!("{p} is shorter than the server says");
                }
                here::write_at(&f, &d, n).context("the disk of this computer")?;
                n += d.len() as u64;
                add(d.len() as u64);
            }
            f.sync_all().context("the disk of this computer")?;
        }
        // The times of the folders last: each new file changes them.
        for (p, a) in all.iter().rev() {
            let at = if p == path { part.clone() } else { part.join(&p[below.len()..]) };
            here::set(&at, Some(a.mtime), Some(a.exec)).context("the disk of this computer")?;
        }
        let mut now = vec![];
        tree(v, path, v.remote().find(path)?.0, &mut now)?;
        if now != all {
            bail!("something in {path} changed in the meantime. Try it again");
        }
        Ok(())
    })();
    if let Err(e) = copied {
        here::erase(&part);
        return Err(e.context("nothing changed"));
    }
    // From here on, the copy counts. What stays on the server after an error is hidden, and not lost.
    h.adopt(path, &part)?;
    for (p, a) in all.iter().rev() {
        let dir = a.kind == Kind::Dir;
        let q = Request::Remove { op: crate::edit::new_id(), path: p.clone(), dir, version: (!dir).then_some(a.version), mine: vec![] };
        match v.remote().change(q) {
            Ok(_) | Err(Fault::NotFound) => drop(v.local().map(|l| l.removed(p, dir))),
            Err(e) => bail!("all of {path} is on this computer now. But {p} is still on the server too: {e}"),
        }
    }
    Ok(format!("{} files", all.iter().filter(|f| f.1.kind == Kind::File).count()))
}

fn to_server(v: &Arc<Vfs>, path: &str, add: &dyn Fn(u64)) -> Result<String> {
    let h = store(v)?;
    if !h.is_root(path) {
        match h.roots().into_iter().find(|(p, _)| h.place(path).is_some() && path.starts_with(&format!("{p}/"))) {
            Some((p, _)) => bail!("{path} is a part of {p}, and that is only on this computer. Do this for {p}"),
            None => bail!("{path} is on the server already"),
        }
    }
    let at = h.place(path).context("it is gone")?;
    let mut all = vec![];
    walk(&at, path, &mut all)?;
    if let Some(l) = all.iter().find(|f| f.1.kind == Kind::Link) {
        bail!("{} is a symbolic link, and the server cannot have those. Delete the links first, or leave the folder here", l.0);
    }
    let below = format!("{path}/");
    let place = |p: &str| if p == path { at.clone() } else { at.join(&p[below.len()..]) };
    let hit = h.rules.read().unwrap().stays(path, all[0].1.kind == Kind::Dir, &|d| v.list(d).map(|l| l.iter().map(|e| e.name.clone()).collect()).unwrap_or_default()).is_some();
    if v.remote().find(path).is_ok() {
        bail!("the server has something with this name too. Rename the folder here first");
    }
    // While this goes on, the path means the server.
    h.free(Some(path));
    let r = (|| {
        if hit {
            except(v, path, all[0].1.kind == Kind::Dir)?;
        }
        for (p, a) in &all {
            if a.kind == Kind::Dir {
                v.make_dir(p).with_context(|| p.clone())?;
                continue;
            }
            let f = File::open(place(p)).with_context(|| p.clone())?;
            let (e, _) = v.create(p, a.exec).with_context(|| p.clone())?;
            let mut n = 0;
            let r = loop {
                match here::read(&f, n, 1 << 20).and_then(|d| if d.is_empty() { Ok(0) } else { e.write(v, Some(n), &d).map(|_| d.len() as u64) }) {
                    Ok(0) => break Ok(()),
                    Ok(k) => (n, _) = (n + k, add(k)),
                    Err(x) => break Err(x),
                }
            };
            e.set_time(a.mtime);
            let end = v.close(&e);
            r.and(end).with_context(|| p.clone())?;
        }
        // It counts only when the server has all on its disk, and nothing changed here.
        if v.waiting() > 0 || v.local().is_some_and(|l| l.pending() > 0) {
            bail!("the connection was away");
        }
        let mut now = vec![];
        walk(&at, path, &mut now)?;
        let mut there = vec![];
        tree(v, path, v.remote().find(path)?.0, &mut there)?;
        let short = |l: &[(String, Attr)]| { let mut l: Vec<_> = l.iter().map(|(p, a)| (p.clone(), a.kind, a.size)).collect(); l.sort_by(|a, b| a.0.cmp(&b.0)); l };
        if now != all || short(&there) != short(&all) {
            bail!("something changed in the meantime");
        }
        v.remote().store().context("the server could not store it")?;
        Ok(())
    })();
    if r.is_ok() {
        h.drop_root(path)?;
        here::erase(&at);
    }
    h.free(None);
    r.with_context(|| format!("{path} is still on this computer, with all files. The server can have a part of it. It is hidden here"))?;
    Ok(format!("{} files", all.iter().filter(|f| f.1.kind == Kind::File).count()))
}

fn walk(at: &Path, path: &str, all: &mut Vec<(String, Attr)>) -> Result<()> {
    let a = here::attr(&fs::symlink_metadata(at).with_context(|| path.to_string())?);
    all.push((path.into(), a));
    if a.kind == Kind::Dir {
        for e in fs::read_dir(at)? {
            let e = e?;
            let name = e.file_name().into_string().map_err(|n| anyhow::anyhow!("{} in {path} is not a name for the server", n.display()))?;
            walk(&e.path(), &join(path, &name), all)?;
        }
    }
    Ok(())
}

/// The rules name this folder. Then all computers must know that it is for the server.
fn except(v: &Arc<Vfs>, path: &str, dir: bool) -> Result<()> {
    use crate::ignore::{FILE, exception};
    let line = exception(path, dir);
    let old = match v.open(FILE).and_then(|h| v.read(&h, 0, 256 << 10)) {
        Ok(b) => b,
        Err(Fault::NotFound) => vec![],
        Err(e) => return Err(e).context(FILE),
    };
    let text = String::from_utf8_lossy(&old);
    if text.lines().any(|l| l == line) {
        return Ok(());
    }
    let new = format!("{}{line}\n", if old.is_empty() || old.ends_with(b"\n") { "" } else { "\n" });
    let e = if v.stat(FILE).is_ok() { v.edit(FILE)? } else { v.create(FILE, false)?.0 };
    let r = e.write(v, Some(old.len() as u64), new.as_bytes());
    v.close(&e).context(FILE)?;
    r.context(FILE)?;
    Ok(())
}
