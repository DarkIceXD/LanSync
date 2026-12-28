//! All peer paths are resolved one component at a time below an open folder.
//! A displaced file stays recoverable until its replacement is durable.
mod batch;
mod work;

pub use batch::{Batch, Change, Incoming, LARGE};

use crate::{
    choice::{Choice, Keep},
    control::{Control, Reason},
    model::{Content, Digest, MAX_FILES},
    names::Limits,
    os::{self, Dir, Kind},
};
use anyhow::{Context, Result, bail, ensure};
use rand::random;
use serde::{Deserialize, Serialize};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    ffi::{OsStr, OsString},
    fmt,
    fs::{self, File, TryLockError},
    io::{self, ErrorKind, Read, Write},
    path::Path,
    rc::Rc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use work::Work;
use xxhash_rust::xxh3::Xxh3;

/// How many folders to keep open for later. Systems limit that.
const MAX_OPEN: usize = 64;

const WORK: &str = ".lansync-work";
const MARKER: &[u8] = b"lansync-dir-v1\n";

pub fn check_path(path: &str) -> Result<()> {
    ensure!(
        path.len() <= 4095
            && path.split('/').all(|part| !part.is_empty()
                && part != "."
                && part != ".."
                && !part.eq_ignore_ascii_case(WORK)
                && part.len() <= 255
                && !part.contains('\0')),
        "invalid sync path {path:?}"
    );
    Ok(())
}

/// Another program is still writing the file, or keeps it to itself. It can
/// sync once that is done.
#[derive(Debug)]
pub struct Changing;

impl fmt::Display for Changing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("another program is still changing or using the file")
    }
}
impl std::error::Error for Changing {}

// Also says so of a file that is gone, unlike the scan expected.
fn unless_in_use<T>(result: io::Result<T>) -> Result<T> {
    result.map_err(
        |e| match e.kind() == ErrorKind::NotFound || os::in_use(&e) {
            true => Changing.into(),
            false => e.into(),
        },
    )
}

/// Differs whenever a file or its content changed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Revision {
    pub len: u64,
    pub id: u64,
    /// When that was, in nanoseconds since 1970.
    pub changed: u64,
}

// Also returns the revision that has this content.
fn hash_file(mut file: &File, control: &Control) -> Result<(Digest, Revision)> {
    const CHECK: usize = 16 << 20;
    let revision = os::revision(file)?;
    let mut hash = Xxh3::new();
    let mut buffer = [0; 65536];
    let mut unchecked = 0;
    loop {
        control.check()?;
        let n = unless_in_use(file.read(&mut buffer))?;
        hash.update(&buffer[..n]);
        unchecked += n;
        // A large file that is still being written need not be read to its end.
        if n == 0 || unchecked >= CHECK {
            ensure!(os::revision(file)? == revision, Changing);
            unchecked = 0;
        }
        if n == 0 {
            return Ok((Digest::of(&hash), revision));
        }
    }
}

fn holds_files(dir: &Dir) -> io::Result<bool> {
    for name in dir.names()? {
        let Some(name) = name.to_str() else {
            return Ok(true);
        };
        let holds = match dir.kind(name)? {
            Some(Kind::Folder) => holds_files(&dir.child(name)?)?,
            other => other.is_some(),
        };
        if holds {
            return Ok(true);
        }
    }
    Ok(false)
}

/// A digest that outlives its scan, so that files need not be read again.
#[derive(Clone, Serialize, Deserialize)]
pub struct Observed {
    revision: Revision,
    hash: Digest,
    #[serde(skip, default = "Instant::now")]
    since: Instant,
    /// Whether the digest is certain. Otherwise, the file is read once more later.
    #[serde(skip, default = "settled")]
    settled: bool,
}

fn settled() -> bool {
    true
}

// Coarse timestamps and unwritten memory maps can hide an edit made just after
// another one, so only a digest taken a while after the last change is certain.
// Until then, a hidden edit just syncs late: nothing replaces or deletes a file
// without comparing its content.
const SETTLE: Duration = Duration::from_secs(60);

