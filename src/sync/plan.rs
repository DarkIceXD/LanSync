//! Pure reconciliation. Neither a channel nor filesystem handles belong here.
use crate::model::{Clock, Entry, Manifest, VersionSource, MAX_PATHS};
use anyhow::{ensure, Result};
use std::collections::BTreeMap;

pub(super) struct Snapshot {
    pub index: Manifest,
    pub changed: bool,
}

// The caller has verified absences against the open root. A recreated root lost
// its local copies, so peers must be allowed to supply them again.
pub(super) fn snapshot(
    mut index: Manifest,
    found: BTreeMap<String, String>,
    recovering: bool,
    source: VersionSource<'_>,
) -> Result<Snapshot> {
    let mut changed = false;
    if recovering {
        let before = index.len();
        index.retain(|path, entry| entry.hash.is_none() || found.contains_key(path));
        changed = index.len() != before;
    } else {
        for (path, entry) in &mut index {
            if entry.hash.is_some() && !found.contains_key(path) {
                entry.hash = None;
                entry.clock.tick(source)?;
                changed = true;
            }
        }
    }
    for (path, hash) in found {
        let entry = index.entry(path).or_insert_with(|| Entry {
            clock: Clock::empty(source),
            hash: None,
        });
        if entry.hash.as_ref() != Some(&hash) {
            entry.hash = Some(hash);
            entry.clock.tick(source)?;
            changed = true;
        }
    }
    ensure!(
        index.len() <= MAX_PATHS,
        "file history exceeds {MAX_PATHS} paths"
    );
    Ok(Snapshot { index, changed })
}

#[derive(Debug, PartialEq)]
pub(super) enum Action {
    Nothing,
    Merge(Clock),
    Send,
    Receive,
    Conflict(&'static str),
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
        _ => Action::Conflict("both devices changed this path independently"),
    }
}

// Both peers walk the same lexical order without allocating a union or action list.
pub(super) fn pairs<'a>(
    local: &'a Manifest,
    remote: &'a Manifest,
    missing: &'a Entry,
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
            .map_or(missing, |(_, v)| v);
        let r = right
            .next_if(|(p, _)| *p == path)
            .map_or(missing, |(_, v)| v);
        Some((path.as_str(), l, r))
    })
}

// Count every distinct path, including tombstones and the existing group on enrollment.
pub(super) fn projected_size(
    index: &Manifest,
    remote: &Manifest,
    enrollment: Option<&Manifest>,
) -> usize {
    let base = enrollment.unwrap_or(index);
    let additional = enrollment.map_or(0, |group| {
        index.keys().filter(|p| !group.contains_key(*p)).count()
    });
    base.len()
        + additional
        + remote
            .keys()
            .filter(|path| {
                !index.contains_key(*path)
                    && enrollment.is_none_or(|group| !group.contains_key(*path))
            })
            .count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ConnectionSide::Responder;
    fn manifest(paths: &[&str]) -> Manifest {
        paths
            .iter()
            .map(|p| {
                (
                    p.to_string(),
                    Entry {
                        clock: Clock::Pair([1, 0]),
                        hash: None,
                    },
                )
            })
            .collect()
    }
    #[test]
    fn preflight_counts_paths_and_enrollment_once() {
        let index = manifest(&["local", "both"]);
        let remote = manifest(&["both", "new"]);
        let size = projected_size(&index, &remote, None);
        assert_eq!(size, 3);
        assert!(super::super::check_capacity(size, 2, 3).is_ok());
        assert!(super::super::check_capacity(size, 2, 2).is_err());
        assert!(super::super::check_capacity(2, size, 2).is_err());
        let group = manifest(&["prior", "both", "new"]);
        assert_eq!(projected_size(&index, &remote, Some(&group)), 4);
    }

    #[test]
    fn merge_walk_visits_each_path_once_in_either_direction() {
        let a = manifest(&["a", "b", "d"]);
        let b = manifest(&["b", "c", "d", "e"]);
        let absent = Entry::default();
        for (local, remote) in [(&a, &b), (&b, &a)] {
            let paths: Vec<_> = pairs(local, remote, &absent)
                .map(|(p, l, r)| {
                    assert_eq!(l, local.get(p).unwrap_or(&absent));
                    assert_eq!(r, remote.get(p).unwrap_or(&absent));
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
            snapshot(
                before.clone(),
                BTreeMap::new(),
                recovering,
                VersionSource::Pair(Responder),
            )
            .unwrap()
        };
        let intact = observe(false);
        assert_eq!(intact.index["live"].clock, Clock::Pair([2, 0]));
        assert!(intact.index["live"].hash.is_none());
        let restored = observe(true);
        assert!(!restored.index.contains_key("live"));
        assert_eq!(restored.index["deleted"], before["deleted"]);
    }

    #[test]
    fn edits_and_deletes_have_symmetric_decisions() {
        for group in [false, true] {
            let entry = |pair: [u64; 2], hash: Option<&str>| Entry {
                clock: if group {
                    Clock::Group(
                        pair.iter()
                            .enumerate()
                            .filter(|(_, n)| **n != 0)
                            .map(|(i, n)| (i.to_string(), *n))
                            .collect(),
                    )
                } else {
                    Clock::Pair(pair)
                },
                hash: hash.map(str::to_owned),
            };
            let base = entry([1, 0], Some("old"));
            let edit = entry([2, 0], Some("edit"));
            let deleted = entry([1, 1], None);
            let absent = entry([0, 0], None);
            for (newer, older) in [(&edit, &base), (&deleted, &base), (&base, &absent)] {
                assert_eq!(decide(newer, older), Action::Send);
                assert_eq!(decide(older, newer), Action::Receive);
            }
            assert!(matches!(decide(&edit, &deleted), Action::Conflict(_)));
            assert_eq!(
                decide(&deleted, &absent),
                Action::Merge(deleted.clock.clone())
            );
            let same = entry([1, 1], Some("edit"));
            assert_eq!(
                decide(&edit, &same),
                Action::Merge(edit.clock.join(&same.clock))
            );
        }
    }
}
