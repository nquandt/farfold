//! One file in several places, also in several drives, and stored one time.
//!
//! The places are hard links. But most changes put a new file in the place of the old one, and
//! that would break the link. So each share has a small book: which of its paths belong together.
//! After a change, the other places get the new file too.
//!
//! The book can name too many places, for example after a crash. That does no harm: a place only
//! follows if it still has the old file.
use crate::change::{Caller, copy_small, name_locks, split};
use crate::disk::{Folder, How, Meta, What};
use crate::proto::*;
use crate::server::{Answer, Share};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

/// Only one change at a time that concerns several places. Take it before `names` of a share.
/// Only the one who has it may take `names` of two shares.
static POOL: Mutex<()> = Mutex::new(());
pub type Pool = MutexGuard<'static, ()>;
pub fn pool() -> Pool {
    // It protects no data, so a panic in another thread broke nothing.
    POOL.lock().unwrap_or_else(|e| e.into_inner())
}

/// Many programs save like this: the old file gets another name, the new one takes its name, and
/// then the old one goes away. Within this time, the new file takes the place of the old one.
const SWAP: Duration = Duration::from_secs(60);

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Book {
    /// Path and group.
    places: BTreeMap<String, String>,
    /// Deleted files (`Old::id`) and their group.
    gone: BTreeMap<String, String>,
    todo: Vec<Todo>,
}
/// `path` has a new file, and the other places still have one of the `old` ones.
#[derive(Clone, Serialize, Deserialize)]
struct Todo {
    group: String,
    path: String,
    old: Vec<u64>,
}

type All = Box<dyn Fn() -> Vec<Arc<Share>> + Send + Sync>;

#[derive(Default)]
pub struct Links {
    /// None: not read yet.
    book: Mutex<Option<Book>>,
    /// New name: the name before, when, and the number of the file.
    was: Mutex<HashMap<String, (String, Instant, u64)>>,
    /// All shares of this server.
    all: OnceLock<All>,
}

fn below(p: &str, top: &str) -> bool {
    crate::change::moved(p, top, "").is_some()
}

impl Share {
    pub fn in_pool(&self, all: All) {
        let _ = self.links.all.set(all);
    }

    /// The folder is a new one.
    pub fn forget_links(&self) {
        *self.links.book.lock().unwrap() = None;
    }

    fn book<T>(&self, f: impl FnOnce(&mut Book) -> (T, bool)) -> Answer<T> {
        let mut b = self.links.book.lock().unwrap();
        if b.is_none() {
            *b = Some(self.read_book()?);
        }
        let mut new = b.clone().unwrap();
        let (r, changed) = f(&mut new);
        if changed {
            let at = self.own("links")?;
            at.file("book.new", How::Private)?.write_all(&serde_json::to_vec(&new).expect("it is only text and numbers"), 0)?;
            at.rename("book.new", &at, "book")?;
            *b = Some(new);
        }
        Ok(r)
    }

    fn read_book(&self) -> Answer<Book> {
        // Looking must not make folders.
        let fd = match self.root().file_in(".farfold/links/book") {
            Ok(f) => f,
            Err(Fault::NotFound) => return Ok(Book::default()),
            Err(e) => return Err(e),
        };
        let size = fd.meta()?.size as usize;
        serde_json::from_slice(&fd.read_all(0, size)?).map_err(|e| {
            log!("{}: the list of files with several places is damaged: {e}", self.name);
            Fault::Io("the list of files with several places is damaged".into())
        })
    }

    fn look<T: Default>(&self, f: impl FnOnce(&Book) -> T) -> T {
        self.book(|b| (f(b), false)).unwrap_or_default()
    }

    /// Something at this path, or in it, has other places. The case of the letters does not count.
    pub fn is_linked(&self, path: &str) -> bool {
        self.look(|b| {
            !b.places.is_empty() && {
                let top = name_key(path);
                b.places.keys().any(|p| below(&name_key(p), &top))
            }
        })
    }
    pub fn group(&self, path: &str) -> Option<String> {
        self.look(|b| b.places.get(path).cloned())
    }
    fn places_of(&self, group: &str) -> Vec<String> {
        self.look(|b| b.places.iter().filter(|(_, g)| *g == group).map(|(p, _)| p.clone()).collect())
    }
    /// The places at `top` and in it.
    pub fn links_in(&self, top: &str) -> Vec<(String, String)> {
        self.look(|b| b.places.iter().filter(|(p, _)| below(p, top)).map(|(p, g)| (p.clone(), g.clone())).collect())
    }
    pub fn add_links(&self, l: Vec<(String, String)>) -> Answer<()> {
        if l.is_empty() {
            return Ok(());
        }
        self.book(|b| {
            b.places.extend(l);
            ((), true)
        })
    }
    pub fn drop_links(&self, l: &[(String, String)]) {
        if l.is_empty() {
            return;
        }
        let r = self.book(|b| {
            l.iter().for_each(|(p, _)| drop(b.places.remove(p)));
            ((), true)
        });
        // One place too many does no harm.
        if let Err(e) = r {
            log!("{}: cannot save the places of a file: {e}", self.name);
        }
    }

