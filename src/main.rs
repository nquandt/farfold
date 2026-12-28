#[macro_use]
mod log;
mod act;
mod agent;
mod service;
#[cfg(target_os = "linux")]
mod change;
#[cfg(target_os = "linux")]
mod disk;
#[cfg(target_os = "linux")]
mod feed;
#[cfg(target_os = "linux")]
mod link;
mod client;
mod edit;
#[cfg(target_os = "linux")]
mod mount_linux;
#[cfg(target_os = "macos")]
mod mount_mac;
#[cfg(windows)]
mod mount_cloud;
#[cfg(all(windows, feature = "winfsp"))]
mod mount_windows;
mod guard;
mod guide;
mod notice;
mod skill;
#[allow(dead_code)]
mod here;
mod stay;
#[allow(dead_code)]
mod ignore;
#[cfg(target_os = "linux")]
mod index;
mod inodes;
mod have;
mod names;
#[cfg(any(target_os = "macos", test))]
mod nfs;
#[cfg(any(target_os = "macos", test))]
mod side;
mod net;
mod proto;
#[cfg(target_os = "linux")]
mod server;
mod state;
mod local;
mod lock;
mod keys;
mod control;
mod stage;
mod store;
mod sync;
#[cfg(all(test, target_os = "linux"))]
mod tests;
mod transport;
#[cfg(target_os = "linux")]
mod small;
mod thumb;
mod vfs;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use state::{Dir, Ticket};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use transport::{Address, Connect};

/// The keys of the computers that are connected.
/// The list of the server for what stays on the computers.
#[cfg(target_os = "linux")]
const IGNORE: &str = "ignore.txt";
const SERVER_STATUS: &str = "server-status.json";

/// A folder of one computer, as a drive on another.
#[derive(Parser)]
#[command(version)]
struct Args {
    /// Where farfold keeps its keys and settings
    #[arg(long, global = true, env = "FARFOLD_DIR")]
    dir: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Share a folder of this computer
    #[cfg(target_os = "linux")]
    Share {
        folder: PathBuf,
        /// The name that other computers see. The default is the name of the folder
        #[arg(long)]
        name: Option<String>,
        /// How many days old versions and deleted files stay
        #[arg(long)]
        keep_days: Option<u32>,
        /// Only for computers that you name with `farfold allow`, not for all
        #[arg(long)]
        private: bool,
        /// Not private any more
        #[arg(long, conflicts_with = "private")]
        public: bool,
    },
    /// Set the password of a drive. Each computer then needs it to open the drive. The files on the
    /// disk of the server do not change
    #[cfg(target_os = "linux")]
    Password {
        share: String,
        /// A computer needs the password again after this time
        #[arg(long, default_value_t = 8)]
        hours: u64,
        /// No password any more
        #[arg(long)]
        remove: bool,
    },
    /// Stop sharing a folder. The files stay
    #[cfg(target_os = "linux")]
    Unshare { name: String },
    /// Let the other computers in, for as long as this runs
    #[cfg(target_os = "linux")]
    Serve,
    /// Make an invite for one more computer. It works one time. The computer can then use all
    /// drives that are not private, also later ones
    #[cfg(target_os = "linux")]
    Invite {
        /// Only these drives
        shares: Vec<String>,
        #[arg(long, default_value_t = 24)]
        hours: u64,
        /// The computer cannot change files
        #[arg(long)]
        read_only: bool,
    },
    /// Change what a computer can do with a share: `read`, `write` or `none`
    #[cfg(target_os = "linux")]
    Allow { device: String, share: String, access: String },
    /// Show old versions of files, and deleted files. The text is a part of the path
    Old {
        share: String,
        #[arg(default_value = "")]
        text: String,
    },
    /// Bring an old version back, next to the file that is there now
    Restore { share: String, id: String },
    /// Show the computers that have access to the shares of this one
    #[cfg(target_os = "linux")]
    Devices,
    /// Take the access of a computer away, now
    #[cfg(target_os = "linux")]
    Remove { device: String },
    /// Use an invite. Then this computer can open the drives of the other one
    Join {
        invite: String,
        /// The folder for all drives. It must be new or empty. The default is ~/share
        #[arg(long)]
        folder: Option<PathBuf>,
        /// The most space for local copies, in GB. The default is 10% of the disk, 50 GB at most
        #[arg(long)]
        space: Option<u64>,
        /// The drives, with commas. `all`: also later ones. `none`: select them later
        #[arg(long)]
        drives: Option<String>,
    },
    /// Show the drives that this computer can open
    Drives,
    /// Open one more drive on this computer
    Use {
        /// The name, or <computer>/<name>
        drive: String,
        /// A drive letter or a folder, if it must not be in the folder with all drives
        #[arg(long)]
        at: Option<PathBuf>,
        /// Your name for the drive. The default is its own name
        #[arg(long = "as")]
        name: Option<String>,
    },
    /// Move files or folders to another drive of the same server, at once. The data does not move
    Move {
        #[arg(required = true)]
        what: Vec<PathBuf>,
        /// A folder, or a new name
        to: PathBuf,
    },
    /// Show a file in one more place, also in another drive. It is stored one time, and a change in
    /// one place shows in all
    Also {
        #[arg(required = true)]
        what: Vec<PathBuf>,
        /// A folder, or a new name
        to: PathBuf,
    },
    /// Ask if files from outside are in the drives already, and where. It compares the contents, so
    /// other names and folders are no problem. Nothing goes to the server
    Have {
        #[arg(required = true)]
        what: Vec<PathBuf>,
        /// Only the paths of files that are in no drive now, one on each line
        #[arg(long)]
        new: bool,
    },
    /// Keep a folder only on this computer. It goes from the server to its trash, and the other computers do not have it any more
    Local { path: PathBuf },
    /// The way back: put a folder that is only on this computer on the server, also if the list of `ignore` names it
    Shared { path: PathBuf },
    /// Show what stays on this computer. On the computer that shares: change the list for all drives
    Ignore {
        /// Open the list in an editor (`EDITOR`)
        #[arg(long)]
        edit: bool,
        /// Git projects: `on` keeps them on the computer where they are, `off` puts new ones on the server
        #[arg(long, value_name = "on|off")]
        git: Option<String>,
    },
    /// Open a drive that has a password
    Unlock { drive: String },
    /// Close it again. It also closes after some hours, when you lock the screen, and when farfold stops
    Lock { drive: String },
    /// Show or change the folder that has all drives
    Folder { path: Option<PathBuf> },
    /// The skill that tells the AI agents of this computer how to work in the drives: `on` or `off`
    Skill { set: String },
    /// Move a drive to another letter or folder
    Drive { share: String, at: PathBuf },
    /// Always keep a folder or file on this computer, so that it opens without the server.
    /// Without a path: show what stays here
    Keep { path: Option<PathBuf> },
    /// Undo `keep`. The files stay on the server
    Unkeep { path: PathBuf },
    /// How much of the disk farfold may use for local copies of files. 0: no copies
    Space {
        /// In GB. Without it, farfold uses 10% of the disk, and not more than 50 GB
        gb: Option<u64>,
    },
    /// Only use direct connections. Without a direct way, the drives are then offline and not slow
    DirectOnly {
        #[arg(value_parser = ["on", "off"])]
        set: String,
    },
    /// Let a program load as many files as it wants, for example a backup. Without a name: show them
    Trust {
        program: Option<String>,
        /// The normal limit again
        #[arg(long)]
        remove: bool,
    },
    /// Close a drive on this computer. The files stay on the server
    Forget {
        share: String,
        /// Also when changes are not on the server yet
        #[arg(long)]
        force: bool,
    },
    /// Show the drives and the shares of this computer, and how they are
    Status,
    /// Open the page of farfold in the browser: settings, files and old versions
    Ui {
        /// Only print the address
        #[arg(long)]
        print: bool,
        /// Set a password for the page. With it, you can also sign in through a tunnel
        #[arg(long)]
        password: bool,
        /// Take the password away. All browsers are signed out
        #[arg(long, conflicts_with = "password")]
        no_password: bool,
        /// Let a browser open the page under this name too, for example the name of a tunnel
        #[arg(long, value_name = "NAME")]
        allow_name: Option<String>,
        /// Do not allow this name any more
        #[arg(long, value_name = "NAME")]
        remove_name: Option<String>,
    },
    /// Open all drives, for as long as this runs. The service does this
    Run {
        #[arg(long, hide = true)]
        service: bool,
    },
    /// Start farfold with the computer
    #[command(subcommand)]
    Service(Service),
    /// Open a share as a folder, or as a drive such as `F:` on Windows
    Mount { share: String, at: PathBuf },
    /// Show a folder of a share
    Ls {
        share: String,
        #[arg(default_value = "")]
        path: String,
    },
    /// Write a file of a share to the output
    Cat { share: String, path: String },
    /// Measure a share: the time of small requests, and the speed of a file
    Bench { share: String, path: Option<String> },
    /// For tests, and for mush: share one folder on a local port, with no login
    #[cfg(target_os = "linux")]
    #[command(hide = true)]
    ShareLocal {
        folder: PathBuf,
        #[arg(long, default_value = "127.0.0.1:7444")]
        listen: std::net::SocketAddr,
        /// Offer the port as a mush service. This needs the group `mush`
        #[arg(long, num_args = 0..=1, default_missing_value = transport::SERVICE)]
        mush: Option<String>,
        #[arg(long)]
        name: Option<String>,
    },
}

