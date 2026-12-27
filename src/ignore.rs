//! Which new files and folders stay on this computer. The lines are like in a `.gitignore`, and can have a condition.
//! The rules only say where something new goes: what is on the server stays there.
use anyhow::{Context, Result};
use globset::{GlobBuilder, GlobMatcher};

/// The rules of a server that has no own ones.
pub const NORMAL: &str = include_str!("ignore.txt");
/// The rules of one drive, at its top.
pub const FILE: &str = ".farfoldignore";

/// The file of this server with its own list. Without it, the normal rules count.
pub static LIST: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

pub fn of_server() -> String {
    LIST.get().and_then(|f| std::fs::read_to_string(f).ok()).unwrap_or_else(|| NORMAL.into())
}

const GIT: &str = "*/ with .git";
/// The list with or without the line for git projects.
#[cfg(target_os = "linux")]
pub fn with_git(list: &str, on: bool) -> String {
    let is = |l: &str| l.trim_start_matches(['#', ' ']).trim() == GIT;
    let line = if on { GIT.to_string() } else { format!("# {GIT}") };
    if !list.lines().any(is) {
        return format!("{}\n\n{line}\n", list.trim_end());
    }
    list.lines().map(|l| if is(l) { line.clone() } else { l.into() }).collect::<Vec<_>>().join("\n") + "\n"
}

#[derive(Debug)]
enum When {
    Always,
    /// One of these is in the same folder.
    Beside(Vec<GlobMatcher>),
    /// One of these is in the folder itself.
    With(Vec<GlobMatcher>),
}

#[derive(Debug)]
struct Rule {
    what: GlobMatcher,
    /// Compare the whole path, and not only the name.
    whole: bool,
    dir: bool,
    not: bool,
    when: When,
}

#[derive(Debug, Default)]
pub struct Rules(Vec<Rule>);

/// The line that sends one folder to the server, whatever the other rules say.
pub fn exception(path: &str, dir: bool) -> String {
    let mut p = String::new();
    for c in path.chars() {
        if "*?[]{}\\!#".contains(c) {
            p.push('\\');
        }
        p.push(c);
    }
    // These words are the conditions of a rule.
    let p = p.replace(" if ", "?if?").replace(" with ", "?with?");
    format!("!/{p}{}", if dir { "/" } else { "" })
}

fn glob(text: &str) -> Result<GlobMatcher> {
    let g = GlobBuilder::new(text).case_insensitive(true).literal_separator(true).backslash_escape(true).build();
    Ok(g.with_context(|| format!("{text:?} is not a pattern"))?.compile_matcher())
}

fn line(text: &str) -> Result<Vec<Rule>> {
    let text = text.trim();
    if text.is_empty() || text.starts_with('#') {
        return Ok(vec![]);
    }
    let globs = |l: &str| l.split_whitespace().map(glob).collect::<Result<Vec<_>>>();
    // Without a condition, spaces are a part of the name.
    let (what, cond) = match (text.split_once(" if "), text.split_once(" with ")) {
        (Some((w, c)), _) => (w.split_whitespace().collect(), Some((true, c))),
        (_, Some((w, c))) => (w.split_whitespace().collect(), Some((false, c))),
        _ => (vec![text], None),
    };
    what.into_iter()
        .map(|w| {
            let (not, w) = w.strip_prefix('!').map_or((false, w), |w| (true, w));
            let (dir, w) = w.strip_suffix('/').map_or((false, w), |w| (true, w));
            let when = match cond {
                None => When::Always,
                Some((true, c)) => When::Beside(globs(c)?),
                Some((false, c)) => When::With(globs(c)?),
            };
            Ok(Rule { what: glob(w.trim_start_matches('/'))?, whole: w.contains('/'), dir, not, when })
        })
        .collect()
}

impl Rules {
    /// The rules of all these texts. A later line is stronger. Also tells which lines are wrong: the others still count.
    pub fn new(texts: &[&str]) -> (Self, Vec<String>) {
        let (mut all, mut bad) = (vec![], vec![]);
        for l in texts.iter().flat_map(|t| t.lines()) {
            match line(l) {
                Ok(r) => all.extend(r),
                Err(e) => bad.push(format!("{e:#}")),
            }
        }
        (Rules(all), bad)
    }

