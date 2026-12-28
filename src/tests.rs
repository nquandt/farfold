//! Client and server together, on a real folder.
use crate::client::Remote;
use crate::proto::*;
use crate::server::{Share, listen, run};
use crate::transport::Address;
use crate::vfs::Vfs;
use std::fs;
use std::io::{Seek, Write};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn share(dir: &Path) -> Address {
    let l = listen("127.0.0.1:0".parse().unwrap()).unwrap();
    let a = Address::Tcp(l.local_addr().unwrap().to_string());
    let s = Arc::new(Share::new(dir, None).unwrap());
    std::thread::spawn(move || run(s, l));
    a
}
fn remote(a: &Address) -> Remote {
    Remote::connect(Arc::new(a.clone())).unwrap().0
}
fn bytes(n: usize) -> Vec<u8> {
    let mut x = 1u32;
    (0..n)
        .map(|_| {
            x = x.wrapping_mul(1664525).wrapping_add(1013904223);
            (x >> 24) as u8
        })
        .collect()
}

#[test]
fn nothing_outside_the_folder() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path().join("share");
    fs::create_dir_all(dir.join("in")).unwrap();
    fs::write(t.path().join("secret"), "secret").unwrap();
    fs::write(dir.join("ok"), "ok").unwrap();
    symlink("../secret", dir.join("link")).unwrap();
    symlink("..", dir.join("up")).unwrap();
    symlink("ok", dir.join("inside-link")).unwrap();
    let _socket = std::os::unix::net::UnixListener::bind(dir.join("socket")).unwrap();
    rustix::fs::mknodat(rustix::fs::CWD, dir.join("pipe"), rustix::fs::FileType::Fifo, rustix::fs::Mode::RWXU, 0).unwrap();
    let r = remote(&share(&dir));
    let names: Vec<_> = r.list("").unwrap().into_iter().map(|e| e.name).collect();
    assert_eq!(names, ["in", "ok"]);
    let v = r.stat("ok").unwrap().version;
    for p in ["../secret", "in/../../secret", "/etc/passwd", "..", "./ok", "in//x"] {
        assert_eq!(r.stat(p), Err(Fault::BadRequest), "{p}");
        assert_eq!(r.read(p, v, 0, 10), Err(Fault::BadRequest), "{p}");
        assert!(r.list(p).is_err(), "{p}");
    }
    for p in ["link", "up", "up/secret", "inside-link", "pipe", "socket"] {
        assert!(r.stat(p).is_err(), "{p}");
        assert!(r.read(p, v, 0, 10).is_err(), "{p}");
    }
    assert!(r.list("up").is_err());
}

#[test]
fn a_changed_file_is_stale_and_the_drive_reads_the_new_one() {
    let t = tempfile::tempdir().unwrap();
    let f = t.path().join("f");
    fs::write(&f, "one").unwrap();
    let a = share(t.path());
    let r = remote(&a);
    let old = r.stat("f").unwrap().version;
    let vfs = Vfs::new(remote(&a));
    let h = vfs.open("f").unwrap();
    assert_eq!(vfs.read(&h, 0, 100).unwrap(), b"one");
    std::thread::sleep(std::time::Duration::from_millis(20));
    fs::write(&f, "second").unwrap();
    assert_eq!(r.read("f", old, 0, 100), Err(Fault::Stale));
    let h2 = Vfs::new(remote(&a));
    let h2f = h2.open("f").unwrap();
    assert_eq!(h2.read(&h2f, 0, 100).unwrap(), b"second");
    // Replaced, as most programs save: the open handle finds the new file.
    let vfs = Vfs::new(remote(&a));
    let h = vfs.open("f").unwrap();
    fs::write(t.path().join("new"), "third!!").unwrap();
    fs::rename(t.path().join("new"), &f).unwrap();
    assert_eq!(vfs.read(&h, 0, 100).unwrap(), b"third!!");
    fs::remove_file(&f).unwrap();
    assert_eq!(r.stat("f"), Err(Fault::NotFound));
}

#[test]
fn all_offsets_and_a_small_cache_give_the_right_bytes() {
    let t = tempfile::tempdir().unwrap();
    let data = bytes(5_000_003);
    fs::write(t.path().join("f"), &data).unwrap();
    fs::write(t.path().join("empty"), "").unwrap();
    let vfs = Vfs::new(remote(&share(t.path())));
    let h = vfs.open("f").unwrap();
    let k = 512 * 1024u64;
    for (o, l) in [(0, 1), (0, 5_000_003), (k - 1, 2), (k, 1), (k - 5, 2 * k as u32), (4_999_999, 100), (5_000_003, 5), (9_000_000, 5), (1_234_567, 777_777)] {
        let from = (o as usize).min(data.len());
        let to = (o as usize + l as usize).min(data.len());
        assert!(vfs.read(&h, o, l).unwrap() == data[from..to], "{o} {l}");
    }
    let e = vfs.open("empty").unwrap();
    assert!(vfs.read(&e, 0, 10).unwrap().is_empty());
    std::thread::scope(|s| {
        for i in 0..8u64 {
            let (vfs, h, data) = (&vfs, &h, &data);
            s.spawn(move || {
                for j in 0..100u64 {
                    let o = (i * 7919 + j * 104_729) % 4_900_000;
                    assert!(vfs.read(h, o, 70_000).unwrap() == data[o as usize..o as usize + 70_000]);
                }
            });
        }
    });
}

#[test]
fn a_long_folder_comes_in_pages() {
    let t = tempfile::tempdir().unwrap();
    for i in 0..PAGE * 2 + 5 {
        fs::write(t.path().join(format!("f{i}")), "").unwrap();
    }
    let l = remote(&share(t.path())).list("").unwrap();
    assert_eq!(l.len(), PAGE * 2 + 5);
    assert!(l.windows(2).all(|w| w[0].name < w[1].name));
}

#[test]
fn windows_names_ignore_case() {
    let t = tempfile::tempdir().unwrap();
    fs::create_dir(t.path().join("Dir")).unwrap();
    fs::write(t.path().join("Dir/ReadMe.TXT"), "x").unwrap();
    let vfs = Vfs::new(remote(&share(t.path())));
    assert_eq!(vfs.find("dir/README.txt").unwrap().0, "Dir/ReadMe.TXT");
    assert_eq!(vfs.find("dir/no").unwrap_err(), Fault::NotFound);
}

/// A relay that the test can cut, in place of a network.
#[test]
fn it_connects_again_after_the_connection_breaks() {
    use std::net::{Shutdown, TcpListener, TcpStream};
    use std::sync::Mutex;
    let t = tempfile::tempdir().unwrap();
    let data = bytes(3_000_000);
    fs::write(t.path().join("f"), &data).unwrap();
    let Address::Tcp(to) = share(t.path()) else { unreachable!() };
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let a = Address::Tcp(l.local_addr().unwrap().to_string());
    let open: Arc<Mutex<Vec<TcpStream>>> = Default::default();
    let all = open.clone();
    std::thread::spawn(move || {
        for c in l.incoming() {
            let (c, s) = (c.unwrap(), TcpStream::connect(&to).unwrap());
            all.lock().unwrap().extend([c.try_clone().unwrap(), s.try_clone().unwrap()]);
            let (mut c2, mut s2) = (c.try_clone().unwrap(), s.try_clone().unwrap());
            let (mut c, mut s) = (c, s);
            std::thread::spawn(move || std::io::copy(&mut c, &mut s));
            std::thread::spawn(move || std::io::copy(&mut s2, &mut c2));
        }
    });
    let r = remote(&a);
    let v = r.stat("f").unwrap().version;
    for i in 0..10u64 {
        for s in open.lock().unwrap().drain(..) {
            let _ = s.shutdown(Shutdown::Both);
        }
        assert!(r.read("f", v, i * 1000, 500_000).unwrap() == data[i as usize * 1000..][..500_000]);
    }
}

// ---- iroh ----

use crate::net::{Link, Net, Node, start};
use crate::state::{self, Dir, Ticket};
use iroh::address_lookup::memory::MemoryLookup;
use std::time::{Duration, Instant};

struct Mesh {
    t: tempfile::TempDir,
    net: Net,
    id: iroh::EndpointId,
    _serving: crate::net::Serving,
}

impl Mesh {
    fn new() -> Self {
        let t = tempfile::tempdir().unwrap();
        for n in ["cloud", "private"] {
            fs::create_dir(t.path().join(n)).unwrap();
            fs::write(t.path().join(n).join("f"), n).unwrap();
        }
        let net = Net::Test(MemoryLookup::new());
        let dir = Dir::new(Some(t.path().join("state"))).unwrap();
        dir.change_server(|s| {
            for n in ["cloud", "private"] {
                s.shares.insert(n.into(), state::Folder::new(t.path().join(n)));
            }
            Ok(())
        })
        .unwrap();
        let serving = start(&net, dir).unwrap();
        Mesh { id: serving.id, t, net, _serving: serving }
    }
    /// The commands use the files, as in another terminal.
    fn dir(&self) -> Dir {
        Dir::new(Some(self.t.path().join("state"))).unwrap()
    }
    fn invite(&self, share: &str, n: u8) -> Ticket {
        let secret = [n; 16];
        self.dir()
            .change_server(|s| {
                s.invites.push(state::Invite { hash: state::hash(&secret), all: None, shares: [(share.to_string(), state::Access::Write)].into(), expires: state::now() + 60 });
                Ok(())
            })
            .unwrap();
        Ticket { server: *self.id.as_bytes(), secret }
    }
    fn link(&self, key: &iroh::SecretKey, share: &str) -> Arc<Link> {
        Arc::new(Link::new(Node::new(&self.net, key.clone()).unwrap(), state::Remote::new(self.id, share, None)))
    }
}
fn why(r: anyhow::Result<(Remote, String)>) -> String {
    r.err().expect("this must be refused").to_string()
}

#[test]
fn only_a_computer_with_an_invite_gets_in() {
    let m = Mesh::new();
    let (a, b) = (iroh::SecretKey::generate(), iroh::SecretKey::generate());
    let no = Fault::NoAccess.to_string();
    assert_eq!(why(Remote::connect(m.link(&a, "cloud"))), no);
    let t = m.invite("cloud", 1);
    let la = m.link(&a, "cloud");
    assert!(la.pair(&Ticket { secret: [9; 16], ..t.clone() }, "a".into()).is_err());
    la.pair(&t, "a".into()).unwrap();
    let r = Remote::connect(la.clone()).unwrap().0;
    let v = r.stat("f").unwrap().version;
    assert_eq!(r.read("f", v, 0, 9).unwrap(), b"cloud");
    // Used up for others, and only for this share.
    let lb = m.link(&b, "cloud");
    assert_eq!(lb.pair(&t, "b".into()).unwrap_err().to_string(), Fault::BadInvite.to_string());
    assert_eq!(why(Remote::connect(lb)), no);
    drop((r, la));
    let other = m.link(&a, "private");
    assert_eq!(why(Remote::connect(other.clone())), no);
    // The same answer as for a share that does not exist.
    assert_eq!(why(Remote::connect(m.link(&b, "nothing"))), no);
    // One more invite for a known computer.
    other.pair(&m.invite("private", 2), "a".into()).unwrap();
    assert!(Remote::connect(other).is_ok());
    assert_eq!(m.dir().server().unwrap().devices.len(), 1);
}

