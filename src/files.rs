//! All peer paths are resolved one component at a time below an open directory.
//! A displaced file stays recoverable until its replacement is durable.
use crate::{
    choice::{Choice, Keep},
    control::{Control, Event},
    model::{MAX_PATHS, digest, valid_hash},
};
use anyhow::{Context, Result, bail, ensure};
use rand::random;
use rustix::fs::{self as at, AtFlags, Dir, FileType, FlockOperation, Mode, OFlags, RenameFlags};
use rustix::io::Errno;
use rustix::path::Arg;
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fmt,
    fs::{self, File},
    io::{self, Read, Write},
    os::fd::{AsFd, OwnedFd},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::Path,
    time::{Duration, Instant},
};
use xxhash_rust::xxh3::Xxh3;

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

fn dir_at(parent: &File, name: &str, create: bool) -> io::Result<File> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    match at::openat(parent, name, flags, Mode::empty()) {
        Ok(fd) => Ok(fd.into()),
        Err(Errno::NOENT) if create => {
            match at::mkdirat(parent, name, Mode::RWXU) {
                Ok(()) => parent.sync_all()?,
                Err(Errno::EXIST) => (),
                Err(e) => return Err(e.into()),
            }
            Ok(at::openat(parent, name, flags, Mode::empty())?.into())
        }
        Err(e) => Err(e.into()),
    }
}
fn regular(parent: &File, name: &str) -> io::Result<File> {
    let file: File = at::openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?
    .into();
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("expected a regular file"));
    }
    Ok(file)
}
fn names(dir: &File) -> Result<Vec<String>> {
    let mut names = Vec::new();
    for ent in Dir::read_from(dir)? {
        let ent = ent?;
        let name = OsStr::from_bytes(ent.file_name().to_bytes());
        if name != "." && name != ".." {
            names.push(
                name.to_str()
                    .with_context(|| format!("the file name {name:?} is not UTF-8; rename it"))?
                    .to_owned(),
            );
        }
    }
    Ok(names)
}

/// Another program is still writing the file. It can sync once that is done.
#[derive(Debug)]
pub struct Changing;

impl fmt::Display for Changing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("another program is still changing the file")
    }
}
impl std::error::Error for Changing {}

type Revision = (u64, u64, u64, i64, i64);

