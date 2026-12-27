//! The disk under a shared folder. All that a computer with folders needs from its system is here,
//! so the rules for changes, old versions and drives exist one time. Another system needs its own
//! file next to `disk/linux.rs`, with the same functions:
//!
//! - `Folder`: an open folder. `*_in` take a path and must never leave the folder, also not through a
//!   link. All others take one name, and never follow a link.
//! - `File`: an open file. It stays the same file when its name changes or goes away.
//! - `Watcher`: tells each change in a folder and all folders in it, also of other programs.
//! - `is_mounted`, `disk_of`, `space_at`: the disk that a path is on.
//!
//! What the rules need: a rename replaces a file in one step, `place` never replaces, and `Meta::id`
//! is one number for one file, also after a rename and with more than one name.
use crate::proto::Fault;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::*;

pub type Answer<T> = Result<T, Fault>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum What {
    File,
    Folder,
    /// A link, a device, a pipe. A share does not show it.
    Other,
}

/// What the disk knows about a file or a folder. Times are seconds and nanoseconds since 1970.
#[derive(Clone, Copy, Debug)]
pub struct Meta {
    pub what: What,
    pub id: u64,
    /// Files move in one step only between folders with the same number.
    pub disk: u64,
    pub size: u64,
    pub mtime: (i64, i64),
    /// The last change of the content, the name or the rights. No program can set it.
    pub changed: (i64, i64),
    /// How many names it has.
    pub links: u64,
    pub exec: bool,
    /// Only for `File::set_rights`.
    rights: u32,
}

impl Meta {
    pub fn is_file(&self) -> bool {
        self.what == What::File
    }
    /// Nanoseconds since 1970.
    pub fn time(&self) -> i64 {
        self.mtime.0.saturating_mul(1_000_000_000).saturating_add(self.mtime.1)
    }
}

/// How to open a file by its name.
#[derive(Clone, Copy, PartialEq)]
pub enum How {
    Read,
    /// Read and write a file that is there.
    Change,
    /// It must not exist.
    New,
    /// Empty, also if it exists.
    Empty,
    /// As `Empty`, but other users of the computer cannot read it.
    Private,
    /// Only for `File::append`. Other users cannot read it.
    Append,
}

impl File {
    pub fn write_all(&self, mut data: &[u8], mut at: u64) -> Answer<()> {
        while !data.is_empty() {
            match self.write_at(data, at)? {
                0 => return Err(Fault::Full),
                n => {
                    data = &data[n..];
                    at += n as u64;
                }
            }
        }
        Ok(())
    }

    /// Fewer bytes only at the end of the file.
    pub fn read_all(&self, at: u64, len: usize) -> Answer<Vec<u8>> {
        let mut buf = vec![0; len];
        let mut done = 0;
        while done < len {
            match self.read_at(&mut buf[done..], at + done as u64)? {
                0 => break,
                n => done += n,
            }
        }
        buf.truncate(done);
        Ok(buf)
    }

    pub fn copy_to(&self, to: &File) -> Answer<()> {
        let mut at = 0;
        loop {
            let d = self.read_all(at, 1 << 20)?;
            if d.is_empty() {
                return Ok(());
            }
            to.write_all(&d, at)?;
            at += d.len() as u64;
        }
    }
}

