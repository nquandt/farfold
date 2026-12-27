//! The share as a normal folder of Windows, with the "Cloud Files" of Windows, as OneDrive uses it.
//! Each file shows its full size, and its bytes come when a program opens it. No driver to install.
//!
//! The folder is a real folder on the disk of this computer. Windows asks us for lists, bytes,
//! deletes and new names. New files and new content it does not tell: we watch the folder for them,
//! and they go through the queue of `Local`. So they get to the server later too.
//!
//! Three things can happen at the same time: a program changes a name, a change goes up, and a
//! change comes down. `gate` puts them in order.
use crate::act;
use crate::names::{from_windows, to_windows};
use crate::proto::{Attr, Entry, Fault, FileVersion, Kind, name_key};
use crate::vfs::{Vfs, join};
use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::c_void;
use std::mem::{offset_of, size_of};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};
use windows::Win32::Foundation::*;
use windows::Win32::Storage::CloudFilters::*;
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::System::IO::{CancelIoEx, DeviceIoControl, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::{GUID, HRESULT, PCWSTR};

const PROVIDER: &str = "farfold";
const ID: GUID = GUID::from_u128(0x6fa1fa1d_7c1e_4d0a_9b9b_0fa2f01d2026);
/// The year 1970 in the time of Windows.
const EPOCH: i64 = 116_444_736_000_000_000;
const PINNED: u32 = 0x8_0000;
const UNPINNED: u32 = 0x10_0000;
const NOT_INDEXED: u32 = 0x2000;
/// A program is often not ready after its first write.
const QUIET: Duration = Duration::from_secs(1);
const PART: i64 = 1 << 20;
const HANDS: usize = 8;
const ALL: FILE_SHARE_MODE = FILE_SHARE_MODE(7);

type Fail = windows::core::Error;

fn code(e: &Fail) -> u32 {
    let c = e.code().0 as u32;
    if c >> 16 == 0x8007 { c & 0xffff } else { c }
}
fn wide(s: &Path) -> Vec<u16> {
    s.as_os_str().encode_wide().chain([0]).collect()
}
fn wide_name(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}
fn disk(e: impl std::fmt::Display) -> Fault {
    Fault::Io(format!("the folder on this computer: {e}"))
}
fn to_time(mtime: i64) -> i64 {
    (mtime.div_euclid(100) + EPOCH).max(1)
}

/// What Windows keeps for us with each file.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Mark {
    version: FileVersion,
    size: u64,
    /// In the time of Windows.
    time: i64,
    /// The server does not have this version yet.
    waits: bool,
    /// To see that it moved while farfold did not run. Empty if it is too long.
    path: String,
}

impl Mark {
    fn new(a: &Attr, path: &str, waits: bool) -> Self {
        Mark { version: a.version, size: a.size, time: to_time(a.mtime), waits, path: if path.len() < 3000 { path.into() } else { String::new() } }
    }
    fn bytes(&self) -> Vec<u8> {
        postcard::to_stdvec(self).expect("it is only bytes")
    }
}

/// A file or a folder on the disk here. This never loads anything.
#[derive(Clone, Debug)]
struct Here {
    name: String,
    attrs: u32,
    state: u32,
    size: u64,
    time: i64,
}

impl Here {
    fn of(d: &WIN32_FIND_DATAW) -> Self {
        let len = d.cFileName.iter().position(|c| *c == 0).unwrap_or(d.cFileName.len());
        // SAFETY: only numbers.
        let state = unsafe { CfGetPlaceholderStateFromAttributeTag(d.dwFileAttributes, d.dwReserved0) };
        let two = |h: u32, l: u32| (h as u64) << 32 | l as u64;
        Here {
            name: String::from_utf16_lossy(&d.cFileName[..len]),
            attrs: d.dwFileAttributes,
            state: if state == CF_PLACEHOLDER_STATE_INVALID { 0 } else { state.0 },
            size: two(d.nFileSizeHigh, d.nFileSizeLow),
            time: two(d.ftLastWriteTime.dwHighDateTime, d.ftLastWriteTime.dwLowDateTime) as i64,
        }
    }
    fn has(&self, s: CF_PLACEHOLDER_STATE) -> bool {
        self.state & s.0 != 0
    }
    fn is_dir(&self) -> bool {
        self.attrs & FILE_ATTRIBUTE_DIRECTORY.0 != 0
    }
    fn ours(&self) -> bool {
        self.has(CF_PLACEHOLDER_STATE_PLACEHOLDER)
    }
    fn even(&self) -> bool {
        self.ours() && self.has(CF_PLACEHOLDER_STATE_IN_SYNC)
    }
    /// All of the bytes, or the list of the folder, are here.
    fn full(&self) -> bool {
        !self.has(CF_PLACEHOLDER_STATE_PARTIAL)
    }
    /// A link of the person, for example. We cannot share it.
    fn strange(&self) -> bool {
        self.attrs & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 && !self.ours()
    }
}

struct Find(HANDLE);
impl Drop for Find {
    fn drop(&mut self) {
        // SAFETY: it is open.
        let _ = unsafe { FindClose(self.0) };
    }
}

fn find(what: &Path) -> std::result::Result<Vec<Here>, Fail> {
    let w = wide(what);
    let mut d = WIN32_FIND_DATAW::default();
    // SAFETY: `w` ends with 0, and `d` is there for each call.
    let f = Find(unsafe { FindFirstFileExW(PCWSTR(w.as_ptr()), FindExInfoBasic, &mut d as *mut _ as *mut c_void, FindExSearchNameMatch, None, FIND_FIRST_EX_LARGE_FETCH)? });
    let mut out = vec![];
    loop {
        let h = Here::of(&d);
        if h.name != "." && h.name != ".." {
            out.push(h);
        }
        if let Err(e) = unsafe { FindNextFileW(f.0, &mut d) } {
            return if code(&e) == ERROR_NO_MORE_FILES.0 { Ok(out) } else { Err(e) };
        }
    }
}

fn look(p: &Path) -> std::result::Result<Option<Here>, Fail> {
    match find(p) {
        Ok(mut v) => Ok(v.pop()),
        Err(e) if [ERROR_FILE_NOT_FOUND.0, ERROR_PATH_NOT_FOUND.0, ERROR_NO_MORE_FILES.0].contains(&code(&e)) => Ok(None),
        Err(e) => Err(e),
    }
}

/// The space that a file uses on the disk here.
fn on_disk(p: &Path) -> u64 {
    let w = wide(p);
    let mut high = 0;
    // SAFETY: `w` ends with 0.
    let low = unsafe { GetCompressedFileSizeW(PCWSTR(w.as_ptr()), Some(&mut high)) };
    if low == u32::MAX { 0 } else { (high as u64) << 32 | low as u64 }
}

fn free(p: &Path, h: &Here) -> std::result::Result<(), Fail> {
    let f = open_alone(p, h)?;
    // SAFETY: only the handle.
    unsafe { CfDehydratePlaceholder(f.0, 0, -1, CF_DEHYDRATE_FLAG_NONE, None) }
}

/// An open file. `Cf` handles protect the file from other programs while we change it.
struct Open(HANDLE, bool);
// SAFETY: a handle belongs to the process.
unsafe impl Send for Open {}
impl Drop for Open {
    fn drop(&mut self) {
        // SAFETY: it is open.
        unsafe {
            if self.1 { CfCloseHandle(self.0) } else { let _ = CloseHandle(self.0); }
        }
    }
}

const READ: u32 = 0x8000_0000;
/// Enough for all changes of our marks. It works also while a program has the file open.
const MARK: u32 = 0x4_0000 | 0x80;

fn open(p: &Path, access: u32, share: FILE_SHARE_MODE) -> std::result::Result<Open, Fail> {
    let w = wide(p);
    // SAFETY: `w` ends with 0.
    unsafe { CreateFileW(PCWSTR(w.as_ptr()), access, share, None, OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT, None) }.map(|h| Open(h, false))
}

/// Only we have it. An error, if a program uses it. Windows gets all bytes of the file for this.
/// So a file without its bytes opens in the normal way.
fn open_alone(p: &Path, h: &Here) -> std::result::Result<Open, Fail> {
    if !h.full() {
        return open(p, MARK, ALL);
    }
    let w = wide(p);
    // SAFETY: `w` ends with 0.
    unsafe { CfOpenFileWithOplock(PCWSTR(w.as_ptr()), CF_OPEN_FILE_FLAG_EXCLUSIVE | CF_OPEN_FILE_FLAG_WRITE_ACCESS) }.map(|h| Open(h, true))
}

impl Open {
    fn mark(&self) -> Option<Mark> {
        // One u64 for the right alignment.
        let mut b = vec![0u64; 600];
        let mut n = 0;
        // SAFETY: the size is right, and Windows does not write more.
        unsafe { CfGetPlaceholderInfo(self.0, CF_PLACEHOLDER_INFO_BASIC, b.as_mut_ptr() as *mut c_void, (b.len() * 8) as u32, Some(&mut n)) }.ok()?;
        let info = b.as_ptr() as *const CF_PLACEHOLDER_BASIC_INFO;
        // SAFETY: Windows filled it.
        let id = unsafe {
            let len = (*info).FileIdentityLength as usize;
            std::slice::from_raw_parts((info as *const u8).add(offset_of!(CF_PLACEHOLDER_BASIC_INFO, FileIdentity)), len.min(4096))
        };
        postcard::from_bytes(id).ok()
    }

    /// It grows with each change of the file.
    fn usn(&self) -> std::result::Result<i64, Fail> {
        const READ_FILE_USN_DATA: u32 = 0x900eb;
        let mut b = [0u64; 128];
        let mut n = 0;
        // SAFETY: the size is right.
        unsafe { DeviceIoControl(self.0, READ_FILE_USN_DATA, None, 0, Some(b.as_mut_ptr() as *mut c_void), size_of_val(&b) as u32, Some(&mut n), None)? };
        // USN_RECORD_V2 has 24 bytes before it, and V3 has 40.
        let v3 = (b[0] >> 32) as u16 == 3;
        Ok(b[if v3 { 5 } else { 3 }] as i64)
    }

