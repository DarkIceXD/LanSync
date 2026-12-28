//! The work folder, where files wait on their way in and out. A change that was
//! interrupted leaves enough here to complete or undo it.
use super::{MARKER, WORK, hash_file, holds_files};
use crate::{
    control::{Control, Event, Reason},
    model::Digest,
    os::{Dir, Kind},
};
use anyhow::{Context, Result, ensure};
use rand::random;
use serde::{Deserialize, Serialize};
use std::{
    io::{self, ErrorKind, Read, Write},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// How long a part of a file waits for the rest.
const KEEP_PARTS: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const RECORD: &str = "moves";

/// Files only move at once within a drive, so each has a work folder of its own.
pub struct Work {
    /// The folder that this one is in.
    home: Dir,
    pub dir: Dir,
    pub id: [u8; 16],
    pub ignores_case: bool,
}

/// A file that made way for a change.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Move {
    /// Its name for as long as it waits.
    pub slot: usize,
    /// Where it was, from the folder that the work folder is in.
    pub path: String,
    /// What takes its place, if anything.
    pub new: Option<Digest>,
    /// The name that it takes beside that, if it stays.
    pub keep_as: Option<String>,
}

/// The files that made way for the changes of a batch.
pub struct Saved {
    parent: Dir,
    name: String,
    pub dir: Dir,
}

fn missing_is_fine(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn read_all(dir: &Dir, name: &str) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    dir.read(name)?.read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn names(dir: &Dir) -> io::Result<Vec<String>> {
    let names = dir.names()?.into_iter();
    Ok(names.filter_map(|name| name.into_string().ok()).collect())
}

// Stopping between creating a work folder and syncing its marker leaves one
// that never held data. Anything else in it means it is not ours.
fn unfinished(work: &Dir) -> Result<bool> {
    match work.names()?.as_slice() {
        [] => Ok(true),
        [name] if name == "owner" => {
            let bytes = read_all(work, "owner")?;
            Ok(bytes.len() < MARKER.len() + 16
                && (MARKER.starts_with(&bytes) || bytes.starts_with(MARKER)))
        }
        _ => Ok(false),
    }
}

impl Work {
    /// Opens the work folder in this folder. A drive that is not mounted or an
    /// unrelated folder with the reserved name must never look empty.
    pub fn open(home: &Dir, expected: Option<[u8; 16]>, create: bool) -> Result<Option<Self>> {
        if create {
            match home.create_child(WORK, true) {
                Ok(()) => home.hide(WORK)?,
                Err(e) if e.kind() == ErrorKind::AlreadyExists => (),
                Err(e) => return Err(e).context("creating the .lansync-work folder"),
            }
        }
        let dir = match home.child(WORK) {
            Err(e) if !create && e.kind() == ErrorKind::NotFound => return Ok(None),
            dir => dir.context("opening the .lansync-work folder")?,
        };
        let id = if unfinished(&dir)? {
            if !create {
                return Ok(None);
            }
            let id = expected.unwrap_or_else(random);
            let mut marker = dir.write("owner")?;
            marker.set_len(0)?;
            marker.write_all(&[MARKER, &id].concat())?;
            marker.sync_all()?;
            dir.sync()?;
            home.sync()?;
            id
        } else {
            let owner = match read_all(&dir, "owner") {
                Err(e) if e.kind() == ErrorKind::NotFound => Vec::new(),
                owner => owner.context("reading the .lansync-work folder")?,
            };
            let id = owner.strip_prefix(MARKER).and_then(|id| id.try_into().ok());
            id.context("its .lansync-work folder is not from LANSync; move or delete that")?
        };
        ensure!(
            expected.is_none_or(|e| e == id),
            "its .lansync-work folder belongs to another sync folder; delete that if you do not sync it any more"
        );
        Ok(Some(Self {
            ignores_case: dir.kind("OWNER")?.is_some(),
            home: home.try_clone()?,
            dir,
            id,
        }))
    }

    /// Opens a folder in this one, which may not exist yet.
    pub fn folder(&self, name: &str) -> io::Result<Dir> {
        match self.dir.child(name) {
            Err(e) if e.kind() == ErrorKind::NotFound => {
                self.dir.create_child(name, true)?;
                self.dir.sync()?;
                self.dir.child(name)
            }
            dir => dir,
        }
    }

    /// Whether names with these characters are refused here, which only an attempt tells.
    pub fn refuses_characters(&self) -> bool {
        let creates = |name| {
            let created = self.dir.write(name).is_ok();
            let _ = self.dir.remove_file(name);
            created
        };
        creates("probe") && !creates("probe:?")
    }

    /// Makes room for files, once it is on record what each of them made way for.
    pub fn save(&self, moves: &[Move]) -> Result<Saved> {
        let parent = self.folder("saved")?;
        let name = format!("{:016x}", random::<u64>());
        parent.create_child(&name, true)?;
        let dir = parent.child(&name)?;
        let mut record = dir.write_new(RECORD)?;
        record.write_all(&serde_json::to_vec(moves)?)?;
        record.sync_all()?;
        dir.sync()?;
        parent.sync()?;
        Ok(Saved { parent, name, dir })
    }

    /// Completes or undoes what an interruption left. Returns the files that
    /// have to wait here until the reason for that is gone.
    pub fn recover(&self, control: &Control) -> Result<Vec<(String, Reason)>> {
        let mut waiting = Vec::new();
        let open = |name| match self.dir.child(name) {
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            dir => dir.map(Some),
        };
        if let Some(parent) = open("saved")? {
            for name in names(&parent)? {
                let saved = Saved {
                    dir: parent.child(&name)?,
                    parent: parent.try_clone()?,
                    name,
                };
                waiting.extend(self.undo(&saved, control)?);
                saved.close();
            }
        }
        if let Some(incoming) = open("incoming")? {
            for name in names(&incoming)? {
                missing_is_fine(incoming.remove_file(&name))?;
            }
        }
        if let Some(partial) = open("partial")? {
            let now = SystemTime::now().duration_since(UNIX_EPOCH);
            let limit = now.unwrap_or_default().saturating_sub(KEEP_PARTS);
            for name in names(&partial)? {
                let part = partial.look(&name)?;
                if part.is_some_and(|(_, r)| u128::from(r.changed) < limit.as_nanos()) {
                    missing_is_fine(partial.remove_file(&name))?;
                }
            }
        }
        Ok(waiting)
    }

    fn undo(&self, saved: &Saved, control: &Control) -> Result<Vec<(String, Reason)>> {
        // Files only move here once the record is complete.
        let moves: Vec<Move> = match read_all(&saved.dir, RECORD) {
            Ok(record) => serde_json::from_slice(&record).unwrap_or_default(),
            Err(e) if e.kind() == ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e.into()),
        };
        let mut waiting = Vec::new();
        for slot in names(&saved.dir)?.iter().filter(|name| *name != RECORD) {
            let known = moves.iter().find(|m| m.slot.to_string() == **slot);
            let result = match known {
                Some(known) => self.settle(saved, slot, known, control),
                None => rescue(&saved.dir, slot, &self.home, "a file", control),
            };
            if let Err(e) = result {
                control.check()?;
                let path = known.map_or(WORK, |known| &known.path);
                waiting.push((path.to_owned(), Reason::of(&e)));
            }
        }
        Ok(waiting)
    }

    fn settle(&self, saved: &Saved, slot: &str, known: &Move, control: &Control) -> Result<()> {
        let mut folder = self.home.try_clone()?;
        let (folders, name) = known.path.rsplit_once('/').unwrap_or(("", &known.path));
        for part in folders.split('/').filter(|part| !part.is_empty()) {
            folder = match folder.child(part) {
                // Its folder is gone, but the file must not be.
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    return rescue(&saved.dir, slot, &self.home, &known.path, control);
                }
                child => child?,
            };
        }
        let replaced = match known.new {
            Some(new) if folder.kind(name)? == Some(Kind::File) => {
                hash_file(&folder.read(name)?, control)?.0 == new
            }
            _ => false,
        };
        if replaced {
            saved.finish(slot, &folder, known.keep_as.as_deref(), control)
        } else {
            restore(&saved.dir, slot, &folder, name, control)
        }
    }
}

