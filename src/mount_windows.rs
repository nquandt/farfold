//! The share as a WinFsp file system.
use crate::names::{from_windows, to_windows};
use crate::proto::{Attr, Fault, Kind};
use crate::edit::{Edit, Spot};
use crate::vfs::{BLOCK, Handle, Vfs, join};
use anyhow::{Result, anyhow};
use std::ffi::{OsStr, c_void};
use std::path::Path;
use std::sync::{Arc, Mutex};
use winfsp::filesystem::*;
use winfsp::host::{FileSystemHost, VolumeParams};
use winfsp::{FspError, U16CStr};

const READONLY: u32 = 0x1;
const DIRECTORY: u32 = 0x10;
const ARCHIVE: u32 = 0x20;
const WRITE_OR_APPEND: u32 = 0x2 | 0x4;
const CLEANUP_DELETE: u32 = 0x1;
const NOT_CONTENT_INDEXED: u32 = 0x2000;
/// OFFLINE and RECALL_ON_DATA_ACCESS. Virus scans of whole folders, the search and many other tools
/// then leave the file alone. A virus scanner still looks at a file that a program opens.
const NOT_HERE: u32 = 0x1000 | 0x40_0000;
const FILE_DIRECTORY_FILE: u32 = 0x1;

/// The year 1970 in the time of Windows.
const EPOCH: i64 = 116_444_736_000_000_000;

struct Drive {
    vfs: Arc<Vfs>,
    name: String,
    /// Who owns the files, as Windows writes it. Empty: nobody.
    owner: Vec<u8>,
}

struct Open {
    spot: Arc<Spot>,
    /// None for a folder.
    file: Option<Handle>,
    /// There if the program can write.
    edit: Mutex<Option<Arc<Edit>>>,
    attr: Attr,
    entries: DirBuffer,
    /// True when `entries` has the list.
    listed: std::sync::Mutex<bool>,
}

fn status(code: u32) -> FspError {
    FspError::NTSTATUS(code as i32)
}

fn error(f: Fault) -> FspError {
    status(match f {
        Fault::NotFound => 0xC0000034,      // OBJECT_NAME_NOT_FOUND
        Fault::NotADirectory => 0xC000003A, // OBJECT_PATH_NOT_FOUND
        Fault::IsADirectory => 0xC00000BA,  // FILE_IS_A_DIRECTORY
        Fault::AccessDenied | Fault::NoAccess | Fault::BadInvite | Fault::Locked | Fault::TooMuch | Fault::WrongPassword | Fault::Wait(_) => 0xC0000022,
        Fault::BadVersion => 0xC0000059, // REVISION_MISMATCH
        Fault::Busy => 0xC0000043,       // SHARING_VIOLATION
        Fault::Apart => 0xC00000D4,      // NOT_SAME_DEVICE
        Fault::Stale => 0xC0000128, // FILE_CLOSED
        Fault::BadRequest => 0xC0000033, // OBJECT_NAME_INVALID
        Fault::Exists => 0xC0000035,     // OBJECT_NAME_COLLISION
        Fault::NotEmpty => 0xC0000101,   // DIRECTORY_NOT_EMPTY
        Fault::ReadOnly => 0xC00000A2,   // MEDIA_WRITE_PROTECTED
        Fault::Full => 0xC000007F,       // DISK_FULL
        Fault::NameTooLong => 0xC0000106,
        Fault::Offline(e) => {
            log!("offline: {e}");
            0xC000020C // CONNECTION_DISCONNECTED
        }
        Fault::Lost => 0xC0000185, // IO_DEVICE_ERROR
        Fault::Io(e) => {
            log!("{e}");
            0xC0000185
        }
    })
}

fn attributes(a: &Attr, write: bool) -> u32 {
    // The search of Windows must not read the whole share.
    NOT_CONTENT_INDEXED | if a.kind == Kind::Dir { DIRECTORY } else if write { ARCHIVE } else { READONLY }
}