/// What each system must do the same way.
#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::Duration;

    fn text(f: &File) -> Vec<u8> {
        f.read_all(0, 1000).unwrap()
    }

    #[test]
    fn a_path_stays_in_the_folder() {
        let t = tempfile::tempdir().unwrap();
        fs::create_dir_all(t.path().join("in/a/b")).unwrap();
        fs::write(t.path().join("secret"), "no").unwrap();
        fs::write(t.path().join("in/a/b/f"), "yes").unwrap();
        let d = Folder::open(&t.path().join("in")).unwrap();
        assert_eq!(text(&d.file_in("a/b/f").unwrap()), b"yes");
        assert_eq!(d.meta_in("").unwrap().id, d.own_meta().unwrap().id);
        for p in ["../secret", "a/../../secret"] {
            assert!(d.file_in(p).is_err() && d.meta_in(p).is_err(), "{p}");
        }
        assert!(d.folder_in("..").is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink("../secret", t.path().join("in/link")).unwrap();
            symlink("..", t.path().join("in/up")).unwrap();
            assert_eq!(d.file_in("link").err(), Some(Fault::AccessDenied));
            assert_eq!(d.file_in("up/secret").err(), Some(Fault::AccessDenied));
            assert!(d.folder_in("up").is_err() && d.file("link", How::Read).is_err() && d.file("link", How::Empty).is_err());
            assert_eq!(d.meta("link").unwrap().what, What::Other);
            assert_eq!(fs::read(t.path().join("secret")).unwrap(), b"no");
        }
    }

    #[test]
    fn names_and_files() {
        let t = tempfile::tempdir().unwrap();
        let d = Folder::open(t.path()).unwrap();
        d.make("sub").unwrap();
        assert_eq!(d.make("sub"), Err(Fault::Exists));
        let sub = d.folder_in("sub").unwrap();
        let f = d.file("a", How::New).unwrap();
        assert_eq!(d.file("a", How::New).err(), Some(Fault::Exists));
        f.write_all(b"hello", 0).unwrap();
        let id = f.meta().unwrap().id;

        // The number stays, and the open file goes with the name.
        d.place("a", &sub, "b", false).unwrap();
        assert_eq!(d.meta("a").err(), Some(Fault::NotFound));
        assert_eq!(sub.meta("b").unwrap().id, id);
        f.write_all(b"J", 0).unwrap();
        assert_eq!(text(&sub.file("b", How::Read).unwrap()), b"Jello");

        // `place` and `link` never replace, `rename` does.
        d.file("c", How::New).unwrap().write_all(b"new", 0).unwrap();
        assert_eq!(d.place("c", &sub, "b", false), Err(Fault::Exists));
        assert_eq!(d.link("c", &sub, "b"), Err(Fault::Exists));
        d.make("x").unwrap();
        assert_eq!(d.place("x", &d, "sub", true), Err(Fault::Exists));
        d.rename("c", &sub, "b").unwrap();
        assert_eq!(text(&sub.file("b", How::Read).unwrap()), b"new");
        assert_eq!(text(&f), b"Jello", "the replaced file lives while it is open");

        sub.link("b", &d, "two").unwrap();
        assert_eq!((d.meta("two").unwrap().id, d.meta("two").unwrap().links), (sub.meta("b").unwrap().id, 2));
        assert_eq!(d.remove_folder("sub"), Err(Fault::NotEmpty));
        sub.remove("b").unwrap();
        d.remove_folder("sub").unwrap();
        let mut all = d.list().unwrap();
        all.sort();
        assert_eq!(all.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(), ["two", "x"]);

        d.file("two", How::Append).unwrap().append(b" line").unwrap();
        let f = d.file("two", How::Change).unwrap();
        assert_eq!(text(&f), b"new line");
        f.resize(3).unwrap();
        for at in [1_600_000_000_123_456_700, -1_500_000_000] {
            f.set_time(at).unwrap();
            assert_eq!(f.meta().unwrap().time(), at);
        }
        f.set_rights(&f.meta().unwrap(), Some(true)).unwrap();
        f.sync().unwrap();
        d.sync().unwrap();
        let m = d.meta("two").unwrap();
        assert!(m.is_file() && m.size == 3 && (m.exec || cfg!(windows)));
        assert_eq!(text(&d.file("two", How::Empty).unwrap()), b"");
        let (total, free) = d.space().unwrap();
        assert!(total >= free && total > 0);
        d.private("own").unwrap().file("k", How::Private).unwrap();
        d.private("own").unwrap().meta("k").unwrap();
    }

    #[test]
    fn it_sees_changes_of_other_programs() {
        let t = tempfile::tempdir().unwrap();
        fs::create_dir_all(t.path().join("a/b")).unwrap();
        fs::create_dir(t.path().join("skip")).unwrap();
        let mut w = Watcher::new(t.path(), "skip").unwrap();
        let mut told = |want: &str| {
            for _ in 0..50 {
                let l = w.next(Duration::from_millis(100)).unwrap().unwrap();
                assert!(!l.iter().any(|p| p.starts_with("skip")), "{l:?}");
                if l.iter().any(|p| p == want) {
                    return;
                }
            }
            panic!("no news of {want}");
        };
        fs::write(t.path().join("skip/x"), "").unwrap();
        fs::write(t.path().join("a/b/f"), "1").unwrap();
        told("a/b/f");
        fs::create_dir_all(t.path().join("new/deep")).unwrap();
        told("new/");
        fs::write(t.path().join("new/deep/g"), "1").unwrap();
        told("new/deep/g");
        fs::rename(t.path().join("a"), t.path().join("z")).unwrap();
        told("z/");
        fs::write(t.path().join("z/b/f"), "2").unwrap();
        told("z/b/f");
    }
}