    /// The shortest part of `path` that stays here: the folder that is not on the server, or the file itself.
    /// `names` gives the names in a folder of the drive. It is only asked if a rule needs it.
    pub fn stays<'a>(&self, path: &'a str, dir: bool, names: &dyn Fn(&str) -> Vec<String>) -> Option<&'a str> {
        let ends = path.match_indices('/').map(|(i, _)| (i, true)).chain([(path.len(), dir)]);
        ends.map(|(end, dir)| (&path[..end], dir)).find(|(p, dir)| !p.is_empty() && self.hits(p, *dir, names)).map(|(p, _)| p)
    }

    fn hits(&self, path: &str, dir: bool, names: &dyn Fn(&str) -> Vec<String>) -> bool {
        let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
        let any = |at: &str, of: &[GlobMatcher]| names(at).iter().any(|n| of.iter().any(|g| g.is_match(n)));
        self.0
            .iter()
            .rev()
            .filter(|r| (dir || !r.dir) && r.what.is_match(if r.whole { path } else { name }))
            .find(|r| match &r.when {
                When::Always => true,
                When::Beside(of) => any(parent, of),
                When::With(of) => dir && any(path, of),
            })
            .is_some_and(|r| !r.not)
    }

    /// A folder at `path` gets something with the name `new` in it. Does the folder then stay here?
    pub fn turns(&self, path: &str, new: &str) -> bool {
        let new = |at: &str| if at == path { vec![new.to_string()] } else { vec![] };
        !path.is_empty() && self.0.iter().any(|r| matches!(r.when, When::With(_))) && self.hits(path, true, &new) && !self.hits(path, true, &|_| vec![])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stays<'a>(r: &Rules, p: &'a str, dir: bool, there: &[&str]) -> Option<&'a str> {
        r.stays(p, dir, &|at| there.iter().filter_map(|t| {
            let (d, n) = t.rsplit_once('/').unwrap_or(("", t));
            (d == at).then(|| n.to_string())
        }).collect())
    }

    #[test]
    fn the_normal_rules_know_projects_and_leave_other_folders() {
        let (r, bad) = Rules::new(&[NORMAL]);
        assert_eq!(bad, Vec::<String>::new());
        assert_eq!(stays(&r, "Projects/web/node_modules/a/b.js", false, &[]), Some("Projects/web/node_modules"));
        assert_eq!(stays(&r, "Node_Modules", true, &[]), Some("Node_Modules"));
        // A file with the name of a folder is a normal file.
        assert_eq!(stays(&r, "node_modules", false, &[]), None);
        assert_eq!(stays(&r, "Photos/target/1.jpg", false, &["Photos/plan.txt"]), None);
        assert_eq!(stays(&r, "app/target/debug/x", false, &["app/Cargo.toml"]), Some("app/target"));
        assert_eq!(stays(&r, "app/target", true, &["app/pom.xml"]), Some("app/target"));
        // The project file must be beside it, not higher.
        assert_eq!(stays(&r, "app/data/target", true, &["app/Cargo.toml"]), None);
        assert_eq!(stays(&r, "game/obj/x.dll", false, &["game/Game.csproj"]), Some("game/obj"));
        assert_eq!(stays(&r, "Lightroom/Catalog.lrcat", false, &[]), None);
        // Git projects go to the server until the user selects the line.
        assert_eq!(stays(&r, "app/src/main.rs", false, &["app/.git"]), None);
        assert!(!r.turns("app", ".git"));
        let on = with_git(NORMAL, true);
        assert!(Rules::new(&[&on]).0.turns("app", ".git"));
        assert_eq!(with_git(&on, false), NORMAL);
        assert!(Rules::new(&[&with_git("x/", true)]).0.turns("app", ".git"));
    }

    #[test]
    fn the_file_of_a_drive_is_stronger() {
        let (r, bad) = Rules::new(&[NORMAL, "!node_modules/\n/Scratch/\nMy Cache/\n*.iso\nVMs/*/disk.img\n*/ with .git\n[z-a]\n"]);
        assert_eq!(bad.len(), 1, "{bad:?}");
        assert_eq!(stays(&r, "a/node_modules/x", false, &[]), None);
        assert_eq!(stays(&r, "Scratch/x", false, &[]), Some("Scratch"));
        assert_eq!(stays(&r, "a/Scratch/x", false, &[]), None);
        assert_eq!(stays(&r, "a/My Cache/x", false, &[]), Some("a/My Cache"));
        assert_eq!(stays(&r, "a/b.ISO", false, &[]), Some("a/b.ISO"));
        assert_eq!(stays(&r, "VMs/w/disk.img", false, &[]), Some("VMs/w/disk.img"));
        assert_eq!(stays(&r, "code/app/src/main.rs", false, &["code/app/.git"]), Some("code/app"));
        assert!(r.turns("code/app", ".git"));
        assert!(!r.turns("code/app", "src"));
        for p in ["a [1]/node_modules", "x/b if c/node_modules", "#1/{q}/node_modules"] {
            let (r, bad) = Rules::new(&[NORMAL, &exception(p, true)]);
            assert_eq!((bad.len(), stays(&r, p, true, &[]), stays(&r, "z/node_modules", true, &[])), (0, None, Some("z/node_modules")), "{p}");
        }
        // The drive itself is never a project.
        assert!(!r.turns("", ".git"));
    }
}
