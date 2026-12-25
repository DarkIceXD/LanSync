use super::conflict::{Copies, CopyPlan};
use super::plan::{Action, decide, pairs};
use crate::{
    choice,
    control::{Control, Event},
    files::{Changing, Incoming, Tree},
    model::{Entry, Manifest, digest},
    progress::Meter,
    store::Store,
    wire::{CHUNK, Channel},
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};
use xxhash_rust::xxh3::Xxh3;

// Every authenticated receipt names the operation as well as the content it committed.
// A device sends `null` instead to decline a file that changed since the scan.
#[derive(Debug, Serialize, Deserialize, PartialEq)]
struct Receipt {
    path: String,
    entry: Entry,
}

fn send_bytes(ch: &mut Channel, tree: &Tree, path: &str, meter: &mut Meter) -> Result<()> {
    let mut file = match tree.read(path) {
        // Deleted since the scan. The peer declines a file without its content.
        Err(e)
            if e.downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::NotFound) =>
        {
            return ch.send(&[]);
        }
        result => result?,
    };
    let mut buf = vec![0; CHUNK];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        ch.send(&buf[..n])?;
        meter.add(n);
    }
    ch.send(&[])
}
fn receive_bytes<'a>(
    ch: &mut Channel,
    tree: &'a Tree,
    path: &str,
    hash: &str,
    meter: &mut Meter,
) -> Result<Incoming<'a>> {
    let mut incoming = tree.incoming(path)?;
    let mut received = Xxh3::new();
    loop {
        let bytes = ch.recv()?;
        if bytes.is_empty() {
            break;
        }
        ensure!(bytes.len() <= CHUNK, "invalid file chunk");
        incoming.file.write_all(bytes)?;
        received.update(bytes);
        meter.add(bytes.len());
    }
    ensure!(digest(&received) == hash, Changing);
    Ok(incoming)
}

// The smaller digest keeps the original name. An edit beats a concurrent
// deletion. Neither rule depends on connection direction or wall time.
fn keeps_local(here: &Entry, there: &Entry) -> bool {
    there.hash.is_none() || (here.hash.is_some() && here.hash < there.hash)
}

/// The files whose content `execute` will send if none of them change.
pub(super) fn outgoing<'a>(
    index: &'a Manifest,
    remote: &'a Manifest,
    copies: &'a Copies,
) -> impl Iterator<Item = &'a str> {
    pairs(index, remote).filter_map(|(path, here, there)| {
        let sends = here.hash.is_some()
            && !copies.reserved.contains(path)
            && match decide(here, there) {
                Action::Send => true,
                Action::Resolve => match copies.by_original.get(path) {
                    Some(copy) => keeps_local(here, there) || !copy.remote_exists,
                    None => there.hash.is_none(),
                },
                _ => false,
            };
        sends.then_some(path)
    })
}

pub(super) struct Executor<'a> {
    pub ch: &'a mut Channel,
    pub tree: &'a Tree<'a>,
    pub store: &'a Store,
    pub control: &'a Control,
    pub meter: Meter<'a>,
}

