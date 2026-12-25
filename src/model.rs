//! Versions of synced files, as devices store and exchange them.
use anyhow::{Context, Result};
use data_encoding::HEXLOWER;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use xxhash_rust::xxh3::Xxh3;

pub const MAX_PATHS: usize = 100_000;

/// How many changes each device made. Two clocks are concurrent when their
/// join equals neither.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Clock(BTreeMap<String, u64>);

impl Clock {
    pub fn tick(&mut self, device: &str) -> Result<()> {
        let count = self.0.entry(device.to_owned()).or_default();
        *count = count.checked_add(1).context("version overflow")?;
        Ok(())
    }

    pub fn join(&self, other: &Self) -> Self {
        let mut joined = self.clone();
        for (device, count) in &other.0 {
            let current = joined.0.entry(device.clone()).or_default();
            *current = (*current).max(*count);
        }
        joined
    }

    /// The devices with changes that the other clock lacks.
    pub fn ahead(&self, other: &Self) -> impl Iterator<Item = &str> {
        let ahead = |(id, count): &(&String, &u64)| other.0.get(*id) < Some(*count);
        let ids: Vec<_> = self.0.iter().filter(ahead).map(|(id, _)| &**id).collect();
        ids.into_iter()
    }

    pub fn valid(&self) -> bool {
        !self.0.is_empty()
            && self
                .0
                .iter()
                .all(|(id, count)| *count > 0 && valid_hex(id, 64))
    }
}

/// The version of one path. A deleted file has no hash.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub clock: Clock,
    pub hash: Option<String>,
}

/// Stands in for a path that a device has no record of.
pub static MISSING: Entry = Entry {
    clock: Clock(BTreeMap::new()),
    hash: None,
};

pub type Manifest = BTreeMap<String, Entry>;

fn valid_hex(text: &str, len: usize) -> bool {
    text.len() == len && HEXLOWER.decode(text.as_bytes()).is_ok()
}

/// The digest that identifies a file's content. XXH3 is chosen for speed. It
/// rules out accidental collisions, but not files crafted to share a digest.
pub fn digest(content: &Xxh3) -> String {
    format!("{:032x}", content.digest128())
}

pub fn valid_hash(hash: &str) -> bool {
    valid_hex(hash, 32)
}

#[cfg(test)]
pub fn entry(counts: &[(&str, u64)], hash: Option<&str>) -> Entry {
    Entry {
        clock: Clock(counts.iter().map(|(id, n)| (id.to_string(), *n)).collect()),
        hash: hash.map(str::to_owned),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clocks_form_a_join_semilattice() {
        let clocks =
            [[1, 4], [2, 2], [5, 1]].map(|[a, b]| entry(&[("a", a), ("b", b)], None).clock);
        for a in &clocks {
            assert_eq!(&a.join(a), a);
            for b in &clocks {
                assert_eq!(a.join(b), b.join(a));
                for c in &clocks {
                    assert_eq!(a.join(&b.join(c)), a.join(b).join(c));
                }
            }
        }
    }
}