    fn now(&self) -> std::result::Result<(u64, i64), Fail> {
        let mut i = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: only this struct.
        unsafe { GetFileInformationByHandle(self.0, &mut i)? };
        let two = |h: u32, l: u32| (h as u64) << 32 | l as u64;
        Ok((two(i.nFileSizeHigh, i.nFileSizeLow), two(i.ftLastWriteTime.dwHighDateTime, i.ftLastWriteTime.dwLowDateTime) as i64))
    }

    /// Gives the number of this change.
    fn stamp(&self, m: &Mark) -> std::result::Result<i64, Fail> {
        let b = m.bytes();
        let mut usn = 0;
        // SAFETY: `b` lives long enough.
        unsafe { CfUpdatePlaceholder(self.0, None, Some(b.as_ptr() as *const c_void), b.len() as u32, None, CF_UPDATE_FLAG_NONE, Some(&mut usn), None)? };
        Ok(usn)
    }

    fn convert(&self, m: &Mark, even: bool) -> std::result::Result<(), Fail> {
        let b = m.bytes();
        // SAFETY: `b` lives long enough.
        unsafe { CfConvertToPlaceholder(self.0, Some(b.as_ptr() as *const c_void), b.len() as u32, if even { CF_CONVERT_FLAG_MARK_IN_SYNC } else { CF_CONVERT_FLAG_NONE }, None, None) }
    }

    /// The green check, if there is no change since `usn`.
    fn even(&self, mut usn: i64) -> std::result::Result<(), Fail> {
        // SAFETY: `usn` lives long enough.
        unsafe { CfSetInSyncState(self.0, CF_IN_SYNC_STATE_IN_SYNC, CF_SET_IN_SYNC_FLAG_NONE, Some(&mut usn)) }
    }

    fn pin(&self, s: CF_PIN_STATE, deep: bool) -> std::result::Result<(), Fail> {
        // SAFETY: only the handle.
        unsafe { CfSetPinState(self.0, s, if deep { CF_SET_PIN_FLAG_RECURSE } else { CF_SET_PIN_FLAG_NONE }, None) }
    }
}

/// Bytes of a file that stays as it was at the start. If not, the last read is an error.
struct Same<'a, F: FnMut() -> bool> {
    file: &'a Open,
    at: u64,
    last: F,
}
impl<F: FnMut() -> bool> std::io::Read for Same<'_, F> {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        let mut o = OVERLAPPED::default();
        o.Anonymous.Anonymous.Offset = self.at as u32;
        o.Anonymous.Anonymous.OffsetHigh = (self.at >> 32) as u32;
        let mut n = 0;
        // SAFETY: the read ends before this returns.
        match unsafe { ReadFile(self.file.0, Some(b), Some(&mut n), Some(&mut o)) } {
            Err(e) if code(&e) != ERROR_HANDLE_EOF.0 => return Err(std::io::Error::from_raw_os_error(code(&e) as i32)),
            _ => {}
        }
        if n == 0 && !(self.last)() {
            return Err(std::io::Error::other(CHANGED));
        }
        self.at += n as u64;
        Ok(n as usize)
    }
}
const CHANGED: &str = "it changes just now";

/// A name that changes now.
struct Move {
    /// The server must still hear it.
    late: bool,
    /// The file had no other change. The new name takes its green check away.
    even: bool,
    start: Instant,
}

#[derive(Default)]
struct Gate {
    moving: HashMap<String, Move>,
    /// It grows with each change of a name. A list from before is worth nothing then.
    age: u64,
}

#[derive(Default)]
struct Work {
    /// Folders to compare with the server.
    dirty: BTreeSet<String>,
    all: bool,
    /// These did not work. Not again before this time.
    later: BTreeMap<String, Instant>,
    /// Files and folders with a change from a program, and when to look.
    files: BTreeMap<String, Instant>,
    /// Changes in the queue. The files get their green check when the server has them.
    sent: HashMap<String, (FileVersion, Instant)>,
    /// They moved out of the drive. When they are gone here, they go on the server too.
    leaving: HashSet<String>,
    /// Must be here with all bytes.
    pins: BTreeSet<String>,
    /// Folders to compare again when no change waits any more.
    unsure: BTreeSet<String>,
    /// They moved, and their marks have the old path. True: there is no other change.
    stamp: BTreeMap<String, bool>,
    keep: Vec<String>,
    told: HashSet<String>,
    /// Files that say that they changed, with the same size and time. A few programs do that. But
    /// if it does not end, something is wrong, and it must not send the file again and again.
    again: HashMap<String, (u32, Instant)>,
}

struct Root {
    vfs: Arc<Vfs>,
    at: PathBuf,
    /// The path as Windows gives it to us, without the letter.
    base: String,
    stop: AtomicBool,
    gate: Mutex<Gate>,
    work: Mutex<Work>,
    wake: Condvar,
    /// The version of each file here, so that we do not have to open it.
    seen: Mutex<HashMap<String, FileVersion>>,
    /// When a program used a file.
    used: Mutex<HashMap<String, u64>>,
    most: AtomicU64,
}

fn seconds() -> u64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}
fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |p| p.0)
}
fn moved(path: &str, from: &str, to: &str) -> Option<String> {
    let rest = path.strip_prefix(from)?;
    (rest.is_empty() || rest.starts_with('/')).then(|| format!("{to}{rest}"))
}
fn meta(a: &Attr, write: bool) -> CF_FS_METADATA {
    let t = to_time(a.mtime);
    let dir = a.kind == Kind::Dir;
    let attrs = NOT_INDEXED | if dir { FILE_ATTRIBUTE_DIRECTORY.0 } else if write { FILE_ATTRIBUTE_ARCHIVE.0 } else { FILE_ATTRIBUTE_READONLY.0 };
    CF_FS_METADATA {
        BasicInfo: FILE_BASIC_INFO { CreationTime: t, LastAccessTime: t, LastWriteTime: t, ChangeTime: t, FileAttributes: attrs },
        FileSize: if dir { 0 } else { a.size as i64 },
    }
}
fn error(f: &Fault) -> NTSTATUS {
    match f {
        Fault::Offline(_) | Fault::Lost => STATUS_CLOUD_FILE_NETWORK_UNAVAILABLE,
        Fault::AccessDenied | Fault::NoAccess | Fault::Locked | Fault::TooMuch | Fault::ReadOnly => STATUS_CLOUD_FILE_ACCESS_DENIED,
        Fault::Full => STATUS_CLOUD_FILE_INSUFFICIENT_RESOURCES,
        _ => STATUS_CLOUD_FILE_UNSUCCESSFUL,
    }
}

// ---- what Windows asks ----

/// The part of a question that we need after the callback.
#[derive(Clone, Copy)]
struct Asked {
    connection: CF_CONNECTION_KEY,
    transfer: i64,
    request: i64,
}

impl Asked {
    fn answer(&self, kind: CF_OPERATION_TYPE, size: usize, a: CF_OPERATION_PARAMETERS_0) -> std::result::Result<(), Fail> {
        let info = CF_OPERATION_INFO {
            StructSize: size_of::<CF_OPERATION_INFO>() as u32,
            Type: kind,
            ConnectionKey: self.connection,
            TransferKey: self.transfer,
            CorrelationVector: std::ptr::null(),
            SyncStatus: std::ptr::null(),
            RequestKey: self.request,
        };
        let mut p = CF_OPERATION_PARAMETERS { ParamSize: (offset_of!(CF_OPERATION_PARAMETERS, Anonymous) + size) as u32, Anonymous: a };
        // SAFETY: all pointers in `a` live in the caller.
        unsafe { CfExecute(&info, &mut p) }
    }
    fn data(&self, at: i64, r: std::result::Result<&[u8], (NTSTATUS, i64)>) -> std::result::Result<(), Fail> {
        let (status, buffer, len) = match r {
            Ok(d) => (STATUS_SUCCESS, d.as_ptr(), d.len() as i64),
            Err((s, len)) => (s, std::ptr::null(), len),
        };
        let p = CF_OPERATION_PARAMETERS_0_0 { CompletionStatus: status, Buffer: buffer as *const c_void, Offset: at, Length: len, ..Default::default() };
        self.answer(CF_OPERATION_TYPE_TRANSFER_DATA, size_of_val(&p), CF_OPERATION_PARAMETERS_0 { TransferData: p })
    }
    fn delete(&self, s: NTSTATUS) {
        let p = CF_OPERATION_PARAMETERS_0_7 { CompletionStatus: s, ..Default::default() };
        let _ = self.answer(CF_OPERATION_TYPE_ACK_DELETE, size_of_val(&p), CF_OPERATION_PARAMETERS_0 { AckDelete: p });
    }
    fn rename(&self, s: NTSTATUS) {
        let p = CF_OPERATION_PARAMETERS_0_6 { CompletionStatus: s, ..Default::default() };
        let _ = self.answer(CF_OPERATION_TYPE_ACK_RENAME, size_of_val(&p), CF_OPERATION_PARAMETERS_0 { AckRename: p });
    }
}

struct Call {
    root: Arc<Root>,
    asked: Asked,
    path: Option<String>,
    mark: Option<Mark>,
    size: u64,
    /// We did it. Windows asks us too.
    own: bool,
}