fn fill(info: &mut FileInfo, a: &Attr, write: bool) {
    // Windows counts 100 ns from the year 1601.
    let t = (a.mtime.div_euclid(100) + EPOCH).max(0) as u64;
    *info = FileInfo {
        file_attributes: attributes(a, write),
        allocation_size: a.size.div_ceil(4096) * 4096,
        file_size: a.size,
        creation_time: t,
        last_access_time: t,
        last_write_time: t,
        change_time: t,
        ..Default::default()
    };
}

/// Windows remembers the name in upper case, if it does not get the real one. Then a rename to
/// upper case looks like no change, and does nothing.
fn real_name(info: &mut OpenFileInfo, asked: &U16CStr, path: &str) {
    let real: Vec<u16> = path.split('/').flat_map(|p| "\\".encode_utf16().chain(to_windows(p).encode_utf16().collect::<Vec<_>>())).collect();
    // It must be the same name, and it must fit.
    let same = asked.to_string().is_ok_and(|a| String::from_utf16_lossy(&real).to_lowercase() == a.to_lowercase());
    if same && real.len() == asked.len() && real.len() * 2 + 2 < info.normalized_name_size() as usize {
        info.set_normalized_name(&real, None);
    }
}

impl Open {
    fn path(&self) -> Arc<str> {
        self.spot.lock().unwrap().clone()
    }
}

impl Drive {
    fn fill(&self, info: &mut FileInfo, a: &Attr) {
        fill(info, a, self.vfs.remote().can_write());
        info.file_attributes |= self.not_here(a);
    }

    /// Without it, one scan of a tool could bring the whole drive over the network.
    fn not_here(&self, a: &Attr) -> u32 {
        if a.kind == Kind::Dir || a.size == 0 {
            return 0;
        }
        if self.vfs.is_here(a) { 0 } else { NOT_HERE }
    }

    /// Writes who owns the files, if it fits. Gives the length.
    fn security(&self, to: Option<&mut [c_void]>) -> u64 {
        if let Some(to) = to.filter(|t| t.len() >= self.owner.len()) {
            // SAFETY: it is a buffer of this many bytes, and nothing else uses it now.
            unsafe { std::ptr::copy_nonoverlapping(self.owner.as_ptr(), to.as_mut_ptr().cast::<u8>(), self.owner.len()) };
        }
        self.owner.len() as u64
    }

    /// The path for a new name. The folder must exist.
    fn new_path(&self, name: &U16CStr) -> winfsp::Result<String> {
        let name = from_windows(&name.to_string().map_err(|_| error(Fault::BadRequest))?);
        let (dir, name) = name.rsplit_once('/').unwrap_or(("", &name));
        Ok(join(&self.vfs.find(dir).map_err(error)?.0, name))
    }

    fn opened(&self, path: &str, attr: Attr, edit: Option<Arc<Edit>>) -> winfsp::Result<Open> {
        let file = if attr.kind == Kind::File {
            // SAFETY: WinFsp calls this function for an open or a create, and then it knows the program.
            let who = unsafe { winfsp_sys::FspFileSystemOperationProcessIdF() };
            match self.vfs.open(path) {
                Ok(f) => Some(f.by(crate::guard::program(who))),
                Err(e) => {
                    if let Some(x) = edit {
                        let _ = self.vfs.close(&x);
                    }
                    return Err(error(e));
                }
            }
        } else {
            None
        };
        Ok(Open { spot: self.vfs.spot(path), file, edit: Mutex::new(edit), attr, entries: DirBuffer::new(), listed: Default::default() })
    }

    /// Windows also writes after the program closed the file, for a file in its memory.
    fn edit(&self, o: &Open) -> winfsp::Result<Arc<Edit>> {
        let mut e = o.edit.lock().unwrap();
        if e.is_none() {
            *e = Some(self.vfs.edit(&o.path()).map_err(error)?);
        }
        Ok(e.clone().unwrap())
    }

    fn end(&self, o: &Open) {
        if let Some(e) = o.edit.lock().unwrap().take() {
            // Windows has no way to tell the program. The note is in `farfold status`.
            let _ = self.vfs.close(&e);
        }
    }

