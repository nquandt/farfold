//! The bytes of a file that changes, on the disk of this computer, encrypted. While the server is
//! there, it is only a spare copy. When the connection breaks, the program goes on with it.
use crate::store::Shelf;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const CHUNK: u64 = 64 * 1024;
/// The nonce and the check of each chunk.
const MORE: u64 = 24 + 16;

pub struct Stage {
    path: PathBuf,
    shelf: Shelf,
    now: Mutex<Now>,
}

struct Now {
    file: File,
    size: u64,
    /// The file from before counts up to here.
    floor: u64,
    /// The places that have their bytes, in order. All above `floor` is there: bytes or zeros.
    have: Vec<(u64, u64)>,
    /// The chunk in use. Programs write in small steps.
    chunk: Option<(u64, Vec<u8>, bool)>,
}

impl Stage {
    /// `floor`: the size of the file from before.
    pub fn new(path: &Path, shelf: &Shelf, floor: u64) -> io::Result<Self> {
        let file = OpenOptions::new().read(true).write(true).create(true).truncate(true).open(path)?;
        Ok(Stage { path: path.into(), shelf: shelf.clone(), now: Mutex::new(Now { file, size: floor, floor, have: vec![], chunk: None }) })
    }

    /// One that is complete.
    pub fn open(path: &Path, shelf: &Shelf, size: u64) -> io::Result<Self> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        Ok(Stage { path: path.into(), shelf: shelf.clone(), now: Mutex::new(Now { file, size, floor: 0, have: vec![], chunk: None }) })
    }

    pub fn size(&self) -> u64 {
        self.now.lock().unwrap().size
    }

    /// The next place that is not here.
    pub fn gap(&self) -> Option<(u64, u64)> {
        let n = self.now.lock().unwrap();
        let mut at = 0;
        for (a, b) in &n.have {
            if at < *a {
                break;
            }
            at = at.max(*b);
        }
        let end = n.have.iter().map(|h| h.0).find(|a| *a > at).unwrap_or(n.floor).min(n.floor);
        (at < end).then_some((at, end))
    }

    pub fn write(&self, at: u64, data: &[u8]) -> io::Result<()> {
        let mut n = self.now.lock().unwrap();
        self.put(&mut n, at, data)?;
        n.size = n.size.max(at + data.len() as u64);
        n.add(at, at + data.len() as u64);
        Ok(())
    }

    /// Bytes of the file from before, for a gap.
    pub fn fill(&self, at: u64, data: &[u8]) -> io::Result<()> {
        let mut n = self.now.lock().unwrap();
        self.put(&mut n, at, data)?;
        n.add(at, at + data.len() as u64);
        Ok(())
    }

    fn put(&self, n: &mut Now, mut at: u64, mut data: &[u8]) -> io::Result<()> {
        while !data.is_empty() {
            let (i, from) = (at / CHUNK, (at % CHUNK) as usize);
            let len = data.len().min(CHUNK as usize - from);
            // A whole chunk does not need the old one.
            self.load(n, i, len as u64 == CHUNK)?;
            let c = n.chunk.as_mut().unwrap();
            if c.1.len() < from + len {
                c.1.resize(from + len, 0);
            }
            c.1[from..from + len].copy_from_slice(&data[..len]);
            c.2 = true;
            (at, data) = (at + len as u64, &data[len..]);
        }
        Ok(())
    }

    fn store(&self, n: &mut Now) -> io::Result<()> {
        if let Some((i, data, true)) = &n.chunk {
            let all = self.shelf.seal(data);
            // The last chunk can be shorter. Its length comes first, so that each place has one size.
            let mut b = (data.len() as u32).to_le_bytes().to_vec();
            b.extend(all);
            n.file.seek(SeekFrom::Start(i * (CHUNK + MORE + 4)))?;
            n.file.write_all(&b)?;
            n.chunk.as_mut().unwrap().2 = false;
        }
        Ok(())
    }

    fn load(&self, n: &mut Now, i: u64, empty: bool) -> io::Result<()> {
        if n.chunk.as_ref().is_some_and(|c| c.0 == i) {
            return Ok(());
        }
        self.store(n)?;
        n.chunk = None;
        let data = if empty { vec![] } else { self.chunk(n, i)? };
        n.chunk = Some((i, data, false));
        Ok(())
    }

    fn chunk(&self, n: &mut Now, i: u64) -> io::Result<Vec<u8>> {
        n.file.seek(SeekFrom::Start(i * (CHUNK + MORE + 4)))?;
        let mut b = Vec::new();
        (&n.file).take(CHUNK + MORE + 4).read_to_end(&mut b)?;
        // Never written: zeros.
        if b.len() < 4 || b[..4] == [0; 4] {
            return Ok(vec![]);
        }
        let len = u32::from_le_bytes(b[..4].try_into().unwrap()) as usize;
        let body = b.get(4..4 + len + MORE as usize).and_then(|b| self.shelf.unseal(b));
        body.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "the copy of the change on this disk is damaged"))
    }

    pub fn resize(&self, size: u64) -> io::Result<()> {
        let mut n = self.now.lock().unwrap();
        if size < n.size {
            // Later, the place behind the end must have zeros and not the old bytes.
            let i = size / CHUNK;
            self.load(&mut n, i, false)?;
            let c = n.chunk.as_mut().unwrap();
            c.1.truncate((size % CHUNK) as usize);
            c.2 = true;
            self.store(&mut n)?;
            n.file.set_len((i + 1) * (CHUNK + MORE + 4))?;
            n.floor = n.floor.min(size);
            n.have.retain(|h| h.0 < size);
            if let Some(h) = n.have.last_mut() {
                h.1 = h.1.min(size);
            }
        }
        n.size = size;
        Ok(())
    }

    /// Only right if there is no gap.
    pub fn read(&self, at: u64, len: usize) -> io::Result<Vec<u8>> {
        let mut n = self.now.lock().unwrap();
        let end = (at + len as u64).min(n.size);
        let mut out = Vec::with_capacity(end.saturating_sub(at) as usize);
        let mut at = at;
        while at < end {
            let (i, from) = (at / CHUNK, (at % CHUNK) as usize);
            let to = ((end - i * CHUNK).min(CHUNK)) as usize;
            self.load(&mut n, i, false)?;
            let c = &n.chunk.as_ref().unwrap().1;
            let have = c.len().min(to);
            if from < have {
                out.extend_from_slice(&c[from..have]);
            }
            out.resize(out.len() + to - from.max(have), 0);
            at = i * CHUNK + to as u64;
        }
        Ok(out)
    }

    /// Everything is on the disk.
    pub fn sync(&self) -> io::Result<()> {
        let mut n = self.now.lock().unwrap();
        self.store(&mut n)?;
        n.file.sync_data()
    }

    pub fn copy_to(&self, to: &Path) -> io::Result<()> {
        let mut n = self.now.lock().unwrap();
        self.store(&mut n)?;
        std::fs::copy(&self.path, to)?;
        // The queue names only the copy from now on. After a power cut it must not be empty: a missing
        // part counts as zeros. Windows wants the right to write for this.
        OpenOptions::new().write(true).open(to)?.sync_all()
    }
}

