//! Changes files together, so that one wait for the disk covers all of them.
use super::{
    Changing, MAX_OPEN, Observed, Tree, check_path, hash_file, holds_files, is_missing,
    unless_in_use,
    work::{Move, Saved, Work, restore, step},
};
use crate::{
    control::Control,
    model::{Content, Digest},
    os::{self, Dir, Kind, Mount},
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs::File,
    io::{self, ErrorKind, Read, Seek, SeekFrom, Write},
    rc::Rc,
    thread,
    time::Instant,
};
use xxhash_rust::xxh3::Xxh3;

/// Files from this size on continue after an interruption where it left off.
pub const LARGE: u64 = 4 << 20;

/// A file that can take its place.
pub struct New {
    folder: Dir,
    name: String,
    file: File,
    hash: Digest,
    written: bool,
}

impl New {
    /// A file that is in the sync folder already.
    pub fn existing(folder: Dir, name: &str, control: &Control) -> Result<Self> {
        let file = unless_in_use(folder.read(name))?;
        Ok(Self {
            hash: hash_file(&file, control)?.0,
            name: name.to_owned(),
            written: false,
            folder,
            file,
        })
    }
}

/// A file that arrives from another device.
pub struct Incoming {
    new: New,
    content: Xxh3,
    /// Whether the part that arrived is worth keeping.
    keep: bool,
}

impl Incoming {
    pub fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.new.file.write_all(bytes)?;
        self.content.update(bytes);
        Ok(())
    }

    /// Checks that all of it arrived.
    pub fn finish(&mut self) -> Result<()> {
        if Digest::of(&self.content) != self.new.hash {
            self.keep = false;
            bail!(Changing);
        }
        Ok(())
    }

    pub fn ready(&self) -> &New {
        &self.new
    }
}

// Once it is in its place, there is nothing left to remove.
impl Drop for Incoming {
    fn drop(&mut self) {
        if !self.keep {
            let _ = self.new.folder.remove_file(&self.new.name);
        }
    }
}

pub struct Change<'a> {
    pub path: &'a str,
    /// The content that the file must still have. Without it, there must be no file.
    pub former: Option<Digest>,
    pub new: Option<&'a New>,
    /// The name beside it that the former file takes instead of going away.
    pub keep_as: Option<&'a str>,
}

/// A folder in which files change.
struct Place {
    dir: Dir,
    mount: Mount,
    work: Rc<Work>,
    /// How much of a path leads to the folder that `work` is in.
    home: usize,
}

pub struct Batch<'t> {
    tree: &'t Tree<'t>,
    places: HashMap<String, Rc<Place>>,
    /// The folders with new ones in them, which are not durable yet.
    grown: HashMap<String, Rc<Place>>,
    /// The parts of files that `arrived` told of.
    claimed: BTreeSet<Digest>,
}

fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

impl<'t> Batch<'t> {
    pub fn new(tree: &'t Tree<'t>) -> Self {
        Self {
            tree,
            places: HashMap::new(),
            grown: HashMap::new(),
            claimed: BTreeSet::new(),
        }
    }

    fn place(&mut self, folder: &str, create: bool) -> Result<Rc<Place>> {
        if let Some(place) = self.places.get(folder) {
            return Ok(place.clone());
        }
        let place = if folder.is_empty() {
            Place {
                dir: self.tree.dir.try_clone()?,
                mount: self.tree.dir.mount()?,
                work: self.tree.work.clone(),
                home: 0,
            }
        } else {
            let (path, name) = split(folder);
            let above = self.place(path, create)?;
            let (dir, grown) = step(&above.dir, name, create, above.work.ignores_case)?;
            if grown {
                self.grown.insert(path.to_owned(), above.clone());
            }
            let mount = dir.mount()?;
            let (work, home) = if mount == above.mount {
                (above.work.clone(), above.home)
            } else {
                let work = Work::open(&dir, Some(self.tree.work.id), true)?;
                let work = work.context("missing work folder")?;
                (work.into(), folder.len() + 1)
            };
            Place {
                dir,
                mount,
                work,
                home,
            }
        };
        let place = Rc::new(place);
        if self.places.len() >= MAX_OPEN {
            self.places.clear();
        }
        self.places.insert(folder.to_owned(), place.clone());
        Ok(place)
    }

