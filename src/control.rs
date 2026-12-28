//! How commands and the local web page talk to the running service: a port of this computer only,
//! with a secret key. Passwords go this way, so they are never in a file.
use crate::keys::Keys;
use crate::net::Net;
use crate::proto::{Kind, good_path};
use crate::state::{self, Dir};
use crate::vfs::{BLOCK, Handle, Vfs, join};
use crate::{act, agent, lock, sync, thumb};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::TcpStream;
#[cfg(target_os = "linux")]
use std::path::PathBuf;
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tiny_http::{Header, Method, Request, Response, Server};

const FILE: &str = "control.json";
const PORT: u16 = 7447;
/// The door of a computer that shares folders. One computer can have both.
const SERVER_FILE: &str = "server-control.json";
#[cfg(target_os = "linux")]
const SERVER_PORT: u16 = 7448;
const KEY: &str = "X-Farfold-Key";
const MOST: u64 = 1 << 20;

#[derive(Default, Serialize, Deserialize)]
pub struct Door {
    pub port: u16,
    pub key: String,
}

pub struct Control(Arc<Server>);

impl Drop for Control {
    fn drop(&mut self) {
        (0..THREADS).for_each(|_| self.0.unblock());
    }
}

const THREADS: usize = 2;

/// For the service that opens drives.
pub fn start(dir: &Dir, keys: Arc<Keys>) -> Result<Control> {
    open(dir, FILE, PORT, Some(keys), None)
}

/// For the service that shares folders. Its page opens them as if they were drives.
#[cfg(target_os = "linux")]
pub fn start_server(dir: &Dir, to: Way) -> Result<Control> {
    open(dir, SERVER_FILE, SERVER_PORT, None, Some(Own { to, open: Default::default(), keys: Default::default() }))
}

#[cfg(target_os = "linux")]
pub type Way = Box<dyn Fn(&str) -> Arc<dyn crate::transport::Connect> + Send + Sync>;
/// The shares of this computer, open for the page of the server.
#[cfg(target_os = "linux")]
struct Own {
    to: Way,
    /// When somebody used it, and its folder.
    open: Mutex<HashMap<String, (Instant, PathBuf, Arc<Vfs>)>>,
    /// Which browser gave the password of which share.
    keys: Mutex<HashMap<(String, String), (lock::Lock, Instant)>>,
}
#[cfg(not(target_os = "linux"))]
struct Own;

fn open(dir: &Dir, file: &str, normal: u16, keys: Option<Arc<Keys>>, own: Option<Own>) -> Result<Control> {
    // The same port and key as before, so that an open page still works.
    let old: Door = dir.read(file).unwrap_or_default();
    let key = if old.key.len() == 64 { old.key } else { lock::text(&lock::random::<32>()) };
    let server = [old.port, normal, 0]
        .into_iter()
        .enumerate()
        .filter(|(i, p)| *i == 2 || *p != 0)
        .find_map(|(_, p)| Server::http(("127.0.0.1", p)).ok())
        .context("no port is free")?;
    let port = server.server_addr().to_ip().context("no address")?.port();
    dir.write(file, &Door { port, key: key.clone() })?;
    #[cfg(windows)]
    crate::service::let_user_read(dir, file);
    let server = Arc::new(server);
    let desk = Arc::new(Desk { port, key, dir: dir.clone(), keys, own, codes: Default::default(), guesses: Default::default(), locks: Default::default(), #[cfg(target_os = "linux")] disks: Default::default() });
    #[cfg(target_os = "linux")]
    if desk.own.is_some() {
        let desk = Arc::downgrade(&desk);
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(Duration::from_secs(20));
                let Some(d) = desk.upgrade() else { return };
                // What nobody looks at needs no memory.
                if let Some(o) = &d.own {
                    o.open.lock().unwrap().retain(|_, (t, _, v)| t.elapsed() < Duration::from_secs(300) || Arc::strong_count(v) > 1);
                    o.keys.lock().unwrap().retain(|_, k| k.1 > Instant::now());
                }
            }
        });
    }
    for _ in 0..THREADS {
        let (server, desk) = (server.clone(), desk.clone());
        std::thread::spawn(move || {
            while let Ok(r) = server.recv() {
                // A download, or a video that waits, must not stop the others.
                let desk = desk.clone();
                std::thread::spawn(move || desk.answer(r));
            }
        });
    }
    Ok(Control(server))
}

fn head(r: &Request, name: &str) -> String {
    r.headers().iter().find(|h| h.field.as_str().as_str().eq_ignore_ascii_case(name)).map(|h| h.value.as_str().to_string()).unwrap_or_default()
}

/// What the threads of the door share.
struct Desk {
    port: u16,
    key: String,
    dir: Dir,
    /// None: this is the door of the shares.
    keys: Option<Arc<Keys>>,
    /// None: this is the door of the drives.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    own: Option<Own>,
    /// The last one: the browser that asked for it.
    codes: Mutex<HashMap<String, (Instant, For, String)>>,
    guesses: Mutex<lock::Guesses>,
    /// Wrong passwords of the shares.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    locks: Mutex<HashMap<String, lock::Guesses>>,
    #[cfg(target_os = "linux")]
    disks: Arc<Disks>,
}

/// The space on the disks of the shares. A disk of the network can take minutes to answer, or forever.
/// So one thread for each folder asks, and the page gets the last answer.
#[cfg(target_os = "linux")]
#[derive(Default)]
struct Disks(Mutex<HashMap<PathBuf, (Option<Instant>, Value)>>);