    fn find(&self, name: &U16CStr) -> winfsp::Result<(String, Attr)> {
        let name = name.to_string().map_err(|_| error(Fault::NotFound))?;
        self.vfs.find(&from_windows(&name)).map_err(error)
    }
}

impl FileSystemContext for Drive {
    type FileContext = Open;

    fn get_security_by_name(
        &self,
        name: &U16CStr,
        to: Option<&mut [c_void]>,
        _: impl FnOnce(&U16CStr) -> Option<FileSecurity>,
    ) -> winfsp::Result<FileSecurity> {
        let (_, a) = self.find(name)?;
        // The share has no Windows permissions. The server decides who can write.
        Ok(FileSecurity { reparse: false, sz_security_descriptor: self.security(to), attributes: attributes(&a, self.vfs.remote().can_write()) | self.not_here(&a) })
    }

    fn open(&self, name: &U16CStr, options: u32, access: u32, info: &mut OpenFileInfo) -> winfsp::Result<Open> {
        let (path, attr) = self.find(name)?;
        let mut edit = None;
        if attr.kind == Kind::File {
            if options & FILE_DIRECTORY_FILE != 0 {
                return Err(status(0xC0000103)); // NOT_A_DIRECTORY
            }
            if access & WRITE_OR_APPEND != 0 {
                self.vfs.can_change(&path, &attr).map_err(error)?;
                edit = Some(self.vfs.edit(&path).map_err(error)?);
            }
        }
        self.fill(info.as_mut(), &attr);
        real_name(info, name, &path);
        self.opened(&path, attr, edit)
    }

    fn create(
        &self,
        name: &U16CStr,
        options: u32,
        _: u32,
        _: u32,
        _: Option<&[c_void]>,
        _: u64,
        _: Option<&[u8]>,
        _: bool,
        info: &mut OpenFileInfo,
    ) -> winfsp::Result<Open> {
        let path = self.new_path(name)?;
        // Windows makes them on each local drive. The other computers must not get them. Without a
        // bin, Windows asks before it deletes, and the server keeps the old files.
        if ["$recycle.bin", "system volume information"].contains(&path.to_lowercase().as_str()) {
            return Err(error(Fault::AccessDenied));
        }
        let (attr, edit) = if options & FILE_DIRECTORY_FILE != 0 {
            (self.vfs.make_dir(&path).map_err(error)?, None)
        } else {
            let (e, a) = self.vfs.create(&path, false).map_err(error)?;
            (a, Some(e))
        };
        self.fill(info.as_mut(), &attr);
        real_name(info, name, &path);
        self.opened(&path, attr, edit)
    }

    /// The program closed its last handle.
    fn cleanup(&self, o: &Open, _: Option<&U16CStr>, flags: u32) {
        if flags & CLEANUP_DELETE != 0
            && let Err(e) = self.vfs.remove(&o.path(), o.file.is_none())
        {
            self.vfs.note(format!("{} is NOT deleted: {e}", o.path()));
        }
        self.end(o);
    }

    fn close(&self, o: Open) {
        self.end(&o);
    }

    fn overwrite(&self, o: &Open, _: u32, _: bool, _: u64, _: Option<&[u8]>, info: &mut FileInfo) -> winfsp::Result<()> {
        let a = self.edit(o)?.resize(&self.vfs, 0).map_err(error)?;
        self.fill(info, &a);
        Ok(())
    }

    fn write(&self, o: &Open, mut data: &[u8], at: u64, to_end: bool, inside: bool, info: &mut FileInfo) -> winfsp::Result<u32> {
        let e = self.edit(o)?;
        if inside {
            // Windows writes whole pages from its memory. They must not make the file longer.
            let size = self.vfs.stat(&o.path()).map_err(error)?.size;
            data = &data[..data.len().min(size.saturating_sub(at) as usize)];
        }
        if data.is_empty() {
            self.fill(info, &self.vfs.stat(&o.path()).unwrap_or(o.attr));
            return Ok(0);
        }
        let a = e.write(&self.vfs, (!to_end).then_some(at), data).map_err(error)?;
        self.fill(info, &a);
        Ok(data.len() as u32)
    }