    /// How much of a file arrived before an interruption. Files with the same
    /// content share that part, and only the first one can continue with it.
    pub fn arrived(&mut self, path: &str, new: Content) -> u64 {
        if new.size < LARGE {
            return 0;
        }
        let find = |place: Rc<Place>| -> io::Result<u64> {
            let part = place.work.dir.child("partial")?;
            let part = part.look(&new.hash.to_string())?;
            Ok(part.map_or(0, |(_, revision)| revision.len))
        };
        let place = check_path(path).and_then(|()| self.place(split(path).0, false));
        let arrived = place.ok().and_then(|place| find(place).ok());
        let arrived = arrived.filter(|size| (1..=new.size).contains(size));
        arrived
            .filter(|_| self.claimed.insert(new.hash))
            .unwrap_or(0)
    }

    /// Prepares for a file of which this much arrived before.
    pub fn incoming(&mut self, path: &str, new: Content, arrived: u64) -> Result<Incoming> {
        check_path(path)?;
        let place = self.place(split(path).0, true)?;
        let mut content = Xxh3::new();
        let large = new.size >= LARGE;
        let (folder, name, file);
        if large {
            folder = place.work.folder("partial")?;
            name = new.hash.to_string();
            if arrived > 0 {
                self.repeat(folder.read(&name)?, arrived, &mut content)?;
            }
            let mut part = folder.write(&name)?;
            part.set_len(arrived)?;
            part.seek(SeekFrom::Start(arrived))?;
            file = part;
        } else {
            folder = place.work.folder("incoming")?;
            let number = self.tree.arrivals.get();
            self.tree.arrivals.set(number + 1);
            name = number.to_string();
            file = folder.write_new(&name)?;
        }
        Ok(Incoming {
            new: New {
                folder,
                name,
                file,
                hash: new.hash,
                written: true,
            },
            content,
            keep: large,
        })
    }

    fn repeat(&self, mut part: File, mut left: u64, content: &mut Xxh3) -> Result<()> {
        let mut buffer = [0; 65536];
        while left > 0 {
            self.tree.control.check()?;
            let size = left.min(buffer.len() as u64) as usize;
            part.read_exact(&mut buffer[..size])?;
            content.update(&buffer[..size]);
            left -= size as u64;
        }
        Ok(())
    }

    /// Makes the changes that are possible, each of them durably and at once.
    pub fn apply(&mut self, changes: &[Change]) -> Vec<Result<()>> {
        let control = self.tree.control;
        let mut results = persist(changes);
        let mut places = Vec::new();
        for (change, result) in changes.iter().zip(&mut results) {
            let folder = split(change.path).0;
            let place = match result {
                Ok(()) => self.place(folder, change.new.is_some()),
                Err(_) => {
                    places.push(None);
                    continue;
                }
            };
            places.push(match place {
                Ok(place) => Some(place),
                Err(e) => {
                    let gone = change.new.is_none() && is_missing(&e);
                    *result = Err(if gone { Changing.into() } else { e });
                    None
                }
            });
        }

        // What makes way has to be on record first.
        let mut moves: BTreeMap<&str, (Rc<Work>, Vec<Move>)> = BTreeMap::new();
        for (slot, (change, place)) in changes.iter().zip(&places).enumerate() {
            if let (Some(_), Some(place)) = (change.former, place) {
                let (home, path) = change.path.split_at(place.home);
                let of_drive = moves.entry(home);
                let of_drive = of_drive.or_insert_with(|| (place.work.clone(), Vec::new()));
                of_drive.1.push(Move {
                    slot,
                    path: path.to_owned(),
                    new: change.new.map(|new| new.hash),
                    keep_as: change.keep_as.map(str::to_owned),
                });
            }
        }
        let mut saved: BTreeMap<&str, Saved> = BTreeMap::new();
        for (home, (work, moves)) in moves {
            match work.save(&moves) {
                Ok(folder) => drop(saved.insert(home, folder)),
                Err(e) => {
                    for Move { slot, .. } in moves {
                        results[slot] = Err(anyhow!("{e:#}"));
                        places[slot] = None;
                    }
                }
            }
        }

        let mut touched = std::mem::take(&mut self.grown);
        for (slot, change) in changes.iter().enumerate() {
            let Some(place) = &places[slot] else {
                continue;
            };
            let folder = change.former.and(saved.get(&change.path[..place.home]));
            results[slot] = exchange(change, place, folder.map(|f| &f.dir), slot, control);
            touched.insert(split(change.path).0.to_owned(), place.clone());
        }

        // The new names are durable before anything goes away.
        let dirs = saved.values().map(|saved| &saved.dir);
        let dirs: Vec<_> = dirs.chain(touched.values().map(|p| &p.dir)).collect();
        if let Some(e) = parallel(&dirs, |dir| dir.sync().err())
            .into_iter()
            .flatten()
            .next()
        {
            // The next scan sorts out what waits in the work folder.
            let failed = |_| Err(anyhow!("saving the changes: {e}"));
            return changes.iter().map(failed).collect();
        }
        for (slot, change) in changes.iter().enumerate() {
            let (Some(place), Ok(())) = (&places[slot], &results[slot]) else {
                continue;
            };
            if change.former.is_some()
                && let Some(saved) = saved.get(&change.path[..place.home])
            {
                let slot_name = slot.to_string();
                results[slot] = saved.finish(&slot_name, &place.dir, change.keep_as, control);
            }
            if let (Some(new), Ok(())) = (change.new, &results[slot]) {
                self.tree.remember(change.path, new);
            }
        }
        for saved in saved.into_values() {
            let _ = saved.dir.sync();
            saved.close();
        }
        results
    }
}