#[cfg(target_os = "linux")]
impl Disks {
    fn look(self: &Arc<Self>, f: &state::Folder) -> Value {
        let mut all = self.0.lock().unwrap();
        // No time: a thread asks now.
        let new = !all.contains_key(&f.folder);
        let one = all.entry(f.folder.clone()).or_insert((None, Value::Null));
        if new || one.0.is_some_and(|t| t.elapsed() > Duration::from_secs(15)) {
            one.0 = None;
            let (me, f) = (self.clone(), f.clone());
            std::thread::spawn(move || {
                let v = match crate::disk::space_at(&f.folder) {
                    _ if f.disk.as_ref().is_some_and(|d| !crate::disk::is_mounted(d)) => json!({ "problem": "The disk of this folder is not there" }),
                    Ok((total, free)) => json!({ "free": free, "total": total }),
                    Err(e) => json!({ "problem": format!("The folder does not open: {e}") }),
                };
                me.0.lock().unwrap().insert(f.folder, (Some(Instant::now()), v));
            });
        }
        one.1.clone()
    }
}

/// For a page that people open through a tunnel: a password, and names other than `localhost`.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Entry {
    lock: Option<lock::Lock>,
    names: BTreeSet<String>,
    /// Browsers that know the password: the hash of their key, and when it ends.
    open: Vec<(String, u64)>,
}
const ENTRY: &str = "page.json";
const STAY: u64 = 30 * 24 * 3600;

/// Which browser it is.
fn who(r: &Request) -> String {
    hash(&head(r, KEY))
}

fn hash(key: &str) -> String {
    lock::text(blake3::hash(key.as_bytes()).as_bytes())
}

/// None: no password any more. All browsers must sign in again.
pub fn set_password(dir: &Dir, password: Option<&str>) -> Result<()> {
    if password.is_some_and(|p| p.chars().count() < 8) {
        bail!("the password of the page needs 8 characters or more");
    }
    let lock = password.map(|p| lock::Lock::new(p, 0)).transpose()?;
    dir.change(ENTRY, |e: &mut Entry| {
        e.lock = lock;
        e.open.clear();
        Ok(())
    })
}

/// The names under which a browser may open the page.
pub fn change_name(dir: &Dir, name: &str, add: bool) -> Result<BTreeSet<String>> {
    let name = name.trim().to_lowercase();
    if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b".-".contains(&b)) {
        bail!("give only the name, for example files.example.com");
    }
    dir.change(ENTRY, |e: &mut Entry| {
        if add { e.names.insert(name); } else if !e.names.remove(&name) { bail!("this name was not allowed") }
        Ok(e.names.clone())
    })
}

/// What a code opens.
#[derive(Clone)]
enum For {
    /// A new page. One time, in the next minute.
    Page,
    /// To save one file. One time, in the next minute.
    Save(String, String),
    /// To show one file in the page. A video asks for its parts many times.
    Show(String, String),
}
impl For {
    fn time(&self) -> Duration {
        Duration::from_secs(if let For::Show(..) = self { 6 * 3600 } else { 60 })
    }
}

/// Files that a browser can show, and that cannot run a script here.
fn kind(path: &str) -> Option<&'static str> {
    Some(match path.rsplit('.').next()?.to_lowercase().as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "bmp" => "image/bmp",
        "ico" => "image/x-icon",
        "svg" => "image/svg+xml",
        "mp4" | "m4v" | "mov" => "video/mp4",
        "webm" => "video/webm",
        "ogv" => "video/ogg",
        "mp3" => "audio/mpeg",
        "m4a" | "aac" => "audio/mp4",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "wav" => "audio/wav",
        "flac" => "audio/flac",
        "pdf" => "application/pdf",
        _ => return None,
    })
}

/// `bytes=5-`, `bytes=5-9` or `bytes=-9`. Gives the first byte, and the one after the last.
fn range(text: &str, size: u64) -> Option<(u64, u64)> {
    let (a, b) = text.strip_prefix("bytes=")?.split_once('-')?;
    let (from, to) = match (a.parse::<u64>(), b.parse::<u64>()) {
        (Ok(a), Ok(b)) => (a, b.checked_add(1)?.min(size)),
        (Ok(a), _) if b.is_empty() => (a, size),
        (_, Ok(n)) if a.is_empty() => (size.saturating_sub(n), size),
        _ => return None,
    };
    (from < to).then_some((from, to))
}

/// The text after `?q=`.
fn question(url: &str) -> Result<Value> {
    let t = url.split_once("?q=").context("the question is missing")?.1.as_bytes();
    let mut b = vec![];
    let mut i = 0;
    while i < t.len() {
        if t[i] == b'%' {
            let h = t.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok()).context("bad address")?;
            b.push(h);
            i += 3;
        } else {
            b.push(t[i]);
            i += 1;
        }
    }
    Ok(serde_json::from_slice(&b)?)
}

const PAGE: [(&str, &str, &str); 3] = [
    ("/", "text/html; charset=utf-8", include_str!("page/page.html")),
    ("/page.js", "text/javascript; charset=utf-8", include_str!("page/page.js")),
    ("/page.css", "text/css; charset=utf-8", include_str!("page/page.css")),
];

fn header(n: &str, v: &str) -> Header {
    Header::from_bytes(n, v).expect("it has only simple letters")
}

