//! The service of a computer that uses shares: it opens the drives and keeps them there.
#[cfg(target_os = "linux")]
use crate::mount_linux::{Mounted, forget, mount, protect};
#[cfg(target_os = "macos")]
use crate::mount_mac::{Mounted, forget, mount, protect};
#[cfg(windows)]
use crate::mount_cloud::{Mounted, forget, mount, protect};
use crate::client::Remote;
use std::collections::BTreeSet;
use crate::net::{Link, Net, Node, Now};
use crate::proto::{Notice, Offer};
use crate::state::{self, Client, Dir, Ticket, now};
use crate::control;
use crate::guide;
use crate::keys::Keys;
use crate::local::Local;
use crate::lock;
use crate::store::Store;
use crate::vfs::Vfs;
use anyhow::{Context, Result};
use iroh::EndpointId;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const STATUS: &str = "client-status.json";
const LOOK: Duration = Duration::from_millis(500);

/// What `farfold status` shows.
#[derive(Default, Serialize, Deserialize)]
pub struct Status {
    pub drives: BTreeMap<String, DriveStatus>,
    #[serde(default)]
    pub servers: BTreeMap<EndpointId, ServerStatus>,
    /// Bytes of local copies, and the most.
    #[serde(default)]
    pub copies: (u64, u64),
    /// The disk is nearly full.
    #[serde(default)]
    pub tight: bool,
    /// Problems of the servers that a person must know about.
    #[serde(default)]
    pub notices: Vec<Notice>,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct ServerStatus {
    pub name: String,
    pub now: Now,
    /// None: this computer did not get the list yet.
    pub drives: Option<Vec<Offer>>,
}
#[derive(Serialize, Deserialize)]
pub struct DriveStatus {
    pub now: Now,
    /// Why there is no drive, if so.
    pub problem: Option<String>,
    /// Files on two computers, and files that did not get to the server.
    #[serde(default)]
    pub notes: Vec<String>,
    /// True: a password is necessary. False: a drive with a password that is open now.
    #[serde(default)]
    pub locked: Option<bool>,
    /// How far the folders are that must always be here.
    #[serde(default)]
    pub keeping: Option<crate::sync::Keeping>,
    /// How many changes are only on this computer.
    #[serde(default)]
    pub waiting: usize,
    /// Programs that load too much, and get less or nothing now.
    #[serde(default)]
    pub held: Vec<crate::guard::Held>,
    /// Bytes since the drive opened.
    pub received: u64,
}

struct Drive {
    /// `at` is always there.
    want: state::Remote,
    /// It is in the folder with all drives.
    own: bool,
    // The drive closes before its connection.
    mounted: Option<Mounted>,
    vfs: Option<Arc<Vfs>>,
    link: Arc<Link>,
    problem: Option<String>,
    next_try: Instant,
}

impl Drop for Drive {
    fn drop(&mut self) {
        // First the drive, so that no program can start something new.
        self.mounted = None;
        if let Some(v) = &self.vfs {
            v.wait_saved(Duration::from_secs(10));
        }
    }
}

impl Drive {
    fn open(&mut self, name: &str, here: Option<&std::path::Path>, local: impl FnOnce(&state::Remote) -> Option<Arc<Local>>) {
        if self.mounted.as_ref().is_some_and(|m| m.alive()) || Instant::now() < self.next_try {
            return;
        }
        self.mounted = None;
        let at = self.want.at.as_ref().expect("only drives with a place are here");
        let vfs = Vfs::start(Remote::new(self.link.clone()), local(&self.want));
        // Files that stay here are not encrypted. So a drive with a password has none.
        if let Some(d) = here.filter(|_| !self.want.locked)
            && let Err(e) = vfs.stay_here(d)
        {
            log!("{name}: no files that are only here: {e}");
        }
        match mount(vfs.clone(), name, at, true) {
            Ok(m) => {
                log!("{name} is at {}", at.display());
                self.mounted = Some(m);
                self.vfs = Some(vfs);
                self.problem = None;
            }
            Err(e) => {
                log!("{name}: {e:#}");
                self.problem = Some(format!("{e:#}"));
            }
        }
        self.next_try = Instant::now() + Duration::from_secs(10);
    }
}

/// Runs until `stop` is true.
pub fn run(net: &Net, dir: &Dir, stop: &AtomicBool) -> Result<()> {
    let _one = dir.only_one("client")?;
    let node = Node::new(net, dir.client_key()?)?;
    let mut drives: BTreeMap<String, Drive> = BTreeMap::new();
    let gb = |n: Option<u64>| n.map(|n| n << 30);
    // The drives work without it too.
    let store = Store::open(&dir.copies(), None).map_err(|e| log!("no local copies: {e:#}")).ok();
    let busy = Arc::new(AtomicBool::new(false));
    let keys = Keys::new(dir.clone(), node.clone());
    let _control = control::start(dir, keys.clone()).map_err(|e| log!("commands cannot reach the service: {e:#}")).ok();
    #[cfg(unix)]
    {
        let k = Arc::downgrade(&keys);
        crate::keys::watch_screen(move || Some(k.upgrade()?.any()));
    }
    // Drives that cannot open now, and why.
    let mut closed: BTreeMap<String, DriveStatus> = BTreeMap::new();
    let mut protected: BTreeMap<String, PathBuf> = BTreeMap::new();
    let mut watchers: BTreeMap<EndpointId, Watcher> = BTreeMap::new();
    let mut told = Instant::now() - Duration::from_secs(60);
    // The folder that has our file for AI agents.
    let mut guided: Option<PathBuf> = None;
    // The problems that were on the screen already.
    let mut shown: BTreeSet<String> = BTreeSet::new();
    // Not for a second farfold with other settings: the agents would get its folder. Not in tests.
    let normal = !cfg!(test) && Dir::new(None).is_ok_and(|d| d.path("") == dir.path(""));
    let mut skilled: Option<(Instant, Option<PathBuf>)> = None;
    while !stop.load(Ordering::Relaxed) {
        match dir.client() {
            Ok(c) => {
                node.set_direct(c.direct_only);
                join(&node, dir, &c, &busy);
                if let Some(s) = &store {
                    s.set_most(gb(c.copies_gb));
                }
                watchers.retain(|id, _| c.servers.contains_key(id) || c.shares.values().any(|r| r.server == *id));
                for id in c.servers.keys().copied().chain(c.shares.values().map(|r| r.server)) {
                    watchers.entry(id).or_insert_with(|| Watcher::new(&node, id));
                }
                if let Err(e) = news(dir, &c, &watchers) {
                    log!("{e:#}");
                }
                let want: BTreeMap<_, _> = c.shares.iter().filter_map(|(n, r)| Some((n.clone(), state::Remote { at: Some(c.at(n)?), ..r.clone() }))).collect();
                let old: Vec<_> = drives.iter().filter(|(n, d)| want.get(*n).is_none_or(|w| (&w.server, &w.share, &w.at) != (&d.want.server, &d.want.share, &d.want.at))).map(|(n, _)| n.clone()).collect();
                for n in old {
                    let at = drives.remove(&n).and_then(|d| Some((d.want.at.clone()?, d.own)));
                    if let Some((at, own)) = at {
                        forget(&n, &at, own);
                    }
                }
                keys.tidy(&c);
                closed.clear();
                for (name, r) in want {
                    let seal = if r.locked { keys.seal(&name) } else { r.seal.as_deref().and_then(lock::bytes) };
                    let Some(seal) = seal else {
                        if drives.remove(&name).is_some() {
                            log!("{name} is closed");
                        }
                        if protected.get(&name) != r.at.as_ref() {
                            let at = r.at.clone().expect("it is in `want`");
                            protect(&at);
                            protected.insert(name.clone(), at);
                        }
                        let now = watchers.get(&r.server).map_or(Now::Refused, |w| w.link.now());
                        let problem = (!r.locked).then(|| "it waits for the server".to_string());
                        let waiting = dir.drive_dir(&r).and_then(|d| Local::count(&d)).unwrap_or(0);
                        closed.insert(name, DriveStatus { now, problem, notes: vec![], waiting, held: vec![], received: 0, keeping: None, locked: r.locked.then_some(true) });
                        continue;
                    };
                    let (keep, locked) = (r.keep.clone(), r.locked);
                    protected.remove(&name);
                    let own = c.shares[&name].at.is_none();
                    let d = drives.entry(name.clone()).or_insert_with(|| Drive {
                        link: Arc::new(Link::new(node.clone(), r.clone())),
                        want: r,
                        own,
                        mounted: None,
                        vfs: None,
                        problem: None,
                        next_try: Instant::now(),
                    });
                    d.want.keep = keep.clone();
                    d.want.locked = locked;
                    if locked {
                        keys.feed(&name, &d.link);
                    }
                    let here = dir.drive_dir(&d.want).ok().map(|p| p.join("only-here"));
                    d.open(&name, here.as_deref(), |r| local(dir, store.as_ref()?, r, &seal));
                    if let Some(v) = &d.vfs {
                        v.guard.allow(&c.allowed);
                        // A folder of Windows has its files itself.
                        #[cfg(windows)]
                        let keep = match &d.mounted {
                            Some(m) if m.set(&keep, store.as_ref().map_or(u64::MAX, |s| s.limits().most)) => vec![],
                            _ => keep,
                        };
                        v.sync.set_keep(keep);
                    }
                }
                // Again each minute: another agent program can come later. Tests must not touch the real home folder.
                let parent = c.parent.clone().filter(|_| !c.no_skill);
                if normal && skilled.as_ref().is_none_or(|(at, p)| *p != parent || at.elapsed() > Duration::from_secs(60)) {
                    if let Some(home) = crate::skill::home() {
                        crate::skill::set(&home, parent.as_deref());
                    }
                    skilled = Some((Instant::now(), parent));
                }
                if guided != c.parent {
                    if let Some(old) = guided.take() {
                        guide::remove(&old);
                    }
                    if let Some(p) = c.parent.as_ref().filter(|p| p.is_dir()) {
                        guide::write(p);
                        guided = Some(p.clone());
                    }
                }
            }
            // The open drives stay.
            Err(e) => log!("{e:#}"),
        }
        *keys.drives.lock().unwrap() = drives.iter().filter_map(|(n, d)| Some((n.clone(), Arc::downgrade(d.vfs.as_ref()?)))).collect();
        if told.elapsed() > Duration::from_secs(2) {
            told = Instant::now();
            let drives = drives
                .iter()
                .map(|(n, d)| {
                    (n.clone(), DriveStatus { now: d.link.now(), problem: d.problem.clone(), notes: d.vfs.as_ref().map(|v| notes(v)).unwrap_or_default(), waiting: d.vfs.as_ref().map_or(0, |v| v.waiting().max(0) as usize), held: d.vfs.as_ref().map(|v| v.guard.held()).unwrap_or_default(), received: d.link.received(), keeping: d.vfs.as_ref().and_then(|v| v.sync.state()), locked: d.want.locked.then_some(false) })
                })
                .chain(std::mem::take(&mut closed))
                .collect();
            let notices: Vec<_> = watchers.iter().flat_map(|(id, w)| w.notices(id)).collect();
            for n in notices.iter().filter(|n| !shown.contains(&n.id)) {
                log!("PROBLEM {}", n.text);
                if !cfg!(test) {
                    let text = n.text.clone();
                    std::thread::spawn(move || crate::notice::show(&text));
                }
            }
            shown = notices.iter().map(|n| n.id.clone()).collect();
            if let Err(e) = dir.write(STATUS, &Status { notices, drives, servers: watchers.iter().map(|(id, w)| (*id, w.status(""))).collect(), copies: store.as_ref().map_or((0, 0), |s| (s.size(), s.limits().most)), tight: store.as_ref().is_some_and(|s| s.is_tight()) }) {
                log!("{e:#}");
            }
        }
        std::thread::sleep(LOOK);
    }
    log!("the drives close");
    drop(drives);
    drop(watchers);
    node.close();
    Ok(())
}

fn local(dir: &Dir, store: &Arc<Store>, r: &state::Remote, seal: &lock::Secret) -> Option<Arc<Local>> {
    let key = dir.copies_key(r, seal).ok()?;
    // Two of them for one drive would not see each other.
    Local::open(&dir.drive_dir(r).ok()?, store.shelf(&key)).map_err(|e| log!("no work without the server: {e:#}")).ok()
}

/// The list of drives that one server has for this computer. The server sends each change.
struct Watcher {
    link: Arc<Link>,
    list: Arc<Mutex<Option<(String, Vec<Offer>)>>>,
    notices: Arc<Mutex<Vec<Notice>>>,
    /// Since when it is away.
    away: Mutex<Option<Instant>>,
    stop: Arc<AtomicBool>,
}

impl Watcher {
    fn new(node: &Arc<Node>, server: EndpointId) -> Self {
        let w = Watcher { link: Arc::new(server_link(node, server)), list: Default::default(), notices: Default::default(), away: Default::default(), stop: Default::default() };
        let (link, notices, stop) = (w.link.clone(), w.notices.clone(), w.stop.clone());
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let s = stop.clone();
                let _ = link.notices(Arc::new(move || s.load(Ordering::Relaxed)), |l| *notices.lock().unwrap() = l);
                // An older server does not know the question.
                for _ in 0..if cfg!(test) { 1 } else { 20 } {
                    if !stop.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_secs(1));
                    }
                }
            }
        });
        let (link, list, stop) = (w.link.clone(), w.list.clone(), w.stop.clone());
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let s = stop.clone();
                let _ = link.drives(Arc::new(move || s.load(Ordering::Relaxed)), |name, drives| {
                    *list.lock().unwrap() = Some((name, drives));
                    true
                });
                // After a loss, the last list stays.
                std::thread::sleep(Duration::from_secs(1));
            }
        });
        w
    }

    /// What the server says, and if it is away for a long time.
    fn notices(&self, id: &EndpointId) -> Vec<Notice> {
        let name = self.list.lock().unwrap().as_ref().map_or_else(|| id.fmt_short().to_string(), |l| l.0.clone());
        let mut away = self.away.lock().unwrap();
        if matches!(self.link.now(), Now::Offline { .. }) {
            if away.get_or_insert_with(Instant::now).elapsed() > AWAY {
                return vec![Notice { id: format!("away {id}"), text: format!("{name} does not answer for more than an hour. Is it on? New changes stay on this computer until it is back") }];
            }
        } else {
            *away = None;
        }
        self.notices.lock().unwrap().iter().map(|n| Notice { id: format!("{id} {}", n.id), text: format!("{name}: {}", n.text) }).collect()
    }

    fn status(&self, name: &str) -> ServerStatus {
        let l = self.list.lock().unwrap().clone();
        let (name, drives) = l.map_or((name.to_string(), None), |(n, d)| (n, Some(d)));
        ServerStatus { name, now: self.link.now(), drives }
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// A short restart is not a problem.
const AWAY: Duration = Duration::from_secs(3600);

fn server_link(node: &Arc<Node>, server: EndpointId) -> Link {
    Link::new(node.clone(), state::Remote::new(server, "", None))
}

/// Takes the names of the servers, the locks of the drives, and new drives if the person wants all.
fn news(dir: &Dir, c: &Client, watchers: &BTreeMap<EndpointId, Watcher>) -> Result<()> {
    let apply = |c: &mut Client| {
        let mut n = 0;
        for (id, w) in watchers {
            let Some((name, drives)) = w.list.lock().unwrap().clone() else { continue };
            let s = c.servers.entry(*id).or_default();
            if s.name != name {
                s.name = name.clone();
                n += 1;
            }
            let (all, not) = (s.all, s.not.clone());
            for d in &drives {
                for r in c.shares.values_mut().filter(|r| r.server == *id && r.share == d.name) {
                    let seal = d.seal.map(|s| lock::text(&s));
                    if r.locked != d.locked || r.seal != seal {
                        (r.locked, r.seal) = (d.locked, seal);
                        if !d.locked {
                            r.vault = None;
                        }
                        n += 1;
                    }
                }
            }
            if !all {
                continue;
            }
            for d in drives.iter().filter(|d| !not.contains(&d.name)) {
                n += take(c, *id, &name, &d.name, None).is_some() as usize;
            }
        }
        n
    };
    // Most of the time there is nothing to do, and then the file stays as it is.
    if apply(&mut c.clone()) > 0 {
        dir.change_client(|c| Ok(apply(c)))?;
    }
    Ok(())
}

/// Adds a drive, if it is not here yet, and gives its name on this computer.
pub fn take(c: &mut Client, server: EndpointId, computer: &str, share: &str, at: Option<PathBuf>) -> Option<String> {
    if state::good_name(share).is_err() || c.shares.values().any(|r| r.server == server && r.share == share) {
        return None;
    }
    let name = c.free_name(share, computer);
    c.shares.insert(name.clone(), state::Remote::new(server, share, at));
    Some(name)
}

/// Uses the invite that `farfold join` left here.
fn join(node: &Arc<Node>, dir: &Dir, c: &Client, busy: &Arc<AtomicBool>) {
    let Some(j) = c.join.clone() else { return };
    if (j.result.is_some() && j.expires > now()) || busy.swap(true, Ordering::Relaxed) {
        return;
    }
    let (node, dir, busy) = (node.clone(), dir.clone(), busy.clone());
    std::thread::spawn(move || {
        let r = (j.expires > now()).then(|| pair(&node, &j.invite).map_err(|e| format!("{e:#}")));
        let r = dir.change_client(|c| {
            if let Some(Ok(id)) = &r {
                c.servers.entry(*id).or_default();
            }
            match (&mut c.join, r) {
                (Some(now), Some(r)) if now.invite == j.invite => now.result = Some(r),
                (Some(now), None) if now.invite == j.invite => c.join = None,
                _ => {}
            }
            Ok(())
        });
        if let Err(e) = r {
            log!("{e:#}");
        }
        busy.store(false, Ordering::Relaxed);
    });
}

/// Uses an invite.
pub fn pair(node: &Arc<Node>, invite: &str) -> Result<EndpointId> {
    let t = Ticket::parse(invite)?;
    server_link(node, t.server()?).pair(&t, state::computer_name())?;
    t.server()
}

/// Adds the computer that made the invite, with the service if it runs.
pub fn add_server(net: &Net, dir: &Dir, invite: &str) -> Result<EndpointId> {
    if let Ok(_one) = dir.only_one("client") {
        let id = pair(&Node::new(net, dir.client_key()?)?, invite)?;
        dir.change_client(|c| {
            c.servers.entry(id).or_default();
            Ok(())
        })?;
        return Ok(id);
    }
    dir.change_client(|c| {
        c.join = Some(state::Joining { invite: invite.into(), expires: now() + 60, result: None });
        Ok(())
    })?;
    let start = Instant::now();
    let r = loop {
        std::thread::sleep(Duration::from_millis(200));
        match dir.client()?.join {
            None => break Err("the invite got too old".into()),
            Some(state::Joining { result: Some(r), .. }) => break r,
            Some(_) if start.elapsed() > Duration::from_secs(58) => break Err("the farfold service does not answer. See `farfold status`".into()),
            Some(_) => {}
        }
    };
    dir.change_client(|c| {
        c.join = None;
        Ok(())
    })?;
    r.map_err(anyhow::Error::msg)
}

/// All servers and their drives for this computer, as they are now.
pub fn servers(net: &Net, dir: &Dir) -> Result<BTreeMap<EndpointId, ServerStatus>> {
    let c = dir.client()?;
    let start = Instant::now();
    if let Ok(_one) = dir.only_one("client") {
        let node = Node::new(net, dir.client_key()?)?;
        let all: BTreeMap<_, _> = c.servers.keys().map(|id| (*id, Watcher::new(&node, *id))).collect();
        while start.elapsed() < Duration::from_secs(8) && all.values().any(|w| w.list.lock().unwrap().is_none()) {
            std::thread::sleep(Duration::from_millis(50));
        }
        return Ok(all.iter().map(|(id, w)| (*id, w.status(&c.servers[id].name))).collect());
    }
    loop {
        let s: Status = dir.read(STATUS)?;
        let done = c.servers.keys().all(|id| s.servers.get(id).is_some_and(|s| s.drives.is_some()));
        if done || start.elapsed() > Duration::from_secs(8) {
            return Ok(s.servers);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// How many changes of a drive are only on this computer.
pub fn waiting(dir: &Dir, name: &str) -> Result<usize> {
    let c = dir.client()?;
    let Some(r) = c.shares.get(name) else { return Ok(0) };
    if let Ok(_one) = dir.only_one("client") {
        return Local::count(&dir.drive_dir(r)?).context("cannot see if all changes are on the server");
    }
    Ok(dir.read::<Status>(STATUS)?.drives.get(name).map_or(0, |d| d.waiting))
}

fn notes(v: &Vfs) -> Vec<String> {
    let mut all = v.notes().lock().unwrap().clone();
    let n = v.waiting();
    if n > 0 {
        all.push(format!("{n} changes wait for the server. They are on this computer until then"));
    }
    all
}
