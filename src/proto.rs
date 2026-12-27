//! What the two sides say to each other.
//!
//! One stream carries one request at a time, so slow reads do not block other requests: the
//! client opens more streams. A message is a length (u32, little endian) and a postcard body.
//! After `Response::Data`, the bytes of the file follow with no framing.
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::io::{self, Read, Write};

pub const MAGIC: [u8; 8] = *b"farfold\0";
pub const VERSION: u16 = 8;
/// The longest message, without file data.
pub const MAX_MESSAGE: usize = 4 << 20;
/// The most file data in one answer.
pub const MAX_READ: u32 = 1 << 20;
/// The most entries in one `List` answer.
pub const PAGE: usize = 2000;

/// Which content a file has. It changes when the file changes. Only compare it: the server
/// decides how to make it. Each later write must name the version that it started from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FileVersion(pub [u8; 16]);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    File,
    Dir,
    /// Only for files that are not on the server: it has none.
    Link,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attr {
    pub kind: Kind,
    pub size: u64,
    /// Nanoseconds since 1970.
    pub mtime: i64,
    /// Linux can start it as a program.
    pub exec: bool,
    pub version: FileVersion,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub name: String,
    pub attr: Attr,
}

/// Paths have no `/` at the start. The share itself is the empty path.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Request {
    /// The first message of a stream. An empty share is the only share of a local port.
    Hello { magic: [u8; 8], version: u16, share: String, token: Option<Id> },
    /// The first and only message of its stream. The token of the answer opens a drive with a lock.
    Unlock { magic: [u8; 8], version: u16, share: String, password: String },
    /// The first message of a computer that has an invite. `name` is only for people.
    Pair { magic: [u8; 8], version: u16, secret: [u8; 16], name: String },
    /// The drives that this computer may use. The first and last message of its stream: the server
    /// answers now, and again after each change.
    Drives { magic: [u8; 8], version: u16 },
    Stat { path: String },
    /// The entries in the order of their names, after the name `after`.
    List { path: String, after: Option<String> },
    /// Bytes of exactly this version. A different version on the server gives `Stale`.
    Read { path: String, version: FileVersion, offset: u64, len: u32 },
    Space,
    /// Old versions and deleted files of a file, or of all that is in a folder. The newest first.
    Old { under: String },
    /// Brings one back, next to the file that is there now.
    Restore { id: String },
    /// Starts to change a file. The client makes the `id`. All later messages about the change
    /// have it, on any stream. `New` makes the file, and fails if the name exists.
    Begin { id: Id, path: String, new: bool, exec: bool },
    /// The whole content of a file that changed while the client was away. `base` is the version
    /// that it comes from. If there is another one now, both stay. `Time` must follow: with it,
    /// the server sees that it has this change already. `mine`: sizes and times of the
    /// content that it comes from, and of saves for which the client got no answer. They are no
    /// change of another computer. The version alone is too strict: a link to a file changes it.
    Bring { id: Id, path: String, base: Option<FileVersion>, exec: bool, mine: Vec<(u64, i64)> },
    /// `len` bytes follow. The server ignores a `seq` that it did already.
    Write { id: Id, seq: u64, offset: u64, len: u32 },
    Resize { id: Id, seq: u64, size: u64 },
    /// Reads the changed file, before the others see it.
    ReadOpen { id: Id, offset: u64, len: u32 },
    /// The time that the file gets when it is saved.
    Time { id: Id, mtime: i64 },
    /// Makes the change visible for all. `disk`: and waits until it is on the disk. With `ALL` as `id`:
    /// waits until all changes that were done before are on the disk, and says `Stored`. Servers before
    /// 0.3.1 do not know it, and say `Lost`.
    Save { id: Id, disk: bool },
    /// The end of the change. `keep`: save it first. If not, the old file stays.
    End { id: Id, keep: bool },
    /// The client still has the file open.
    Alive { id: Id },
    // `op` is a number that the client makes. The same one again gives the same answer.
    MakeDir { op: Id, path: String },
    Rename { op: Id, from: String, to: String, replace: bool },
    /// `version`: only this one, or one with a size and time in `mine`. Another one gives `Stale`.
    Remove { op: Id, path: String, dir: bool, version: Option<FileVersion>, mine: Vec<(u64, i64)> },
    Set { path: String, mtime: Option<i64>, exec: Option<bool> },
    /// The changes after the number `since`. The server answers now, and again after each change.
    /// It is the last request of its stream.
    Changes { epoch: u64, since: u64 },
    /// The small picture that the server made of this version of a photo. No bytes: there is none.
    Small { path: String, version: FileVersion },
    /// Moves something to another drive of the same server. `link`: it stays here too, and a change in
    /// one place shows in both. `token` is for a drive with a lock. The new name must be free.
    MoveTo { op: Id, path: String, share: String, token: Option<Id>, to: String, link: bool },
    /// The drives and paths where this file is too. Only those that this computer may use.
    Places { path: String },
    /// The deleted files. The newest first.
    Trash,
    /// Deletes these deleted files for ever. `all`: all of them.
    Purge { ids: Vec<String>, all: bool },
    /// The list of this server for new files that must not come to it. Servers before 0.4 do not know it.
    Ignore,
    /// Problems of the server. The first and last message of its stream, as `Drives`. Servers before
    /// 0.5 do not know it.
    Notices { magic: [u8; 8], version: u16 },
    /// Are files with these contents here, or were they? At most `MANY` at a time. Servers before 0.6
    /// do not know it.
    Have { files: Vec<Want> },
}

