//! Versions of synced files, as devices store and exchange them.
use anyhow::{Context, Result};
use data_encoding::HEXLOWER;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error};
use std::{
    collections::BTreeMap,
    fmt,
    time::{SystemTime, UNIX_EPOCH},
};
use xxhash_rust::xxh3::Xxh3;

/// How many files a folder can have.
pub const MAX_FILES: usize = 200_000;
/// How many deletions devices remember. The oldest make room for new ones.
pub const MAX_DELETED: usize = 100_000;

fn from_hex<'de, const LEN: usize, D: Deserializer<'de>>(from: D) -> Result<[u8; LEN], D::Error> {
    let text = String::deserialize(from)?;
    let bytes = HEXLOWER.decode(text.as_bytes()).map_err(D::Error::custom)?;
    bytes
        .try_into()
        .map_err(|_| D::Error::custom("unexpected length"))
}

/// The digest that identifies a file's content. XXH3 is chosen for speed. It
/// rules out accidental collisions, but not files crafted to share a digest.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Digest(u128);

impl Digest {
    pub fn of(content: &Xxh3) -> Self {
        Self(content.digest128())
    }
}

impl fmt::Display for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:032x}", self.0)
    }
}

impl fmt::Debug for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self}")
    }
}

impl Serialize for Digest {
    fn serialize<S: Serializer>(&self, to: S) -> Result<S::Ok, S::Error> {
        to.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Digest {
    fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        from_hex(from).map(|bytes| Self(u128::from_be_bytes(bytes)))
    }
}

/// Stands for a device in the versions of files.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Author([u8; 8]);

impl Author {
    pub fn of(identity: &[u8; 32]) -> Self {
        Self(*identity.first_chunk().expect("a longer identity"))
    }
}

impl Serialize for Author {
    fn serialize<S: Serializer>(&self, to: S) -> Result<S::Ok, S::Error> {
        to.serialize_str(&HEXLOWER.encode(&self.0))
    }
}

impl<'de> Deserialize<'de> for Author {
    fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        from_hex(from).map(Self)
    }
}

/// How many changes each device made, in the order of the devices. Two clocks
/// are concurrent when their join equals neither.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Clock(Vec<(Author, u64)>);

impl Clock {
    fn count(&self, author: Author) -> Result<usize, usize> {
        self.0.binary_search_by_key(&author, |(author, _)| *author)
    }

    pub fn tick(&mut self, author: Author) -> Result<()> {
        match self.count(author) {
            Ok(index) => {
                let count = &mut self.0[index].1;
                *count = count.checked_add(1).context("version overflow")?;
            }
            Err(index) => self.0.insert(index, (author, 1)),
        }
        Ok(())
    }

    pub fn join(&self, other: &Self) -> Self {
        let mut joined = self.clone();
        for &(author, count) in &other.0 {
            match joined.count(author) {
                Ok(index) => joined.0[index].1 = joined.0[index].1.max(count),
                Err(index) => joined.0.insert(index, (author, count)),
            }
        }
        joined
    }

    /// The devices with changes that the other clock lacks.
    pub fn ahead(&self, other: &Self) -> impl Iterator<Item = Author> {
        let known = |author| other.count(author).map_or(0, |index| other.0[index].1);
        let ahead = self
            .0
            .iter()
            .filter(move |(author, count)| known(*author) < *count);
        ahead.map(|(author, _)| *author)
    }

    pub fn valid(&self) -> bool {
        !self.0.is_empty()
            && self.0.iter().all(|(_, count)| *count > 0)
            && self.0.is_sorted_by(|(a, _), (b, _)| a < b)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Content {
    pub hash: Digest,
    pub size: u64,
}

/// The version of one path.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub clock: Clock,
    /// Missing once the file was deleted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<Content>,
    /// When the file was deleted, in seconds since 1970. This only decides
    /// which deletions to forget first.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub deleted: u64,
}

fn is_zero(number: &u64) -> bool {
    *number == 0
}

impl Entry {
    pub fn hash(&self) -> Option<Digest> {
        self.file.map(|file| file.hash)
    }

    pub fn size(&self) -> u64 {
        self.file.map_or(0, |file| file.size)
    }

    /// Combines the histories of two versions with the same content.
    pub fn merge(&self, other: &Self) -> Self {
        Self {
            clock: self.clock.join(&other.clock),
            file: self.file,
            deleted: self.deleted.max(other.deleted),
        }
    }

    pub fn valid(&self) -> bool {
        self.clock.valid() && (self.file.is_none() || self.deleted == 0)
    }
}

/// Stands in for a path that a device has no record of.
pub static MISSING: Entry = Entry {
    clock: Clock(Vec::new()),
    file: None,
    deleted: 0,
};

pub type Manifest = BTreeMap<String, Entry>;

/// The seconds since 1970.
pub fn now() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |time| time.as_secs())
}

#[cfg(test)]
pub fn author(name: &str) -> Author {
    let mut id = [0; 8];
    id[..name.len()].copy_from_slice(name.as_bytes());
    Author(id)
}

/// The digest whose digits are all the same.
#[cfg(test)]
pub fn hash(digit: char) -> Digest {
    let digits = digit.to_string().repeat(32);
    Digest(u128::from_str_radix(&digits, 16).unwrap())
}

#[cfg(test)]
pub fn entry(counts: &[(&str, u64)], hash: Option<Digest>) -> Entry {
    let counts = counts.iter().map(|(name, count)| (author(name), *count));
    Entry {
        clock: Clock(counts.collect()),
        file: hash.map(|hash| Content { hash, size: 1 }),
        deleted: 0,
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

    #[test]
    fn clocks_count_each_device() {
        let mut clock = Clock::default();
        assert!(!clock.valid());
        for name in ["c", "a", "b", "a"] {
            clock.tick(author(name)).unwrap();
        }
        assert_eq!(clock, entry(&[("a", 2), ("b", 1), ("c", 1)], None).clock);
        assert!(clock.valid());
        assert!(!entry(&[("b", 1), ("a", 1)], None).clock.valid());
        let other = entry(&[("a", 1), ("b", 1), ("d", 1)], None).clock;
        let ahead: Vec<_> = clock.ahead(&other).collect();
        assert_eq!(ahead, [author("a"), author("c")]);
    }

    #[test]
    fn entries_survive_storage() {
        let file = entry(&[("a", 3), ("b", 1)], Some(hash('b')));
        let deleted = Entry {
            deleted: 7,
            ..entry(&[("a", 4)], None)
        };
        for entry in [file, deleted] {
            let text = serde_json::to_string(&entry).unwrap();
            assert_eq!(serde_json::from_str::<Entry>(&text).unwrap(), entry);
        }
        for text in [r#""abc""#, r#""zz""#, "1"] {
            assert!(serde_json::from_str::<Digest>(text).is_err(), "{text}");
        }
    }
}
