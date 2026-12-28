//! Pure reconciliation. Neither a channel nor filesystem handles belong here.
use super::{
    conflict::{Copies, CopyPlan},
    manifest::Remote,
};
use crate::{
    control::Reason,
    files::LARGE,
    model::{Author, Content, Digest, Entry, MAX_DELETED, MISSING, Manifest, now},
};
use anyhow::Result;
use std::collections::BTreeMap;

// The caller has verified absences against the open root. A recreated root lost
// its local copies, so peers must be allowed to supply them again. What it has
// instead is no edit of the version on record. Also returns the changed paths.
pub(super) fn observe(
    mut index: Manifest,
    found: BTreeMap<String, Content>,
    recovering: bool,
    device: Author,
) -> Result<(Manifest, Vec<String>)> {
    let mut changed = Vec::new();
    if recovering {
        index.retain(|path, entry| {
            let same = entry.file.is_none() || entry.file.as_ref() == found.get(path);
            if !same {
                changed.push(path.clone());
            }
            same
        });
    } else {
        for (path, entry) in &mut index {
            if entry.file.is_some() && !found.contains_key(path) {
                entry.file = None;
                entry.deleted = now();
                entry.clock.tick(device)?;
                changed.push(path.clone());
            }
        }
    }
    for (path, file) in found {
        if index
            .get(&path)
            .is_some_and(|entry| entry.file == Some(file))
        {
            continue;
        }
        changed.push(path.clone());
        let entry = index.entry(path).or_default();
        entry.file = Some(file);
        entry.deleted = 0;
        entry.clock.tick(device)?;
    }
    changed.extend(forget(&mut index, MAX_DELETED));
    Ok((index, changed))
}

// Deletions only matter to devices that still have the file. The older one is,
// the less likely that is. All devices forget the same ones. Returns their paths.
fn forget(index: &mut Manifest, limit: usize) -> Vec<String> {
    let deleted = index.iter().filter(|(_, entry)| entry.file.is_none());
    let mut deleted: Vec<_> = deleted.map(|(path, e)| (e.deleted, path.clone())).collect();
    let excess = deleted.len().saturating_sub(limit);
    if excess == 0 {
        return Vec::new();
    }
    deleted.sort_unstable();
    deleted.truncate(excess);
    let forgotten: Vec<_> = deleted.into_iter().map(|(_, path)| path).collect();
    for path in &forgotten {
        index.remove(path);
    }
    forgotten
}

#[derive(Debug, PartialEq)]
pub(super) enum Action {
    Nothing,
    Merge(Entry),
    Send,
    Receive,
    Resolve,
}

pub(super) fn decide(local: &Entry, remote: &Entry) -> Action {
    if local == remote {
        return Action::Nothing;
    }
    if local.hash() == remote.hash() {
        return Action::Merge(local.merge(remote));
    }
    let joined = local.clock.join(&remote.clock);
    match (joined == local.clock, joined == remote.clock) {
        (true, false) => Action::Send,
        (false, true) => Action::Receive,
        _ => Action::Resolve,
    }
}

// Both peers walk the same lexical order without allocating a union or action list.
pub(super) fn pairs<'a>(
    local: impl IntoIterator<Item = (&'a String, &'a Entry)>,
    remote: impl IntoIterator<Item = (&'a String, &'a Entry)>,
) -> impl Iterator<Item = (&'a str, &'a Entry, &'a Entry)> {
    let mut left = local.into_iter().peekable();
    let mut right = remote.into_iter().peekable();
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

/// How many files this device has after the round, at most.
pub(super) fn projected_size(index: &Manifest, remote: &Remote, copies: usize) -> usize {
    let present = index.values().filter(|entry| entry.file.is_some()).count();
    let new = remote
        .pairs(index)
        .filter(|(_, here, there)| here.file.is_none() && there.file.is_some());
    present + new.count() + copies
}

/// A version that one device passes on to the other.
#[derive(Debug, PartialEq)]
pub(super) struct Item<'a> {
    pub path: &'a str,
    pub entry: Entry,
    /// Where the sender has the content. Only differs for second versions.
    pub from: &'a str,
    /// What the receiver has in its place.
    pub former: Option<Digest>,
    /// The second version that the receiver makes of that.
    pub copy: Option<&'a CopyPlan>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Way {
    Out,
    In,
}