impl Saved {
    /// Lets go of a file whose replacement has its name for good.
    pub fn finish(
        &self,
        slot: &str,
        folder: &Dir,
        keep_as: Option<&str>,
        control: &Control,
    ) -> Result<()> {
        let Some(name) = keep_as else {
            return Ok(self.dir.remove_file(slot)?);
        };
        restore(&self.dir, slot, folder, name, control)
    }

    /// Removes this folder, unless files still wait in it.
    pub fn close(self) {
        if names(&self.dir).is_ok_and(|names| names.iter().all(|name| name == RECORD)) {
            let _ = self.dir.remove_file(RECORD);
            drop(self.dir); // Windows does not remove an open folder.
            let _ = self.parent.remove_child(&self.name);
        }
    }
}

/// Puts a file back, beside whatever took its name in the meantime.
pub fn restore(saved: &Dir, slot: &str, folder: &Dir, name: &str, control: &Control) -> Result<()> {
    match saved.rename(slot, folder, name) {
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {
            rescue(saved, slot, folder, name, control)
        }
        result => {
            result?;
            folder.sync()?;
            Ok(saved.sync()?)
        }
    }
}

fn rescue(saved: &Dir, slot: &str, folder: &Dir, name: &str, control: &Control) -> Result<()> {
    let copy = format!("lansync-recovered-{:032x}", random::<u128>());
    saved.rename(slot, folder, &copy)?;
    folder.sync()?;
    saved.sync()?;
    control.emit(Event::Recovered {
        name: name.to_owned(),
        copy,
    });
    Ok(())
}

/// Gives a folder that exists with other upper and lower case this name.
// Not every system takes a direct move for a change.
pub fn respell(parent: &Dir, name: &str) -> io::Result<()> {
    let between = format!("lansync-renaming-{:016x}", random::<u64>());
    parent.rename(name, parent, &between)?;
    parent.rename(&between, parent, name)
}

/// Opens a folder on the way to a file, which may not exist yet. Also returns
/// whether the parent has to be synced for this to last.
pub fn step(parent: &Dir, name: &str, create: bool, ignores_case: bool) -> Result<(Dir, bool)> {
    let mut changed = false;
    match parent.kind(name)? {
        None if create => {
            match parent.create_child(name, false) {
                Err(e) if e.kind() == ErrorKind::AlreadyExists => (),
                result => result?,
            }
            parent.inherit(name)?;
            changed = true;
        }
        // It takes this spelling, unless that would also rename files in it.
        Some(Kind::Folder) if create && ignores_case && !parent.has(name)? => {
            ensure!(
                !holds_files(&parent.child(name)?)?,
                "a folder whose name only differs in upper and lower case from {name:?} is in the way"
            );
            respell(parent, name)?;
            changed = true;
        }
        Some(Kind::File) => anyhow::bail!("a file named {name:?} is in the way"),
        Some(Kind::Other) => anyhow::bail!("a link named {name:?} is in the way"),
        None | Some(Kind::Folder) => (),
    }
    Ok((parent.child(name)?, changed))
}