    fn flush(&self, o: Option<&Open>, info: &mut FileInfo) -> winfsp::Result<()> {
        let Some(o) = o else { return Ok(()) };
        let e = o.edit.lock().unwrap().clone();
        if let Some(e) = e {
            e.save(&self.vfs, true).map_err(error)?;
        }
        self.fill(info, &self.vfs.stat(&o.path()).unwrap_or(o.attr));
        Ok(())
    }

    fn set_file_size(&self, o: &Open, size: u64, reserve: bool, info: &mut FileInfo) -> winfsp::Result<()> {
        let now = self.vfs.stat(&o.path()).map_err(error)?;
        // A program can reserve space. It does not change the file, if it is not shorter.
        let a = if reserve && size >= now.size { now } else { self.edit(o)?.resize(&self.vfs, size).map_err(error)? };
        self.fill(info, &a);
        Ok(())
    }

    fn set_basic_info(&self, o: &Open, _: u32, _: u64, _: u64, written: u64, _: u64, info: &mut FileInfo) -> winfsp::Result<()> {
        // 0 and -1 mean: no change. The share has no other attributes.
        let a = if written == 0 || written == u64::MAX {
            self.vfs.stat(&o.path())
        } else {
            self.vfs.set(&o.path(), Some((written as i64 - EPOCH) * 100), None)
        };
        self.fill(info, &a.map_err(error)?);
        Ok(())
    }

    fn set_security(&self, _: &Open, _: u32, _: ModificationDescriptor) -> winfsp::Result<()> {
        // Programs copy the permissions with a file. The share has none, and that is no error.
        Ok(())
    }

    fn set_delete(&self, o: &Open, _: &U16CStr, delete: bool) -> winfsp::Result<()> {
        if delete && !self.vfs.remote().can_write() {
            return Err(error(Fault::ReadOnly));
        }
        if delete && o.file.is_none() && !self.vfs.list(&o.path()).map_err(error)?.is_empty() {
            return Err(error(Fault::NotEmpty));
        }
        Ok(())
    }

    fn rename(&self, o: &Open, _: &U16CStr, new: &U16CStr, replace: bool) -> winfsp::Result<()> {
        let from = o.path();
        let mut to = self.new_path(new)?;
        let new = new.to_string().map_err(|_| error(Fault::BadRequest))?;
        match self.vfs.find(&from_windows(&new)) {
            // Only other upper and lower case, or the same name.
            Ok((have, _)) if have == *from => {}
            Ok(_) if !replace => return Err(error(Fault::Exists)),
            // Not a second file with the same letters: Windows could not open both.
            Ok((have, _)) => to = have,
            Err(Fault::NotFound) => {}
            Err(e) => return Err(error(e)),
        }
        self.vfs.rename(&from, &to, replace).map_err(error)
    }

    fn get_file_info(&self, o: &Open, info: &mut FileInfo) -> winfsp::Result<()> {
        self.fill(info, &self.vfs.stat(&o.path()).unwrap_or(o.attr));
        Ok(())
    }

    fn get_security(&self, _: &Open, to: Option<&mut [c_void]>) -> winfsp::Result<u64> {
        Ok(self.security(to))
    }

    fn read(&self, o: &Open, buffer: &mut [u8], offset: u64) -> winfsp::Result<u32> {
        let h = o.file.as_ref().ok_or_else(|| error(Fault::IsADirectory))?;
        let data = self.vfs.read(h, offset, buffer.len() as u32).map_err(error)?;
        if data.is_empty() && !buffer.is_empty() {
            return Err(status(0xC0000011)); // END_OF_FILE
        }
        buffer[..data.len()].copy_from_slice(&data);
        Ok(data.len() as u32)
    }

