//! What a person can do with the drives and the shares of this computer: for the commands and for the web page.
use crate::state::{self, Dir};
use crate::proto::{Fault, Kind};
use crate::vfs::{Vfs, join};
use crate::{agent, sync};
use anyhow::{Context, Result, bail};
use std::collections::VecDeque;
use std::io::Read;
#[cfg(target_os = "linux")]
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub fn home() -> Result<PathBuf> {
    Ok(std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).filter(|h| !h.is_empty()).context("no home folder. Give the whole path")?.into())
}

/// The folder for all drives. Drives must not hide files, so it is new or empty.
pub fn new_parent(at: PathBuf) -> Result<PathBuf> {
    std::fs::create_dir_all(&at).with_context(|| format!("cannot make the folder {}", at.display()))?;
    if std::fs::read_dir(&at).with_context(|| format!("cannot open {}", at.display()))?.flatten().any(|f| !crate::guide::ours(&f.path())) {
        bail!("{} is not empty. Select a new or an empty folder", at.display());
    }
    Ok(at)
}

/// Opens one more drive here. Gives the name of its computer, and the place.
pub fn open(dir: &Dir, drive: &str, at: Option<PathBuf>, name: Option<String>) -> Result<(String, PathBuf)> {
    let c = dir.client()?;
    let (server, share) = drive.split_once('/').map_or((None, drive), |(s, d)| (Some(s), d));
    let all = agent::servers(&crate::net::Net::Internet, dir)?;
    let have: Vec<_> = all
        .iter()
        .filter(|(_, s)| server.is_none_or(|n| s.name == n) && s.drives.iter().flatten().any(|d| d.name == share))
        .collect();
    let (id, s) = match have[..] {
        [one] => one,
        [] => bail!("no computer has a drive {drive:?} for this one. See `farfold drives`"),
        _ => bail!("more than one computer has a drive {share:?}. Say which one: {}/{share}", have[0].1.name),
    };
    if let Some((n, _)) = c.shares.iter().find(|(_, r)| r.server == *id && r.share == share) {
        bail!("{share} is here already, at {}", c.at(n).unwrap_or_default().display());
    }
    let name = name.unwrap_or_else(|| share.into());
    state::good_name(&name)?;
    let at = dir.change_client(|c| {
        if c.shares.contains_key(&name) {
            bail!("this computer has a drive with the name {name} already. Select another name with --as");
        }
        if at.is_some() && c.shares.keys().any(|n| c.at(n) == at) {
            bail!("{} has a drive already", at.unwrap().display());
        }
        if at.is_none() && c.parent.is_none() {
            c.parent = Some(new_parent(home()?.join("share"))?);
        }
        c.shares.insert(name.clone(), state::Remote::new(*id, share, at));
        c.servers.entry(*id).or_default().not.retain(|n| n != share);
        Ok(c.at(&name).unwrap())
    })?;
    Ok((s.name.clone(), at))
}

/// Closes a drive here. The files stay on the server.
pub fn forget(dir: &Dir, share: &str, force: bool) -> Result<()> {
    let n = agent::waiting(dir, share)?;
    if n > 0 && !force {
        bail!("{n} changes in {share} are only on this computer. Wait until the server has them, or use --force. Then they stay here, and go to the server when you open the drive again");
    }
    dir.change_client(|c| {
        let r = c.shares.remove(share).with_context(|| format!("no drive has the name {share:?}"))?;
        c.servers.entry(r.server).or_default().not.push(r.share);
        Ok(())
    })
}

/// A folder or file that is always on this computer.
pub fn keep(dir: &Dir, share: &str, path: &str) -> Result<()> {
    dir.change_client(|c| {
        let l = &mut c.shares.get_mut(share).context("the drive is gone")?.keep;
        if !l.iter().any(|o| sync::inside(path, o)) {
            l.retain(|o| !sync::inside(o, path));
            l.push(path.into());
        }
        Ok(())
    })
}

pub fn unkeep(dir: &Dir, share: &str, path: &str) -> Result<()> {
    dir.change_client(|c| {
        let l = &mut c.shares.get_mut(share).context("the drive is gone")?.keep;
        let n = l.len();
        l.retain(|o| *o != path);
        if l.len() == n {
            match l.iter().find(|o| sync::inside(path, o)) {
                Some(o) => bail!("it stays here because of {}", if o.is_empty() { "the whole drive" } else { o }),
                None => bail!("{path} does not have to stay here"),
            }
        }
        Ok(())
    })
}