/// SAFETY: only for the pointer that Windows gives to a callback.
unsafe fn call(i: *const CF_CALLBACK_INFO) -> Option<Call> {
    // SAFETY: Windows filled it. The context is the box of `connect`, and it stays for ever.
    unsafe {
        let i = &*i;
        let root = (*(i.CallbackContext as *const Weak<Root>)).upgrade()?;
        let id = if i.FileIdentity.is_null() { &[][..] } else { std::slice::from_raw_parts(i.FileIdentity as *const u8, i.FileIdentityLength as usize) };
        let path = root.inside(&String::from_utf16_lossy(i.NormalizedPath.as_wide()));
        Some(Call {
            path,
            mark: postcard::from_bytes(id).ok(),
            asked: Asked { connection: i.ConnectionKey, transfer: i.TransferKey, request: i.RequestKey },
            size: i.FileSize.max(0) as u64,
            own: i.ProcessInfo.as_ref().is_some_and(|p| p.ProcessId == std::process::id()),
            root,
        })
    }
}

unsafe extern "system" fn on_list(i: *const CF_CALLBACK_INFO, _: *const CF_CALLBACK_PARAMETERS) {
    let Some(c) = (unsafe { call(i) }) else { return };
    std::thread::spawn(move || c.root.give_list(c.asked, c.path.as_deref()));
}
unsafe extern "system" fn on_data(i: *const CF_CALLBACK_INFO, p: *const CF_CALLBACK_PARAMETERS) {
    let Some(c) = (unsafe { call(i) }) else { return };
    // SAFETY: this callback has this part.
    let f = unsafe { (*p).Anonymous.FetchData };
    std::thread::spawn(move || c.root.give_data(&c, f.RequiredFileOffset, f.RequiredLength));
}
unsafe extern "system" fn on_delete(i: *const CF_CALLBACK_INFO, p: *const CF_CALLBACK_PARAMETERS) {
    let Some(c) = (unsafe { call(i) }) else { return };
    // SAFETY: this callback has this part.
    let f = unsafe { (*p).Anonymous.Delete.Flags }.0;
    if c.own || f & CF_CALLBACK_DELETE_FLAG_IS_UNDELETE.0 != 0 {
        return c.asked.delete(STATUS_SUCCESS);
    }
    std::thread::spawn(move || c.asked.delete(c.root.deletes(c.path.as_deref(), f & CF_CALLBACK_DELETE_FLAG_IS_DIRECTORY.0 != 0)));
}
unsafe extern "system" fn on_rename(i: *const CF_CALLBACK_INFO, p: *const CF_CALLBACK_PARAMETERS) {
    let Some(c) = (unsafe { call(i) }) else { return };
    if c.own {
        return c.asked.rename(STATUS_SUCCESS);
    }
    // SAFETY: this callback has this part.
    let to = unsafe { c.root.inside(&String::from_utf16_lossy((*p).Anonymous.Rename.TargetPath.as_wide())) };
    std::thread::spawn(move || c.asked.rename(c.root.renames(c.path, to)));
}
unsafe extern "system" fn on_renamed(i: *const CF_CALLBACK_INFO, p: *const CF_CALLBACK_PARAMETERS) {
    let Some(c) = (unsafe { call(i) }) else { return };
    // SAFETY: this callback has this part.
    let from = unsafe { c.root.inside(&String::from_utf16_lossy((*p).Anonymous.RenameCompletion.SourcePath.as_wide())) };
    if let (false, Some(from), Some(to)) = (c.own, from, c.path.clone()) {
        c.root.renamed(&from, &to);
    }
}
unsafe extern "system" fn on_close(i: *const CF_CALLBACK_INFO, _: *const CF_CALLBACK_PARAMETERS) {
    let Some(c) = (unsafe { call(i) }) else { return };
    if let (false, Some(p)) = (c.own, c.path) {
        c.root.used.lock().unwrap().insert(p, seconds());
    }
}

impl Root {
    fn path(&self, rel: &str) -> PathBuf {
        rel.split('/').filter(|p| !p.is_empty()).fold(self.at.clone(), |a, p| a.join(to_windows(p)))
    }

    /// The path in the share. None: it is not in this folder.
    fn inside(&self, full: &str) -> Option<String> {
        // Windows gives the same upper and lower case, but not in each version.
        let (mut a, mut b) = (full.chars(), self.base.chars());
        loop {
            let rest = a.as_str();
            match b.next() {
                None if rest.is_empty() || rest.starts_with('\\') => return Some(from_windows(rest)),
                None => return None,
                Some(b) if a.next().is_some_and(|a| a == b || a.to_lowercase().eq(b.to_lowercase())) => {}
                Some(_) => return None,
            }
        }
    }

