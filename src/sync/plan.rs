//! Pure reconciliation. Neither a channel nor filesystem handles belong here.
use crate::model::{Clock, Entry, MAX_PATHS, MISSING, Manifest};
use anyhow::{Result, ensure};
use std::collections::BTreeMap;

// The caller has verified absences against the open root. A recreated root lost
// its local copies, so peers must be allowed to supply them again.
pub(super) fn observe(
    mut index: Manifest,
    found: BTreeMap<String, String>,
    recovering: bool,
    device: &str,
) -> Result<(Manifest, bool)> {
    let mut changed = false;
    if recovering {
        let before = index.len();
        index.retain(|path, entry| entry.hash.is_none() || found.contains_key(path));
        changed = index.len() != before;
    } else {
        for (path, entry) in &mut index {
            if entry.hash.is_some() && !found.contains_key(path) {
                entry.hash = None;
                entry.clock.tick(device)?;
                changed = true;
            }
        }
    }
    for (path, hash) in found {
        let entry = index.entry(path).or_default();
        if entry.hash.as_ref() != Some(&hash) {
            entry.hash = Some(hash);
            entry.clock.tick(device)?;
            changed = true;
        }
    }
    ensure!(
        index.len() <= MAX_PATHS,
        "file history exceeds {MAX_PATHS} paths"
    );
    Ok((index, changed))
}

#[derive(Debug, PartialEq)]
pub(super) enum Action {
    Nothing,
    Merge(Clock),
    Send,
    Receive,
    Resolve,
}

pub(super) fn decide(local: &Entry, remote: &Entry) -> Action {
    if local == remote {
        return Action::Nothing;
    }
    let joined = local.clock.join(&remote.clock);
    if local.hash == remote.hash {
        return Action::Merge(joined);
    }
    match (joined == local.clock, joined == remote.clock) {
        (true, false) => Action::Send,
        (false, true) => Action::Receive,
        _ => Action::Resolve,
    }
}

// Both peers walk the same lexical order without allocating a union or action list.
pub(super) fn pairs<'a>(
    local: &'a Manifest,
    remote: &'a Manifest,
) -> impl Iterator<Item = (&'a str, &'a Entry, &'a Entry)> {
    let mut left = local.iter().peekable();
    let mut right = remote.iter().peekable();
    std::iter::from_fn(move || {
        let path = match (left.peek(), right.peek()) {
            (Some((a, _)), Some((b, _))) => *a.min(b),
            (Some((p, _)), None) | (None, Some((p, _))) => *p,
            (None, None) => return None,
        };
        let l = left
            .next_if(|(p, _)| *p == path)
            .map_or(&MISSING, |(_, v)| v);
        let r = right
            .next_if(|(p, _)| *p == path)
            .map_or(&MISSING, |(_, v)| v);
        Some((path.as_str(), l, r))
    })
}

// Counts every distinct path, including tombstones.
pub(super) fn projected_size(index: &Manifest, remote: &Manifest) -> usize {
    let added = remote.keys().filter(|path| !index.contains_key(*path));
    index.len() + added.count()
}

#[cfg(test)]
mod tests {
    use super::{super::check_capacity, *};
    use crate::model::entry;

    fn manifest(paths: &[&str]) -> Manifest {
        paths
            .iter()
            .map(|path| (path.to_string(), entry(&[("a", 1)], None)))
            .collect()
    }

    #[test]
    fn preflight_counts_each_path_once() {
        let size = projected_size(&manifest(&["local", "both"]), &manifest(&["both", "new"]));
        assert_eq!(size, 3);
        assert!(check_capacity(size, 2, 3).is_ok());
        assert!(check_capacity(size, 2, 2).is_err());
        assert!(check_capacity(2, size, 2).is_err());
    }

    #[test]
    fn merge_walk_visits_each_path_once_in_either_direction() {
        let a = manifest(&["a", "b", "d"]);
        let b = manifest(&["b", "c", "d", "e"]);
        for (local, remote) in [(&a, &b), (&b, &a)] {
            let paths: Vec<_> = pairs(local, remote)
                .map(|(p, l, r)| {
                    assert_eq!(l, local.get(p).unwrap_or(&MISSING));
                    assert_eq!(r, remote.get(p).unwrap_or(&MISSING));
                    p
                })
                .collect();
            assert_eq!(paths, ["a", "b", "c", "d", "e"]);
        }
    }

    #[test]
    fn missing_root_does_not_create_deletions() {
        let mut before = manifest(&["live", "deleted"]);
        before.get_mut("live").unwrap().hash = Some("original".into());
        let observe = |recovering| {
            let (index, changed) =
                observe(before.clone(), BTreeMap::new(), recovering, "a").unwrap();
            assert!(changed);
            index
        };
        assert_eq!(observe(false)["live"], entry(&[("a", 2)], None));
        let restored = observe(true);
        assert!(!restored.contains_key("live"));
        assert_eq!(restored["deleted"], before["deleted"]);
    }

    #[test]
    fn edits_and_deletes_have_symmetric_decisions() {
        let base = entry(&[("a", 1)], Some("old"));
        let edit = entry(&[("a", 2)], Some("edit"));
        let deleted = entry(&[("a", 1), ("b", 1)], None);
        for (newer, older) in [(&edit, &base), (&deleted, &base), (&base, &MISSING)] {
            assert_eq!(decide(newer, older), Action::Send);
            assert_eq!(decide(older, newer), Action::Receive);
        }
        assert_eq!(decide(&edit, &deleted), Action::Resolve);
        assert_eq!(
            decide(&deleted, &MISSING),
            Action::Merge(deleted.clock.clone())
        );
        let same = entry(&[("a", 1), ("b", 1)], Some("edit"));
        assert_eq!(
            decide(&edit, &same),
            Action::Merge(edit.clock.join(&same.clock))
        );
    }
}