// A later batch takes the folders that exist for durable.
impl Drop for Batch<'_> {
    fn drop(&mut self) {
        for place in self.grown.values() {
            let _ = place.dir.sync();
        }
    }
}

impl Tree<'_> {
    // Saves reading the file again at the next scan.
    fn remember(&self, path: &str, new: &New) {
        if let Ok(revision) = os::revision(&new.file) {
            let observed = Observed {
                revision,
                hash: new.hash,
                since: Instant::now(),
                settled: false,
            };
            self.observed.borrow_mut().insert(path.to_owned(), observed);
        }
    }
}

// Drives and file systems combine what comes together.
fn parallel<T: Sync, U: Send>(items: &[T], work: impl Fn(&T) -> U + Copy + Send) -> Vec<U> {
    const THREADS: usize = 8;
    thread::scope(|scope| {
        let parts = items.chunks(items.len().div_ceil(THREADS).max(1));
        let workers: Vec<_> = parts
            .map(|part| scope.spawn(move || part.iter().map(work).collect::<Vec<_>>()))
            .collect();
        let results = workers.into_iter().map(|worker| worker.join());
        results
            .flat_map(|results| results.expect("saving files does not panic"))
            .collect()
    })
}

fn persist(changes: &[Change]) -> Vec<Result<()>> {
    let results = parallel(changes, |change| match change.new {
        Some(new) if new.written => new.file.sync_all(),
        _ => Ok(()),
    });
    let results = results.into_iter();
    results
        .map(|result| result.context("saving the file"))
        .collect()
}

// Capture by rename first, then check the bytes of the exact file being retired.
// An editor replacing the pathname during this step keeps its new file.
fn exchange(
    change: &Change,
    place: &Place,
    saved: Option<&Dir>,
    slot: usize,
    control: &Control,
) -> Result<()> {
    control.check()?;
    let name = split(change.path).1;
    let Some((expected, saved)) = change.former.zip(saved) else {
        return install(change, place, name, None);
    };
    let slot = slot.to_string();
    unless_in_use(place.dir.rename(name, saved, &slot))?;
    let result = unless_in_use(saved.read(&slot)).and_then(|former| {
        ensure!(hash_file(&former, control)?.0 == expected, Changing);
        install(change, place, name, Some(&former))
    });
    if result.is_err() {
        restore(saved, &slot, &place.dir, name, control)?;
    }
    result
}

fn install(change: &Change, place: &Place, name: &str, former: Option<&File>) -> Result<()> {
    let Some(new) = change.new else {
        return Ok(());
    };
    // Memory cards have no permissions.
    let _ = os::fit_in(&new.file, &place.dir, former);
    let mut result = new.folder.rename(&new.name, &place.dir, name);
    let taken = |e: &io::Error| e.kind() == ErrorKind::AlreadyExists;
    if result.as_ref().is_err_and(taken) {
        match place.dir.kind(name)? {
            // Its files moved or were deleted, which leaves the folder behind.
            Some(Kind::Folder) if remove_empty(&place.dir, name).is_ok() => {
                result = new.folder.rename(&new.name, &place.dir, name);
            }
            Some(Kind::Folder) => {
                bail!("a folder named {name:?} is in the way; move or delete it")
            }
            Some(Kind::File) if !place.dir.has(name)? => bail!(
                "a file whose name only differs in upper and lower case from {name:?} is in the way"
            ),
            Some(Kind::Other) => bail!("a link named {name:?} is in the way"),
            // The next scan finds this new file and compares both versions.
            Some(Kind::File) | None => bail!(Changing),
        }
    }
    result.context("storing the file")?;
    let _ = place.dir.inherit(name);
    Ok(())
}

fn remove_empty(parent: &Dir, name: &str) -> Result<()> {
    let dir = parent.child(name)?;
    ensure!(!holds_files(&dir)?, "not empty");
    for name in dir.names()? {
        remove_empty(&dir, name.to_str().context("unexpected name")?)?;
    }
    drop(dir); // Windows does not remove an open folder.
    Ok(parent.remove_child(name)?)
}
