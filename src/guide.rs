//! The file for AI agents in the folder that has all drives. The drives are for people, but agents work in them too.
use std::path::Path;

const NAME: &str = "AGENTS.md";
const TEXT: &str = include_str!("guide.md");
/// How the first line of ours begins. A file without it belongs to the user.
const OURS: &str = "<!-- farfold writes this file.";

/// True if the file is ours, and not of the user. A link is never ours.
pub fn ours(file: &Path) -> bool {
    file.file_name().is_some_and(|n| n == NAME)
        && std::fs::symlink_metadata(file).is_ok_and(|m| m.is_file() && m.len() < 100_000)
        && std::fs::read_to_string(file).is_ok_and(|t| t.starts_with(OURS))
}

/// Puts the file there, or a newer text into ours.
pub fn write(folder: &Path) {
    let at = folder.join(NAME);
    let new = std::fs::symlink_metadata(&at).is_err();
    if !folder.is_dir() || (!new && (!ours(&at) || std::fs::read_to_string(&at).is_ok_and(|t| t == TEXT))) {
        return;
    }
    if let Err(e) = std::fs::write(&at, TEXT) {
        log!("cannot write {}: {e}", at.display());
    }
}

/// Takes ours away, when the drives are in another folder now.
pub fn remove(folder: &Path) {
    let at = folder.join(NAME);
    if ours(&at) {
        let _ = std::fs::remove_file(at);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_our_own_guide_changes() {
        let t = tempfile::tempdir().unwrap();
        let (d, f) = (t.path(), t.path().join(NAME));
        let read = || std::fs::read_to_string(&f).unwrap();
        assert!(TEXT.starts_with(OURS));
        write(&d.join("missing"));
        assert!(!d.join("missing").exists());
        write(d);
        assert_eq!(read(), TEXT);
        // A folder with only the guide is still good for drives.
        crate::act::new_parent(d.into()).unwrap();
        std::fs::write(&f, format!("{OURS} An older one")).unwrap();
        write(d);
        assert_eq!(read(), TEXT);
        std::fs::write(&f, "mine").unwrap();
        write(d);
        remove(d);
        assert_eq!(read(), "mine");
        crate::act::new_parent(d.into()).unwrap_err();
        std::fs::remove_file(&f).unwrap();
        write(d);
        remove(d);
        assert!(!f.exists());
    }
}
