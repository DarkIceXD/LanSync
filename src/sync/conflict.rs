//! Reserve the same sibling names on both peers before any transfer.
use super::{
    manifest::Remote,
    plan::{Action, decide},
};
use crate::{
    choice::sibling,
    control::Reason,
    model::{Clock, Entry, Manifest},
};
use anyhow::Result;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, PartialEq)]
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
    /// The files for whose second version no name is left.
    pub nameless: Vec<String>,
}

pub(super) fn reserve(
    local: &Manifest,
    remote: &Remote,
    // The paths that this round leaves alone.
    skipped: &BTreeMap<String, Reason>,
    // Names the device behind the first clock, which is ours or the peer's. Both
    // peers have to come to the same name.
    origin: impl Fn(&Clock, &Clock, bool) -> String,
    mut available: impl FnMut(&str) -> Result<bool>,
) -> Result<Copies> {
    let mut copies = Copies::default();
    for (path, here, there) in remote.pairs(local) {
        let (Some(a), Some(b)) = (here.hash(), there.hash()) else {
            continue;
        };
        if decide(here, there) != Action::Resolve || skipped.contains_key(path) {
            continue;
        }
        let hash = a.max(b);
        let device = if a > b {
            origin(&here.clock, &there.clock, true)
        } else {
            origin(&there.clock, &here.clock, false)
        };
        // Bound the search even if a peer advertises many colliding names.
        for attempt in 1..=100 {
            let Some(name) = sibling(path, &device, hash, attempt) else {
                break;
            };
            let existing = [local.get(&name), remote.get(local, &name)];
            // Reuse a verified copy from an interrupted round. Different content
            // and deletion records both reserve the old name.
            if copies.reserved.contains(&name)
                || skipped.contains_key(&name)
                || existing.iter().flatten().any(|e| e.hash() != Some(hash))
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
        if !copies.by_original.contains_key(path) {
            copies.nameless.push(path.to_owned());
        }
    }
    Ok(copies)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{entry, hash};

    #[test]
    fn preserve_tombstones_and_reserve_distinct_truncated_names() -> Result<()> {
        let first = format!("{}1.txt", "a".repeat(240));
        let second = format!("{}2.txt", "a".repeat(240));
        let mut a = Manifest::new();
        let mut b = Manifest::new();
        let later = hash('b');
        for name in [&first, &second] {
            a.insert(name.clone(), entry(&[("a", 1)], Some(hash('a'))));
            b.insert(name.clone(), entry(&[("b", 1)], Some(later)));
        }
        let deleted = sibling(&first, "PC", later, 1).unwrap();
        a.insert(deleted.clone(), entry(&[("a", 1)], None));
        for (local, remote) in [(&a, &b), (&b, &a)] {
            let copies = reserve(
                local,
                &Remote::new(remote.clone()),
                &BTreeMap::new(),
                |_, _, _| "PC".into(),
                |_| Ok(true),
            )?;
            assert_eq!(copies.additional, 2);
            assert!(!copies.reserved.contains(&deleted));
            assert_eq!(
                copies.by_original[&first].name,
                sibling(&first, "PC", later, 2).unwrap()
            );
            assert_eq!(
                copies.by_original[&second].name,
                sibling(&second, "PC", later, 3).unwrap()
            );
        }
        Ok(())
    }
}