/// Shares a folder, or changes how it is shared. `None`: as before. Gives the folder, the name, the days and if it is private.
#[cfg(target_os = "linux")]
pub fn share(dir: &Dir, folder: &Path, name: Option<String>, days: Option<u32>, private: Option<bool>) -> Result<(PathBuf, String, u32, bool)> {
    let folder = folder.canonicalize().with_context(|| format!("cannot find {}", folder.display()))?;
    crate::server::Share::new(&folder, None)?;
    let name = name.unwrap_or_else(|| folder.file_name().unwrap_or_default().to_string_lossy().to_lowercase());
    state::good_name(&name).context("give the share a name with --name")?;
    let disk = crate::disk::disk_of(&folder);
    dir.change_server(|s| {
        let old = s.shares.get(&name);
        if let Some(old) = old.filter(|o| o.folder != folder) {
            bail!("{name} is already the name of {}", old.folder.display());
        }
        let mut f = old.cloned().unwrap_or_else(|| state::Folder::new(folder.clone()));
        f.disk = disk;
        f.keep_days = days.unwrap_or(f.keep_days);
        f.private = private.unwrap_or(f.private);
        let r = (folder.clone(), name.clone(), f.keep_days, f.private);
        s.shares.insert(name, f);
        Ok(r)
    })
}

#[cfg(target_os = "linux")]
pub fn unshare(dir: &Dir, name: &str) -> Result<()> {
    dir.change_server(|s| {
        s.shares.remove(name).with_context(|| format!("no share has the name {name:?}"))?;
        // A later share with this name starts with no access.
        for i in &mut s.invites {
            i.shares.remove(name);
        }
        for d in &mut s.devices {
            d.shares.remove(name);
        }
        Ok(())
    })
}

#[cfg(target_os = "linux")]
pub fn set_lock(dir: &Dir, share: &str, lock: Option<crate::lock::Lock>) -> Result<()> {
    dir.change_server(|s| {
        s.shares.get_mut(share).context("the share is gone")?.lock = lock;
        Ok(())
    })
}

/// The places where the page can share one more folder: next to the ones that are shared already.
/// So somebody with the page cannot open all of the disk. With the folders there that are free.
#[cfg(target_os = "linux")]
pub fn places(dir: &Dir) -> Result<Vec<(PathBuf, Vec<String>)>> {
    let shares = dir.server()?.shares;
    let all: std::collections::BTreeSet<_> = shares.values().filter_map(|f| f.folder.parent()).filter(|p| p.parent().is_some()).map(PathBuf::from).collect();
    Ok(all
        .into_iter()
        .filter_map(|p| {
            let mut l: Vec<_> = std::fs::read_dir(&p)
                .ok()?
                .flatten()
                .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| !n.starts_with('.') && free(dir, &shares, &p.join(n)))
                .collect();
            l.sort();
            Some((p, l))
        })
        .collect())
}
/// A folder in a folder that is shared, or around it, would go around its password.
#[cfg(target_os = "linux")]
fn free(dir: &Dir, shares: &std::collections::BTreeMap<String, state::Folder>, at: &Path) -> bool {
    let own = dir.path("").canonicalize().unwrap_or_else(|_| dir.path(""));
    let apart = |o: &Path| !at.starts_with(o) && !o.starts_with(at);
    apart(&own) && shares.values().all(|f| apart(&f.folder))
}

/// Shares a folder that is in one of the `places`. It can be a new one.
#[cfg(target_os = "linux")]
pub fn share_at(dir: &Dir, place: &str, folder: &str, name: &str, private: bool) -> Result<()> {
    let shares = dir.server()?.shares;
    let (place, _) = places(dir)?.into_iter().find(|p| p.0 == Path::new(place)).context("only folders next to a shared folder can be shared here. For others: farfold share <folder>")?;
    if folder.is_empty() || folder.starts_with('.') || folder.len() > 200 || folder.chars().any(|c| c == '/' || c.is_control()) {
        bail!("this is not a good name for a folder");
    }
    state::good_name(name)?;
    if shares.contains_key(name) {
        bail!("{name} is already the name of a shared folder");
    }
    let at = place.join(folder);
    if !free(dir, &shares, &at) {
        bail!("this folder is shared already, or a part of it");
    }
    match std::fs::symlink_metadata(&at) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => bail!("{folder} is not a folder"),
        Err(_) => std::fs::create_dir(&at).with_context(|| format!("cannot make the folder {}", at.display()))?,
    }
    share(dir, &at, Some(name.into()), None, Some(private))?;
    Ok(())
}

/// An invite for one more computer. No names: for all drives that are not private, also later ones.
#[cfg(target_os = "linux")]
pub fn invite(dir: &Dir, shares: &[String], hours: u64, access: state::Access) -> Result<String> {
    if !(1..=24 * 30).contains(&hours) {
        bail!("an invite can live 1 hour to 720 hours");
    }
    let server = *dir.server_key()?.public().as_bytes();
    let secret = crate::lock::random::<16>();
    dir.change_server(|s| {
        if let Some(n) = shares.iter().find(|n| !s.shares.contains_key(*n)) {
            bail!("no share has the name {n:?}");
        }
        let now = state::now();
        s.invites.retain(|i| i.expires > now);
        s.invites.push(state::Invite {
            hash: state::hash(&secret),
            all: shares.is_empty().then_some(access),
            shares: shares.iter().map(|n| (n.clone(), access)).collect(),
            expires: now + hours * 3600,
        });
        Ok(())
    })?;
    Ok(state::Ticket { server, secret }.text())
}