/// How much a scan reads only to become certain.
const REREAD: u64 = 256 << 20;

fn since(revision: &Revision) -> Duration {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.unwrap_or_default()
        .saturating_sub(Duration::from_nanos(revision.changed))
}

#[derive(Debug, Default)]
pub struct Scan {
    pub files: BTreeMap<String, Content>,
    /// The files and folders that cannot sync for now.
    pub skipped: BTreeMap<String, Reason>,
    pub hashed_bytes: u64,
    /// How much of that was to become certain.
    reread: u64,
}

impl Scan {
    pub fn skip(&mut self, path: impl Into<String>, reason: Reason) {
        self.skipped.insert(path.into(), reason);
    }

    /// Why this file or a folder that leads to it does not sync.
    pub fn reason(&self, path: &str) -> Option<&Reason> {
        if self.skipped.is_empty() {
            return None;
        }
        let folders = path.match_indices('/').map(|(end, _)| &path[..end]);
        folders
            .chain([path])
            .find_map(|step| self.skipped.get(step))
    }
}

/// Tells deleted files from those that a scan had other reasons to leave out.
pub struct Search<'a> {
    tree: &'a Tree<'a>,
    folders: HashMap<String, (Dir, HashSet<OsString>)>,
}

impl Search<'_> {
    // A folder may take a deleted file's name, and a file a deleted folder's.
    pub fn deleted(&mut self, path: &str) -> Result<bool> {
        check_path(path)?;
        let mut above = 0;
        loop {
            let folder = path[..above].trim_end_matches('/');
            // The paths come in order, so folders that are done do not return.
            if self.folders.len() >= MAX_OPEN {
                self.folders.clear();
            }
            if !self.folders.contains_key(folder) {
                let dir = self.tree.folder(folder)?;
                let names = dir.names()?.into_iter().collect();
                self.folders.insert(folder.to_owned(), (dir, names));
            }
            let (dir, names) = &self.folders[folder];
            let end = path[above..].find('/').map(|end| above + end);
            let name = &path[above..end.unwrap_or(path.len())];
            let kind = dir.kind(name)?;
            // Where names ignore case, only the list tells how this one is spelled.
            if !names.contains(OsStr::new(name)) && (kind.is_none() || self.tree.work.ignores_case)
            {
                return Ok(true);
            }
            match (kind, end) {
                (None, _) | (Some(Kind::Folder), None) | (Some(Kind::File), Some(_)) => {
                    return Ok(true);
                }
                (Some(Kind::File), None) => return Ok(false),
                (Some(Kind::Folder), Some(end)) => above = end + 1,
                (Some(Kind::Other), _) => {
                    bail!("{name:?} was replaced by a link or special file; restore or delete it")
                }
            }
        }
    }
}

/// What is known in advance about storing files in a folder.
#[derive(Default)]
pub struct Room {
    folders: HashMap<String, (u64, Option<Reason>)>,
    drives: HashMap<u64, u64>,
}

/// A change that did not work out here, although nothing spoke against it.
struct Failure {
    new: Option<Digest>,
    at: Instant,
    reason: Reason,
}

pub struct Tree<'a> {
    control: &'a Control,
    dir: Dir,
    work: Rc<Work>,
    _lock: os::Lock,
    pub limits: Limits,
    pub generation: Option<[u8; 16]>,
    observed: RefCell<BTreeMap<String, Observed>>,
    /// Whether `observed` has something new to remember.
    learned: Cell<bool>,
    /// The folders that other drives are mounted at.
    drives: RefCell<BTreeSet<String>>,
    failed: RefCell<HashMap<String, Failure>>,
    /// Numbers the files that arrive.
    arrivals: Cell<u64>,
}