    /// The deleted file `id` still belongs to its group.
    pub fn link_gone(&self, id: String, group: String) {
        let _ = self.book(|b| (b.gone.insert(id, group), true));
    }
    /// The group of a deleted file that comes back.
    pub fn link_back(&self, id: &str) -> Option<String> {
        self.look(|b| b.gone.get(id).cloned())
    }
    /// These deleted files are gone for ever, or came back.
    pub fn end_gone(&self, ids: &[Old]) {
        let _ = self.book(|b| {
            let n = b.gone.len();
            if n > 0 {
                ids.iter().for_each(|o| drop(b.gone.remove(&o.id)));
            }
            ((), b.gone.len() != n)
        });
    }

    /// Call it before `path` gets a new file. `old` is the one that it has now.
    pub fn plan_spread(&self, group: &str, path: &str, old: u64) -> Answer<()> {
        self.book(|b| {
            match b.todo.iter_mut().find(|t| t.group == group) {
                Some(t) => {
                    t.path = path.into();
                    t.old.push(old);
                }
                None => b.todo.push(Todo { group: group.into(), path: path.into(), old: vec![old] }),
            }
            ((), true)
        })
    }

    /// All shares of the server, this one first.
    fn each(&self, mut f: impl FnMut(&Share)) {
        f(self);
        if let Some(all) = self.links.all.get() {
            all().iter().filter(|s| !std::ptr::eq(self, &***s)).for_each(|s| f(s));
        }
    }

    /// The other places get the file of `path` too. No lock of `names` may be held.
    pub fn spread(&self, _: &Pool, group: &str) {
        let Some(t) = self.look(|b| b.todo.iter().find(|t| t.group == group).cloned()) else { return };
        let r = (|| -> Answer<()> {
            let (dir, name) = self.parent(&t.path)?;
            let s = dir.meta(name)?;
            let mut r = Ok(());
            self.each(|share| {
                for p in share.places_of(group) {
                    if !(std::ptr::eq(self, share) && p == t.path)
                        && let Err(e) = share.follow(&dir, name, &s, &p, &t.old)
                    {
                        log!("{}: {p} did not get the change of {}: {e}", share.name, t.path);
                        r = Err(e);
                    }
                }
            });
            r
        })();
        // After another problem, the next `tend` tries again.
        if matches!(r, Ok(()) | Err(Fault::NotFound)) {
            let _ = self.book(|b| (b.todo.retain(|t| t.group != group), true));
        }
        self.tell_places(group);
    }

    /// What a crash or a full disk stopped.
    pub fn spread_rest(&self) {
        let l: Vec<String> = self.look(|b| b.todo.iter().map(|t| t.group.clone()).collect());
        if !l.is_empty() {
            let p = pool();
            l.iter().for_each(|g| self.spread(&p, g));
        }
    }

    /// `path` gets the file `name` of `dir`, if it has an `old` one.
    fn follow(&self, dir: &Folder, name: &str, new: &Meta, path: &str, old: &[u64]) -> Answer<()> {
        let mut names = name_locks(self);
        let (at, n) = match self.parent(path) {
            Err(Fault::NotFound | Fault::NotADirectory) => return Ok(()),
            r => r?,
        };
        match at.meta(n) {
            Ok(s) if s.id != new.id && old.contains(&s.id) => {}
            Ok(_) | Err(Fault::NotFound) => return Ok(()),
            Err(e) => return Err(e),
        }
        let (own, hidden) = (self.own("new")?, format!("link-{}", crate::lock::text(&crate::lock::random::<8>())));
        dir.link(name, &own, &hidden)?;
        let r = self.in_dir(split(path).0, &at, None, None, || own.rename(&hidden, &at, n));
        if r.is_err() {
            let _ = own.remove(&hidden);
        }
        names.remove(path);
        crate::small::saved(self, path, new);
        r
    }

    /// The kernel tells a change only for the name that a program used.
    pub fn tell_places(&self, group: &str) {
        self.each(|s| s.places_of(group).into_iter().for_each(|p| s.feed.push(p)));
    }

