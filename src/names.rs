//! Names that Linux permits and Windows does not. Each such character becomes one from the
//! private area of Unicode, as WSL and Cygwin do, and changes back on the way to the share.
#![cfg_attr(not(windows), allow(dead_code))]

const BAD: &str = "<>:\"\\|?*";

pub fn to_windows(name: &str) -> String {
    let last = name.chars().count().saturating_sub(1);
    name.chars()
        .enumerate()
        .map(|(i, c)| {
            if (c as u32) < 32 || BAD.contains(c) || (i == last && (c == '.' || c == ' ')) {
                char::from_u32(0xF000 + c as u32).unwrap()
            } else {
                c
            }
        })
        .collect()
}

/// `\a\b` from Windows is `a/b` in the share.
pub fn from_windows(path: &str) -> String {
    path.trim_matches('\\')
        .chars()
        .map(|c| match c as u32 {
            0x5C => '/',
            n @ 0xF000..=0xF07F => {
                let back = char::from_u32(n - 0xF000).unwrap();
                if n < 0xF020 || BAD.contains(back) || back == '.' || back == ' ' { back } else { c }
            }
            _ => c,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn there_and_back() {
        for n in ["a", "a:b", "what?.txt", "back\\slash", "dot.", "space ", "tab\t", "a. b", "ü"] {
            let w = to_windows(n);
            assert!(!w.contains(|c| BAD.contains(c)) && !w.ends_with(['.', ' ']), "{w:?}");
            assert_eq!(from_windows(&format!("\\{w}")), n);
        }
        assert_eq!(from_windows("\\"), "");
        assert_eq!(from_windows("\\a\\b.txt"), "a/b.txt");
    }
}
