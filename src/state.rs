//! What farfold keeps on disk: keys, shares, computers with access, and open invites.
use crate::lock::{self, Lock, Vault};
use anyhow::{Context, Result, bail};
use data_encoding::{BASE64URL_NOPAD, HEXLOWER};
use iroh::{EndpointId, SecretKey};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const INVITE: &str = "farfold2_";
pub const SERVER: &str = "server.json";
const CLIENT: &str = "client.json";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Access {
    Read,
    Write,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Server {
    pub shares: BTreeMap<String, Folder>,
    pub devices: Vec<Device>,
    pub invites: Vec<Invite>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Folder {
    pub folder: PathBuf,
    /// How many days the old versions stay.
    #[serde(default = "keep_days")]
    pub keep_days: u32,
    /// The place where the disk of the folder is mounted, if it is not the system disk.
    #[serde(default)]
    pub disk: Option<PathBuf>,
    /// Only for computers that got it by name, not for those that may use all drives.
    #[serde(default)]
    pub private: bool,
    /// The drive needs a password.
    #[serde(default)]
    pub lock: Option<Lock>,
    /// The secret for the local copies of all computers. It never changes.
    #[serde(default)]
    pub seal: String,
}
impl Folder {
    pub fn new(folder: PathBuf) -> Self {
        Folder { folder, keep_days: keep_days(), disk: None, private: false, lock: None, seal: lock::text(&lock::random::<32>()) }
    }
}
pub fn keep_days() -> u32 {
    30
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Device {
    pub name: String,
    pub key: EndpointId,
    /// Seconds since 1970.
    pub added: u64,
    /// What it can do with all drives that are not private, also with later ones.
    #[serde(default)]
    pub all: Option<Access>,
    /// The drives with another rule. `None`: no access.
    pub shares: BTreeMap<String, Option<Access>>,
    /// The last invite that this computer used. It can send the same one again when the
    /// answer got lost.
    pub invite: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Invite {
    /// The hash of the secret. The file does not let its reader join.
    pub hash: String,
    #[serde(default)]
    pub all: Option<Access>,
    #[serde(default)]
    pub shares: BTreeMap<String, Access>,
    pub expires: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Client {
    pub shares: BTreeMap<String, Remote>,
    /// The folder that has all drives, each as a folder with its name.
    #[serde(default)]
    pub parent: Option<PathBuf>,
    /// The computers that have drives for this one.
    #[serde(default)]
    pub servers: BTreeMap<EndpointId, Source>,
    /// An invite that the service must use. The service has the key, so only it can connect.
    #[serde(default)]
    pub join: Option<Joining>,
    /// The most space for local copies, in GB. None: the normal size.
    #[serde(default)]
    pub copies_gb: Option<u64>,
    /// Never send files through a relay.
    #[serde(default)]
    pub direct_only: bool,
    /// No skill for the AI agents of this person.
    #[serde(default)]
    pub no_skill: bool,
    /// Programs that may load as much as they want.
    #[serde(default)]
    pub allowed: std::collections::BTreeSet<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Joining {
    pub invite: String,
    pub expires: u64,
    /// The service sets it.
    pub result: Option<Result<EndpointId, String>>,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    /// The name that the computer gives itself.
    pub name: String,
    /// New drives come to this computer without a question.
    pub all: bool,
    /// But not these.
    #[serde(default)]
    pub not: Vec<String>,
}

impl Client {
    /// Where a drive is, or will be.
    pub fn at(&self, name: &str) -> Option<PathBuf> {
        self.shares.get(name)?.at.clone().or_else(|| Some(self.parent.as_ref()?.join(name)))
    }

    /// A name for a drive of `server` that no other drive has here.
    pub fn free_name(&self, share: &str, server: &str) -> String {
        let more: String = server.to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).take(12).collect();
        let short: String = share.chars().take(16).collect();
        let all = [share.to_string(), format!("{short}-{}", more.trim_matches('-'))].into_iter().chain((2..).map(|n| format!("{short}-{n}")));
        all.into_iter().find(|n| good_name(n).is_ok() && !self.shares.contains_key(n)).expect("there is always a free number")
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Remote {
    pub server: EndpointId,
    pub share: String,
    /// The drive letter, or the folder, if it is not in the folder with all drives.
    #[serde(default)]
    pub at: Option<PathBuf>,
    /// Folders and files that must always be on this computer. An empty one: all.
    #[serde(default)]
    pub keep: Vec<String>,
    /// The secret of the local copies. A drive with a lock has it only in `vault`.
    #[serde(default)]
    pub seal: Option<String>,
    #[serde(default)]
    pub vault: Option<Vault>,
    #[serde(default)]
    pub locked: bool,
}
impl Remote {
    pub fn new(server: EndpointId, share: &str, at: Option<PathBuf>) -> Self {
        Remote { server, share: share.into(), at, keep: vec![], seal: None, vault: None, locked: false }
    }
}

/// What an invite contains.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ticket {
    pub server: [u8; 32],
    pub secret: [u8; 16],
}

impl Ticket {
    pub fn text(&self) -> String {
        let mut b = postcard::to_stdvec(self).expect("a ticket always fits");
        let sum = blake3::hash(&b);
        b.extend_from_slice(&sum.as_bytes()[..4]);
        format!("{INVITE}{}", BASE64URL_NOPAD.encode(&b))
    }

    pub fn parse(text: &str) -> Result<Self> {
        let text = text.trim();
        let Some(body) = text.strip_prefix(INVITE) else {
            bail!("this is not a farfold invite, or it is from an old version. An invite starts with {INVITE}");
        };
        let broken = "the invite is damaged. Copy all of it";
        let b = BASE64URL_NOPAD.decode(body.as_bytes()).context(broken)?;
        let (b, sum) = b.split_at_checked(b.len().saturating_sub(4)).context(broken)?;
        if blake3::hash(b).as_bytes()[..4] != *sum {
            bail!(broken);
        }
        postcard::from_bytes(b).context(broken)
    }

    pub fn server(&self) -> Result<EndpointId> {
        EndpointId::from_bytes(&self.server).context("the invite has a wrong key")
    }
}

pub fn hash(secret: &[u8; 16]) -> String {
    HEXLOWER.encode(blake3::derive_key("farfold 2026-12 invite secret", secret).as_slice())
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Names of shares are in commands and, later, in file names.
pub fn good_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 32
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !name.starts_with('-');
    if !ok {
        bail!("{name:?} is not a good name. Use a-z, 0-9 and -, 32 characters at most");
    }
    Ok(())
}

/// A name that another computer sends. It goes to the terminal, so no control characters.
fn clean(name: &str) -> String {
    let n: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || "-_.".contains(*c))
        .take(40)
        .collect();
    if n.is_empty() { "computer".into() } else { n }
}

impl Device {
    pub fn access(&self, share: &str, f: &Folder) -> Option<Access> {
        match self.shares.get(share) {
            Some(a) => *a,
            None => self.all.filter(|_| !f.private),
        }
    }
}

impl Server {
    /// Uses an invite. True if `key` now has access.
    pub fn pair(&mut self, key: EndpointId, name: &str, secret: &[u8; 16], now: u64) -> bool {
        let hash = hash(secret);
        if self.devices.iter().any(|d| d.key == key && d.invite == hash) {
            return true;
        }
        self.invites.retain(|i| i.expires > now);
        let Some(i) = self.invites.iter().position(|i| i.hash == hash) else {
            return false;
        };
        let invite = self.invites.remove(i);
        let shares: BTreeMap<_, _> = invite.shares.into_iter().filter(|(n, _)| self.shares.contains_key(n)).map(|(n, a)| (n, Some(a))).collect();
        if invite.all.is_none() && shares.is_empty() {
            return false;
        }
        if let Some(d) = self.devices.iter_mut().find(|d| d.key == key) {
            d.shares.extend(shares);
            d.all = invite.all.or(d.all);
            d.invite = hash;
            return true;
        }
        let base = clean(name);
        let mut name = base.clone();
        let mut n = 2;
        while self.devices.iter().any(|d| d.name == name) {
            name = format!("{base}-{n}");
            n += 1;
        }
        self.devices.push(Device { name, key, added: now, all: invite.all, shares, invite: hash });
        true
    }

    /// The folder, if this computer may use the share.
    pub fn allowed(&self, key: &EndpointId, share: &str) -> Option<(&Folder, Access)> {
        let f = self.shares.get(share)?;
        Some((f, self.devices.iter().find(|d| d.key == *key)?.access(share, f)?))
    }
}

#[derive(Clone)]
pub struct Dir(PathBuf);

impl Dir {
    pub fn new(given: Option<PathBuf>) -> Result<Self> {
        let var = |n: &str| std::env::var_os(n).filter(|v| !v.is_empty()).map(PathBuf::from);
        let dir = match given {
            Some(d) => d,
            // After the installation of the service, all commands use its settings.
            None if cfg!(windows) && windows_service_dir().is_dir() => windows_service_dir(),
            None if cfg!(windows) => var("LOCALAPPDATA").context("no LOCALAPPDATA")?.join("farfold"),
            None if is_root() => "/var/lib/farfold".into(),
            None => match var("XDG_DATA_HOME") {
                Some(d) => d.join("farfold"),
                None => var("HOME").context("no HOME")?.join(".local/share/farfold"),
            },
        };
        let mut b = fs::DirBuilder::new();
        b.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
        b.create(&dir).with_context(|| format!("cannot make the folder {}", dir.display()))?;
        #[cfg(target_os = "linux")]
        become_owner(&dir)?;
        Ok(Dir(dir))
    }

    pub fn path(&self, file: &str) -> PathBuf {
        self.0.join(file)
    }

    /// The folder for local copies. Not with the settings of a user: backups must not take it.
    pub fn copies(&self) -> PathBuf {
        match self.0.to_str().and_then(|d| d.strip_suffix("/.local/share/farfold")) {
            Some(home) => Path::new(home).join(".cache/farfold"),
            None => self.0.join("copies"),
        }
    }

    /// The lists and the unsent changes of one drive. They are not only copies.
    pub fn drive_dir(&self, r: &Remote) -> Result<PathBuf> {
        let key = self.copies_key(r, &[])?;
        Ok(self.0.join("drives").join(&lock::text(&blake3::derive_key("farfold 2026 folder of a drive", &key))[..16]))
    }

    /// The secret for the local copies of one drive.
    pub fn copies_key(&self, r: &Remote, seal: &[u8]) -> Result<[u8; 32]> {
        let mut all = self.client_key()?.to_bytes().to_vec();
        all.extend(r.server.as_bytes());
        all.extend(r.share.as_bytes());
        all.extend(seal);
        Ok(blake3::derive_key("farfold 2026 local copies of a drive", &all))
    }

    /// The key of this computer. The first use makes it.
    pub fn key(&self, file: &str, state: &str) -> Result<SecretKey> {
        let path = self.path(file);
        match fs::read(&path) {
            Ok(b) => {
                let b: [u8; 32] = b.try_into().ok().with_context(|| format!("{} is damaged", path.display()))?;
                Ok(SecretKey::from_bytes(&b))
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                // With a new key, no other computer finds this one again. Do not hide that.
                if self.path(state).exists() {
                    bail!("{} is missing, but {state} exists. Restore the key from a backup, or delete {state} and pair again", path.display());
                }
                let key = SecretKey::generate();
                replace(&path, &key.to_bytes())?;
                Ok(key)
            }
            Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
        }
    }

    pub fn server_key(&self) -> Result<SecretKey> {
        self.key("server.key", SERVER)
    }
    pub fn client_key(&self) -> Result<SecretKey> {
        self.key("client.key", CLIENT)
    }

    pub fn server(&self) -> Result<Server> {
        self.read(SERVER)
    }
    pub fn client(&self) -> Result<Client> {
        self.read(CLIENT)
    }
    pub fn change_server<T>(&self, f: impl FnOnce(&mut Server) -> Result<T>) -> Result<T> {
        // First the key: later, settings without a key mean that the key got lost.
        self.server_key()?;
        self.change(SERVER, f)
    }
    pub fn change_client<T>(&self, f: impl FnOnce(&mut Client) -> Result<T>) -> Result<T> {
        self.client_key()?;
        self.change(CLIENT, f)
    }

    /// A missing file is empty. A damaged one is an error: it must not look like "no access".
    pub fn read<S: DeserializeOwned + Default>(&self, file: &str) -> Result<S> {
        let path = self.path(file);
        match fs::read(&path) {
            Ok(b) => serde_json::from_slice(&b).with_context(|| format!("{} is damaged", path.display())),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(S::default()),
            Err(e) if e.kind() == ErrorKind::PermissionDenied && cfg!(windows) => {
                bail!("cannot read {}. Run this command as administrator", path.display())
            }
            Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
        }
    }

    /// Writes a file that only one program changes.
    #[cfg(target_os = "linux")]
    pub fn write_text(&self, file: &str, text: &str) -> Result<()> {
        replace(&self.path(file), text.as_bytes())
    }

    pub fn write<S: Serialize>(&self, file: &str, s: &S) -> Result<()> {
        replace(&self.path(file), &serde_json::to_vec_pretty(s)?)
    }

    /// Two programs cannot change the file at the same time. An error in `f` changes nothing.
    pub fn change<S: DeserializeOwned + Default + Serialize, T>(&self, file: &str, f: impl FnOnce(&mut S) -> Result<T>) -> Result<T> {
        let lock = self.open_lock("lock")?;
        lock.lock().context("cannot lock the settings")?;
        let mut s = self.read(file)?;
        let r = f(&mut s)?;
        replace(&self.path(file), &serde_json::to_vec_pretty(&s)?)?;
        Ok(r)
    }

    fn open_lock(&self, name: &str) -> Result<File> {
        let path = self.path(name);
        OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .with_context(|| format!("cannot open {}", path.display()))
    }

    /// Looks one time, so it does not wait. A page can ask it often.
    #[cfg(target_os = "linux")]
    pub fn runs(&self, what: &str) -> bool {
        self.open_lock(&format!("{what}.running")).is_ok_and(|f| matches!(f.try_lock(), Err(fs::TryLockError::WouldBlock)))
    }

    /// Only one program can use a key on the network at a time. Hold the result.
    pub fn only_one(&self, what: &str) -> Result<File> {
        let f = self.open_lock(&format!("{what}.running"))?;
        // `status` looks at the lock for a moment. Do not fail because of that.
        // One success is enough: on Windows, a second lock fails, also in the same program.
        for _ in 0..20 {
            match f.try_lock() {
                Ok(()) => return Ok(f),
                Err(fs::TryLockError::WouldBlock) => std::thread::sleep(std::time::Duration::from_millis(50)),
                Err(fs::TryLockError::Error(e)) => return Err(e.into()),
            }
        }
        bail!("farfold already runs as {what} here. Stop it first: two programs cannot use one key")
    }
}

pub fn windows_service_dir() -> PathBuf {
    PathBuf::from(std::env::var_os("ProgramData").unwrap_or("C:\\ProgramData".into())).join("farfold")
}

/// root works as the user who has the settings. So the service can read what the commands write,
/// and that user cannot use a command of root to change other files.
#[cfg(target_os = "linux")]
fn become_owner(dir: &Path) -> Result<()> {
    use rustix::process::{Gid, Uid};
    use rustix::thread::{set_thread_groups, set_thread_res_gid, set_thread_res_uid};
    use std::os::unix::fs::MetadataExt;
    let m = fs::symlink_metadata(dir)?;
    if !is_root() || m.uid() == 0 {
        return Ok(());
    }
    if !m.is_dir() {
        bail!("{} is not a folder", dir.display());
    }
    let (u, g) = (Uid::from_raw(m.uid()), Gid::from_raw(m.gid()));
    // Only for this thread. So this is the first thing that the program does.
    set_thread_groups(&[g])?;
    set_thread_res_gid(g, g, g)?;
    set_thread_res_uid(u, u, u)?;
    Ok(())
}

/// All of the new content or all of the old one, also after a power loss.
fn replace(path: &Path, data: &[u8]) -> Result<()> {
    let new = path.with_extension("new");
    let result = (|| {
        let mut o = OpenOptions::new();
        o.create(true).truncate(true).write(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
        let mut f = o.open(&new)?;
        f.write_all(data)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&new, path)?;
        #[cfg(unix)]
        File::open(path.parent().unwrap_or(Path::new(".")))?.sync_all()?;
        std::io::Result::Ok(())
    })();
    result.with_context(|| format!("cannot write {}", path.display()))
}

pub fn is_root() -> bool {
    #[cfg(target_os = "linux")]
    return rustix::process::geteuid().is_root();
    #[cfg(not(target_os = "linux"))]
    false
}

pub fn computer_name() -> String {
    let name = if cfg!(windows) {
        std::env::var("COMPUTERNAME").ok()
    } else if cfg!(target_os = "macos") {
        let r = std::process::Command::new("/usr/sbin/scutil").args(["--get", "LocalHostName"]).output();
        r.ok().and_then(|o| String::from_utf8(o.stdout).ok())
    } else {
        fs::read_to_string("/proc/sys/kernel/hostname").ok()
    };
    clean(&name.unwrap_or_default().trim().to_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> EndpointId {
        SecretKey::generate().public()
    }
    fn server(secret: &[u8; 16], expires: u64) -> Server {
        Server {
            shares: BTreeMap::from([("cloud".into(), Folder::new("/x".into()))]),
            devices: vec![],
            invites: vec![Invite { hash: hash(secret), all: None, shares: BTreeMap::from([("cloud".into(), Access::Read)]), expires }],
        }
    }

    #[test]
    fn an_invite_works_one_time_for_one_computer() {
        let (a, b, s) = (key(), key(), [7; 16]);
        let mut st = server(&s, 100);
        assert!(!st.pair(a, "a", &[8; 16], 50));
        assert!(st.allowed(&a, "cloud").is_none());
        assert!(st.pair(a, "pc\u{1b}[31m evil", &s, 50));
        assert_eq!(st.devices[0].name, "pc31mevil");
        assert!(st.allowed(&a, "cloud").is_some() && st.allowed(&a, "other").is_none());
        assert!(!st.pair(b, "b", &s, 50));
        assert!(st.allowed(&b, "cloud").is_none());
        // The answer got lost: the same computer asks again, also after the invite ends.
        assert!(st.pair(a, "a", &s, 500));
        assert_eq!(st.devices.len(), 1);
        // After a removal, the old invite does not bring it back.
        st.devices.clear();
        assert!(!st.pair(a, "a", &s, 50));
    }

    #[test]
    fn an_invite_for_all_drives_is_also_for_later_ones() {
        let (a, s) = (key(), [7; 16]);
        let mut st = server(&s, 100);
        st.invites[0].all = Some(Access::Write);
        st.invites[0].shares.clear();
        assert!(st.pair(a, "a", &s, 50));
        let folder = st.shares["cloud"].clone();
        st.shares.insert("later".into(), folder.clone());
        st.shares.insert("taxes".into(), Folder { private: true, ..folder });
        let can = |st: &Server, n: &str| st.allowed(&a, n).map(|x| x.1);
        assert_eq!(can(&st, "later"), Some(Access::Write));
        assert_eq!(can(&st, "taxes"), None);
        // A rule for one drive is stronger, in both directions.
        st.devices[0].shares.extend([("later".to_string(), None), ("taxes".into(), Some(Access::Read))]);
        assert_eq!((can(&st, "later"), can(&st, "taxes")), (None, Some(Access::Read)));
        assert_eq!(can(&st, "cloud"), Some(Access::Write));
    }

    #[test]
    fn settings_of_the_version_before_still_work() {
        let k = key();
        let st: Server = serde_json::from_str(&format!(r#"{{"shares":{{"a":{{"folder":"/x"}}}},"invites":[],"devices":[{{"name":"pc","key":"{k}","added":1,"shares":{{"a":"write"}},"invite":""}}]}}"#)).unwrap();
        assert_eq!(st.allowed(&k, "a").unwrap().1, Access::Write);
        let c: Client = serde_json::from_str(&format!(r#"{{"shares":{{"a":{{"server":"{k}","share":"a","at":"/y"}}}},"joining":{{}}}}"#)).unwrap();
        assert_eq!(c.at("a").unwrap(), Path::new("/y"));
        // Keys as names of a map.
        let c = Client { parent: Some("/s".into()), servers: BTreeMap::from([(k, Source::default())]), ..c };
        let c: Client = serde_json::from_str(&serde_json::to_string(&c).unwrap()).unwrap();
        assert!(c.servers.contains_key(&k));
        assert_eq!(c.free_name("b", "drive"), "b");
        assert_eq!(c.free_name("a", "My.PC"), "a-my-pc");
    }

    #[test]
    fn an_old_invite_does_not_work() {
        assert!(!server(&[1; 16], 100).pair(key(), "a", &[1; 16], 100));
    }

    #[test]
    fn tickets() {
        let t = Ticket { server: *key().as_bytes(), secret: [9; 16] };
        let text = t.text();
        assert_eq!(Ticket::parse(&format!(" {text}\n")).unwrap(), t);
        assert!(Ticket::parse(&text[..text.len() - 1]).is_err());
        assert!(Ticket::parse(&text.replace("farfold2_", "mush1_")).is_err());
        assert!(Ticket::parse("farfold2_").is_err());
    }

    #[test]
    fn files() {
        let t = tempfile::tempdir().unwrap();
        let d = Dir::new(Some(t.path().join("s"))).unwrap();
        let k = d.server_key().unwrap();
        assert_eq!(k.public(), d.server_key().unwrap().public());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(d.path("server.key")).unwrap().permissions().mode() & 0o777, 0o600);
            assert_eq!(fs::metadata(d.path("")).unwrap().permissions().mode() & 0o777, 0o700);
        }
        d.change_server(|s| { *s = server(&[1; 16], 5); Ok(()) }).unwrap();
        assert!(d.change_server(|s| -> Result<()> { s.shares.clear(); bail!("no") }).is_err());
        assert_eq!(d.server().unwrap().shares.len(), 1);
        fs::write(d.path(SERVER), "{").unwrap();
        assert!(d.server().is_err() && d.change_server(|_| Ok(())).is_err());
        fs::remove_file(d.path("server.key")).unwrap();
        assert!(d.server_key().is_err());
        let one = d.only_one("x").unwrap();
        assert!(d.only_one("x").is_err());
        drop(one);
        assert!(d.only_one("x").is_ok());
    }
}

/// `2026-12-25 14.03`, in UTC.
pub fn day(t: u64) -> String {
    let (d, s) = ((t / 86400) as i64 + 719_468, t % 86400);
    let era = d.div_euclid(146_097);
    let doe = d.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + (m <= 2) as i64;
    format!("{y:04}-{m:02}-{:02} {:02}.{:02}", doy - (153 * mp + 2) / 5 + 1, s / 3600, s % 3600 / 60)
}