#[test]
fn a_removed_computer_loses_an_open_drive() {
    let m = Mesh::new();
    let a = iroh::SecretKey::generate();
    let l = m.link(&a, "cloud");
    l.pair(&m.invite("cloud", 1), "a".into()).unwrap();
    let r = Remote::connect(l.clone()).unwrap().0;
    assert!(r.stat("f").is_ok());
    m.dir().change_server(|s| { s.devices.clear(); Ok(()) }).unwrap();
    let start = Instant::now();
    while r.stat("f").is_ok() {
        assert!(start.elapsed() < Duration::from_secs(3));
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(r.stat("f"), Err(Fault::NoAccess));
    // The invite from before does not work again.
    assert!(l.pair(&Ticket { server: *m.id.as_bytes(), secret: [1; 16] }, "a".into()).is_err());
}

#[test]
fn damaged_rules_give_no_access() {
    let m = Mesh::new();
    let a = iroh::SecretKey::generate();
    let l = m.link(&a, "cloud");
    l.pair(&m.invite("cloud", 1), "a".into()).unwrap();
    let r = Remote::connect(l).unwrap().0;
    let file = m.t.path().join("state/server.json");
    let good = fs::read(&file).unwrap();
    fs::write(&file, "{").unwrap();
    std::thread::sleep(Duration::from_millis(900));
    assert_eq!(r.stat("f"), Err(Fault::NoAccess));
    fs::write(&file, good).unwrap();
    // The client asks again after a while.
    let start = Instant::now();
    while r.stat("f").is_err() {
        assert!(start.elapsed() < Duration::from_secs(25));
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn a_restarted_server_is_found_again() {
    let mut m = Mesh::new();
    fs::write(m.t.path().join("cloud/big"), bytes(4_000_000)).unwrap();
    let l = m.link(&iroh::SecretKey::generate(), "cloud");
    l.pair(&m.invite("cloud", 1), "a".into()).unwrap();
    let vfs = Vfs::new(Remote::connect(l).unwrap().0);
    let h = vfs.open("big").unwrap();
    assert!(vfs.read(&h, 0, 3_000_000).unwrap() == bytes(4_000_000)[..3_000_000]);
    let dir = m.dir();
    let net = m.net.clone();
    // The old one must stop before the new one can have the key.
    let old = std::mem::replace(&mut m._serving, {
        let t = tempfile::tempdir().unwrap();
        start(&Net::Test(MemoryLookup::new()), Dir::new(Some(t.path().into())).unwrap()).unwrap()
    });
    drop(old);
    m._serving = start(&net, dir).unwrap();
    assert_eq!(m._serving.id, m.id);
    let h = vfs.open("big").unwrap();
    assert!(vfs.read(&h, 3_500_000, 500_000).unwrap() == bytes(4_000_000)[3_500_000..]);
}

#[test]
fn the_service_joins_opens_the_drive_and_brings_it_back() {
    if !std::path::Path::new("/dev/fuse").exists() {
        return;
    }
    fn wait(what: &str, mut ok: impl FnMut() -> bool) {
        let start = Instant::now();
        while !ok() {
            assert!(start.elapsed() < Duration::from_secs(25), "{what}");
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    let mut m = Mesh::new();
    let dir = Dir::new(Some(m.t.path().join("client"))).unwrap();
    let at = m.t.path().join("drive");
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let service = {
        let (net, dir, stop) = (m.net.clone(), dir.clone(), stop.clone());
        std::thread::spawn(move || crate::agent::run(&net, &dir, &stop))
    };
    // The service must have the key before `add` can ask it.
    wait("start", || dir.only_one("client").is_err());
    let bad = Ticket { server: *m.id.as_bytes(), secret: [5; 16] };
    assert!(crate::agent::add_server(&m.net, &dir, &bad.text()).is_err());
    assert_eq!(crate::agent::add_server(&m.net, &dir, &m.invite("cloud", 1).text()).unwrap(), m.id);
    // Only the drives with access are in the list.
    let s = crate::agent::servers(&m.net, &dir).unwrap().remove(&m.id).unwrap();
    assert_eq!(s.drives.unwrap().iter().map(|d| d.name.as_str()).collect::<Vec<_>>(), ["cloud"]);
    dir.change_client(|c| Ok(crate::agent::take(c, m.id, "pc", "cloud", Some(at.clone())).unwrap())).unwrap();
    let c = dir.client().unwrap();
    assert!(c.join.is_none() && c.shares.len() == 1 && !c.servers[&m.id].all);
    let file = at.join("f");
    wait("open", || fs::read(&file).is_ok_and(|b| b == b"cloud"));
    std::thread::sleep(Duration::from_secs(1));
    // The server goes away: the drive stays, and it does not hang.
    let state = m.dir();
    let t = tempfile::tempdir().unwrap();
    let other = start(&Net::Test(MemoryLookup::new()), Dir::new(Some(t.path().into())).unwrap()).unwrap();
    drop(std::mem::replace(&mut m._serving, other));
    std::thread::sleep(Duration::from_secs(5));
    let begin = Instant::now();
    // This computer has the file and the list, but not this folder.
    assert_eq!(fs::read(&file).unwrap(), b"cloud");
    assert!(fs::metadata(&at).unwrap().is_dir());
    assert!(fs::read_dir(at.join("never-seen")).is_err());
    assert!(begin.elapsed() < Duration::from_secs(1), "it must fail at once");
    m._serving = start(&m.net, state).unwrap();
    wait("again", || fs::read(&file).is_ok_and(|b| b == b"cloud"));
    // Forget, and the end of the service, close the drive.
    dir.change_client(|c| { c.shares.clear(); Ok(()) }).unwrap();
    wait("closed", || fs::read_dir(&at).is_ok_and(|mut d| d.next().is_none()));
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    service.join().unwrap().unwrap();
}

/// One folder has all drives. New ones come and closed ones go, and nobody writes next to them.
#[test]
fn all_drives_are_in_one_folder() {
    if !std::path::Path::new("/dev/fuse").exists() {
        return;
    }
    let m = Mesh::new();
    let dir = Dir::new(Some(m.t.path().join("client"))).unwrap();
    let share = m.t.path().join("share");
    fs::create_dir(&share).unwrap();
    let ticket = m.invite("cloud", 1);
    m.dir().change_server(|s| { s.invites[0].all = Some(state::Access::Write); s.invites[0].shares.clear(); s.shares.get_mut("private").unwrap().private = true; Ok(()) }).unwrap();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    // Without the service, the command does it alone.
    crate::agent::add_server(&m.net, &dir, &ticket.text()).unwrap();
    assert_eq!(crate::agent::servers(&m.net, &dir).unwrap()[&m.id].drives.as_ref().unwrap().len(), 1);
    dir.change_client(|c| { c.parent = Some(share.clone()); c.servers.get_mut(&m.id).unwrap().all = true; Ok(()) }).unwrap();
    let service = {
        let (net, dir, stop) = (m.net.clone(), dir.clone(), stop.clone());
        std::thread::spawn(move || crate::agent::run(&net, &dir, &stop))
    };
    let has = |p: &str, t: &str| fs::read_to_string(share.join(p)).is_ok_and(|b| b == t);
    soon(|| has("cloud/f", "cloud"));
    assert!(!share.join("private").exists());
    // A new drive on the server, and then access to the private one.
    fs::create_dir(m.t.path().join("music")).unwrap();
    fs::write(m.t.path().join("music/song"), "la").unwrap();
    m.dir().change_server(|s| {
        s.shares.insert("music".into(), state::Folder::new(m.t.path().join("music")));
        s.devices[0].shares.insert("private".into(), Some(state::Access::Read));
        Ok(())
    }).unwrap();
    soon(|| has("music/song", "la") && has("private/f", "private"));
    assert!(fs::write(share.join("private/new"), "x").is_err());
    fs::write(share.join("music/new"), "x").unwrap();
    // Closed by the person: it does not come back.
    dir.change_client(|c| { c.shares.remove("music"); c.servers.get_mut(&m.id).unwrap().not.push("music".into()); Ok(()) }).unwrap();
    soon(|| !share.join("music").exists());
    std::thread::sleep(Duration::from_secs(2));
    assert!(!share.join("music").exists() && has("cloud/f", "cloud"));
    assert_eq!(fs::read_to_string(m.t.path().join("music/new")).unwrap(), "x");
    // The folder moves.
    let new = m.t.path().join("other");
    fs::create_dir(&new).unwrap();
    dir.change_client(|c| { c.parent = Some(new.clone()); Ok(()) }).unwrap();
    soon(|| fs::read(new.join("cloud/f")).is_ok() && fs::read_dir(&share).unwrap().next().is_none());
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    service.join().unwrap().unwrap();
    // The drive is closed. A program must not write to the folder below it.
    assert!(new.join("cloud").is_dir() && fs::write(new.join("cloud/lost"), "x").is_err());
}

/// A drive with a password: closed until the password comes, also for its local copies.
#[test]
fn a_drive_with_a_password() {
    if !std::path::Path::new("/dev/fuse").exists() {
        return;
    }
    let mut t = Two::new();
    let (dir, file) = (t.dirs[0].clone(), t.a.join("f"));
    let locked = |t: &Two| t.dirs[0].read::<crate::agent::Status>(crate::agent::STATUS).ok().and_then(|s| s.drives["cloud"].locked);
    let ask = |what: &str, p: &str| crate::control::call(&dir, what, &serde_json::json!({ "drive": "cloud", "password": p })).map_err(|e| e.to_string());
    assert!(ask("unlock", "correct horse").unwrap_err().contains("no lock"));
    fs::read(&file).unwrap();
    let set = |t: &Two, p: &str| t.m.dir().change_server(|s| { s.shares.get_mut("cloud").unwrap().lock = Some(crate::lock::Lock::new(p, 60)?); Ok(()) }).unwrap();
    set(&t, "correct horse");
    // The open drive closes, on both computers.
    soon(|| !file.exists() && !t.b.join("f").exists() && locked(&t) == Some(true));
    // A file next to the closed drive would block it later.
    assert!(fs::write(&file, "x").is_err() && fs::write(t.a.join("lost"), "x").is_err());
    // Another program of the computer, with its key, gets nothing without the password.
    let l = t.m.link(&dir.client_key().unwrap(), "cloud");
    assert_eq!(why(Remote::connect(l.clone())), Fault::Locked.to_string());
    l.set_token([1; 16]);
    assert_eq!(why(Remote::connect(l)), Fault::Locked.to_string());
    // The secret of the copies is not on this computer any more.
    let c = dir.client().unwrap();
    assert!(c.shares["cloud"].seal.is_none() && c.shares["cloud"].vault.is_none());
    assert_eq!(ask("unlock", "wrong").unwrap_err(), Fault::WrongPassword.to_string());
    ask("unlock", "correct horse").unwrap();
    soon(|| fs::read(&file).is_ok_and(|b| b == b"cloud") && locked(&t) == Some(false));
    assert!(!t.b.join("f").exists());
    // The server starts again and forgets who is in. The person does not notice it.
    t.off();
    fs::write(t.a.join("offline"), "x").unwrap();
    t.on();
    soon(|| fs::read_to_string(t.real().join("offline")).is_ok_and(|b| b == "x"));
    // Locked and unlocked again without the server, with work that waits.
    t.off();
    fs::write(t.a.join("later"), "y").unwrap();
    ask("lock", "").unwrap();
    soon(|| !file.exists() && locked(&t) == Some(true));
    // Two, if the new empty file was just on its way when its bytes came.
    assert!((1..=2).contains(&crate::agent::waiting(&dir, "cloud").unwrap()));
    assert_eq!(ask("unlock", "wrong").unwrap_err(), Fault::WrongPassword.to_string());
    ask("unlock", "correct horse").unwrap();
    soon(|| fs::read(&file).is_ok_and(|b| b == b"cloud") && fs::read(t.a.join("later")).is_ok());
    t.on();
    soon(|| fs::read_to_string(t.real().join("later")).is_ok_and(|b| b == "y"));
    // A new password closes it everywhere.
    set(&t, "battery staple");
    soon(|| !file.exists());
    ask("unlock", "battery staple").unwrap();
    soon(|| file.exists());
    // Many guesses get slow.
    (0..5).for_each(|_| assert_eq!(ask("unlock", "guess").unwrap_err(), Fault::WrongPassword.to_string()));
    assert!(ask("unlock", "battery staple").unwrap_err().contains("too many"));
    // No password any more.
    t.m.dir().change_server(|s| { s.shares.get_mut("cloud").unwrap().lock = None; Ok(()) }).unwrap();
    soon(|| t.b.join("f").exists() && file.exists() && locked(&t).is_none());
}

/// Web pages and other users of the computer cannot use the door of the service.
#[test]
fn the_door_of_the_service_needs_the_key() {
    use std::io::{Read, Write};
    let t = Two::new();
    let door: crate::control::Door = t.dirs[0].read("control.json").unwrap();
    let ask = |host: &str, key: &str| {
        let mut s = std::net::TcpStream::connect(("127.0.0.1", door.port)).unwrap();
        write!(s, "POST /api/lock HTTP/1.0\r\nHost: {host}\r\nX-Farfold-Key: {key}\r\nContent-Length: 2\r\n\r\n{{}}").unwrap();
        let mut b = String::new();
        s.read_to_string(&mut b).unwrap();
        b.split(' ').nth(1).unwrap().to_string()
    };
    let here = format!("127.0.0.1:{}", door.port);
    assert_eq!(ask(&here, &door.key), "400");
    assert_eq!(ask(&here, ""), "403");
    assert_eq!(ask(&here, &door.key[1..]), "403");
    assert_eq!(ask("evil.example", &door.key), "403");
}

/// The page of a server opens its own shares. One with a lock needs its password, for each browser.
#[test]
fn the_page_of_the_server_opens_its_files() {
    use serde_json::{Value, json};
    use std::io::{Read, Write};
    let m = Mesh::new();
    let dir = m.dir();
    dir.change_server(|s| { s.shares.get_mut("private").unwrap().lock = Some(crate::lock::Lock::new("correct horse", 60)?); Ok(()) }).unwrap();
    crate::control::set_password(&dir, Some("open the page")).unwrap();
    let _door = crate::control::start_server(&dir, Box::new(m._serving.own())).unwrap();
    let door: crate::control::Door = dir.read("server-control.json").unwrap();
    let raw = |what: &str, key: &str, body: &[u8]| {
        let mut s = std::net::TcpStream::connect(("127.0.0.1", door.port)).unwrap();
        write!(s, "{what} HTTP/1.0\r\nHost: localhost\r\nX-Farfold-Key: {key}\r\nContent-Length: {}\r\n\r\n", body.len()).unwrap();
        s.write_all(body).unwrap();
        let mut b = String::new();
        s.read_to_string(&mut b).unwrap();
        let (head, body) = b.split_once("\r\n\r\n").unwrap();
        (head.split(' ').nth(1).unwrap().to_string(), body.to_string())
    };
    let ask = |key: &str, what: &str, q: Value| {
        let (c, b) = raw(&format!("POST /api/{what}"), key, q.to_string().as_bytes());
        (c, serde_json::from_str::<Value>(&b).unwrap())
    };
    let sign = || ask("", "signin", json!({ "password": "open the page" })).1["key"].as_str().unwrap().to_string();
    let (a, b) = (sign(), sign());
    let names = |key: &str, d: &str| ask(key, "list", json!({ "drive": d, "path": "" })).1["entries"].as_array().map(|l| l.iter().map(|e| e["name"].as_str().unwrap().to_string()).collect::<Vec<_>>());
    // A share without a lock: look, load, save, and the change is for all computers.
    assert_eq!(names(&a, "cloud").unwrap(), ["f"]);
    assert_eq!(ask("", "list", json!({ "drive": "cloud", "path": "" })).0, "403");
    let ticket = |key: &str, d: &str, show: bool| ask(key, "ticket", json!({ "drive": d, "path": "f", "show": show }));
    let get = |t: &Value| raw(&format!("GET /file/{}", t["code"].as_str().unwrap()), "", b"");
    assert_eq!(get(&ticket(&a, "cloud", false).1), ("200".into(), "cloud".into()));
    let k = iroh::SecretKey::generate();
    let l = m.link(&k, "cloud");
    l.pair(&m.invite("cloud", 7), "pc".into()).unwrap();
    let far = Remote::connect(l).unwrap().0;
    let big = bytes(3_000_000);
    let upload = |d: &str, p: &str| format!("PUT /api/upload?q=%7B%22drive%22:%22{d}%22,%22path%22:%22{p}%22%7D");
    assert_eq!(raw(&upload("cloud", "new"), &a, &big), ("200".into(), "{}".into()));
    assert!(fs::read(m.t.path().join("cloud/new")).unwrap() == big);
    assert_eq!(far.stat("new").unwrap().size, big.len() as u64);
    // A change of another computer shows here, without a wait.
    fs::write(m.t.path().join("cloud/late"), "1").unwrap();
    soon(|| names(&a, "cloud").unwrap().contains(&"late".to_string()));
    assert_eq!(ask(&a, "remove", json!({ "drive": "cloud", "path": "new" })).0, "200");
    assert!(!m.t.path().join("cloud/new").exists());
    // The lock: nothing of the share, for a browser that did not give the password.
    let shut = |key: &str| {
        for (what, more) in [("list", json!({})), ("text", json!({})), ("search", json!({ "text": "f" })), ("old", json!({})), ("remove", json!({})), ("mkdir", json!({})), ("rename", json!({ "to": "g" })), ("restore", json!({ "id": "1" })), ("ticket", json!({ "show": true })), ("ticket", json!({}))] {
            let mut q = json!({ "drive": "private", "path": "f" });
            q.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            let (c, v) = ask(key, what, q);
            assert_eq!((c.as_str(), v["error"].as_str()), ("400", Some("private is locked")), "{what}");
        }
        let (c, e) = raw(&upload("private", "x"), key, b"x");
        assert!(c == "400" && e.contains("private is locked"), "{e}");
        assert_eq!(raw("POST /api/thumb", key, br#"{"drive":"private","path":"f"}"#).0, "204");
    };
    let open = |key: &str| ask(key, "status", Value::Null).1["sharing"]["shares"][1]["open"].clone();
    shut(&a);
    assert_eq!(ask(&a, "unlock", json!({ "drive": "private", "password": "wrong" })).0, "400");
    shut(&a);
    assert_eq!(ask(&a, "unlock", json!({ "drive": "private", "password": "correct horse" })).0, "200");
    assert_eq!((open(&a), open(&b)), (json!(true), json!(false)));
    assert_eq!(names(&a, "private").unwrap(), ["f"]);
    shut(&b);
    // A link from before does not work after the lock.
    let t = ticket(&a, "private", false).1;
    assert_eq!(ask(&a, "lock", json!({ "drive": "private" })).0, "200");
    assert_eq!(get(&t).0, "404");
    shut(&a);
    // Only the password takes the lock away, or stops the share.
    ask(&a, "unlock", json!({ "drive": "private", "password": "correct horse" }));
    for q in [json!({ "share": "private", "new": "" }), json!({ "share": "private", "old": "wrong", "new": "battery staple", "hours": 1 })] {
        assert_eq!(ask(&a, "share/password", q).0, "400");
    }
    assert_eq!(ask(&a, "share/unshare", json!({ "share": "private" })).0, "400");
    assert_eq!(ask(&a, "share/password", json!({ "share": "private", "old": "correct horse", "new": "battery staple", "hours": 1 })).0, "200");
    shut(&a);
    // One more folder: only next to the others, and never one with a share or the keys in it.
    let at = m.t.path().canonicalize().unwrap();
    let add = |place: &str, folder: &str, name: &str| ask(&a, "share/add", json!({ "place": place, "folder": folder, "name": name, "private": true })).0;
    std::os::unix::fs::symlink("/etc", at.join("etc")).unwrap();
    let here = at.to_str().unwrap();
    for (p, f, n) in [("/etc", "ssh", "a"), ("/", "etc", "a"), (here, "../..", "a"), (here, "..", "a"), (here, "", "a"), (here, "private", "a"), (here, "state", "a"), (here, "etc", "a"), (here, "f/g", "a"), (here, "ok", "cloud"), (here, "ok", "A b")] {
        assert_eq!(add(p, f, n), "400", "{p} {f} {n}");
    }
    assert!(!at.join("ok").exists());
    assert_eq!(add(here, "Tax papers", "tax"), "200");
    assert!(at.join("Tax papers").is_dir() && dir.server().unwrap().shares["tax"].private);
    assert_eq!(names(&a, "tax").unwrap().len(), 0);
    assert_eq!(ask(&a, "share/set", json!({ "share": "tax", "days": 0, "private": false })).0, "400");
    assert_eq!(ask(&a, "share/set", json!({ "share": "tax", "days": 7, "private": false })).0, "200");
    let f = dir.server().unwrap().shares["tax"].clone();
    assert_eq!((f.keep_days, f.private), (7, false));
    assert_eq!(ask(&a, "share/unshare", json!({ "share": "tax" })).0, "200");
    assert_eq!((names(&a, "tax"), at.join("Tax papers").is_dir()), (None, true));
    // A new page password: this browser gets a new key, the others are out.
    assert_eq!(ask(&a, "page", json!({ "old": "no", "new": "another page" })).0, "400");
    let new = ask(&a, "page", json!({ "old": "open the page", "new": "another page" })).1["key"].as_str().unwrap().to_string();
    assert_eq!((ask(&new, "status", Value::Null).0.as_str(), ask(&a, "status", Value::Null).0.as_str(), ask(&b, "status", Value::Null).0.as_str()), ("200", "403", "403"));
}

/// A share gets another folder, and a computer is still connected. Nothing may go to the old folder,
/// and the computer must see the files of the new one.
#[test]
fn a_share_that_moves_to_another_folder() {
    let m = Mesh::new();
    let key = iroh::SecretKey::generate();
    m.link(&key, "cloud").pair(&m.invite("cloud", 1), "a".into()).unwrap();
    let store = crate::store::Store::open(&m.t.path().join("copies"), None).unwrap();
    let local = crate::local::Local::open(&m.t.path().join("local"), store.shelf(&[7; 32])).unwrap();
    let vfs = Vfs::start(Remote::connect(m.link(&key, "cloud")).unwrap().0, Some(local));
    let names = || { let mut l: Vec<_> = vfs.list("").unwrap().iter().map(|e| e.name.clone()).collect(); l.sort(); l };
    assert_eq!(names(), ["f"]);
    // Many connections wait for the next use, and one file is in the middle of a change.
    std::thread::scope(|t| (0..8).for_each(|_| drop(t.spawn(|| vfs.remote().stat("f").unwrap()))));
    let (half, _) = vfs.create("half", false).unwrap();
    half.write(&vfs, None, &[1; 700_000]).unwrap();
    let new = m.t.path().join("new");
    fs::create_dir(&new).unwrap();
    fs::write(new.join("g"), "new").unwrap();
    m.dir().change_server(|s| { s.shares.insert("cloud".into(), state::Folder::new(new.clone())); Ok(()) }).unwrap();
    std::thread::sleep(Duration::from_secs(2));
    half.write(&vfs, None, &[2; 700_000]).unwrap();
    vfs.close(&half).unwrap();
    std::thread::scope(|t| {
        for i in 0..8 {
            let vfs = &vfs;
            t.spawn(move || {
                for k in 0..5 {
                    let (e, _) = vfs.create(&format!("n{i}{k}"), false).unwrap();
                    e.write(vfs, None, &[i as u8; 300_000]).unwrap();
                    vfs.close(&e).unwrap();
                }
            });
        }
    });
    let end = Instant::now() + Duration::from_secs(20);
    let good = || (0..8).all(|i| (0..5).all(|k| fs::read(new.join(format!("n{i}{k}"))).is_ok_and(|b| b == [i as u8; 300_000])))
        && fs::read(new.join("half")).is_ok_and(|b| b == [[1u8; 700_000], [2; 700_000]].concat());
    while !good() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(good(), "in the new folder: {:?}", fs::read_dir(&new).unwrap().map(|e| { let e = e.unwrap(); (e.file_name(), e.metadata().unwrap().len()) }).collect::<Vec<_>>());
    let old: Vec<_> = fs::read_dir(m.t.path().join("cloud")).unwrap().map(|e| e.unwrap().file_name()).filter(|n| n != ".farfold" && n != "f" && n != "half").collect();
    assert!(old.is_empty(), "in the old folder: {old:?}");
    // And the news come from the new folder.
    fs::write(new.join("late"), "x").unwrap();
    while !names().contains(&"late".to_string()) && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(100));
    }
    let l = names();
    assert!(l.contains(&"g".into()) && l.contains(&"late".into()) && !l.contains(&"f".into()), "{l:?}");
}

/// Two drives of one server, each open as on a computer.
fn two_drives(m: &Mesh) -> (Arc<Vfs>, Arc<Vfs>) {
    let to = m._serving.own();
    (Vfs::start(Remote::new(to("cloud")), None), Vfs::start(Remote::new(to("private")), None))
}
fn write(v: &Arc<Vfs>, path: &str, d: &[u8]) {
    let e = if v.stat(path).is_ok() {
        let e = v.edit(path).unwrap();
        e.resize(v, 0).unwrap();
        e
    } else {
        v.create(path, false).unwrap().0
    };
    e.write(v, Some(0), d).unwrap();
    v.close(&e).unwrap();
}
fn ino(p: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    fs::metadata(p).unwrap().ino()
}

#[test]
fn a_move_to_another_drive_copies_nothing() {
    let m = Mesh::new();
    let (a, b) = two_drives(&m);
    let (ra, rb) = (m.t.path().join("cloud"), m.t.path().join("private"));
    a.make_dir("trip").unwrap();
    a.make_dir("trip/in").unwrap();
    write(&a, "trip/in/p.txt", b"photo");
    let n = ino(&ra.join("trip/in/p.txt"));
    crate::act::move_to(&a, "trip", &b, "Trip 2020", false).unwrap();
    assert!(!ra.join("trip").exists() && a.stat("trip").is_err());
    assert_eq!(ino(&rb.join("Trip 2020/in/p.txt")), n);
    assert_eq!(b.stat("Trip 2020/in/p.txt").unwrap().size, 5);
    // It never replaces, also with other letters, and it does not leave the drives.
    let r = |p: &str, to: &str| a.remote().move_to(p, b.remote(), to, false);
    assert_eq!(r("f", "f"), Err(Fault::Exists));
    assert_eq!(r("f", "F"), Err(Fault::Exists));
    assert_eq!(r("f", "../f"), Err(Fault::AccessDenied));
    assert_eq!(r("f", ".farfold/f"), Err(Fault::NotFound));
    assert_eq!(r(".farfold", "x"), Err(Fault::NotFound));
    assert_eq!(r("f", "no/f"), Err(Fault::NotFound));
    assert_eq!(r("no", "x"), Err(Fault::NotFound));
    assert_eq!(fs::read(ra.join("f")).unwrap(), b"cloud");
    // A file that a program changes now stays.
    let e = a.edit("f").unwrap();
    e.write(&a, Some(0), b"C").unwrap();
    assert_eq!(r("f", "g"), Err(Fault::Busy));
    a.close(&e).unwrap();
    r("f", "g").unwrap();
    assert_eq!(fs::read(rb.join("g")).unwrap(), b"Cloud");
}

#[test]
fn only_a_computer_with_both_drives_can_move() {
    let m = Mesh::new();
    let key = iroh::SecretKey::generate();
    let l = m.link(&key, "cloud");
    l.pair(&m.invite("cloud", 1), "pc".into()).unwrap();
    let a = Remote::connect(l).unwrap().0;
    let there = Remote::new(m.link(&key, "private"));
    let go = |link| a.move_to("f", &there, "g", link);
    assert_eq!((go(false), go(true)), (Err(Fault::NoAccess), Err(Fault::NoAccess)));
    let set = |f: &dyn Fn(&mut state::Server)| { m.dir().change_server(|s| { f(s); Ok(()) }).unwrap(); std::thread::sleep(Duration::from_millis(1200)); };
    set(&|s| { s.devices[0].shares.insert("private".into(), Some(state::Access::Read)); });
    assert_eq!((go(false), go(true)), (Err(Fault::ReadOnly), Err(Fault::ReadOnly)));
    set(&|s| {
        s.devices[0].shares.insert("private".into(), Some(state::Access::Write));
        s.shares.get_mut("private").unwrap().lock = Some(crate::lock::Lock::new("correct horse", 60).unwrap());
    });
    assert!(matches!(go(false), Err(Fault::Io(e)) if e.contains("locked")));
    // The first drive still works.
    assert!(a.stat("f").is_ok());
    set(&|s| s.shares.get_mut("private").unwrap().lock = None);
    go(true).unwrap();
    assert_eq!(a.places("f").unwrap(), [("private".to_string(), "g".to_string())]);
    // Without access to a drive, not even its name shows.
    set(&|s| { s.devices[0].shares.insert("private".into(), None); });
    assert_eq!(a.places("f").unwrap(), []);
    // And only one that can write moves something away.
    set(&|s| { s.devices[0].shares.insert("private".into(), Some(state::Access::Write)); s.devices[0].shares.insert("cloud".into(), Some(state::Access::Read)); });
    assert_eq!(a.move_to("f", &there, "h", false), Err(Fault::ReadOnly));
    assert_eq!((a.purge(vec![], true), a.trash().unwrap().1), (Err(Fault::ReadOnly), 0));
}

#[test]
fn a_file_in_two_drives_is_one_file() {
    let m = Mesh::new();
    let (a, b) = two_drives(&m);
    let (ra, rb) = (m.t.path().join("cloud"), m.t.path().join("private"));
    let same = |x: &str, y: &str, d: &[u8]| {
        assert_eq!(fs::read(ra.join(x)).unwrap(), d, "{x}");
        assert_eq!(fs::read(rb.join(y)).unwrap(), d, "{y}");
        assert_eq!(ino(&ra.join(x)), ino(&rb.join(y)));
    };
    b.make_dir("d").unwrap();
    crate::act::move_to(&a, "f", &b, "d/g", true).unwrap();
    same("f", "d/g", b"cloud");
    assert_eq!(a.remote().places("f").unwrap(), [("private".into(), "d/g".into())]);
    // A change on each side.
    write(&a, "f", b"from a");
    same("f", "d/g", b"from a");
    // The computers with the other drive hear of it.
    soon(|| b.stat("d/g").unwrap().size == 6);
    write(&b, "d/g", b"and from b");
    same("f", "d/g", b"and from b");
    // New names, of the file and of its folder.
    b.rename("d", "e", false).unwrap();
    a.rename("f", "h", false).unwrap();
    write(&a, "h", b"after the names");
    same("h", "e/g", b"after the names");
    // The ways in which programs save: a new file over the old one, and with a backup that goes away.
    write(&a, "tmp", b"saved over it");
    a.rename("tmp", "h", true).unwrap();
    same("h", "e/g", b"saved over it");
    write(&b, "e/new", b"saved like Word");
    b.rename("e/g", "e/~old", false).unwrap();
    b.rename("e/new", "e/g", false).unwrap();
    b.remove("e/~old", false).unwrap();
    same("h", "e/g", b"saved like Word");
    // A large file changes in its place.
    let big = bytes(20 << 20);
    write(&a, "h", &big);
    let e = b.edit("e/g").unwrap();
    e.write(&b, Some(5), b"middle").unwrap();
    b.close(&e).unwrap();
    let mut want = big.clone();
    want[5..11].copy_from_slice(b"middle");
    same("h", "e/g", &want);
    // One place moves to the other drive: two names in one drive.
    crate::act::move_to(&a, "h", &b, "i", false).unwrap();
    write(&b, "i", b"both here");
    assert_eq!((fs::read(rb.join("i")).unwrap(), fs::read(rb.join("e/g")).unwrap()), (b"both here".to_vec(), b"both here".to_vec()));
    // One name over the other one: one stays.
    b.rename("i", "e/g", true).unwrap();
    assert!(!rb.join("i").exists());
    assert_eq!((fs::read(rb.join("e/g")).unwrap(), b.remote().places("e/g").unwrap()), (b"both here".to_vec(), vec![]));
    // Nothing is left over.
    assert_eq!((fs::read_dir(ra.join(".farfold/new")).unwrap().count(), fs::read_dir(rb.join(".farfold/new")).unwrap().count()), (0, 0));
}

#[test]
fn two_changes_of_a_file_in_two_drives_both_stay() {
    let m = Mesh::new();
    let (a, b) = two_drives(&m);
    crate::act::move_to(&a, "f", &b, "g", true).unwrap();
    let (x, y) = (a.edit("f").unwrap(), b.edit("g").unwrap());
    // Programs that write the whole file again.
    for (e, v, d) in [(&x, &a, b"Aloud"), (&y, &b, b"Bloud")] {
        e.resize(v, 0).unwrap();
        e.write(v, Some(0), d).unwrap();
    }
    a.close(&x).unwrap();
    b.close(&y).unwrap();
    let rb = m.t.path().join("private");
    assert_eq!((fs::read(m.t.path().join("cloud/f")).unwrap(), fs::read(rb.join("g")).unwrap()), (b"Aloud".to_vec(), b"Aloud".to_vec()));
    assert!(fs::read_dir(&rb).unwrap().any(|e| { let e = e.unwrap(); e.file_name().to_str().unwrap().starts_with("g (from ") && fs::read(e.path()).unwrap() == b"Bloud" }));
}

/// The server stops after one place has the new file, and before the other one has it.
#[test]
fn a_crash_between_two_places() {
    let m = Mesh::new();
    let (a, b) = two_drives(&m);
    crate::act::move_to(&a, "f", &b, "g", true).unwrap();
    drop((a, b));
    let (ra, rb) = (m.t.path().join("cloud"), m.t.path().join("private"));
    let s = Share::new(&ra, None).unwrap();
    s.plan_spread(&s.group("f").unwrap(), "f", ino(&ra.join("f"))).unwrap();
    fs::write(ra.join("n"), "new").unwrap();
    fs::rename(ra.join("n"), ra.join("f")).unwrap();
    assert_eq!(fs::read(rb.join("g")).unwrap(), b"cloud");
    let dir = m.dir();
    let Mesh { t, net, _serving, .. } = m;
    drop(_serving);
    let again = start(&net, dir).unwrap();
    let r = Remote::new(again.own()("cloud"));
    r.stat("f").unwrap();
    soon(|| fs::read(rb.join("g")).unwrap() == b"new");
    drop(t);
}

#[test]
fn each_drive_has_its_trash() {
    let m = Mesh::new();
    let (a, b) = two_drives(&m);
    let (ra, rb) = (m.t.path().join("cloud"), m.t.path().join("private"));
    a.make_dir("d").unwrap();
    a.make_dir("d/e").unwrap();
    // Old enough that it is not only a file of a moment.
    fs::write(ra.join("d/e/x"), "x of a").unwrap();
    crate::act::move_to(&a, "d/e/x", &b, "x", true).unwrap();
    crate::act::remove(&a, "d").unwrap();
    // The other place still has it, and a change there is no change of the trash.
    assert_eq!(fs::read(rb.join("x")).unwrap(), b"x of a");
    let (l, n, size) = a.remote().trash().unwrap();
    assert_eq!((l.len(), n, size, l[0].path.as_str()), (1, 1, 6, "d/e/x"));
    assert_eq!(b.remote().trash().unwrap().1, 0);
    // Back, with its folders, out of the trash, and still one file.
    let id = l[0].id.clone();
    assert_eq!(a.remote().restore(&id).unwrap(), "d/e/x");
    assert_eq!(a.remote().trash().unwrap().1, 0);
    assert_eq!(a.remote().restore(&id), Err(Fault::NotFound));
    write(&b, "x", b"changed in b");
    assert_eq!(fs::read(ra.join("d/e/x")).unwrap(), b"changed in b");
    // Deleted in both, and gone for ever in one: the other trash has it.
    fs::File::options().write(true).open(rb.join("x")).unwrap().set_modified(std::time::SystemTime::now() - Duration::from_secs(3600)).unwrap();
    a.remove("d/e/x", false).unwrap();
    b.remove("x", false).unwrap();
    a.remote().purge(vec!["other".into()], false).unwrap();
    assert_eq!(a.remote().trash().unwrap().1, 1);
    a.remote().purge(vec![], true).unwrap();
    assert_eq!((a.remote().trash().unwrap().1, b.remote().trash().unwrap().1), (0, 1));
    let id = b.remote().trash().unwrap().0[0].id.clone();
    // The name is in use again: both stay.
    fs::write(rb.join("x"), "another").unwrap();
    let back = b.remote().restore(&id).unwrap();
    assert!(back.starts_with("x (from deleted files"), "{back}");
    assert_eq!((fs::read(rb.join("x")).unwrap(), fs::read(rb.join(back)).unwrap()), (b"another".to_vec(), b"changed in b".to_vec()));
}

/// The page of a computer that shares: who has access. It has its own door, with the same rules.
#[test]
fn the_page_of_the_shares() {
    use serde_json::{Value, json};
    use std::io::{Read, Write};
    let m = Mesh::new();
    let dir = m.dir();
    dir.change_server(|s| { s.shares.get_mut("private").unwrap().private = true; s.shares.get_mut("cloud").unwrap().lock = Some(crate::lock::Lock::new("correct horse", 60)?); Ok(()) }).unwrap();
    let _door = crate::control::start_server(&dir, Box::new(m._serving.own())).unwrap();
    let door: crate::control::Door = dir.read("server-control.json").unwrap();
    let here = format!("127.0.0.1:{}", door.port);
    let raw = |what: &str, more: &str, q: &Value| {
        let mut s = std::net::TcpStream::connect(("127.0.0.1", door.port)).unwrap();
        let q = q.to_string();
        write!(s, "POST /api/{what} HTTP/1.0\r\n{more}\r\nContent-Length: {}\r\n\r\n{q}", q.len()).unwrap();
        let mut b = String::new();
        s.read_to_string(&mut b).unwrap();
        let (head, body) = b.split_once("\r\n\r\n").unwrap();
        (head.split(' ').nth(1).unwrap().to_string(), serde_json::from_str::<Value>(body).unwrap())
    };
    let ask = |what: &str, q: Value| raw(what, &format!("Host: {here}\r\nX-Farfold-Key: {}", door.key), &q);
    let link = |t: &Value| (Ticket::parse(t["invite"].as_str().unwrap()).unwrap(), iroh::SecretKey::generate());
    // Nothing without the key, and nothing for another web page that has it.
    let invite = json!({ "all": true, "shares": [], "access": "write", "hours": 1 });
    for what in ["status", "code", "share/invite", "share/allow", "share/remove", "share/cancel"] {
        for more in [
            format!("Host: {here}"),
            format!("Host: {here}\r\nX-Farfold-Key: {}", &door.key[1..]),
            format!("Host: evil.example\r\nX-Farfold-Key: {}", door.key),
            format!("Host: {here}\r\nX-Farfold-Key: {}\r\nOrigin: http://evil.example", door.key),
            format!("Host: {here}\r\nX-Farfold-Key: {}\r\nOrigin: null", door.key),
        ] {
            assert_eq!(raw(what, &more, &invite).0, "403", "{what} {more}");
        }
    }
    assert!(dir.server().unwrap().invites.is_empty());
    assert_eq!(raw("status", &format!("Host: {here}\r\nX-Farfold-Key: {}\r\nOrigin: http://{here}", door.key), &Value::Null).0, "200");
    // An invite that does not say what it is for is a mistake, not one for all.
    for q in [json!({ "shares": [], "access": "write", "hours": 1 }), json!({ "all": true, "shares": ["cloud"], "access": "write", "hours": 1 }), json!({ "all": true, "shares": [], "access": "none", "hours": 1 }), json!({ "shares": ["nothing"], "access": "read", "hours": 1 }), json!({ "all": true, "shares": [], "access": "write", "hours": 9999 })] {
        assert_eq!(ask("share/invite", q.clone()).0, "400", "{q}");
    }
    assert!(dir.server().unwrap().invites.is_empty());
    // One that is taken back does not work. The other one works.
    let gone = ask("share/invite", invite.clone()).1;
    let id = ask("status", Value::Null).1["sharing"]["invites"][0]["id"].clone();
    assert_eq!(ask("share/cancel", json!({ "invite": id })).0, "200");
    assert_eq!(ask("share/cancel", json!({ "invite": id })).0, "400");
    let (t, k) = link(&gone);
    assert!(m.link(&k, "cloud").pair(&t, "a".into()).is_err());
    let (t, k) = link(&ask("share/invite", json!({ "shares": ["private"], "access": "read", "hours": 1 })).1);
    let l = m.link(&k, "private");
    l.pair(&t, "a".into()).unwrap();
    let r = Remote::connect(l).unwrap().0;
    assert!(r.stat("f").is_ok());
    dir.write(crate::SERVER_STATUS, &[k.public()]).unwrap();
    soon(|| ask("status", Value::Null).1["sharing"]["shares"][0]["disk"]["total"].as_u64().is_some_and(|n| n > 0));
    let s = ask("status", Value::Null).1;
    assert_eq!((&s["only_shares"], &s["sharing"]["runs"], &s["sharing"]["invites"]), (&json!(true), &json!(true), &json!([])));
    let c = &s["sharing"]["computers"][0];
    assert_eq!((&c["name"], &c["here"], &c["later"], &c["access"]), (&json!("a"), &json!(true), &Value::Null, &json!({ "cloud": null, "private": "read" })));
    let f = &s["sharing"]["shares"];
    assert_eq!((&f[0]["name"], &f[0]["password"], &f[0]["private"], &f[1]["private"]), (&json!("cloud"), &json!(true), &json!(false), &json!(true)));
    let saved = dir.server().unwrap();
    let secret = serde_json::to_value(saved.shares["cloud"].lock.as_ref().unwrap()).unwrap();
    assert!(!s.to_string().contains(&saved.shares["cloud"].seal) && secret.as_object().unwrap().values().filter_map(|v| v.as_str()).all(|v| !s.to_string().contains(v)));
    // Later folders are not the ones of today.
    let id = c["id"].clone();
    assert_eq!(ask("share/allow", json!({ "computer": id, "later": true, "access": "write" })).0, "200");
    let access = |n: &str| ask("status", Value::Null).1["sharing"]["computers"][0]["access"][n].clone();
    assert_eq!((access("cloud"), access("private")), (Value::Null, json!("read")));
    dir.change_server(|s| { s.shares.insert("new".into(), state::Folder::new(m.t.path().join("cloud"))); Ok(()) }).unwrap();
    assert_eq!(access("new"), json!("write"));
    for q in [json!({ "computer": id, "share": "private" }), json!({ "computer": id, "access": "write" }), json!({ "computer": id, "share": "private", "access": "all" }), json!({ "computer": "b", "share": "private", "access": "write" })] {
        assert_eq!(ask("share/allow", q.clone()).0, "400", "{q}");
    }
    assert_eq!(access("private"), json!("read"));
    assert_eq!(ask("share/allow", json!({ "computer": id, "share": "private", "access": "none" })).0, "200");
    soon(|| r.stat("f") == Err(Fault::NoAccess));
    assert_eq!(ask("share/remove", json!({ "computer": id })).0, "200");
    assert!(dir.server().unwrap().devices.is_empty());
    // With a password, the page works through a tunnel: another port, and a name that is allowed.
    assert_eq!(raw("door", &format!("Host: {here}"), &Value::Null).1, json!({ "password": false }));
    let sign = |host: &str, p: &str| raw("signin", &format!("Host: {host}"), &json!({ "password": p }));
    assert_eq!(sign(&here, "").0, "400");
    assert!(crate::control::set_password(&dir, Some("short")).is_err());
    crate::control::set_password(&dir, Some("open the page")).unwrap();
    assert_eq!(raw("door", &format!("Host: {here}"), &Value::Null).1, json!({ "password": true }));
    assert_eq!((sign("files.example", "open the page").0.as_str(), sign(&here, "Open the page").0.as_str()), ("403", "400"));
    assert!(crate::control::change_name(&dir, "http://a", true).is_err());
    crate::control::change_name(&dir, "Files.example", true).unwrap();
    let key = sign("files.example", "open the page").1["key"].as_str().unwrap().to_string();
    let with = |more: &str| raw("status", &format!("X-Farfold-Key: {key}\r\n{more}"), &Value::Null).0;
    for ok in ["Host: files.example", "Host: localhost:9999", "Host: files.example\r\nOrigin: https://files.example"] {
        assert_eq!(with(ok), "200", "{ok}");
    }
    for no in ["Host: files.example.evil", "Host: files.example\r\nOrigin: https://evil.example", "Host: localhost:9999\r\nOrigin: http://localhost:8000", "Host: "] {
        assert_eq!(with(no), "403", "{no}");
    }
    let file = fs::read_to_string(dir.path("page.json")).unwrap();
    assert!(!file.contains(&key) && !file.contains("open the page"));
    // The hash in the file is no key.
    let saved: Value = serde_json::from_str(&file).unwrap();
    assert_eq!(raw("status", &format!("Host: {here}\r\nX-Farfold-Key: {}", saved["open"][0][0].as_str().unwrap()), &Value::Null).0, "403");
    // Signing out, a new password, and an old key.
    let key2 = sign(&here, "open the page").1["key"].as_str().unwrap().to_string();
    assert_eq!(raw("signout", &format!("Host: {here}\r\nX-Farfold-Key: {key2}"), &Value::Null).0, "200");
    assert_eq!((raw("status", &format!("Host: {here}\r\nX-Farfold-Key: {key2}"), &Value::Null).0.as_str(), with("Host: files.example").as_str()), ("403", "200"));
    crate::control::set_password(&dir, Some("another page")).unwrap();
    assert_eq!(with("Host: files.example"), "403");
    // Many guesses get slow. The way with `farfold ui` still works.
    let last = (0..6).map(|_| sign(&here, "wrong one").1.to_string()).last().unwrap();
    assert!(last.contains("Try again in"), "{last}");
    assert_eq!(ask("status", Value::Null).0, "200");
    // This door has no settings of drives.
    for what in ["space", "join", "keep", "unkeep", "open", "forget", "direct", "allow", "auto"] {
        assert_eq!(ask(what, json!({ "path": "f", "gb": 1, "invite": "x", "on": true, "program": "x", "server": "x" })), ("400".into(), json!({ "error": "this page is only for the shares of this computer" })), "{what}");
    }
    // And a share with a lock is shut.
    for what in ["list", "remove", "mkdir", "text"] {
        assert_eq!(ask(what, json!({ "drive": "cloud", "path": "f", "gb": 1, "invite": "x", "password": "correct horse" })).0, "400", "{what}");
    }
    assert!(!dir.path("client.json").exists());
    assert_eq!(ask("share/other", Value::Null).0, "404");
}

/// What the web page does: files, old versions, and folders that stay here.
#[test]
fn the_page_shows_files_and_old_versions() {
    use std::io::{Read, Write};
    let t = Two::new();
    let dir = &t.dirs[0];
    let ask = |what: &str, q: serde_json::Value| crate::control::call(dir, what, &q);
    let get = |url: &str| {
        let door: crate::control::Door = dir.read("control.json").unwrap();
        let mut s = std::net::TcpStream::connect(("127.0.0.1", door.port)).unwrap();
        write!(s, "GET {url} HTTP/1.0\r\nHost: localhost:{}\r\n\r\n", door.port).unwrap();
        let mut b = vec![];
        s.read_to_end(&mut b).unwrap();
        let i = b.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        (String::from_utf8(b[..i].to_vec()).unwrap(), b[i + 4..].to_vec())
    };
    let data = bytes(3_000_000);
    fs::create_dir(t.a.join("d")).unwrap();
    fs::write(t.a.join("d/pl\u{e4}n <b>.txt"), &data).unwrap();
    // Not from this computer: files that a program makes and deletes at once are not kept.
    fs::write(t.real().join("d/gone"), "old").unwrap();
    soon(|| fs::read_to_string(t.a.join("d/gone")).is_ok_and(|b| b == "old"));
    fs::remove_file(t.a.join("d/gone")).unwrap();
    let l = ask("list", serde_json::json!({ "drive": "cloud", "path": "d" })).unwrap();
    assert_eq!(l["entries"].as_array().unwrap().len(), 1);
    assert_eq!((l["entries"][0]["size"].as_u64(), l["entries"][0]["here"].as_u64()), (Some(3_000_000), Some(2)));
    assert!(ask("list", serde_json::json!({ "drive": "cloud", "path": "../x" })).is_err());
    // A file: with a code that works one time.
    let code = ask("ticket", serde_json::json!({ "drive": "cloud", "path": "d/pl\u{e4}n <b>.txt" })).unwrap()["code"].as_str().unwrap().to_string();
    let (head, body) = get(&format!("/file/{code}"));
    assert!(body == data && head.contains("attachment; filename*=UTF-8''pl%C3%A4n%20%3Cb%3E.txt") && head.contains("nosniff"));
    assert!(get(&format!("/file/{code}")).0.contains(" 404 "));
    assert!(get("/").0.contains("default-src 'none'"));
    // The page gets its key one time.
    let code = ask("code", serde_json::Value::Null).unwrap()["code"].clone();
    assert!(ask("enter", serde_json::json!({ "code": code })).unwrap()["key"].is_string());
    assert!(ask("enter", serde_json::json!({ "code": code })).is_err());
    // A deleted file comes back.
    let old = ask("old", serde_json::json!({ "drive": "cloud", "path": "d" })).unwrap();
    let gone = old["old"].as_array().unwrap().iter().find(|o| o["path"] == "d/gone").unwrap();
    assert_eq!(gone["why"], "deleted");
    assert_eq!(ask("restore", serde_json::json!({ "drive": "cloud", "id": gone["id"] })).unwrap()["path"], "d/gone");
    soon(|| fs::read_to_string(t.a.join("d/gone")).is_ok_and(|b| b == "old"));
    // Keep, and the status with it.
    ask("keep", serde_json::json!({ "drive": "cloud", "path": "d" })).unwrap();
    let s = ask("status", serde_json::Value::Null).unwrap();
    assert_eq!(s["drives"][0]["keep"][0], "d");
    assert!(!s.to_string().contains("seal"));
    // This computer shares nothing, so its page cannot make an invite.
    assert!(s["sharing"]["shares"].is_null() && s["only_shares"].is_null());
    assert!(ask("share/invite", serde_json::json!({ "all": true, "shares": [], "access": "write", "hours": 1 })).is_err());
    assert!(!dir.path("server.json").exists() && !dir.path("server.key").exists());
    ask("unkeep", serde_json::json!({ "drive": "cloud", "path": "d" })).unwrap();
}

/// Pictures, parts of videos, uploads, and changes from the web page.
#[test]
fn the_page_previews_and_changes_files() {
    use std::io::{Read, Write};
    let t = Two::new();
    let dir = &t.dirs[0];
    let ask = |what: &str, q: serde_json::Value| crate::control::call(dir, what, &q);
    let door: crate::control::Door = dir.read("control.json").unwrap();
    let raw = |head: &str, body: &[u8]| {
        let mut s = std::net::TcpStream::connect(("127.0.0.1", door.port)).unwrap();
        s.write_all(format!("{head}\r\nHost: localhost:{}\r\nX-Farfold-Key: {}\r\n", door.port, door.key).as_bytes()).unwrap();
        s.write_all(if head.starts_with("GET") { "\r\n".into() } else { format!("Content-Length: {}\r\n\r\n", body.len()) }.as_bytes()).unwrap();
        s.write_all(body).unwrap();
        let mut b = vec![];
        s.read_to_end(&mut b).unwrap();
        let i = b.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        (String::from_utf8(b[..i].to_vec()).unwrap(), b[i + 4..].to_vec())
    };
    let real = |p: &str| fs::read(t.real().join(p)).ok();
    // Uploads. The name can have anything in it.
    let up = |path: &str, replace: bool, data: &[u8]| {
        let q: String = serde_json::json!({ "drive": "cloud", "path": path, "replace": replace }).to_string().bytes().map(|b| format!("%{b:02X}")).collect();
        raw(&format!("PUT /api/upload?q={q} HTTP/1.0"), data)
    };
    let data = bytes(3_000_000);
    ask("mkdir", serde_json::json!({ "drive": "cloud", "path": "v" })).unwrap();
    assert!(up("v/\u{fc} & 100%.mp4", false, &data).0.contains(" 200 "));
    assert!(real("v/\u{fc} & 100%.mp4").unwrap() == data);
    let (head, body) = up("v/\u{fc} & 100%.mp4", false, b"x");
    assert!(head.contains(" 400 ") && String::from_utf8_lossy(&body).contains("exists already"));
    assert!(up("v/note.txt", false, b"one").0.contains(" 200 ") && up("v/note.txt", true, b"two").0.contains(" 200 "));
    assert_eq!(real("v/note.txt").unwrap(), b"two");
    assert!(up("../out", false, b"x").0.contains(" 400 ") && up(".farfold/x", false, b"x").0.contains(" 400 "));
    // Half an upload leaves nothing.
    {
        let q: String = r#"{"drive":"cloud","path":"v/half"}"#.bytes().map(|b| format!("%{b:02X}")).collect();
        let mut s = std::net::TcpStream::connect(("127.0.0.1", door.port)).unwrap();
        write!(s, "PUT /api/upload?q={q} HTTP/1.0\r\nHost: localhost:{}\r\nX-Farfold-Key: {}\r\nContent-Length: 5000000\r\n\r\n", door.port, door.key).unwrap();
        s.write_all(&data[..2_000_000]).unwrap();
    }
    std::thread::sleep(Duration::from_secs(1));
    soon(|| fs::read_dir(t.real().join("v")).unwrap().count() == 2);
    // A video asks for parts, many times.
    let show = |path: &str| ask("ticket", serde_json::json!({ "drive": "cloud", "path": path, "show": true })).unwrap()["code"].as_str().unwrap().to_string();
    let c = show("v/\u{fc} & 100%.mp4");
    let (head, body) = raw(&format!("GET /view/{c} HTTP/1.0\r\nRange: bytes=1000000-1000009"), b"");
    assert!(head.contains(" 206 ") && head.contains("bytes 1000000-1000009/3000000") && head.contains("sandbox") && body == data[1_000_000..1_000_010]);
    assert!(raw(&format!("GET /view/{c} HTTP/1.0\r\nRange: bytes=-5"), b"").1 == data[2_999_995..]);
    assert!(raw(&format!("GET /view/{c} HTTP/1.0"), b"").1 == data);
    // A page in the drive must not open as a page of farfold.
    assert!(up("v/evil.html", false, b"<script>1</script>").0.contains(" 200 "));
    assert!(raw(&format!("GET /view/{} HTTP/1.0", show("v/evil.html")), b"").0.contains(" 404 "));
    assert_eq!(ask("text", serde_json::json!({ "drive": "cloud", "path": "v/note.txt" })).unwrap()["text"], "two");
    // A large photo gives its small picture without the rest of the file.
    let mut photo = b"\xff\xd8".to_vec();
    let mut small = std::io::Cursor::new(vec![]);
    image::DynamicImage::new_rgb8(160, 120).write_to(&mut small, image::ImageFormat::Jpeg).unwrap();
    let small = small.into_inner();
    let mut tiff = b"II*\0\x08\0\0\0\0\0\x0e\0\0\0\x03\0".to_vec();
    for (tag, v) in [(0x0103u16, 6u32), (0x0201, 56), (0x0202, small.len() as u32)] {
        tiff.extend(tag.to_le_bytes());
        tiff.extend([4, 0, 1, 0, 0, 0]);
        tiff.extend(v.to_le_bytes());
    }
    tiff.extend([0; 4]);
    assert_eq!(tiff.len(), 56);
    tiff.extend(&small);
    photo.extend([0xff, 0xe1]);
    photo.extend((tiff.len() as u16 + 8).to_be_bytes());
    photo.extend(b"Exif\0\0");
    photo.extend(&tiff);
    photo.extend(bytes(6_000_000));
    fs::write(t.real().join("v/photo.JPG"), &photo).unwrap();
    let thumb = |p: &str| raw("POST /api/thumb HTTP/1.0", serde_json::json!({ "drive": "cloud", "path": p }).to_string().as_bytes());
    soon(|| t.a.join("v/photo.JPG").exists());
    let (head, body) = thumb("v/photo.JPG");
    assert!(head.contains("image/jpeg") && image::load_from_memory(&body).unwrap().width() == 160);
    let here = |n: &str| ask("list", serde_json::json!({ "drive": "cloud", "path": "v" })).unwrap()["entries"].as_array().unwrap().iter().find(|e| e["name"] == n).unwrap()["here"].as_u64();
    soon(|| here("photo.JPG") == Some(1));
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(here("photo.JPG"), Some(1), "only its start may be here");
    assert!(thumb("v/note.txt").0.contains(" 204 "));
    // The server makes a small picture of a photo without one, when it comes from a computer.
    let mut big = std::io::Cursor::new(vec![]);
    image::DynamicImage::new_rgb8(1500, 1000).write_to(&mut big, image::ImageFormat::Png).unwrap();
    let mut big = big.into_inner();
    big.extend(bytes(3_000_000));
    fs::write(t.a.join("v/new.png"), &big).unwrap();
    let small = t.real().join(".farfold/small");
    let count = || fs::read_dir(&small).map_or(0, |d| d.count());
    soon(|| count() == 1);
    let r = remote(&share(&t.real()));
    let v = r.stat("v/new.png").unwrap().version;
    assert_eq!(image::load_from_memory(&r.small("v/new.png", v).unwrap()).unwrap().width(), 360);
    assert!(r.small("v/photo.JPG", r.stat("v/photo.JPG").unwrap().version).unwrap().is_empty());
    assert_eq!(r.small("v/new.png", FileVersion([1; 16])), Err(Fault::Stale));
    // A new name keeps it. Without the file, it goes too.
    sh(&t.a, "mv v/new.png v/newer.PNG");
    assert!(thumb("v/newer.PNG").0.contains("image/jpeg") && count() == 1);
    sh(&t.a, "rm v/newer.PNG");
    soon(|| count() == 0);
    // Search, rename, delete.
    let l = ask("search", serde_json::json!({ "drive": "cloud", "path": "", "text": "PHOTO" })).unwrap();
    assert_eq!((l["entries"].as_array().unwrap().len(), l["entries"][0]["at"].as_str()), (1, Some("v/photo.JPG")));
    ask("rename", serde_json::json!({ "drive": "cloud", "path": "v/note.txt", "to": "v/new.txt" })).unwrap();
    assert!(ask("rename", serde_json::json!({ "drive": "cloud", "path": "v/new.txt", "to": "v/photo.JPG" })).is_err());
    assert_eq!(real("v/new.txt").unwrap(), b"two");
    assert!(ask("remove", serde_json::json!({ "drive": "cloud", "path": "" })).is_err());
    ask("remove", serde_json::json!({ "drive": "cloud", "path": "v" })).unwrap();
    assert!(!t.real().join("v").exists() && t.real().join("f").exists());
}

/// The door for the Mac, with a client that asks as macOS does.
mod mac {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpStream;
    struct C(TcpStream, u32, u32);
    fn b(d: &[u8]) -> Vec<u8> {
        let mut o = (d.len() as u32).to_be_bytes().to_vec();
        o.extend(d);
        o.resize(o.len().next_multiple_of(4), 0);
        o
    }
    fn n(l: &[u32]) -> Vec<u8> {
        l.iter().flat_map(|n| n.to_be_bytes()).collect()
    }
    impl C {
        /// The status, and the rest of the answer.
        fn ask(&mut self, program: u32, what: u32, parts: &[Vec<u8>]) -> (u32, Vec<u8>) {
            self.1 += 1;
            let who = [n(&[0]), b(b"mac"), n(&[self.2, 20, 0])].concat();
            let q = [n(&[self.1, 0, 2, program, 3, what, 1]), b(&who), n(&[0, 0]), parts.concat()].concat();
            self.0.write_all(&n(&[q.len() as u32 | 1 << 31])).unwrap();
            self.0.write_all(&q).unwrap();
            let mut h = [0; 4];
            self.0.read_exact(&mut h).unwrap();
            let mut a = vec![0; (u32::from_be_bytes(h) & 0x7fff_ffff) as usize];
            self.0.read_exact(&mut a).unwrap();
            // Some answers have nothing in them.
            a.resize(a.len().max(28), 0);
            assert_eq!(a[..24], n(&[self.1, 1, 0, 0, 0, 0]), "request {what}");
            (at(&a, 24), a[28..].to_vec())
        }
        fn nfs(&mut self, what: u32, parts: &[Vec<u8>]) -> Result<Vec<u8>, u32> {
            match self.ask(100003, what, parts) {
                (0, a) => Ok(a),
                (e, _) => Err(e),
            }
        }
        fn look(&mut self, dir: &[u8], name: &str) -> Result<Vec<u8>, u32> {
            self.nfs(3, &[b(dir), b(name.as_bytes())]).map(|a| a[4..28].to_vec())
        }
        fn size(&mut self, f: &[u8]) -> u32 {
            at(&self.nfs(1, &[b(f)]).unwrap(), 24)
        }
        fn read(&mut self, f: &[u8], from: u32, len: u32) -> (bool, Vec<u8>) {
            let a = self.nfs(6, &[b(f), n(&[0, from, len])]).unwrap();
            (at(&a, 92) == 1, a[100..100 + at(&a, 96) as usize].to_vec())
        }
        fn write(&mut self, f: &[u8], from: u32, d: &[u8]) -> Result<Vec<u8>, u32> {
            self.nfs(7, &[b(f), n(&[0, from, d.len() as u32, 0]), b(d)])
        }
        fn make(&mut self, dir: &[u8], name: &str, how: u32) -> Result<Vec<u8>, u32> {
            let rest = if how == 2 { n(&[7, 7]) } else { n(&[1, 0o755, 0, 0, 0, 0, 0]) };
            self.nfs(8, &[b(dir), b(name.as_bytes()), n(&[how]), rest]).map(|a| a[8..32].to_vec())
        }
        fn commit(&mut self, f: &[u8]) {
            self.nfs(21, &[b(f), n(&[0, 0, 0])]).unwrap();
        }
    }
    fn at(b: &[u8], i: usize) -> u32 {
        u32::from_be_bytes(b[i..i + 4].try_into().unwrap())
    }

    #[test]
    fn a_mac_uses_the_share() {
        let mut m = Mesh::new();
        let dir = Dir::new(Some(m.t.path().join("mac"))).unwrap();
        let l = m.link(&dir.client_key().unwrap(), "cloud");
        l.pair(&m.invite("cloud", 1), "mac".into()).unwrap();
        let real = m.t.path().join("cloud");
        let v = Vfs::start(crate::client::Remote::connect(l).unwrap().0, None);
        let s = crate::nfs::Server::new(v, "cloud", (501, 20)).unwrap();
        let mut c = C(TcpStream::connect(("127.0.0.1", s.port)).unwrap(), 0, 501);
        // The way in works one time.
        assert_eq!(c.ask(100005, 1, &[b(b"/")]).0, 13);
        let root = c.ask(100005, 1, &[b(s.way.as_bytes())]).1[4..28].to_vec();
        assert_eq!(c.ask(100005, 1, &[b(s.way.as_bytes())]).0, 13);
        let mut wrong = root.clone();
        wrong[3] ^= 1;
        assert_eq!(c.nfs(1, &[b(&wrong)]), Err(70));
        assert_eq!(c.nfs(1, &[b(b"")]), Err(10001));
        let mut other = C(TcpStream::connect(("127.0.0.1", s.port)).unwrap(), 0, 502);
        assert_eq!(other.nfs(1, &[b(&root)]), Err(13));
        for what in [19, 20, 18] {
            c.nfs(what, &[b(&root)]).unwrap();
        }
        // A new file shows its bytes to others after the commit.
        let data = bytes(2_500_000);
        let f = c.make(&root, "New.bin", 2).unwrap();
        assert_eq!(c.make(&root, "New.bin", 2).unwrap(), f, "the same request again");
        assert_eq!(c.make(&root, "new.BIN", 1), Err(17));
        for (i, p) in data.chunks(1 << 20).enumerate() {
            c.write(&f, (i as u32) << 20, p).unwrap();
        }
        assert_eq!((c.size(&f), fs::metadata(real.join("New.bin")).unwrap().len()), (2_500_000, 0));
        assert!(c.read(&f, 1_000_000, 1 << 20) == (false, data[1_000_000..2_048_576].to_vec()));
        c.commit(&f);
        assert!(fs::read(real.join("New.bin")).unwrap() == data);
        assert!(c.read(&f, 2_000_000, 1 << 20) == (true, data[2_000_000..].to_vec()));
        // Upper and lower case.
        assert_eq!(c.look(&root, "NEW.bin").unwrap(), f);
        assert_eq!(c.look(&root, "none"), Err(2));
        // Save as many programs do: a new file takes the place of the old one.
        c.write(&f, 0, b"open again").unwrap();
        c.commit(&f);
        let t = c.make(&root, "tmp", 0).unwrap();
        c.write(&t, 0, b"better").unwrap();
        c.commit(&t);
        c.nfs(14, &[b(&root), b(b"tmp"), b(&root), b(b"New.bin")]).unwrap();
        assert_eq!(fs::read(real.join("New.bin")).unwrap(), b"better");
        assert_eq!(c.read(&t, 0, 100), (true, b"better".to_vec()));
        // The size and the time, without a commit.
        c.nfs(2, &[b(&t), n(&[0, 0, 0, 1, 0, 3, 0, 2, 1_700_000_000, 5, 0])]).unwrap();
        soon(|| fs::read(real.join("New.bin")).unwrap() == b"bet");
        use std::os::unix::fs::MetadataExt;
        soon(|| fs::metadata(real.join("New.bin")).unwrap().mtime() == 1_700_000_000);
        assert_eq!(c.nfs(2, &[b(&t), n(&[0, 1, 0, 0, 0, 0, 0, 0])]), Err(1), "another owner");
        // Folders. A long one needs more than one answer.
        let d = c.nfs(9, &[b(&root), b(b"dir"), n(&[0; 6])]).unwrap()[8..32].to_vec();
        for i in 0..300 {
            fs::write(real.join(format!("dir/a long name of a file {i}")), "x").unwrap();
        }
        c.0.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        soon(|| {
            let (mut from, mut check, mut names, mut asks) = (0u32, vec![0; 8], vec![], 0);
            loop {
                asks += 1;
                let a = c.nfs(17, &[b(&d), n(&[0, from]), check.clone(), n(&[8192, 32768])]).unwrap();
                check = a[88..96].to_vec();
                let mut i = 96;
                while at(&a, i) == 1 {
                    let len = at(&a, i + 12) as usize;
                    names.push(String::from_utf8(a[i + 16..i + 16 + len].to_vec()).unwrap());
                    i += 16 + len.next_multiple_of(4);
                    from = at(&a, i + 4);
                    i += 8;
                    i += if at(&a, i) == 1 { 88 } else { 4 };
                    i += if at(&a, i) == 1 { 32 } else { 4 };
                }
                if at(&a, i + 4) == 1 {
                    break;
                }
            }
            names.len() == 302 && asks > 1 && names[..2] == [".", ".."]
        });
        assert_eq!(c.nfs(16, &[b(&d), n(&[0, 5, 1, 1, 32768])]), Err(10003));
        assert_eq!(c.nfs(13, &[b(&root), b(b"dir")]), Err(66));
        let x = c.look(&d, "a long name of a file 7").unwrap();
        c.nfs(12, &[b(&d), b(b"a long name of a file 7")]).unwrap();
        assert!(c.nfs(1, &[b(&x)]).is_err() && !real.join("dir/a long name of a file 7").exists());
        assert_eq!(c.nfs(10, &[b(&d), b(b"link")]), Err(45));
        // The files that only a Mac makes do not get to the server.
        let x = c.make(&d, "._tag", 1).unwrap();
        c.write(&x, 0, b"red").unwrap();
        c.commit(&x);
        assert_eq!((c.look(&d, "._TAG").unwrap(), c.size(&x), c.read(&x, 1, 9)), (x.clone(), 3, (true, b"ed".to_vec())));
        c.nfs(14, &[b(&d), b(b"._tag"), b(&root), b(b"._other")]).unwrap();
        assert_eq!((c.look(&d, "._tag"), c.look(&root, "._other").unwrap()), (Err(2), x));
        assert!(!real.join("dir/._tag").exists() && !real.join("._other").exists());
        // Some programs write to another name first, and some take it out again.
        let x = c.make(&root, "._x.temp", 1).unwrap();
        c.write(&x, 0, b"blue").unwrap();
        c.nfs(14, &[b(&root), b(b"._x.temp"), b(&root), b(b"normal")]).unwrap();
        assert_eq!(fs::read(real.join("normal")).unwrap(), b"blue");
        c.nfs(14, &[b(&root), b(b"normal"), b(&root), b(b".DS_Store")]).unwrap();
        let x = c.look(&root, ".DS_Store").unwrap();
        assert!(c.read(&x, 0, 9).1 == b"blue" && !real.join("normal").exists() && !real.join(".DS_Store").exists());
        c.look(&root, ".metadata_never_index").unwrap();
        // One from another Mac: nobody sees it, and it does not keep the folder there.
        c.nfs(9, &[b(&root), b(b"old"), n(&[0; 6])]).unwrap();
        fs::write(real.join("old/._y"), "x").unwrap();
        c.nfs(13, &[b(&root), b(b"old")]).unwrap();
        assert!(!real.join("old").exists());
        // A Mac takes accents apart. It is the same file.
        let x = c.make(&root, "u\u{308}ber", 1).unwrap();
        assert_eq!(c.look(&root, "\u{fc}ber").unwrap(), x);
        assert!(real.join("\u{fc}ber").exists());
        // A name from another computer, in a folder where all names are known.
        for i in 0..5 {
            assert_eq!(c.look(&d, &format!("no {i}")), Err(2));
        }
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(c.look(&d, "from others"), Err(2));
        fs::write(real.join("dir/from others"), "x").unwrap();
        soon(|| c.look(&d, "from others").is_ok());
        // The server is away: the Mac hears that it must ask again, and gets the answer later.
        let x = c.make(&root, "slow", 1).unwrap();
        c.write(&x, 0, b"it takes long").unwrap();
        let t = tempfile::tempdir().unwrap();
        let other = start(&Net::Test(MemoryLookup::new()), Dir::new(Some(t.path().into())).unwrap()).unwrap();
        drop(std::mem::replace(&mut m._serving, other));
        let q = [b(&x), n(&[0, 0, 0])];
        assert_eq!(c.nfs(21, &q), Err(10008));
        m._serving = start(&m.net, m.dir()).unwrap();
        soon(|| c.nfs(21, &q) != Err(10008));
        // Without a commit at the end, all is saved too.
        let e = c.make(&root, "last", 1).unwrap();
        c.write(&e, 0, b"the end").unwrap();
        assert!(s.alive());
        c.ask(100005, 3, &[b(b"/")]);
        assert!(!s.alive());
        drop(s);
        assert_eq!(fs::read(real.join("last")).unwrap(), b"the end");
    }
}

// ---- changes ----

/// The server, and two computers with the share `cloud` as a drive.
struct Two {
    m: Mesh,
    a: PathBuf,
    b: PathBuf,
    dirs: Vec<Dir>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    all: Vec<std::thread::JoinHandle<anyhow::Result<()>>>,
}
impl Two {
    fn new() -> Self {
        let m = Mesh::new();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (mut all, mut at, mut dirs) = (vec![], vec![], vec![]);
        for (i, n) in ["pc-a", "pc-b"].iter().enumerate() {
            let dir = Dir::new(Some(m.t.path().join(n))).unwrap();
            let key = dir.client_key().unwrap();
            let l = m.link(&key, "cloud");
            l.pair(&m.invite("cloud", i as u8 + 1), n.to_string()).unwrap();
            drop(l);
            let place = m.t.path().join(format!("drive-{n}"));
            dir.change_client(|c| {
                c.shares.insert("cloud".into(), state::Remote::new(m.id, "cloud", Some(place.clone())));
                Ok(())
            })
            .unwrap();
            let (net, d2, s2) = (m.net.clone(), dir.clone(), stop.clone());
            all.push(std::thread::spawn(move || crate::agent::run(&net, &d2, &s2)));
            soon(|| fs::read(place.join("f")).is_ok());
            at.push(place);
            dirs.push(dir);
        }
        let b = at.pop().unwrap();
        Two { m, a: at.pop().unwrap(), b, dirs, stop, all }
    }
    fn real(&self) -> PathBuf {
        self.m.t.path().join("cloud")
    }
    fn share(&self) -> Share {
        Share::new(&self.real(), None).unwrap()
    }
    /// The server goes away, and all computers know it.
    fn off(&mut self) {
        let t = tempfile::tempdir().unwrap();
        let other = start(&Net::Test(MemoryLookup::new()), Dir::new(Some(t.path().into())).unwrap()).unwrap();
        drop(std::mem::replace(&mut self.m._serving, other));
        std::thread::sleep(Duration::from_secs(5));
    }
    fn on(&mut self) {
        self.m._serving = start(&self.m.net, self.m.dir()).unwrap();
    }
    /// The changes of a computer that wait.
    fn waits(&self, pc: usize) -> bool {
        self.dirs[pc].read::<crate::agent::Status>(crate::agent::STATUS).unwrap().drives["cloud"].notes.iter().any(|n| n.contains("wait for the server"))
    }
}
impl Drop for Two {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        for t in self.all.drain(..) {
            let _ = t.join();
        }
    }
}
#[track_caller]
fn soon(mut ok: impl FnMut() -> bool) {
    let start = Instant::now();
    while !ok() {
        assert!(start.elapsed() < Duration::from_secs(30), "it did not happen");
        std::thread::sleep(Duration::from_millis(50));
    }
}
fn sh(at: &std::path::Path, script: &str) -> String {
    let o = std::process::Command::new("bash").arg("-xeuc").arg(script).current_dir(at).output().unwrap();
    assert!(o.status.success(), "{script}: {}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    String::from_utf8(o.stdout).unwrap()
}

#[test]
fn programs_can_change_files() {
    let t = Two::new();
    sh(&t.a, r#"
        echo one > n.txt; test "$(cat n.txt)" = one
        echo two >> n.txt; test "$(cat n.txt)" = $'one\ntwo'
        mkdir -p d/e; cp /etc/passwd d/e/p; cmp /etc/passwd d/e/p
        mv d x; test ! -e d; cmp /etc/passwd x/e/p
        ! mkdir x 2>/dev/null; ! rmdir x 2>/dev/null
        ! (set -o noclobber; echo no > n.txt) 2>/dev/null
        echo new > t; mv t n.txt; test "$(cat n.txt)" = new
        : > empty; test -f empty; test ! -s empty
        printf abcdef > part; printf XY | dd of=part bs=1 seek=2 conv=notrunc status=none; test "$(cat part)" = abXYef
        truncate -s 3 part; test "$(cat part)" = abX; truncate -s 5 part; test $(stat -c %s part) = 5
        touch -d '2020-01-02 03:04:05.123456789 UTC' part; test "$(stat -c %.9Y part)" = 1577934245.123456789
        printf '#!/bin/sh\necho ran\n' > run; chmod +x run; test "$(./run)" = ran
        echo x > ro; chmod u-x ro; test ! -x ro
        exec 3<>open; echo hidden >&3; rm open; echo more >&3; exec 3>&-; test ! -e open
        sed -i s/new/newer/ n.txt; test "$(cat n.txt)" = newer
        ! echo no > .farfold/x 2>/dev/null; test ! -e .farfold
        ! ls -a | grep -q farfold
        head -c 30000000 /dev/urandom > big; cp big big2; cmp big big2
        python3 - <<'P'
import os, mmap
f = os.open('m', os.O_RDWR | os.O_CREAT); os.ftruncate(f, 10000)
m = mmap.mmap(f, 10000); m[5000:5005] = b'hello'; m.flush(); m.close(); os.close(f)
d = open('m', 'rb').read(); assert len(d) == 10000 and d[5000:5005] == b'hello'
P
    "#);
    // The other computer sees the same, and the files are really there.
    std::thread::sleep(Duration::from_millis(2100));
    sh(&t.b, "test $(cat n.txt) = newer; cmp big big2; test -x run; test ! -e t; cmp /etc/passwd x/e/p");
    sh(&t.real(), "test $(cat n.txt) = newer; cmp big big2; test -z \"$(ls .farfold/new)\"");
    sh(&t.a, "rm -r x big big2");
    assert!(!t.real().join("x").exists());
}

#[test]
fn git_works() {
    let t = Two::new();
    sh(&t.a, r#"
        export GIT_CONFIG_GLOBAL=/dev/null GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@t GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@t
        git init -q r; cd r
        for i in 1 2 3; do for f in $(seq 40); do echo "$i $f $RANDOM" > f$f; done; git add .; git commit -qm $i; done
        git checkout -qb b HEAD~1; echo b > f1; git commit -qam b; git gc -q; git fsck --strict
        test -z "$(git status --porcelain)"; git log --oneline | wc -l
    "#);
    std::thread::sleep(Duration::from_millis(2100));
    sh(&t.b, "cd r; GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=safe.directory GIT_CONFIG_VALUE_0='*' git fsck --strict; test $(cat f1) = b");
}

#[test]
fn two_computers_change_one_file_and_both_stay() {
    use std::io::Write;
    let t = Two::new();
    let mut a = fs::File::options().write(true).truncate(true).open(t.a.join("f")).unwrap();
    let mut b = fs::File::options().write(true).truncate(true).open(t.b.join("f")).unwrap();
    a.write_all(b"from a").unwrap();
    b.write_all(b"from b").unwrap();
    // Nobody sees half of a change.
    assert_eq!(fs::read(t.real().join("f")).unwrap(), b"cloud");
    drop(a);
    drop(b);
    soon(|| fs::read_dir(t.real()).unwrap().count() == 3);
    let mut all: Vec<_> = fs::read_dir(t.real()).unwrap().map(|e| e.unwrap()).filter(|e| e.path().is_file()).map(|e| (e.file_name().into_string().unwrap(), fs::read(e.path()).unwrap())).collect();
    all.sort();
    assert_eq!((all[0].0.as_str(), all[0].1.as_slice()), ("f", b"from a".as_slice()));
    assert!(all[1].0.starts_with("f (from pc-b, ") && all[1].1 == b"from b", "{all:?}");
    // The content from before is there too.
    let old = t.share().old().unwrap();
    assert_eq!((old.len(), old[0].path.as_str(), old[0].size), (1, "f", 5));
    // `status` tells it on the second computer.
    soon(|| t.dirs[1].read::<crate::agent::Status>(crate::agent::STATUS).is_ok_and(|s| s.drives["cloud"].notes.len() == 1));
}

#[test]
fn old_versions_and_deleted_files_come_back() {
    let t = Two::new();
    sh(&t.a, "echo mine > f");
    std::thread::sleep(Duration::from_millis(1100));
    sh(&t.b, "echo theirs > f; rm f");
    let s = t.share();
    let old = s.old().unwrap();
    let all: Vec<_> = old.iter().map(|o| (o.path.as_str(), o.why.as_str(), o.by.as_str())).collect();
    // The last one lived for a moment only, but it is not from the same computer as the one before.
    assert_eq!(all[..2], [("f", "changed", "pc-a"), ("f", "changed", "pc-b")]);
    assert_eq!(s.restore(&old[0].id).unwrap(), "f");
    assert_eq!(fs::read(t.real().join("f")).unwrap(), b"cloud");
    let second = s.restore(&old[1].id).unwrap();
    assert!(second.starts_with("f (from old version"), "{second}");
    assert_eq!(fs::read(t.real().join(second)).unwrap(), b"mine\n");
    assert_eq!(s.prune(0).unwrap(), 0);
    assert_eq!(s.prune(u64::MAX).unwrap(), old.len());
    assert!(s.old().unwrap().is_empty());
}

#[test]
fn a_server_that_starts_again_does_not_lose_a_change() {
    use std::io::Write;
    let mut t = Two::new();
    let mut a = fs::File::options().write(true).truncate(true).open(t.a.join("f")).unwrap();
    a.write_all(&bytes(3_000_000)).unwrap();
    let hidden = t.real().join(".farfold/new");
    soon(|| fs::read_dir(&hidden).is_ok_and(|d| d.flatten().any(|e| e.metadata().is_ok_and(|m| m.len() > 1_000_000))));
    // The server starts again in the middle of the change.
    let state = t.m.dir();
    let tmp = tempfile::tempdir().unwrap();
    let other = start(&Net::Test(MemoryLookup::new()), Dir::new(Some(tmp.path().into())).unwrap()).unwrap();
    drop(std::mem::replace(&mut t.m._serving, other));
    t.m._serving = start(&t.m.net, state).unwrap();
    // Nobody sees half a file. The program does not notice it: this computer has all the bytes.
    soon(|| fs::read(t.b.join("f")).is_ok_and(|b| b == b"cloud"));
    let r = a.write_all(&bytes(3_000_000)).and_then(|_| a.sync_all());
    r.unwrap();
    drop(a);
    soon(|| fs::read(t.real().join("f")).is_ok_and(|b| b == [bytes(3_000_000), bytes(3_000_000)].concat()));
    soon(|| t.share().old().unwrap().iter().any(|o| o.why == "unfinished"));
}

#[test]
fn a_short_break_does_not_break_a_change() {
    use std::io::Write;
    let t = Two::new();
    let want = bytes(40_000_000);
    let mut a = fs::File::create(t.a.join("big")).unwrap();
    for (i, c) in want.chunks(1_000_000).enumerate() {
        a.write_all(c).unwrap();
        if i % 10 == 5 {
            t.m._serving.cut();
        }
    }
    a.sync_all().unwrap();
    drop(a);
    assert!(fs::read(t.real().join("big")).unwrap() == want);
}

#[test]
fn a_reader_cannot_change() {
    let t = Two::new();
    t.m.dir().change_server(|s| {
        for d in &mut s.devices {
            d.shares.insert("cloud".into(), Some(state::Access::Read));
        }
        Ok(())
    }).unwrap();
    std::thread::sleep(Duration::from_millis(1100));
    sh(&t.a, "! echo no > f; ! echo no > g; ! rm f; ! mv f g; ! mkdir d; ! touch f; test $(cat f) = cloud; ls");
    assert_eq!(fs::read(t.real().join("f")).unwrap(), b"cloud");
    // The server itself has a folder there.
    assert_eq!(fs::read_dir(t.real()).unwrap().filter(|e| e.as_ref().unwrap().file_name() != crate::server::OWN).count(), 1);
}

/// The server has a change, but not on its disk, and then its power goes away. It comes back without the
/// change. No computer may forget it before that.
#[test]
fn a_power_cut_of_the_server_loses_no_change() {
    let mut t = Two::new();
    let hold = t.real().join("hold-the-disk");
    // What its disk has after the power cut: the same old file.
    let before = t.m.t.path().join("before");
    fs::hard_link(t.real().join("f"), &before).unwrap();
    sh(&t.a, "ls; cat f");
    t.off();
    let big: Vec<u8> = (0..6_000_000u32).map(|i| (i * 7 % 251) as u8).collect();
    fs::write(t.a.join("big"), &big).unwrap();
    sh(&t.a, "mkdir d; echo small > d/small; echo new > .f.tmp; mv .f.tmp f");
    // No answer about the disk from now on.
    fs::write(&hold, "").unwrap();
    t.on();
    let real = t.real();
    soon(|| fs::read(real.join("big")).is_ok_and(|b| b == big) && real.join("d/small").exists());
    // The status is up to 3 seconds old.
    std::thread::sleep(Duration::from_secs(4));
    assert!(t.waits(0), "it says that all is stored");
    t.off();
    fs::remove_file(real.join("big")).unwrap();
    fs::remove_dir_all(real.join("d")).unwrap();
    fs::rename(&before, real.join("f")).unwrap();
    fs::remove_file(&hold).unwrap();
    t.on();
    soon(|| !t.waits(0));
    assert!(fs::read(real.join("big")).unwrap() == big);
    assert_eq!(fs::read(real.join("d/small")).unwrap(), b"small\n");
    assert_eq!(fs::read(real.join("f")).unwrap(), b"new\n");
    let mut all: Vec<_> = fs::read_dir(&real).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).filter(|n| n != ".farfold").collect();
    all.sort();
    assert_eq!(all, ["big", "d", "f"], "no second copies");
}

/// A program saves, goes on in the same file, and then the server stops. There is only one computer
/// that changes the file, so there must be only one file.
#[test]
fn a_server_that_stops_in_the_middle_makes_no_second_file() {
    let mut t = Two::new();
    let script = r#"
import os, sys
f = open(sys.argv[1], 'w+b', buffering=0); f.write(b'a' * 6000000); os.fsync(f.fileno())
f.seek(1000); f.write(b'b' * 5000000)
print('now', flush=True); sys.stdin.readline()
f.seek(5000); f.write(b'c' * 1000); f.close()
"#;
    let mut p = std::process::Command::new("python3").arg("-c").arg(script).arg(t.a.join("f")).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).spawn().unwrap();
    let mut line = [0; 4];
    std::io::Read::read_exact(p.stdout.as_mut().unwrap(), &mut line).unwrap();
    // The server has a part of the change in the file, with its own time.
    soon(|| fs::read(t.real().join("f")).unwrap()[2000] == b'b');
    t.off();
    std::io::Write::write_all(p.stdin.as_mut().unwrap(), b"\n").unwrap();
    assert!(p.wait().unwrap().success());
    t.on();
    let mut want = vec![b'a'; 6000000];
    want[1000..5001000].fill(b'b');
    want[5000..6000].fill(b'c');
    soon(|| fs::read(t.real().join("f")).unwrap() == want && !t.waits(0));
    let all: Vec<_> = fs::read_dir(t.real()).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).filter(|n| n.contains("from")).collect();
    assert!(all.is_empty(), "{all:?}");
    assert_eq!(fs::read_dir(t.real().join(".farfold/open")).unwrap().count(), 0);
}

/// The changes of one computer wait. It must still see what the others do, and keep its own names.
#[test]
fn changes_of_others_show_while_own_ones_wait() {
    let mut t = Two::new();
    sh(&t.real(), "mkdir d both; echo 1 > d/x; echo 1 > d/gone; echo 1 > d/mine; echo 1 > both/k");
    sh(&t.a, "sleep 1.5; ls -R . >/dev/null; cat d/* both/k >/dev/null");
    t.off();
    sh(&t.a, "echo own > d/mine; echo own > d/new; rm f; mkdir own; echo own > own/o; mv both/k both/k2");
    let rules = t.m.dir();
    let access = |a| {
        rules.change_server(|s| {
            for d in s.devices.iter_mut().filter(|d| d.name == "pc-a") {
                d.shares.insert("cloud".into(), Some(a));
            }
            Ok(())
        }).unwrap();
    };
    // The server is there again, but it does not take the changes yet.
    access(state::Access::Read);
    t.on();
    let sees = |script: &str| soon(|| std::process::Command::new("bash").arg("-euc").arg(script).current_dir(&t.a).stderr(std::process::Stdio::null()).status().unwrap().success());
    sees("test -e d/x");
    std::thread::sleep(Duration::from_secs(3));
    sh(&t.b, "echo other > d/x; echo other > d/y; rm d/gone; mkdir -p deep/er; echo other > deep/er/z; echo other > both/m");
    sees("test $(cat d/x) = other; test $(cat d/y) = other; ! test -e d/gone; test $(cat deep/er/z) = other; test $(cat both/m) = other");
    let own = "test $(cat d/mine) = own; test $(cat d/new) = own; ! test -e f; test $(cat own/o) = own; ! test -e both/k; test $(cat both/k2) = 1; test \"$(LC_ALL=C ls d | tr '\\n' ' ')\" = 'mine new x y '";
    sh(&t.a, own);
    assert!(t.waits(0) && !t.real().join("d/new").exists());
    // A second change of the other one comes also.
    sh(&t.b, "echo again > d/x; rm d/y; echo late > d/w");
    sees("test $(cat d/x) = again; ! test -e d/y; test $(cat d/w) = late");
    access(state::Access::Write);
    soon(|| !t.waits(0) && t.real().join("own/o").exists());
    let end = own.replace("mine new x y", "mine new w x");
    for at in [&t.a, &t.b, &t.real()] {
        soon(|| std::process::Command::new("bash").arg("-euc").arg(&end).current_dir(at).status().unwrap().success());
        sh(at, "test -z \"$(find . -name '*(from*')\"");
    }
}

/// A program looks at the end of a file, and then reads all of it. Windows does it for each file.
#[test]
fn after_a_jump_a_long_read_is_fast_again() {
    let t = tempfile::tempdir().unwrap();
    fs::write(t.path().join("f"), vec![7; 24 << 20]).unwrap();
    let a = share(t.path());
    let vfs = Vfs::new(remote(&a));
    let h = vfs.open("f").unwrap();
    vfs.read(&h, 0, 4096).unwrap();
    vfs.read(&h, (24 << 20) - 4096, 4096).unwrap();
    for i in 0..8 {
        vfs.read(&h, i << 20, 1 << 20).unwrap();
    }
    assert!(vfs.ahead(&h) > 8, "reads only {} ahead", vfs.ahead(&h));
}

/// Random work of two computers, each in its own files, and compared with a normal folder.
#[test]
fn random_work_gives_the_same_as_a_normal_folder() {
    random_work(Two::new(), false);
}

/// The server comes and goes all the time. The programs must not notice it.
#[test]
fn random_work_with_a_bad_connection() {
    let t = Two::new();
    for d in &t.dirs {
        d.change_client(|c| { c.shares.get_mut("cloud").unwrap().keep = vec![String::new()]; Ok(()) }).unwrap();
    }
    std::thread::sleep(Duration::from_secs(2));
    random_work(t, true);
}

fn random_work(mut t: Two, cut: bool) {
    let work = r#"
import os, random, sys, time
why = ''
seed, drive, plain, who = int(sys.argv[1]), sys.argv[2], sys.argv[3], sys.argv[4]
r = random.Random(seed)
os.makedirs(f'{drive}/{who}'); os.makedirs(f'{plain}/{who}')
names = [f'{who}/{n}' for n in 'abcdefgh']
open_files = {}
def both(f):
    global why
    out = []
    for root in (drive, plain):
        try: out.append(f(root))
        except OSError as e: out.append(type(e).__name__); why = repr(e)
    assert out[0] == out[1], (why, time.strftime('%T')) + (step, op, n, str(out[0])[:80], str(out[1])[:80])
def put(root, n, mode, at, d):
    with open(f'{root}/{n}', mode) as f:
        if at is not None: f.seek(at)
        f.write(d)
def get(root, n):
    with open(f'{root}/{n}', 'rb') as f: return f.read()
for step in range(int(sys.argv[5])):
    op, n, m = r.choice(['new', 'new', 'patch', 'add', 'read', 'read', 'move', 'delete', 'cut', 'handle', 'handle', 'list', 'time']), r.choice(names), r.choice(names)
    d = r.randbytes(r.choice([0, 1, 100, 5000, 200000, 1500000]))
    at = r.randrange(0, 2000000)
    if n in open_files and op != 'handle' or m in open_files and op == 'move': continue
    if op == 'new': both(lambda x: put(x, n, 'wb', None, d))
    if op == 'patch': both(lambda x: put(x, n, 'r+b', at, d))
    if op == 'add': both(lambda x: put(x, n, 'ab', None, d))
    if op == 'read': both(lambda x: get(x, n))
    if op == 'move': both(lambda x: os.rename(f'{x}/{n}', f'{x}/{m}'))
    if op == 'delete': both(lambda x: os.unlink(f'{x}/{n}'))
    if op == 'cut': both(lambda x: os.truncate(f'{x}/{n}', at // 2))
    if op == 'time': both(lambda x: (os.utime(f'{x}/{n}', ns=(at, at * 1000)), os.stat(f'{x}/{n}').st_mtime_ns))
    if op == 'list': both(lambda x: sorted((e.name, e.stat().st_size) for e in os.scandir(f'{x}/{who}')))
    if op == 'handle':
        if n not in open_files: open_files[n] = [open(f'{x}/{n}', 'w+b', buffering=0) for x in (drive, plain)]
        fs = open_files[n]
        for f in fs: f.seek(at // 4); f.write(d)
        if r.random() < .3:
            for f in fs: os.fsync(f.fileno())
        got = []
        for f in fs: f.seek(at // 8); got.append(f.read(300000))
        assert got[0] == got[1], (step, 'handle', n)
        if r.random() < .5:
            for f in open_files.pop(n): f.close()
for fs in open_files.values():
    for f in fs: f.close()
for n in names: op = 'end'; both(lambda x: get(x, n))
"#;
    let plain = t.m.t.path().join("plain");
    let script = t.m.t.path().join("work.py");
    fs::write(&script, work).unwrap();
    let seed = std::env::var("SEED").ok().and_then(|s| s.parse().ok()).unwrap_or(1u32);
    let run: Vec<_> = [(&t.a, "a", seed), (&t.b, "b", seed + 1000)].iter().map(|(d, who, seed)| {
        std::process::Command::new("python3").arg(&script).arg(seed.to_string()).arg(d).arg(&plain).arg(who).arg(if cut { "300" } else { "600" }).stderr(std::process::Stdio::piped()).spawn().unwrap()
    }).collect();
    let mut run = run;
    while cut && run.iter_mut().any(|r| r.try_wait().unwrap().is_none()) {
        std::thread::sleep(Duration::from_millis(1500));
        t.off();
        t.on();
    }
    for r in run {
        let o = r.wait_with_output().unwrap();
        assert!(o.status.success(), "seed {seed}: {}", String::from_utf8_lossy(&o.stderr));
    }
    if cut {
        std::thread::sleep(Duration::from_secs(3));
        soon(|| !t.waits(0) && !t.waits(1));
        // What the server lost with its restarts can be in the list of old versions. Not here.
        let _ = fs::remove_dir_all(t.real().join(".farfold/new"));
    }
    std::thread::sleep(Duration::from_millis(1500));
    for d in [&t.a, &t.b, &t.real()] {
        let o = std::process::Command::new("diff").args(["-r", "-x", ".farfold", "-x", "f"]).arg(d).arg(&plain).output().unwrap();
        assert!(o.status.success(), "seed {seed}: {}", String::from_utf8_lossy(&o.stdout));
    }
    assert!(!t.real().join(".farfold/new").exists() || fs::read_dir(t.real().join(".farfold/new")).unwrap().next().is_none());
    assert!(fs::read_dir(t.real().join("a")).unwrap().all(|e| e.unwrap().file_name().len() == 1), "no double files");
}

#[test]
fn upper_and_lower_case_is_one_file() {
    let t = Two::new();
    sh(&t.a, r#"
        echo one > README.md; test "$(cat readme.md)" = one; test "$(cat Readme.MD)" = one
        echo two > readme.md; test "$(cat README.md)" = two; test "$(ls | grep -ic readme)" = 1; ls | grep -qx README.md
        ! (set -o noclobber; echo x > ReadMe.md) 2>/dev/null
        mkdir Docs; ! mkdir docs 2>/dev/null; echo d > docs/A.txt; test "$(cat DOCS/a.TXT)" = d; ls Docs | grep -qx A.txt
        # Linux: a rename that changes only the case needs two steps. In one step, it changes nothing.
        ! mv README.md README.MD 2>/dev/null; ls | grep -qx README.md
        mv README.md t; mv t README.MD; ls | grep -qx README.MD; test "$(cat README.md)" = two
        echo new > t.tmp; mv t.tmp README.md; test "$(ls | grep -ic readme)" = 1; test "$(cat readme.md)" = new
        mv docs/a.txt docs/B.txt; test "$(ls Docs)" = B.txt; mv Docs t; mv t dOCS; ls | grep -qx dOCS; test "$(cat docs/b.txt)" = d
        rm DOCS/B.TXT; rmdir docs; test ! -e Docs
        echo u > "Ärger.txt"; test "$(cat ärger.txt)" = u; test "$(cat $'a\xcc\x88rger.TXT')" = u
    "#);
    // The server can do it in one step. Windows needs that.
    let r = Remote::connect(t.m.link(&t.dirs[0].client_key().unwrap(), "cloud")).unwrap().0;
    r.change(Request::Rename { op: [1; 16], from: "readme.md".into(), to: "readme.md".into(), replace: false }).unwrap();
    assert!(t.real().join("readme.md").exists() && !t.real().join("README.MD").exists());
    drop(r);
    // Two computers at the same time.
    for i in 0..15 {
        let (a, b) = (t.a.join(format!("New{i}")), t.b.join(format!("NEW{i}")));
        let one = |p: PathBuf| std::thread::spawn(move || fs::File::options().write(true).create_new(true).open(p).is_ok());
        let (a, b) = (one(a), one(b));
        assert!(a.join().unwrap() ^ b.join().unwrap(), "one of the two makes the file");
    }
    // Files that were there before: each one opens with its exact name.
    fs::write(t.real().join("X"), "big").unwrap();
    fs::write(t.real().join("x"), "small").unwrap();
    std::thread::sleep(Duration::from_millis(1200));
    sh(&t.b, "test $(cat X) = big; test $(cat x) = small; rm x; test $(cat x) = big");
}

/// Opening a file for a change and deleting or moving another one, at the same moment.
#[test]
fn many_changes_at_once_do_not_stop_the_share() {
    let t = Two::new();
    let (tx, rx) = std::sync::mpsc::channel();
    let threads = 8;
    for k in 0..threads {
        let dir = if k % 2 == 0 { t.a.clone() } else { t.b.clone() };
        let tx = tx.clone();
        std::thread::spawn(move || {
            let r = (|| -> std::io::Result<()> {
                for i in 0..150 {
                    let (f, g) = (dir.join(format!("w{k}-{i}")), dir.join(format!("m{k}-{i}")));
                    fs::write(&f, "one")?;
                    fs::write(&f, "two")?;
                    fs::rename(&f, &g)?;
                    fs::remove_file(&g)?;
                }
                Ok(())
            })();
            let _ = tx.send(r.map_err(|e| e.to_string()));
        });
    }
    for _ in 0..threads {
        rx.recv_timeout(Duration::from_secs(60)).expect("the share stands still").unwrap();
    }
}

#[test]
fn old_versions_make_room_and_no_file_gets_forgotten() {
    let t = Two::new();
    for n in ["a", "b", "c"] {
        fs::write(t.real().join(n), vec![7; 1000]).unwrap();
    }
    std::thread::sleep(Duration::from_millis(1100));
    sh(&t.a, "rm a; rm b; rm c");
    let s = t.share();
    assert_eq!(s.old().unwrap().len(), 3);
    // The oldest go first, and not more than needed.
    assert_eq!(s.free_old(1500).unwrap(), 2);
    let left = s.old().unwrap();
    assert_eq!((left.len(), left[0].path.as_str()), (1, "c"));
    let dir = t.real().join(OWN_OLD);
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 2, "one file and the list");
    // A file that is not in the list.
    fs::write(dir.join("1-lost"), "bytes").unwrap();
    s.recover().unwrap();
    s.recover().unwrap();
    assert_eq!(s.old().unwrap().iter().filter(|o| o.id == "1-lost" && o.size == 5).count(), 1);
}
const OWN_OLD: &str = ".farfold/old";

/// A program starts another one while it writes. The others must not see half of the file.
#[test]
fn a_program_that_starts_another_does_not_save_half_a_file() {
    let t = Two::new();
    let script = r#"
import subprocess, sys, os
f = open(sys.argv[1], 'wb', buffering=0); f.write(b'a' * 2000000)
subprocess.run(['true'], check=True)
if os.fork() == 0: os.close(f.fileno()); os._exit(0)
os.wait()
assert open(sys.argv[2], 'rb').read() == b'cloud', 'half a file is there'
f.write(b'b' * 1000); f.close()
assert len(open(sys.argv[2], 'rb').read()) == 2001000, 'close did not save'
# The other way: only the second program writes.
with open(sys.argv[1], 'wb') as f: subprocess.run(['echo', 'hello'], stdout=f, check=True)
"#;
    let o = std::process::Command::new("python3").arg("-c").arg(script).arg(t.a.join("f")).arg(t.real().join("f")).output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    soon(|| fs::read(t.real().join("f")).unwrap() == b"hello\n");
}

/// A connection that a test can cut. The server does not notice it.
struct Cut(Arc<dyn crate::transport::Connect>, Arc<std::sync::atomic::AtomicBool>);
struct CutStream(Box<dyn crate::transport::Stream>, Arc<std::sync::atomic::AtomicBool>);
fn alive(cut: &std::sync::atomic::AtomicBool) -> std::io::Result<()> {
    if cut.load(std::sync::atomic::Ordering::Relaxed) { Err(std::io::ErrorKind::TimedOut.into()) } else { Ok(()) }
}
impl std::io::Read for CutStream {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        alive(&self.1).and_then(|_| self.0.read(b))
    }
}
impl std::io::Write for CutStream {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        alive(&self.1).and_then(|_| self.0.write(b))
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}
impl crate::transport::Connect for Cut {
    fn share(&self) -> &str {
        self.0.share()
    }
    fn connect(&self) -> std::io::Result<Box<dyn crate::transport::Stream>> {
        alive(&self.1)?;
        Ok(Box::new(CutStream(self.0.connect()?, self.1.clone())))
    }
}

/// Goes away each time when so many bytes went to the server, until `on`.
struct Budget(Arc<dyn crate::transport::Connect>, Arc<std::sync::atomic::AtomicI64>, Arc<std::sync::atomic::AtomicU64>);
struct BudgetStream(Box<dyn crate::transport::Stream>, Arc<std::sync::atomic::AtomicI64>, Arc<std::sync::atomic::AtomicU64>);
fn budget(n: &std::sync::atomic::AtomicI64) -> std::io::Result<()> {
    if n.load(std::sync::atomic::Ordering::SeqCst) > 0 { Ok(()) } else { Err(std::io::ErrorKind::NotConnected.into()) }
}
impl std::io::Read for BudgetStream {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        budget(&self.1)?;
        self.0.read(b)
    }
}
impl std::io::Write for BudgetStream {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        budget(&self.1)?;
        self.1.fetch_sub(b.len() as i64, std::sync::atomic::Ordering::SeqCst);
        self.2.fetch_add(b.len() as u64, std::sync::atomic::Ordering::SeqCst);
        self.0.write_all(b)?;
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}
impl crate::transport::Connect for Budget {
    fn share(&self) -> &str {
        self.0.share()
    }
    fn connect(&self) -> std::io::Result<Box<dyn crate::transport::Stream>> {
        budget(&self.1)?;
        Ok(Box::new(BudgetStream(self.0.connect()?, self.1.clone(), self.2.clone())))
    }
}

/// A large file goes on where it stopped.
#[test]
fn a_large_upload_goes_on_after_a_cut() {
    large_upload(false);
}
/// After a new start of the server, all of it goes again. Without a hole.
#[test]
fn a_large_upload_after_a_new_start_of_the_server_is_whole() {
    large_upload(true);
}
fn large_upload(restart: bool) {
    {
        let mut t = Two::new();
        let key = t.dirs[0].client_key().unwrap();
        let dir = t.m.t.path().join("local");
        let store = crate::store::Store::open(&t.m.t.path().join("copies"), None).unwrap();
        let (left, sent) = (Arc::new(std::sync::atomic::AtomicI64::new(i64::MAX)), Arc::new(std::sync::atomic::AtomicU64::new(0)));
        let link = Arc::new(Budget(t.m.link(&key, "cloud"), left.clone(), sent.clone()));
        let local = crate::local::Local::open(&dir, store.shelf(&[7; 32])).unwrap();
        let vfs = Vfs::start(Remote::connect(link).unwrap().0, Some(local));
        vfs.list("").unwrap();
        left.store(0, std::sync::atomic::Ordering::SeqCst);
        let data = bytes(36 << 20);
        let (e, _) = vfs.create("film", false).unwrap();
        for (i, c) in data.chunks(1 << 20).enumerate() {
            e.write(&vfs, Some((i as u64) << 20), c).unwrap();
        }
        vfs.close(&e).unwrap();
        sent.store(0, std::sync::atomic::Ordering::SeqCst);
        left.store(20 << 20, std::sync::atomic::Ordering::SeqCst);
        soon(|| left.load(std::sync::atomic::Ordering::SeqCst) <= 0);
        let there = fs::metadata(t.real().join("film")).map(|m| m.len());
        // Another computer can see the new name, but never a part of the content.
        assert!(there.as_ref().map_or(true, |n| *n == 0), "restart {restart}: {there:?}, {} MB", sent.load(std::sync::atomic::Ordering::SeqCst) >> 20);
        if restart {
            t.off();
            t.on();
        }
        left.store(i64::MAX, std::sync::atomic::Ordering::SeqCst);
        soon(|| fs::read(t.real().join("film")).is_ok_and(|d| d == data));
        let all = sent.load(std::sync::atomic::Ordering::SeqCst) >> 20;
        assert!(if restart { all >= 54 } else { all < 48 }, "restart {restart}: {all} MB went to the server");
    }
}

#[test]
fn half_a_write_never_replaces_the_file() {
    let two = Two::new();
    let at = two.real();
    fs::write(at.join("f"), "good").unwrap();
    fs::write(at.join("g"), "good").unwrap();
    let link = two.m.link(&two.dirs[0].client_key().unwrap(), "cloud");
    let cut = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let vfs = Arc::new(Vfs::new(Remote::connect(Arc::new(Cut(link, cut.clone()))).unwrap().0));
    let set = |c| cut.store(c, std::sync::atomic::Ordering::Relaxed);
    // `f`: the program gets an error in the middle, and stops. `g`: it wrote everything before the cut.
    let (f, g) = (vfs.edit("f").unwrap(), vfs.edit("g").unwrap());
    for e in [&f, &g] {
        e.resize(&vfs, 0).unwrap();
        e.write(&vfs, Some(0), &bytes(3 << 20)).unwrap();
    }
    set(true);
    let r = (3..40).try_for_each(|i| f.write(&vfs, Some(i << 20), &bytes(1 << 20)).map(|_| ()));
    assert!(matches!(r, Err(Fault::Offline(_))), "{r:?}");
    let (v, g2) = (vfs.clone(), g.clone());
    let close_g = std::thread::spawn(move || v.close(&g2));
    assert!(vfs.close(&f).is_err());
    let _ = close_g.join().unwrap();
    set(false);
    soon(|| vfs.waiting() == 0 && fs::read(at.join("g")).unwrap().len() == 3 << 20);
    assert_eq!(fs::read(at.join("f")).unwrap(), b"good");
    assert_eq!(vfs.stat("f").unwrap().size, 4);
    assert!(vfs.notes().lock().unwrap().iter().any(|n| n.starts_with("f is NOT saved")));
}

#[test]
fn a_share_waits_for_its_disk() {
    use crate::disk::disk_of;
    assert_eq!(disk_of(Path::new("/proc/self")), Some("/proc".into()));
    assert_eq!(disk_of(Path::new("/")), None);
    let t = tempfile::tempdir().unwrap();
    // The folder is there, but no disk is mounted on it.
    let new = |disk: Option<&Path>| Share::new(t.path(), None).unwrap().on_disk(disk.map(Into::into));
    assert!(new(Some(t.path())).is_err());
    assert!(new(Some(Path::new("/proc"))).is_ok() && new(None).is_ok());
}

/// Another program, for example Samba, changes the folder. The drive remembers much, but it sees that.
#[test]
fn changes_of_other_programs_come_at_once() {
    let mut t = Two::new();
    fs::create_dir_all(t.real().join("dir/deep")).unwrap();
    fs::write(t.real().join("dir/deep/x"), "1").unwrap();
    let key = t.dirs[0].client_key().unwrap();
    let vfs = Vfs::start(Remote::connect(t.m.link(&key, "cloud")).unwrap().0, None);
    let names = |p: &str| vfs.list(p).map(|l| l.iter().map(|e| e.name.clone()).collect::<Vec<_>>());
    let quick = |what: &str, ok: &dyn Fn() -> bool| {
        let start = Instant::now();
        while !ok() {
            assert!(start.elapsed() < Duration::from_millis(900), "{what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    soon(|| vfs.is_live());
    let real = t.real();
    assert_eq!(names("dir/deep").unwrap(), ["x"]);
    assert_eq!(vfs.stat("dir/deep/x").unwrap().size, 1);
    assert!(vfs.stat("dir/deep/new").is_err());
    // Without a change, it does not ask the server again.
    let before = vfs.remote().asked();
    for _ in 0..200 {
        names("dir/deep").unwrap();
        vfs.stat("dir/deep/x").unwrap();
    }
    assert!(vfs.remote().asked() - before < 5);
    fs::write(real.join("dir/deep/x"), "123").unwrap();
    quick("a new size", &|| vfs.stat("dir/deep/x").unwrap().size == 3);
    fs::write(real.join("dir/deep/new"), "n").unwrap();
    quick("a new file", &|| vfs.stat("dir/deep/new").is_ok() && names("dir/deep").unwrap() == ["new", "x"]);
    // A folder moves, with all that is in it.
    fs::rename(real.join("dir"), real.join("moved")).unwrap();
    quick("a moved folder", &|| vfs.stat("dir/deep/x").is_err() && vfs.stat("moved/deep/x").is_ok());
    fs::write(real.join("moved/deep/x"), "12345").unwrap();
    quick("a change in a moved folder", &|| vfs.stat("moved/deep/x").unwrap().size == 5);
    // New folders in new folders.
    assert!(vfs.stat("p/q/r/f").is_err());
    fs::create_dir_all(real.join("p/q/r")).unwrap();
    fs::write(real.join("p/q/r/f"), "1").unwrap();
    quick("new folders", &|| vfs.stat("p/q/r/f").is_ok());
    fs::write(real.join("p/q/r/f"), "12").unwrap();
    quick("a change in new folders", &|| vfs.stat("p/q/r/f").unwrap().size == 2);
    fs::remove_dir_all(real.join("p")).unwrap();
    quick("deleted folders", &|| vfs.stat("p/q/r/f").is_err() && vfs.stat("p").is_err());
    // Very many changes at once.
    names("").unwrap();
    for i in 0..7000 {
        fs::write(real.join(format!("many{i}")), "").unwrap();
    }
    soon(|| names("").unwrap().len() == 7002);
    // The server is away while something changes.
    let state = t.m.dir();
    let tmp = tempfile::tempdir().unwrap();
    let other = start(&Net::Test(MemoryLookup::new()), Dir::new(Some(tmp.path().into())).unwrap()).unwrap();
    drop(std::mem::replace(&mut t.m._serving, other));
    fs::write(real.join("moved/deep/x"), "1234567").unwrap();
    t.m._serving = start(&t.m.net, state).unwrap();
    soon(|| vfs.stat("moved/deep/x").is_ok_and(|a| a.size == 7));
    soon(|| vfs.is_live());
}

/// Many shares of one server use one connection, and one of them can go away.
#[test]
fn all_shares_of_a_server_use_one_connection() {
    let m = Mesh::new();
    let node = Node::new(&m.net, iroh::SecretKey::generate()).unwrap();
    let open = |share: &str| Arc::new(Link::new(node.clone(), state::Remote::new(m.id, share, None)));
    let (a, b) = (open("cloud"), open("private"));
    a.pair(&m.invite("cloud", 1), "pc".into()).unwrap();
    // The second invite comes on the connection that is there.
    b.pair(&m.invite("private", 2), "pc".into()).unwrap();
    assert!(b.pair(&Ticket { server: *m.id.as_bytes(), secret: [9; 16] }, "pc".into()).is_err());
    let (va, vb) = (Remote::connect(a.clone()).unwrap().0, Remote::connect(b.clone()).unwrap().0);
    assert_eq!(m._serving.connections(), 1);
    // A share without access does not hurt the others.
    assert!(Remote::connect(open("nothing")).is_err());
    // More requests at one time than one share may have.
    std::thread::scope(|s| {
        for i in 0..80 {
            let r = if i % 2 == 0 { &va } else { &vb };
            s.spawn(move || for _ in 0..20 { r.list("").unwrap(); });
        }
    });
    drop((va, a));
    assert!(vb.list("").is_ok());
    assert_eq!(m._serving.connections(), 1);
    drop((vb, b));
    soon(|| m._serving.connections() == 0);
}

#[test]
fn a_file_comes_one_time_over_the_network() {
    let t = Two::new();
    let data = bytes(5_000_000);
    fs::write(t.real().join("big"), &data).unwrap();
    let store = crate::store::Store::open(&t.m.t.path().join("copies"), None).unwrap();
    let key = t.dirs[0].client_key().unwrap();
    let read = |want: &[u8]| {
        let link = t.m.link(&key, "cloud");
        let vfs = Vfs::start(Remote::connect(link.clone()).unwrap().0, Some(crate::local::Local::open(&t.m.t.path().join("local"), store.shelf(&[7; 32])).unwrap()));
        let h = vfs.open("big").unwrap();
        for (i, c) in want.chunks(1 << 20).enumerate() {
            assert!(vfs.read(&h, (i << 20) as u64, 1 << 20).unwrap() == c);
        }
        link.received()
    };
    assert!(read(&data) > 5_000_000);
    soon(|| store.size() > 5_000_000);
    // A new start of farfold.
    assert!(read(&data) < 20_000);
    // The file changes: no old bytes.
    let mut new = data.clone();
    new[3_000_000] ^= 255;
    fs::write(t.real().join("big"), &new).unwrap();
    assert!(read(&new) > 5_000_000);
}

// ---- without the server ----

#[test]
fn work_without_the_server_gets_there_later() {
    let mut t = Two::new();
    let big = bytes(3_000_000);
    fs::create_dir_all(t.real().join("docs/old")).unwrap();
    fs::write(t.real().join("docs/letter.txt"), "one").unwrap();
    fs::write(t.real().join("docs/gone"), "x").unwrap();
    fs::write(t.real().join("docs/old/plan"), "plan").unwrap();
    fs::write(t.real().join("big"), &big).unwrap();
    fs::write(t.real().join("never"), "read").unwrap();
    sh(&t.a, "ls -R . >/dev/null; cat docs/letter.txt docs/gone docs/old/plan big >/dev/null; sleep 1");
    // This one is open for a long time, and the server goes away in the middle.
    let mut long = fs::OpenOptions::new().write(true).open(t.a.join("big")).unwrap();
    long.write_all(b"START").unwrap();
    t.off();
    long.seek(std::io::SeekFrom::Start(2_000_000)).unwrap();
    long.write_all(b"MIDDLE").unwrap();
    drop(long);
    sh(&t.a, r#"
        test "$(cat docs/letter.txt)" = one
        echo two >> docs/letter.txt; test "$(cat docs/LETTER.txt)" = $'one\ntwo' || test "$(cat docs/letter.txt)" = 'onetwo'
        echo three >> docs/letter.txt
        mkdir -p new/deep; echo n1 > new/deep/n; mv new/deep new/deeper; test "$(cat new/deeper/n)" = n1
        mv docs/old new/old; test "$(cat new/old/plan)" = plan; ! test -e docs/old
        rm docs/gone; ! test -e docs/gone
        echo tmp > t1; mv t1 docs/letter2; echo tmp2 > t2; mv t2 docs/letter2; test "$(cat docs/letter2)" = tmp2
        echo lock > lock; rm lock
        ! mkdir new 2>/dev/null; ! rmdir new 2>/dev/null
        touch -d '2020-01-02 03:04:05 UTC' docs/letter2; chmod +x docs/letter2
        LC_ALL=C ls docs | tr '\n' ' ' | grep -qx 'letter.txt letter2 '
        ! cat never 2>/dev/null; ! ls nothing 2>/dev/null
        head -c 2500000 /dev/urandom > fresh; cmp fresh fresh; cp fresh copy; cmp fresh copy
        python3 -c "
f=open('sync','wb'); f.write(b'a'*100000); f.flush(); import os; os.fsync(f.fileno()); f.seek(5); f.write(b'B'); f.close()
d=open('sync','rb').read(); assert len(d)==100000 and d[5]==66 and d[6]==97"
    "#);
    assert!(!t.real().join("fresh").exists());
    soon(|| t.waits(0));
    let fresh = fs::read(t.a.join("fresh")).unwrap();
    t.on();
    soon(|| !t.waits(0) && t.real().join("sync").exists());
    let mut want = big.clone();
    want[..5].copy_from_slice(b"START");
    want[2_000_000..2_000_006].copy_from_slice(b"MIDDLE");
    assert!(fs::read(t.real().join("big")).unwrap() == want);
    assert!(fs::read(t.real().join("fresh")).unwrap() == fresh && fs::read(t.real().join("copy")).unwrap() == fresh);
    let script = r#"
        test "$(cat docs/letter.txt)" = $'onetwo\nthree'
        test "$(cat new/deeper/n)" = n1; ! test -e new/deep; test "$(cat new/old/plan)" = plan; ! test -e docs/old
        ! test -e docs/gone; ! test -e lock; ! test -e t1; ! test -e t2
        test "$(cat docs/letter2)" = tmp2; test -x docs/letter2; test "$(stat -c %Y docs/letter2)" = 1577934245
        test "$(stat -c %s sync)" = 100000
        test -z "$(find . -name '*(from*')"
    "#;
    for at in [&t.real(), &t.a, &t.b] {
        sh(at, script);
    }
    // No bytes stay behind.
    soon(|| std::process::Command::new("find").arg(t.m.t.path().join("pc-a/drives")).args(["-path", "*/files/*"]).output().unwrap().stdout.is_empty());
}

/// The way of a folder that has its files itself, as on Windows.
#[test]
fn whole_files_go_through_the_queue() {
    let t = Two::new();
    fs::create_dir(t.real().join("d")).unwrap();
    fs::write(t.real().join("d/a"), "one").unwrap();
    let store = crate::store::Store::open(&t.m.t.path().join("copies"), None).unwrap();
    let local = crate::local::Local::open(&t.m.t.path().join("local"), store.shelf(&[7; 32])).unwrap();
    let vfs = Vfs::start(Remote::connect(t.m.link(&t.dirs[0].client_key().unwrap(), "cloud")).unwrap().0, Some(local));
    vfs.local().unwrap().shelf.be_thin();
    let news = vfs.hear();
    let names = || {
        let mut l: Vec<_> = fs::read_dir(t.real().join("d")).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        l.sort();
        l
    };
    let put = |path: &str, from, text: &str| vfs.bring(path, from, text.len() as u64, 1_600_000_000_000_000_000, &mut text.as_bytes());
    let real = |n: &str| fs::read_to_string(t.real().join(n)).unwrap_or_default();
    let newest = |v| vfs.local().unwrap().shelf.newest(v);
    let first = vfs.list("d").unwrap()[0].attr;
    let a = put("d/A", Some(first.version), "two").unwrap();
    // At once, also if the server does not have it yet.
    assert_eq!(vfs.stat("d/a").unwrap().mtime, 1_600_000_000_000_000_000);
    soon(|| real("d/a") == "two" && vfs.waiting() == 0);
    // The version from the server is the same content.
    soon(|| vfs.stat("d/a").unwrap().version == newest(a.version));
    assert_ne!(newest(a.version), a.version);
    assert_eq!(vfs.stat("d/a").unwrap().mtime, 1_600_000_000_000_000_000);
    soon(|| news.try_iter().any(|n| n.1.iter().any(|p| p == "d/a")));
    // Two fast changes, the second one from the first one.
    let b = put("d/a", Some(a.version), "three").unwrap();
    let c = put("d/a", Some(b.version), "four").unwrap();
    soon(|| real("d/a") == "four" && vfs.waiting() == 0);
    assert_eq!(names(), ["a"]);
    // A new name gives a new version of the same content.
    vfs.rename("d/a", "d/b", false).unwrap();
    assert_eq!(vfs.stat("d/b").unwrap().version, newest(c.version));
    assert_eq!(vfs.read_of("d/b", Attr { version: c.version, ..vfs.stat("d/b").unwrap() }, 0, 10).unwrap(), b"four");
    // Another computer changed it: both stay.
    fs::write(t.real().join("d/b"), "other").unwrap();
    put("d/b", Some(c.version), "mine").unwrap();
    soon(|| names().len() == 2 && vfs.waiting() == 0);
    assert_eq!(real("d/b"), "other");
    assert_eq!(real(&format!("d/{}", names().iter().find(|n| *n != "b").unwrap())), "mine");
    // A new file never replaces one that it does not know.
    fs::write(t.real().join("d/n"), "server").unwrap();
    put("d/n", None, "here").unwrap();
    soon(|| names().len() == 4 && vfs.waiting() == 0);
    assert_eq!(real("d/n"), "server");
    // It got shorter while we read it.
    assert_eq!(vfs.bring("d/x", None, 9, 0, &mut &b"short"[..]).unwrap_err(), Fault::Stale);
    assert!(vfs.stat("d/x").is_err() && store.size() == 0);
    drop(vfs);
    assert_eq!(fs::read_dir(t.m.t.path().join("local/files")).unwrap().count(), 0);
}

#[test]
fn two_computers_without_the_server_lose_nothing() {
    let mut t = Two::new();
    for (n, c) in [("both", "0"), ("del", "0"), ("a-only", "0")] {
        fs::write(t.real().join(n), c).unwrap();
    }
    for at in [&t.a, &t.b] {
        sh(at, "ls >/dev/null; cat both del a-only >/dev/null; sleep 0.5");
    }
    t.off();
    sh(&t.a, "echo from-a > both; echo new-a > new; echo more > a-only; rm del");
    sh(&t.b, "echo from-b > both; echo new-b > new; echo changed > del");
    t.on();
    soon(|| !t.waits(0) && !t.waits(1) && fs::read_to_string(t.real().join("a-only")).unwrap() == "more\n");
    // Both changes of each file are there, in some order.
    let all = |n: &str| {
        let mut v: Vec<String> = fs::read_dir(t.real()).unwrap().flatten().filter(|e| e.file_name().to_str().unwrap().starts_with(n)).map(|e| fs::read_to_string(e.path()).unwrap()).collect();
        v.sort();
        v
    };
    soon(|| all("both") == ["from-a\n", "from-b\n"] && all("new") == ["new-a\n", "new-b\n"]);
    assert_eq!(all("del"), ["changed\n"]);
    sh(&t.a, "test $(ls | grep -c both) = 2");
}

/// The new name waits in the queue, and another computer changes the file under its old name.
#[test]
fn a_new_name_does_not_hide_the_change_of_another_computer() {
    let mut t = Two::new();
    for n in ["x", "p", "t", "same"] {
        fs::write(t.real().join(n), "old\n").unwrap();
    }
    let a = t.a.clone();
    soon(|| sh(&a, "ls").lines().filter(|l| ["x", "p", "t", "same"].contains(l)).count() == 4);
    sh(&a, "cat x p t same");
    std::thread::sleep(Duration::from_secs(1));
    t.off();
    sh(&a, "mv x y; echo mine >> y; mv p q; touch -d 2020-01-01 t; echo mine >> t; mv same same2; echo mine >> same2");
    for n in ["x", "p", "t"] {
        fs::write(t.real().join(n), "from the other one\n").unwrap();
    }
    t.on();
    soon(|| t.real().join("y").exists() && t.real().join("q").exists() && t.real().join("same2").exists() && !t.waits(0));
    std::thread::sleep(Duration::from_secs(1));
    let all: Vec<_> = fs::read_dir(t.real()).unwrap().flatten().filter(|e| e.path().is_file()).map(|e| (e.file_name().into_string().unwrap(), fs::read_to_string(e.path()).unwrap_or_default())).collect();
    for n in ["y", "t"] {
        let has = |c: &str| all.iter().any(|(f, text)| f.starts_with(n) && text == c);
        assert!(has("from the other one\n") && has("old\nmine\n"), "{n}: {all:?}");
    }
    // The computer that gave the name also has the new content.
    soon(|| fs::read_to_string(a.join("q")).is_ok_and(|c| c == "from the other one\n"));
    // Without another change, there is no second file.
    assert_eq!(all.iter().filter(|(f, _)| f.starts_with("same")).map(|f| f.1.as_str()).collect::<Vec<_>>(), ["old\nmine\n"]);
}

#[test]
fn kept_folders_are_complete_without_the_server() {
    let mut t = Two::new();
    let data = bytes(1_500_000);
    fs::create_dir_all(t.real().join("music/a/b")).unwrap();
    fs::write(t.real().join("music/a/b/song"), &data).unwrap();
    fs::write(t.real().join("music/list"), "1").unwrap();
    fs::write(t.real().join("other"), "2").unwrap();
    t.dirs[0].change_client(|c| { c.shares.get_mut("cloud").unwrap().keep = vec!["music".into()]; Ok(()) }).unwrap();
    let state = |t: &Two| t.dirs[0].read::<crate::agent::Status>(crate::agent::STATUS).unwrap().drives["cloud"].keeping.clone();
    soon(|| state(&t).is_some_and(|k| k.done && k.here == 1_500_001 && k.files == 2));
    // A new file and a change from the other computer come without a question.
    sh(&t.b, "mkdir music/c; echo late > music/c/late; echo 22 > music/list");
    soon(|| state(&t).is_some_and(|k| k.done));
    std::thread::sleep(Duration::from_secs(2));
    t.off();
    assert!(fs::read(t.a.join("music/a/b/song")).unwrap() == data);
    sh(&t.a, r#"test "$(cat music/c/late)" = late; test "$(cat music/list)" = 22; ! cat other 2>/dev/null"#);
    t.on();
}

/// A program that knows its path never looks at the folders above. They must work too.
#[test]
fn folders_that_nobody_listed_work_without_the_server() {
    let mut t = Two::new();
    fs::create_dir_all(t.real().join("p/q/r")).unwrap();
    fs::write(t.real().join("p/q/r/there"), "one").unwrap();
    // As Windows does it: the time comes directly after the content.
    sh(&t.a, "for i in 1 2 3 4 5 6 7 8; do echo $i > timed$i; touch -d '2020-01-01' timed$i; mv timed$i moved$i; done");
    sh(&t.a, "mkdir made; echo one > made/f; cat p/q/r/there >/dev/null; sleep 1");
    t.off();
    sh(&t.a, "for i in 1 2 3 4 5 6 7 8; do echo b >> moved$i; done; echo two >> made/f; mkdir made/deep; echo x > made/deep/y; echo two >> p/q/r/there; test \"$(cat p/q/r/there)\" = onetwo");
    t.on();
    soon(|| fs::read_to_string(t.real().join("made/deep/y")).is_ok_and(|b| b == "x\n") && fs::read_to_string(t.real().join("p/q/r/there")).is_ok_and(|b| b == "onetwo\n"));
    assert_eq!(fs::read_to_string(t.real().join("made/f")).unwrap(), "one\ntwo\n");
    assert_eq!(fs::read_to_string(t.real().join("moved8")).unwrap(), "8\nb\n");
}

/// Windows writes from its memory after the program closed the file, and sets the time then.
#[test]
fn a_file_that_windows_saved_is_here_too() {
    let t = Two::new();
    let store = crate::store::Store::open(&t.m.t.path().join("copies"), None).unwrap();
    let key = t.dirs[0].client_key().unwrap();
    let local = crate::local::Local::open(&t.m.t.path().join("local"), store.shelf(&[7; 32])).unwrap();
    let vfs = Vfs::start(Remote::connect(t.m.link(&key, "cloud")).unwrap().0, Some(local.clone()));
    let here = |n: &str| {
        let a = vfs.stat(n).unwrap();
        (0..a.size.div_ceil(crate::vfs::BLOCK)).all(|i| local.shelf.get(a.version, i).is_some())
    };
    for (i, late) in [(1, false), (2, true)] {
        let n = &format!("w{i}");
        let (e, _) = vfs.create(n, false).unwrap();
        if late {
            vfs.close(&e).unwrap();
        } else {
            e.write(&vfs, Some(0), b"one").unwrap();
            vfs.set(n, Some(1_000_000_000), None).unwrap();
            e.save(&vfs, true).unwrap();
            vfs.close(&e).unwrap();
        }
        if late {
            let e = vfs.edit(n).unwrap();
            e.resize(&vfs, 3).unwrap();
            e.write(&vfs, Some(0), b"one").unwrap();
            vfs.close(&e).unwrap();
        }
        assert!(here(n), "{n} after the save");
        vfs.set(n, Some(2_000_000_000), None).unwrap();
        assert!(here(n), "{n} after the time");
        std::thread::sleep(Duration::from_secs(2));
        assert!(here(n), "{n} later");
    }
    // Without the server, only a file that is here can change.
    fs::write(t.real().join("far"), "away").unwrap();
    let far = vfs.stat("far").unwrap();
    let mut t = t;
    t.off();
    vfs.can_change("w1", &vfs.stat("w1").unwrap()).unwrap();
    assert!(matches!(vfs.can_change("far", &far), Err(Fault::Offline(_))));
}

#[test]
fn what_the_rules_name_stays_on_this_computer() {
    use std::os::unix::fs::MetadataExt;
    use std::process::Command;
    let mesh = Mesh::new();
    let t = &mesh.t;
    let (srv, at, own) = (t.path().join("cloud"), t.path().join("at"), t.path().join("own"));
    fs::create_dir_all(srv.join("real/target")).unwrap();
    fs::create_dir_all(srv.join("old/node_modules")).unwrap();
    fs::write(srv.join(crate::ignore::FILE), "*/ with .git\n/Scratch/\n").unwrap();
    fs::create_dir(&at).unwrap();
    let (vfs, _) = two_drives(&mesh);
    vfs.stay_here(&own).unwrap();
    let m = crate::mount_linux::mount(vfs.clone(), "own", &at, true).unwrap();
    let sh = |c: &str| {
        let o = Command::new("sh").arg("-ec").arg(c).current_dir(&at).env("HOME", t.path()).output().unwrap();
        assert!(o.status.success(), "{c}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8(o.stdout).unwrap()
    };
    // Packages, with links as npm makes them.
    sh("mkdir -p web/node_modules/tool web/node_modules/.bin; echo '{}' > web/package.json; echo 'echo works' > web/node_modules/tool/run; chmod +x web/node_modules/tool/run; ln -s ../tool/run web/node_modules/.bin/run");
    assert_eq!(sh("sh web/node_modules/.bin/run; readlink web/node_modules/.bin/run; ls web"), "works\n../tool/run\nnode_modules\npackage.json\n");
    assert!(srv.join("web/package.json").exists() && !srv.join("web/node_modules").exists());
    // A build folder only beside its project. A real folder with the name is a normal one.
    sh("mkdir app; echo x > app/Cargo.toml; mkdir -p app/target/debug; echo big > app/target/debug/app; echo pic > real/target/1.jpg; mkdir real/build; echo b > real/build/b");
    assert!(srv.join("app/Cargo.toml").exists() && !srv.join("app/target").exists());
    assert!(srv.join("real/target/1.jpg").exists() && srv.join("real/build/b").exists());
    // As cargo does it: another name first. But a folder that is there for longer stays on the server.
    sh("mkdir app/targetAb1; echo tag > app/targetAb1/CACHEDIR.TAG; rm -r app/target; mv app/targetAb1 app/target; mkdir app/target/debug; echo big > app/target/debug/app");
    assert!(!srv.join("app/target").exists() && !srv.join("app/targetAb1").exists());
    assert_eq!(sh("cat app/target/CACHEDIR.TAG; ls app"), "tag\nCargo.toml\ntarget\n");
    sh("mkdir web/long; echo x > web/long/x; touch -d '2 days ago' web/long/x; mv web/long web/dist; test -f web/dist/x");
    assert!(srv.join("web/dist/x").exists());
    // What the server has already stays there, with new files.
    sh("echo n > old/node_modules/new");
    assert!(srv.join("old/node_modules/new").exists());
    // Between here and the server, `mv` copies.
    sh("mv app/target/debug/app app/result; mv app/Cargo.toml app/target/; mv app/target/Cargo.toml app/");
    assert_eq!(fs::read(srv.join("app/result")).unwrap(), b"big\n");
    // A folder with something that is only here does not go away, and a new name takes it along.
    assert!(fs::remove_dir(at.join("app/target")).is_err());
    sh("mv app app2; test -d app2/target/debug; test ! -e app");
    assert!(srv.join("app2/Cargo.toml").exists() && !srv.join("app2/target").exists());
    // A whole git project, with all that git does.
    sh("mkdir code; cd code; git init -q p; cd p; git config user.email a@b; git config user.name n; echo one > f; git add .; git commit -qm 1; echo two >> f; git commit -qam 2; git gc -q; git checkout -q HEAD~1; git fsck");
    assert_eq!(sh("cat code/p/f; ls code"), "one\np\n");
    assert!(srv.join("code").exists() && !srv.join("code/p").exists());
    // Another computer does not see it.
    let other = two_drives(&mesh).0;
    assert!(other.list("code").unwrap().is_empty());
    // A change through two programs, a time, and a file that is deleted while it is open.
    let mut f = fs::OpenOptions::new().read(true).write(true).open(at.join("code/p/f")).unwrap();
    f.write_all(b"ONE more").unwrap();
    assert_eq!(fs::read(at.join("code/p/f")).unwrap(), b"ONE more");
    sh("touch -d @1500000000 code/p/f");
    assert_eq!(fs::metadata(at.join("code/p/f")).unwrap().mtime(), 1_500_000_000);
    fs::remove_file(at.join("code/p/f")).unwrap();
    f.rewind().unwrap();
    assert_eq!(std::io::read_to_string(&mut f).unwrap(), "ONE more");
    drop(f);
    // The rules of the drive change, from anywhere. It counts for new things.
    fs::write(srv.join(crate::ignore::FILE), "!node_modules/\n*/ with .git\n").unwrap();
    let start = std::time::Instant::now();
    while !srv.join("web2/node_modules/x").exists() {
        assert!(start.elapsed().as_secs() < 20, "the new rule does not count");
        std::thread::sleep(std::time::Duration::from_millis(500));
        sh("rm -rf web2; mkdir -p web2/node_modules; echo x > web2/node_modules/x");
    }
    // All is there after a restart.
    drop(m);
    drop(vfs);
    let vfs = two_drives(&mesh).0;
    vfs.stay_here(&own).unwrap();
    let _m = crate::mount_linux::mount(vfs, "own", &at, true).unwrap();
    sh("cd code/p; git checkout -qf master 2>/dev/null || git checkout -qf main; test \"$(cat f)\" = \"$(printf 'one\\ntwo')\"; cd ../..; rm -r web app2 code");
    assert_eq!(fs::read_dir(&own).unwrap().filter(|e| e.as_ref().unwrap().path().is_dir()).count(), 0);
}

#[test]
fn a_folder_goes_off_the_server_and_back() {
    let mesh = Mesh::new();
    let (v, other) = (two_drives(&mesh).0, two_drives(&mesh).0);
    let (srv, own) = (mesh.t.path().join("cloud"), mesh.t.path().join("own"));
    v.stay_here(&own).unwrap();
    // These files are on the server for a long time. New ones that go away in a minute are not kept.
    fs::create_dir_all(srv.join("p/sub")).unwrap();
    let big = bytes(9_000_000);
    fs::write(srv.join("p/big"), &big).unwrap();
    fs::write(srv.join("p/sub/note"), "a").unwrap();
    v.forget_all();
    v.make_dir("p/node_modules").unwrap();
    write(&v, "p/node_modules/x", b"x");
    v.set("p/big", Some(1_500_000_000_000_000_000), Some(true)).unwrap();
    let go = |path: &str, back: bool| -> Result<String, String> {
        crate::stay::start(v.clone(), "cloud", path, back).unwrap();
        loop {
            if let Some(e) = crate::stay::state("cloud", path).unwrap().end {
                return e;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    };
    let whole = || {
        let a = v.stat("p/big").unwrap();
        let h = v.open("p/big").unwrap();
        let mut d = vec![];
        while d.len() < big.len() {
            d.extend(v.read(&h, d.len() as u64, 1 << 20).unwrap());
        }
        assert!(d == big && a.exec && a.mtime == 1_500_000_000_000_000_000);
        assert_eq!(v.stat("p/sub/note").unwrap().size, 1);
    };
    // Something in it is only here already: nothing changes.
    assert!(go("p", false).unwrap_err().contains("only on this computer already"));
    assert!(srv.join("p/big").exists());
    // The packages go to the server, although a rule names them. All computers then know it.
    go("p/node_modules", true).unwrap();
    assert_eq!(fs::read(srv.join("p/node_modules/x")).unwrap(), b"x");
    assert_eq!(fs::read_to_string(srv.join(crate::ignore::FILE)).unwrap(), "!/p/node_modules/\n");
    // An open file: nothing changes.
    let e = v.edit("p/big").unwrap();
    assert!(go("p", false).unwrap_err().contains("open"));
    v.close(&e).unwrap();
    go("p", false).unwrap();
    whole();
    assert!(!srv.join("p").exists() && other.list("").unwrap().iter().all(|e| e.name != "p"));
    // The server has it in the trash.
    let trash: Vec<_> = v.remote().trash().unwrap().0.into_iter().map(|o| (o.path, o.size)).collect();
    assert!(trash.contains(&("p/big".into(), 9_000_000)) && trash.contains(&("p/sub/note".into(), 1)), "{trash:?}");
    assert!(go("p", false).is_err() && go("p/sub", true).unwrap_err().contains("part of p"));
    // The server got something with this name in the meantime.
    fs::create_dir(srv.join("p")).unwrap();
    assert!(go("p", true).unwrap_err().contains("this name"));
    whole();
    fs::remove_dir(srv.join("p")).unwrap();
    go("p", true).unwrap();
    whole();
    assert!(fs::read(srv.join("p/big")).unwrap() == big);
    assert!(v.here().unwrap().roots().is_empty());
    assert_eq!(fs::read_dir(&own).unwrap().filter(|e| e.as_ref().unwrap().path().is_dir()).count(), 0);
}

/// The system tells of the last `close` late. By then the file can be deleted, and a new one has its name.
#[test]
fn a_new_file_with_the_name_of_one_that_just_closed() {
    let t = Two::new();
    let work = r#"
import os, sys
root = sys.argv[1]
os.makedirs(f'{root}/q')
for i in range(120):
    p = f'{root}/q/{i % 3}'
    size = [0, 100, 5000, 200000, 1500000][i % 5]
    old = open(p, 'w+b', buffering=0); old.write(b'o' * size)
    if i % 4 == 0: os.fsync(old.fileno())
    old.close()
    os.unlink(p)
    try: new = open(p, 'w+b', buffering=0)
    except OSError as e: sys.exit(f'round {i}, {size} bytes: {e!r}')
    new.write(b'n' * (i + 1)); new.close()
    got = open(p, 'rb').read()
    if got != b'n' * (i + 1): sys.exit(f'round {i}, {size} bytes: the new file has {len(got)} bytes, {got[:5]}')
"#;
    let o = std::process::Command::new("python3").arg("-c").arg(work).arg(&t.a).output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    std::thread::sleep(Duration::from_millis(500));
    for i in 0..3 {
        let last = (0..120).rev().find(|n| n % 3 == i).unwrap() + 1;
        assert_eq!(fs::read(t.real().join(format!("q/{i}"))).unwrap(), vec![b'n'; last], "on the server");
    }
}

#[test]
fn all_computers_hear_of_a_problem_of_the_server() {
    let t = Two::new();
    let on = |i: usize| t.dirs[i].read::<crate::agent::Status>(crate::agent::STATUS).unwrap().notices;
    let server = Dir::new(Some(t.m.t.path().join("state"))).unwrap();
    for d in &t.dirs {
        d.change_client(|c| { c.servers.insert(t.m.id, Default::default()); Ok(()) }).unwrap();
    }
    fs::create_dir(server.path("notices")).unwrap();
    fs::write(server.path("notices/backup.txt"), "The backup failed").unwrap();
    soon(|| (0..2).all(|i| on(i).len() == 1 && on(i)[0].text.ends_with(": The backup failed")));
    fs::remove_file(server.path("notices/backup.txt")).unwrap();
    soon(|| (0..2).all(|i| on(i).is_empty()));
}

/// The cloud behind the server says no, and ZeroFS only waits. What comes then must not be only in its memory.
#[test]
fn changes_stay_here_while_the_server_cannot_store() {
    let mut t = Two::new();
    let big = bytes(3_000_000);
    fs::write(t.real().join("known"), "one").unwrap();
    sh(&t.a, "cat known; echo x > first");
    let mut long = fs::File::create(t.a.join("long")).unwrap();
    long.write_all(&big[..1_000_000]).unwrap();
    fs::write(t.real().join("hold-the-store"), "").unwrap();
    // `STORE` is 14 seconds, and then it is stuck after 4.
    let start = std::time::Instant::now();
    let mut n = 0;
    while !t.waits(0) {
        assert!(start.elapsed() < Duration::from_secs(60));
        n += 1;
        fs::write(t.a.join(format!("n{n}")), format!("{n}")).unwrap();
        std::thread::sleep(Duration::from_millis(500));
    }
    long.write_all(&big[1_000_000..]).unwrap();
    drop(long);
    sh(&t.a, "echo two >> known; mkdir -p d/e; echo in > d/e/f; mv d/e d/g; rm first; test \"$(cat d/g/f)\" = in; test \"$(cat known)\" = onetwo");
    fs::write(t.a.join("big"), &big).unwrap();
    std::thread::sleep(Duration::from_secs(3));
    assert!(t.waits(0) && !t.real().join("big").exists() && !t.real().join("d").exists() && fs::read(t.real().join("known")).unwrap() == b"one");
    // Reading goes on, on the other computer too.
    assert_eq!(fs::read(t.b.join("known")).unwrap(), b"one");
    fs::remove_file(t.real().join("hold-the-store")).unwrap();
    soon(|| !t.waits(0) && t.real().join("big").exists());
    assert!(fs::read(t.real().join("big")).unwrap() == big && fs::read(t.real().join("long")).unwrap() == big);
    sh(&t.real(), "test \"$(cat known)\" = onetwo; test \"$(cat d/g/f)\" = in; ! test -e first; ! test -e d/e");
    for i in 1..=n {
        assert_eq!(fs::read(t.real().join(format!("n{i}"))).unwrap(), i.to_string().as_bytes());
    }
    assert!(fs::read_dir(t.real()).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().contains("(from")), "no second files");
    t.off();
}

/// The folder of the share comes later than the server, for example after a restart.
#[test]
fn the_note_about_a_change_goes_when_the_change_got_there() {
    let mut t = Two::new();
    let (real, away) = (t.real(), t.real().with_extension("away"));
    let says = |t: &Two| t.dirs[0].read::<crate::agent::Status>(crate::agent::STATUS).unwrap().drives["cloud"].notes.iter().any(|n| n.contains("cannot go to the server now"));
    sh(&t.a, "ls");
    t.off();
    fs::write(t.a.join("late"), "late").unwrap();
    fs::rename(&real, &away).unwrap();
    t.on();
    soon(|| says(&t));
    fs::rename(&away, &real).unwrap();
    soon(|| real.join("late").exists() && !says(&t));
}

fn want(name: &str, d: &[u8]) -> crate::proto::Want {
    crate::proto::Want { name: name.into(), size: d.len() as u64, hash: *blake3::hash(d).as_bytes() }
}

/// The server knows each content: where it is, and where it was.
#[test]
fn the_server_knows_what_it_has() {
    use crate::proto::How;
    let t = tempfile::tempdir().unwrap();
    let (real, db) = (t.path().join("real"), t.path().join("db"));
    fs::create_dir_all(real.join("a/b")).unwrap();
    fs::write(real.join("a/b/one.step"), "one").unwrap();
    fs::write(real.join("two"), "two").unwrap();
    let open = |real: &Path, db: &Path| {
        let s = Arc::new(Share::new(real, Some("s".into())).unwrap());
        crate::feed::start(&s);
        crate::index::start(&s, db.into());
        s
    };
    let ask = |s: &Share, n: &str, d: &str| {
        let (mut f, left) = s.index.get().unwrap().have(s, &[want(n, d.as_bytes())]).unwrap();
        (f.remove(0).into_iter().map(|f| (f.path, f.how)).collect::<Vec<_>>(), left)
    };
    let is = |s: &Share, n: &str, d: &str, w: &[(&str, How)]| {
        soon(|| ask(s, n, d).1 == 0);
        let w: Vec<_> = w.iter().map(|(p, h)| (p.to_string(), *h)).collect();
        soon(|| ask(s, n, d) == (w.clone(), 0));
    };
    let s = open(&real, &db);
    is(&s, "x", "one", &[("a/b/one.step", How::Here)]);
    is(&s, "TWO", "other", &[("two", How::Name)]);
    is(&s, "x", "other", &[]);
    // A folder moves, and all that is in it.
    fs::rename(real.join("a"), real.join("c")).unwrap();
    is(&s, "x", "one", &[("c/b/one.step", How::Here), ("a/b/one.step", How::Moved)]);
    // As an editor saves: a new file gets the old name.
    fs::write(real.join("two.new"), "three").unwrap();
    fs::rename(real.join("two.new"), real.join("two")).unwrap();
    is(&s, "x", "three", &[("two", How::Here)]);
    is(&s, "x", "two", &[("two", How::Changed)]);
    fs::write(real.join("two"), "four4").unwrap();
    is(&s, "x", "three", &[("two", How::Changed)]);
    fs::remove_file(real.join("two")).unwrap();
    is(&s, "x", "four4", &[("two", How::Deleted)]);
    // A restart does not forget that a copy is necessary.
    soon(|| real.join(".farfold/index.db").exists());
    std::thread::sleep(Duration::from_secs(4));
    drop(s);
    std::thread::sleep(Duration::from_secs(3));
    fs::remove_file(real.join(".farfold/index.db")).unwrap();
    let s = open(&real, &db);
    is(&s, "x", "four4", &[("two", How::Deleted)]);
    // The copy in the share is enough for another server, also for what happened while it was off.
    soon(|| real.join(".farfold/index.db").exists());
    std::thread::sleep(Duration::from_secs(4));
    drop(s);
    std::thread::sleep(Duration::from_secs(3));
    fs::remove_file(real.join("c/b/one.step")).unwrap();
    fs::write(real.join("five"), "five").unwrap();
    let s = open(&real, &t.path().join("db2"));
    is(&s, "x", "five", &[("five", How::Here)]);
    is(&s, "x", "four4", &[("two", How::Deleted)]);
    soon(|| ask(&s, "x", "one").0.iter().any(|f| *f == ("c/b/one.step".into(), How::Deleted)) && ask(&s, "x", "one").0.iter().all(|f| f.1 != How::Here));
}

/// Over the network, with the old versions that the server has.
#[test]
fn a_computer_asks_if_a_file_is_there() {
    use crate::proto::How;
    let t = Two::new();
    sh(&t.a, "mkdir d; echo old > d/f; echo gone > g");
    soon(|| t.b.join("d/f").exists() && t.b.join("g").exists());
    std::thread::sleep(Duration::from_secs(1));
    // Another computer: of its own new files, the server keeps no old versions for some time.
    sh(&t.b, "echo newer > d/f; rm g");
    let k = t.dirs[0].client_key().unwrap();
    let r = Remote::connect(t.m.link(&k, "cloud")).unwrap().0;
    let ask = |d: &str| {
        let (mut f, left): (Vec<Vec<crate::proto::Found>>, u64) = r.have(&[want("x", d.as_bytes())]).unwrap();
        (f.remove(0), left)
    };
    soon(|| ask("newer\n").0.iter().any(|f| f.path == "d/f" && f.how == How::Here));
    for (d, how) in [("old\n", How::Changed), ("gone\n", How::Deleted)] {
        let first = || ask(d).0.into_iter().next();
        soon(|| first().is_some_and(|f| f.how == how && f.id.is_some()));
        r.restore(first().unwrap().id.as_ref().unwrap()).unwrap();
        soon(|| first().is_some_and(|f| f.how == How::Here));
    }
    assert!(r.have(&vec![want("x", b"x"); crate::proto::MANY + 1]).is_err());
    // The way of the command.
    let v = crate::control::call(&t.dirs[1], "have", &serde_json::json!({ "drive": "cloud", "files": [want("x", b"newer\n")] })).unwrap();
    let f: Vec<Vec<crate::proto::Found>> = serde_json::from_value(v["found"].clone()).unwrap();
    assert!(f[0].iter().any(|f| f.how == How::Here));
    // Without the right to read the files of the service, as on Windows.
    let (c, _) = crate::control::drives(&t.dirs[1]).unwrap();
    let less = crate::control::seen(&crate::control::call(&t.dirs[1], "status", &serde_json::Value::Null).unwrap()).unwrap();
    assert!(less.0.at("cloud") == c.at("cloud") && less.0.shares["cloud"].seal.is_none() && less.1.drives.contains_key("cloud"));
}