/// Two versions that need more than one step, each only after the one before.
pub(super) struct Conflict<'a> {
    pub path: &'a str,
    pub entry: Entry,
    pub copy: Option<&'a CopyPlan>,
    /// Whether the version of this device keeps the name.
    pub keep_local: bool,
    pub steps: Vec<(Way, Item<'a>)>,
}

/// What the devices do in a round. Both come to the same plan by themselves, so
/// they need not tell each other what comes next.
#[derive(Default)]
pub(super) struct Plan<'a> {
    pub merges: Manifest,
    /// Deletions make room for files, and for names that only differ in case.
    pub deletions: [Vec<Item<'a>>; 2],
    pub files: [Vec<Item<'a>>; 2],
    pub conflicts: Vec<Conflict<'a>>,
}

impl<'a> Plan<'a> {
    pub fn new(
        index: &'a Manifest,
        remote: &'a Remote,
        refused: &BTreeMap<String, Reason>,
        copies: &'a Copies,
    ) -> Self {
        let mut plan = Self::default();
        for (path, here, there) in remote.pairs(index) {
            if refused.contains_key(path) || copies.reserved.contains(path) {
                continue; // A copy is reconciled with its original.
            }
            let (way, entry, former) = match decide(here, there) {
                Action::Nothing => continue,
                Action::Merge(entry) => {
                    if entry != *here {
                        plan.merges.insert(path.to_owned(), entry);
                    }
                    continue;
                }
                Action::Resolve => {
                    plan.conflicts.extend(resolve(path, here, there, copies));
                    continue;
                }
                Action::Send => (Way::Out, here, there.hash()),
                Action::Receive => (Way::In, there, here.hash()),
            };
            let items = match entry.file {
                Some(_) => &mut plan.files,
                None => &mut plan.deletions,
            };
            items[way as usize].push(Item {
                path,
                entry: entry.clone(),
                from: path,
                former,
                copy: None,
            });
        }
        plan
    }

    /// All files whose content goes this way if none of them change.
    pub fn transfers(&self, way: Way) -> impl Iterator<Item = &Item<'a>> {
        let steps = self.conflicts.iter().flat_map(|conflict| &conflict.steps);
        let steps = steps.filter(move |(other, _)| *other == way);
        self.files[way as usize]
            .iter()
            .chain(steps.map(|(_, item)| item))
    }
}

// The smaller digest keeps the original name. An edit beats a concurrent
// deletion. Neither rule depends on connection direction or wall time.
fn resolve<'a>(
    path: &'a str,
    here: &Entry,
    there: &Entry,
    copies: &'a Copies,
) -> Option<Conflict<'a>> {
    let copy = copies.by_original.get(path);
    let both = here.file.is_some() && there.file.is_some();
    if both && copy.is_none() {
        return None; // Without a name for the second version, both stay as they are.
    }
    let keep_local = there.file.is_none() || (here.file.is_some() && here.hash() < there.hash());
    let (kept, lost, ways) = match keep_local {
        true => (here, there, [Way::In, Way::Out]),
        false => (there, here, [Way::Out, Way::In]),
    };
    let entry = Entry {
        clock: here.clock.join(&there.clock),
        ..kept.clone()
    };
    let item = |path, entry: &Entry, former, copy| Item {
        path,
        entry: entry.clone(),
        from: path,
        former,
        copy,
    };
    let mut steps = Vec::new();
    let mut second = None;
    if let Some(copy) = copy {
        let (keeper, other) = match keep_local {
            true => (copy.local_exists, copy.remote_exists),
            false => (copy.remote_exists, copy.local_exists),
        };
        // First put the second version on the device that keeps the original
        // name. Only after its receipt may it replace the other original.
        if !keeper {
            let step = Item {
                from: path,
                ..item(copy.name.as_str(), &copy.entry, None, None)
            };
            steps.push((ways[0], step));
        }
        second = (!other).then_some(copy);
    }
    steps.push((ways[1], item(path, &entry, lost.hash(), second)));
    Some(Conflict {
        path,
        entry,
        copy,
        keep_local,
        steps,
    })
}

