//! Files with two versions: how the second one is named, and what became of the choice.
use crate::model::{Digest, Manifest};
use serde::{Deserialize, Serialize};

const MARK: &str = " (conflict from ";
const MAX_DEVICE: usize = 60;

/// A file that was edited on two devices, for as long as both versions exist.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Choice {
    /// The version that kept the name.
    pub path: String,
    /// The version beside it.
    pub copy: String,
    /// Where the copy was edited, as far as that is known.
    pub device: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Keep {
    Original,
    Copy,
    Both,
}

// Splits off the folder and the final extension.
fn parts(path: &str) -> (&str, &str, &str) {
    let (folder, name) = path.split_at(path.rfind('/').map_or(0, |i| i + 1));
    let (stem, ext) = name.split_at(name.rfind('.').filter(|&i| i > 0).unwrap_or(name.len()));
    (folder, stem, ext)
}

fn cut(text: &str, max: usize) -> &str {
    let mut end = text.len().min(max);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// The name for the second version of a file. Keeps the extension when
/// possible. Limits are in bytes, even for UTF-8.
pub fn sibling(path: &str, device: &str, hash: Digest, attempt: usize) -> Option<String> {
    let (folder, stem, ext) = parts(path);
    // Android's shared storage refuses more characters than Linux.
    let device = device.replace(|c: char| c.is_control() || r#"/\:*?"<>|"#.contains(c), "-");
    let (device, hash) = (cut(&device, MAX_DEVICE), &hash.to_string()[..4]);
    let suffix = match attempt {
        1 => format!("{MARK}{device}, {hash})"),
        _ => format!("{MARK}{device}, {hash}-{attempt})"),
    };
    let budget = (4095 - folder.len()).min(255).checked_sub(suffix.len())?;
    let ext = if ext.len() < budget { ext } else { "" };
    let stem = cut(stem, budget - ext.len());
    Some(format!("{folder}{stem}{suffix}{ext}"))
}

impl Choice {
    /// Recognizes the path of a second version. A name that had to be shortened
    /// does not lead back to its original.
    pub fn parse(copy: &str) -> Option<Self> {
        let (folder, name) = copy.split_at(copy.rfind('/').map_or(0, |i| i + 1));
        let (stem, rest) = name.rsplit_once(MARK)?;
        // The name of the device and the extension can contain parentheses too.
        rest.match_indices(')').find_map(|(end, _)| {
            let ext = &rest[end + 1..];
            let (device, tag) = rest[..end].rsplit_once(", ")?;
            let (hash, attempt) = tag.split_once('-').unwrap_or((tag, "1"));
            let valid = (ext.is_empty() || ext.starts_with('.'))
                && hash.len() == 4
                && hash.bytes().all(|b| b.is_ascii_hexdigit())
                && attempt.parse::<usize>().is_ok();
            valid.then(|| Self {
                path: format!("{folder}{stem}{ext}"),
                copy: copy.to_owned(),
                device: device.to_owned(),
            })
        })
    }

    /// An ordinary name for the copy of a user who wants both.
    pub fn separate(&self, attempt: usize) -> String {
        let (folder, stem, ext) = parts(&self.path);
        let device = &self.device;
        match attempt {
            1 => format!("{folder}{stem} ({device}){ext}"),
            _ => format!("{folder}{stem} ({device} {attempt}){ext}"),
        }
    }
}

/// The choices that are still open.
pub fn open(index: &Manifest) -> Vec<Choice> {
    let exists = |path: &str| index.get(path).is_some_and(|entry| entry.file.is_some());
    let copies = index.keys().filter_map(|path| Choice::parse(path));
    copies
        .filter(|choice| exists(&choice.copy) && exists(&choice.path))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        files::check_path,
        model::{entry, hash},
    };

    #[test]
    fn second_versions_are_named_after_their_device_and_lead_back() {
        let digits = format!("\"{}\"", "ab12".repeat(8));
        let hash = serde_json::from_str(&digits).unwrap();
        for (path, device, attempt, expected) in [
            (
                "docs/.env",
                "Pixel 8",
                1,
                "docs/.env (conflict from Pixel 8, ab12)",
            ),
            (
                "x.tar.gz",
                "Jo's (old), PC",
                1,
                "x.tar (conflict from Jo's (old), PC, ab12).gz",
            ),
            ("notes", "a/b:c", 3, "notes (conflict from a-b-c, ab12-3)"),
            ("a.b)c", "PC", 1, "a (conflict from PC, ab12).b)c"),
        ] {
            let copy = sibling(path, device, hash, attempt).unwrap();
            assert_eq!(copy, expected);
            let choice = Choice::parse(&copy).unwrap();
            assert_eq!((&*choice.path, &choice.copy), (path, &copy));
            assert_eq!(choice.device, device.replace(['/', ':'], "-"));
        }
        for other in [
            "notes",
            "a (conflict from PC).txt",
            "a (conflict from PC, ab1x).txt",
        ] {
            assert_eq!(Choice::parse(other), None, "{other}");
        }
        let choice = Choice::parse("docs/a (conflict from PC, ab12).txt").unwrap();
        assert_eq!(choice.separate(1), "docs/a (PC).txt");
        assert_eq!(choice.separate(2), "docs/a (PC 2).txt");
    }

    #[test]
    fn long_names_fit() {
        let hash = hash('a');
        let long = format!("{}.txt", "猫".repeat(83));
        let copy = sibling(&long, &"é".repeat(64), hash, 2).unwrap();
        check_path(&copy).unwrap();
        assert!(copy.starts_with('猫') && copy.ends_with(", aaaa-2).txt"));
        let deep = format!("{}x", format!("{}/", "a".repeat(254)).repeat(16));
        check_path(&deep).unwrap();
        assert!(sibling(&deep, "PC", hash, 1).is_none());
    }

    #[test]
    fn a_choice_is_open_while_both_versions_exist() {
        let copy = "a (conflict from PC, ab12)".to_owned();
        let file = |exists: bool| entry(&[("x", 1)], exists.then_some(hash('0')));
        let mut index = Manifest::from([("a".to_owned(), file(true)), (copy.clone(), file(true))]);
        assert_eq!(open(&index), [Choice::parse(&copy).unwrap()]);
        for path in ["a", &copy] {
            index.insert(path.to_owned(), file(false));
            assert_eq!(open(&index), []);
            index.insert(path.to_owned(), file(true));
        }
    }
}