impl Desk {
    fn answer(&self, mut r: Request) {
        // A web page from the internet can give its own name the address of this computer. Then
        // the browser sends that name here.
        let host = head(&r, "Host");
        // A tunnel can have another port, or a name that the owner allowed.
        let name = host.rsplit_once(':').filter(|p| p.1.bytes().all(|b| b.is_ascii_digit())).map_or(&host[..], |p| p.0).to_lowercase();
        let good = name == "127.0.0.1" || name == "localhost" || !name.is_empty() && self.entry().names.contains(&name);
        // Another web page that asks from the browser says where it is from.
        let from = head(&r, "Origin");
        let good = good && (from.is_empty() || from == format!("http://{host}") || from == format!("https://{host}"));
        let safe = [
            header("X-Content-Type-Options", "nosniff"),
            header("Referrer-Policy", "no-referrer"),
            header("Cache-Control", "no-store"),
            header("Content-Security-Policy", "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self' blob: data:; media-src 'self'; frame-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'"),
        ];
        if good && *r.method() == Method::Get {
            if let Some((_, kind, text)) = PAGE.iter().find(|p| p.0 == r.url()) {
                let mut a = Response::from_string(*text).with_header(header("Content-Type", kind));
                safe.into_iter().for_each(|h| a.add_header(h));
                let _ = r.respond(a);
                return;
            }
            if let Some(code) = r.url().strip_prefix("/view/") {
                self.show(code.to_string(), r);
                return;
            }
            if let Some(code) = r.url().strip_prefix("/file/") {
                match self.file(code) {
                    Ok(f) => {
                        // Never a page of its own, also if the file is one.
                        let name: String = f.name.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect();
                        let mut h = vec![header("Content-Type", "application/octet-stream"), header("Content-Disposition", &format!("attachment; filename*=UTF-8''{name}"))];
                        h.extend(safe);
                        let size = f.size;
                        let _ = r.respond(Response::new(200.into(), h, f, usize::try_from(size).ok(), None).with_chunked_threshold(usize::MAX));
                    }
                    Err(e) => {
                        let _ = r.respond(Response::from_string(format!("{e:#}")).with_status_code(404));
                    }
                }
                return;
            }
        }
        if good && r.url() == "/api/thumb" && self.knows(&r) {
            let mut q = String::new();
            let _ = r.as_reader().take(MOST).read_to_string(&mut q);
            let t = serde_json::from_str::<Value>(&q).ok().and_then(|q| {
                let path = q["path"].as_str().filter(|p| good_path(p))?.to_string();
                self.may(&who(&r), q["drive"].as_str()?).ok()?;
                thumb::make(&*self.drive(q["drive"].as_str()?).ok()?, &path).ok()?
            });
            let _ = match t {
                Some(t) => {
                    let kind = if t.starts_with(b"\x89PNG") { "image/png" } else { "image/jpeg" };
                    let mut a = Response::from_data(t).with_header(header("Content-Type", kind));
                    safe.into_iter().for_each(|h| a.add_header(h));
                    r.respond(a)
                }
                None => r.respond(Response::empty(204)),
            };
            return;
        }
        let (code, body) = if !good {
            (403, json!({ "error": "wrong host" }))
        } else {
            match self.checked(&mut r) {
                Ok(a) => a,
                Err(e) => (400, json!({ "error": format!("{e:#}") })),
            }
        };
        let mut a = Response::from_data(body.to_string()).with_status_code(code).with_header(header("Content-Type", "application/json")).with_chunked_threshold(usize::MAX);
        safe.into_iter().for_each(|h| a.add_header(h));
        let _ = r.respond(a);
    }

    /// A file, or a part of it, in the page. The file comes from anybody, so it can do nothing.
    fn show(&self, code: String, r: Request) {
        let f = (|| {
            let For::Show(drive, path) = self.use_code(&code).context("too old")? else { bail!("not for this") };
            let vfs = self.drive(&drive)?;
            Ok((kind(&path).context("no preview")?, vfs.stat(&path)?.size, vfs.open(&path)?, vfs))
        })();
        let Ok((kind, size, h, vfs)) = f else {
            let _ = r.respond(Response::empty(404));
            return;
        };
        let part = range(&head(&r, "Range"), size);
        // A part is short: a video that waits must not hold a thread for hours.
        let (from, to) = part.map_or((0, size), |(a, b)| (a, b.min(a + (8 << 20))));
        let mut hs = vec![
            header("Content-Type", kind),
            header("Accept-Ranges", "bytes"),
            header("X-Content-Type-Options", "nosniff"),
            header("Cache-Control", "no-store"),
            header("Cross-Origin-Resource-Policy", "same-origin"),
            // The reader for PDF files in some browsers does not work in a sandbox.
            header("Content-Security-Policy", if kind == "application/pdf" { "default-src 'none'; style-src 'unsafe-inline'; object-src 'self'; frame-ancestors 'self'" } else { "sandbox; default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'self'" }),
        ];
        if part.is_some() {
            hs.push(header("Content-Range", &format!("bytes {from}-{}/{size}", to - 1)));
        }
        let body = Sender { name: String::new(), size: to, at: from, h, vfs };
        let _ = r.respond(Response::new(if part.is_some() { 206 } else { 200 }.into(), hs, body, usize::try_from(to - from).ok(), None).with_chunked_threshold(usize::MAX));
    }

