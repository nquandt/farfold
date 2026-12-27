//! farfold's own connections: iroh, with a key for each computer. No addresses and no open ports.
use crate::proto::*;
#[cfg(target_os = "linux")]
use crate::state::Dir;
use crate::state::{Remote, Ticket};
use crate::transport::{Connect, QUIET, Stream};
use anyhow::{Context, Result, bail};
use iroh::endpoint::{Connection, ConnectionError, QuicTransportConfig, RecvStream, SendStream, VarInt, presets};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMode, SecretKey, TransportAddr};
use serde::{Deserialize, Serialize};
use iroh_mdns_address_lookup::MdnsAddressLookup;
use std::io::{self, Read, Write};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tokio::runtime::{Handle, Runtime};
use tokio::time::timeout;

const ALPN: &[u8] = b"farfold/2";
const DIAL: Duration = Duration::from_secs(12);

pub fn runtime() -> Result<Runtime> {
    // Each stream of the server uses a thread while it is open.
    Ok(tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .max_blocking_threads(2100)
        .build()?)
}

/// Where the other computers are.
#[derive(Clone)]
pub enum Net {
    /// The local network, and the public servers of n0 for other places.
    Internet,
    /// Tests: only this computer, and the addresses are known.
    #[cfg_attr(not(test), allow(dead_code))]
    Test(iroh::address_lookup::memory::MemoryLookup),
}

async fn bind(net: &Net, key: SecretKey, server: bool) -> Result<Endpoint> {
    let config = QuicTransportConfig::builder()
        // A computer that slept or lost its network notices it soon.
        .max_idle_timeout(Some(Duration::from_secs(10).try_into()?))
        .keep_alive_interval(Duration::from_secs(3))
        .max_concurrent_bidi_streams(VarInt::from_u32(if server { 1024 } else { 0 }))
        .max_concurrent_uni_streams(VarInt::from_u32(0))
        .stream_receive_window(VarInt::from_u32(4 << 20))
        .send_window(32 << 20)
        .build();
    let b = match net {
        Net::Internet => Endpoint::builder(presets::N0),
        Net::Test(all) => Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .address_lookup(all.clone()),
    };
    let b = b.secret_key(key).transport_config(config);
    // To try a network without a direct way.
    #[cfg(debug_assertions)]
    let b = if std::env::var_os("FARFOLD_ONLY_RELAY").is_some() { b.clear_ip_transports() } else { b };
    let b = if server { b.alpns(vec![ALPN.to_vec()]) } else { b };
    let ep = b.bind().await.context("cannot open a network port")?;
    match net {
        Net::Test(all) => all.add_endpoint_info(ep.addr()),
        Net::Internet => match MdnsAddressLookup::builder()
            .service_name("farfold")
            .advertise(server)
            .build(ep.id())
        {
            Ok(mdns) => ep.address_lookup()?.add(mdns),
            Err(e) => log!("no search on the local network: {e:#}"),
        },
    }
    Ok(ep)
}

/// The longest wait for a server with busy storage.
const BUSY: Duration = Duration::from_secs(100);

/// An iroh stream for code that waits. Not for use on a thread of the runtime.
struct Blocking {
    send: SendStream,
    recv: RecvStream,
    conn: Connection,
    rt: Handle,
    /// The longest wait for data.
    quiet: Option<Duration>,
    /// The server can need long for an answer, if its storage is busy.
    patient: bool,
    stop: Option<crate::transport::Stop>,
}

impl Blocking {
    /// A connection that gives no answer is dead, also for the other streams.
    fn late(&self) -> io::Error {
        self.conn.close(1u32.into(), b"no answer");
        io::ErrorKind::TimedOut.into()
    }
}

impl Read for Blocking {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let (rt, quiet) = (self.rt.clone(), self.quiet);
        let recv = &mut self.recv;
        if let Some(stop) = &self.stop {
            // iroh ends the stream when the other computer goes away. This timer is only for us.
            loop {
                match rt.block_on(async { timeout(Duration::from_secs(1), recv.read(buf)).await }) {
                    Ok(r) => return Ok(r.map_err(io::Error::other)?.unwrap_or(0)),
                    Err(_) if stop() => return Err(io::ErrorKind::ConnectionAborted.into()),
                    Err(_) => {}
                }
            }
        }
        let (conn, patient) = (&self.conn, self.patient);
        let r = rt.block_on(async {
            let Some(q) = quiet else { return Some(recv.read(buf).await) };
            let start = Instant::now();
            loop {
                let heard = conn.stats().udp_rx.datagrams;
                match timeout(q, recv.read(buf)).await {
                    Ok(r) => return Some(r),
                    // The other computer is there, so it only needs more time.
                    Err(_) if patient && start.elapsed() < BUSY && conn.stats().udp_rx.datagrams > heard => {}
                    Err(_) => return None,
                }
            }
        });
        match r {
            None => Err(self.late()),
            Some(r) => Ok(r.map_err(io::Error::other)?.unwrap_or(0)),
        }
    }
}