#[derive(Subcommand)]
enum Service {
    /// On Linux: root for shares, a normal user for drives. On Windows: an administrator
    Install {
        /// Linux, root: the user who can read the shared folders
        #[arg(long)]
        user: Option<String>,
    },
    /// The settings stay
    Uninstall,
}

/// True after Ctrl+C, or when the system stops the service.
fn stop_signal() -> Result<Arc<AtomicBool>> {
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    #[cfg(unix)]
    let mut term = {
        let _in = rt.enter();
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?
    };
    std::thread::spawn(move || {
        rt.block_on(async {
            #[cfg(unix)]
            tokio::select! {
                _ = term.recv() => {}
                _ = tokio::signal::ctrl_c() => {}
            }
            #[cfg(not(unix))]
            let _ = tokio::signal::ctrl_c().await;
        });
        flag.store(true, Ordering::Relaxed);
    });
    Ok(stop)
}

/// A path in a drive, as the person writes it.
fn below(at: &Path, k: &str) -> PathBuf {
    let at = if cfg!(windows) && at.as_os_str().len() == 2 { at.join("\\") } else { at.into() };
    k.split('/').filter(|p| !p.is_empty()).fold(at, |a, p| a.join(p))
}

/// The drive and the path in it.
fn in_drive(c: &state::Client, path: &Path) -> Result<(String, String)> {
    let path = std::path::absolute(path)?;
    let best = c.shares.keys().filter_map(|n| {
        let root = below(&c.at(n)?, "");
        let rest = path.strip_prefix(&root).ok()?;
        Some((root.as_os_str().len(), n.clone(), rest.components().map(|p| p.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/")))
    });
    let (_, n, k) = best.max().with_context(|| format!("{} is not in a farfold drive", path.display()))?;
    Ok((n, k))
}

/// `move` and `also`.
fn move_all(dir: &Dir, what: &[PathBuf], to: &Path, also: bool) -> Result<()> {
    let c = control::drives(dir)?.0;
    let folder = to.is_dir();
    if what.len() > 1 && !folder {
        bail!("{} is not a folder", to.display());
    }
    for w in what {
        std::fs::symlink_metadata(w).with_context(|| format!("cannot find {}", w.display()))?;
        let at = if folder { to.join(std::path::absolute(w)?.file_name().context("select a file or a folder, not a drive")?) } else { to.into() };
        let ((from, a), (there, b)) = (in_drive(&c, w)?, in_drive(&c, &at)?);
        if a.is_empty() || b.is_empty() {
            bail!("select a file or a folder, not a drive");
        }
        control::call(dir, "rename", &serde_json::json!({ "drive": from, "path": a, "to_drive": there, "to": b, "also": also })).with_context(|| w.display().to_string())?;
        println!("{} {} {}", w.display(), if also { "is also at" } else { "->" }, at.display());
    }
    Ok(())
}

/// A file only for this user, for the editor.
#[cfg(target_os = "linux")]
fn tempfile_for(text: &str) -> Result<PathBuf> {
    use std::os::unix::fs::OpenOptionsExt;
    let p = std::env::temp_dir().join(format!("farfold-ignore-{:016x}.txt", u64::from_le_bytes(crate::lock::random::<8>())));
    std::io::Write::write_all(&mut std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&p)?, text.as_bytes())?;
    Ok(p)
}

fn stay_or_go(dir: &Dir, path: &Path, back: bool) -> Result<()> {
    std::fs::symlink_metadata(path).with_context(|| format!("cannot find {}", path.display()))?;
    let (drive, p) = in_drive(&control::drives(dir)?.0, path)?;
    if p.is_empty() {
        bail!("select a file or a folder, not a drive");
    }
    let q = serde_json::json!({ "drive": drive, "path": p, "back": back });
    control::call(dir, "stay", &q)?;
    let mut told = Instant::now();
    loop {
        let s = control::call(dir, "stay-state", &q)?;
        if let Some(e) = s["error"].as_str() {
            bail!("{e}");
        }
        if let Some(n) = s["done"].as_str() {
            println!("{} is {} now: {n}", path.display(), if back { "on the server" } else { "only on this computer" });
            return Ok(());
        }
        if told.elapsed() > Duration::from_secs(5) {
            println!("{:.0} MB", s["bytes"].as_f64().unwrap_or(0.) / 1e6);
            told = Instant::now();
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// A git project that is only here has no other copy of what git did not push.
fn not_pushed(p: &Path) -> &'static str {
    let git = |a: &[&str]| std::process::Command::new("git").arg("-C").arg(p).args(a).output().ok().filter(|o| o.status.success()).map(|o| !o.stdout.is_empty());
    match (git(&["status", "--porcelain"]), git(&["log", "--branches", "--not", "--remotes", "-1", "--oneline"])) {
        (Some(false), Some(false)) => "",
        (_, Some(true)) => "   ! NOT PUSHED: git has work here that no other place has",
        (Some(true), _) => "   ! git has changes here without a commit",
        _ => "   ! cannot see if git pushed all of it",
    }
}

/// The computer that shares has the list. The others only show what stays there.
fn ignore_list(dir: &Dir, edit: bool, git: Option<String>) -> Result<()> {
    let c = control::drives(dir)?.0;
    #[cfg(target_os = "linux")]
    if c.shares.is_empty() || !dir.server()?.shares.is_empty() {
        let file = dir.path(IGNORE);
        let old = std::fs::read_to_string(&file).unwrap_or_else(|_| ignore::NORMAL.into());
        let mut new = old.clone();
        if let Some(g) = git {
            new = ignore::with_git(&old, match g.as_str() { "on" => true, "off" => false, _ => bail!("--git needs on or off") });
        }
        if edit {
            let part = tempfile_for(&new)?;
            let e = std::env::var_os("EDITOR").unwrap_or_else(|| "nano".into());
            let ok = std::process::Command::new(&e).arg(&part).status().with_context(|| format!("cannot start {}", e.display()))?.success();
            new = std::fs::read_to_string(&part)?;
            let _ = std::fs::remove_file(&part);
            if !ok {
                bail!("the editor stopped with an error. Nothing changed");
            }
        }
        if let [b, ..] = &ignore::Rules::new(&[&new]).1[..] {
            bail!("{b}. Nothing changed");
        }
        if new != old {
            dir.write_text(IGNORE, &new)?;
            println!("Changed. All computers have it in about a minute. It counts for new files and folders");
        } else {
            print!("{new}");
        }
        return Ok(());
    }
    if edit || git.is_some() {
        bail!("the list is on the computer that shares the folders. Do this there: sudo farfold ignore --edit. For one drive, make a file {} at its top", ignore::FILE);
    }
    let mut any = false;
    for (n, at) in c.shares.keys().filter_map(|n| Some((n, c.at(n)?))) {
        let s = control::call(dir, "stays", &serde_json::json!({ "drive": n })).unwrap_or_default();
        for p in s["stays"].as_array().into_iter().flatten().filter_map(|p| p.as_str()) {
            let p = below(&at, p);
            println!("{}{}", p.display(), if std::fs::symlink_metadata(&p).is_err() { "   ! you do not see it: another computer deleted or renamed the folder that has it. Make that folder again, and it is back" } else if p.join(".git").exists() { not_pushed(&p) } else { "" });
            any = true;
        }
    }
    if !any {
        println!("Nothing is only on this computer");
    }
    Ok(())
}

fn main() {
    // macOS gives a program 256 open files, and Linux 1024. Programs can have more open in the drives.
    #[cfg(unix)]
    {
        use rustix::process::{Resource, getrlimit, setrlimit};
        let mut l = getrlimit(Resource::Nofile);
        let most = l.maximum.unwrap_or(65536).min(65536);
        // macOS does not take more than 10240, whatever it says.
        for n in [most, most.min(10240)] {
            l.current = Some(n);
            if setrlimit(Resource::Nofile, l).is_ok() {
                break;
            }
        }
    }
    // `farfold status | head`: the reader is gone, and that is no error.
    let other = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |p| {
        if p.payload().downcast_ref::<String>().is_some_and(|t| t.starts_with("failed printing to stdout")) {
            std::process::exit(0);
        }
        other(p)
    }));
    if let Err(e) = run() {
        eprintln!("Error: {e:#}");
        std::process::exit(1);
    }
}

/// The way to a share, and the lock that keeps other programs from the key.
struct Way {
    to: Arc<dyn Connect>,
    link: Option<Arc<net::Link>>,
    _one: Option<std::fs::File>,
}

fn way(dir: &Dir, share: &str) -> Result<Way> {
    // `tcp:` and `mush:` are for tests, and for mush.
    if share.contains(':') {
        return Ok(Way { to: Arc::new(share.parse::<Address>()?), link: None, _one: None });
    }
    let remote = dir.client()?.shares.remove(share).with_context(|| {
        format!("this computer does not know the share {share:?}. `farfold drives` shows the names")
    })?;
    let one = dir.only_one("client").context("the drive is open. Use it, or stop the service first")?;
    let link = Arc::new(net::Link::new(net::Node::new(&net::Net::Internet, dir.client_key()?)?, remote));
    Ok(Way { to: link.clone(), link: Some(link), _one: Some(one) })
}

#[cfg(target_os = "linux")]
fn open_share(dir: &Dir, name: &str) -> Result<server::Share> {
    let f = dir.server()?.shares.remove(name).with_context(|| format!("no share has the name {name:?}"))?;
    server::Share::new(&f.folder, Some(name.into())).and_then(|s| s.on_disk(f.disk.clone()))
}

/// The old versions of a share of this computer, or of a drive that it has from another one.
fn old(dir: &Dir, name: &str) -> Result<Vec<proto::Old>> {
    #[cfg(target_os = "linux")]
    if dir.server()?.shares.contains_key(name) {
        return Ok(open_share(dir, name)?.old()?);
    }
    let mut all: Vec<proto::Old> = serde_json::from_value(control::call(dir, "old", &serde_json::json!({ "drive": name, "path": "" }))?["old"].clone())?;
    // The newest at the end, as on the server.
    all.reverse();
    Ok(all)
}
fn restore(dir: &Dir, name: &str, id: &str) -> Result<String> {
    #[cfg(target_os = "linux")]
    if dir.server()?.shares.contains_key(name) {
        return Ok(open_share(dir, name)?.restore(id)?.escape_debug().to_string());
    }
    let path = control::call(dir, "restore", &serde_json::json!({ "drive": name, "id": id }))?["path"].as_str().unwrap_or_default().to_string();
    let c = control::drives(dir)?.0;
    Ok(c.at(name).map_or(path.clone(), |at| below(&at, &path).display().to_string()))
}

fn vfs(w: &Way) -> Result<(Arc<vfs::Vfs>, String)> {
    let (remote, name) = client::Remote::connect(w.to.clone())?;
    Ok((vfs::Vfs::start(remote, None), name))
}

fn run() -> Result<()> {
    let args = Args::parse();
    match &args.command {
        Command::Service(Service::Install { user }) => return service::install(user.clone()),
        Command::Service(Service::Uninstall) => return service::uninstall(),
        #[cfg(windows)]
        Command::Run { service: true } => return service::dispatch(),
        _ => {}
    }
    // After the next line, root can be another user.
    let root = state::is_root();
    let dir = Dir::new(args.dir)?;
    match args.command {
        #[cfg(target_os = "linux")]
        Command::Share { folder, name, keep_days, private, public } => {
            let (folder, name, keep_days, private) = act::share(&dir, &folder, name, keep_days, if private { Some(true) } else if public { Some(false) } else { None })?;
            println!("{} is shared as {name}. Old versions and deleted files stay {keep_days} days.", folder.display());
            if private {
                println!("It is private. Only for computers that you name: farfold allow <computer> {name} write");
            } else {
                println!("All computers that can use all drives see it now. For one more computer: farfold invite");
            }
            Ok(())
        }
        #[cfg(target_os = "linux")]
        Command::Password { share, hours, remove } => {
            if !(1..=24 * 30).contains(&hours) {
                bail!("the time can be 1 hour to 720 hours");
            }
            if !dir.server()?.shares.contains_key(&share) {
                bail!("no share has the name {share:?}");
            }
            let lock = if remove {
                None
            } else {
                let p = secret(&format!("New password for {share}:"))?;
                let lock = lock::Lock::new(&p, hours * 60)?;
                if *p != *secret("The same again:")? {
                    bail!("the two passwords are different");
                }
                Some(lock)
            };
            act::set_lock(&dir, &share, lock)?;
            println!("{}", if remove { "The drive has no password any more" } else { "All computers need this password now, also those that have the drive open" });
            Ok(())
        }
        Command::Move { what, to } => move_all(&dir, &what, &to, false),
        Command::Also { what, to } => move_all(&dir, &what, &to, true),
        Command::Have { what, new } => have::run(&dir, &what, new),
        Command::Local { path } => stay_or_go(&dir, &path, false),
        Command::Shared { path } => stay_or_go(&dir, &path, true),
        Command::Ignore { edit, git } => ignore_list(&dir, edit, git),
        Command::Unlock { drive } => {
            let p = secret(&format!("Password for {drive}:"))?;
            control::call(&dir, "unlock", &serde_json::json!({ "drive": drive, "password": *p }))?;
            println!("{drive} is open");
            Ok(())
        }
        Command::Lock { drive } => {
            control::call(&dir, "lock", &serde_json::json!({ "drive": drive }))?;
            println!("{drive} is locked");
            Ok(())
        }
        #[cfg(target_os = "linux")]
        Command::Unshare { name } => {
            act::unshare(&dir, &name)?;
            println!("{name} is not shared any more. The files did not change");
            Ok(())
        }
        #[cfg(target_os = "linux")]
        Command::Serve => {
            let stop = stop_signal()?;
            let s = net::start(&net::Net::Internet, dir.clone())?;
            log!("farfold serves its shares as {}", s.id.fmt_short());
            let _ = ignore::LIST.set(dir.path(IGNORE));
            let _door = control::start_server(&dir, Box::new(s.own())).map_err(|e| log!("no page for the shares: {e:#}")).ok();
            let mut told = None;
            while !stop.load(Ordering::Relaxed) {
                let mut here = s.here();
                here.sort();
                if told.as_ref() != Some(&here) {
                    dir.write(SERVER_STATUS, &here)?;
                    told = Some(here);
                }
                std::thread::sleep(Duration::from_millis(500));
            }
            Ok(())
        }
        #[cfg(target_os = "linux")]
        Command::Invite { shares, hours, read_only } => {
            let text = act::invite(&dir, &shares, hours, if read_only { state::Access::Read } else { state::Access::Write })?;
            println!("On the other computer, in the next {hours} hour(s):\n\n  farfold join {text}\n");
            println!("It works for one computer. Keep it secret until then");
            Ok(())
        }
        #[cfg(target_os = "linux")]
        Command::Devices => {
            let s = dir.server()?;
            for d in &s.devices {
                let word = |a: &Option<state::Access>| match a {
                    Some(state::Access::Write) => "write",
                    Some(state::Access::Read) => "read",
                    None => "none",
                };
                let mut shares: Vec<_> = d.all.iter().map(|a| format!("all drives ({})", word(&Some(*a)))).collect();
                shares.extend(d.shares.iter().map(|(n, a)| format!("{n} ({})", word(a))));
                println!("{:<20} {}  {}", d.name, d.key.fmt_short(), shares.join(", "));
            }
            let open = s.invites.iter().filter(|i| i.expires > state::now()).count();
            println!("{} computer(s), {open} open invite(s)", s.devices.len());
            Ok(())
        }
        #[cfg(target_os = "linux")]
        Command::Remove { device } => {
            act::remove_device(&dir, &device)?;
            println!("{device} has no access any more. Files that it copied stay there");
            Ok(())
        }
        #[cfg(target_os = "linux")]
        Command::Allow { device, share, access } => {
            let access = match access.as_str() {
                "read" => Some(state::Access::Read),
                "write" => Some(state::Access::Write),
                "none" => None,
                a => bail!("{a:?} is not `read`, `write` or `none`"),
            };
            act::allow(&dir, &device, Some(&share), access)?;
            println!("done");
            Ok(())
        }
        Command::Old { share, text } => {
            let all = old(&dir, &share)?;
            for o in all.iter().filter(|o| o.path.contains(&text)) {
                println!("{:<20} {} UTC  {:<10} {:>12}  {}  (by {})", o.id, state::day(o.time), o.why, o.size, o.path.escape_debug(), o.by);
            }
            Ok(())
        }
        Command::Restore { share, id } => {
            println!("It is at {}", restore(&dir, &share, &id)?);
            Ok(())
        }
        Command::Join { invite, folder, space, drives } => join(&dir, &invite, folder, space, drives),
        Command::Drives => {
            let c = dir.client()?;
            let all = agent::servers(&net::Net::Internet, &dir)?;
            for (id, s) in &all {
                let auto = c.servers.get(id).is_some_and(|s| s.all);
                println!("{}{}", if s.name.is_empty() { id.fmt_short().to_string() } else { s.name.clone() }, if auto { "  (new drives come by themselves)" } else { "" });
                let Some(drives) = &s.drives else {
                    println!("  it does not answer");
                    continue;
                };
                for d in drives {
                    let here = c.shares.iter().find(|(_, r)| r.server == *id && r.share == d.name).and_then(|(n, _)| c.at(n));
                    let more = [if d.write { "" } else { "  (read only)" }, if d.locked { "  (password)" } else { "" }].concat();
                    println!("  [{}] {:<16} {}{more}", if here.is_some() { "x" } else { " " }, d.name, here.map(|a| a.display().to_string()).unwrap_or_default());
                }
                if drives.is_empty() {
                    println!("  no drives for this computer");
                }
            }
            if all.is_empty() {
                println!("This computer has no invite yet: farfold join <invite>");
            } else {
                println!("\nTo open one more: farfold use <drive>");
            }
            Ok(())
        }
        Command::Use { drive, at, name } => {
            let (computer, at) = act::open(&dir, &drive, at.map(place).transpose()?, name)?;
            println!("{drive} of {computer} is at {}", at.display());
            say_if_stopped(&dir);
            Ok(())
        }
        Command::Skill { set } => {
            let off = match &*set {
                "on" => false,
                "off" => true,
                _ => bail!("farfold skill on, or farfold skill off"),
            };
            dir.change_client(|c| {
                c.no_skill = off;
                Ok(())
            })?;
            println!("{}", if off { "AI agents get no skill from farfold now" } else { "The AI agents on this computer get the skill in a moment" });
            say_if_stopped(&dir);
            Ok(())
        }
        Command::Folder { path: None } => {
            println!("{}", dir.client()?.parent.context("no folder yet. Give one: farfold folder <path>")?.display());
            Ok(())
        }
        Command::Folder { path: Some(path) } => {
            let path = act::new_parent(place(path)?)?;
            dir.change_client(|c| {
                c.parent = Some(path.clone());
                Ok(())
            })?;
            println!("The drives are now in {}. Programs with open files must open them again", path.display());
            Ok(())
        }
        Command::Drive { share, at } => {
            let at = place(at)?;
            dir.change_client(|c| {
                if let Some(n) = c.shares.keys().find(|n| **n != share && c.at(n).as_ref() == Some(&at)) {
                    bail!("{n} is at {} already", at.display());
                }
                c.shares.get_mut(&share).with_context(|| format!("no share has the name {share:?}"))?.at = Some(at.clone());
                Ok(())
            })?;
            println!("{share} is at {}", at.display());
            Ok(())
        }
        Command::Keep { path: None } => {
            let c = dir.client()?;
            for (n, r) in &c.shares {
                for k in &r.keep {
                    println!("{}", c.at(n).map_or_else(|| n.clone().into(), |a| below(&a, k)).display());
                }
            }
            Ok(())
        }
        Command::Keep { path: Some(path) } => {
            // It must exist, and it gets the spelling of the drive.
            std::fs::metadata(&path).with_context(|| format!("cannot find {}", path.display()))?;
            let (share, k) = in_drive(&dir.client()?, &path)?;
            act::keep(&dir, &share, &k)?;
            println!("{} stays on this computer. `farfold status` shows how far it is", path.display());
            Ok(())
        }
        Command::Unkeep { path } => {
            let (share, k) = in_drive(&dir.client()?, &path)?;
            act::unkeep(&dir, &share, &k)?;
            println!("farfold can remove {} from this computer when it needs the space", path.display());
            Ok(())
        }
        Command::Space { gb } => {
            dir.change_client(|c| {
                c.copies_gb = gb;
                Ok(())
            })?;
            match gb {
                Some(n) => println!("Local copies may use {n} GB"),
                None => println!("Local copies may use the normal space: 10% of the disk, and not more than 50 GB"),
            }
            Ok(())
        }
        Command::DirectOnly { set } => {
            let on = set == "on";
            dir.change_client(|c| {
                c.direct_only = on;
                Ok(())
            })?;
            println!("{}", if on { "Files now only go directly between the computers" } else { "Files go through a relay if there is no direct way" });
            Ok(())
        }
        Command::Trust { program, remove } => {
            if let Some(p) = program.map(|p| p.to_lowercase()) {
                dir.change_client(|c| {
                    if remove { c.allowed.remove(&p) } else { c.allowed.insert(p) };
                    Ok(())
                })?;
            }
            let all: Vec<_> = dir.client()?.allowed.into_iter().collect();
            println!("Programs without a limit: {}", if all.is_empty() { "none".into() } else { all.join(", ") });
            Ok(())
        }
        Command::Forget { share, force } => {
            act::forget(&dir, &share, force)?;
            println!("{share} is gone from this computer. To get it back: farfold use {share}");
            Ok(())
        }
        Command::Status => status(&dir),
        Command::Ui { password, no_password, allow_name, remove_name, .. } if password || no_password || allow_name.is_some() || remove_name.is_some() => {
            if password {
                let p = secret("New password for the page:")?;
                if std::io::IsTerminal::is_terminal(&std::io::stdin()) && *secret("The same again:")? != *p {
                    bail!("the two passwords are not the same");
                }
                control::set_password(&dir, Some(&p))?;
                println!("The page has a password now. All browsers must sign in again");
            }
            if no_password {
                control::set_password(&dir, None)?;
                println!("The page has no password any more");
            }
            for (n, add) in [(allow_name, true), (remove_name, false)] {
                if let Some(n) = n {
                    let all = control::change_name(&dir, &n, add)?;
                    println!("Allowed names: localhost{}", all.iter().map(|n| format!(", {n}")).collect::<String>());
                }
            }
            Ok(())
        }
        Command::Ui { print, .. } => {
            let url = control::address(&dir)?;
            if print {
                println!("{url}\nIt works one time, in the next minute");
                return Ok(());
            }
            // The browser is not for root. And a server often has no screen.
            if root {
                let port = url.split(['/', ':']).nth(4).unwrap_or("7448");
                println!("{url}\nOpen it in a browser on this computer. It works one time, in the next minute");
                println!("From another computer, start this there first: ssh -L {port}:127.0.0.1:{port} {}", state::computer_name());
                return Ok(());
            }
            let r = if cfg!(windows) {
                std::process::Command::new("rundll32").args(["url.dll,FileProtocolHandler", &url]).status()
            } else {
                std::process::Command::new(if cfg!(target_os = "macos") { "open" } else { "xdg-open" }).arg(&url).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status()
            };
            if !r.is_ok_and(|s| s.success()) {
                println!("No browser opened. The address works one time, in the next minute:\n{url}");
            }
            Ok(())
        }
        Command::Run { .. } => agent::run(&net::Net::Internet, &dir, &*stop_signal()?),
        Command::Service(_) => unreachable!("it is handled above"),
        #[cfg(target_os = "linux")]
        Command::ShareLocal { folder, listen, mush, name } => {
            let share = server::Share::new(&folder, name)?;
            let l = server::listen(listen)?;
            println!("{} is shared, read-only, on {}", folder.display(), l.local_addr()?);
            if let Some(service) = mush {
                transport::offer(service, l.local_addr()?.port());
            }
            server::run(share.into(), l)
        }
        Command::Mount { share, at } => {
            let stop = stop_signal()?;
            let w = way(&dir, &share)?;
            let (vfs, name) = vfs(&w)?;
            #[cfg(target_os = "linux")]
            let m = mount_linux::mount(vfs, &name, &place(at.clone())?, false)?;
            #[cfg(target_os = "macos")]
            let m = mount_mac::mount(vfs, &name, &place(at.clone())?, false)?;
            #[cfg(windows)]
            let m = mount_cloud::mount(vfs, &name, &place(at.clone())?, false)?;
            println!("{name} is at {}. Press Ctrl+C to close it", at.display());
            while m.alive() && !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(200));
            }
            Ok(())
        }
        Command::Ls { share, path } => {
            let w = way(&dir, &share)?;
            let mut out = std::io::stdout().lock();
            for e in vfs(&w)?.0.list(&path)?.iter() {
                let end = if e.attr.kind == proto::Kind::Dir { "/" } else { "" };
                writeln!(out, "{:>14}  {}{end}", e.attr.size, e.name.escape_debug())?;
            }
            Ok(())
        }
        Command::Cat { share, path } => {
            let w = way(&dir, &share)?;
            let vfs = vfs(&w)?.0;
            let h = vfs.open(&path)?;
            let mut out = std::io::stdout().lock();
            copy(&vfs, &h, |d| out.write_all(d))?;
            Ok(())
        }
        Command::Bench { share, path } => bench(&way(&dir, &share)?, path),
    }
}