    /// The hashes make the time of the compare the same for all wrong keys.
    fn knows(&self, r: &Request) -> bool {
        let key = head(r, KEY);
        blake3::hash(key.as_bytes()) == blake3::hash(self.key.as_bytes()) || {
            let (h, now) = (hash(&key), state::now());
            let e = self.entry();
            e.lock.is_some() && e.open.iter().any(|(k, until)| *k == h && *until > now)
        }
    }
    /// A damaged file opens nothing.
    fn entry(&self) -> Entry {
        self.dir.read(ENTRY).unwrap_or_default()
    }
    /// A key for this browser, if the password is right.
    fn sign_in(&self, password: &str) -> Result<String> {
        let lock = self.entry().lock.context("this page has no password. Set one with: farfold ui --password")?;
        self.guesses.lock().unwrap().start().map_err(|s| anyhow::anyhow!("too many wrong passwords. Try again in {s} seconds"))?;
        if !lock.opens(password) {
            log!("a wrong password for the page");
            bail!("the password is wrong");
        }
        *self.guesses.lock().unwrap() = Default::default();
        let key = lock::text(&lock::random::<32>());
        self.dir.change(ENTRY, |e: &mut Entry| {
            // Somebody can have changed the password at the same time.
            if e.lock.as_ref() != Some(&lock) {
                bail!("the password changed. Try again");
            }
            let now = state::now();
            e.open.retain(|o| o.1 > now);
            let more = e.open.len().saturating_sub(49);
            e.open.drain(..more);
            e.open.push((hash(&key), now + STAY));
            Ok(())
        })?;
        Ok(key)
    }

    fn code(&self, what: For, who: String) -> String {
        let c = lock::text(&lock::random::<16>());
        let mut all = self.codes.lock().unwrap();
        all.retain(|_, (t, w, _)| t.elapsed() < w.time());
        all.insert(c.clone(), (Instant::now(), what, who));
        c
    }
    fn use_code(&self, code: &str) -> Option<For> {
        let mut all = self.codes.lock().unwrap();
        let (_, c, who) = all.get(code).filter(|(t, w, _)| t.elapsed() < w.time())?.clone();
        if !matches!(c, For::Show(..)) {
            all.remove(code);
        }
        drop(all);
        // The share can have a lock again since then.
        if let For::Save(d, _) | For::Show(d, _) = &c {
            self.may(&who, d).ok()?;
        }
        Some(c)
    }

    fn keys(&self) -> Result<&Arc<Keys>> {
        self.keys.as_ref().context("this page is only for the shares of this computer")
    }
    fn drive(&self, name: &str) -> Result<Arc<Vfs>> {
        #[cfg(target_os = "linux")]
        if let Some(o) = &self.own {
            let folder = self.dir.server()?.shares.remove(name).with_context(|| format!("no share has the name {name:?}"))?.folder;
            let mut all = o.open.lock().unwrap();
            if let Some(e) = all.get_mut(name).filter(|e| e.1 == folder) {
                e.0 = Instant::now();
                return Ok(e.2.clone());
            }
            let v = Vfs::start_small(crate::client::Remote::new((o.to)(name)));
            all.insert(name.into(), (Instant::now(), folder, v.clone()));
            return Ok(v);
        }
        self.keys()?.drives.lock().unwrap().get(name).and_then(|w| w.upgrade()).with_context(|| format!("{name} is not open"))
    }

    /// On the page of the server, a share with a lock opens only for a browser that gave its password.
    #[cfg(not(target_os = "linux"))]
    fn may(&self, _: &str, _: &str) -> Result<()> {
        Ok(())
    }
    #[cfg(target_os = "linux")]
    fn may(&self, who: &str, share: &str) -> Result<()> {
        let Some(o) = &self.own else { return Ok(()) };
        let Some(lock) = self.dir.server()?.shares.remove(share).with_context(|| format!("no share has the name {share:?}"))?.lock else { return Ok(()) };
        let ok = o.keys.lock().unwrap().get(&(who.into(), share.into())).is_some_and(|k| k.0 == lock && k.1 > Instant::now());
        if !ok {
            bail!("{share} is locked");
        }
        Ok(())
    }
    /// The lock of a share, if the password is right. None: it has no lock.
    #[cfg(target_os = "linux")]
    fn opens(&self, share: &str, password: &str) -> Result<Option<lock::Lock>> {
        let Some(l) = self.dir.server()?.shares.remove(share).with_context(|| format!("no share has the name {share:?}"))?.lock else { return Ok(None) };
        self.locks.lock().unwrap().entry(share.into()).or_default().start().map_err(crate::proto::Fault::Wait)?;
        if !l.opens(password) {
            log!("{share}: a wrong password from the page");
            bail!(crate::proto::Fault::WrongPassword);
        }
        self.locks.lock().unwrap().remove(share);
        Ok(Some(l))
    }

    fn file(&self, code: &str) -> Result<Sender> {
        let Some(For::Save(drive, path)) = self.use_code(code) else { bail!("this link is too old. Click on the file again") };
        let vfs = self.drive(&drive)?;
        let size = vfs.stat(&path)?.size;
        let h = vfs.open(&path)?;
        Ok(Sender { name: path.rsplit('/').next().unwrap_or("file").into(), size, at: 0, h, vfs })
    }

