//! Unix systems name files by numbers, and farfold by paths.
use std::collections::HashMap;
use std::sync::Arc;

/// The numbers of the paths. They stay until the drive closes.
pub struct Inodes {
    paths: Vec<Arc<str>>,
    numbers: HashMap<Arc<str>, u64>,
}

impl Inodes {
    /// 1 is the root.
    pub fn new() -> Self {
        let mut i = Inodes { paths: vec![], numbers: HashMap::new() };
        i.number("");
        i
    }

    /// Something deleted it.
    pub fn gone(&mut self, path: &str) {
        self.numbers.remove(path);
    }

    pub fn moved(&mut self, from: &str, to: &str) {
        self.numbers.remove(to);
        for (i, p) in self.paths.iter_mut().enumerate() {
            let Some(rest) = p.strip_prefix(from).filter(|r| r.is_empty() || r.starts_with('/')) else { continue };
            let n = i as u64 + 1;
            // A deleted file can have the same path. It has no number.
            if self.numbers.get(p) != Some(&n) {
                continue;
            }
            let new: Arc<str> = format!("{to}{rest}").into();
            self.numbers.remove(p);
            self.numbers.insert(new.clone(), n);
            *p = new;
        }
    }

    pub fn number(&mut self, path: &str) -> u64 {
        if let Some(n) = self.numbers.get(path) {
            return *n;
        }
        let path: Arc<str> = path.into();
        self.paths.push(path.clone());
        let n = self.paths.len() as u64;
        self.numbers.insert(path, n);
        n
    }
    pub fn path(&self, n: u64) -> Option<Arc<str>> {
        self.paths.get((n as usize).checked_sub(1)?).cloned()
    }
}