/// How many files one `Have` asks for.
pub const MANY: usize = 50;

/// A file of a computer: the BLAKE3 of its content, and its name for a hint.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Want {
    pub name: String,
    pub size: u64,
    pub hash: [u8; 32],
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum How {
    /// This content is there now.
    Here,
    /// It was there until `time`, and the file has another content now.
    Changed,
    Deleted,
    /// The file has another path now.
    Moved,
    /// Only the name is the same.
    Name,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Found {
    pub path: String,
    pub how: How,
    /// Seconds since 1970. 0 for `Here` and `Name`.
    pub time: u64,
    /// For `Restore`, as long as the old version is there.
    pub id: Option<String>,
}

/// One line of the list of old versions.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Old {
    pub id: String,
    pub time: u64,
    pub path: String,
    pub size: u64,
    /// `changed`, `deleted` or `unfinished`.
    pub why: String,
    pub by: String,
}

impl Request {
    /// It brings something that must go to the disk.
    pub fn is_new(&self) -> bool {
        match self {
            Request::Save { id, .. } => *id != ALL,
            Request::End { keep, .. } => *keep,
            Request::Begin { .. } | Request::Bring { .. } | Request::Write { .. } | Request::Resize { .. } | Request::MakeDir { .. } | Request::Rename { .. } | Request::Remove { .. } | Request::Set { .. } | Request::Restore { .. } | Request::MoveTo { .. } => true,
            _ => false,
        }
    }
}

/// A problem that a person must know about. `id`: another problem, or worse than before.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notice {
    pub id: String,
    pub text: String,
}
/// A drive that a computer may use.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Offer {
    pub name: String,
    pub write: bool,
    /// It needs a password.
    pub locked: bool,
    /// The secret for local copies, if there is no lock.
    pub seal: Option<[u8; 32]>,
}

