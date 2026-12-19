//! All peer paths are resolved one component at a time below an open directory.
//! A displaced file stays recoverable until its replacement is durable.
use crate::model::{valid_hash, MAX_PATHS};
use anyhow::{bail, ensure, Context, Result};
use data_encoding::HEXLOWER;
use rand::random;
use rustix::fs::{self as at, AtFlags, Dir, FileType, FlockOperation, Mode, OFlags, RenameFlags};
use rustix::io::Errno;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    ffi::OsStr,
    fs::{self, File},
    io::{self, Read, Write},
    os::fd::OwnedFd,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::Path,
};

const WORK: &str = ".lansync-work";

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
                    .context("a file name is not UTF-8")?
                    .to_owned(),
            );
        }
    }
    Ok(names)
}

fn revision(file: &File) -> io::Result<(u64, u64, u64, i64, i64)> {
    let m = file.metadata()?;
    Ok((m.dev(), m.ino(), m.len(), m.ctime(), m.ctime_nsec()))
}
fn hash_file(mut file: &File) -> Result<String> {
    let before = revision(file)?;
    let mut hash = Sha256::new();
    let mut buf = [0; 65536];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    ensure!(revision(file)? == before, "file changed while hashing");
    Ok(HEXLOWER.encode(&hash.finalize()))
}
fn move_new(from: &File, old: &str, to: &File, new: &str) -> rustix::io::Result<()> {
    at::renameat_with(from, old, to, new, RenameFlags::NOREPLACE)
}
fn remove(dir: &File, name: &str) -> Result<()> {
    at::unlinkat(dir, name, AtFlags::empty())?;
    dir.sync_all()?;
    Ok(())
}
fn restore(saved: &File, parent: &File, name: &str) -> Result<()> {
    match move_new(saved, name, parent, name) {
        Ok(()) => (),
        Err(Errno::EXIST) => {
            let recovered = format!("lansync-recovered-{:032x}", random::<u128>());
            move_new(saved, name, parent, &recovered)?;
            eprintln!("Preserved a displaced copy of {name:?} as {recovered:?}.");
        }
        Err(e) => return Err(e.into()),
    }
    parent.sync_all()?;
    saved.sync_all()?;
    Ok(())
}
fn recover(parent: &File, work: &File) -> Result<()> {
    match dir_at(work, "saved", false) {
        Ok(saved) => {
            for name in names(&saved)? {
                restore(&saved, parent, &name)?;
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

// Register work directories before storing anything in them. An unavailable
// mount or an unrelated folder with the reserved name must never look empty.
fn work_dir(
    parent: &File,
    expected: Option<[u8; 16]>,
    create: bool,
) -> Result<Option<(File, [u8; 16])>> {
    let made = if create {
        match at::mkdirat(parent, WORK, Mode::RWXU) {
            Ok(()) => true,
            Err(Errno::EXIST) => false,
            Err(e) => return Err(e.into()),
        }
    } else {
        false
    };
    let work = match dir_at(parent, WORK, false) {
        Ok(dir) => dir,
        Err(e) if !create && e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let magic = b"lansync-dir-v1\n";
    let id = if made {
        let id = expected.unwrap_or_else(random);
        let mut marker = File::from(at::openat(
            &work,
            "owner",
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?);
        marker.write_all(magic)?;
        marker.write_all(&id)?;
        marker.sync_all()?;
        work.sync_all()?;
        parent.sync_all()?;
        id
    } else {
        let mut bytes = Vec::new();
        regular(&work, "owner")
            .context("unrecognized .lansync-work directory")?
            .take(64)
            .read_to_end(&mut bytes)?;
        let id: [u8; 16] = bytes
            .strip_prefix(magic)
            .context("invalid work directory marker")?
            .try_into()?;
        ensure!(
            expected.is_none_or(|e| e == id),
            "folder identity changed or another sync root is nested here"
        );
        id
    };
    Ok(Some((work, id)))
}

#[cfg(any(target_os = "android", test))]
fn android_folder_lock(
    file_lock: rustix::io::Result<OwnedFd>,
    id: [u8; 16],
) -> rustix::io::Result<OwnedFd> {
    use rustix::net::{bind, socket_with, AddressFamily, SocketAddrUnix, SocketFlags, SocketType};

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

pub struct Tree {
    dir: File,
    _lock: OwnedFd,
    id: [u8; 16],
    pub generation: Option<[u8; 16]>,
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
    match at::renameat_with(
        at::CWD,
        staged.path(),
        at::CWD,
        path,
        RenameFlags::NOREPLACE,
    ) {
        Ok(()) => {
            let _ = staged.keep();
            open_root(parent)?.sync_all()?;
            Ok(dir)
        }
        Err(Errno::EXIST) => Ok(open_root(path)?),
        Err(e) => Err(e.into()),
    }
}

impl Tree {
    pub fn register(path: &Path) -> Result<[u8; 16]> {
        Ok(work_dir(&File::open(path)?, None, true)?
            .context("missing work directory")?
            .1)
    }
    pub fn open(path: &Path, id: [u8; 16]) -> Result<Self> {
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
            dir,
            _lock: lock,
            id,
            generation,
        })
    }

    fn parent<'a>(&self, path: &'a str, create: bool) -> Result<(File, &'a str)> {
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
            hash_file(&self.read(path)?)? == hash,
            "file {path:?} changed during sync"
        );
        Ok(())
    }
    pub fn absent(&self, path: &str) -> Result<bool> {
        match self.read(path) {
            Ok(_) => Ok(false),
            Err(e)
                if e.downcast_ref::<io::Error>()
                    .is_some_and(|e| e.kind() == io::ErrorKind::NotFound) =>
            {
                Ok(true)
            }
            Err(e) => Err(e),
        }
    }
    pub fn scan(&self) -> Result<(BTreeMap<String, String>, u64)> {
        let mut bytes = 0u64;
        let mut files = BTreeMap::new();
        let mut directories = vec![String::new()];
        while let Some(prefix) = directories.pop() {
            let dir = if prefix.is_empty() {
                self.dir.try_clone()?
            } else {
                let (parent, leaf) = self.parent(&prefix, false)?;
                dir_at(&parent, leaf, false)?
            };
            if let Some((work, _)) = work_dir(&dir, Some(self.id), false)? {
                recover(&dir, &work)?;
            } else {
                ensure!(
                    !prefix.is_empty(),
                    "root folder marker disappeared during sync"
                );
            }
            for name in names(&dir)? {
                if name == WORK {
                    continue;
                }
                let path = if prefix.is_empty() {
                    name.clone()
                } else {
                    format!("{prefix}/{name}")
                };
                check_path(&path)?;
                let stat = at::statat(&dir, name.as_str(), AtFlags::SYMLINK_NOFOLLOW)?;
                match FileType::from_raw_mode(stat.st_mode) {
                    FileType::Directory => directories.push(path),
                    FileType::RegularFile => {
                        ensure!(files.len() < MAX_PATHS, "too many files");
                        let hash = hash_file(&regular(&dir, &name)?)?;
                        bytes = bytes.saturating_add(stat.st_size as u64);
                        files.insert(path, hash);
                    }
                    _ => (),
                }
            }
        }
        Ok((files, bytes))
    }
    pub fn incoming(&self, path: &str) -> Result<Incoming> {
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
        let saved = claim(&parent, &work, name, hash)?;
        remove(&saved, name)
    }
}

// Capture by rename first, then check the bytes of the exact file being retired.
// An editor replacing the pathname during this step keeps its new file.
fn claim(parent: &File, work: &File, name: &str, expected: &str) -> Result<File> {
    ensure!(valid_hash(expected), "invalid expected digest");
    let saved = dir_at(work, "saved", true)?;
    move_new(parent, name, &saved, name)?;
    saved.sync_all()?;
    parent.sync_all()?;
    let checked = regular(&saved, name)
        .map_err(anyhow::Error::from)
        .and_then(|f| hash_file(&f));
    match checked {
        Ok(hash) if hash == expected => Ok(saved),
        result => {
            restore(&saved, parent, name)?;
            result?;
            bail!("local file {name:?} changed during transfer; kept the new contents")
        }
    }
}
pub struct Incoming {
    parent: File,
    work: File,
    name: String,
    pub file: File,
}
impl Incoming {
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
            .map(|h| claim(&self.parent, &self.work, &self.name, h))
            .transpose()?;
        if let Err(e) = move_new(&self.work, "incoming", &self.parent, &self.name) {
            if let Some(saved) = saved {
                restore(&saved, &self.parent, &self.name)?;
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
    fn recovery_preserves_both_displaced_and_new_files() -> Result<()> {
        let root = std::env::temp_dir().join(format!("lansync-recovery-{:032x}", random::<u128>()));
        fs::create_dir(&root)?;
        let id = Tree::register(&root)?;
        let tree = Tree::open(&root, id)?;
        fs::write(root.join("item"), "original")?;
        let hash = hash_file(&tree.read("item")?)?;
        let (work, _) = work_dir(&tree.dir, Some(id), false)?.unwrap();
        let _saved = claim(&tree.dir, &work, "item", &hash)?;
        // Model a process stopping after capture, then an editor reusing the name.
        fs::write(root.join("item"), "new")?;
        let (files, _) = tree.scan()?;
        assert_eq!(fs::read(root.join("item"))?, b"new");
        assert!(files
            .iter()
            .any(|(p, h)| p.starts_with("lansync-recovered-") && h == &hash));
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