impl Write for Blocking {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.write_all(buf)?;
        Ok(buf.len())
    }
    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        let rt = self.rt.clone();
        let send = &mut self.send;
        match rt.block_on(async { timeout(Duration::from_secs(60), send.write_all(buf)).await }) {
            Ok(r) => r.map_err(io::Error::other),
            Err(_) => Err(self.late()),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

// ---- the computer that uses a share ----

/// A request waits this long for a connection that was lost a moment ago. After it, all
/// requests fail at once, until the other computer is back. A drive must not hang, and it can
/// work without the server.
const GRACE: Duration = Duration::from_secs(3);
/// The longest time between two tries to connect.
const LOOK: Duration = Duration::from_secs(5);
/// The shortest time between two new starts because of a relay.
const AGAIN: Duration = Duration::from_secs(600);
const RETRY: Duration = Duration::from_secs(10);
/// The time between two tries after the other computer said no.
const REFUSED: Duration = Duration::from_secs(10);
const NO_ACCESS: u32 = 2;

/// This computer on the network. All links use it.
pub struct Node {
    rt: Runtime,
    ep: Endpoint,
    /// One connection for each server. All its shares use it.
    wires: Mutex<HashMap<EndpointId, Weak<Wire>>>,
    direct: Arc<AtomicBool>,
}

impl Node {
    pub fn new(net: &Net, key: SecretKey) -> Result<Arc<Self>> {
        let rt = runtime()?;
        let ep = rt.block_on(bind(net, key, false))?;
        Ok(Arc::new(Node { rt, ep, wires: Default::default(), direct: Default::default() }))
    }
}

impl Node {
    /// The servers then know at once that this computer is gone. If not, they keep the old way for
    /// some time, and a part of the data of the next connection goes through a relay.
    pub fn close(&self) {
        let _ = self.rt.block_on(async { timeout(Duration::from_secs(2), self.ep.close()).await });
    }
    pub fn set_direct(&self, on: bool) {
        self.direct.store(on, Ordering::Relaxed);
    }
}
impl Drop for Node {
    fn drop(&mut self) {
        self.close();
    }
}

/// How a link is now, for `farfold status`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Now {
    Connected {
        path: String,
        /// Data goes through a relay, all of it or a part.
        #[serde(default)]
        relay: bool,
    },
    Offline { error: String },
    Refused,
}

struct Line {
    conn: Option<Connection>,
    /// When the connection got lost, or when the link started.
    since: Instant,
    refused: bool,
    error: String,
    /// When `conn` started.
    start: Instant,
    /// The last look at the way of the data.
    relay: bool,
    /// So many looks in a row showed a long round trip.
    slow: u32,
}

struct Shared {
    /// No files through a relay. It only helps to find the direct way.
    direct: Arc<AtomicBool>,
    line: Mutex<Line>,
    changed: Condvar,
    /// Dial now.
    dial: Notify,
}

/// The connection to one server. A task keeps it open and dials again.
struct Wire {
    shared: Arc<Shared>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Wire {
    fn drop(&mut self) {
        self.task.abort();
        if let Some(c) = &self.shared.line.lock().unwrap().conn {
            c.close(0u32.into(), b"bye");
        }
    }
}

/// One share of a server.
pub struct Link {
    node: Arc<Node>,
    to: Remote,
    wire: Arc<Wire>,
    received: Arc<AtomicU64>,
    token: Mutex<Option<Id>>,
}

impl Link {
    pub fn new(node: Arc<Node>, to: Remote) -> Self {
        let mut wires = node.wires.lock().unwrap();
        let wire = wires.get(&to.server).and_then(Weak::upgrade).unwrap_or_else(|| {
            let shared = Arc::new(Shared {
                line: Mutex::new(Line {
                    conn: None,
                    since: Instant::now(),
                    refused: false,
                    error: "not connected yet".into(),
                    start: Instant::now(),
                    relay: false,
                    slow: 0,
                }),
                direct: node.direct.clone(),
                changed: Condvar::new(),
                dial: Notify::new(),
            });
            let task = node.rt.spawn(keep(node.ep.clone(), to.server, shared.clone()));
            Arc::new(Wire { shared, task })
        });
        wires.retain(|_, w| w.strong_count() > 0);
        wires.insert(to.server, Arc::downgrade(&wire));
        drop(wires);
        Link { node, to, wire, received: Default::default(), token: Default::default() }
    }