fn recreate_root(path: &Path, id: [u8; 16]) -> Result<Dir> {
    let parent = path.parent().context("missing sync folder parent")?;
    let name = path.file_name().and_then(|name| name.to_str());
    let name = name.context("invalid sync folder name")?;
    fs::create_dir_all(parent)?;
    let parent = Dir::open(parent)?;
    // Publish the folder with its identity and recovery generation together.
    // A competing creator's folder must go through the normal marker checks.
    let staged = format!(".lansync-{:016x}", random::<u64>());
    parent.create_child(&staged, false)?;
    let result = (|| {
        let dir = parent.child(&staged)?;
        let work = Work::open(&dir, Some(id), true)?.context("missing work folder")?;
        let mut generation = work.dir.write_new("generation")?;
        generation.write_all(&random::<[u8; 16]>())?;
        generation.sync_all()?;
        work.dir.sync()?;
        drop((generation, work, dir)); // Windows does not move an open folder.
        parent.rename(&staged, &parent, name)?;
        parent.sync()?;
        anyhow::Ok(())
    })();
    if let Err(e) = result {
        let _ = fs::remove_dir_all(path.with_file_name(&staged));
        let taken = e.downcast_ref::<io::Error>();
        if taken.is_none_or(|e| e.kind() != ErrorKind::AlreadyExists) {
            return Err(e);
        }
    }
    Ok(Dir::open(path)?)
}

const MISSING_DRIVE: &str = "the drive that belongs here is missing; connect it, or delete this folder to delete its files on all devices";

impl<'a> Tree<'a> {
    pub fn register(path: &Path) -> Result<[u8; 16]> {
        let work = Work::open(&Dir::open(path)?, None, true)?;
        Ok(work.context("missing work folder")?.id)
    }