/// `f` and `F:\\` are the drive `F:`. A folder gets its full path.
fn place(at: PathBuf) -> Result<PathBuf> {
    // Also when the shell did not do it.
    if let Ok(rest) = at.strip_prefix("~") {
        let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).filter(|h| !h.is_empty()).context("no home folder. Give the whole path")?;
        return Ok(PathBuf::from(home).join(rest));
    }
    if cfg!(windows) {
        let t = at.to_string_lossy();
        let l = t.trim_end_matches('\\').trim_end_matches(':');
        if l.len() == 1 && l.as_bytes()[0].is_ascii_alphabetic() {
            return Ok(format!("{}:", l.to_uppercase()).into());
        }
    }
    Ok(std::path::absolute(at)?)
}

/// Asks the person. No terminal: the answer is empty.
fn ask(question: &str) -> Result<String> {
    use std::io::IsTerminal;
    if !std::io::stdin().is_terminal() {
        return Ok(String::new());
    }
    print!("{question} ");
    std::io::stdout().flush()?;
    let mut s = String::new();
    std::io::stdin().read_line(&mut s)?;
    Ok(s.trim().into())
}

/// Reads a password. It does not show on the screen.
fn secret(question: &str) -> Result<zeroize::Zeroizing<String>> {
    use std::io::IsTerminal;
    if std::io::stdin().is_terminal() {
        return Ok(rpassword::prompt_password(format!("{question} "))?.into());
    }
    let mut s = zeroize::Zeroizing::new(String::new());
    std::io::stdin().read_line(&mut s)?;
    Ok(s.trim_end_matches(['\r', '\n']).to_string().into())
}

