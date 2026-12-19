use super::conflict::{Copies, CopyPlan};
use super::plan::{decide, pairs, Action, Snapshot};
use crate::{
    files::{Incoming, Tree},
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
fn receive_bytes(ch: &mut Channel, tree: &Tree, path: &str, hash: &str) -> Result<Incoming> {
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
    Ok(incoming)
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
        copies: Copies,
    ) -> Result<(usize, Manifest)> {
        let mut conflicts = 0;
        // Keep the advertised view stable while applying remote changes. Each
        // received row is still journaled before acknowledging it on the wire.
        let mut updates = Manifest::new();
        for (path, here, there) in pairs(&snapshot.index, remote, missing) {
            if copies.reserved.contains(path) {
                continue; // An existing copy is reconciled with its original.
            }
            match decide(here, there) {
                Action::Send => self
                    .send_as(path, path, here)
                    .with_context(|| format!("sending {path:?}"))?,
                Action::Receive => {
                    self.receive(path, there, here.hash.as_deref(), None)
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
                Action::Resolve => {
                    let copy = copies.by_original.get(path);
                    if here.hash.is_some() && there.hash.is_some() && copy.is_none() {
                        self.reporter.emit(Event::Conflict {
                            path: path.to_owned(),
                            reason: "no safe name available for a conflict copy".to_owned(),
                        });
                        conflicts += 1;
                        continue;
                    }
                    self.resolve(path, here, there, copy, &mut updates)
                        .with_context(|| format!("resolving {path:?}"))?;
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

    fn resolve(
        &mut self,
        path: &str,
        here: &Entry,
        there: &Entry,
        copy: Option<&CopyPlan>,
        updates: &mut Manifest,
    ) -> Result<()> {
        // The smaller digest keeps the original name. An edit beats a concurrent
        // deletion. Neither rule depends on connection direction or wall time.
        let keep_local = there.hash.is_none() || (here.hash.is_some() && here.hash < there.hash);
        let original = Entry {
            hash: if keep_local { &here.hash } else { &there.hash }.clone(),
            clock: here.clock.join(&there.clock),
        };

        // First put the second edit on the peer keeping the original name.
        // Only after its durable receipt may we replace the other original.
        if let Some(copy) = copy {
            if copy.local_exists {
                self.tree
                    .verify(&copy.name, copy.entry.hash.as_deref().unwrap())?;
            }
            if keep_local && !copy.local_exists {
                self.receive(&copy.name, &copy.entry, None, None)?;
            } else if !keep_local && !copy.remote_exists {
                self.send_as(path, &copy.name, &copy.entry)?;
            }
            updates.insert(copy.name.clone(), copy.entry.clone());
        }

        if keep_local {
            self.send_as(path, path, &original)?;
            self.history.append_change(path, &original)?;
        } else {
            self.receive(
                path,
                &original,
                here.hash.as_deref(),
                copy.filter(|c| !c.local_exists),
            )?;
        }
        updates.insert(path.to_owned(), original);
        self.reporter.emit(Event::ConflictResolved {
            path: path.to_owned(),
            copy: copy.map(|c| c.name.clone()),
        });
        Ok(())
    }

    fn send_as(&mut self, from: &str, path: &str, source: &Entry) -> Result<()> {
        let receipt = Receipt {
            path: path.to_owned(),
            entry: source.clone(),
        };
        if source.hash.is_some() {
            send_bytes(self.ch, self.tree, from)?;
        }
        ensure!(
            self.ch.read_json::<Receipt>()? == receipt,
            "unexpected sync receipt"
        );
        Ok(())
    }

    fn receive(
        &mut self,
        path: &str,
        source: &Entry,
        previous: Option<&str>,
        preserve: Option<&CopyPlan>,
    ) -> Result<()> {
        let receipt = Receipt {
            path: path.to_owned(),
            entry: source.clone(),
        };
        match source.hash.as_deref() {
            Some(hash) => {
                let incoming = receive_bytes(self.ch, self.tree, path, hash)?;
                let sibling = preserve.map(|c| c.name.rsplit('/').next().unwrap());
                incoming.commit(previous, sibling)?;
                if let Some(copy) = preserve {
                    self.history.append_change(&copy.name, &copy.entry)?;
                }
            }
            None => self
                .tree
                .discard(path, previous.context("missing previous digest")?)?,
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