    fn connection(&self) -> io::Result<Connection> {
        let mut l = self.wire.shared.line.lock().unwrap();
        loop {
            if let Some(c) = &l.conn {
                if c.close_reason().is_none() {
                    if !self.wire.shared.direct.load(Ordering::Relaxed) || is_direct(c) {
                        return Ok(c.clone());
                    }
                    // The direct way comes a moment after the first contact.
                    let left = GRACE.saturating_sub(l.start.elapsed());
                    if left.is_zero() {
                        return Err(io::Error::new(io::ErrorKind::NotConnected, NO_DIRECT));
                    }
                    l = self.wire.shared.changed.wait_timeout(l, left.min(Duration::from_millis(50))).unwrap().0;
                    continue;
                }
                l.lost();
            }
            if l.refused {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, Fault::NoAccess));
            }
            let left = GRACE.saturating_sub(l.since.elapsed());
            if left.is_zero() {
                return Err(io::Error::new(io::ErrorKind::NotConnected, l.error.clone()));
            }
            l = self.wire.shared.changed.wait_timeout(l, left).unwrap().0;
        }
    }

    fn open(&self) -> io::Result<Blocking> {
        let conn = self.connection()?;
        let rt = self.node.rt.handle();
        let Ok(r) = rt.block_on(async { timeout(QUIET, conn.open_bi()).await }) else {
            conn.close(1u32.into(), b"no answer");
            return Err(io::ErrorKind::TimedOut.into());
        };
        let (send, recv) = r.map_err(io::Error::other)?;
        Ok(Blocking { send, recv, conn, rt: rt.clone(), quiet: Some(QUIET), patient: true, stop: None })
    }

    /// Uses the invite. After this, the server knows the key of this computer.
    pub fn pair(&self, ticket: &Ticket, name: String) -> Result<()> {
        let mut last = None;
        // Again after a lost answer: the server then knows us already.
        for _ in 0..3 {
            {
                let mut l = self.wire.shared.line.lock().unwrap();
                l.refused = false;
                l.since = Instant::now();
            }
            self.wire.shared.dial.notify_one();
            let r = self.open().and_then(|mut s| {
                send(&mut s, &Request::Pair { magic: MAGIC, version: VERSION, secret: ticket.secret, name: name.clone() })?;
                receive::<Response>(&mut s)
            });
            match r {
                Ok(Response::Paired) => return Ok(()),
                Ok(Response::Error(f)) => {
                    // A server that does not know us closes this connection soon. Do not use it again.
                    // But other shares can use it too, and then the server does know us.
                    if Arc::strong_count(&self.wire) == 1
                        && let Some(c) = &self.wire.shared.line.lock().unwrap().conn {
                        c.close(0u32.into(), b"bye");
                    }
                    bail!(f)
                }
                Ok(_) => bail!(Fault::BadVersion),
                Err(e) => last = Some(e),
            }
        }
        Err(last.unwrap()).context("cannot reach the computer that made the invite. Is it on, and does farfold run there?")
    }

    /// Gives the password to the server.
    pub fn unlock(&self, share: &str, password: &str) -> io::Result<(Id, [u8; 32], u64)> {
        let mut s = self.open()?;
        send(&mut s, &Request::Unlock { magic: MAGIC, version: VERSION, share: share.into(), password: password.into() })?;
        match receive(&mut s)? {
            Response::Unlocked { token, seal, minutes } => Ok((token, seal, minutes)),
            Response::Error(e) => Err(io::Error::other(e)),
            _ => Err(io::Error::other(Fault::BadVersion)),
        }
    }
    pub fn set_token(&self, t: Id) {
        *self.token.lock().unwrap() = Some(t);
    }
    pub fn has_token(&self) -> bool {
        self.token.lock().unwrap().is_some()
    }

    /// The name of the server, and the drives that it has for this computer. Again after each
    /// change, until `f` is false.
    pub fn drives(&self, stop: crate::transport::Stop, mut f: impl FnMut(String, Vec<Offer>) -> bool) -> io::Result<()> {
        let mut s = self.open()?;
        send(&mut s, &Request::Drives { magic: MAGIC, version: VERSION })?;
        s.stop = Some(stop);
        loop {
            match receive(&mut s)? {
                Response::Drives { name, drives } if f(name.clone(), drives.clone()) => {}
                Response::Drives { .. } => return Ok(()),
                Response::Error(e) => return Err(io::Error::other(e)),
                _ => return Err(io::Error::other(Fault::BadVersion)),
            }
        }
    }

    /// The problems of the server. Again after each change.
    pub fn notices(&self, stop: crate::transport::Stop, mut f: impl FnMut(Vec<Notice>)) -> io::Result<()> {
        let mut s = self.open()?;
        send(&mut s, &Request::Notices { magic: MAGIC, version: VERSION })?;
        s.stop = Some(stop);
        loop {
            match receive(&mut s)? {
                Response::Notices(l) => f(l),
                Response::Error(e) => return Err(io::Error::other(e)),
                _ => return Err(io::Error::other(Fault::BadVersion)),
            }
        }
    }

    pub fn now(&self) -> Now {
        let l = self.wire.shared.line.lock().unwrap();
        match &l.conn {
            Some(c) if c.close_reason().is_none() => {
                if self.wire.shared.direct.load(Ordering::Relaxed) && !is_direct(c) && l.start.elapsed() > GRACE {
                    return Now::Offline { error: NO_DIRECT.into() };
                }
                Now::Connected { path: way(c), relay: l.relay }
            }
            _ if l.refused => Now::Refused,
            _ => Now::Offline { error: l.error.clone() },
        }
    }

    pub fn received(&self) -> u64 {
        self.received.load(Ordering::Relaxed)
    }
}

impl Line {
    fn lost(&mut self) {
        self.conn = None;
        self.since = Instant::now();
        self.error = "the connection got lost".into();
    }
}

const NO_DIRECT: &str = "there is no direct way to the other computer, and this one may not use a relay";

fn is_direct(c: &Connection) -> bool {
    c.paths().iter().any(|p| p.is_selected() && !p.is_relay())
}

/// Where the bytes of a connection went since the last look.
#[derive(Clone, Copy, Debug, Default)]
struct Flow {
    direct: u64,
    relay: u64,
}
impl Flow {
    fn of(c: &Connection) -> Self {
        let mut f = Flow::default();
        for p in c.paths().iter() {
            let s = p.stats();
            *(if p.is_relay() { &mut f.relay } else { &mut f.direct }) += s.udp_rx.bytes + s.udp_tx.bytes;
        }
        f
    }
    /// More than the few packets that keep a spare way open.
    fn uses_relay(self, was: Flow) -> bool {
        self.relay.saturating_sub(was.relay) > 64 << 10
    }
}

/// Looks at the way of the data for as long as the connection lives. Ends if the connection must start
/// again: with a direct way, nothing may go through a relay. iroh does it in some cases.
async fn look(c: &Connection, shared: &Shared, again: &mut Option<Instant>) {
    let (mut was, mut bad, mut direct) = (Flow::of(c), 0, false);
    loop {
        tokio::time::sleep(LOOK).await;
        let now = Flow::of(c);
        let (is, uses) = (is_direct(c), now.uses_relay(was));
        let has = c.paths().iter().any(|p| !p.is_relay());
        let long = c.paths().iter().find(|p| p.is_selected()).is_some_and(|p| p.rtt() > LONG);
        {
            let mut l = shared.line.lock().unwrap();
            l.relay = !is || uses;
            l.slow = if long { l.slow + 1 } else { 0 };
        }
        // Open streams would go on through the relay.
        if direct && !is && shared.direct.load(Ordering::Relaxed) {
            log!("the direct way is gone");
            return;
        }
        bad = if has && uses { bad + 1 } else { 0 };
        if bad >= 2 && again.is_none_or(|t| t.elapsed() > AGAIN) {
            log!("data goes through a relay, but there is a direct way. It connects again");
            *again = Some(Instant::now());
            return;
        }
        (was, direct) = (now, is);
    }
}