/// Numbers or names, with commas or spaces. `None`: one of them is wrong.
fn picked(text: &str, all: &[proto::Offer]) -> Option<Vec<String>> {
    let one = |t: &str| all.iter().find(|d| d.name == t).or_else(|| all.get(t.parse::<usize>().ok()?.checked_sub(1)?)).map(|d| d.name.clone());
    text.split([',', ' ']).filter(|t| !t.is_empty()).map(one).collect()
}

fn join(dir: &Dir, invite: &str, folder: Option<PathBuf>, space: Option<u64>, drives: Option<String>) -> Result<()> {
    let net = net::Net::Internet;
    // All problems that can show now, before the invite is used up.
    Ticket::parse(invite)?;
    let old = dir.client()?;
    let first = old.parent.is_none();
    let parent = match (folder, old.parent) {
        (Some(f), old) => {
            let f = place(f)?;
            if old.as_ref() == Some(&f) { f } else { act::new_parent(f)? }
        }
        (None, Some(f)) => f,
        (None, None) => loop {
            let normal = place(PathBuf::from("~").join("share"))?;
            let t = ask(&format!("The folder for all drives [{}]:", normal.display()))?;
            match act::new_parent(if t.is_empty() { normal } else { place(t.clone().into())? }) {
                Ok(f) => break f,
                Err(e) if t.is_empty() => return Err(e.context("give another folder with --folder")),
                Err(e) => println!("{e:#}"),
            }
        },
    };
    let space = match space {
        Some(n) => Some(n),
        None if first => loop {
            let t = ask("The most space for local copies of files, in GB [10% of the disk, 50 at most]:")?;
            if t.is_empty() {
                break None;
            }
            match t.parse() {
                Ok(n) => break Some(n),
                Err(_) => println!("{t:?} is not a number"),
            }
        },
        None => old.copies_gb,
    };
    let id = agent::add_server(&net, dir, invite)?;
    dir.change_client(|c| {
        c.parent = Some(parent.clone());
        c.copies_gb = space;
        Ok(())
    })?;
    let s = agent::servers(&net, dir)?.remove(&id).context("the computer is known now, but it did not say which drives it has. See `farfold drives`")?;
    let all = s.drives.context("the computer is known now, but it did not say which drives it has. See `farfold drives`")?;
    println!("This computer now knows {}.", s.name);
    let mut text = drives;
    if text.is_none() && !all.is_empty() {
        for (i, d) in all.iter().enumerate() {
            println!("  {}  {}{}{}", i + 1, d.name, if d.write { "" } else { "  (read only)" }, if d.locked { "  (password)" } else { "" });
        }
        text = Some(ask("Which drives do you want here? Numbers with commas, or Enter for all, also later ones:")?);
    }
    let (auto, names) = loop {
        match text.as_deref().unwrap_or("") {
            "" | "all" => break (true, all.iter().map(|d| d.name.clone()).collect()),
            "none" => break (false, vec![]),
            t => match picked(t, &all) {
                Some(l) => break (false, l),
                None => {
                    println!("{t:?} has a drive that is not in the list");
                    let t = ask("Which drives?")?;
                    if t.is_empty() {
                        bail!("no drives are selected. The computer is known now: use `farfold drives` and `farfold use`");
                    }
                    text = Some(t);
                }
            },
        }
    };
    let c = dir.change_client(|c| {
        let source = c.servers.entry(id).or_default();
        source.all = auto;
        source.not.retain(|n| !names.contains(n));
        source.name = s.name.clone();
        for n in &names {
            agent::take(c, id, &s.name, n, None);
        }
        Ok(c.clone())
    })?;
    for (n, _) in c.shares.iter().filter(|(_, r)| r.server == id) {
        println!("{n} is at {}", c.at(n).unwrap_or_default().display());
    }
    say_if_stopped(dir);
    Ok(())
}