    fn checked(&self, r: &mut Request) -> Result<(u16, Value)> {
        let known = self.knows(r);
        if known && *r.method() == Method::Put && r.url().starts_with("/api/upload?") {
            let q = question(r.url())?;
            let (drive, path) = (q["drive"].as_str().context("drive is missing")?, q["path"].as_str().filter(|p| good_path(p) && !p.is_empty()).context("path is missing")?);
            self.may(&who(r), drive)?;
            let size = r.body_length().context("the size is missing")? as u64;
            act::upload(&self.drive(drive)?, path, q["replace"].as_bool().unwrap_or(false), size, r.as_reader())?;
            return Ok((200, json!({})));
        }
        if *r.method() != Method::Post || !(known || ["/api/enter", "/api/door", "/api/signin"].contains(&r.url())) {
            return Ok((403, json!({ "error": "wrong key" })));
        }
        let what = r.url().strip_prefix("/api/").unwrap_or("").to_string();
        let mut body = zeroize::Zeroizing::new(String::new());
        r.as_reader().take(MOST).read_to_string(&mut body)?;
        let q: Value = if body.is_empty() { Value::Null } else { serde_json::from_str(&body)? };
        let text = |n: &str| q[n].as_str().with_context(|| format!("{n} is missing"));
        let dir = &self.dir;
        let who = who(r);
        if let Some(d) = q["drive"].as_str().filter(|_| known && what != "unlock") {
            self.may(&who, d)?;
        }
        if let Some(d) = q["to_drive"].as_str().filter(|_| known) {
            self.may(&who, d)?;
        }
        let path = || text("path").and_then(|p| if good_path(p) { Ok(p) } else { bail!("this is not a good path") });
        match what.as_str() {
            "enter" => {
                self.use_code(text("code")?).filter(|c| matches!(c, For::Page)).context("this address was used already, or it is too old. Start `farfold ui` again")?;
                return Ok((200, json!({ "key": self.key })));
            }
            // Says only if there is a password.
            "door" => return Ok((200, json!({ "password": self.entry().lock.is_some() }))),
            "signin" => return Ok((200, json!({ "key": self.sign_in(text("password")?)? }))),
            "signout" => {
                let h = hash(&head(r, KEY));
                dir.change(ENTRY, |e: &mut Entry| {
                    e.open.retain(|o| o.0 != h);
                    Ok(())
                })?;
            }
            "status" if self.keys.is_none() => return Ok((200, json!({ "computer": state::computer_name(), "version": env!("CARGO_PKG_VERSION"), "only_shares": true, "winfsp": false, "door": self.entry().lock.is_some(), "sharing": self.sharing(&who).unwrap_or_else(|e| json!({ "error": format!("{e:#}") })) }))),
            // The one who knows the old password can set a new one. This browser stays signed in.
            "page" => {
                if self.entry().lock.is_some() {
                    self.sign_in(text("old")?)?;
                }
                let new = text("new")?;
                set_password(dir, Some(new))?;
                return Ok((200, json!({ "key": self.sign_in(new)? })));
            }
            #[cfg(target_os = "linux")]
            _ if what.starts_with("share/") => {
                if dir.server()?.shares.is_empty() {
                    bail!("this computer shares no folder");
                }
                // `none` is a word: a missing one must not take or give anything.
                let access = || Ok(match text("access")? {
                    "write" => Some(state::Access::Write),
                    "read" => Some(state::Access::Read),
                    "none" => None,
                    _ => bail!("the access is not known"),
                });
                match &what[6..] {
                    "invite" => {
                        let shares: Vec<String> = serde_json::from_value(q["shares"].clone()).context("shares is missing")?;
                        // An empty list means all drives. The page must say so.
                        if shares.is_empty() != (q["all"] == true) {
                            bail!("select the drives for the invite");
                        }
                        let t = act::invite(dir, &shares, q["hours"].as_u64().context("hours is missing")?, access()?.context("an invite must allow something")?)?;
                        return Ok((200, json!({ "invite": t })));
                    }
                    "cancel" => act::cancel_invite(dir, text("invite")?)?,
                    "allow" => act::allow(dir, text("computer")?, if q["later"] == true { None } else { Some(text("share")?) }, access()?)?,
                    "remove" => act::remove_device(dir, text("computer")?)?,
                    "places" => return Ok((200, json!({ "places": act::places(dir)?.into_iter().map(|(p, l)| json!({ "at": p, "folders": l })).collect::<Vec<_>>() }))),
                    "add" => act::share_at(dir, text("place")?, text("folder")?, text("name")?, q["private"].as_bool().context("private is missing")?)?,
                    "set" => {
                        let (n, days) = (text("share")?, q["days"].as_u64().filter(|d| (1..=3650).contains(d)).context("deleted files can stay 1 to 3650 days")?);
                        let private = q["private"].as_bool().context("private is missing")?;
                        dir.change_server(|s| {
                            let f = s.shares.get_mut(n).context("the share is gone")?;
                            (f.keep_days, f.private) = (days as u32, private);
                            Ok(())
                        })?;
                    }
                    // Without its password, nobody can take the lock away: also not with a new share.
                    "unshare" => {
                        self.opens(text("share")?, q["password"].as_str().unwrap_or(""))?;
                        act::unshare(dir, text("share")?)?;
                    }
                    "password" => {
                        let n = text("share")?;
                        self.opens(n, q["old"].as_str().unwrap_or(""))?;
                        let new = match text("new")? {
                            "" => None,
                            p => Some(lock::Lock::new(p, q["hours"].as_u64().filter(|h| (1..=720).contains(h)).context("the time can be 1 hour to 720 hours")? * 60)?),
                        };
                        act::set_lock(dir, n, new)?;
                    }
                    _ => return Ok((404, json!({ "error": "not found" }))),
                }
            }
            "code" => return Ok((200, json!({ "code": self.code(For::Page, who), "port": self.port }))),
            "ticket" => return Ok((200, json!({ "code": self.code(if q["show"] == true { For::Show(text("drive")?.into(), path()?.into()) } else { For::Save(text("drive")?.into(), path()?.into()) }, who) }))),
            "text" => return Ok((200, self.text(text("drive")?, path()?)?)),
            "search" => {
                let (l, all) = act::search(&*self.drive(text("drive")?)?, path()?, text("text")?, 300)?;
                let l: Vec<_> = l.into_iter().map(|(at, e)| json!({ "at": at, "name": e.name, "dir": e.attr.kind == Kind::Dir, "size": e.attr.size, "time": e.attr.mtime / 1_000_000 })).collect();
                return Ok((200, json!({ "entries": l, "all": all })));
            }
            #[cfg(target_os = "linux")]
            "unlock" if self.own.is_some() => {
                let n = text("drive")?;
                if let (Some(l), Some(o)) = (self.opens(n, text("password")?)?, &self.own) {
                    let until = Instant::now() + Duration::from_secs(l.minutes * 60);
                    o.keys.lock().unwrap().insert((who, n.into()), (l, until));
                }
            }
            #[cfg(target_os = "linux")]
            "lock" if self.own.is_some() => {
                if let Some(o) = &self.own {
                    o.keys.lock().unwrap().remove(&(who, text("drive")?.into()));
                }
            }
            "mkdir" => {
                self.drive(text("drive")?)?.make_dir(path()?)?;
            }
            "stay" => crate::stay::start(self.drive(text("drive")?)?, text("drive")?, path()?, q["back"] == true)?,
            "stay-state" => {
                let w = crate::stay::state(text("drive")?, path()?).context("farfold started again in the meantime. Look if the folder is complete, and try it again")?;
                let (done, error) = match w.end { None => (None, None), Some(Ok(d)) => (Some(d), None), Some(Err(e)) => (None, Some(e)) };
                return Ok((200, json!({ "bytes": w.bytes, "done": done, "error": error })));
            }
            "stays" => {
                let v = self.drive(text("drive")?)?;
                let l: Vec<_> = v.here().map(|h| h.roots().into_iter().map(|r| r.0).collect()).unwrap_or_default();
                return Ok((200, json!({ "stays": l })));
            }
            "remove" => act::remove(&*self.drive(text("drive")?)?, path()?)?,
            "rename" => {
                let to = text("to")?;
                if !good_path(to) || to.is_empty() {
                    bail!("this is not a good name");
                }
                let (from, link) = (text("drive")?, q["also"] == true);
                match q["to_drive"].as_str().filter(|d| *d != from || link) {
                    Some(there) => {
                        if self.keys.is_some() {
                            let c = dir.client()?.shares;
                            if c.get(from).map(|r| r.server) != c.get(there).map(|r| r.server) {
                                bail!("{from} and {there} are on different computers. Copy it instead");
                            }
                        }
                        act::move_to(&*self.drive(from)?, path()?, &*self.drive(there)?, to, link)?;
                    }
                    None => self.drive(from)?.rename(path()?, to, false)?,
                }
            }
            // Files from outside: `have.rs` asks.
            "have" => {
                let files: Vec<crate::proto::Want> = serde_json::from_value(q["files"].clone())?;
                let (found, left) = self.drive(text("drive")?)?.remote().have(&files)?;
                return Ok((200, json!({ "found": found, "left": left })));
            }
            // Where else a file is. The names of the drives are the ones of this computer.
            "places" => {
                let from = text("drive")?;
                let l = self.drive(from)?.remote().places(path()?)?;
                let c = if self.keys.is_some() { dir.client()?.shares } else { Default::default() };
                let server = c.get(from).map(|r| r.server);
                let l: Vec<_> = l
                    .into_iter()
                    .map(|(share, path)| {
                        let here = if self.keys.is_some() { c.iter().find(|(_, r)| Some(r.server) == server && r.share == share).map(|(n, _)| n.clone()) } else { Some(share.clone()) };
                        json!({ "drive": here, "share": share, "path": path })
                    })
                    .collect();
                return Ok((200, json!({ "places": l })));
            }
            "trash" => {
                let (files, count, size) = self.drive(text("drive")?)?.remote().trash()?;
                return Ok((200, json!({ "files": files, "count": count, "size": size })));
            }
            // An empty list must not mean all.
            "purge" => {
                let ids: Vec<String> = if q["all"] == true { vec![] } else { serde_json::from_value(q["ids"].clone()).context("ids is missing")? };
                self.drive(text("drive")?)?.remote().purge(ids, q["all"] == true)?;
            }
            "status" => return Ok((200, self.status(&who)?)),
            "list" => return Ok((200, self.list(text("drive")?, path()?)?)),
            "old" => return Ok((200, json!({ "old": self.drive(text("drive")?)?.remote().old(path()?)? }))),
            "restore" => return Ok((200, json!({ "path": self.drive(text("drive")?)?.remote().restore(text("id")?)? }))),
            // All that follows is for the drives of this computer.
            _ if self.keys.is_none() => bail!("this page is only for the shares of this computer"),
            "unlock" => self.keys()?.unlock(text("drive")?, text("password")?)?,
            "lock" => self.keys()?.lock(text("drive")?)?,
            "keep" => act::keep(dir, text("drive")?, path()?)?,
            "unkeep" => act::unkeep(dir, text("drive")?, path()?)?,
            "open" => {
                act::open(dir, text("drive")?, None, None)?;
            }
            "forget" => act::forget(dir, text("drive")?, q["force"].as_bool().unwrap_or(false))?,
            "direct" => dir.change_client(|c| {
                c.direct_only = q["on"].as_bool() == Some(true);
                Ok(())
            })?,
            "allow" => {
                let (p, on) = (text("program")?.to_lowercase(), q["on"].as_bool() == Some(true));
                dir.change_client(|c| {
                    if on { c.allowed.insert(p) } else { c.allowed.remove(&p) };
                    Ok(())
                })?
            }
            "space" => dir.change_client(|c| {
                c.copies_gb = q["gb"].as_u64();
                Ok(())
            })?,
            "auto" => dir.change_client(|c| {
                let id: iroh::EndpointId = text("server")?.parse()?;
                c.servers.get_mut(&id).context("this computer is not known")?.all = q["on"].as_bool().context("on is missing")?;
                Ok(())
            })?,
            "join" => {
                if dir.client()?.parent.is_none() {
                    bail!("this computer has no folder for the drives yet: farfold folder <path>");
                }
                agent::add_server(&Net::Internet, dir, text("invite")?.trim())?;
            }
            _ => return Ok((404, json!({ "error": "not found" }))),
        }
        Ok((200, json!({})))
    }