/// With such a round trip, a program waits too long for each file that it saves.
const LONG: Duration = Duration::from_millis(20);

/// The way that the data goes now.
fn way(c: &Connection) -> String {
    let paths = c.paths();
    let Some(p) = paths.iter().find(|p| p.is_selected()) else { return "no way yet".into() };
    let how = if p.is_relay() { "through a relay" } else { "direct" };
    let at = match p.remote_addr() {
        TransportAddr::Ip(a) => a.to_string(),
        TransportAddr::Relay(u) => u.to_string(),
        a => format!("{a:?}"),
    };
    format!("{how}, {at}, {:.1} ms", p.rtt().as_secs_f64() * 1000.0)
}

/// Keeps one connection open, for as long as the link lives.
async fn keep(ep: Endpoint, server: EndpointId, shared: Arc<Shared>) {
    let mut wait = Duration::from_millis(200);
    let mut again = None;
    loop {
        match timeout(DIAL, ep.connect(EndpointAddr::from(server), ALPN)).await {
            Ok(Ok(c)) => {
                {
                    let mut l = shared.line.lock().unwrap();
                    l.conn = Some(c.clone());
                    l.refused = false;
                    l.start = Instant::now();
                    l.relay = false;
                }
                shared.changed.notify_all();
                let start = Instant::now();
                tokio::select! {
                    _ = c.closed() => {}
                    _ = look(&c, &shared, &mut again) => c.close(0u32.into(), b"again"),
                }
                let why = c.closed().await;
                log!("the connection ended after {:.0} s: {why}", start.elapsed().as_secs_f64());
                let mut l = shared.line.lock().unwrap();
                // A reader can be first to see that it is lost.
                if l.conn.is_some() {
                    l.lost();
                }
                l.refused = matches!(&why, ConnectionError::ApplicationClosed(a) if a.error_code == NO_ACCESS.into());
                if start.elapsed() > RETRY {
                    wait = Duration::from_millis(200);
                }
                if l.refused {
                    wait = REFUSED;
                }
            }
            Ok(Err(e)) => shared.line.lock().unwrap().error = e.to_string(),
            Err(_) => shared.line.lock().unwrap().error = "the other computer does not answer".into(),
        }
        shared.changed.notify_all();
        tokio::select! {
            _ = tokio::time::sleep(wait) => wait = (wait * 2).min(RETRY),
            _ = shared.dial.notified() => wait = Duration::from_millis(200),
        }
    }
}

impl Connect for Link {
    fn connect(&self) -> io::Result<Box<dyn Stream>> {
        Ok(Box::new(Counted(self.open()?, self.received.clone())))
    }
    fn share(&self) -> &str {
        &self.to.share
    }
    fn token(&self) -> Option<Id> {
        *self.token.lock().unwrap()
    }
    fn slow(&self) -> bool {
        self.wire.shared.line.lock().unwrap().slow >= 2
    }
    fn locked(&self) {
        *self.token.lock().unwrap() = None;
    }
    fn connect_quiet(&self, stop: crate::transport::Stop) -> io::Result<Box<dyn Stream>> {
        let mut s = self.open()?;
        s.stop = Some(stop);
        Ok(Box::new(Counted(s, self.received.clone())))
    }
}

struct Counted(Blocking, Arc<AtomicU64>);
impl Read for Counted {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.0.read(buf)?;
        self.1.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}