impl Now {
    fn add(&mut self, a: u64, b: u64) {
        // Nearly always at the end of the last one.
        if let Some(l) = self.have.last_mut()
            && l.0 <= a
            && a <= l.1
        {
            l.1 = l.1.max(b);
            return;
        }
        let i = self.have.partition_point(|h| h.1 < a);
        let (mut a, mut b, mut j) = (a, b, i);
        while j < self.have.len() && self.have[j].0 <= b {
            (a, b) = (a.min(self.have[j].0), b.max(self.have[j].1));
            j += 1;
        }
        self.have.splice(i..j, [(a, b)]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Limits, Store};

    #[test]
    fn it_is_the_same_as_a_normal_file() {
        let t = tempfile::tempdir().unwrap();
        let shelf = Store::open(&t.path().join("s"), Some(Limits { most: 0, leave: 0 })).unwrap().shelf(&[1; 32]);
        let mut seed = 7u64;
        let mut rnd = |n: u64| { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; seed % n };
        for round in 0..12 {
            // The file from before. The stage gets its parts only at the end.
            let base: Vec<u8> = (0..rnd(400_000)).map(|i| (i * 7 + round) as u8).collect();
            let mut want = base.clone();
            let p = t.path().join("f");
            let s = Stage::new(&p, &shelf, base.len() as u64).unwrap();
            for _ in 0..40 {
                match rnd(8) {
                    0 => {
                        let n = rnd(500_000);
                        want.resize(n as usize, 0);
                        s.resize(n).unwrap();
                    }
                    _ => {
                        let (at, len) = (rnd(450_000) as usize, rnd(if round % 2 == 0 { 3000 } else { 150_000 }) as usize);
                        if len == 0 { continue; }
                        let d = vec![rnd(255) as u8 + 1; len];
                        want.resize(want.len().max(at + len), 0);
                        want[at..at + len].copy_from_slice(&d);
                        s.write(at as u64, &d).unwrap();
                    }
                }
            }
            while let Some((a, b)) = s.gap() {
                let b = b.min(a + 50_000);
                s.fill(a, &base[a as usize..b as usize]).unwrap();
            }
            assert_eq!(s.size(), want.len() as u64);
            assert!(s.read(0, 1 << 20).unwrap() == want, "round {round}");
            s.sync().unwrap();
            let s = Stage::open(&p, &shelf, want.len() as u64).unwrap();
            for _ in 0..20 {
                let (a, n) = (rnd(500_000), rnd(100_000) as usize);
                let w = want.get(a as usize..(a as usize + n).min(want.len())).unwrap_or(&[]);
                assert!(s.read(a, n).unwrap() == w);
            }
        }
    }
}