fn say_if_stopped(dir: &Dir) {
    if dir.only_one("client").is_ok() {
        println!("The drives open when farfold runs: farfold service install");
    }
}

const SLOW: &str = "SLOW: files go through a relay on the internet. farfold looks for a direct way";

fn status(dir: &Dir) -> Result<()> {
    use net::Now;
    let running = |what| dir.only_one(what).is_err();
    let (c, now) = control::drives(dir)?;
    if !c.shares.is_empty() {
        let runs = running("client");
        println!("Drives{}", if runs { "" } else { "  (farfold does not run: farfold service install)" });
        let mut s = if runs { now } else { Default::default() };
        for n in c.shares.keys() {
            let at = c.at(n).map(|a| a.display().to_string()).unwrap_or_default();
            let mut notes = vec![];
            let how = match s.drives.remove(n) {
                None => "not open".into(),
                Some(d) => {
                    notes = d.notes;
                    if let Some(k) = d.keeping {
                        let gb = |n: u64| n as f64 / (1u64 << 30) as f64;
                        notes.push(match (k.problem, k.done) {
                            (Some(p), _) => format!("kept folders: {p}"),
                            (None, true) => format!("kept folders: all {} files are here, {:.2} GB", k.files, gb(k.bytes)),
                            (None, false) => format!("kept folders: {:.2} of {:.2} GB are here", gb(k.here), gb(k.bytes)),
                        });
                    }
                    for h in d.held {
                        let (p, how) = (h.program, if h.stopped { "too many files of this drive, so it gets no more for up to an hour" } else { "many files of this drive, so it gets them slowly" });
                        notes.push(format!("{p} loads {how}. For no limit: farfold trust {p}"));
                    }
                    if d.waiting > 0 && d.locked == Some(true) {
                        notes.push(format!("{} changes wait until you unlock the drive", d.waiting));
                    }
                    let how = match d.now {
                        Now::Connected { path, relay } => {
                            if relay {
                                notes.push(SLOW.into());
                            }
                            format!("connected, {path}")
                        }
                        Now::Offline { error } => format!("offline: {error}"),
                        Now::Refused => "no access. Ask the owner of the server".into(),
                    };
                    let read = format!("{how}; {:.1} MB read", d.received as f64 / 1e6);
                    match d.locked {
                        Some(true) => format!("LOCKED. To open it: farfold unlock {n}"),
                        Some(false) => format!("unlocked, {read}"),
                        None => d.problem.map_or(read, |p| format!("NO DRIVE: {p}")),
                    }
                }
            };
            println!("  {n:<12} {at:<4} {how}");
            for t in notes {
                println!("      ! {t}");
            }
        }
        for n in &s.notices {
            println!("  ! {}", n.text);
        }
        if s.copies.1 > 0 {
            println!("Local copies: {:.2} GB of at most {:.0} GB", s.copies.0 as f64 / (1u64 << 30) as f64, s.copies.1 as f64 / (1u64 << 30) as f64);
            if s.tight {
                println!("      ! The disk of this computer is nearly full. farfold keeps at most 1 GB of copies here");
            }
        }
    }
    // Only Linux has shares.
    if cfg!(windows) {
        return Ok(());
    }
    let s = dir.server()?;
    if !s.shares.is_empty() {
        let runs = running("server");
        println!("Shares{}", if runs { "" } else { "  (farfold does not run)" });
        for (n, f) in &s.shares {
            println!("  {n:<12} {}{}{}", f.folder.display(), if f.private { "  (private)" } else { "" }, if f.lock.is_some() { "  (password)" } else { "" });
        }
        for n in if runs { dir.read::<Vec<proto::Notice>>(notice::FILE)? } else { vec![] } {
            println!("  ! {}", n.text);
        }
        let here: Vec<iroh::EndpointId> = if runs { dir.read(SERVER_STATUS)? } else { vec![] };
        println!("Computers");
        for d in &s.devices {
            println!("  {:<20} {}", d.name, if here.contains(&d.key) { "connected" } else { "not connected" });
        }
    }
    if c.shares.is_empty() && s.shares.is_empty() {
        println!("Nothing here yet. Use `farfold share` or `farfold join`");
        #[cfg(target_os = "linux")]
        if !state::is_root() && std::path::Path::new("/var/lib/farfold").exists() {
            println!("The shares of this computer belong to the service. Use sudo to see them");
        }
    }
    Ok(())
}