    fn work(&self) -> MutexGuard<'_, Work> {
        self.work.lock().unwrap()
    }
    fn soon(&self, path: &str, wait: Duration) {
        self.work().files.insert(path.into(), Instant::now() + wait);
    }
    fn dirty(&self, dir: &str) {
        self.work().dirty.insert(dir.into());
        self.wake.notify_all();
    }
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }
    /// One time for each text, until it works.
    fn tell(&self, text: String) {
        if self.work().told.insert(text.clone()) {
            self.vfs.note(text);
        }
    }
    fn newest(&self, v: FileVersion) -> FileVersion {
        self.vfs.local().map_or(v, |l| l.shelf.newest(v))
    }

    fn give_list(&self, asked: Asked, dir: Option<&str>) {
        let send = |s: NTSTATUS, all: usize, part: &mut [CF_PLACEHOLDER_CREATE_INFO], last: bool| {
            let p = CF_OPERATION_PARAMETERS_0_4 {
                Flags: if last { CF_OPERATION_TRANSFER_PLACEHOLDERS_FLAG_DISABLE_ON_DEMAND_POPULATION } else { CF_OPERATION_TRANSFER_PLACEHOLDERS_FLAG_NONE },
                CompletionStatus: s,
                PlaceholderTotalCount: all as i64,
                PlaceholderArray: part.as_mut_ptr(),
                PlaceholderCount: part.len() as u32,
                EntriesProcessed: 0,
            };
            asked.answer(CF_OPERATION_TYPE_TRANSFER_PLACEHOLDERS, size_of_val(&p), CF_OPERATION_PARAMETERS_0 { TransferPlaceholders: p })
        };
        let Some(dir) = dir else {
            let _ = send(STATUS_CLOUD_FILE_UNSUCCESSFUL, 0, &mut [], false);
            return;
        };
        let list = match self.vfs.list(dir) {
            Ok(l) => l,
            Err(e) => {
                let _ = send(error(&e), 0, &mut [], false);
                return;
            }
        };
        let new = New::all(self, dir, list.iter());
        let mut info = new.info();
        let all = info.len();
        let r = if all == 0 { send(STATUS_SUCCESS, 0, &mut [], true) } else {
            let n = all.div_ceil(500);
            info.chunks_mut(500).enumerate().try_for_each(|(i, c)| send(STATUS_SUCCESS, all, c, i + 1 == n))
        };
        if let Err(e) = r {
            log!("the list of {dir}: {e}");
        } else {
            self.saw(dir, list.iter());
        }
        // Something can have changed since the server made the list.
        self.dirty(dir);
    }

    fn saw<'a>(&self, dir: &str, l: impl Iterator<Item = &'a Entry>) {
        let mut s = self.seen.lock().unwrap();
        for e in l.filter(|e| e.attr.kind == Kind::File) {
            s.insert(join(dir, &e.name), e.attr.version);
        }
    }

    fn give_data(&self, c: &Call, at: i64, len: i64) {
        let end = at + len;
        let (Some(path), Some(m)) = (c.path.as_deref(), &c.mark) else {
            let _ = c.asked.data(at, Err((STATUS_CLOUD_FILE_UNSUCCESSFUL, len)));
            return;
        };
        self.used.lock().unwrap().insert(path.into(), seconds());
        let mut attr = Attr { kind: Kind::File, size: c.size, mtime: 0, exec: false, version: m.version };
        let mut now = at;
        while now < end {
            let n = (end - now).min(PART);
            let r = if self.stopped() { Err(Fault::Offline("farfold stops".into())) } else { self.vfs.read_of(path, attr, now as u64, n as u32) };
            let d = match r {
                Ok(d) if d.len() as i64 == n => d,
                r => {
                    let e = r.err().unwrap_or(Fault::Stale);
                    if matches!(e, Fault::Stale | Fault::NotFound) {
                        self.vfs.forget_all();
                        // The mark can be older than we think. Look at it again.
                        self.seen.lock().unwrap().remove(path);
                        self.dirty(parent(path));
                        // The file has a new version. With the same size, Windows can take its bytes.
                        if let Ok(a) = self.vfs.stat(path)
                            && a.kind == Kind::File
                            && now == at
                            && a.size == c.size
                            && a.version != attr.version
                        {
                            attr.version = a.version;
                            continue;
                        }
                    }
                    log!("{path} cannot open: {e}");
                    let _ = c.asked.data(now, Err((error(&e), end - now)));
                    return;
                }
            };
            // An error: nobody waits for it any more.
            if c.asked.data(now, Ok(&d)).is_err() {
                return;
            }
            now += n;
        }
    }

    fn deletes(&self, path: Option<&str>, dir: bool) -> NTSTATUS {
        let Some(path) = path.filter(|p| !p.is_empty()) else { return STATUS_CLOUD_FILE_ACCESS_DENIED };
        let mut g = self.gate.lock().unwrap();
        g.age += 1;
        match self.vfs.remove(path, dir) {
            Ok(()) | Err(Fault::NotFound | Fault::NotADirectory) => {
                let mut w = self.work();
                w.files.remove(path);
                w.sent.remove(path);
                w.pins.remove(path);
                self.seen.lock().unwrap().remove(path);
                STATUS_SUCCESS
            }
            Err(e) => {
                log!("{path} is not deleted: {e}");
                self.dirty(if dir { path } else { parent(path) });
                error(&e)
            }
        }
    }

    fn renames(&self, from: Option<String>, to: Option<String>) -> NTSTATUS {
        let Some(from) = from else { return STATUS_SUCCESS };
        let mut g = self.gate.lock().unwrap();
        g.age += 1;
        let Some(to) = to else {
            if !self.vfs.remote().can_write() {
                return STATUS_CLOUD_FILE_ACCESS_DENIED;
            }
            // Windows first gets all of its bytes. So the server can lose it only after that.
            self.work().leaving.insert(from);
            return STATUS_SUCCESS;
        };
        // Windows does not say if the program wants to replace a file. Then we wait for the end.
        let there = name_key(&from) != name_key(&to) && !matches!(look(&self.path(&to)), Ok(None));
        if !there {
            match self.vfs.rename(&from, &to, false) {
                Ok(()) => {}
                // The server does not have it yet. It gets it under the new name.
                Err(Fault::NotFound) => self.soon(&to, QUIET),
                Err(e) => {
                    log!("{from} does not get the name {to}: {e}");
                    self.dirty(parent(&to));
                    return error(&e);
                }
            }
        } else if !self.vfs.remote().can_write() {
            return STATUS_CLOUD_FILE_ACCESS_DENIED;
        }
        let even = matches!(look(&self.path(&from)), Ok(Some(h)) if h.even());
        g.moving.insert(from, Move { late: there, even, start: Instant::now() });
        STATUS_SUCCESS
    }

    fn renamed(&self, from: &str, to: &str) {
        let mut g = self.gate.lock().unwrap();
        g.age += 1;
        let (late, mut even) = g.moving.remove(from).map_or((true, false), |m| (m.late, m.even));
        if late && let Err(e) = self.vfs.rename(from, to, true) {
            if e != Fault::NotFound {
                self.tell(format!("{from} has the name {to} only on this computer: {e}"));
            }
            self.soon(to, QUIET);
            even = false;
        }
        fn go<T>(m: impl Iterator<Item = (String, T)>, from: &str, to: &str) -> Vec<(String, T)> {
            m.map(|(k, v)| (moved(&k, from, to).unwrap_or(k), v)).collect()
        }
        let mut w = self.work();
        w.files = go(std::mem::take(&mut w.files).into_iter(), from, to).into_iter().collect();
        w.sent = go(std::mem::take(&mut w.sent).into_iter(), from, to).into_iter().collect();
        w.unsure = std::mem::take(&mut w.unsure).into_iter().map(|d| moved(&d, from, to).unwrap_or(d)).collect();
        w.stamp.insert(to.into(), even);
        w.dirty.insert(parent(from).into());
        w.dirty.insert(parent(to).into());
        drop(w);
        for m in [&self.used] {
            let mut m = m.lock().unwrap();
            *m = go(std::mem::take(&mut *m).into_iter(), from, to).into_iter().collect();
        }
        let mut s = self.seen.lock().unwrap();
        *s = go(std::mem::take(&mut *s).into_iter(), from, to).into_iter().collect();
        drop(s);
        self.wake.notify_all();
    }

    // ---- changes from programs ----

    /// Gives the time to wait, if it does not work now.
    fn up(&self, rel: &str) -> std::result::Result<(), Fault> {
        let p = self.path(rel);
        let Some(h) = look(&p).map_err(disk)? else {
            if self.work().leaving.remove(rel) {
                self.seen.lock().unwrap().remove(rel);
                let mut g = self.gate.lock().unwrap();
                g.age += 1;
                match act::remove(&self.vfs, rel) {
                    Ok(()) | Err(Fault::NotFound) => {}
                    Err(e) => {
                        self.work().leaving.insert(rel.into());
                        return Err(e);
                    }
                }
            }
            return Ok(());
        };
        if h.strange() {
            self.tell(format!("{rel} is only on this computer: it is a link"));
            return Ok(());
        }
        if !h.ours() && self.only_here(rel, h.is_dir()) {
            return Ok(());
        }
        if h.is_dir() {
            return self.up_dir(rel, &p, &h);
        }
        if h.even() {
            if h.attrs & PINNED != 0 && !h.full() {
                self.work().pins.insert(rel.into());
                self.wake.notify_all();
            } else if h.attrs & UNPINNED != 0 && on_disk(&p) > 0 {
                free(&p, &h).map_err(|_| Fault::Stale)?;
            }
            return Ok(());
        }
        // A program that still writes has it open.
        match open(&p, READ, FILE_SHARE_READ | FILE_SHARE_DELETE) {
            Ok(_) => {}
            Err(e) if code(&e) == ERROR_SHARING_VIOLATION.0 => return Err(Fault::Stale),
            Err(e) => return Err(disk(e)),
        }
        let f = open(&p, READ | MARK, ALL).map_err(disk)?;
        let mut base = self.seen.lock().unwrap().get(rel).copied();
        if h.ours()
            && let Some(m) = f.mark()
        {
            base = Some(m.version);
            let same = (m.size, m.time) == (h.size, h.time);
            if same && !m.waits {
                let mut w = self.work();
                let (n, next) = w.again.get(rel).copied().unwrap_or((0, Instant::now()));
                if next > Instant::now() {
                    w.files.insert(rel.into(), next);
                    return Ok(());
                }
                w.again.insert(rel.into(), (n + 1, Instant::now() + Duration::from_secs(if n < 2 { 0 } else { 1 << n.min(10) })));
            } else {
                self.work().again.remove(rel);
            }
            if m.waits && self.newest(m.version) != m.version {
                // The server has this one. `arrived` comes soon.
                if same {
                    self.work().sent.entry(rel.into()).or_insert((m.version, Instant::now()));
                    return Ok(());
                }
            } else if m.waits {
                if self.vfs.local().is_some_and(|l| l.stage_of(&m.version).is_some()) {
                    if same {
                        // It is in the queue already.
                        self.work().sent.entry(rel.into()).or_insert((m.version, Instant::now()));
                        return Ok(());
                    }
                } else if let Ok(a) = self.vfs.stat(rel)
                    && (a.size, to_time(a.mtime)) == (m.size, m.time)
                {
                    // The server got it, and then farfold started again.
                    if same {
                        return self.good(rel, &f, a.version);
                    }
                    base = Some(a.version);
                }
            }
            if !h.full() && same {
                // There is only a new name.
                match self.vfs.stat(rel) {
                    Ok(_) => {}
                    Err(Fault::NotFound) if m.path != rel && self.vfs.stat(&m.path).is_ok_and(|a| a.version == self.newest(m.version)) => self.vfs.rename(&m.path, rel, false)?,
                    Err(Fault::NotFound) => {
                        drop(f);
                        self.tell(format!("{rel} is gone: another computer deleted it, and its bytes were not here"));
                        return erase(&p, &h).map_err(disk);
                    }
                    Err(e) => return Err(e),
                }
                self.dirty(parent(rel));
                return self.good(rel, &f, self.newest(m.version));
            }
            if !h.full() {
                // SAFETY: only the handle.
                unsafe { CfHydratePlaceholder(f.0, 0, -1, CF_HYDRATE_FLAG_NONE, None) }.map_err(disk)?;
            }
        }
        let was = f.usn().map_err(disk)?;
        let (size, time) = f.now().map_err(disk)?;
        // From the last byte to the mark on the file, no name may change.
        let mut gate = None;
        let last = || {
            let ok = f.usn().is_ok_and(|u| u == was);
            let g = self.gate.lock().unwrap();
            let there = !g.moving.contains_key(rel) && matches!(look(&p), Ok(Some(_)));
            gate = Some(g);
            ok && there
        };
        let r = self.vfs.bring(rel, base, size, (time - EPOCH) * 100, &mut Same { file: &f, at: 0, last });
        let a = match r {
            Err(Fault::Io(e)) if e.ends_with(CHANGED) => return Err(Fault::Stale),
            r => r?,
        };
        let m = Mark { time, ..Mark::new(&a, rel, true) };
        if h.ours() { f.stamp(&m).map(drop) } else { f.convert(&m, false) }.map_err(disk)?;
        self.seen.lock().unwrap().insert(rel.into(), a.version);
        self.work().sent.insert(rel.into(), (a.version, Instant::now()));
        if let Some(g) = &mut gate {
            g.age += 1;
        }
        Ok(())
    }

    /// The files of this drive are in a normal folder. So what stays here only has to be left alone.
    fn only_here(&self, rel: &str, dir: bool) -> bool {
        let Some(h) = self.vfs.here() else { return false };
        let names = |d: &str| find(&self.path(d).join("*")).map(|l| l.iter().map(|c| from_windows(&c.name)).collect()).unwrap_or_default();
        let rules = h.rules.read().unwrap();
        // A folder that is on the server stays there, with all that is in it.
        rules.stays(rel, dir, &names).is_some_and(|top| top == rel || !look(&self.path(top)).is_ok_and(|t| t.is_some_and(|t| t.ours())))
    }

    fn up_dir(&self, rel: &str, p: &Path, h: &Here) -> std::result::Result<(), Fault> {
        if h.ours() {
            if h.attrs & PINNED != 0 && !h.full() {
                self.work().pins.insert(rel.into());
                self.wake.notify_all();
            }
            if h.even() {
                return Ok(());
            }
            // It moved, and the server did not hear it.
            let new = match self.vfs.stat(rel) {
                Ok(_) => false,
                Err(Fault::NotFound) => {
                    self.vfs.make_dir(rel)?;
                    true
                }
                Err(e) => return Err(e),
            };
            let f = open(p, MARK, ALL).map_err(disk)?;
            if let Some(m) = f.mark() {
                f.stamp(&Mark { path: rel.into(), ..m }).and_then(|u| f.even(u)).map_err(disk)?;
            }
            if new && h.full() {
                for c in find(&p.join("*")).map_err(disk)? {
                    self.soon(&join(rel, &from_windows(&c.name)), Duration::ZERO);
                }
            }
            return Ok(());
        }
        {
            let mut g = self.gate.lock().unwrap();
            g.age += 1;
            let a = match self.vfs.stat(rel) {
                Ok(a) if a.kind == Kind::Dir => a,
                Ok(_) => return Err(Fault::Exists),
                Err(Fault::NotFound) => self.vfs.make_dir(rel)?,
                Err(e) => return Err(e),
            };
            open(p, MARK, ALL).and_then(|f| f.convert(&Mark::new(&a, rel, false), true)).map_err(disk)?;
        }
        for c in find(&p.join("*")).map_err(disk)? {
            self.soon(&join(rel, &from_windows(&c.name)), Duration::ZERO);
        }
        self.dirty(rel);
        Ok(())
    }

    /// The server has it as `version`. It gets the green check if it is still the same.
    fn good(&self, rel: &str, f: &Open, version: FileVersion) -> std::result::Result<(), Fault> {
        let Some(m) = f.mark() else { return Ok(()) };
        // Only this number is right for the next call. The one of `usn` is not.
        let usn = f.stamp(&Mark { version, waits: false, path: rel.into(), ..m.clone() }).map_err(disk)?;
        self.seen.lock().unwrap().insert(rel.into(), version);
        if f.now().map_err(disk)? == (m.size, m.time) {
            if let Err(e) = f.even(usn) {
                log!("{rel} changed again: {e}");
                self.soon(rel, QUIET);
            }
        } else {
            self.soon(rel, QUIET);
        }
        Ok(())
    }

    fn arrived(&self) {
        let sent: Vec<_> = self.work().sent.iter().map(|(p, (v, t))| (p.clone(), *v, *t)).collect();
        for (p, v, t) in sent {
            let now = self.newest(v);
            let lost = now == v && t.elapsed() > Duration::from_secs(5) && self.vfs.local().is_none_or(|l| l.pending() == 0);
            if now == v && !lost {
                continue;
            }
            let _g = self.gate.lock().unwrap();
            {
                let mut w = self.work();
                // It changed again.
                if w.sent.get(&p).is_none_or(|s| s.0 != v) {
                    continue;
                }
                w.sent.remove(&p);
            }
            let Ok(f) = open(&self.path(&p), READ | MARK, ALL) else { continue };
            if lost {
                if let Some(m) = f.mark() {
                    let _ = f.stamp(&Mark { waits: false, ..m });
                }
                self.soon(&p, Duration::ZERO);
            } else if let Err(e) = self.good(&p, &f, now) {
                log!("{p}: {e}");
            }
            // If two computers changed it, the name has the content of the other one now.
            self.dirty(parent(&p));
        }
    }

    // ---- changes from the server ----

    /// Makes a folder here the same as on the server. `fill`: also if nobody opened it yet.
    fn compare(&self, dir: &str, fill: bool) -> std::result::Result<(), Fault> {
        let p = self.path(dir);
        let Some(me) = look(&p).map_err(disk)? else { return Ok(()) };
        if !me.is_dir() || (!me.full() && !fill) {
            return Ok(());
        }
        let age = {
            let g = self.gate.lock().unwrap();
            if !g.moving.is_empty() {
                return Err(Fault::Stale);
            }
            g.age
        };
        // A step is only right while no name changed since the start.
        let gate = || {
            let g = self.gate.lock().unwrap();
            if g.age == age { Ok(g) } else { Err(Fault::Stale) }
        };
        // While changes wait, the list is the one of this computer. It does not have the news of the
        // others. A file must not go away or get an older version because of it.
        let sure = || self.vfs.local().is_none_or(|l| l.pending() == 0);
        let before = sure();
        let list = match self.vfs.list(dir) {
            Ok(l) => l,
            Err(Fault::NotFound | Fault::NotADirectory) if before && sure() => return Ok(()),
            Err(Fault::NotFound | Fault::NotADirectory) => {
                self.work().unsure.insert(dir.into());
                return Ok(());
            }
            Err(e) => return Err(e),
        };
        if !before || !sure() {
            self.work().unsure.insert(dir.into());
            if !fill {
                return Ok(());
            }
        }
        let mut here: HashMap<String, Here> = find(&p.join("*")).map_err(disk)?.into_iter().map(|h| (name_key(&from_windows(&h.name)), h)).collect();
        let (mut new, mut busy) = (vec![], false);
        for e in list.iter() {
            let rel = join(dir, &e.name);
            let Some(h) = here.remove(&name_key(&e.name)) else {
                new.push(e);
                continue;
            };
            let at = p.join(&h.name);
            if h.strange() {
                continue;
            }
            if h.is_dir() != (e.attr.kind == Kind::Dir) {
                let _g = gate()?;
                if self.remove(&rel, &at, &h) {
                    new.push(e);
                }
                continue;
            }
            if !h.even() {
                self.up_soon(&rel);
                continue;
            }
            let name = to_windows(&e.name);
            if h.name != name {
                let _g = gate()?;
                let _ = std::fs::rename(&at, p.join(&name));
            }
            if h.is_dir() || self.seen.lock().unwrap().get(&rel) == Some(&e.attr.version) {
                continue;
            }
            let _g = gate()?;
            match self.renew(&rel, &p.join(&name), &h, &e.attr) {
                Ok(()) => drop(self.seen.lock().unwrap().insert(rel, e.attr.version)),
                Err(x) => {
                    // A program has it open. It gets the new content after that.
                    log!("{rel} has new content, and it is in use: {x}");
                    busy = true;
                }
            }
        }
        if !new.is_empty() {
            let _g = gate()?;
            let all = New::all(self, dir, new.iter().copied());
            let mut made = HashSet::new();
            for part in all.info().chunks_mut(500) {
                let w = wide(&p);
                // SAFETY: `w` and `all` live long enough.
                if let Err(e) = unsafe { CfCreatePlaceholders(PCWSTR(w.as_ptr()), part, CF_CREATE_FLAG_NONE, None) }
                    && code(&e) != ERROR_ALREADY_EXISTS.0
                {
                    log!("new files in {dir}: {e}");
                }
                // SAFETY: the names are in `all`.
                made.extend(part.iter().filter(|i| i.Result.is_ok() && i.CreateUsn != 0).map(|i| unsafe { i.RelativeFileName.to_string() }.unwrap_or_default()));
            }
            // One that was there already has its own mark.
            self.saw(dir, new.iter().copied().filter(|e| made.contains(&to_windows(&e.name))));
            if me.attrs & PINNED != 0 {
                let mut w = self.work();
                w.pins.extend(new.iter().map(|e| join(dir, &e.name)));
            }
        }
        for h in here.into_values() {
            let rel = join(dir, &from_windows(&h.name));
            if h.even() {
                let _g = gate()?;
                self.remove(&rel, &p.join(&h.name), &h);
            } else {
                self.up_soon(&rel);
            }
        }
        if !me.full() {
            // SAFETY: only the handle.
            open(&p, MARK, ALL).and_then(|f| unsafe { CfUpdatePlaceholder(f.0, None, None, 0, None, CF_UPDATE_FLAG_DISABLE_ON_DEMAND_POPULATION, None, None) }).map_err(disk)?;
        }
        if busy { Err(Fault::Stale) } else { Ok(()) }
    }

    fn up_soon(&self, rel: &str) {
        let mut w = self.work();
        if !w.sent.contains_key(rel) {
            w.files.entry(rel.into()).or_insert(Instant::now() + QUIET);
        }
    }

    fn renew(&self, rel: &str, at: &Path, h: &Here, a: &Attr) -> std::result::Result<(), Fail> {
        let old = open(at, MARK, ALL)?.mark();
        let new = Mark::new(a, rel, false);
        if let Some(m) = &old
            && self.newest(m.version) == a.version
            && m.size == a.size
        {
            return if *m == new { Ok(()) } else { open(at, MARK, ALL)?.stamp(&new).map(drop) };
        }
        let f = open_alone(at, h)?;
        let pinned = h.attrs & PINNED != 0;
        if pinned {
            // Windows does not take the bytes away from such a file.
            f.pin(CF_PIN_STATE_UNSPECIFIED, false)?;
        }
        let (b, m) = (new.bytes(), meta(a, self.vfs.remote().can_write()));
        // SAFETY: `b` and `m` live long enough.
        let r = unsafe { CfUpdatePlaceholder(f.0, Some(&m), Some(b.as_ptr() as *const c_void), b.len() as u32, None, CF_UPDATE_FLAG_VERIFY_IN_SYNC | CF_UPDATE_FLAG_MARK_IN_SYNC | CF_UPDATE_FLAG_DEHYDRATE, None, None) };
        if pinned {
            let _ = f.pin(CF_PIN_STATE_PINNED, false);
            self.work().pins.insert(rel.into());
        }
        r
    }

    /// Removes what the server does not have any more. Changes from here stay. True if it is gone.
    fn remove(&self, rel: &str, at: &Path, h: &Here) -> bool {
        if !h.even() {
            self.up_soon(rel);
            return false;
        }
        if h.is_dir() {
            for c in find(&at.join("*")).unwrap_or_default() {
                self.remove(&join(rel, &from_windows(&c.name)), &at.join(&c.name), &c);
            }
            return std::fs::remove_dir(at).is_ok();
        }
        self.seen.lock().unwrap().remove(rel);
        match erase(at, h) {
            Ok(()) => true,
            Err(e) => {
                log!("{rel} is not on the server any more, and it is in use: {e}");
                self.work().later.insert(parent(rel).into(), Instant::now() + Duration::from_secs(5));
                false
            }
        }
    }

    /// All folders that have their list here.
    fn walk(&self, start: &str, f: &mut dyn FnMut(&str, &[Here])) {
        let mut todo = vec![start.to_string()];
        while let Some(d) = todo.pop() {
            if self.stopped() || !matches!(look(&self.path(&d)), Ok(Some(h)) if h.is_dir() && h.full()) {
                continue;
            }
            let l = find(&self.path(&d).join("*")).unwrap_or_default();
            todo.extend(l.iter().filter(|h| h.is_dir() && !h.strange()).map(|h| join(&d, &from_windows(&h.name))));
            f(&d, &l);
        }
    }

    /// What happened while farfold did not run.
    fn catch_up(&self) {
        let l = self.vfs.local();
        let mut arrived = vec![];
        self.walk("", &mut |d, list| {
            // The list from before. It has the versions that the files here come from.
            let known = l.and_then(|l| l.list(d).ok());
            for h in list {
                let name = from_windows(&h.name);
                let rel = join(d, &name);
                let old = known.as_ref().and_then(|k| k.iter().find(|e| name_key(&e.name) == name_key(&name)));
                // The mark knows the place that it had. A move also takes the green check away.
                if h.ours() && open(&self.path(&rel), MARK, ALL).ok().and_then(|f| f.mark()).is_some_and(|m| !m.path.is_empty() && m.path != rel) {
                    arrived.push(rel);
                } else if !h.even() {
                    if let Some(e) = old.filter(|e| e.attr.kind == Kind::File) {
                        self.seen.lock().unwrap().entry(rel.clone()).or_insert(e.attr.version);
                    }
                    self.soon(&rel, Duration::ZERO);
                }
            }
        });
        // First the folders at the top.
        arrived.sort();
        for to in arrived {
            let p = self.path(&to);
            let (Ok(Some(h)), Some(m)) = (look(&p), open(&p, MARK, ALL).ok().and_then(|f| f.mark())) else { continue };
            // Its folder moved, and it came with it.
            if self.vfs.stat(&to).is_ok() {
                self.work().stamp.insert(to.clone(), false);
                if !h.even() && !h.is_dir() {
                    self.soon(&to, Duration::ZERO);
                }
                continue;
            }
            let there = self.vfs.stat(&m.path).is_ok_and(|a| (a.kind == Kind::Dir) == h.is_dir() && (h.is_dir() || self.newest(m.version) == a.version));
            if there && matches!(look(&self.path(&m.path)), Ok(None)) {
                match self.vfs.rename(&m.path, &to, false) {
                    Ok(()) => {
                        log!("{} got the name {to} while farfold did not run", m.path);
                        let same = h.is_dir() || (m.size, m.time) == (h.size, h.time) && !m.waits;
                        self.work().stamp.insert(to.clone(), same);
                        if !same {
                            self.soon(&to, Duration::ZERO);
                        }
                    }
                    Err(e) => self.tell(format!("{} has the name {to} only on this computer: {e}", m.path)),
                }
            } else if h.is_dir() {
                // The server lost it. Its files that are here can come back.
                let _ = self.vfs.make_dir(&to);
            } else if h.full() {
                // The server does not know where it comes from, but its bytes are here.
                // SAFETY: only the handle.
                let _ = open(&p, MARK, ALL).and_then(|f| unsafe { CfSetInSyncState(f.0, CF_IN_SYNC_STATE_NOT_IN_SYNC, CF_SET_IN_SYNC_FLAG_NONE, None) });
                self.soon(&to, Duration::ZERO);
            }
        }
    }

    /// The new path in the marks of a file or of a folder with everything in it.
    fn restamp(&self, rel: &str, even: bool) {
        let one = |rel: &str, h: &Here| {
            if h.ours()
                && let Ok(f) = open(&self.path(rel), MARK, ALL)
                && let Some(m) = f.mark()
                && m.path != rel
            {
                let _ = f.stamp(&Mark { path: if rel.len() < 3000 { rel.into() } else { String::new() }, ..m });
            }
        };
        if let Ok(Some(h)) = look(&self.path(rel)) {
            one(rel, &h);
            if even
                && !h.even()
                && let Ok(f) = open(&self.path(rel), MARK, ALL)
                && let Some(m) = f.mark()
            {
                let r = if h.is_dir() { f.stamp(&m).and_then(|u| f.even(u)).map_err(disk) } else { self.good(rel, &f, self.newest(m.version)) };
                if let Err(e) = r {
                    log!("{rel}: {e}");
                }
            }
            if h.is_dir() {
                self.walk(rel, &mut |d, l| l.iter().for_each(|h| one(&join(d, &from_windows(&h.name)), h)));
            }
        }
    }

    /// Gets all bytes of a file, or of a folder.
    fn pin(&self, rel: &str) -> std::result::Result<(), Fault> {
        let p = self.path(rel);
        let Some(mut h) = look(&p).map_err(disk)? else {
            // Nobody opened its folder yet.
            if self.vfs.stat(rel).is_err() {
                return Ok(());
            }
            for (i, _) in rel.match_indices('/') {
                self.compare(&rel[..i], true)?;
            }
            self.compare("", true)?;
            self.compare(parent(rel), true)?;
            if look(&p).map_err(disk)?.is_some() {
                self.work().pins.insert(rel.into());
            }
            return Ok(());
        };
        let kept = self.work().keep.iter().any(|k| crate::sync::inside(rel, k));
        if h.attrs & PINNED == 0 {
            if !kept || !h.ours() && !rel.is_empty() {
                return Ok(());
            }
            open(&p, MARK, ALL).and_then(|f| f.pin(CF_PIN_STATE_PINNED, false)).map_err(disk)?;
            h.attrs |= PINNED;
        }
        if h.is_dir() {
            self.compare(rel, true)?;
            let l = find(&p.join("*")).map_err(disk)?;
            for c in l.iter().filter(|c| c.ours()) {
                if c.attrs & PINNED == 0 {
                    let _ = open(&p.join(&c.name), MARK, ALL).and_then(|f| f.pin(CF_PIN_STATE_PINNED, false));
                }
            }
            self.work().pins.extend(l.iter().filter(|c| c.ours() && (c.is_dir() || !c.full())).map(|c| join(rel, &from_windows(&c.name))));
            return Ok(());
        }
        if !h.full() {
            let f = open(&p, MARK, ALL).map_err(disk)?;
            // SAFETY: only the handle.
            unsafe { CfHydratePlaceholder(f.0, 0, -1, CF_HYDRATE_FLAG_NONE, None) }.map_err(|e| Fault::Offline(e.to_string()))?;
        }
        Ok(())
    }

    /// Too many bytes are here: the files that nobody used for the longest time give theirs back.
    fn make_room(&self) {
        let most = self.most.load(Ordering::Relaxed);
        let (mut all, mut sum) = (vec![], 0);
        self.walk("", &mut |d, l| {
            for h in l.iter().filter(|h| !h.is_dir() && h.ours()) {
                let size = on_disk(&self.path(d).join(&h.name));
                sum += size;
                if h.even() && h.attrs & PINNED == 0 && size > 0 {
                    let rel = join(d, &from_windows(&h.name));
                    let used = self.used.lock().unwrap().get(&rel).copied().unwrap_or(((h.time - EPOCH) / 10_000_000).max(0) as u64);
                    all.push((used, size, rel, h.clone()));
                }
            }
        });
        if sum <= most {
            return;
        }
        all.sort_by_key(|a| a.0);
        for (_, size, rel, h) in all {
            if sum <= most / 10 * 9 || self.stopped() {
                break;
            }
            if free(&self.path(&rel), &h).is_ok() {
                sum -= size;
            }
        }
    }

    // ---- the threads ----

    fn upper(self: &Arc<Self>) {
        while !self.stopped() {
            let due: Vec<String> = {
                let w = self.work();
                let now = Instant::now();
                w.files.iter().filter(|(_, t)| **t <= now).map(|f| f.0.clone()).collect()
            };
            if due.is_empty() {
                std::thread::sleep(Duration::from_millis(100));
            }
            // First the folders, in order. Then the files in them, many at a time.
            let (first, files): (Vec<_>, Vec<_>) = due.into_iter().partition(|rel| !matches!(look(&self.path(rel)), Ok(Some(h)) if !h.is_dir()));
            for rel in &first {
                self.up_one(rel);
            }
            let next = AtomicUsize::new(0);
            std::thread::scope(|t| {
                for _ in 0..HANDS.min(files.len()) {
                    t.spawn(|| {
                        while let Some(rel) = files.get(next.fetch_add(1, Ordering::Relaxed)) {
                            self.up_one(rel);
                        }
                    });
                }
            });
        }
    }

    fn up_one(&self, rel: &str) {
        if self.stopped() {
            return;
        }
        self.work().files.remove(rel);
        let wait = match self.up(rel) {
            Ok(()) => return,
            Err(Fault::Stale) => 2,
            // The person cannot change it here. A new change tries again.
            Err(e @ (Fault::ReadOnly | Fault::AccessDenied | Fault::BadRequest | Fault::NameTooLong | Fault::Exists | Fault::IsADirectory)) => {
                return self.tell(format!("{rel} is only on this computer: {e}"));
            }
            Err(Fault::Offline(_)) => 5,
            Err(e) => {
                self.tell(format!("{rel} is only on this computer until now: {e}"));
                10
            }
        };
        self.work().files.entry(rel.into()).or_insert(Instant::now() + Duration::from_secs(wait));
    }

    fn downer(self: &Arc<Self>, news: Receiver<(bool, Vec<String>)>) {
        self.catch_up();
        self.work().all = true;
        let mut room = Instant::now();
        while !self.stopped() {
            for (all, paths) in news.try_iter() {
                let mut w = self.work();
                w.all |= all;
                for p in paths {
                    let whole = p.ends_with('/');
                    let p = p.trim_end_matches('/');
                    if whole {
                        w.dirty.insert(format!("{p}/"));
                    }
                    w.dirty.insert(parent(p).into());
                }
            }
            self.arrived();
            {
                let mut g = self.gate.lock().unwrap();
                let old = g.moving.len();
                // The program got an error from Windows after we said yes.
                g.moving.retain(|_, m| m.start.elapsed() < Duration::from_secs(10));
                if g.moving.len() != old {
                    g.age += 1;
                    self.work().all = true;
                }
            }
            let stamp = std::mem::take(&mut self.work().stamp);
            for (d, even) in stamp {
                self.restamp(&d, even);
            }
            let dirty = {
                let sure = self.vfs.local().is_none_or(|l| l.pending() == 0);
                let mut w = self.work();
                if sure && !w.unsure.is_empty() {
                    // The answers from the time before are too old.
                    self.vfs.forget_all();
                    let all = std::mem::take(&mut w.unsure);
                    w.dirty.extend(all);
                }
                let now = Instant::now();
                let again: Vec<_> = w.later.iter().filter(|l| *l.1 <= now).map(|l| l.0.clone()).collect();
                for d in again {
                    w.later.remove(&d);
                    w.dirty.insert(d);
                }
                if w.dirty.is_empty() && !w.all {
                    drop(self.wake.wait_timeout(w, Duration::from_millis(200)).unwrap());
                    None
                } else {
                    Some((std::mem::take(&mut w.all), std::mem::take(&mut w.dirty)))
                }
            };
            if let Some((all, mut dirty)) = dirty {
                let whole: Vec<String> = if all { vec![String::new()] } else { dirty.iter().filter_map(|d| d.strip_suffix('/')).map(String::from).collect() };
                dirty.retain(|d| !d.ends_with('/'));
                for d in whole {
                    self.walk(&d, &mut |d, _| {
                        dirty.insert(d.into());
                    });
                }
                for d in dirty {
                    if self.stopped() {
                        return;
                    }
                    let r = self.compare(&d, false);
                    if let Err(e) = r {
                        let s = if e == Fault::Stale { 1 } else { 10 };
                        self.work().later.insert(d, Instant::now() + Duration::from_secs(s));
                    }
                }
            }
            if room.elapsed() > Duration::from_secs(60) {
                room = Instant::now();
                self.make_room();
            }
        }
    }

    fn pinner(self: &Arc<Self>) {
        while !self.stopped() {
            let Some(p) = self.work().pins.pop_first() else {
                std::thread::sleep(Duration::from_millis(200));
                continue;
            };
            if let Err(e) = self.pin(&p) {
                log!("{p} is not here yet: {e}");
                self.work().pins.insert(p);
                for _ in 0..20 {
                    if !self.stopped() {
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
            }
        }
    }

    fn watcher(self: &Arc<Self>, dir: Open) {
        // SAFETY: the buffer and `o` live until the read ends: we wait for that also at the stop.
        unsafe {
            let Ok(event) = CreateEventW(None, true, false, None) else { return };
            let event = Open(event, false);
            let mut b = vec![0u32; 64 * 1024];
            while !self.stopped() {
                let mut o = OVERLAPPED { hEvent: event.0, ..Default::default() };
                let what = FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_DIR_NAME | FILE_NOTIFY_CHANGE_ATTRIBUTES | FILE_NOTIFY_CHANGE_SIZE | FILE_NOTIFY_CHANGE_LAST_WRITE;
                if let Err(e) = ReadDirectoryChangesW(dir.0, b.as_mut_ptr() as *mut c_void, (b.len() * 4) as u32, true, what, None, Some(&mut o), None) {
                    log!("cannot watch {}: {e}", self.at.display());
                    std::thread::sleep(Duration::from_secs(1));
                    self.work().all = true;
                    continue;
                }
                while WaitForSingleObject(event.0, 300) == WAIT_TIMEOUT {
                    if self.stopped() {
                        let _ = CancelIoEx(dir.0, Some(&o));
                        let mut n = 0;
                        let _ = GetOverlappedResult(dir.0, &o, &mut n, true);
                        return;
                    }
                }
                let mut n = 0;
                if GetOverlappedResult(dir.0, &o, &mut n, true).is_err() || n == 0 {
                    // Too many changes at once. Look at everything.
                    self.catch_up();
                    self.work().all = true;
                    continue;
                }
                let mut at = b.as_ptr() as *const u8;
                let mut w = self.work();
                loop {
                    let i = at as *const FILE_NOTIFY_INFORMATION;
                    let name = std::slice::from_raw_parts((&raw const (*i).FileName) as *const u16, (*i).FileNameLength as usize / 2);
                    w.files.insert(from_windows(&String::from_utf16_lossy(name)), Instant::now() + QUIET);
                    match (*i).NextEntryOffset {
                        0 => break,
                        n => at = at.add(n as usize),
                    }
                }
            }
        }
    }
}

fn erase(at: &Path, h: &Here) -> std::io::Result<()> {
    if h.attrs & FILE_ATTRIBUTE_READONLY.0 != 0 {
        let w = wide(at);
        // SAFETY: `w` ends with 0.
        let _ = unsafe { SetFileAttributesW(PCWSTR(w.as_ptr()), FILE_ATTRIBUTE_NORMAL) };
    }
    std::fs::remove_file(at)
}

/// New files for Windows, with the memory that belongs to them.
struct New(Vec<(Vec<u16>, Vec<u8>, CF_FS_METADATA)>);

impl New {
    fn all<'a>(r: &Root, dir: &str, l: impl Iterator<Item = &'a Entry>) -> Self {
        let write = r.vfs.remote().can_write();
        // Windows cannot show a longer name.
        let ok = |e: &&Entry| to_windows(&e.name).encode_utf16().count() <= 255;
        New(l.filter(ok).map(|e| (wide_name(&to_windows(&e.name)), Mark::new(&e.attr, &join(dir, &e.name), false).bytes(), meta(&e.attr, write))).collect())
    }
    fn info(&self) -> Vec<CF_PLACEHOLDER_CREATE_INFO> {
        let one = |(n, m, f): &(Vec<u16>, Vec<u8>, CF_FS_METADATA)| CF_PLACEHOLDER_CREATE_INFO {
            RelativeFileName: PCWSTR(n.as_ptr()),
            FsMetadata: *f,
            FileIdentity: m.as_ptr() as *const c_void,
            FileIdentityLength: m.len() as u32,
            Flags: CF_PLACEHOLDER_CREATE_FLAG_MARK_IN_SYNC,
            Result: HRESULT(0),
            CreateUsn: 0,
        };
        self.0.iter().map(one).collect()
    }
}