    fn problems(&self, s: &agent::Status) -> Vec<String> {
        // The page of a server shows its own.
        let own = if self.keys.is_none() { self.dir.read::<Vec<crate::proto::Notice>>(crate::notice::FILE).unwrap_or_default() } else { vec![] };
        s.notices.iter().chain(&own).map(|n| n.text.clone()).collect()
    }

    fn status(&self, who: &str) -> Result<Value> {
        let dir = &self.dir;
        let (c, s) = (dir.client()?, dir.read::<agent::Status>(agent::STATUS)?);
        let drives: Vec<_> = c
            .shares
            .iter()
            .map(|(n, r)| json!({ "name": n, "share": r.share, "server": r.server.to_string(), "at": c.at(n), "keep": r.keep, "locked": r.locked, "status": s.drives.get(n) }))
            .collect();
        let servers: Vec<_> = s
            .servers
            .iter()
            .map(|(id, v)| json!({ "id": id.to_string(), "name": v.name, "now": v.now, "drives": v.drives.as_ref().map(|l| l.iter().map(|d| json!({ "name": d.name, "write": d.write, "locked": d.locked })).collect::<Vec<_>>()), "all": c.servers.get(id).is_some_and(|s| s.all) }))
            .collect();
        Ok(json!({ "computer": state::computer_name(), "version": env!("CARGO_PKG_VERSION"), "parent": c.parent, "gb": c.copies_gb, "direct": c.direct_only, "allowed": c.allowed, "copies": s.copies, "tight": s.tight, "problems": self.problems(&s), "door": self.entry().lock.is_some(), "winfsp": cfg!(all(windows, feature = "winfsp")), "drives": drives, "servers": servers, "sharing": self.sharing(who).unwrap_or_else(|e| json!({ "error": format!("{e:#}") })) }))
    }

