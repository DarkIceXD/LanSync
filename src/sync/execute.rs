//! Carries out the plan of a round. Every change is durable before its receipt.
use super::plan::{Conflict, Item, Plan, Way, batches};
use crate::{
    choice,
    control::{Control, Event, Reason},
    files::{Batch, Change, Incoming, Tree},
    model::{Content, Entry, Manifest},
    progress::Meter,
    store::Store,
    wire::{CHUNK, Channel, Side},
};
use anyhow::{Result, ensure};
use std::{
    collections::BTreeMap,
    io::{Read, Seek, SeekFrom},
};

pub(super) struct Executor<'a> {
    pub ch: &'a mut Channel,
    pub side: Side,
    pub tree: &'a Tree<'a>,
    pub store: &'a Store,
    pub control: &'a Control,
    pub meter: Meter<'a>,
    /// What the other device is called.
    pub peer: &'a str,
    /// How much of a file arrived in earlier rounds, by the way it goes.
    pub arrived: [BTreeMap<String, u64>; 2],
    /// The files that did not make it, although nothing spoke against them.
    pub skipped: BTreeMap<String, Reason>,
}

impl Executor<'_> {
    pub fn execute(mut self, plan: Plan) -> Result<(Manifest, BTreeMap<String, Reason>)> {
        // Keep the advertised view stable while applying remote changes. Each
        // received batch is still journaled before acknowledging it on the wire.
        let mut updates = plan.merges;
        let ways = match self.side {
            Side::Initiator => [Way::Out, Way::In],
            Side::Responder => [Way::In, Way::Out],
        };
        for items in [&plan.deletions, &plan.files] {
            for way in ways {
                for batch in batches(&items[way as usize]) {
                    let done = self.pass(way, batch)?;
                    for (item, _) in batch.iter().zip(done).filter(|(_, done)| *done) {
                        let path = item.path.to_owned();
                        if way == Way::In {
                            updates.insert(path.clone(), item.entry.clone());
                        }
                        self.control.emit(match (way, item.entry.file) {
                            (Way::Out, Some(_)) => Event::Sent { path },
                            (Way::Out, None) => Event::SentRemoval { path },
                            (Way::In, Some(_)) => Event::Received { path },
                            (Way::In, None) => Event::Removed { path },
                        });
                    }
                }
            }
        }
        for conflict in &plan.conflicts {
            self.resolve(conflict, &mut updates)?;
        }
        Ok((updates, self.skipped))
    }

    fn resolve(&mut self, conflict: &Conflict, updates: &mut Manifest) -> Result<()> {
        let Conflict {
            path,
            entry,
            copy,
            keep_local,
            steps,
        } = conflict;
        // An interrupted round can have left a copy on either device.
        let intact = match copy {
            Some(copy) if copy.local_exists => copy
                .entry
                .hash()
                .map_or(Ok(()), |hash| self.tree.verify(&copy.name, hash)),
            _ => Ok(()),
        };
        self.control.check()?;
        self.ch.write_json(&intact.is_ok())?;
        if !(self.ch.read_json()? && intact.is_ok()) {
            self.skipped.insert((*path).to_owned(), Reason::Changing);
            return Ok(());
        }
        for (number, (way, item)) in steps.iter().enumerate() {
            if self.pass(*way, std::slice::from_ref(item))? != [true] {
                return Ok(()); // The next round continues with the copy, if any.
            }
            let last = number + 1 == steps.len();
            // The other device only has a copy once its original is replaced.
            if let Some(copy) = copy
                && (last || *keep_local)
            {
                updates.insert(copy.name.clone(), copy.entry.clone());
            }
        }
        if *keep_local {
            self.store.commit([(*path, entry)].into_iter())?;
        }
        updates.insert((*path).to_owned(), entry.clone());
        self.control.emit(Event::ConflictResolved {
            path: (*path).to_owned(),
            copy: copy.map(|copy| copy.name.clone()),
        });
        Ok(())
    }

    // Returns for each item whether the receiver has it now.
    fn pass(&mut self, way: Way, items: &[Item]) -> Result<Vec<bool>> {
        let answers = match way {
            Way::Out => self.send(items)?,
            Way::In => self.receive(items)?,
        };
        let done = answers.iter().map(Option::is_none).collect();
        for (item, reason) in items.iter().zip(answers) {
            if let Some(reason) = reason {
                self.skipped.insert(item.path.to_owned(), reason);
            }
        }
        Ok(done)
    }

    fn send(&mut self, items: &[Item]) -> Result<Vec<Option<Reason>>> {
        let mut failed = Vec::new();
        for item in items {
            self.control.check()?;
            failed.push(match item.entry.file {
                Some(file) => self.send_content(item, file)?,
                None => None,
            });
        }
        // Each authenticated receipt covers the batch that both devices expect.
        let answers: Vec<Option<Reason>> = self.ch.read_json()?;
        ensure!(answers.len() == items.len(), "unexpected sync receipt");
        let answers = failed.into_iter().zip(answers);
        // The other device cannot know what went wrong here.
        Ok(answers
            .map(|(failed, answer)| {
                answer.map(|reason| failed.unwrap_or_else(|| of_peer(self.peer, reason)))
            })
            .collect())
    }

    // Always ends what it sends, as the other device declines a part of a file.
    fn send_content(&mut self, item: &Item, content: Content) -> Result<Option<Reason>> {
        let arrived = self.arrived[Way::Out as usize].get(item.path);
        let arrived = arrived.copied().unwrap_or(0);
        let file = self.tree.read(item.from).and_then(|mut file| {
            file.seek(SeekFrom::Start(arrived))?;
            Ok(file)
        });
        let mut failed = None;
        let mut buffer = vec![0; CHUNK];
        // What another program appended since the scan is for the next round.
        let mut file = match file {
            Ok(file) => Some(file.take(content.size.saturating_sub(arrived))),
            Err(e) => {
                failed = Some(Reason::of(&e));
                None
            }
        };
        while let Some(source) = &mut file {
            match source.read(&mut buffer) {
                Ok(0) => break,
                Ok(size) => {
                    self.ch.send(&buffer[..size])?;
                    self.meter.add(size);
                }
                Err(e) => {
                    failed = Some(Reason::of(&e.into()));
                    break;
                }
            }
        }
        self.ch.send(&[])?;
        Ok(failed)
    }

    // Applies the other device's versions unless a file changed since the scan.
    // Declining one leaves the local file and both histories as they were.
    fn receive(&mut self, items: &[Item]) -> Result<Vec<Option<Reason>>> {
        let mut batch = self.tree.batch();
        let mut files = Vec::new();
        for item in items {
            self.control.check()?;
            files.push(match item.entry.file {
                Some(file) => Some(self.receive_content(&mut batch, item, file)?),
                None => None,
            });
        }
        let mut answers: Vec<Option<Reason>> = Vec::new();
        let mut changes = Vec::new();
        for (item, file) in items.iter().zip(&files) {
            let new = match file {
                Some(Err(e)) => {
                    answers.push(Some(Reason::of(e)));
                    continue;
                }
                Some(Ok(file)) => Some(file.ready()),
                None => None,
            };
            answers.push(None);
            changes.push(Change {
                path: item.path,
                former: item.former,
                new,
                keep_as: item.copy.map(|copy| split_name(&copy.name)),
            });
        }
        // Without this, a crash could make a received file look like an edit from here.
        let sound = items.iter().zip(&answers).filter(|(_, a)| a.is_none());
        self.store.plan(sound.flat_map(|(item, _)| rows(item)))?;
        let mut results = batch.apply(&changes).into_iter();
        for answer in answers.iter_mut().filter(|answer| answer.is_none()) {
            let result = results.next().unwrap_or(Ok(()));
            *answer = result.err().map(|e| Reason::of(&e));
        }
        let done = items.iter().zip(&answers);
        let done = done.filter(|(_, answer)| answer.is_none());
        self.store.commit(done.flat_map(|(item, _)| rows(item)))?;
        // What was in place before a stop is on record now.
        self.control.check()?;
        for (item, answer) in items.iter().zip(&answers) {
            if let Some(reason @ Reason::Blocked(_)) = answer {
                self.tree.failed(item.path, item.entry.file, reason);
            }
        }
        self.ch.write_json(&answers)?;
        Ok(answers)
    }

    // Reads all that the other device sends, even if there is no use for it.
    fn receive_content(
        &mut self,
        batch: &mut Batch,
        item: &Item,
        content: Content,
    ) -> Result<Result<Incoming>> {
        let arrived = self.arrived[Way::In as usize].get(item.path);
        let mut file = batch.incoming(item.path, content, arrived.copied().unwrap_or(0));
        loop {
            let bytes = self.ch.recv()?;
            if bytes.is_empty() {
                break;
            }
            ensure!(bytes.len() <= CHUNK, "invalid file chunk");
            self.meter.add(bytes.len());
            if let Ok(incoming) = &mut file
                && let Err(e) = incoming.write(bytes)
            {
                file = Err(e.into());
            }
        }
        Ok(file.and_then(|mut incoming| {
            incoming.finish()?;
            Ok(incoming)
        }))
    }
}

// What the receiver of an item has afterwards.
fn rows<'b>(item: &'b Item) -> impl Iterator<Item = (&'b str, &'b Entry)> {
    let copy = item.copy.map(|copy| (copy.name.as_str(), &copy.entry));
    [Some((item.path, &item.entry)), copy].into_iter().flatten()
}

fn split_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Says of a reason that it applies on the other device.
pub(super) fn of_peer(peer: &str, reason: Reason) -> Reason {
    match reason {
        Reason::Blocked(text) => Reason::Blocked(format!("on {peer}, {text}")),
        other => other,
    }
}

/// The files with two versions, as the user has to know of them.
pub(super) fn choices(control: &Control, index: &Manifest) {
    control.emit(Event::Choices(choice::open(index)));
}