/// Groups items that one receipt covers. A large file is a group of its own or
/// ends one.
pub(super) fn batches<'a, 'b>(items: &'b [Item<'a>]) -> impl Iterator<Item = &'b [Item<'a>]> {
    const COUNT: usize = 128;
    let mut rest = items;
    std::iter::from_fn(move || {
        let mut size = 0;
        let end = rest.iter().take(COUNT).position(|item| {
            size += item.entry.size();
            size >= LARGE
        });
        let end = end.map_or(rest.len().min(COUNT), |last| last + 1);
        let batch;
        (batch, rest) = rest.split_at(end);
        (!batch.is_empty()).then_some(batch)
    })
}

#[cfg(test)]
mod tests {
    use super::{
        super::{check_capacity, conflict::reserve},
        *,
    };
    use crate::model::{MAX_FILES, author, entry, hash};

    fn manifest(paths: &[&str]) -> Manifest {
        paths
            .iter()
            .map(|path| (path.to_string(), entry(&[("a", 1)], None)))
            .collect()
    }

    #[test]
    fn preflight_counts_each_file_once() {
        let file = entry(&[("a", 1)], Some(hash('a')));
        let mut here = manifest(&["deleted", "returns"]);
        for path in ["local", "both"] {
            here.insert(path.into(), file.clone());
        }
        let mut there = manifest(&["gone"]);
        for path in ["both", "new", "returns"] {
            there.insert(path.into(), file.clone());
        }
        assert_eq!(projected_size(&here, &Remote::new(there), 1), 5);
        assert!(check_capacity(MAX_FILES, 2).is_ok());
        assert!(check_capacity(2, MAX_FILES + 1).is_err());
        assert!(check_capacity(MAX_FILES + 1, 2).is_err());
    }

    #[test]
    fn the_oldest_deletions_are_forgotten_first() {
        let mut index = manifest(&["a", "b", "c", "d"]);
        index.insert("file".into(), entry(&[("a", 1)], Some(hash('a'))));
        for (path, deleted) in [("a", 3), ("b", 1), ("c", 2), ("d", 2)] {
            index.get_mut(path).unwrap().deleted = deleted;
        }
        assert!(forget(&mut index, 4).is_empty());
        assert_eq!(forget(&mut index, 2), ["b", "c"]);
        assert_eq!(index.keys().collect::<Vec<_>>(), ["a", "d", "file"]);
    }

    #[test]
    fn large_files_do_not_wait_for_others() {
        let item = |size| Item {
            path: "",
            entry: Entry {
                file: Some(Content {
                    hash: hash('a'),
                    size,
                }),
                ..entry(&[("a", 1)], None)
            },
            from: "",
            former: None,
            copy: None,
        };
        let sizes = |items: &[Item]| batches(items).map(<[_]>::len).collect::<Vec<_>>();
        assert!(sizes(&[]).is_empty());
        let small: Vec<_> = (0..300).map(|_| item(1)).collect();
        assert_eq!(sizes(&small), [128, 128, 44]);
        assert_eq!(
            sizes(&[item(1), item(LARGE), item(LARGE + 1), item(0), item(5)]),
            [2, 1, 2]
        );
    }

