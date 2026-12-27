//! How a stream gets to the other computer. The rest of the program knows only `Stream`.
use anyhow::{Context, Result, bail};
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

pub const SERVICE: &str = "farfold.drive";
/// The longest wait for one read or write. After it, the client opens a new stream.
pub const QUIET: Duration = Duration::from_secs(20);

pub trait Stream: Read + Write + Send {}
impl<T: Read + Write + Send> Stream for T {}

/// Something that opens streams to one share.
pub trait Connect: Send + Sync {
    fn connect(&self) -> io::Result<Box<dyn Stream>>;
    fn share(&self) -> &str;
    /// Opens a drive with a lock.
    fn token(&self) -> Option<crate::proto::Id> {
        None
    }
    /// The way to the server is long, for example away from home.
    fn slow(&self) -> bool {
        false
    }
    /// The server does not take the token.
    fn locked(&self) {}
    /// A stream on which the other side can be silent for hours. It ends soon after `stop` says so.
    fn connect_quiet(&self, _stop: Stop) -> io::Result<Box<dyn Stream>> {
        self.connect()
    }
}
pub type Stop = std::sync::Arc<dyn Fn() -> bool + Send + Sync>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Address {
    /// `tcp:host:port`: for example a port that `mush forward` opened, or a mush name.
    Tcp(String),
    /// `mush:machine` or `mush:machine/service`: through the local mushd.
    Mush { machine: String, service: String },
}

impl std::str::FromStr for Address {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        match s.split_once(':') {
            Some(("tcp", a)) if a.contains(':') => Ok(Address::Tcp(a.into())),
            Some(("mush", a)) if !a.is_empty() => {
                let (machine, service) = a.split_once('/').unwrap_or((a, SERVICE));
                Ok(Address::Mush { machine: machine.into(), service: service.into() })
            }
            _ => bail!("{s:?} is not an address. Use mush:<machine> or tcp:<host>:<port>"),
        }
    }
}

impl Connect for Address {
    fn share(&self) -> &str {
        ""
    }

    fn connect(&self) -> io::Result<Box<dyn Stream>> {
        match self {
            Address::Tcp(a) => {
                let mut last = io::Error::new(io::ErrorKind::NotFound, format!("{a} has no address"));
                for addr in a.to_socket_addrs()? {
                    match TcpStream::connect_timeout(&addr, Duration::from_secs(5)) {
                        Ok(s) => {
                            s.set_nodelay(true)?;
                            s.set_read_timeout(Some(QUIET))?;
                            s.set_write_timeout(Some(QUIET))?;
                            return Ok(Box::new(s));
                        }
                        Err(e) => last = e,
                    }
                }
                Err(last)
            }
            Address::Mush { machine, service } => {
                let mut s = mushd()?;
                ask(
                    &mut s,
                    &serde_json::json!({"op": "open", "machine": machine, "service": service}),
                )?;
                Ok(Box::new(s))
            }
        }
    }
}

#[cfg(unix)]
type Socket = std::os::unix::net::UnixStream;
#[cfg(windows)]
type Socket = std::fs::File;

#[cfg(unix)]
fn mushd() -> io::Result<Socket> {
    let default = if cfg!(target_os = "macos") {
        "/var/run/mush/svc/svc.sock"
    } else {
        "/run/mush/svc/svc.sock"
    };
    let path = std::env::var("MUSH_SVC").unwrap_or_else(|_| default.into());
    let s = Socket::connect(&path).map_err(|e| {
        io::Error::new(e.kind(), format!("cannot reach mushd at {path}: {e}"))
    })?;
    s.set_read_timeout(Some(QUIET))?;
    s.set_write_timeout(Some(QUIET))?;
    Ok(s)
}

#[cfg(windows)]
fn mushd() -> io::Result<Socket> {
    const PIPE_BUSY: i32 = 231;
    let path = std::env::var("MUSH_SVC").unwrap_or_else(|_| r"\\.\pipe\mush-svc".into());
    for _ in 0..50 {
        match std::fs::OpenOptions::new().read(true).write(true).open(&path) {
            Err(e) if e.raw_os_error() == Some(PIPE_BUSY) => {
                std::thread::sleep(Duration::from_millis(20))
            }
            Err(e) => {
                return Err(io::Error::new(
                    e.kind(),
                    format!("cannot reach mushd at {path}: {e}. It needs administrator rights"),
                ));
            }
            Ok(f) => return Ok(f),
        }
    }
    Err(io::Error::new(io::ErrorKind::TimedOut, "mushd is busy"))
}

/// One line of JSON there, one line back. It reads byte by byte: what follows is not ours.
fn ask(s: &mut Socket, request: &serde_json::Value) -> io::Result<()> {
    s.write_all(format!("{request}\n").as_bytes())?;
    let mut line = Vec::new();
    let mut b = [0];
    while line.len() < 64 * 1024 {
        s.read_exact(&mut b)?;
        if b[0] == b'\n' {
            break;
        }
        line.push(b[0]);
    }
    let answer: serde_json::Value = serde_json::from_slice(&line)?;
    if answer["ok"] == true {
        return Ok(());
    }
    let why = answer["error"].as_str().unwrap_or("mushd refused the request");
    Err(io::Error::new(io::ErrorKind::PermissionDenied, why.to_string()))
}

/// Offers the port as a mush service, for as long as the program runs.
pub fn offer(service: String, port: u16) {
    std::thread::spawn(move || {
        let mut told = String::new();
        loop {
            let result = (|| -> Result<()> {
                let mut s = mushd()?;
                ask(&mut s, &serde_json::json!({"op": "offer", "service": service, "port": port}))
                    .context("mushd did not take the offer")?;
                #[cfg(unix)]
                s.set_read_timeout(None)?;
                println!("mush offers the service {service}");
                // The offer ends when this connection ends.
                io::copy(&mut s, &mut io::sink())?;
                bail!("the connection to mushd ended")
            })();
            if let Err(e) = result {
                let text = format!("{e:#}");
                if text != told {
                    eprintln!("{text}. Trying again");
                    told = text;
                }
            }
            std::thread::sleep(Duration::from_secs(3));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses() {
        assert_eq!("tcp:a:1".parse::<Address>().unwrap(), Address::Tcp("a:1".into()));
        assert_eq!(
            "mush:drive".parse::<Address>().unwrap(),
            Address::Mush { machine: "drive".into(), service: SERVICE.into() }
        );
        assert!("drive".parse::<Address>().is_err());
        assert!("tcp:drive".parse::<Address>().is_err());
        assert!("mush:".parse::<Address>().is_err());
    }
}