    pub fn open(path: &Path, id: [u8; 16], control: &'a Control) -> Result<Self> {
        let dir = match Dir::open(path) {
            Err(e) if e.kind() == ErrorKind::NotFound => recreate_root(path, id)
                .with_context(|| format!("creating sync folder {}", path.display()))?,
            result => result.context("opening the configured sync folder")?,
        };
        let work = Work::open(&dir, Some(id), false)
            .context("opening the sync folder")?
            .context("sync folder marker is missing; check the mount or folder path")?;
        let lock = work
            .dir
            .write("lock")
            .context("opening the sync folder lock")?;
        let lock = match os::lock(lock, id) {
            Err(TryLockError::WouldBlock) => bail!("another process is syncing this folder"),
            result => result.context("locking the sync folder")?,
        };
        let optional = |name| match work.dir.read(name) {
            Ok(mut file) => {
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes)?;
                Ok(Some(bytes))
            }
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        };
        let generation = optional("generation")?
            .map(|bytes| bytes.try_into().ok().context("the sync folder is damaged"))
            .transpose()?;
        let drives = optional("drives")?.map(|text| serde_json::from_slice(&text));
        Ok(Self {
            control,
            _lock: lock,
            limits: Limits {
                ignores_case: work.ignores_case,
                refuses_characters: cfg!(windows) || work.refuses_characters(),
            },
            dir,
            work: work.into(),
            generation,
            observed: RefCell::default(),
            learned: Cell::default(),
            drives: RefCell::new(drives.transpose().unwrap_or_default().unwrap_or_default()),
            failed: RefCell::default(),
            arrivals: Cell::default(),
        })
    }

    /// Restores what `learned` returned in an earlier run.
    pub fn recall(&self, observed: BTreeMap<String, Observed>) {
        *self.observed.borrow_mut() = observed;
    }

    /// Returns the certain digests if there are new ones.
    pub fn learned(&self) -> Option<BTreeMap<String, Observed>> {
        self.learned.replace(false).then(|| {
            let observed = self.observed.borrow();
            let certain = observed.iter().filter(|(_, observed)| observed.settled);
            certain.map(|(path, o)| (path.clone(), o.clone())).collect()
        })
    }

    fn folder(&self, path: &str) -> io::Result<Dir> {
        let parts = path.split('/').filter(|part| !part.is_empty());
        parts.fold(self.dir.try_clone(), |dir, part| dir?.child(part))
    }

    fn parent<'p>(&self, path: &'p str) -> Result<(Dir, &'p str)> {
        check_path(path)?;
        let (folder, name) = path.rsplit_once('/').unwrap_or(("", path));
        Ok((self.folder(folder)?, name))
    }

    pub fn read(&self, path: &str) -> Result<File> {
        let (dir, name) = self.parent(path)?;
        unless_in_use(dir.read(name))
    }

    // Unlike the manifest, this also sees empty folders and dangling links.
    pub fn vacant(&self, path: &str) -> Result<bool> {
        let (dir, name) = self.parent(path)?;
        Ok(dir.kind(name)?.is_none())
    }

    fn digest(&self, path: &str) -> Result<Digest> {
        Ok(hash_file(&self.read(path)?, self.control)?.0)
    }

    pub fn verify(&self, path: &str, hash: Digest) -> Result<()> {
        ensure!(self.digest(path)? == hash, Changing);
        Ok(())
    }

    pub fn search(&self) -> Search<'_> {
        Search {
            tree: self,
            folders: HashMap::new(),
        }
    }

    // Reads a file, unless its digest is known.
    fn content(
        &self,
        path: &str,
        dir: &Dir,
        name: &str,
        revision: Revision,
        scan: &mut Scan,
    ) -> Result<Content> {
        let mut observed = self.observed.borrow_mut();
        let known = observed.get(path).filter(|o| o.revision == revision);
        if let Some(known) = known {
            let quiet = since(&revision) >= SETTLE || known.since.elapsed() >= SETTLE;
            if known.settled || !quiet || scan.reread >= REREAD {
                return Ok(Content {
                    hash: known.hash,
                    size: revision.len,
                });
            }
            scan.reread += revision.len;
        }
        let seen = known.map(|known| known.since);
        let quiet = seen.is_some_and(|seen| seen.elapsed() >= SETTLE);
        let started = SystemTime::now();
        let (hash, revision) = hash_file(&unless_in_use(dir.read(name))?, self.control)?;
        scan.hashed_bytes += revision.len;
        let age = started.duration_since(UNIX_EPOCH).unwrap_or_default();
        let age = age.saturating_sub(Duration::from_nanos(revision.changed));
        let settled = quiet || age >= SETTLE;
        self.learned.set(self.learned.get() || settled);
        observed.insert(
            path.to_owned(),
            Observed {
                revision,
                hash,
                since: seen.unwrap_or_else(Instant::now),
                settled,
            },
        );
        Ok(Content {
            hash,
            size: revision.len,
        })
    }

    /// Lists all files. What cannot sync must not hold up the rest, so it is
    /// only reported.
    pub fn scan(&self) -> Result<Scan> {
        let mut scan = Scan::default();
        self.walk(&self.dir, "", &mut scan)?;
        let mut observed = self.observed.borrow_mut();
        let before = observed.len();
        observed.retain(|path, _| scan.files.contains_key(path));
        self.learned
            .set(self.learned.get() || observed.len() != before);
        // A folder that is gone no longer waits for its drive.
        let exists = |path: &String| scan.reason(path).is_some() || self.folder(path).is_ok();
        let mut drives = self.drives.borrow().clone();
        drives.retain(exists);
        self.remember_drives(drives)?;
        Ok(scan)
    }

    fn walk(&self, dir: &Dir, prefix: &str, scan: &mut Scan) -> Result<()> {
        self.control.check()?;
        let root = prefix.is_empty();
        let names = match dir.names() {
            Err(e) if !root => {
                scan.skip(prefix, Reason::of(&e.into()));
                return Ok(());
            }
            names => names.context("reading the sync folder")?,
        };
        if names.iter().any(|name| name == WORK) {
            let work = match root {
                true => Ok(Some(Rc::clone(&self.work))),
                false => Work::open(dir, Some(self.work.id), false).map(|work| work.map(Rc::new)),
            };
            match work.and_then(|work| work.map_or(Ok(vec![]), |w| w.recover(self.control))) {
                Ok(waiting) => {
                    for (path, reason) in waiting {
                        scan.skip(join(prefix, &path), reason);
                    }
                }
                Err(e) if !root => {
                    self.control.check()?;
                    scan.skip(prefix, Reason::of(&e));
                    return Ok(());
                }
                Err(e) => return Err(e).context("recovering the sync folder"),
            }
        } else {
            ensure!(!root, "the sync folder's marker disappeared during sync");
        }
        for name in dir_names(dir, names, root)? {
            if name == WORK {
                continue;
            }
            let Some(name) = name.to_str() else {
                let shown = join(prefix, &name.to_string_lossy());
                scan.skip(shown, Reason::blocked("its name is not Unicode; rename it"));
                continue;
            };
            let path = join(prefix, name);
            if scan.skipped.contains_key(&path) {
                continue;
            }
            if check_path(&path).is_err() {
                scan.skip(path, Reason::blocked("its path is too long or reserved"));
                continue;
            }
            match self.visit(dir, name, &path, scan) {
                Ok(()) => (),
                // It is gone since the folder was read.
                Err(e) if is_missing(&e) => (),
                Err(e) if e.is::<TooManyFiles>() => return Err(e),
                Err(e) => {
                    self.control.check()?;
                    scan.skip(path, Reason::of(&e));
                }
            }
        }
        Ok(())
    }

    fn visit(&self, dir: &Dir, name: &str, path: &str, scan: &mut Scan) -> Result<()> {
        match dir.look(name)? {
            Some((Kind::Folder, _)) => {
                let child = dir.child(name)?;
                if self.drive_missing(dir, &child, path)? {
                    bail!(MISSING_DRIVE);
                }
                self.walk(&child, path, scan)
            }
            Some((Kind::File, revision)) => {
                let content = self.content(path, dir, name, revision, scan)?;
                ensure!(scan.files.len() < MAX_FILES, TooManyFiles);
                scan.files.insert(path.to_owned(), content);
                Ok(())
            }
            // A link, or deleted since it was listed.
            Some((Kind::Other, _)) | None => Ok(()),
        }
    }

    // Without its drive, a folder is empty. That does not mean that its files
    // were deleted.
    fn drive_missing(&self, dir: &Dir, child: &Dir, path: &str) -> Result<bool> {
        let mounted = child.device()? != dir.device()?;
        if mounted == self.drives.borrow().contains(path) {
            return Ok(false);
        }
        if !mounted && child.names()?.is_empty() {
            return Ok(true);
        }
        let mut drives = self.drives.borrow().clone();
        match mounted {
            true => drives.insert(path.to_owned()),
            false => drives.remove(path),
        };
        self.remember_drives(drives)?;
        Ok(false)
    }

    fn remember_drives(&self, drives: BTreeSet<String>) -> Result<()> {
        if *self.drives.borrow() == drives {
            return Ok(());
        }
        let dir = &self.work.dir;
        let mut file = dir.write("drives.new")?;
        file.set_len(0)?;
        file.write_all(&serde_json::to_vec(&drives)?)?;
        file.sync_all()?;
        drop(file);
        match dir.remove_file("drives") {
            Err(e) if e.kind() == ErrorKind::NotFound => (),
            result => result?,
        }
        dir.rename("drives.new", dir, "drives")?;
        dir.sync()?;
        self.drives.replace(drives);
        Ok(())
    }

    /// Why a change that another device made cannot happen here, as far as
    /// that shows in advance. This much of the file arrived already.
    pub fn obstacle(
        &self,
        path: &str,
        new: Option<Content>,
        arrived: u64,
        room: &mut Room,
    ) -> Option<Reason> {
        if let Some(failure) = self.failed.borrow().get(path)
            && failure.new == new.map(|new| new.hash)
            && failure.at.elapsed() < Self::RETRY
        {
            return Some(failure.reason.clone());
        }
        let folder = path.rsplit_once('/').map_or("", |(folder, _)| folder);
        let (device, reason) = room.folders.entry(folder.to_owned()).or_insert_with(|| {
            self.examine(folder, &mut room.drives)
                .unwrap_or_else(|e| (0, Some(Reason::of(&e))))
        });
        if reason.is_some() {
            return reason.clone();
        }
        let size = new.map_or(0, |new| new.size).saturating_sub(arrived);
        let free = room.drives.get_mut(device)?;
        if size > *free {
            return Some(Reason::blocked("there is not enough free space"));
        }
        *free -= size;
        None
    }

    /// How long to wait before a file that failed is transferred again.
    const RETRY: Duration = Duration::from_secs(300);
    /// The space to leave for others.
    const RESERVE: u64 = 32 << 20;

    // Looks at the last folder on the way that exists already.
    fn examine(
        &self,
        folder: &str,
        drives: &mut HashMap<u64, u64>,
    ) -> Result<(u64, Option<Reason>)> {
        let mut dir = self.dir.try_clone()?;
        for part in folder.split('/').filter(|part| !part.is_empty()) {
            match dir.kind(part)? {
                Some(Kind::Folder) => dir = dir.child(part)?,
                // A file can make way for the folder in the same round.
                _ => break,
            }
        }
        let device = dir.device()?;
        if let std::collections::hash_map::Entry::Vacant(drive) = drives.entry(device) {
            // Not every drive tells.
            let free = dir.free().unwrap_or(u64::MAX);
            drive.insert(free.saturating_sub(Self::RESERVE));
        }
        let refused = || Reason::of(&io::Error::from(ErrorKind::PermissionDenied).into());
        Ok((device, (!dir.writable()).then(refused)))
    }

    /// Keeps a file that could not be stored from being sent again at once.
    pub fn failed(&self, path: &str, new: Option<Content>, reason: &Reason) {
        let failure = Failure {
            new: new.map(|new| new.hash),
            at: Instant::now(),
            reason: reason.clone(),
        };
        self.failed.borrow_mut().insert(path.to_owned(), failure);
    }

    pub fn batch(&self) -> Batch<'_> {
        Batch::new(self)
    }

    /// Carries out what the user chose. Deletes the version they dropped.
    pub fn settle(&self, choice: &Choice, keep: Keep) -> Result<()> {
        if self.vacant(&choice.copy)? {
            return Ok(()); // Someone settled this already.
        }
        // Both versions are in the same folder.
        let (parent, copy) = self.parent(&choice.copy)?;
        let mut change = Change {
            path: &choice.copy,
            former: None,
            new: None,
            keep_as: None,
        };
        let chosen;
        match keep {
            Keep::Original => {
                ensure!(
                    !self.vacant(&choice.path)?,
                    "{:?} was deleted; keep the other version instead",
                    choice.path
                );
                change.former = Some(self.digest(&choice.copy)?);
            }
            Keep::Copy => {
                chosen = batch::New::existing(parent, copy, self.control)?;
                change.path = &choice.path;
                change.new = Some(&chosen);
                if !self.vacant(&choice.path)? {
                    change.former = Some(self.digest(&choice.path)?);
                }
            }
            Keep::Both => {
                for attempt in 1.. {
                    let path = choice.separate(attempt);
                    let new = path.rsplit('/').next().unwrap();
                    match parent.rename(copy, &parent, new) {
                        Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                        result => result?,
                    }
                    break;
                }
                return Ok(parent.sync()?);
            }
        }
        let result = self.batch().apply(&[change]).pop();
        result.context("nothing changed")?
    }
}

fn join(prefix: &str, name: &str) -> String {
    match prefix {
        "" => name.to_owned(),
        prefix => format!("{prefix}/{name}"),
    }
}

// Recovery can have brought files back since the names were read.
fn dir_names(dir: &Dir, names: Vec<OsString>, root: bool) -> Result<Vec<OsString>> {
    Ok(match root || names.iter().any(|name| name == WORK) {
        true => dir.names()?,
        false => names,
    })
}

fn is_missing(error: &anyhow::Error) -> bool {
    let missing = |e: &io::Error| e.kind() == ErrorKind::NotFound;
    error.downcast_ref::<io::Error>().is_some_and(missing)
}

#[derive(Debug)]
struct TooManyFiles;

impl fmt::Display for TooManyFiles {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the sync folder has more than {MAX_FILES} files")
    }
}
impl std::error::Error for TooManyFiles {}

#[cfg(test)]
mod tests;