fn copy(vfs: &vfs::Vfs, h: &vfs::Handle, mut to: impl FnMut(&[u8]) -> std::io::Result<()>) -> Result<u64> {
    let mut at = 0;
    loop {
        let d = vfs.read(h, at, 1 << 20)?;
        if d.is_empty() {
            return Ok(at);
        }
        at += d.len() as u64;
        to(&d)?;
    }
}

fn bench(w: &Way, path: Option<String>) -> Result<()> {
    let (remote, _) = client::Remote::connect(w.to.clone())?;
    let mut t: Vec<f64> = (0..200)
        .map(|_| {
            let s = Instant::now();
            remote.find("").map(|_| s.elapsed().as_secs_f64() * 1000.0)
        })
        .collect::<Result<_, _>>()?;
    t.sort_by(f64::total_cmp);
    println!("one small request: {:.2} ms median, {:.2} ms slowest of 200", t[100], t[199]);
    if let Some(path) = path {
        let vfs = vfs(w)?.0;
        let h = vfs.open(&path)?;
        let s = Instant::now();
        let n = copy(&vfs, &h, |_| Ok(()))? as f64 / 1e6;
        let s = s.elapsed().as_secs_f64();
        println!("{path}: {n:.0} MB in {s:.2} s, {:.0} MB/s", n / s);
    }
    if let Some(l) = &w.link {
        println!("{:?}", l.now());
    }
    Ok(())
}
