//! Reserve the same sibling names on both peers before any transfer.
use super::plan::{decide, pairs, Action};
use crate::model::{Entry, Manifest};
use anyhow::Result;
use std::collections::{BTreeMap, BTreeSet};

pub(super) struct CopyPlan {
    pub name: String,
    pub entry: Entry,
    pub local_exists: bool,
    pub remote_exists: bool,
}

#[derive(Default)]
pub(super) struct Copies {
    pub by_original: BTreeMap<String, CopyPlan>,
    pub reserved: BTreeSet<String>,
    pub additional: usize,
}

// Keep the final extension when possible. Limits are in bytes, even for UTF-8.
fn sibling(path: &str, hash: &str, attempt: usize) -> Option<String> {
    let (parent, name) = path.split_at(path.rfind('/').map_or(0, |i| i + 1));
    let (stem, ext) = name.split_at(name.rfind('.').filter(|&i| i > 0).unwrap_or(name.len()));
    let suffix = if attempt == 1 {
        format!(" (conflict-{})", &hash[..12])
    } else {
        format!(" (conflict-{}-{attempt})", &hash[..12])
    };
    let budget = (4095 - parent.len()).min(255).checked_sub(suffix.len())?;
    let ext = if ext.len() < budget { ext } else { "" };
    let mut end = stem.len().min(budget - ext.len());
    while !stem.is_char_boundary(end) {
        end -= 1;
    }
    Some(format!("{parent}{}{suffix}{ext}", &stem[..end]))
}

pub(super) fn reserve(
    local: &Manifest,
    remote: &Manifest,
    missing: &Entry,
    mut available: impl FnMut(&str) -> Result<bool>,
) -> Result<Copies> {
    let mut copies = Copies::default();
    for (path, here, there) in pairs(local, remote, missing) {
        let (Some(a), Some(b)) = (&here.hash, &there.hash) else {
            continue;
        };
        if a == b || !matches!(decide(here, there), Action::Resolve) {
            continue;
        }
        let hash = a.max(b);
        // Bound the search even if a peer advertises many colliding names.
        for attempt in 1..=100 {
            let Some(name) = sibling(path, hash, attempt) else {
                break;
            };
            let existing = [local.get(&name), remote.get(&name)];
            // Reuse a verified copy from an interrupted round. Different content
            // and deletion records both reserve the old name.
            if copies.reserved.contains(&name)
                || existing
                    .iter()
                    .flatten()
                    .any(|e| e.hash.as_ref() != Some(hash))
                || !available(&name)?
            {
                continue;
            }
            if existing == [None, None] {
                copies.additional += 1;
            }
            copies.reserved.insert(name.clone());
            let mut entry = if a > b { here } else { there }.clone();
            for previous in existing.into_iter().flatten() {
                entry.clock = entry.clock.join(&previous.clock);
            }
            copies.by_original.insert(
                path.to_owned(),
                CopyPlan {
                    name,
                    entry,
                    local_exists: existing[0].is_some(),
                    remote_exists: existing[1].is_some(),
                },
            );
            break;
        }
    }
    Ok(copies)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{files::check_path, model::Clock};

    #[test]
    fn sibling_names_fit_utf8_paths_and_keep_extensions() {
        let hash = "a".repeat(64);
        for (path, expected) in [
            ("docs/.env", "docs/.env (conflict-aaaaaaaaaaaa)"),
            ("x.tar.gz", "x.tar (conflict-aaaaaaaaaaaa).gz"),
            ("notes", "notes (conflict-aaaaaaaaaaaa)"),
        ] {
            assert_eq!(sibling(path, &hash, 1).unwrap(), expected);
        }
        let long = format!("{}.txt", "猫".repeat(83));
        let copy = sibling(&long, &hash, 2).unwrap();
        check_path(&copy).unwrap();
        assert!(copy.starts_with('猫') && copy.ends_with("-2).txt"));
        let deep = format!("{}x", format!("{}/", "a".repeat(254)).repeat(16));
        check_path(&deep).unwrap();
        assert!(sibling(&deep, &hash, 1).is_none());
    }

    #[test]
    fn preserve_tombstones_and_reserve_distinct_truncated_names() -> Result<()> {
        let first = format!("{}1.txt", "a".repeat(240));
        let second = format!("{}2.txt", "a".repeat(240));
        let mut a = Manifest::new();
        let mut b = Manifest::new();
        let hash = "b".repeat(64);
        for name in [&first, &second] {
            a.insert(
                name.clone(),
                Entry {
                    hash: Some("a".repeat(64)),
                    clock: Clock::Pair([1, 0]),
                },
            );
            b.insert(
                name.clone(),
                Entry {
                    hash: Some(hash.clone()),
                    clock: Clock::Pair([0, 1]),
                },
            );
        }
        let deleted = sibling(&first, &hash, 1).unwrap();
        a.insert(
            deleted.clone(),
            Entry {
                hash: None,
                clock: Clock::Pair([1, 0]),
            },
        );
        for (local, remote) in [(&a, &b), (&b, &a)] {
            let copies = reserve(local, remote, &Entry::default(), |_| Ok(true))?;
            assert_eq!(copies.additional, 2);
            assert!(!copies.reserved.contains(&deleted));
            assert_eq!(
                copies.by_original[&first].name,
                sibling(&first, &hash, 2).unwrap()
            );
            assert_eq!(
                copies.by_original[&second].name,
                sibling(&second, &hash, 3).unwrap()
            );
        }
        Ok(())
    }
}
