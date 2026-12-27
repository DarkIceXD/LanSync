//! Tells each device what the other one has. The files are divided by their
//! paths, and devices only exchange the parts in which they differ.
// Entries are newline-delimited JSON in records of bounded size. An empty record
// ends them. Each entry must fit entirely inside a record.
use super::plan;
use crate::{
    files::check_path,
    model::{Entry, MAX_DELETED, MAX_FILES, Manifest},
    wire::{Channel, MAX_CLEAR, Side},
};
use anyhow::{Context, Result, ensure};
use xxhash_rust::xxh3::{Xxh3, xxh3_64};

const PARTS: usize = 256;
const DIGEST: usize = 16;
// A device forgets excess deletions only at its next scan.
const MAX_ENTRIES: usize = MAX_FILES + 3 * MAX_DELETED;
const MAX_BYTES: usize = 256 * 1024 * 1024;

fn part(path: &str) -> usize {
    (xxh3_64(path.as_bytes()) % PARTS as u64) as usize
}

fn digests(manifest: &Manifest) -> Result<Vec<u8>> {
    let mut parts = vec![Xxh3::new(); PARTS];
    let mut row = Vec::new();
    for item in manifest {
        row.clear();
        serde_json::to_writer(&mut row, &item)?;
        parts[part(item.0)].update(&row);
    }
    let digests = parts.iter().flat_map(|part| part.digest128().to_be_bytes());
    Ok(digests.collect())
}

/// What the other device has, compared to a manifest of this one.
pub(super) struct Remote {
    /// The parts that are the same on both.
    same: Vec<bool>,
    /// The entries of the other parts.
    entries: Manifest,
}

impl Remote {
    pub fn get<'a>(&'a self, ours: &'a Manifest, path: &str) -> Option<&'a Entry> {
        match self.same[part(path)] {
            true => ours.get(path),
            false => self.entries.get(path),
        }
    }

    /// The versions on this device and the other one, wherever they can differ.
    pub fn pairs<'a>(
        &'a self,
        ours: &'a Manifest,
    ) -> impl Iterator<Item = (&'a str, &'a Entry, &'a Entry)> {
        let idle = self.same.iter().all(|same| *same);
        let ours = ours.iter().take(if idle { 0 } else { usize::MAX });
        let ours = ours.filter(|(path, _)| !self.same[part(path)]);
        plan::pairs(ours, &self.entries)
    }

    #[cfg(test)]
    pub fn new(entries: Manifest) -> Self {
        Self {
            same: vec![false; PARTS],
            entries,
        }
    }
}

#[derive(Default)]
pub(super) struct Sent {
    pub records: usize,
    pub bytes: usize,
}

pub(super) fn exchange(ch: &mut Channel, side: Side, ours: &Manifest) -> Result<(Remote, Sent)> {
    let digests = digests(ours)?;
    if side == Side::Initiator {
        ch.send(&digests)?;
    }
    let theirs = ch.recv()?;
    ensure!(theirs.len() == digests.len(), "invalid manifest digests");
    let parts = digests.chunks(DIGEST).zip(theirs.chunks(DIGEST));
    let same: Vec<_> = parts.map(|(ours, theirs)| ours == theirs).collect();
    // Taking turns works for lists of any size, unlike both sending at once.
    let (entries, mut sent) = match side {
        Side::Initiator => {
            let entries = receive(ch, &same)?;
            (entries, send(ch, ours, &same)?)
        }
        Side::Responder => {
            ch.send(&digests)?;
            let sent = send(ch, ours, &same)?;
            (receive(ch, &same)?, sent)
        }
    };
    sent.bytes += digests.len();
    Ok((Remote { same, entries }, sent))
}

fn send(ch: &mut Channel, manifest: &Manifest, same: &[bool]) -> Result<Sent> {
    let mut sent = Sent::default();
    let mut batch = Vec::with_capacity(MAX_CLEAR);
    let mut row = Vec::new();
    for item in manifest.iter().filter(|(path, _)| !same[part(path)]) {
        row.clear();
        serde_json::to_writer(&mut row, &item)?;
        row.push(b'\n');
        ensure!(
            row.len() <= MAX_CLEAR,
            "manifest entry exceeds record limit"
        );
        sent.bytes += row.len();
        if batch.len() + row.len() > MAX_CLEAR {
            ch.send(&batch)?;
            sent.records += 1;
            batch.clear();
        }
        batch.extend_from_slice(&row);
    }
    if !batch.is_empty() {
        ch.send(&batch)?;
        sent.records += 1;
    }
    ch.send(&[])?;
    ch.flush()?;
    Ok(sent)
}

fn receive(ch: &mut Channel, same: &[bool]) -> Result<Manifest> {
    let mut manifest = Manifest::new();
    let mut bytes = 0;
    loop {
        let record = ch.recv()?;
        if record.is_empty() {
            break;
        }
        bytes += record.len();
        ensure!(bytes <= MAX_BYTES, "peer manifest exceeds byte limit");
        let body = record
            .strip_suffix(b"\n")
            .context("incomplete manifest record")?;
        for row in body.split(|b| *b == b'\n') {
            let (path, entry): (String, Entry) = serde_json::from_slice(row)?;
            check_path(&path)?;
            ensure!(!same[part(&path)], "unexpected manifest path");
            ensure!(manifest.len() < MAX_ENTRIES, "peer manifest exceeds limit");
            ensure!(entry.valid(), "invalid sync record");
            ensure!(
                manifest.insert(path, entry).is_none(),
                "duplicate manifest path"
            );
        }
    }
    Ok(manifest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{entry, hash};

    #[test]
    fn only_parts_that_differ_count() -> Result<()> {
        let file = |digit| entry(&[("a", 1)], Some(hash(digit)));
        let ours: Manifest = (0..1000).map(|i| (i.to_string(), file('a'))).collect();
        let mut theirs = ours.clone();
        theirs.insert("7".into(), file('b'));
        theirs.remove("8");
        let (here, there) = (digests(&ours)?, digests(&theirs)?);
        let parts = here.chunks(DIGEST).zip(there.chunks(DIGEST));
        let same: Vec<_> = parts.map(|(a, b)| a == b).collect();
        assert_eq!(same.iter().filter(|same| !**same).count(), 2);
        theirs.retain(|path, _| !same[part(path)]);
        assert!(theirs.len() < 30);
        let remote = Remote {
            same,
            entries: theirs,
        };
        let changed: Vec<_> = remote
            .pairs(&ours)
            .filter(|(_, here, there)| here != there)
            .map(|(path, ..)| path)
            .collect();
        assert_eq!(changed, ["7", "8"]);
        assert_eq!(remote.get(&ours, "9"), ours.get("9"));
        assert_eq!(remote.get(&ours, "8"), None);
        let idle = Remote {
            same: vec![true; PARTS],
            entries: Manifest::new(),
        };
        assert_eq!(idle.pairs(&ours).count(), 0);
        Ok(())
    }
}
