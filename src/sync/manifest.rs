//! Protocol v4 groups newline-delimited JSON entries in bounded encrypted records.
// An empty record ends the manifest. Each entry must fit entirely inside a record.
use crate::{
    files::check_path,
    model::{valid_hash, Entry, Manifest, MAX_PATHS},
    wire::Channel,
};
use anyhow::{ensure, Result};

const MAX_BATCH: usize = 65535 - 16; // Noise transport tag
const MAX_BYTES: usize = 128 * 1024 * 1024;
const MAX_PATH_BYTES: usize = 64 * 1024 * 1024;

#[derive(Default)]
pub(super) struct Sent {
    pub records: usize,
    pub bytes: usize,
}

pub(super) fn send(ch: &mut Channel, manifest: &Manifest) -> Result<Sent> {
    let mut sent = Sent::default();
    let mut batch = Vec::with_capacity(MAX_BATCH);
    let mut row = Vec::new();
    for item in manifest {
        row.clear();
        serde_json::to_writer(&mut row, &item)?;
        row.push(b'\n');
        ensure!(
            row.len() <= MAX_BATCH,
            "manifest entry exceeds record limit"
        );
        sent.bytes += row.len();
        if batch.len() + row.len() > MAX_BATCH {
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
    Ok(sent)
}

pub(super) fn receive(ch: &mut Channel, group: bool) -> Result<Manifest> {
    let mut manifest = Manifest::new();
    let mut path_bytes = 0;
    let mut wire_bytes = 0;
    loop {
        let record = ch.recv()?;
        if record.is_empty() {
            break;
        }
        wire_bytes += record.len();
        ensure!(wire_bytes <= MAX_BYTES, "peer manifest exceeds byte limit");
        let body = record
            .strip_suffix(b"\n")
            .ok_or_else(|| anyhow::anyhow!("incomplete manifest record"))?;
        for row in body.split(|b| *b == b'\n') {
            let (path, entry): (String, Entry) = serde_json::from_slice(row)?;
            check_path(&path)?;
            path_bytes += path.len();
            ensure!(
                manifest.len() < MAX_PATHS && path_bytes <= MAX_PATH_BYTES,
                "peer manifest exceeds limit"
            );
            ensure!(
                entry.hash.as_ref().is_none_or(|h| valid_hash(h)),
                "invalid file digest"
            );
            ensure!(entry.clock.valid(group), "unversioned sync record");
            ensure!(
                manifest.insert(path, entry).is_none(),
                "duplicate manifest path"
            );
        }
    }
    Ok(manifest)
}
