//! Names that some folders cannot store.
use std::collections::HashMap;

/// How a folder is more restrictive than one on Linux usually is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Limits {
    /// Names that only differ in upper and lower case are the same.
    pub ignores_case: bool,
    /// Windows and its drives refuse some characters, and so does Android's
    /// shared storage.
    pub refuses_characters: bool,
}

impl Limits {
    fn allows(self, name: &str) -> bool {
        !self.refuses_characters
            || if cfg!(windows) {
                allowed(name)
            } else {
                plain(name)
            }
    }
}

fn plain(name: &str) -> bool {
    let refused = |c: char| c < ' ' || r#"<>:"/\|?*"#.contains(c);
    !name.is_empty() && !name.ends_with(['.', ' ']) && !name.contains(refused)
}

/// Whether Windows can store a file or folder with this name and show it everywhere.
pub fn allowed(name: &str) -> bool {
    // These lead to devices, with any extension.
    let stem = name.split('.').next().unwrap_or_default().trim_end();
    let device = ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"]
        .iter()
        .any(|device| stem.eq_ignore_ascii_case(device))
        || stem.split_at_checked(3).is_some_and(|(port, number)| {
            ["COM", "LPT"].iter().any(|p| port.eq_ignore_ascii_case(p))
                && matches!(number.chars().next(), Some('1'..='9' | '¹' | '²' | '³'))
                && number.chars().count() == 1
        });
    !device && plain(name)
}

// Windows compares names one character at a time, in upper case.
fn fold(name: &str) -> String {
    let upper = |c: char| {
        let mut upper = c.to_uppercase();
        match (upper.next(), upper.next()) {
            (Some(single), None) => single,
            _ => c,
        }
    };
    name.chars().map(upper).collect()
}

// The folders that lead to a file, and the file itself.
fn steps(path: &str) -> impl Iterator<Item = &str> {
    let folders = path.match_indices('/').map(|(end, _)| &path[..end]);
    folders.chain([path])
}

/// The new files that a folder cannot store beside the present ones, because of
/// their name or as another one only differs in upper and lower case.
pub fn refused<'a>(
    limits: Limits,
    present: impl Iterator<Item = &'a str>,
    new: impl Iterator<Item = &'a str>,
) -> Vec<&'a str> {
    let mut new = new.peekable();
    if limits == Limits::default() || new.peek().is_none() {
        return Vec::new();
    }
    let mut spelling: HashMap<String, &str> = HashMap::new();
    if limits.ignores_case {
        for step in present.flat_map(steps) {
            spelling.insert(fold(step), step);
        }
    }
    new.filter(|path| {
        let same = |step| spelling.get(&fold(step)).is_none_or(|known| *known == step);
        let fits = path.split('/').all(|name| limits.allows(name)) && steps(path).all(same);
        if fits && limits.ignores_case {
            spelling.extend(steps(path).map(|step| (fold(step), step)));
        }
        !fits
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_gets_no_name_it_would_misread() {
        for name in [
            "", ".", "..", "a.", "a ", "a:b", r"..\a", r"C:\a", "a?", "a*", "a|b", "<a>", "a\"b",
            "a\nb", "con", "NUL.txt", "nul .txt", "Com1", "lpt9.log", "COM²", "conout$",
        ] {
            assert!(!allowed(name), "{name:?}");
        }
        for name in [
            "a",
            ".env",
            "a.b.txt",
            " a",
            "console",
            "COM",
            "COM0",
            "COM10",
            "comma",
            "猫.jpg",
            "co猫",
            "auxiliary.txt",
        ] {
            assert!(allowed(name), "{name:?}");
        }
    }

    #[test]
    fn files_that_differ_only_in_case_do_not_share_a_name() {
        let windows = Limits {
            ignores_case: true,
            refuses_characters: true,
        };
        let with = |limits, present: &[&str], new: &[&'static str]| {
            super::refused(limits, present.iter().copied(), new.iter().copied())
                .into_iter()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        let refused = |present: &[&str], new: &[&'static str]| with(windows, present, new);
        assert!(refused(&["a", "A"], &[]).is_empty());
        assert_eq!(refused(&["readme"], &["README", "b"]), ["README"]);
        assert_eq!(refused(&["Dir/a"], &["dir/b", "Dir/b"]), ["dir/b"]);
        assert_eq!(refused(&["Dir"], &["dir/b"]), ["dir/b"]);
        assert_eq!(refused(&[], &["Ä", "ä", "ß", "SS"]), ["ä"]);
        assert_eq!(refused(&[], &["a/b:c", "a/b"]), ["a/b:c"]);
        assert!(with(Limits::default(), &["a"], &["A", "b:c"]).is_empty());
        let characters = Limits {
            refuses_characters: true,
            ..Limits::default()
        };
        assert_eq!(with(characters, &["a"], &["A", "b:c"]), ["b:c"]);
    }
}