    /// A linked file got another name. See `SWAP`.
    pub fn renamed_link(&self, from: &str, to: &str, ino: u64) {
        let mut w = self.links.was.lock().unwrap();
        w.retain(|_, (_, t, _)| t.elapsed() < SWAP);
        w.insert(to.into(), (from.into(), Instant::now(), ino));
    }
    /// A linked file goes away. Gives the path that has a newer file for its group, if there is one.
    pub fn swapped(&self, path: &str) -> Option<(String, u64)> {
        let (from, t, ino) = self.links.was.lock().unwrap().remove(path)?;
        let (dir, name) = self.parent(&from).ok()?;
        let s = dir.meta(name).ok()?;
        (t.elapsed() < SWAP && s.is_file() && s.id != ino && self.group(&from).is_none()).then_some((from, ino))
    }

    /// Where else this file is: the share and the path.
    pub fn places(&self, path: &str) -> Answer<Vec<(String, String)>> {
        let path = self.real(path)?;
        let Some(g) = self.group(&path) else { return Ok(vec![]) };
        let ino = |s: &Share, p: &str| s.meta(p).ok().map(|m| m.id);
        let (mine, mut out) = (ino(self, &path), vec![]);
        self.each(|s| {
            for p in s.places_of(&g) {
                if !(std::ptr::eq(self, s) && p == path) && ino(s, &p) == mine {
                    out.push((s.name.clone(), p));
                }
            }
        });
        Ok(out)
    }

    /// Moves a file or a folder to another share, or shows a file there too. No bytes move.
    pub fn move_to(&self, who: &Caller, from: &str, there: &Arc<Share>, to: &str, link: bool) -> Answer<Response> {
        let same = std::ptr::eq(self, &**there);
        if same && !link {
            return self.rename(who, from, to, false);
        }
        let p = pool();
        let mut names = name_locks(self);
        let theirs = (!same).then(|| name_locks(there));
        let (from, to) = (&self.real(from)?, &there.real(to)?);
        let ((fd, fname), (td, tname)) = (self.parent(from)?, there.parent(to)?);
        let s = fd.meta(fname)?;
        let dir = attr_kind(&s)? == Kind::Dir;
        if link && dir {
            return Err(Fault::IsADirectory);
        }
        match td.meta(tname) {
            Ok(_) => return Err(Fault::Exists),
            Err(Fault::NotFound) => {}
            Err(e) => return Err(e),
        }
        if s.disk != td.own_meta()?.disk {
            return Err(Fault::Apart);
        }
        // Its change would go to the old place, and make a second file there.
        if !link && self.is_open(from) {
            return Err(Fault::Busy);
        }
        let (small, small_there) = (self.own("small")?, there.own("small")?);
        let before = self.links_in(from);
        if link {
            let g = before.first().map_or_else(|| crate::lock::text(&crate::lock::random::<12>()), |b| b.1.clone());
            // First the book: a link that is not in it would lose the next change.
            self.add_links(vec![(from.clone(), g.clone())])?;
            there.add_links(vec![(to.clone(), g.clone())])?;
            there.in_dir(split(to).0, &td, Some(tname), None, || fd.link(fname, &td, tname))?;
            drop((names, theirs));
            copy_small(&small, &small_there, &s, false);
            self.tell_places(&g);
        } else {
            there.add_links(before.iter().map(|(p, g)| (crate::change::moved(p, from, to).unwrap(), g.clone())).collect())?;
            self.in_dir(split(from).0, &fd, None, Some(fname), || {
                there.in_dir(split(to).0, &td, Some(tname), None, || fd.place(fname, &td, tname, dir))
            })?;
            self.drop_links(&before);
            names.retain(|k, _| !below(k, from));
            drop((names, theirs));
            if dir {
                // It can be a large folder, and nobody has to wait for the small pictures.
                let (there, to) = (there.clone(), to.clone());
                std::thread::spawn(move || there.take_small(&small, &small_there, &to));
            } else {
                copy_small(&small, &small_there, &s, true);
            }
        }
        drop(p);
        Ok(Response::Done)
    }

    fn take_small(&self, from: &Folder, to: &Folder, top: &str) {
        let mut todo = vec![top.to_string()];
        while let Some(d) = todo.pop() {
            let Ok(fd) = self.folder(&d) else { continue };
            for (n, _) in fd.list().unwrap_or_default() {
                let Ok(s) = fd.meta(&n) else { continue };
                match s.what {
                    What::Folder => todo.push(crate::vfs::join(&d, &n)),
                    What::File if crate::thumb::is_picture(&n) => copy_small(from, to, &s, true),
                    _ => {}
                }
            }
        }
    }
}

fn attr_kind(s: &Meta) -> Answer<Kind> {
    crate::server::attr(s).map(|a| a.kind).ok_or(Fault::AccessDenied)
}