    #[cfg(not(target_os = "linux"))]
    fn sharing(&self, _: &str) -> Result<Value> {
        Ok(Value::Null)
    }

    /// The folders that this computer shares, and who has access. No secret is in it.
    #[cfg(target_os = "linux")]
    fn sharing(&self, who: &str) -> Result<Value> {
        let s = self.dir.server()?;
        if s.shares.is_empty() {
            // The service of the shares can belong to another user, and then this one cannot see them.
            let other = self.keys.is_some() && !state::is_root() && std::path::Path::new("/var/lib/farfold").exists();
            return Ok(if other { json!({ "other": true }) } else { Value::Null });
        }
        let runs = self.keys.is_none() || self.dir.runs("server");
        let here: Vec<iroh::EndpointId> = if runs { self.dir.read(crate::SERVER_STATUS)? } else { vec![] };
        let now = state::now();
        Ok(json!({
            "runs": runs,
            "shares": s.shares.iter().map(|(n, f)| json!({ "name": n, "folder": f.folder, "private": f.private, "password": f.lock.is_some(), "open": self.may(who, n).is_ok(), "days": f.keep_days, "disk": self.disks.look(f) })).collect::<Vec<_>>(),
            "computers": s.devices.iter().map(|d| json!({
                "id": d.key.to_string(), "name": d.name, "added": d.added, "here": here.contains(&d.key), "later": d.all,
                "access": s.shares.iter().map(|(n, f)| (n.clone(), json!(d.access(n, f)))).collect::<serde_json::Map<_, _>>(),
            })).collect::<Vec<_>>(),
            "invites": s.invites.iter().filter(|i| i.expires > now).map(|i| json!({ "id": i.hash, "ends": i.expires, "all": i.all, "shares": i.shares })).collect::<Vec<_>>(),
        }))
    }

    /// The start of a file, if it is text.
    fn text(&self, drive: &str, path: &str) -> Result<Value> {
        let vfs = self.drive(drive)?;
        let size = vfs.stat(path)?.size;
        let mut b = vfs.read(&vfs.open(path)?, 0, BLOCK as u32)?;
        if b.contains(&0) {
            return Ok(json!({ "text": null, "size": size }));
        }
        // The end can be in the middle of a letter.
        if let Err(e) = std::str::from_utf8(&b)
            && e.error_len().is_none()
        {
            b.truncate(e.valid_up_to());
        }
        Ok(json!({ "text": String::from_utf8_lossy(&b), "size": size, "all": b.len() as u64 == size }))
    }