impl Executor<'_> {
    pub fn execute(
        mut self,
        mut index: Manifest,
        remote: &Manifest,
        copies: &Copies,
    ) -> Result<usize> {
        let mut conflicts = 0;
        // Keep the advertised view stable while applying remote changes. Each
        // received row is still journaled before acknowledging it on the wire.
        let mut updates = Manifest::new();
        for (path, here, there) in pairs(&index, remote) {
            if copies.reserved.contains(path) {
                continue; // An existing copy is reconciled with its original.
            }
            match decide(here, there) {
                Action::Send => {
                    let sent = self
                        .send_as(path, path, here)
                        .with_context(|| format!("sending {path:?}"))?;
                    if sent {
                        let path = path.to_owned();
                        self.control.emit(if here.hash.is_some() {
                            Event::Sent { path }
                        } else {
                            Event::SentRemoval { path }
                        });
                    }
                }
                Action::Receive => {
                    let received = self
                        .receive(path, there, here.hash.as_deref(), None)
                        .with_context(|| format!("receiving {path:?}"))?;
                    if received {
                        let path = path.to_owned();
                        updates.insert(path.clone(), there.clone());
                        self.control.emit(if there.hash.is_some() {
                            Event::Received { path }
                        } else {
                            Event::Removed { path }
                        });
                    }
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
                        self.control.emit(Event::Conflict {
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
            index.extend(updates);
            self.store.checkpoint(&index)?;
        }
        self.control.emit(Event::Choices(choice::open(&index)));
        Ok(conflicts)
    }

    fn resolve(
        &mut self,
        path: &str,
        here: &Entry,
        there: &Entry,
        copy: Option<&CopyPlan>,
        updates: &mut Manifest,
    ) -> Result<()> {
        let keep_local = keeps_local(here, there);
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
            let copied = if keep_local && !copy.local_exists {
                self.receive(&copy.name, &copy.entry, None, None)?
            } else if !keep_local && !copy.remote_exists {
                self.send_as(path, &copy.name, &copy.entry)?
            } else {
                true
            };
            if !copied {
                return Ok(());
            }
            // The other peer only has a copy once its original is replaced.
            if keep_local || copy.local_exists {
                updates.insert(copy.name.clone(), copy.entry.clone());
            }
        }

        let replaced = if keep_local {
            self.send_as(path, path, &original)?
        } else {
            self.receive(
                path,
                &original,
                here.hash.as_deref(),
                copy.filter(|c| !c.local_exists),
            )?
        };
        if !replaced {
            return Ok(()); // The next round continues with the copy made above.
        }
        if keep_local {
            self.store.append_change(path, &original)?;
        }
        if let Some(copy) = copy {
            updates.insert(copy.name.clone(), copy.entry.clone());
        }
        updates.insert(path.to_owned(), original);
        self.control.emit(Event::ConflictResolved {
            path: path.to_owned(),
            copy: copy.map(|c| c.name.clone()),
        });
        Ok(())
    }

    fn skipped(&self, path: &str) {
        self.control.emit(Event::Skipped {
            path: path.to_owned(),
            count: 1,
        });
    }

    // Returns whether the peer has the file now, or declined it.
    fn send_as(&mut self, from: &str, path: &str, source: &Entry) -> Result<bool> {
        let receipt = Receipt {
            path: path.to_owned(),
            entry: source.clone(),
        };
        if source.hash.is_some() {
            send_bytes(self.ch, self.tree, from, &mut self.meter)?;
        }
        let Some(answer) = self.ch.read_json::<Option<Receipt>>()? else {
            self.skipped(path);
            return Ok(false);
        };
        ensure!(answer == receipt, "unexpected sync receipt");
        Ok(true)
    }

    // Applies the peer's version unless either file changed since the scan.
    // Declining leaves the local file and both histories as they were.
    fn receive(
        &mut self,
        path: &str,
        source: &Entry,
        previous: Option<&str>,
        preserve: Option<&CopyPlan>,
    ) -> Result<bool> {
        match self.apply(path, source, previous, preserve) {
            Err(e) if e.is::<Changing>() => {
                self.ch.write_json(&None::<Receipt>)?;
                self.skipped(path);
                return Ok(false);
            }
            result => result?,
        }
        self.store.append_change(path, source)?;
        self.ch.write_json(&Receipt {
            path: path.to_owned(),
            entry: source.clone(),
        })?;
        Ok(true)
    }

    fn apply(
        &mut self,
        path: &str,
        source: &Entry,
        previous: Option<&str>,
        preserve: Option<&CopyPlan>,
    ) -> Result<()> {
        match source.hash.as_deref() {
            Some(hash) => {
                let incoming = receive_bytes(self.ch, self.tree, path, hash, &mut self.meter)?;
                let sibling = preserve.map(|c| c.name.rsplit('/').next().unwrap());
                incoming.commit(previous, sibling)?;
                if let Some(copy) = preserve {
                    self.store.append_change(&copy.name, &copy.entry)?;
                }
            }
            None => self
                .tree
                .discard(path, previous.context("missing previous digest")?)?,
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::conflict::reserve;
    use super::*;
    use crate::model;

    #[test]
    fn both_peers_know_which_files_they_will_send() -> Result<()> {
        let [small, large] = ["a", "b"].map(|digit| digit.repeat(32));
        let manifest = |device, rows: [(&str, Option<&String>); 3]| -> Manifest {
            rows.into_iter()
                .map(|(path, hash)| {
                    let hash = hash.map(String::as_str);
                    (path.to_owned(), model::entry(&[(device, 1)], hash))
                })
                .collect()
        };
        let mut here = manifest(
            "x",
            [
                ("both", Some(&small)),
                ("deleted", Some(&small)),
                ("mine", Some(&small)),
            ],
        );
        let there = manifest(
            "y",
            [
                ("both", Some(&large)),
                ("deleted", None),
                ("theirs", Some(&large)),
            ],
        );
        let sent = |here: &Manifest, free| -> Result<[Vec<String>; 2]> {
            let plan = |local, remote| -> Result<Vec<String>> {
                let copies = reserve(local, remote, |_, _, _| "PC".into(), |_| Ok(free))?;
                Ok(outgoing(local, remote, &copies)
                    .map(str::to_owned)
                    .collect())
            };
            Ok([plan(here, &there)?, plan(&there, here)?])
        };
        assert_eq!(
            sent(&here, true)?,
            [vec!["both", "deleted", "mine"], vec!["both", "theirs"]]
        );
        // Without a name for the copy, the conflict stays as it is.
        assert_eq!(
            sent(&here, false)?,
            [vec!["deleted", "mine"], vec!["theirs"]]
        );
        // An interrupted round already delivered the copy.
        let copy = reserve(&here, &there, |_, _, _| "PC".into(), |_| Ok(true))?
            .by_original
            .remove("both")
            .unwrap();
        here.insert(copy.name, copy.entry);
        assert_eq!(
            sent(&here, true)?,
            [vec!["both", "deleted", "mine"], vec!["theirs"]]
        );
        Ok(())
    }
}
