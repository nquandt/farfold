//! A skill for the AI agents of this person. Each agent sees one line of it, and opens the rest only
//! for work in the drives.
use std::path::{Path, PathBuf};

/// The folder of an agent program, and where its skills are. Without the first, nothing is made.
const AGENTS: [(&[&str], &str); 2] = [(&[".claude"], ".claude/skills"), (&[".agents", ".codex", ".gemini", ".cursor", ".copilot", ".config/opencode"], ".agents/skills")];
/// Only a file with this line is ours.
const OURS: &str = "<!-- farfold writes this file.";

fn text(parent: &Path) -> String {
    let at = parent.display().to_string();
    let about = format!(
        "Rules for the shared network drives of the user, in {at}. Use before you read, search, write, move or delete anything in that folder, or when the user wants to save or find something in their drives. Not for other work."
    );
    // A text of JSON is a text of YAML too, also with `\` and `"`.
    format!(
        "---\nname: farfold\ndescription: {}\n---\n{OURS} To write your own, delete this line. To have none: farfold skill off -->\n{}",
        serde_json::Value::from(about),
        include_str!("skill.md").replace("{at}", &at)
    )
}

fn files(home: &Path) -> impl Iterator<Item = PathBuf> {
    AGENTS.iter().filter(|a| a.0.iter().any(|d| home.join(d).is_dir())).map(|a| home.join(a.1).join("farfold/SKILL.md"))
}

/// A link is never ours.
fn ours(file: &Path) -> bool {
    let real = |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| !m.is_symlink());
    real(file) && file.parent().is_some_and(real) && std::fs::read_to_string(file).is_ok_and(|t| t.lines().any(|l| l.starts_with(OURS)))
}

/// Puts the skill there, or a newer text into ours. `parent`: the folder with the drives. None: takes ours away.
pub fn set(home: &Path, parent: Option<&Path>) {
    for f in files(home) {
        let dir = f.parent().unwrap();
        let Some(parent) = parent else {
            if ours(&f) {
                let _ = std::fs::remove_file(&f);
                // Only if nothing else is in it.
                let _ = std::fs::remove_dir(dir);
            }
            continue;
        };
        let new = std::fs::symlink_metadata(dir).is_err();
        let text = text(parent);
        if !new && (!ours(&f) || std::fs::read_to_string(&f).is_ok_and(|t| t == text)) {
            continue;
        }
        if let Err(e) = std::fs::create_dir_all(dir).and_then(|_| std::fs::write(&f, text)) {
            log!("cannot write {}: {e}", f.display());
        }
    }
}

/// The home folder of the person with the drives.
#[cfg(not(windows))]
pub fn home() -> Option<PathBuf> {
    crate::act::home().ok()
}
/// The service of Windows is not that person. The installation wrote down who it is.
#[cfg(windows)]
pub fn home() -> Option<PathBuf> {
    use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
    use windows::core::{HSTRING, w};
    let Ok(sid) = std::fs::read_to_string(crate::state::windows_service_dir().join("user.txt")) else { return crate::act::home().ok() };
    let key = HSTRING::from(format!(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList\{}", sid.trim()));
    let mut b = [0u16; 1024];
    let mut len = size_of_val(&b) as u32;
    // SAFETY: `len` is the size of `b` in bytes.
    unsafe { RegGetValueW(HKEY_LOCAL_MACHINE, &key, w!("ProfileImagePath"), RRF_RT_REG_SZ, None, Some(b.as_mut_ptr().cast()), Some(&mut len)) }.ok().ok()?;
    Some(String::from_utf16_lossy(&b[..(len as usize / 2).saturating_sub(1)]).into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_for_agents_that_are_here_and_only_our_own_file() {
        let t = tempfile::tempdir().unwrap();
        let h = t.path();
        let [a, b] = [".claude/skills/farfold/SKILL.md", ".agents/skills/farfold/SKILL.md"].map(|f| h.join(f));
        let drives = Path::new(r#"C:\a "b"\drives"#);
        set(h, Some(drives));
        assert_eq!(std::fs::read_dir(h).unwrap().count(), 0);
        std::fs::create_dir(h.join(".claude")).unwrap();
        set(h, Some(drives));
        assert!(a.exists() && !b.exists());
        std::fs::create_dir(h.join(".codex")).unwrap();
        set(h, Some(drives));
        let read = |f: &Path| std::fs::read_to_string(f).unwrap();
        assert_eq!(read(&a), read(&b));
        let about = read(&a).lines().find_map(|l| l.strip_prefix("description: ").map(String::from)).unwrap();
        assert!(serde_json::from_str::<String>(&about).unwrap().contains(r#"C:\a "b"\drives"#) && about.len() < 1024);
        // The drives moved.
        set(h, Some(Path::new("/new")));
        assert!(read(&a).contains("/new") && !read(&a).contains("drives\\"));
        std::fs::write(&a, "mine").unwrap();
        set(h, Some(drives));
        set(h, None);
        assert_eq!(read(&a), "mine");
        assert!(!b.parent().unwrap().exists() && h.join(".agents/skills").exists());
    }
}
