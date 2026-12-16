use super::plan::{decide, pairs, Action, Snapshot};
use crate::{
    files::Tree,
    model::{Entry, Manifest},
    report::Reporter,
    store::History,
    wire::{Channel, CHUNK},
};
use anyhow::{ensure, Context, Result};
use data_encoding::HEXLOWER;
use lansync_contract::Event;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};

// Every authenticated receipt names the operation as well as the content it committed.
#[derive(Debug, Serialize, Deserialize, PartialEq)]
struct Receipt {
    path: String,
    entry: Entry,
}

fn send_bytes(ch: &mut Channel, tree: &Tree, path: &str) -> Result<()> {
    let mut file = tree.read(path)?;
    let mut buf = vec![0; CHUNK];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        ch.send(&buf[..n])?;
    }
    ch.send(&[])
}
fn receive_bytes(
    ch: &mut Channel,
    tree: &Tree,
    path: &str,
    hash: &str,
    previous: Option<&str>,
) -> Result<()> {
    let mut incoming = tree.incoming(path)?;
    let mut digest = Sha256::new();
    loop {
        let bytes = ch.recv()?;
        if bytes.is_empty() {
            break;
        }
        ensure!(bytes.len() <= CHUNK, "invalid file chunk");
        incoming.file.write_all(bytes)?;
        digest.update(bytes);
    }
    ensure!(
        HEXLOWER.encode(&digest.finalize()) == hash,
        "file changed during transmission; retrying on the next scan"
    );
    incoming.commit(previous)
}

pub(super) struct Executor<'a> {
    pub ch: &'a mut Channel,
    pub tree: &'a Tree,
    pub history: History<'a>,
    pub reporter: Reporter,
}

impl Executor<'_> {
    pub fn execute(
        mut self,
        mut snapshot: Snapshot,
        remote: &Manifest,
        missing: &Entry,
    ) -> Result<(usize, Manifest)> {
        let mut conflicts = 0;
        // Keep the advertised view stable while applying remote changes. Each
        // received row is still journaled before acknowledging it on the wire.
        let mut updates = Manifest::new();
        for (path, here, there) in pairs(&snapshot.index, remote, missing) {
            match decide(here, there) {
                Action::Send => self
                    .send(path, here)
                    .with_context(|| format!("sending {path:?}"))?,
                Action::Receive => {
                    self.receive(path, there, here)
                        .with_context(|| format!("receiving {path:?}"))?;
                    updates.insert(path.to_owned(), there.clone());
                }
                Action::Merge(clock) if here.clock != clock => {
                    updates.insert(
                        path.to_owned(),
                        Entry {
                            clock,
                            hash: here.hash.clone(),
                        },
                    );
                }
                Action::Conflict(reason) => {
                    self.reporter.emit(Event::Conflict {
                        path: path.to_owned(),
                        reason: reason.to_owned(),
                    });
                    conflicts += 1;
                }
                Action::Nothing | Action::Merge(_) => (),
            }
        }
        if !updates.is_empty() {
            snapshot.index.extend(updates);
            self.history.checkpoint(&snapshot.index)?
        }
        Ok((conflicts, snapshot.index))
    }

    fn send(&mut self, path: &str, source: &Entry) -> Result<()> {
        let receipt = Receipt {
            path: path.to_owned(),
            entry: source.clone(),
        };
        if source.hash.is_some() {
            send_bytes(self.ch, self.tree, path)?;
        }
        ensure!(
            self.ch.read_json::<Receipt>()? == receipt,
            "unexpected sync receipt"
        );
        Ok(())
    }

    fn receive(&mut self, path: &str, source: &Entry, dest: &Entry) -> Result<()> {
        let receipt = Receipt {
            path: path.to_owned(),
            entry: source.clone(),
        };
        match source.hash.as_deref() {
            Some(hash) => receive_bytes(self.ch, self.tree, path, hash, dest.hash.as_deref())?,
            None => self.tree.discard(
                path,
                dest.hash.as_deref().context("missing previous digest")?,
            )?,
        }
        self.history.append_change(path, source)?;
        self.ch.write_json(&receipt)?;

        self.reporter.emit(if source.hash.is_some() {
            Event::Received {
                path: path.to_owned(),
            }
        } else {
            Event::Removed {
                path: path.to_owned(),
            }
        });
        Ok(())
    }
}