pub type Id = [u8; 16];
pub const ALL: Id = [0; 16];

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Response {
    Hello { version: u16, name: String, write: bool },
    Attr(Attr),
    /// A new name or time. `was` is the version of the same content before.
    Changed { attr: Attr, was: FileVersion },
    /// The answer to `Stat`. `name` is the real path, if it has other upper and lower case.
    Found { attr: Attr, name: Option<String> },
    List { entries: Vec<Entry>, more: bool },
    /// This many bytes follow. Fewer than the request asked for means the end of the file.
    Data { len: u32 },
    Space { total: u64, free: u64 },
    /// `name` is the name of the computer, for people.
    Drives { name: String, drives: Vec<Offer> },
    Old(Vec<Old>),
    Restored { path: String },
    Error(Fault),
    Paired,
    Unlocked { token: Id, seal: [u8; 32], minutes: u64 },
    Done,
    /// `other` is a name for the change. Another computer changed the file too, and both stay.
    Saved { attr: Attr, other: Option<String> },
    /// `epoch` 0: the server does not see changes. `all`: forget everything that you know.
    /// A path with `/` at the end: and everything in it.
    Changes { epoch: u64, next: u64, all: bool, paths: Vec<String> },
    Places(Vec<(String, String)>),
    /// The answer has only the newest files, but `count` and `size` are for all.
    Trash { files: Vec<Old>, count: u64, size: u64 },
    /// `run` is another one after each start of the server, and if its disk was away. Changes that it
    /// did under another `run` can be lost.
    Stored { run: Id },
    /// The rules for what stays on the computers.
    Ignore(String),
    Notices(Vec<Notice>),
    /// For each file of the question. `left`: the server did not read so many files yet, so a "no" is
    /// not sure.
    Have { found: Vec<Vec<Found>>, left: u64 },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Fault {
    NotFound,
    NotADirectory,
    IsADirectory,
    AccessDenied,
    /// The file changed since the version that the request names.
    Stale,
    BadRequest,
    Io(String),
    /// This computer may not use the share, or the share does not exist. It does not say which.
    NoAccess,
    /// The invite was used, or it is too old.
    BadInvite,
    /// The other side has a different version of the protocol.
    BadVersion,
    Exists,
    NotEmpty,
    /// This computer can only read.
    ReadOnly,
    Full,
    NameTooLong,
    /// The server does not know the change any more: it started again, or the client was away too long.
    Lost,
    /// The drive needs the password.
    Locked,
    WrongPassword,
    /// Too many wrong passwords. The next try is possible after this many seconds.
    Wait(u64),
    /// Only on the client: no connection.
    Offline(String),
    /// Only on the client: this program loaded too much. See `guard`.
    TooMuch,
    /// A program has it open to change it.
    Busy,
    /// The two drives are on different disks.
    Apart,
}

impl std::fmt::Display for Fault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Fault::Io(e) => write!(f, "{e}"),
            Fault::Offline(e) => write!(f, "offline: {e}"),
            Fault::Locked => write!(f, "the drive is locked"),
            Fault::TooMuch => write!(f, "this program loads too many files"),
            Fault::Busy => write!(f, "a program still has it open. Close it and try again"),
            Fault::Apart => write!(f, "the two drives are on different disks. Copy it instead"),
            Fault::WrongPassword => write!(f, "the password is wrong"),
            Fault::Wait(s) => write!(f, "too many wrong passwords. Try again in {s} seconds"),
            Fault::Lost => write!(f, "the server lost the change. It started again, or this computer was away too long"),
            Fault::ReadOnly => write!(f, "this computer can only read the share"),
            Fault::Exists => write!(f, "this name exists already"),
            Fault::NotFound => write!(f, "it does not exist"),
            Fault::NoAccess => write!(f, "this computer has no access to the share. Ask its owner"),
            Fault::BadInvite => write!(f, "the invite was used already, or it is too old. Ask for a new one"),
            Fault::BadVersion => write!(f, "the other side has a different version of farfold"),
            Fault::Full => write!(f, "the disk of the other computer is full"),
            Fault::Stale => write!(f, "another computer changed the file"),
            other => write!(f, "{other:?}"),
        }
    }
}
impl std::error::Error for Fault {}

fn bad(e: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e.to_string())
}

pub fn send<T: Serialize>(w: &mut (impl Write + ?Sized), message: &T) -> io::Result<()> {
    let mut buf = postcard::to_extend(message, vec![0; 4]).map_err(bad)?;
    let len = buf.len() - 4;
    if len > MAX_MESSAGE {
        return Err(bad("the message is too long"));
    }
    buf[..4].copy_from_slice(&(len as u32).to_le_bytes());
    w.write_all(&buf)?;
    w.flush()
}

pub fn receive<T: DeserializeOwned>(r: &mut (impl Read + ?Sized)) -> io::Result<T> {
    let mut len = [0; 4];
    r.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_MESSAGE {
        return Err(bad("the message is too long"));
    }
    let mut buf = vec![0; len];
    r.read_exact(&mut buf)?;
    postcard::from_bytes(&buf).map_err(bad)
}

/// True for a path that stays in the share. The server also makes the kernel check it.
/// Two names with the same key are one name: `README.md` and `readme.md`. Macs also write some
/// letters in another way.
pub fn name_key(name: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    if name.is_ascii() {
        return name.to_ascii_lowercase();
    }
    name.nfc().flat_map(char::to_lowercase).nfc().collect()
}

pub struct News {
    pub epoch: u64,
    pub next: u64,
    pub all: bool,
    pub paths: Vec<String>,
}

pub fn good_path(path: &str) -> bool {
    path.is_empty()
        || (path.len() <= 4096
            && path
                .split('/')
                .all(|p| !p.is_empty() && p.len() <= 255 && p != "." && p != ".." && !p.contains('\0')))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths() {
        for p in ["", "a", "a/b", "..a/b..", "a b/ü.txt", "a\\b"] {
            assert!(good_path(p), "{p:?}");
        }
        for p in ["/", "/a", "a/", "a//b", ".", "..", "a/../b", "a/.", "a\0b"] {
            assert!(!good_path(p), "{p:?}");
        }
    }

    #[test]
    fn a_long_length_is_refused_before_memory_is_used() {
        let mut data: &[u8] = &[0xff, 0xff, 0xff, 0xff, 1, 2];
        assert!(receive::<Request>(&mut data).is_err());
    }
}