fn revision(file: &File) -> io::Result<Revision> {
    let m = file.metadata()?;
    Ok((m.dev(), m.ino(), m.len(), m.ctime(), m.ctime_nsec()))
}
fn hash_file(mut file: &File, control: &Control) -> Result<String> {
    let before = revision(file)?;
    let mut hash = Xxh3::new();
    let mut buf = [0; 65536];
    loop {
        control.check()?;
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    ensure!(revision(file)? == before, Changing);
    Ok(digest(&hash))
}

// A digest that outlives its scan, so idle rounds need not read every file.
struct Observed {
    revision: Revision,
    since: Instant,
    hashed: Instant,
    hash: String,
}

impl Observed {
    // Coarse timestamps and dirty mmap pages can hide an edit made just after a
    // change, so only trust a digest taken once the metadata has settled.
    const SETTLE: Duration = Duration::from_secs(60);
    // Some filesystems report metadata loosely. Bound how long that can matter.
    const MAX_AGE: Duration = Duration::from_secs(600);

    fn trusted(&self, now: Instant) -> bool {
        self.hashed.duration_since(self.since) >= Self::SETTLE
            && now.duration_since(self.hashed) < Self::MAX_AGE
    }
}

// Moves a file or folder, but never over an existing one.
fn move_new(
    from: impl AsFd,
    old: impl Arg + Copy,
    to: impl AsFd,
    new: impl Arg + Copy,
) -> rustix::io::Result<()> {
    match at::renameat_with(&from, old, &to, new, RenameFlags::NOREPLACE) {
        #[cfg(target_os = "android")]
        Err(Errno::INVAL) => move_checked(from, old, to, new),
        result => result,
    }
}

// Android's shared storage offers neither NOREPLACE nor hard links. Looking
// first leaves a short gap in which another app could create the same name.
#[cfg(any(target_os = "android", test))]
fn move_checked(
    from: impl AsFd,
    old: impl Arg + Copy,
    to: impl AsFd,
    new: impl Arg + Copy,
) -> rustix::io::Result<()> {
    match at::statat(&to, new, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(_) => Err(Errno::EXIST),
        Err(Errno::NOENT) => at::renameat(from, old, to, new),
        Err(e) => Err(e),
    }
}
fn remove(dir: &File, name: &str) -> Result<()> {
    at::unlinkat(dir, name, AtFlags::empty())?;
    dir.sync_all()?;
    Ok(())
}
fn restore(saved: &File, parent: &File, name: &str, control: &Control) -> Result<()> {
    match move_new(saved, name, parent, name) {
        Ok(()) => (),
        Err(Errno::EXIST) => {
            let recovered = format!("lansync-recovered-{:032x}", random::<u128>());
            move_new(saved, name, parent, &recovered)?;
            control.emit(Event::Recovered {
                name: name.to_owned(),
                copy: recovered,
            });
        }
        Err(e) => return Err(e.into()),
    }
    parent.sync_all()?;
    saved.sync_all()?;
    Ok(())
}
fn recover(parent: &File, work: &File, control: &Control) -> Result<()> {
    match dir_at(work, "saved", false) {
        Ok(saved) => {
            for name in names(&saved)? {
                restore(&saved, parent, &name, control)?;
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    match at::unlinkat(work, "incoming", AtFlags::empty()) {
        Ok(()) => work.sync_all()?,
        Err(Errno::NOENT) => (),
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

fn marker(work: &File) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    regular(work, "owner")?.take(64).read_to_end(&mut bytes)?;
    Ok(bytes)
}

// Stopping between creating a work directory and syncing its marker leaves a
// directory that never held data. Anything else in it means it is not ours.
fn unfinished(work: &File) -> Result<bool> {
    match names(work)?.as_slice() {
        [] => Ok(true),
        [name] if name == "owner" => {
            let bytes = marker(work)?;
            Ok(bytes.len() < MARKER.len() + 16
                && (MARKER.starts_with(&bytes) || bytes.starts_with(MARKER)))
        }
        _ => Ok(false),
    }
}

// A folder that only holds our bookkeeping looks empty but cannot be deleted by
// file managers. Leave it truly empty; the next transfer registers it again.
fn retire(parent: &File, work: &File) -> Result<()> {
    if names(work)?.iter().any(|n| n != "owner" && n != "saved") {
        return Ok(());
    }
    for (dir, name, flags) in [
        (work, "saved", AtFlags::REMOVEDIR),
        (work, "owner", AtFlags::empty()),
        (parent, WORK, AtFlags::REMOVEDIR),
    ] {
        match at::unlinkat(dir, name, flags) {
            Ok(()) | Err(Errno::NOENT) => (),
            Err(e) => return Err(e.into()),
        }
    }
    parent.sync_all()?;
    Ok(())
}

// Register work directories before storing anything in them. An unavailable
// mount or an unrelated folder with the reserved name must never look empty.
fn work_dir(
    parent: &File,
    expected: Option<[u8; 16]>,
    create: bool,
) -> Result<Option<(File, [u8; 16])>> {
    if create {
        match at::mkdirat(parent, WORK, Mode::RWXU) {
            Ok(()) | Err(Errno::EXIST) => (),
            Err(e) => return Err(e.into()),
        }
    }
    let work = match dir_at(parent, WORK, false) {
        Ok(dir) => dir,
        Err(e) if !create && e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if unfinished(&work)? {
        if !create {
            return Ok(None);
        }
        let id = expected.unwrap_or_else(random);
        let mut marker = File::from(at::openat(
            &work,
            "owner",
            OFlags::WRONLY | OFlags::CREATE | OFlags::TRUNC | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?);
        marker.write_all(&[MARKER, &id].concat())?;
        marker.sync_all()?;
        work.sync_all()?;
        parent.sync_all()?;
        return Ok(Some((work, id)));
    }
    let id: [u8; 16] = marker(&work)
        .context("unrecognized .lansync-work directory")?
        .strip_prefix(MARKER)
        .context("invalid work directory marker")?
        .try_into()?;
    ensure!(
        expected.is_none_or(|e| e == id),
        "folder identity changed or another sync root is nested here"
    );
    Ok(Some((work, id)))
}

#[cfg(any(target_os = "android", test))]
fn android_folder_lock(
    file_lock: rustix::io::Result<OwnedFd>,
    id: [u8; 16],
) -> rustix::io::Result<OwnedFd> {
    use data_encoding::HEXLOWER;
    use rustix::net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType, bind, socket_with};

    match file_lock {
        Err(Errno::NOSYS | Errno::OPNOTSUPP) => (),
        result => return result,
    }

    // Shared storage can lack flock. An abstract socket reserves the folder's
    // marker ID across local profiles and is released even if the engine dies.
    let name = format!("net.lansync.folder.{}", HEXLOWER.encode(&id));
    let address = SocketAddrUnix::new_abstract_name(name.as_bytes())?;
    let socket = socket_with(
        AddressFamily::UNIX,
        SocketType::DGRAM,
        SocketFlags::CLOEXEC,
        None,
    )?;
    bind(&socket, &address)?;
    Ok(socket)
}

#[derive(Debug, Default, PartialEq)]
pub struct Scan {
    /// The digest of each file.
    pub files: BTreeMap<String, String>,
    /// Files without a digest, as they changed while they were read.
    pub changing: BTreeSet<String>,
    pub hashed_bytes: u64,
}

pub struct Tree<'a> {
    control: &'a Control,
    dir: File,
    _lock: OwnedFd,
    id: [u8; 16],
    pub generation: Option<[u8; 16]>,
    observed: RefCell<BTreeMap<String, Observed>>,
}

fn open_root(path: &Path) -> io::Result<File> {
    Ok(at::open(
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?
    .into())
}

fn recreate_root(path: &Path, id: [u8; 16]) -> Result<File> {
    let parent = path.parent().context("missing sync folder parent")?;
    fs::create_dir_all(parent)?;
    // Publish the folder with its identity and recovery generation together.
    // A competing creator's folder must go through the normal marker checks.
    let staged = tempfile::Builder::new()
        .prefix(".lansync-")
        .tempdir_in(parent)?;
    let dir = open_root(staged.path())?;
    let (work, _) = work_dir(&dir, Some(id), true)?.context("missing work directory")?;
    let mut generation = File::create_new(staged.path().join(WORK).join("generation"))?;
    generation.write_all(&random::<[u8; 16]>())?;
    generation.sync_all()?;
    work.sync_all()?;
    match move_new(at::CWD, staged.path(), at::CWD, path) {
        Ok(()) => {
            let _ = staged.keep();
            open_root(parent)?.sync_all()?;
            Ok(dir)
        }
        Err(Errno::EXIST) => Ok(open_root(path)?),
        Err(e) => Err(e.into()),
    }
}

impl<'a> Tree<'a> {
    pub fn register(path: &Path) -> Result<[u8; 16]> {
        Ok(work_dir(&File::open(path)?, None, true)?
            .context("missing work directory")?
            .1)
    }
    pub fn open(path: &Path, id: [u8; 16], control: &'a Control) -> Result<Self> {
        let dir = match open_root(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => recreate_root(path, id)
                .with_context(|| format!("creating sync folder {}", path.display()))?,
            result => result.context("opening the configured sync folder")?,
        };
        let (work, _) = work_dir(&dir, Some(id), false)?
            .context("sync folder marker is missing; check the mount or folder path")?;
        let lock = at::openat(
            &work,
            "lock",
            OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .context("opening the sync folder lock")?;
        let locked = at::flock(&lock, FlockOperation::NonBlockingLockExclusive).map(|()| lock);
        #[cfg(target_os = "android")]
        let locked = android_folder_lock(locked, id);
        let lock = match locked {
            Err(Errno::AGAIN | Errno::ADDRINUSE) => bail!("another process is syncing this folder"),
            result => result.context("locking the sync folder")?,
        };
        let generation = match regular(&work, "generation") {
            Ok(mut file) => {
                let mut bytes = [0; 16];
                file.read_exact(&mut bytes)
                    .context("reading sync folder generation")?;
                Some(bytes)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        Ok(Self {
            control,
            dir,
            _lock: lock,
            id,
            generation,
            observed: RefCell::default(),
        })
    }

    fn parent<'p>(&self, path: &'p str, create: bool) -> Result<(File, &'p str)> {
        check_path(path)?;
        let mut dir = self.dir.try_clone()?;
        let mut parts = path.split('/').peekable();
        while let Some(part) = parts.next() {
            if parts.peek().is_none() {
                return Ok((dir, part));
            }
            dir = dir_at(&dir, part, create)?;
        }
        unreachable!()
    }
    pub fn read(&self, path: &str) -> Result<File> {
        let (dir, name) = self.parent(path, false)?;
        Ok(regular(&dir, name)?)
    }
    // Unlike the manifest, this also sees empty directories and dangling links.
    pub fn vacant(&self, path: &str) -> Result<bool> {
        let (dir, name) = self.parent(path, false)?;
        match at::statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(_) => Ok(false),
            Err(Errno::NOENT) => Ok(true),
            Err(e) => Err(e.into()),
        }
    }

    pub fn verify(&self, path: &str, hash: &str) -> Result<()> {
        ensure!(
            hash_file(&self.read(path)?, self.control)? == hash,
            "file {path:?} changed during sync"
        );
        Ok(())
    }
    // A folder may take a deleted file's name, and a file a deleted folder's.
    // Anything we would skip in a scan is not evidence of a deletion.
    pub fn absent(&self, path: &str) -> Result<bool> {
        check_path(path)?;
        let mut dir = self.dir.try_clone()?;
        let mut parts = path.split('/').peekable();
        while let Some(part) = parts.next() {
            let last = parts.peek().is_none();
            let stat = match at::statat(&dir, part, AtFlags::SYMLINK_NOFOLLOW) {
                Err(Errno::NOENT) => return Ok(true),
                result => result?,
            };
            match FileType::from_raw_mode(stat.st_mode) {
                FileType::RegularFile => return Ok(!last),
                FileType::Directory if last => return Ok(true),
                FileType::Directory => dir = dir_at(&dir, part, false)?,
                _ => bail!("{part:?} was replaced by a link or special file; restore or delete it"),
            }
        }
        unreachable!()
    }

    /// The size of a file when it was last scanned. Others count as empty.
    pub fn size(&self, path: &str) -> u64 {
        let observed = self.observed.borrow();
        observed.get(path).map_or(0, |o| o.revision.2)
    }

    fn digest(&self, path: &str, file: &File, bytes: &mut u64) -> Result<String> {
        let revision = revision(file)?;
        let now = Instant::now();
        let mut observed = self.observed.borrow_mut();
        let known = observed.get(path).filter(|o| o.revision == revision);
        if let Some(known) = known.filter(|o| o.trusted(now)) {
            return Ok(known.hash.clone());
        }
        let since = known.map_or(now, |o| o.since);
        let hash = hash_file(file, self.control)?;
        ensure!(self::revision(file)? == revision, Changing);
        *bytes = bytes.saturating_add(revision.2);
        observed.insert(
            path.to_owned(),
            Observed {
                revision,
                since,
                hashed: now,
                hash: hash.clone(),
            },
        );
        Ok(hash)
    }

    // One busy file must not hold up the others, so it is only reported.
    pub fn scan(&self) -> Result<Scan> {
        let mut scan = Scan::default();
        let mut directories = vec![String::new()];
        while let Some(prefix) = directories.pop() {
            self.control.check()?;
            let dir = if prefix.is_empty() {
                self.dir.try_clone()?
            } else {
                let (parent, leaf) = self.parent(&prefix, false)?;
                dir_at(&parent, leaf, false)?
            };
            let work = work_dir(&dir, Some(self.id), false)
                .with_context(|| format!("checking folder {prefix:?}"))?;
            if let Some((work, _)) = &work {
                recover(&dir, work, self.control)?;
            } else {
                ensure!(
                    !prefix.is_empty(),
                    "root folder marker disappeared during sync"
                );
            }
            let names = names(&dir).with_context(|| format!("reading folder {prefix:?}"))?;
            if let ([_], Some((work, _)), false) = (names.as_slice(), &work, prefix.is_empty()) {
                retire(&dir, work)?;
                continue;
            }
            for name in names {
                if name == WORK {
                    continue;
                }
                let path = if prefix.is_empty() {
                    name.clone()
                } else {
                    format!("{prefix}/{name}")
                };
                check_path(&path)?;
                let stat = match at::statat(&dir, name.as_str(), AtFlags::SYMLINK_NOFOLLOW) {
                    Err(Errno::NOENT) => continue, // Moved or deleted since it was listed.
                    result => result?,
                };
                match FileType::from_raw_mode(stat.st_mode) {
                    FileType::Directory => directories.push(path),
                    FileType::RegularFile => {
                        ensure!(scan.files.len() < MAX_PATHS, "too many files");
                        let file = match regular(&dir, &name) {
                            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                            result => result.with_context(|| format!("reading {path:?}"))?,
                        };
                        match self.digest(&path, &file, &mut scan.hashed_bytes) {
                            Ok(hash) => {
                                scan.files.insert(path, hash);
                            }
                            Err(e) if e.is::<Changing>() => {
                                scan.changing.insert(path);
                            }
                            Err(e) => return Err(e.context(format!("reading {path:?}"))),
                        }
                    }
                    _ => (),
                }
            }
        }
        self.observed
            .borrow_mut()
            .retain(|path, _| scan.files.contains_key(path));
        Ok(scan)
    }
    pub fn incoming(&self, path: &str) -> Result<Incoming<'a>> {
        let (parent, name) = self.parent(path, true)?;
        let (work, _) =
            work_dir(&parent, Some(self.id), true)?.context("missing work directory")?;
        let file = at::openat(
            &work,
            "incoming",
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?
        .into();
        Ok(Incoming {
            control: self.control,
            parent,
            work,
            name: name.to_owned(),
            file,
        })
    }
    pub fn discard(&self, path: &str, hash: &str) -> Result<()> {
        let (parent, name) = self.parent(path, false)?;
        let (work, _) =
            work_dir(&parent, Some(self.id), true)?.context("missing work directory")?;
        let saved = claim(&parent, &work, name, hash, self.control)?;
        remove(&saved, name)
    }

    /// Carries out what the user chose. Deletes the version they dropped.
    pub fn settle(&self, choice: &Choice, keep: Keep) -> Result<()> {
        if self.vacant(&choice.copy)? {
            return Ok(()); // Someone settled this already.
        }
        let digest = |path: &str| hash_file(&self.read(path)?, self.control);
        // Both versions are in the same folder.
        let (parent, copy) = self.parent(&choice.copy, false)?;
        match keep {
            Keep::Original => {
                ensure!(
                    !self.vacant(&choice.path)?,
                    "{:?} was deleted; keep the other version instead",
                    choice.path
                );
                self.discard(&choice.copy, &digest(&choice.copy)?)
            }
            Keep::Copy => {
                let (_, name) = self.parent(&choice.path, false)?;
                let saved = if self.vacant(&choice.path)? {
                    None
                } else {
                    let hash = digest(&choice.path)?;
                    let (work, _) = work_dir(&parent, Some(self.id), true)?
                        .context("missing work directory")?;
                    Some(claim(&parent, &work, name, &hash, self.control)?)
                };
                if let Err(e) = move_new(&parent, copy, &parent, name) {
                    if let Some(saved) = saved {
                        restore(&saved, &parent, name, self.control)?;
                    }
                    return Err(e).context("renaming the chosen version");
                }
                // Only drop the other version once the chosen one has its name for good.
                parent.sync_all()?;
                saved.map_or(Ok(()), |saved| remove(&saved, name))
            }
            Keep::Both => {
                for attempt in 1.. {
                    let path = choice.separate(attempt);
                    let new = path.rsplit('/').next().unwrap();
                    match move_new(&parent, copy, &parent, new) {
                        Err(Errno::EXIST) => continue,
                        result => result?,
                    }
                    break;
                }
                Ok(parent.sync_all()?)
            }
        }
    }
}

// Capture by rename first, then check the bytes of the exact file being retired.
// An editor replacing the pathname during this step keeps its new file.
fn claim(
    parent: &File,
    work: &File,
    name: &str,
    expected: &str,
    control: &Control,
) -> Result<File> {
    ensure!(valid_hash(expected), "invalid expected digest");
    let saved = dir_at(work, "saved", true)?;
    move_new(parent, name, &saved, name)?;
    saved.sync_all()?;
    parent.sync_all()?;
    let checked = regular(&saved, name)
        .map_err(anyhow::Error::from)
        .and_then(|f| hash_file(&f, control));
    match checked {
        Ok(hash) if hash == expected => Ok(saved),
        result => {
            restore(&saved, parent, name, control)?;
            result?;
            bail!(Changing)
        }
    }
}
pub struct Incoming<'a> {
    control: &'a Control,
    parent: File,
    work: File,
    name: String,
    pub file: File,
}
// A declined file must not block the next one for the same folder. Once
// committed, there is nothing left to remove.
impl Drop for Incoming<'_> {
    fn drop(&mut self) {
        let _ = at::unlinkat(&self.work, "incoming", AtFlags::empty());
    }
}
impl Incoming<'_> {
    pub fn commit(self, previous: Option<&str>, preserve_as: Option<&str>) -> Result<()> {
        if let Some(name) = preserve_as {
            check_path(name)?;
            ensure!(
                !name.contains('/') && previous.is_some(),
                "invalid conflict sibling"
            );
        }
        self.file.sync_all()?;
        let saved = previous
            .map(|h| claim(&self.parent, &self.work, &self.name, h, self.control))
            .transpose()?;
        if let Err(e) = move_new(&self.work, "incoming", &self.parent, &self.name) {
            if let Some(saved) = saved {
                restore(&saved, &self.parent, &self.name, self.control)?;
            }
            match at::statat(&self.parent, &*self.name, AtFlags::SYMLINK_NOFOLLOW)
                .map(|s| FileType::from_raw_mode(s.st_mode))
            {
                Ok(FileType::Directory) => bail!(
                    "a folder named {:?} is in the way; move or delete it, then sync again",
                    self.name
                ),
                // The next scan finds this new file and compares both versions.
                Ok(FileType::RegularFile) if e == Errno::EXIST => bail!(Changing),
                _ => (),
            }
            return Err(e).context("installing received file without overwriting a new local file");
        }
        self.parent.sync_all()?;
        self.work.sync_all()?;
        if let Some(saved) = saved {
            if let Some(name) = preserve_as {
                // Keep the exact file verified by claim. A crash or a late
                // collision leaves it in saved/ for normal scan recovery.
                move_new(&saved, &self.name, &self.parent, name)
                    .context("preserving the local conflict copy")?;
                self.parent.sync_all()?;
                saved.sync_all()?;
            } else {
                remove(&saved, &self.name)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn android_unsupported_file_lock_still_excludes_other_syncs() -> Result<()> {
        let id = random();
        let held = android_folder_lock(Err(Errno::NOSYS), id)?;
        assert_eq!(
            android_folder_lock(Err(Errno::OPNOTSUPP), id).unwrap_err(),
            Errno::ADDRINUSE
        );
        let _other = android_folder_lock(Err(Errno::NOSYS), random())?;
        drop(held);
        let _restarted = android_folder_lock(Err(Errno::OPNOTSUPP), id)?;

        for error in [Errno::AGAIN, Errno::ACCESS, Errno::IO] {
            assert_eq!(android_folder_lock(Err(error), id).unwrap_err(), error);
        }
        Ok(())
    }

    #[test]
    fn moving_without_kernel_support_never_replaces_a_name() -> Result<()> {
        let base = tempfile::tempdir()?;
        let dir = File::open(base.path())?;
        for name in ["new", "taken"] {
            fs::write(base.path().join(name), name)?;
        }
        std::os::unix::fs::symlink("nowhere", base.path().join("link"))?;
        for used in ["taken", "link"] {
            assert_eq!(move_checked(&dir, "new", &dir, used), Err(Errno::EXIST));
        }
        move_checked(&dir, "new", &dir, "free")?;
        assert_eq!(fs::read(base.path().join("free"))?, b"new");
        assert_eq!(fs::read(base.path().join("taken"))?, b"taken");
        Ok(())
    }

    #[test]
    fn rejects_escaping_and_reserved_paths() {
        for path in [
            "",
            "../x",
            "/x",
            "a/./b",
            "a//b",
            "a/",
            "a/.lansync-work/owner",
            ".LANSYNC-WORK/incoming",
            "a\0b",
        ] {
            assert!(check_path(path).is_err(), "{path:?}");
        }
        assert!(check_path("photo album/.hidden/猫.jpg").is_ok());
    }

    #[test]
    fn idle_scans_reuse_settled_digests_until_a_file_changes() -> Result<()> {
        let root = tempfile::tempdir()?;
        let id = Tree::register(root.path())?;
        let control = Control::new(|_| ());
        let tree = Tree::open(root.path(), id, &control)?;
        fs::write(root.path().join("item"), "original")?;
        let scan = || tree.scan().map(|s| (s.files, s.hashed_bytes));
        let (first, bytes) = scan()?;
        assert_eq!(bytes, 8);
        // A recent change may still hide a second one, so it is read again.
        assert_eq!(scan()?, (first.clone(), 8));
        let rewind = |since: u64, hashed: u64| {
            let mut observed = tree.observed.borrow_mut();
            let item = observed.get_mut("item").unwrap();
            let now = Instant::now();
            item.since = now - Duration::from_secs(since);
            item.hashed = now - Duration::from_secs(hashed);
        };
        rewind(61, 0);
        assert_eq!(scan()?, (first.clone(), 0));
        rewind(700, 601);
        assert_eq!(scan()?, (first.clone(), 8));
        rewind(61, 0);
        fs::write(root.path().join("item"), "modified")?;
        let (second, bytes) = scan()?;
        assert_eq!(bytes, 8);
        assert_ne!(first, second);
        fs::remove_file(root.path().join("item"))?;
        assert_eq!(scan()?.0, BTreeMap::new());
        assert!(tree.observed.borrow().is_empty());
        Ok(())
    }

    #[test]
    fn folders_left_empty_can_be_deleted_normally() -> Result<()> {
        let root = tempfile::tempdir()?;
        let id = Tree::register(root.path())?;
        let control = Control::new(|_| ());
        let tree = Tree::open(root.path(), id, &control)?;
        let mut incoming = tree.incoming("album/photo")?;
        incoming.file.write_all(b"data")?;
        incoming.commit(None, None)?;
        let files = tree.scan()?.files;
        tree.discard("album/photo", &files["album/photo"])?;
        assert!(fs::remove_dir(root.path().join("album")).is_err());
        assert!(tree.scan()?.files.is_empty());
        fs::remove_dir(root.path().join("album"))?;
        assert!(root.path().join(WORK).is_dir());
        Ok(())
    }

    #[test]
    fn recovery_preserves_both_displaced_and_new_files() -> Result<()> {
        let root = tempfile::tempdir()?;
        let item = root.path().join("item");
        let id = Tree::register(root.path())?;
        let warnings = std::sync::Arc::new(std::sync::Mutex::new(0));
        let counter = warnings.clone();
        let control = Control::new(move |_| *counter.lock().unwrap() += 1);
        let tree = Tree::open(root.path(), id, &control)?;
        fs::write(&item, "original")?;
        let hash = hash_file(&tree.read("item")?, &control)?;
        let (work, _) = work_dir(&tree.dir, Some(id), false)?.unwrap();
        let _saved = claim(&tree.dir, &work, "item", &hash, &control)?;
        // Model a process stopping after capture, then an editor reusing the name.
        fs::write(&item, "new")?;
        let files = tree.scan()?.files;
        assert_eq!(fs::read(&item)?, b"new");
        assert!(
            files
                .iter()
                .any(|(p, h)| p.starts_with("lansync-recovered-") && h == &hash)
        );
        assert_eq!(*warnings.lock().unwrap(), 1);
        Ok(())
    }

    #[test]
    fn stopping_puts_a_captured_file_back() -> Result<()> {
        let root = tempfile::tempdir()?;
        let id = Tree::register(root.path())?;
        let control = Control::new(|_| ());
        let tree = Tree::open(root.path(), id, &control)?;
        fs::write(root.path().join("item"), "original")?;
        let files = tree.scan()?.files;
        control.stop();
        assert!(tree.scan().is_err());
        assert!(tree.discard("item", &files["item"]).is_err());
        assert_eq!(fs::read(root.path().join("item"))?, b"original");
        Ok(())
    }

    #[test]
    fn a_choice_keeps_what_the_user_wants() -> Result<()> {
        let copy = "docs/a (conflict from PC, ab12).txt";
        let choice = Choice::parse(copy).unwrap();
        for (keep, original, expected) in [
            (Keep::Original, true, vec![("a.txt", "mine")]),
            (Keep::Copy, true, vec![("a.txt", "theirs")]),
            (Keep::Copy, false, vec![("a.txt", "theirs")]),
            (
                Keep::Both,
                true,
                vec![
                    ("a (PC 2).txt", "theirs"),
                    ("a (PC).txt", "taken"),
                    ("a.txt", "mine"),
                ],
            ),
        ] {
            let root = tempfile::tempdir()?;
            let id = Tree::register(root.path())?;
            let control = Control::new(|event| panic!("{event}"));
            let tree = Tree::open(root.path(), id, &control)?;
            let docs = root.path().join("docs");
            fs::create_dir(&docs)?;
            fs::write(root.path().join(copy), "theirs")?;
            if original {
                fs::write(docs.join("a.txt"), "mine")?;
            } else {
                // The only version left must not go away.
                assert!(tree.settle(&choice, Keep::Original).is_err());
            }
            if keep == Keep::Both {
                fs::write(docs.join("a (PC).txt"), "taken")?;
            }
            tree.settle(&choice, keep)?;
            tree.settle(&choice, keep)?;
            // The scan would also bring back what is left in a work directory.
            let files = tree.scan()?.files;
            let names: Vec<_> = files.keys().map(|path| &path["docs/".len()..]).collect();
            let expected_names: Vec<_> = expected.iter().map(|(name, _)| *name).collect();
            assert_eq!(names, expected_names);
            for (name, content) in expected {
                assert_eq!(fs::read_to_string(docs.join(name))?, content);
            }
        }
        Ok(())
    }

    #[test]
    fn a_choice_that_fails_loses_neither_version() -> Result<()> {
        let root = tempfile::tempdir()?;
        let id = Tree::register(root.path())?;
        let control = Control::new(|_| ());
        let tree = Tree::open(root.path(), id, &control)?;
        let copy = "a (conflict from PC, ab12)";
        fs::write(root.path().join("a"), "mine")?;
        fs::write(root.path().join(copy), "theirs")?;
        control.stop();
        for keep in [Keep::Original, Keep::Copy] {
            assert!(tree.settle(&Choice::parse(copy).unwrap(), keep).is_err());
            assert_eq!(fs::read(root.path().join("a"))?, b"mine");
            assert_eq!(fs::read(root.path().join(copy))?, b"theirs");
        }
        Ok(())
    }
}
