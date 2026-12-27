//! The share as a folder on a Mac. The client for NFS in macOS shows it, so there is no driver.
use crate::nfs::{MOST, Server};
use crate::vfs::Vfs;
use anyhow::{Context, Result, bail};
use std::fs::Permissions;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

/// An open drive. It closes when this is dropped.
pub struct Mounted(Server, PathBuf);

impl Mounted {
    /// False after someone unmounted the folder.
    pub fn alive(&self) -> bool {
        // macOS does not say that it unmounted. But then the connection is gone.
        self.0.alive() && (self.0.is_used() || is_mounted(&self.1).unwrap_or(true))
    }
}

impl Drop for Mounted {
    /// The server must run until the system wrote all it has.
    fn drop(&mut self) {
        if self.alive() && !unmount(&self.1, false) && !unmount(&self.1, true) {
            log!("the drive did not close cleanly");
        }
    }
}

fn unmount(at: &Path, force: bool) -> bool {
    let mut c = Command::new("/sbin/umount");
    if force {
        c.arg("-f");
    }
    c.arg(at).output().is_ok_and(|o| o.status.success())
}

/// What the system says about a mount of farfold at this place.
fn is_mounted(at: &Path) -> Result<bool> {
    let l = Command::new("/sbin/mount").output()?;
    let end = format!(" on {} (nfs", at.display());
    // Our way in starts with a long number. Another NFS mount has a real path.
    let ours = |l: &str| l.strip_prefix("localhost:/").and_then(|l| l.split_once(&end)).is_some_and(|(w, _)| w.split('/').next().is_some_and(|w| w.len() == 32 && w.bytes().all(|b| b.is_ascii_hexdigit())));
    Ok(String::from_utf8_lossy(&l.stdout).lines().any(ours))
}

/// After a crash, the folder has a drive without a server. This takes it away.
fn clear(at: &Path) -> Result<()> {
    // Only by name: a look into a drive without a server waits for a long time.
    if is_mounted(at)? && !unmount(at, true) {
        bail!("cannot take the old drive away from {}", at.display());
    }
    std::fs::create_dir_all(at).with_context(|| format!("cannot make {}", at.display()))?;
    // Finder makes this file in every folder that it shows.
    let _ = std::fs::remove_file(at.join(".DS_Store"));
    if std::fs::read_dir(at).with_context(|| format!("cannot open {}", at.display()))?.next().is_some() {
        bail!("{} is not empty", at.display());
    }
    Ok(())
}

/// While the drive is closed, no program must write to its folder.
pub fn protect(at: &Path) {
    if clear(at).is_ok() {
        let _ = std::fs::set_permissions(at, Permissions::from_mode(0o555));
    }
}

/// `own`: only farfold uses the folder. It is protected while the drive is closed.
pub fn mount(vfs: Arc<Vfs>, name: &str, at: &Path, own: bool) -> Result<Mounted> {
    let at = &std::path::absolute(at)?;
    if own && at.exists() && !is_mounted(at)? {
        std::fs::set_permissions(at, Permissions::from_mode(0o755))?;
    }
    clear(at)?;
    let below = std::fs::File::open(at)?;
    let me = std::fs::metadata(at)?;
    let s = Server::new(vfs, name, (me.uid(), me.gid()))?;
    // The locks of files are only for programs of this Mac. `actimeo`: a change of another computer
    // shows after one second. `deadtimeout`: programs do not wait for ever if farfold is gone.
    let port = s.port;
    let o = format!("vers=3,tcp,port={port},mountport={port},rsize={MOST},wsize={MOST},dsize=131072,readahead=16,locallocks,rdirplus,noquota,mutejukebox,actimeo=1,hard,intr,deadtimeout=45,nosuid,nodev");
    let r = Command::new("/sbin/mount_nfs").args(["-o", &o]).arg(format!("localhost:{}", s.way)).arg(at).output();
    if own {
        // The folder below the drive.
        below.set_permissions(Permissions::from_mode(0o555))?;
    }
    let r = r?;
    if !r.status.success() {
        bail!("cannot mount {name} at {}: {}", at.display(), String::from_utf8_lossy(&r.stderr).trim());
    }
    Ok(Mounted(s, at.clone()))
}

/// After the drive is gone for good. A folder that the person gave stays. This removes only an
/// empty folder.
pub fn forget(_: &str, at: &Path, own: bool) {
    let r = if own { std::fs::remove_dir(at) } else { std::fs::set_permissions(at, Permissions::from_mode(0o755)) };
    if let Err(e) = r {
        log!("{}: {e}", at.display());
    }
}