    fn list(&self, drive: &str, path: &str) -> Result<Value> {
        let vfs = self.drive(drive)?;
        let kept = if self.keys.is_some() { self.dir.client()?.shares.remove(drive).map(|r| r.keep).unwrap_or_default() } else { vec![] };
        let all: Vec<_> = vfs
            .list(path)?
            .iter()
            .map(|e| {
                let at = join(path, &e.name);
                let dir = e.attr.kind == Kind::Dir;
                let here = (!dir && self.keys.is_some()).then(|| vfs.local().map_or(0, |l| l.shelf.how_much(e.attr.version, e.attr.size.div_ceil(BLOCK))));
                let only = vfs.here().map_or(0, |h| if h.place(&at).is_some() { 2 } else { h.is_in(&at) as u8 });
                json!({ "name": e.name, "dir": dir, "size": e.attr.size, "time": e.attr.mtime / 1_000_000, "only": only, "here": here, "kept": kept.contains(&at), "inside": kept.iter().any(|k| *k != at && sync::inside(&at, k)) })
            })
            .collect();
        Ok(json!({ "entries": all, "write": vfs.remote().can_write() }))
    }
}

/// A file on its way to the browser.
struct Sender {
    name: String,
    size: u64,
    at: u64,
    h: Handle,
    vfs: Arc<Vfs>,
}
impl Read for Sender {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let len = (self.size - self.at).min(buf.len() as u64).min(1 << 20) as u32;
        let d = self.vfs.read(&self.h, self.at, len).map_err(std::io::Error::other)?;
        // Shorter than it was: an error, not a file that looks complete.
        if d.is_empty() && len > 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        buf[..d.len()].copy_from_slice(&d);
        self.at += d.len() as u64;
        Ok(d.len())
    }
}

/// The address of the page, with a code that works one time. So the key itself is never in the
/// list of the running programs.
pub fn address(dir: &Dir) -> Result<String> {
    // Drives and shares: the page of the drives shows both. Only shares: they have their own.
    let v = call(dir, "code", &Value::Null).or_else(|e| {
        call_at(dir, SERVER_FILE, "code", &Value::Null).map_err(|_| {
            if cfg!(target_os = "linux") && !state::is_root() && std::path::Path::new("/var/lib/farfold").exists() { e.context("no drives here. For the shares of this computer: sudo farfold ui") } else { e }
        })
    })?;
    Ok(format!("http://127.0.0.1:{}/#{}", v["port"], v["code"].as_str().context("no code")?))
}

/// Asks the running service.
/// The drives of this computer, and how they are. On Windows, only administrators can read the files of
/// the service, because keys are in them. The service tells the person of this computer the rest.
pub fn drives(dir: &Dir) -> Result<(state::Client, agent::Status)> {
    match dir.client() {
        Ok(c) => return Ok((c, dir.read(agent::STATUS)?)),
        Err(e) if !cfg!(windows) => return Err(e),
        Err(_) => {}
    }
    seen(&call(dir, "status", &Value::Null)?)
}

pub(crate) fn seen(v: &Value) -> Result<(state::Client, agent::Status)> {
    let mut c = state::Client { parent: serde_json::from_value(v["parent"].clone())?, ..Default::default() };
    let mut s = agent::Status { copies: serde_json::from_value(v["copies"].clone())?, tight: v["tight"] == true, ..Default::default() };
    for d in v["drives"].as_array().context("the service gave no list of drives")? {
        let text = |k: &str| d[k].as_str().context("the answer of the service is wrong");
        let mut r = state::Remote::new(text("server")?.parse()?, text("share")?, serde_json::from_value(d["at"].clone())?);
        (r.keep, r.locked) = (serde_json::from_value(d["keep"].clone())?, d["locked"] == true);
        if !d["status"].is_null() {
            s.drives.insert(text("name")?.into(), serde_json::from_value(d["status"].clone())?);
        }
        c.shares.insert(text("name")?.into(), r);
    }
    for t in v["problems"].as_array().into_iter().flatten().filter_map(|t| t.as_str()) {
        s.notices.push(crate::proto::Notice { id: String::new(), text: t.into() });
    }
    Ok((c, s))
}

pub fn call(dir: &Dir, what: &str, q: &Value) -> Result<Value> {
    call_at(dir, FILE, what, q)
}

fn call_at(dir: &Dir, file: &str, what: &str, q: &Value) -> Result<Value> {
    let door: Door = dir.read(file)?;
    let stopped = "farfold does not run: farfold service install";
    if door.port == 0 {
        bail!(stopped);
    }
    let mut s = TcpStream::connect(("127.0.0.1", door.port)).context(stopped)?;
    s.set_read_timeout(Some(Duration::from_secs(60)))?;
    let body = q.to_string();
    // One write, and the string with the password does not live long.
    let all = zeroize::Zeroizing::new(format!(
        "POST /api/{what} HTTP/1.0\r\nHost: 127.0.0.1:{}\r\n{KEY}: {}\r\nContent-Length: {}\r\n\r\n{body}",
        door.port,
        door.key,
        body.len()
    ));
    s.write_all(all.as_bytes())?;
    let mut t = String::new();
    s.read_to_string(&mut t)?;
    let (_, body) = t.split_once("\r\n\r\n").context("the service gave no answer")?;
    let v: Value = serde_json::from_str(body)?;
    if let Some(e) = v["error"].as_str() {
        bail!("{e}");
    }
    Ok(v)
}