    #[test]
    fn both_devices_come_to_the_same_plan() -> Result<()> {
        let [small, large] = ['a', 'b'].map(hash);
        let manifest = |device, rows: [(&str, Option<Digest>); 4]| -> Manifest {
            let entry = |hash| entry(&[(device, 1)], hash);
            let rows = rows.into_iter();
            rows.map(|(path, hash)| (path.to_owned(), entry(hash)))
                .collect()
        };
        let mut here = manifest(
            "x",
            [
                ("both", Some(small)),
                ("deleted", Some(small)),
                ("mine", Some(small)),
                ("refused", Some(small)),
            ],
        );
        let there = manifest(
            "y",
            [
                ("both", Some(large)),
                ("deleted", None),
                ("theirs", Some(large)),
                ("refused", None),
            ],
        );
        let refused = BTreeMap::from([("refused".to_owned(), Reason::Changing)]);
        let plan = |local: &Manifest, remote: &Manifest, free| -> Result<[Vec<String>; 2]> {
            let remote = Remote::new(remote.clone());
            let name = |_: &_, _: &_, _| "PC".to_owned();
            let copies = reserve(local, &remote, &refused, name, |_| Ok(free))?;
            let plan = Plan::new(local, &remote, &refused, &copies);
            Ok([Way::Out, Way::In].map(|way| {
                let items = plan.transfers(way);
                items
                    .map(|item| format!("{}:{}", item.from, item.path.len()))
                    .collect()
            }))
        };
        let check = |here: &Manifest, free, expected: [&[&str]; 2]| -> Result<()> {
            let [sent, received] = plan(here, &there, free)?;
            assert_eq!([&sent[..], &received[..]], expected);
            assert_eq!(plan(&there, here, free)?, [received, sent]);
            Ok(())
        };
        let copy = "both (conflict from PC, bbbb)";
        let second = format!("both:{}", copy.len());
        check(
            &here,
            true,
            [&["mine:4", "both:4", "deleted:7"], &["theirs:6", &second]],
        )?;
        // Without a name for the copy, the conflict stays as it is.
        check(&here, false, [&["mine:4", "deleted:7"], &["theirs:6"]])?;
        // An interrupted round already delivered the copy.
        here.insert(copy.into(), entry(&[("y", 1)], Some(large)));
        check(
            &here,
            true,
            [&["mine:4", "both:4", "deleted:7"], &["theirs:6"]],
        )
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
        before.get_mut("live").unwrap().file = entry(&[], Some(hash('a'))).file;
        let observe = |recovering| {
            let (index, changed) =
                observe(before.clone(), BTreeMap::new(), recovering, author("a")).unwrap();
            assert_eq!(changed, ["live"]);
            index
        };
        let deleted = &observe(false)["live"];
        assert_eq!(deleted.clock, entry(&[("a", 2)], None).clock);
        assert!(deleted.file.is_none() && deleted.deleted > 0);
        let restored = observe(true);
        assert!(!restored.contains_key("live"));
        assert_eq!(restored["deleted"], before["deleted"]);
    }

    #[test]
    fn an_older_folder_that_comes_back_has_no_newer_edits() -> Result<()> {
        let version = |digit| entry(&[("a", 5), ("b", 2)], Some(hash(digit)));
        let before: Manifest = [("same", '1'), ("edited", '2'), ("missing", '3')]
            .map(|(path, digit)| (path.to_owned(), version(digit)))
            .into();
        let found = [("same", '1'), ("edited", '9')]
            .map(|(path, digit)| (path.to_owned(), version(digit).file.unwrap()));
        let (index, changed) = observe(before.clone(), found.into(), true, author("new"))?;
        assert_eq!(changed, ["edited", "missing", "edited"]);
        assert_eq!(index["same"], before["same"]);
        assert!(!index.contains_key("missing"));
        assert_eq!(decide(&index["edited"], &before["edited"]), Action::Resolve);
        Ok(())
    }

    #[test]
    fn edits_and_deletes_have_symmetric_decisions() {
        let base = entry(&[("a", 1)], Some(hash('0')));
        let edit = entry(&[("a", 2)], Some(hash('e')));
        let deleted = entry(&[("a", 1), ("b", 1)], None);
        for (newer, older) in [(&edit, &base), (&deleted, &base), (&base, &MISSING)] {
            assert_eq!(decide(newer, older), Action::Send);
            assert_eq!(decide(older, newer), Action::Receive);
        }
        assert_eq!(decide(&edit, &deleted), Action::Resolve);
        assert_eq!(decide(&deleted, &MISSING), Action::Merge(deleted.clone()));
        let same = entry(&[("a", 1), ("b", 1)], Some(hash('e')));
        assert_eq!(
            decide(&edit, &same),
            Action::Merge(entry(&[("a", 2), ("b", 1)], Some(hash('e'))))
        );
    }
}