impl Write for Counted {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }
    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        self.0.write_all(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

// ---- the computer that has the folders ----

#[cfg(target_os = "linux")]
#[cfg_attr(not(test), allow(unused_imports))]
pub use serving::{Serving, start};

#[cfg(target_os = "linux")]
mod serving {
    use super::*;
    use crate::server::Share;
    use crate::change::Caller;
    use crate::lock::{Guesses, Lock, bytes, random};
    use crate::state::{Access, SERVER, Server, now};
    use std::collections::HashMap;
    use std::os::unix::net::UnixStream;
    use std::sync::RwLock;
    use tokio::sync::{Semaphore, watch};

    /// The rules, always as new as the file. Commands in another terminal change the file.
    struct Rules {
        me: Weak<Rules>,
        dir: Dir,
        now: RwLock<Server>,
        changed: watch::Sender<()>,
        notices: watch::Sender<Vec<Notice>>,
        /// The open connections of each computer.
        here: Mutex<HashMap<EndpointId, usize>>,
        /// All computers use the same `Share`: it knows who changes what.
        shares: Mutex<HashMap<String, Arc<Share>>>,
        /// Drives with a lock that a computer opened.
        tokens: Mutex<HashMap<Id, Token>>,
        guesses: Mutex<HashMap<(EndpointId, String), Guesses>>,
        #[cfg(test)]
        conns: Mutex<Vec<Connection>>,
    }

    struct Token {
        key: EndpointId,
        share: String,
        /// A new password ends all tokens.
        lock: Lock,
        until: Instant,
    }

    impl Rules {
        fn load(&self) {
            // No access is the safe answer when the rules are not readable.
            let new = self.dir.server().unwrap_or_else(|e| {
                log!("{e:#}. Nobody has access until this is repaired");
                Server::default()
            });
            *self.now.write().unwrap() = new;
            self.changed.send_replace(());
        }
        fn known(&self, key: &EndpointId) -> bool {
            self.now.read().unwrap().devices.iter().any(|d| d.key == *key)
        }
        fn allowed(&self, key: &EndpointId, share: &str, token: &Option<Id>) -> Result<Access, Fault> {
            let now = self.now.read().unwrap();
            let (f, a) = now.allowed(key, share).ok_or(Fault::NoAccess)?;
            let Some(lock) = &f.lock else { return Ok(a) };
            let tokens = self.tokens.lock().unwrap();
            let t = token.as_ref().and_then(|t| tokens.get(t)).ok_or(Fault::Locked)?;
            let ok = t.key == *key && t.share == share && t.lock == *lock && t.until > Instant::now();
            ok.then_some(a).ok_or(Fault::Locked)
        }
        fn unlock(&self, key: &EndpointId, share: &str, password: &str) -> Result<Response, Fault> {
            let f = self.now.read().unwrap().allowed(key, share).map(|(f, _)| f.clone()).ok_or(Fault::NoAccess)?;
            let seal = bytes(&f.seal).ok_or(Fault::Io("the settings of the drive are damaged".into()))?;
            let token = random();
            let Some(lock) = f.lock else { return Ok(Response::Unlocked { token, seal, minutes: 0 }) };
            let who = (*key, share.to_string());
            self.guesses.lock().unwrap().entry(who.clone()).or_default().start().map_err(Fault::Wait)?;
            if !lock.opens(password) {
                log!("{share}: a wrong password from {}", self.caller(key).name);
                return Err(Fault::WrongPassword);
            }
            self.guesses.lock().unwrap().remove(&who);
            let mut tokens = self.tokens.lock().unwrap();
            tokens.retain(|_, t| t.until > Instant::now());
            let minutes = lock.minutes;
            tokens.insert(token, Token { key: *key, share: share.into(), lock, until: Instant::now() + Duration::from_secs(minutes * 60) });
            Ok(Response::Unlocked { token, seal, minutes })
        }
        /// The name for people, and the key.
        fn caller(&self, key: &EndpointId) -> Caller {
            let now = self.now.read().unwrap();
            let name = now.devices.iter().find(|d| d.key == *key).map(|d| d.name.clone());
            Caller { key: *key.as_bytes(), name: name.unwrap_or_default() }
        }
        /// Looks for problems, and tells all computers about a change.
        fn look(&self, first: bool) {
            let shares: Vec<_> = self.shares.lock().unwrap().values().cloned().collect();
            let mut all: Vec<_> = shares.iter().flat_map(|s| s.notices()).collect();
            all.sort_by(|a, b| a.id.cmp(&b.id));
            all.extend(crate::notice::others(&self.dir));
            if !first && *self.notices.borrow() == all {
                return;
            }
            for n in &all {
                log!("PROBLEM {}", n.text);
            }
            if let Err(e) = self.dir.write(crate::notice::FILE, &all) {
                log!("{e:#}");
            }
            self.notices.send_replace(all);
        }
        /// Every 5 seconds, for each share that somebody used.
        fn tend(&self, prune: bool) {
            let all: Vec<_> = self.shares.lock().unwrap().iter().map(|(n, s)| (n.clone(), s.clone())).collect();
            for (name, share) in all {
                share.tend();
                let days = self.now.read().unwrap().shares.get(&name).map(|f| f.keep_days);
                if let (true, Some(days)) = (prune, days)
                    && let Err(e) = share.prune(now().saturating_sub(days as u64 * 86400))
                {
                    log!("{name}: cannot delete old versions: {e}");
                }
            }
        }
        fn open(&self, key: &EndpointId, share: &str, token: &Option<Id>) -> Result<Arc<Share>, Fault> {
            self.allowed(key, share, token)?;
            let (folder, disk) = self.now.read().unwrap().allowed(key, share).map(|(f, _)| (f.folder.clone(), f.disk.clone())).ok_or(Fault::NoAccess)?;
            self.share(share, &folder, disk)
        }
        fn share(&self, share: &str, folder: &std::path::Path, disk: Option<std::path::PathBuf>) -> Result<Arc<Share>, Fault> {
            let mut shares = self.shares.lock().unwrap();
            if let Some(s) = shares.get(share).filter(|s| s.is_at(folder)) {
                return Ok(s.clone());
            }
            let new = Share::new(folder, Some(share.into())).and_then(|s| s.on_disk(disk)).map_err(|e| {
                log!("{share}: {e:#}");
                Fault::Io("the folder of the share is not available on the other computer".into())
            })?;
            if let Err(e) = new.recover() {
                log!("{share}: {e}");
            }
            let new = Arc::new(new);
            let me = self.me.clone();
            new.in_pool(Box::new(move || {
                let Some(r) = me.upgrade() else { return vec![] };
                let all: Vec<_> = r.now.read().unwrap().shares.iter().map(|(n, f)| (n.clone(), f.folder.clone(), f.disk.clone())).collect();
                all.into_iter().filter_map(|(n, f, d)| r.share(&n, &f, d).ok()).collect()
            }));
            crate::feed::start(&new);
            crate::index::start(&new, self.dir.path("index"));
            shares.insert(share.into(), new.clone());
            Ok(new)
        }
        /// A stream lives long. In that time, the name can get another folder. Then nothing more may go
        /// to the old one: the stream ends, and the computer comes back on a new one.
        fn still(&self, name: &str, share: &Share) -> Result<(), Fault> {
            let now = self.now.read().unwrap();
            now.shares.get(name).is_some_and(|f| share.is_at(&f.folder)).then_some(()).ok_or(Fault::Offline(String::new()))
        }
        fn pair(&self, key: EndpointId, name: &str, secret: &[u8; 16]) -> bool {
            let r = self.dir.change_server(|s| {
                if !s.pair(key, name, secret, now()) {
                    // An error, so that a wrong guess does not write the file.
                    bail!(Fault::BadInvite);
                }
                Ok(s.devices.iter().find(|d| d.key == key).map(|d| d.name.clone()))
            });
            match r {
                Ok(name) => {
                    self.load();
                    log!("{} joined ({})", name.unwrap_or_default(), key.fmt_short());
                    true
                }
                Err(e) => {
                    log!("{} did not join: {e:#}", key.fmt_short());
                    false
                }
            }
        }
    }

    pub struct Serving {
        pub id: EndpointId,
        ep: Endpoint,
        rules: Arc<Rules>,
        rt: Option<Runtime>,
        _one: std::fs::File,
    }
    impl Serving {
        /// Tests: breaks all connections. The server goes on.
        #[cfg(test)]
        pub fn cut(&self) {
            for c in self.rules.conns.lock().unwrap().drain(..) {
                c.close(1u32.into(), b"test");
            }
        }

        /// The keys of the computers that are connected now.
        #[cfg(test)]
        pub fn connections(&self) -> usize {
            self.rules.here.lock().unwrap().values().sum()
        }
        /// The way of the page of this computer to one share: without the network, as the owner.
        /// The lock is the work of the page.
        pub fn own(&self) -> impl Fn(&str) -> Arc<dyn Connect> + Send + Sync + 'static {
            let (rules, key) = (Arc::downgrade(&self.rules), *self.id.as_bytes());
            move |share| Arc::new(Own { rules: rules.clone(), key, share: share.into() })
        }
        pub fn here(&self) -> Vec<EndpointId> {
            self.rules.here.lock().unwrap().keys().copied().collect()
        }
    }
    struct Own {
        rules: Weak<Rules>,
        key: [u8; 32],
        share: String,
    }
    impl Own {
        fn stream(&self, stop: Option<crate::transport::Stop>) -> io::Result<Box<dyn Stream>> {
            let (here, there) = UnixStream::pair()?;
            here.set_read_timeout(Some(if stop.is_some() { Duration::from_secs(1) } else { QUIET }))?;
            here.set_write_timeout(Some(QUIET))?;
            let (rules, share) = (self.rules.clone(), self.share.clone());
            let caller = Caller { key: self.key, name: format!("the page of {}", crate::state::computer_name()) };
            std::thread::spawn(move || own_stream(there, &rules, &share, &caller));
            Ok(Box::new(Patient(here, stop)))
        }
    }
    impl Connect for Own {
        fn connect(&self) -> io::Result<Box<dyn Stream>> {
            self.stream(None)
        }
        fn connect_quiet(&self, stop: crate::transport::Stop) -> io::Result<Box<dyn Stream>> {
            self.stream(Some(stop))
        }
        fn share(&self) -> &str {
            &self.share
        }
    }
    fn own_stream(s: UnixStream, rules: &Weak<Rules>, share: &str, caller: &Caller) -> io::Result<()> {
        let (mut r, mut w) = (io::BufReader::new(s.try_clone()?), s);
        receive::<Request>(&mut r)?;
        let place = |r: &Rules| r.now.read().unwrap().shares.get(share).map(|f| (f.folder.clone(), f.disk.clone())).ok_or(Fault::NoAccess);
        let open = rules.upgrade().ok_or(Fault::NoAccess).and_then(|r| {
            // The page can be faster than the look at the file: a share that is new just now.
            let (folder, disk) = place(&r).or_else(|_| {
                r.load();
                place(&r)
            })?;
            Ok((r.share(share, &folder, disk)?, folder))
        });
        let (s, folder) = match open {
            Ok(o) => o,
            Err(f) => return send(&mut w, &Response::Error(f)),
        };
        send(&mut w, &s.hello(Access::Write))?;
        s.answer(&mut r, &mut w, caller, &|| {
            let now = place(&*rules.upgrade().ok_or(Fault::NoAccess)?)?.0;
            (now == folder).then_some(Access::Write).ok_or(Fault::Offline(String::new()))
        }, &|name, _| {
            let r = rules.upgrade().ok_or(Fault::NoAccess)?;
            let (folder, disk) = r.now.read().unwrap().shares.get(name).map(|f| (f.folder.clone(), f.disk.clone())).ok_or(Fault::NoAccess)?;
            Ok((r.share(name, &folder, disk)?, Access::Write))
        })
    }
    /// See `Connect::connect_quiet`.
    struct Patient(UnixStream, Option<crate::transport::Stop>);
    impl Read for Patient {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            loop {
                match self.0.read(buf) {
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock && self.1.as_ref().is_some_and(|stop| !stop()) => {}
                    r => return r,
                }
            }
        }
    }
    impl Write for Patient {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.write(buf)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    impl Drop for Serving {
        fn drop(&mut self) {
            let rt = self.rt.take().unwrap();
            // The close ends the open streams, and with them the threads that read them.
            let _ = rt.block_on(async { timeout(Duration::from_secs(3), self.ep.close()).await });
            rt.shutdown_timeout(Duration::from_secs(3));
        }
    }

    pub fn start(net: &Net, dir: Dir) -> Result<Serving> {
        let one = dir.only_one("server")?;
        let key = dir.server_key()?;
        let mut first = dir.server()?;
        // Drives from a version that had no secret for each drive.
        if first.shares.values().any(|f| f.seal.is_empty()) {
            first = dir.change_server(|s| {
                for f in s.shares.values_mut().filter(|f| f.seal.is_empty()) {
                    f.seal = crate::lock::text(&random::<32>());
                }
                Ok(s.clone())
            })?;
        }
        let rt = runtime()?;
        let ep = rt.block_on(bind(net, key, true))?;
        let id = ep.id();
        let rules = Arc::new_cyclic(|me| Rules { me: me.clone(), dir, now: RwLock::new(first), changed: watch::channel(()).0, notices: watch::channel(vec![]).0, here: Default::default(), shares: Default::default(), tokens: Default::default(), guesses: Default::default(), #[cfg(test)] conns: Default::default() });
        let r = rules.clone();
        let mine = rules.clone();
        rt.spawn(async move {
            let stamp = |r: &Rules| std::fs::metadata(r.dir.path(SERVER)).and_then(|m| {
                use std::os::unix::fs::MetadataExt;
                Ok((m.ino(), m.mtime(), m.mtime_nsec(), m.len()))
            }).ok();
            // Load one time more: a change between the first load and now must not get lost.
            let mut have = None;
            loop {
                let s = stamp(&r);
                if s != have {
                    r.load();
                    have = s;
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        });
        let weak = Arc::downgrade(&rules);
        std::thread::spawn(move || {
            for n in 0u64.. {
                std::thread::sleep(Duration::from_secs(5));
                let Some(r) = weak.upgrade() else { return };
                r.tend(n % 720 == 12);
            }
        });
        // Not in the thread above: that one waits when the storage does not answer.
        let weak = Arc::downgrade(&rules);
        std::thread::spawn(move || {
            let mut first = true;
            while let Some(r) = weak.upgrade() {
                r.look(first);
                first = false;
                drop(r);
                std::thread::sleep(Duration::from_secs(if cfg!(test) { 1 } else { 10 }));
            }
        });
        let door = ep.clone();
        rt.spawn(async move {
            let streams = Arc::new(Semaphore::new(2000));
            // Unknown computers can only wait here for a short time, and not many of them.
            let doors = Arc::new(Semaphore::new(64));
            let lines: Lines = Default::default();
            while let Some(incoming) = door.accept().await {
                let Ok(place) = doors.clone().try_acquire_owned() else {
                    incoming.refuse();
                    continue;
                };
                let (rules, streams, lines) = (rules.clone(), streams.clone(), lines.clone());
                tokio::spawn(async move {
                    let Ok(Ok(conn)) = timeout(Duration::from_secs(10), incoming).await else { return };
                    let key = conn.remote_id();
                    if !rules.known(&key) {
                        let r = timeout(Duration::from_secs(10), pair(&conn, &rules)).await;
                        if !matches!(r, Ok(Ok(true))) {
                            conn.close(NO_ACCESS.into(), b"no access");
                            return;
                        }
                    }
                    drop(place);
                    *rules.here.lock().unwrap().entry(key).or_default() += 1;
                    #[cfg(test)]
                    rules.conns.lock().unwrap().push(conn.clone());
                    lines.lock().unwrap().push(conn.clone());
                    let t = tokio::spawn(tidy(conn.clone(), lines.clone()));
                    serve(conn.clone(), rules.clone(), streams).await;
                    t.abort();
                    lines.lock().unwrap().retain(|c| c.stable_id() != conn.stable_id());
                    let mut here = rules.here.lock().unwrap();
                    if let Some(n) = here.get_mut(&key) {
                        *n -= 1;
                        if *n == 0 {
                            here.remove(&key);
                        }
                    }
                });
            }
        });
        Ok(Serving { id, ep, rules: mine, rt: Some(rt), _one: one })
    }

    /// The only thing that an unknown computer can do.
    async fn pair(conn: &Connection, rules: &Arc<Rules>) -> Result<bool> {
        let (send, recv) = conn.accept_bi().await?;
        let mut s = Blocking { send, recv, conn: conn.clone(), rt: Handle::current(), quiet: Some(Duration::from_secs(8)), patient: false, stop: None };
        let (rules, key) = (rules.clone(), conn.remote_id());
        let (mut s, ok) = tokio::task::spawn_blocking(move || -> io::Result<_> {
            let (ok, answer) = match receive(&mut s)? {
                Request::Pair { magic: MAGIC, version: VERSION, secret, name } => {
                    if rules.pair(key, &name, &secret) { (true, Response::Paired) } else { (false, Response::Error(Fault::BadInvite)) }
                }
                Request::Hello { magic: MAGIC, version: VERSION, .. } => (false, Response::Error(Fault::NoAccess)),
                _ => (false, Response::Error(Fault::BadVersion)),
            };
            crate::proto::send(&mut s, &answer)?;
            Ok((s, ok))
        })
        .await??;
        let _ = s.send.finish();
        if !ok {
            // A close throws away what the other side did not read yet. So wait until the answer
            // arrived, and then a moment for the program to read it.
            let _ = timeout(Duration::from_secs(3), s.send.stopped()).await;
            let _ = timeout(Duration::from_secs(1), conn.closed()).await;
        }
        Ok(ok)
    }

    type Lines = Arc<Mutex<Vec<Connection>>>;

    /// A computer that lost its power comes back, and its old connection is still here. iroh then
    /// keeps the way of the old one, also after it ends. The new one has no good way of its own, and a
    /// part of its data goes through a relay. So the old one must end, and the new one starts again.
    async fn tidy(conn: Connection, lines: Lines) {
        let old: Vec<_> = lines.lock().unwrap().iter().filter(|c| c.remote_id() == conn.remote_id() && c.stable_id() != conn.stable_id()).map(|c| (c.clone(), c.stats().udp_rx.datagrams)).collect();
        if old.is_empty() {
            return;
        }
        // A computer that is there sends something each 3 seconds.
        tokio::time::sleep(Duration::from_secs(5)).await;
        let mut alive = false;
        for (c, n) in &old {
            if c.close_reason().is_none() && c.stats().udp_rx.datagrams > *n {
                alive = true;
            } else {
                c.close(0u32.into(), b"old");
            }
        }
        if !alive && !conn.paths().iter().any(|p| p.is_selected()) {
            tokio::time::sleep(Duration::from_millis(200)).await;
            conn.close(0u32.into(), b"again");
        }
    }

    async fn serve(conn: Connection, rules: Arc<Rules>, streams: Arc<Semaphore>) {
        let key = conn.remote_id();
        let mut changed = rules.changed.subscribe();
        loop {
            // Also right now: the change can be older than the subscription.
            if !rules.known(&key) {
                conn.close(NO_ACCESS.into(), b"no access");
                return;
            }
            let (send, recv) = tokio::select! {
                _ = changed.changed() => continue,
                s = conn.accept_bi() => match s { Ok(s) => s, Err(_) => return },
            };
            let Ok(permit) = streams.clone().acquire_owned().await else { return };
            let s = Blocking { send, recv, conn: conn.clone(), rt: Handle::current(), quiet: Some(Duration::from_secs(10)), patient: false, stop: None };
            let rules = rules.clone();
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                let _ = one_stream(s, key, &rules);
            });
        }
    }

    /// Tells a computer about the problems of this one, now and after each change.
    fn problems(mut s: Blocking, key: EndpointId, rules: &Rules) -> io::Result<()> {
        if !rules.now.read().unwrap().devices.iter().any(|d| d.key == key) {
            return send(&mut s, &Response::Error(Fault::NoAccess));
        }
        let mut news = rules.notices.subscribe();
        loop {
            let all = news.borrow_and_update().clone();
            send(&mut s, &Response::Notices(all))?;
            let (rt, conn) = (s.rt.clone(), s.conn.clone());
            let more = rt.block_on(async {
                tokio::select! {
                    r = news.changed() => r.is_ok(),
                    _ = conn.closed() => false,
                    _ = s.send.stopped() => false,
                }
            });
            if !more {
                return Ok(());
            }
        }
    }

    /// Tells a computer which drives it may use, now and after each change.
    fn offers(mut s: Blocking, key: EndpointId, rules: &Rules) -> io::Result<()> {
        let mut changed = rules.changed.subscribe();
        let mut told = None;
        loop {
            changed.borrow_and_update();
            let drives: Vec<_> = {
                let now = rules.now.read().unwrap();
                now.shares.keys().filter_map(|n| {
                    let (f, a) = now.allowed(&key, n)?;
                    let locked = f.lock.is_some();
                    Some(Offer { name: n.clone(), write: a == Access::Write, locked, seal: if locked { None } else { bytes(&f.seal) } })
                }).collect()
            };
            if told.as_ref() != Some(&drives) {
                send(&mut s, &Response::Drives { name: crate::state::computer_name(), drives: drives.clone() })?;
                told = Some(drives);
            }
            let (rt, conn) = (s.rt.clone(), s.conn.clone());
            let more = rt.block_on(async {
                tokio::select! {
                    r = changed.changed() => r.is_ok(),
                    _ = conn.closed() => false,
                    _ = s.send.stopped() => false,
                }
            });
            if !more {
                return Ok(());
            }
        }
    }

    fn one_stream(mut s: Blocking, key: EndpointId, rules: &Rules) -> io::Result<()> {
        let (share, token) = match receive(&mut s)? {
            Request::Hello { magic: MAGIC, version: VERSION, share, token } => (share, token),
            Request::Unlock { magic: MAGIC, version: VERSION, share, password } => {
                return send(&mut s, &rules.unlock(&key, &share, &password).unwrap_or_else(Response::Error));
            }
            // A computer that is known already and got one more invite.
            Request::Pair { magic: MAGIC, version: VERSION, secret, name } => {
                let r = if rules.pair(key, &name, &secret) { Response::Paired } else { Response::Error(Fault::BadInvite) };
                return send(&mut s, &r);
            }
            Request::Drives { magic: MAGIC, version: VERSION } => return offers(s, key, rules),
            Request::Notices { magic: MAGIC, version: VERSION } => return problems(s, key, rules),
            _ => return send(&mut s, &Response::Error(Fault::BadVersion)),
        };
        let folder = match rules.open(&key, &share, &token) {
            Ok(f) => f,
            Err(f) => return send(&mut s, &Response::Error(f)),
        };
        let access = rules.allowed(&key, &share, &token).unwrap_or(Access::Read);
        send(&mut s, &folder.hello(access))?;
        s.quiet = None;
        // `answer` reads and writes at different times, with two halves of the stream.
        let Blocking { send: tx, recv: rx, conn, rt, .. } = s;
        let (mut r, mut w) = halves(tx, rx, conn, rt);
        folder.answer(&mut r, &mut w, &rules.caller(&key), &|| {
            let a = rules.allowed(&key, &share, &token)?;
            rules.still(&share, &folder)?;
            Ok(a)
        }, &|name, token| {
            let a = rules.allowed(&key, name, token)?;
            Ok((rules.open(&key, name, token)?, a))
        })
    }

    struct Reader(RecvStream, Handle);
    impl Read for Reader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let rt = self.1.clone();
            Ok(rt.block_on(self.0.read(buf)).map_err(io::Error::other)?.unwrap_or(0))
        }
    }
    struct Writer(SendStream, Connection, Handle);
    impl Write for Writer {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let rt = self.2.clone();
            match rt.block_on(async { timeout(Duration::from_secs(60), self.0.write_all(buf)).await }) {
                Ok(r) => r.map(|_| buf.len()).map_err(io::Error::other),
                Err(_) => {
                    self.1.close(1u32.into(), b"no answer");
                    Err(io::ErrorKind::TimedOut.into())
                }
            }
        }
        /// An error if nobody listens any more.
        fn flush(&mut self) -> io::Result<()> {
            let rt = self.2.clone();
            let gone = rt.block_on(async {
                let mut s = std::pin::pin!(self.0.stopped());
                std::future::poll_fn(|cx| std::task::Poll::Ready(s.as_mut().poll(cx).is_ready())).await
            });
            if gone || self.1.close_reason().is_some() { Err(io::ErrorKind::BrokenPipe.into()) } else { Ok(()) }
        }
    }
    fn halves(tx: SendStream, rx: RecvStream, conn: Connection, rt: Handle) -> (Reader, Writer) {
        (Reader(rx, rt.clone()), Writer(tx, conn, rt))
    }
}