    fn read_directory(&self, o: &Open, _: Option<&U16CStr>, marker: DirMarker, buffer: &mut [u8]) -> winfsp::Result<u32> {
        let mut listed = o.listed.lock().unwrap();
        // Windows can take the start of the list from its cache, for which another handle paid.
        // Then the first request of this handle has a marker, and the list must still load.
        if marker.is_none() || !*listed {
            let list = self.vfs.list(&o.path()).map_err(error)?;
            let lock = o.entries.acquire(true, Some(list.len() as u32))?;
            let add = |name: &str, a: &Attr| -> winfsp::Result<()> {
                let mut d: DirInfo = DirInfo::new();
                // Windows cannot show a longer name.
                if d.set_name(name).is_ok() {
                    self.fill(d.file_info_mut(), a);
                    lock.write(&mut d)?;
                }
                Ok(())
            };
            if !o.path().is_empty() {
                add(".", &o.attr)?;
                add("..", &o.attr)?;
            }
            for e in list.iter() {
                add(&to_windows(&e.name), &e.attr)?;
            }
            *listed = true;
        }
        Ok(o.entries.read(marker, buffer))
    }

    fn get_volume_info(&self, v: &mut VolumeInfo) -> winfsp::Result<()> {
        (v.total_size, v.free_size) = self.vfs.space().map_err(error)?;
        v.set_volume_label(&self.name);
        Ok(())
    }
}

/// Loads the installed WinFsp by its full path. The library then finds it by its name. Without
/// this, Windows looks in the folder of the program and in the PATH, where it is not.
fn load_winfsp() -> Result<()> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegGetValueW(key: isize, sub: *const u16, value: *const u16, flags: u32, kind: *mut u32, data: *mut u16, size: *mut u32) -> u32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryW(name: *const u16) -> *mut c_void;
    }
    const LOCAL_MACHINE: isize = 0x8000_0002_u32 as i32 as isize;
    const RRF_RT_REG_SZ: u32 = 2;
    let wide = |s: &OsStr| s.encode_wide().chain([0]).collect::<Vec<u16>>();
    for key in ["SOFTWARE\\WOW6432Node\\WinFsp", "SOFTWARE\\WinFsp"] {
        let mut buf = [0u16; 1024];
        let mut size = std::mem::size_of_val(&buf) as u32;
        // SAFETY: the names end with 0, and `size` is the size of `buf` in bytes.
        let r = unsafe {
            RegGetValueW(
                LOCAL_MACHINE,
                wide(key.as_ref()).as_ptr(),
                wide("InstallDir".as_ref()).as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                buf.as_mut_ptr(),
                &mut size,
            )
        };
        if r != 0 {
            continue;
        }
        let len = buf.iter().position(|c| *c == 0).unwrap_or(0);
        let arch = if cfg!(target_arch = "aarch64") { "a64" } else { "x64" };
        let dll = std::path::PathBuf::from(std::ffi::OsString::from_wide(&buf[..len]))
            .join("bin")
            .join(format!("winfsp-{arch}.dll"));
        // SAFETY: the path ends with 0. The library stays loaded.
        if unsafe { LoadLibraryW(wide(dll.as_os_str()).as_ptr()) }.is_null() {
            return Err(anyhow!("cannot load {}: {}", dll.display(), std::io::Error::last_os_error()));
        }
        return Ok(());
    }
    Err(anyhow!("this computer has no WinFsp. Install it from https://winfsp.dev, then try again"))
}

/// An open drive. It closes when this is dropped.
pub struct Mounted(FileSystemHost<Drive>);

impl Mounted {
    pub fn alive(&self) -> bool {
        true
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        self.0.unmount();
        self.0.stop();
    }
}