/// An invite that nobody can use any more.
#[cfg(target_os = "linux")]
pub fn cancel_invite(dir: &Dir, hash: &str) -> Result<()> {
    dir.change_server(|s| {
        let n = s.invites.len();
        s.invites.retain(|i| i.hash != hash);
        if s.invites.len() == n {
            bail!("the invite is gone already. Maybe a computer used it just now");
        }
        Ok(())
    })
}

/// What a computer can do with one share. `None` as the share: with those that come later, and then
/// nothing changes for the ones that are here now. `device` is its name or its key.
#[cfg(target_os = "linux")]
pub fn allow(dir: &Dir, device: &str, share: Option<&str>, access: Option<state::Access>) -> Result<()> {
    dir.change_server(|s| {
        if let Some(share) = share.filter(|n| !s.shares.contains_key(*n)) {
            bail!("no share has the name {share:?}");
        }
        let d = s.devices.iter_mut().find(|d| d.name == device || d.key.to_string() == device).with_context(|| format!("no computer has the name {device:?}"))?;
        match share {
            Some(n) => {
                d.shares.insert(n.into(), access);
            }
            None => {
                for (n, f) in &s.shares {
                    let now = d.access(n, f);
                    d.shares.entry(n.clone()).or_insert(now);
                }
                d.all = access;
            }
        }
        Ok(())
    })
}

/// Takes all access of a computer away, by its name or its key.
#[cfg(target_os = "linux")]
pub fn remove_device(dir: &Dir, device: &str) -> Result<()> {
    dir.change_server(|s| {
        let n = s.devices.len();
        s.devices.retain(|d| d.name != device && d.key.to_string() != device);
        if s.devices.len() == n {
            bail!("no computer has the name {device:?}. See `farfold devices`");
        }
        Ok(())
    })
}

/// Deletes a file, or a folder with all that is in it. Files stay in the old versions.
pub fn remove(v: &Vfs, path: &str) -> Result<(), Fault> {
    if path.is_empty() {
        return Err(Fault::BadRequest);
    }
    let dir = v.stat(path)?.kind == Kind::Dir;
    if dir {
        for e in v.list(path)?.iter() {
            remove(v, &join(path, &e.name))?;
        }
    }
    v.remove(path, dir)
}

/// Moves a file or a folder to another drive of the same server at once, or shows a file there too (`link`).
pub fn move_to(v: &Vfs, path: &str, there: &Vfs, to: &str, link: bool) -> Result<()> {
    // The server moves what it has. A change that is still here would come to the old place.
    let start = Instant::now();
    while v.waiting() > 0 && start.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(50));
    }
    if v.waiting() > 0 {
        bail!("changes of this drive wait for the server, or a program has a file open. Try again when they are there");
    }
    v.remote().move_to(path, there.remote(), to, link)?;
    // The server tells it too, but the next look must see it already.
    v.news(false, &[format!("{path}/")]);
    there.news(false, &[format!("{to}/")]);
    Ok(())
}

/// A new file with the bytes of `from`. It gets its name at the end, so half a file never shows.
pub fn upload(v: &Arc<Vfs>, path: &str, replace: bool, size: u64, from: &mut dyn Read) -> Result<()> {
    if !replace && v.stat(path).is_ok() {
        bail!(Fault::Exists);
    }
    let (dir, _) = path.rsplit_once('/').unwrap_or(("", path));
    let part = join(dir, &format!(".upload-{}", crate::lock::text(&crate::lock::random::<6>())));
    let (e, _) = v.create(&part, false)?;
    let r = (|| -> Result<()> {
        let mut at = 0;
        let mut b = vec![0; 1 << 20];
        while at < size {
            let n = from.read(&mut b)?;
            if n == 0 {
                bail!("the upload stopped before its end");
            }
            e.write(v, Some(at), &b[..n])?;
            at += n as u64;
        }
        Ok(())
    })();
    let end = v.close(&e);
    let r = r.and_then(|_| Ok(end?)).and_then(|_| Ok(v.rename(&part, path, replace)?));
    if r.is_err() {
        let _ = v.remove(&part, false);
    }
    r
}

/// Files and folders with `text` in their name. False: there was no time for all of them.
pub fn search(v: &Vfs, under: &str, text: &str, most: usize) -> Result<(Vec<(String, crate::proto::Entry)>, bool), Fault> {
    let (start, text) = (Instant::now(), text.to_lowercase());
    let mut next = VecDeque::from([under.to_string()]);
    let mut out = vec![];
    while let Some(d) = next.pop_front() {
        if start.elapsed() > Duration::from_secs(4) || out.len() >= most {
            return Ok((out, false));
        }
        // A folder that is gone, or that is not here, does not stop the search.
        let Ok(l) = v.list(&d) else { continue };
        for e in l.iter() {
            let at = join(&d, &e.name);
            if e.attr.kind == Kind::Dir {
                next.push_back(at.clone());
            }
            if e.name.to_lowercase().contains(&text) {
                out.push((at, e.clone()));
            }
        }
    }
    Ok((out, true))
}
