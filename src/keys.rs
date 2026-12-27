//! The drives with a password that are open on this computer now. Only in memory.
use crate::lock::{Secret, Vault};
use crate::net::{Link, Node, Now};
use crate::proto::{Fault, Id};
use crate::state::{Client, Dir, Remote, now};
use anyhow::{Context, Result, bail};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use zeroize::Zeroizing;

/// Someone locked the screen of this computer.
pub static SCREEN: AtomicBool = AtomicBool::new(false);

struct Key {
    of: Remote,
    seal: Secret,
    /// The server can forget us, for example after a restart. Then farfold asks again.
    password: Arc<Zeroizing<String>>,
    /// For the next connection.
    token: Option<Id>,
    /// Seconds since 1970. This time also goes on while the computer sleeps.
    until: u64,
    next_try: u64,
}

pub struct Keys {
    pub dir: Dir,
    node: Arc<Node>,
    open: Mutex<HashMap<String, Key>>,
    /// The drives that are open now, for the web page.
    pub drives: Mutex<HashMap<String, std::sync::Weak<crate::vfs::Vfs>>>,
}

enum Answer {
    Yes(Id, Secret, u64),
    No(Fault),
    Away,
}

impl Keys {
    pub fn new(dir: Dir, node: Arc<Node>) -> Arc<Self> {
        Arc::new(Keys { dir, node, open: Default::default(), drives: Default::default() })
    }

    fn ask(&self, r: &Remote, password: &str) -> Answer {
        match Link::new(self.node.clone(), Remote::new(r.server, &r.share, None)).unlock(&r.share, password) {
            Ok((token, seal, minutes)) => Answer::Yes(token, seal, minutes),
            Err(e) => match e.into_inner().and_then(|e| e.downcast::<Fault>().ok()) {
                Some(f) => Answer::No(*f),
                None => Answer::Away,
            },
        }
    }

    pub fn unlock(&self, name: &str, password: &str) -> Result<()> {
        let r = self.dir.client()?.shares.remove(name).with_context(|| format!("no drive has the name {name:?}"))?;
        if !r.locked {
            bail!("{name} has no lock");
        }
        let (token, seal, minutes) = match self.ask(&r, password) {
            Answer::Yes(token, seal, minutes) => {
                let vault = Vault::new(password, &seal, minutes);
                self.dir.change_client(|c| {
                    if let Some(r) = c.shares.get_mut(name) {
                        r.vault = Some(vault);
                    }
                    Ok(())
                })?;
                (Some(token), seal, minutes)
            }
            Answer::No(f) => bail!(f),
            Answer::Away => {
                let v = r.vault.as_ref().context("the server does not answer. It must be there the first time that this computer opens the drive")?;
                match v.open(password) {
                    Some(seal) => (None, seal, v.minutes),
                    None => {
                        std::thread::sleep(std::time::Duration::from_secs(1));
                        bail!(Fault::WrongPassword)
                    }
                }
            }
        };
        let key = Key { of: r, seal, password: Arc::new(Zeroizing::new(password.into())), token, until: now() + minutes * 60, next_try: 0 };
        self.open.lock().unwrap().insert(name.into(), key);
        log!("{name} is unlocked");
        Ok(())
    }

    pub fn lock(&self, name: &str) -> Result<()> {
        if self.open.lock().unwrap().remove(name).is_none() {
            bail!("{name} is not open with a password");
        }
        log!("{name} is locked");
        Ok(())
    }

    /// Ends what is too old. `c` has the drives that exist.
    pub fn tidy(&self, c: &Client) {
        let screen = SCREEN.swap(false, Ordering::Relaxed);
        self.open.lock().unwrap().retain(|n, k| {
            let ok = !screen && k.until > now() && c.shares.get(n).is_some_and(|r| r.locked && r.server == k.of.server && r.share == k.of.share);
            if !ok {
                log!("{n} is locked again");
            }
            ok
        });
    }
    pub fn any(&self) -> bool {
        !self.open.lock().unwrap().is_empty()
    }
    pub fn seal(&self, name: &str) -> Option<Secret> {
        Some(self.open.lock().unwrap().get(name)?.seal)
    }

    /// Gives the token to the connection of the drive. If the server wants a new one, this asks.
    pub fn feed(self: &Arc<Self>, name: &str, link: &Link) {
        if link.has_token() {
            return;
        }
        let mut open = self.open.lock().unwrap();
        let Some(k) = open.get_mut(name) else { return };
        if let Some(t) = k.token.take() {
            link.set_token(t);
            return;
        }
        if k.next_try > now() || !matches!(link.now(), Now::Connected { .. }) {
            return;
        }
        k.next_try = now() + 30;
        let (me, name, of, password) = (self.clone(), name.to_string(), k.of.clone(), k.password.clone());
        std::thread::spawn(move || {
            let r = me.ask(&of, &password);
            let mut open = me.open.lock().unwrap();
            let Some(k) = open.get_mut(&name).filter(|k| Arc::ptr_eq(&k.password, &password)) else { return };
            match r {
                Answer::Yes(token, seal, _) if seal == k.seal => {
                    k.token = Some(token);
                    k.next_try = 0;
                }
                // The owner has a new password.
                Answer::Yes(..) | Answer::No(Fault::WrongPassword) => {
                    open.remove(&name);
                    log!("{name} is locked again: the password is not the same any more");
                }
                Answer::No(_) | Answer::Away => {}
            }
        });
    }
}

/// Looks if the screen gets locked, while `on` says that it matters.
#[cfg(unix)]
pub fn watch_screen(on: impl Fn() -> Option<bool> + Send + 'static) {
    if cfg!(test) {
        return;
    }
    std::thread::spawn(move || {
        let mut was = true;
        while let Some(on) = on() {
            std::thread::sleep(std::time::Duration::from_secs(2));
            if !on {
                was = true;
                continue;
            }
            let is = is_locked();
            if is && !was {
                SCREEN.store(true, Ordering::Relaxed);
            }
            was = is;
        }
    });
}

#[cfg(unix)]
fn say(program: &str, a: &[&str]) -> Option<String> {
    std::process::Command::new(program).args(a).output().ok().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
}

#[cfg(target_os = "linux")]
fn is_locked() -> bool {
    let me = rustix::process::getuid().as_raw().to_string();
    say("loginctl", &["show-user", &me, "-p", "Sessions", "--value"])
        .is_some_and(|l| l.split(' ').filter(|s| !s.is_empty()).any(|s| say("loginctl", &["show-session", s, "-p", "LockedHint", "--value"]).as_deref() == Some("yes")))
}

#[cfg(target_os = "macos")]
fn is_locked() -> bool {
    say("/usr/sbin/ioreg", &["-n", "Root", "-d1", "-w0"]).is_some_and(|t| t.contains("\"CGSSessionScreenIsLocked\"=Yes"))
}