pub fn mount(vfs: Arc<Vfs>, name: &str, at: &Path, _own: bool) -> Result<Mounted> {
    static READY: Mutex<bool> = Mutex::new(false);
    let mut ready = READY.lock().unwrap();
    if !*ready {
        load_winfsp()?;
        winfsp::winfsp_init().map_err(|e| anyhow!("WinFsp did not start: {e:?}"))?;
        *ready = true;
    }
    drop(ready);
    let letter = is_letter(at);
    // Without this, WinFsp takes the letter of another drive in some cases.
    if letter && std::fs::exists(at.join("\\")).unwrap_or(false) {
        return Err(anyhow!("{} is in use already", at.display()));
    }
    let mut p = VolumeParams::new();
    // Without a network name it is a local drive: more programs work with it, and it fits in a folder.
    p.filesystem_name("farfold")
        .sector_size(4096)
        .sectors_per_allocation_unit(1)
        .max_component_length(255)
        .volume_serial_number(0x0FA2_F01D)
        .file_info_timeout(1000)
        .case_sensitive_search(false)
        .case_preserved_names(true)
        .unicode_on_disk(true)
        .flush_and_purge_on_cleanup(true);
    let owner = at.parent().filter(|_| !letter).and_then(|p| owner_of(p).map_err(|e| log!("{name}: git can say that the files belong to another user: {e}")).ok()).unwrap_or_default();
    p.persistent_acls(!owner.is_empty());
    let fail = |what: &str, e: winfsp::FspError| anyhow!("{what}: {e:?}");
    let mut host: FileSystemHost<Drive> = FileSystemHost::new(p, Drive { vfs, name: name.into(), owner })
        .map_err(|e| fail("WinFsp did not start", e.into()))?;
    if !letter {
        // The link of an older farfold, or an empty folder. This removes nothing else.
        if (at.is_dir() || ours(name, at)) && std::fs::remove_dir(at).is_err() {
            return Err(anyhow!("{} is not empty", at.display()));
        }
        if let Some(p) = at.parent() {
            std::fs::create_dir_all(p)?;
        }
    }
    host.mount(at.as_os_str()).map_err(|e| fail(&format!("cannot use {}", at.display()), e.into()))?;
    // Some of them can wait for a long time. See `guard`.
    host.start_with_threads(40).map_err(|e| fail("the drive did not start", e.into()))?;
    Ok(Mounted(host))
}

/// The files belong to the owner of the folder that has the drive. Git and others do not work with files of
/// somebody else. As before, all users of this computer can use them.
fn owner_of(folder: &Path) -> windows::core::Result<Vec<u8>> {
    use windows::Win32::Foundation::{HLOCAL, LocalFree};
    use windows::Win32::Security::Authorization::{ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetNamedSecurityInfoW, SDDL_REVISION_1, SE_FILE_OBJECT};
    use windows::Win32::Security::{OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID};
    use windows::core::{HSTRING, PWSTR};
    // SAFETY: Windows makes each of these blocks, and each one is freed one time, after its last use.
    unsafe {
        let (mut sid, mut all) = (PSID::default(), PSECURITY_DESCRIPTOR::default());
        GetNamedSecurityInfoW(&HSTRING::from(folder), SE_FILE_OBJECT, OWNER_SECURITY_INFORMATION, Some(&mut sid), None, None, None, &mut all).ok()?;
        let mut text = PWSTR::null();
        let r = ConvertSidToStringSidW(sid, &mut text);
        LocalFree(Some(HLOCAL(all.0)));
        r?;
        let sid = String::from_utf16_lossy(text.as_wide());
        LocalFree(Some(HLOCAL(text.0.cast())));
        let (mut made, mut len) = (PSECURITY_DESCRIPTOR::default(), 0);
        ConvertStringSecurityDescriptorToSecurityDescriptorW(&HSTRING::from(format!("O:{sid}G:{sid}D:P(A;;FA;;;WD)")), SDDL_REVISION_1, &mut made, Some(&mut len))?;
        let d = std::slice::from_raw_parts(made.0.cast::<u8>(), len as usize).to_vec();
        LocalFree(Some(HLOCAL(made.0)));
        Ok(d)
    }
}

fn is_letter(at: &Path) -> bool {
    at.as_os_str().len() == 2
}

/// The link that an older farfold made.
fn ours(name: &str, at: &Path) -> bool {
    std::fs::read_link(at).is_ok_and(|t| {
        t.to_string_lossy().to_lowercase().trim_start_matches("\\\\?\\unc").trim_start_matches('\\') == format!("farfold\\{name}")
    })
}

/// A folder of a closed drive does not exist, so no program can write next to the drive.
pub fn protect(_: &Path) {}

pub fn forget(name: &str, at: &Path, _own: bool) {
    if !is_letter(at) && ours(name, at) && let Err(e) = std::fs::remove_dir(at) {
        log!("cannot remove {}: {e}", at.display());
    }
}
