//! Value types used by the sync planner. Connection direction is independent of profile role.
use anyhow::{Context, Result};
use data_encoding::HEXLOWER;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const MAX_PATHS: usize = 100_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionSide {
    Responder,
    Initiator,
}
#[derive(Clone, Copy)]
pub enum VersionSource<'a> {
    Pair(ConnectionSide),
    Group(&'a str),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Clock {
    Pair([u64; 2]),
    Group(BTreeMap<String, u64>),
}

impl Default for Clock {
    fn default() -> Self {
        Self::Pair([0, 0])
    }
}

impl Clock {
    pub fn empty(source: VersionSource<'_>) -> Self {
        if matches!(source, VersionSource::Group(_)) {
            Self::Group(BTreeMap::new())
        } else {
            Self::default()
        }
    }

    pub fn tick(&mut self, source: VersionSource<'_>) -> Result<()> {
        let count = match (self, source) {
            (Self::Pair(v), VersionSource::Pair(side)) => {
                &mut v[usize::from(side == ConnectionSide::Initiator)]
            }
            (Self::Group(v), VersionSource::Group(id)) => v.entry(id.to_owned()).or_default(),
            _ => anyhow::bail!("unexpected clock format"),
        };
        *count = count.checked_add(1).context("version overflow")?;
        Ok(())
    }

    pub fn join(&self, other: &Self) -> Self {
        match (self, other) {
            (Self::Pair(a), Self::Pair(b)) => Self::Pair([a[0].max(b[0]), a[1].max(b[1])]),
            (Self::Group(a), Self::Group(b)) => {
                let mut joined = a.clone();
                for (id, value) in b {
                    let current = joined.entry(id.clone()).or_default();
                    *current = (*current).max(*value);
                }
                Self::Group(joined)
            }
            _ => unreachable!("manifest clocks use the negotiated format"),
        }
    }

    pub fn valid(&self, group: bool) -> bool {
        match self {
            Self::Group(v) => {
                group && !v.is_empty() && v.iter().all(|(id, n)| *n > 0 && valid_hash(id))
            }
            Self::Pair(v) => !group && *v != [0, 0],
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub clock: Clock,
    pub hash: Option<String>,
}
pub type Manifest = BTreeMap<String, Entry>;
pub fn valid_hash(hash: &str) -> bool {
    hash.len() == 64 && HEXLOWER.decode(hash.as_bytes()).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn both_clock_formats_form_a_join_semilattice() {
        let pairs = [[1, 4], [2, 2], [5, 1]];
        for clocks in [
            pairs.map(Clock::Pair),
            pairs.map(|[a, b]| Clock::Group([("a".into(), a), ("b".into(), b)].into())),
        ] {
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
}
