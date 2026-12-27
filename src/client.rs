//! Sends requests to the share, on a small number of streams. It connects again by itself.
use crate::proto::*;
use crate::transport::{Connect, Stop, Stream};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const STREAMS: usize = 24;
/// How long a request can take while the connection is down.
const PATIENCE: Duration = Duration::from_secs(20);

struct Pool {
    idle: Vec<Box<dyn Stream>>,
    /// Streams that exist now, idle or in use.
    open: usize,
    /// It grows when the connection breaks. A stream from before is not used again.
    age: u64,
}

pub struct Remote {
    to: Arc<dyn Connect>,
    pool: Mutex<Pool>,
    free: Condvar,
    /// False if the server said that this computer can only read.
    write: AtomicBool,
    #[cfg(test)]
    asked: std::sync::atomic::AtomicUsize,
}

impl Remote {
    /// Connects one time, so a wrong address or a refusal is clear at the start.
    pub fn connect(to: Arc<dyn Connect>) -> anyhow::Result<(Self, String)> {
        let (stream, name, write) = hello(&*to)?;
        let pool = Pool { idle: vec![stream], open: 1, age: 0 };
        Ok((Remote { to, pool: Mutex::new(pool), free: Condvar::new(), write: AtomicBool::new(write), #[cfg(test)] asked: Default::default() }, name))
    }

    /// Does not connect yet. A drive starts like this, also when the other computer is off.
    pub fn new(to: Arc<dyn Connect>) -> Self {
        Remote { to, pool: Mutex::new(Pool { idle: vec![], open: 0, age: 0 }), free: Condvar::new(), write: AtomicBool::new(true), #[cfg(test)] asked: Default::default() }
    }

    /// See `Connect::slow`.
    pub fn slow(&self) -> bool {
        self.to.slow()
    }
    pub fn can_write(&self) -> bool {
        self.write.load(Ordering::Relaxed)
    }

    fn call<T>(&self, request: &Request, answer: impl FnMut(Response, &mut dyn Stream) -> io::Result<Option<T>>) -> Result<T, Fault> {
        self.call_with(request, &[], answer)
    }

    /// It is safe to send a request again: it only reads, or it has a number that the server knows.
    fn call_with<T>(
        &self,
        request: &Request,
        data: &[u8],
        mut answer: impl FnMut(Response, &mut dyn Stream) -> io::Result<Option<T>>,
    ) -> Result<T, Fault> {
        #[cfg(test)]
        self.asked.fetch_add(1, Ordering::Relaxed);
        let end = Instant::now() + PATIENCE;
        let mut wait = Duration::from_millis(50);
        loop {
            let error = match self.take() {
                Ok((mut s, age)) => {
                    let mut all = Vec::with_capacity(data.len() + 128);
                    let result = send(&mut all, request)
                        .and_then(|_| {
                            all.extend_from_slice(data);
                            s.write_all(&all)
                        })
                        .and_then(|_| receive::<Response>(&mut s))
                        .and_then(|r| match r {
                            Response::Error(f) => Ok(Err(f)),
                            r => match answer(r, &mut *s)? {
                                Some(t) => Ok(Ok(t)),
                                None => Err(io::ErrorKind::InvalidData.into()),
                            },
                        });
                    match result {
                        // The server started again, or the time is over. Until farfold has a new
                        // token, the drive works as without the server.
                        Ok(Err(Fault::Locked)) => {
                            self.broken(age);
                            self.to.locked();
                            return Err(Fault::Offline(Fault::Locked.to_string()));
                        }
                        Ok(r) => {
                            self.give(s, age);
                            return r;
                        }
                        Err(e) => {
                            self.broken(age);
                            e
                        }
                    }
                }
                // The other side answered. It does not help to ask again.
                Err(e) if e.get_ref().is_some_and(|f| f.is::<Fault>()) => {
                    return Err(match *e.into_inner().unwrap().downcast().unwrap() {
                        Fault::Locked => Fault::Offline(Fault::Locked.to_string()),
                        f => f,
                    });
                }
                // The link waited already.
                Err(e) if e.kind() == io::ErrorKind::NotConnected => return Err(Fault::Offline(e.to_string())),
                Err(e) => e,
            };
            if Instant::now() + wait > end {
                log!("no answer from the server for {:.0} s: {error}", (PATIENCE + Instant::now().saturating_duration_since(end)).as_secs_f64());
                return Err(Fault::Offline(error.to_string()));
            }
            std::thread::sleep(wait);
            wait = (wait * 2).min(Duration::from_secs(2));
        }
    }

    fn take(&self) -> io::Result<(Box<dyn Stream>, u64)> {
        let mut p = self.pool.lock().unwrap();
        loop {
            if let Some(s) = p.idle.pop() {
                return Ok((s, p.age));
            }
            if p.open < STREAMS {
                p.open += 1;
                let age = p.age;
                drop(p);
                return match hello(&*self.to) {
                    Ok((s, _, write)) => {
                        self.write.store(write, Ordering::Relaxed);
                        Ok((s, age))
                    }
                    Err(e) => {
                        self.pool.lock().unwrap().open -= 1;
                        self.free.notify_one();
                        Err(e)
                    }
                };
            }
            p = self.free.wait(p).unwrap();
        }
    }

    fn give(&self, s: Box<dyn Stream>, age: u64) {
        let mut p = self.pool.lock().unwrap();
        if p.age == age {
            p.idle.push(s);
        } else {
            p.open -= 1;
        }
        self.free.notify_one();
    }

    /// When one stream breaks, the idle ones are probably broken too.
    fn broken(&self, age: u64) {
        let mut p = self.pool.lock().unwrap();
        p.open -= 1;
        if p.age == age {
            p.age += 1;
            p.open -= p.idle.len();
            p.idle.clear();
        }
        self.free.notify_all();
    }

    #[cfg(test)]
    pub fn stat(&self, path: &str) -> Result<Attr, Fault> {
        self.find(path).map(|f| f.0)
    }

    /// Also the real path, if it has other upper and lower case.
    pub fn find(&self, path: &str) -> Result<(Attr, Option<String>), Fault> {
        self.call(&Request::Stat { path: path.into() }, |r, _| {
            Ok(if let Response::Found { attr, name } = r { Some((attr, name)) } else { None })
        })
    }

    pub fn list(&self, path: &str) -> Result<Vec<Entry>, Fault> {
        let mut all: Vec<Entry> = Vec::new();
        let mut after = None;
        loop {
            let q = Request::List { path: path.into(), after: after.take() };
            let (entries, more) = self.call(&q, |r, _| {
                Ok(if let Response::List { entries, more } = r { Some((entries, more)) } else { None })
            })?;
            after = entries.last().map(|e| e.name.clone());
            all.extend(entries);
            if !more || after.is_none() {
                return Ok(all);
            }
        }
    }

    pub fn read(&self, path: &str, version: FileVersion, offset: u64, len: u32) -> Result<Vec<u8>, Fault> {
        let q = Request::Read { path: path.into(), version, offset, len };
        self.call(&q, |r, s| {
            let Response::Data { len: got } = r else { return Ok(None) };
            if got > len {
                return Ok(None);
            }
            let mut data = vec![0; got as usize];
            s.read_exact(&mut data)?;
            Ok(Some(data))
        })
    }

    pub fn read_open(&self, id: Id, offset: u64, len: u32) -> Result<Vec<u8>, Fault> {
        self.call(&Request::ReadOpen { id, offset, len }, |r, s| {
            let Response::Data { len: got } = r else { return Ok(None) };
            if got > len {
                return Ok(None);
            }
            let mut data = vec![0; got as usize];
            s.read_exact(&mut data)?;
            Ok(Some(data))
        })
    }

    pub fn small(&self, path: &str, version: FileVersion) -> Result<Vec<u8>, Fault> {
        self.call(&Request::Small { path: path.into(), version }, |r, s| {
            let Response::Data { len } = r else { return Ok(None) };
            if len > MAX_READ {
                return Ok(None);
            }
            let mut data = vec![0; len as usize];
            s.read_exact(&mut data)?;
            Ok(Some(data))
        })
    }

    /// A request that changes something.
    /// Waits until all changes are on the disk of the server. `None`: an old server, that cannot say it.
    pub fn store(&self) -> Result<Option<Id>, Fault> {
        match self.change(Request::Save { id: ALL, disk: true }) {
            Ok(Response::Stored { run }) => Ok(Some(run)),
            Err(Fault::Lost) => Ok(None),
            Ok(_) => Err(Fault::BadVersion),
            Err(e) => Err(e),
        }
    }
    pub fn change(&self, q: Request) -> Result<Response, Fault> {
        self.change_with(q, &[])
    }
    pub fn change_with(&self, q: Request, data: &[u8]) -> Result<Response, Fault> {
        self.call_with(&q, data, |r, _| Ok(Some(r)))
    }

    #[cfg(test)]
    pub fn asked(&self) -> usize {
        self.asked.load(Ordering::Relaxed)
    }

    /// Closes streams that nobody needs. Each one costs a thread on the server.
    pub fn trim(&self) {
        let mut p = self.pool.lock().unwrap();
        let n = p.idle.len() / 2;
        if n > 1 {
            p.idle.drain(..n);
            p.open -= n;
            self.free.notify_all();
        }
    }

    /// Tells `news` each change after `since`, until the connection breaks or `stop` says so.
    pub fn watch(&self, epoch: u64, since: u64, stop: Stop, mut news: impl FnMut(News)) -> io::Result<()> {
        let mut s = hello_on(self.to.connect_quiet(stop)?, &*self.to)?.0;
        send(&mut s, &Request::Changes { epoch, since })?;
        loop {
            match receive(&mut s)? {
                Response::Changes { epoch, next, all, paths } => news(News { epoch, next, all, paths }),
                _ => return Err(io::ErrorKind::InvalidData.into()),
            }
        }
    }

    pub fn old(&self, under: &str) -> Result<Vec<Old>, Fault> {
        self.call(&Request::Old { under: under.into() }, |r, _| Ok(if let Response::Old(l) = r { Some(l) } else { None }))
    }
    pub fn restore(&self, id: &str) -> Result<String, Fault> {
        self.call(&Request::Restore { id: id.into() }, |r, _| Ok(if let Response::Restored { path } = r { Some(path) } else { None }))
    }

    /// Moves something to another drive of the same server, or shows it there too.
    pub fn move_to(&self, path: &str, there: &Remote, to: &str, link: bool) -> Result<(), Fault> {
        let q = Request::MoveTo { op: crate::lock::random(), path: path.into(), share: there.to.share().into(), token: there.to.token(), to: to.into(), link };
        self.change(q).map(|_| ())
    }
    pub fn places(&self, path: &str) -> Result<Vec<(String, String)>, Fault> {
        self.call(&Request::Places { path: path.into() }, |r, _| Ok(if let Response::Places(l) = r { Some(l) } else { None }))
    }
    /// The rules of the server for files that stay on the computers.
    pub fn ignore(&self) -> Result<String, Fault> {
        self.call(&Request::Ignore, |r, _| Ok(if let Response::Ignore(t) = r { Some(t) } else { None }))
    }
    /// Where files with these contents are. See `Response::Have`.
    pub fn have(&self, files: &[Want]) -> Result<(Vec<Vec<Found>>, u64), Fault> {
        self.call(&Request::Have { files: files.to_vec() }, |r, _| Ok(if let Response::Have { found, left } = r { Some((found, left)) } else { None }))
    }
    /// The newest deleted files, and the number and size of all.
    pub fn trash(&self) -> Result<(Vec<Old>, u64, u64), Fault> {
        self.call(&Request::Trash, |r, _| Ok(if let Response::Trash { files, count, size } = r { Some((files, count, size)) } else { None }))
    }
    pub fn purge(&self, ids: Vec<String>, all: bool) -> Result<(), Fault> {
        self.change(Request::Purge { ids, all }).map(|_| ())
    }

    pub fn space(&self) -> Result<(u64, u64), Fault> {
        self.call(&Request::Space, |r, _| {
            Ok(if let Response::Space { total, free } = r { Some((total, free)) } else { None })
        })
    }
}

fn hello(to: &dyn Connect) -> io::Result<(Box<dyn Stream>, String, bool)> {
    hello_on(to.connect()?, to)
}

fn hello_on(mut s: Box<dyn Stream>, to: &dyn Connect) -> io::Result<(Box<dyn Stream>, String, bool)> {
    send(&mut s, &Request::Hello { magic: MAGIC, version: VERSION, share: to.share().into(), token: to.token() })?;
    match receive(&mut s)? {
        Response::Hello { version: VERSION, name, write } => Ok((s, name, write)),
        Response::Error(Fault::Locked) => {
            to.locked();
            Err(io::Error::new(io::ErrorKind::PermissionDenied, Fault::Locked))
        }
        Response::Error(f) => Err(io::Error::new(io::ErrorKind::PermissionDenied, f)),
        _ => Err(io::Error::new(io::ErrorKind::InvalidData, Fault::BadVersion)),
    }
}
