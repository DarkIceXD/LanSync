//! Reserve the same sibling names on both peers before any transfer.
use super::plan::{Action, decide, pairs};
use crate::{
    choice::sibling,
    model::{Clock, Entry, Manifest},
};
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

pub(super) fn reserve(
    local: &Manifest,
    remote: &Manifest,
    // Names the device behind the first clock, which is ours or the peer's. Both
    // peers have to come to the same name.
    origin: impl Fn(&Clock, &Clock, bool) -> String,
    mut available: impl FnMut(&str) -> Result<bool>,
) -> Result<Copies> {
    let mut copies = Copies::default();
    for (path, here, there) in pairs(local, remote) {
        let (Some(a), Some(b)) = (&here.hash, &there.hash) else {
            continue;
        };
        if a == b || !matches!(decide(here, there), Action::Resolve) {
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
    use crate::model::entry;

    #[test]
    fn preserve_tombstones_and_reserve_distinct_truncated_names() -> Result<()> {
        let first = format!("{}1.txt", "a".repeat(240));
        let second = format!("{}2.txt", "a".repeat(240));
        let mut a = Manifest::new();
        let mut b = Manifest::new();
        let hash = "b".repeat(32);
        for name in [&first, &second] {
            a.insert(name.clone(), entry(&[("a", 1)], Some(&"a".repeat(32))));
            b.insert(name.clone(), entry(&[("b", 1)], Some(&hash)));
        }
        let deleted = sibling(&first, "PC", &hash, 1).unwrap();
        a.insert(deleted.clone(), entry(&[("a", 1)], None));
        for (local, remote) in [(&a, &b), (&b, &a)] {
            let copies = reserve(local, remote, |_, _, _| "PC".into(), |_| Ok(true))?;
            assert_eq!(copies.additional, 2);
            assert!(!copies.reserved.contains(&deleted));
            assert_eq!(
                copies.by_original[&first].name,
                sibling(&first, "PC", &hash, 2).unwrap()
            );
            assert_eq!(
                copies.by_original[&second].name,
                sibling(&second, "PC", &hash, 3).unwrap()
            );
        }
        Ok(())
    }
}