// ---- open and close ----

struct Cloud {
    root: Arc<Root>,
    key: CF_CONNECTION_KEY,
    threads: Vec<JoinHandle<()>>,
}

impl Drop for Cloud {
    fn drop(&mut self) {
        self.root.stop.store(true, Ordering::Relaxed);
        // SAFETY: it is connected. The files stay, and those without bytes say that we do not run.
        if let Err(e) = unsafe { CfDisconnectSyncRoot(self.key) } {
            log!("{}: {e}", self.root.at.display());
        }
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

enum How {
    Cloud(Cloud),
    #[cfg(feature = "winfsp")]
    Letter(crate::mount_windows::Mounted),
}

/// An open drive. It closes when this is dropped.
pub struct Mounted(How);

impl Mounted {
    pub fn alive(&self) -> bool {
        match &self.0 {
            How::Cloud(c) => c.threads.iter().all(|t| !t.is_finished()),
            #[cfg(feature = "winfsp")]
            How::Letter(m) => m.alive(),
        }
    }

    /// The folders that must always be here, and the space for all other files. False: this drive
    /// leaves that to the others.
    pub fn set(&self, keep: &[String], most: u64) -> bool {
        #[allow(irrefutable_let_patterns)]
        let How::Cloud(c) = &self.0 else { return false };
        c.root.most.store(most, Ordering::Relaxed);
        let mut w = c.root.work();
        if w.keep != keep {
            let old = std::mem::replace(&mut w.keep, keep.to_vec());
            w.pins.extend(keep.iter().cloned());
            drop(w);
            for o in old.iter().filter(|o| !keep.contains(o)) {
                let _ = open(&c.root.path(o), MARK, ALL).and_then(|f| f.pin(CF_PIN_STATE_UNSPECIFIED, true));
            }
        }
        true
    }
}

/// A folder that has cloud files already keeps them. A new one is a WinFsp drive, if this farfold can
/// do it and the computer has WinFsp: it reads only the parts that a program needs.
fn is_drive(at: &Path) -> bool {
    is_letter(at) || cfg!(feature = "winfsp") && owner(at).is_none() && ["ProgramFiles(x86)", "ProgramFiles"].iter().filter_map(std::env::var_os).any(|p| Path::new(&p).join("WinFsp\\bin").is_dir())
}

pub fn is_letter(at: &Path) -> bool {
    at.as_os_str().len() == 2
}

/// A path without the limit of 260 letters.
fn long(at: &Path) -> PathBuf {
    if at.to_string_lossy().starts_with("\\\\") { at.into() } else { PathBuf::from(format!("\\\\?\\{}", at.display())) }
}

/// The folder belongs to a drive of farfold: its name.
fn owner(at: &Path) -> Option<String> {
    let w = wide(&long(at));
    let mut b = vec![0u64; 1024];
    // SAFETY: the size is right.
    unsafe { CfGetSyncRootInfoByPath(PCWSTR(w.as_ptr()), CF_SYNC_ROOT_INFO_STANDARD, b.as_mut_ptr() as *mut c_void, (b.len() * 8) as u32, None) }.ok()?;
    let i = b.as_ptr() as *const CF_SYNC_ROOT_STANDARD_INFO;
    // SAFETY: Windows filled it.
    unsafe {
        let name = &(*i).ProviderName;
        let name = String::from_utf16_lossy(&name[..name.iter().position(|c| *c == 0).unwrap_or(name.len())]);
        let id = std::slice::from_raw_parts((i as *const u8).add(offset_of!(CF_SYNC_ROOT_STANDARD_INFO, SyncRootIdentity)), (*i).SyncRootIdentityLength as usize);
        (name == PROVIDER).then(|| String::from_utf8_lossy(id).into_owned())
    }
}

/// Takes away everything that the server has too. Gives what stays.
fn empty(at: &Path) -> usize {
    let mut left = 0;
    for h in find(&at.join("*")).unwrap_or_default() {
        let p = at.join(&h.name);
        let gone = h.even() && if h.is_dir() { empty(&p) == 0 && std::fs::remove_dir(&p).is_ok() } else { erase(&p, &h).is_ok() };
        left += !gone as usize;
    }
    left
}

/// The link of the older farfold.
fn old_link(name: &str, at: &Path) -> bool {
    std::fs::read_link(at).is_ok_and(|t| t.to_string_lossy().to_lowercase().trim_start_matches("\\\\?\\unc").trim_start_matches('\\') == format!("farfold\\{}", name.to_lowercase()))
}

/// Explorer shows the clouds and the green checks only for the folders in this list. Only the
/// service can write it. The person must be known: the folder is for one person.
fn explorer(name: &str) -> Option<(String, String)> {
    let sid = std::fs::read_to_string(crate::state::windows_service_dir().join("user.txt")).ok()?;
    let sid = sid.trim().to_string();
    let key = format!("HKLM\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Explorer\\SyncRootManager\\{PROVIDER}!{sid}!{name}");
    (!sid.is_empty()).then_some((key, sid))
}

fn show(name: &str, at: &Path) {
    let Some((key, sid)) = explorer(name) else { return };
    let set = |key: &str, value: &str, kind: &str, data: &str| {
        let r = std::process::Command::new("reg").args(["add", key, "/v", value, "/t", kind, "/d", data, "/f"]).output();
        r.is_ok_and(|o| o.status.success())
    };
    let ok = set(&key, "DisplayNameResource", "REG_EXPAND_SZ", name)
        && set(&key, "IconResource", "REG_EXPAND_SZ", "%SystemRoot%\\System32\\imageres.dll,-1043")
        // The same as Nextcloud: with the menu for "always keep" and "free up space".
        && set(&key, "Flags", "REG_DWORD", "34")
        && set(&format!("{key}\\UserSyncRoots"), &sid, "REG_SZ", &at.to_string_lossy());
    if !ok {
        log!("Explorer does not show the state of the files in {}", at.display());
    }
}

fn hide(name: &str) {
    if let Some((key, _)) = explorer(name) {
        let _ = std::process::Command::new("reg").args(["delete", &key, "/f"]).output();
    }
}

pub fn mount(vfs: Arc<Vfs>, name: &str, at: &Path, own: bool) -> Result<Mounted> {
    if is_drive(at) {
        #[cfg(feature = "winfsp")]
        return crate::mount_windows::mount(vfs, name, at, own).map(|m| Mounted(How::Letter(m)));
        #[cfg(not(feature = "winfsp"))]
        bail!("this farfold cannot open {}: it only knows folders. Use a folder, for example with `farfold use {name} --at C:\\farfold\\{name}`", at.display());
    }
    let _ = own;
    let l = vfs.local().context("the folder for the changes on this computer does not work")?;
    if old_link(name, at) {
        std::fs::remove_dir(at)?;
    }
    std::fs::create_dir_all(at).with_context(|| format!("cannot make {}", at.display()))?;
    match owner(at) {
        Some(n) if n == name => {}
        o => {
            if (o.is_some() && empty(&long(at)) > 0) || std::fs::read_dir(at)?.next().is_some() {
                bail!("{} is not empty", at.display());
            }
        }
    }
    // Without this, Windows can hide from us which files have their bytes here.
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn RtlSetProcessPlaceholderCompatibilityMode(mode: i8) -> i8;
    }
    // SAFETY: 2 is PHCM_EXPOSE_PLACEHOLDERS.
    unsafe { RtlSetProcessPlaceholderCompatibilityMode(2) };
    l.shelf.be_thin();
    let w = wide(&long(at));
    let (provider, version) = (wide_name(PROVIDER), wide_name(env!("CARGO_PKG_VERSION")));
    let reg = CF_SYNC_REGISTRATION {
        StructSize: size_of::<CF_SYNC_REGISTRATION>() as u32,
        ProviderName: PCWSTR(provider.as_ptr()),
        ProviderVersion: PCWSTR(version.as_ptr()),
        SyncRootIdentity: name.as_ptr() as *const c_void,
        SyncRootIdentityLength: name.len() as u32,
        ProviderId: ID,
        ..Default::default()
    };
    let policy = CF_SYNC_POLICIES {
        StructSize: size_of::<CF_SYNC_POLICIES>() as u32,
        Hydration: CF_HYDRATION_POLICY { Primary: CF_HYDRATION_POLICY_PROGRESSIVE, Modifier: CF_HYDRATION_POLICY_MODIFIER_AUTO_DEHYDRATION_ALLOWED },
        Population: CF_POPULATION_POLICY { Primary: CF_POPULATION_POLICY_FULL, Modifier: CF_POPULATION_POLICY_MODIFIER_NONE },
        InSync: CF_INSYNC_POLICY_TRACK_FILE_LAST_WRITE_TIME,
        ..Default::default()
    };
    let fail = |what: &str, e: Fail| anyhow!("{}: {what}: {e}", at.display());
    // We fill the top folder ourselves. If not, Windows forgets its list at each start, and we
    // would do nothing until somebody opens it.
    // SAFETY: all of it lives until the call ends.
    unsafe { CfRegisterSyncRoot(PCWSTR(w.as_ptr()), &reg, &policy, CF_REGISTER_FLAG_UPDATE | CF_REGISTER_FLAG_MARK_IN_SYNC_ON_ROOT | CF_REGISTER_FLAG_DISABLE_ON_DEMAND_POPULATION_ON_ROOT) }.map_err(|e| fail("Windows does not take this folder. It must be on an NTFS disk", e))?;
    let dir = {
        // SAFETY: `w` ends with 0.
        let h = unsafe { CreateFileW(PCWSTR(w.as_ptr()), FILE_LIST_DIRECTORY.0, ALL, None, OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED, None) };
        Open(h.map_err(|e| fail("cannot watch it", e))?, false)
    };
    let mut b = vec![0u16; 40_000];
    // SAFETY: the size is right.
    let n = unsafe { GetFinalPathNameByHandleW(dir.0, &mut b, GETFINALPATHNAMEBYHANDLE_FLAGS(FILE_NAME_NORMALIZED.0 | VOLUME_NAME_NONE.0)) } as usize;
    if n == 0 || n >= b.len() {
        bail!("{}: Windows does not give its path", at.display());
    }
    let news = vfs.hear();
    let root = Arc::new(Root {
        vfs,
        at: long(at),
        base: std::ffi::OsString::from_wide(&b[..n]).to_string_lossy().into_owned(),
        stop: AtomicBool::new(false),
        gate: Default::default(),
        work: Default::default(),
        wake: Condvar::new(),
        seen: Default::default(),
        used: Default::default(),
        most: AtomicU64::new(u64::MAX),
    });
    let on = |t, f: unsafe extern "system" fn(*const CF_CALLBACK_INFO, *const CF_CALLBACK_PARAMETERS)| CF_CALLBACK_REGISTRATION { Type: t, Callback: Some(f) };
    let table = [
        on(CF_CALLBACK_TYPE_FETCH_PLACEHOLDERS, on_list),
        on(CF_CALLBACK_TYPE_FETCH_DATA, on_data),
        on(CF_CALLBACK_TYPE_NOTIFY_DELETE, on_delete),
        on(CF_CALLBACK_TYPE_NOTIFY_RENAME, on_rename),
        on(CF_CALLBACK_TYPE_NOTIFY_RENAME_COMPLETION, on_renamed),
        on(CF_CALLBACK_TYPE_NOTIFY_FILE_CLOSE_COMPLETION, on_close),
        CF_CALLBACK_REGISTRATION { Type: CF_CALLBACK_TYPE_NONE, Callback: None },
    ];
    // A late callback can still use it after the end. So these few bytes stay for ever.
    let context = Box::into_raw(Box::new(Arc::downgrade(&root)));
    // SAFETY: the table lives until the call ends, and the context for ever.
    let key = unsafe { CfConnectSyncRoot(PCWSTR(w.as_ptr()), table.as_ptr(), Some(context as *const c_void), CF_CONNECT_FLAG_REQUIRE_PROCESS_INFO | CF_CONNECT_FLAG_REQUIRE_FULL_FILE_PATH) }.map_err(|e| fail("Windows does not connect it", e))?;
    show(name, at);
    let (a, b, c, d) = (root.clone(), root.clone(), root.clone(), root.clone());
    let threads = vec![
        std::thread::spawn(move || a.watcher(dir)),
        std::thread::spawn(move || b.upper()),
        std::thread::spawn(move || c.downer(news)),
        std::thread::spawn(move || d.pinner()),
    ];
    Ok(Mounted(How::Cloud(Cloud { root, key, threads })))
}

/// The drive has a password, and it is closed now. Its files must not stay readable here.
pub fn protect(at: &Path) {
    if !is_letter(at) && owner(at).is_some() {
        let n = empty(&long(at));
        if n > 0 {
            log!("{n} files or folders in {} are not on the server yet. They stay", at.display());
        }
    }
}

/// After the share is gone for good. Files that the server does not have stay as normal files.
pub fn forget(name: &str, at: &Path, own: bool) {
    if is_drive(at) {
        #[cfg(feature = "winfsp")]
        crate::mount_windows::forget(name, at, own);
        return;
    }
    let _ = own;
    if old_link(name, at) {
        let _ = std::fs::remove_dir(at);
        return;
    }
    if owner(at).is_none_or(|n| n != name) {
        return;
    }
    let left = empty(&long(at));
    let w = wide(&long(at));
    // SAFETY: `w` ends with 0.
    if let Err(e) = unsafe { CfUnregisterSyncRoot(PCWSTR(w.as_ptr())) } {
        log!("{}: {e}", at.display());
    }
    hide(name);
    if left > 0 {
        log!("{} has {left} files or folders that are not on the server. They stay", at.display());
    } else if let Err(e) = std::fs::remove_dir(at) {
        log!("cannot remove {}: {e}", at.display());
    }
}
