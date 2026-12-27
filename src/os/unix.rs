//! What Linux and Android each do in their own way. `windows.rs` offers the same.
use crate::files::Revision;
use anyhow::{Context, Result, ensure};
use rustix::{
    fs::{self as at, Access, AtFlags, FileType, Gid, Mode, OFlags, RenameFlags, Stat},
    io::Errno,
};
use std::{
    env,
    ffi::{OsStr, OsString},
    fs::{self, File, OpenOptions, TryLockError},
    io,
    net::{Shutdown, TcpStream},
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::{
            ffi::OsStrExt,
            fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
        },
    },
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    File,
    Folder,
    /// A link or a special file, which never syncs.
    Other,
}

/// An open folder. Its methods take the name of something directly in it and
/// never follow a link.
pub struct Dir(File);

const FOLDER: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::CLOEXEC);

impl Dir {
    /// Opens the folder that a path or link leads to.
    pub fn open(path: &Path) -> io::Result<Self> {
        Ok(Self(at::open(path, FOLDER, Mode::empty())?.into()))
    }

    pub fn try_clone(&self) -> io::Result<Self> {
        self.0.try_clone().map(Self)
    }

    pub fn child(&self, name: &str) -> io::Result<Self> {
        let flags = FOLDER | OFlags::NOFOLLOW;
        Ok(Self(
            at::openat(&self.0, name, flags, Mode::empty())?.into(),
        ))
    }

    /// Creates a folder with the user's usual permissions, or for this user only.
    pub fn create_child(&self, name: &str, private: bool) -> io::Result<()> {
        let mode = if private { 0o700 } else { 0o777 };
        Ok(at::mkdirat(&self.0, name, Mode::from_raw_mode(mode))?)
    }

    /// Gives a folder that exists with other upper and lower case this name.
    // Systems that ignore case take a direct move for one to the same name.
    pub fn respell(&self, name: &str) -> io::Result<()> {
        let between = format!("lansync-renaming-{:016x}", rand::random::<u64>());
        self.rename(name, self, &between)?;
        self.rename(&between, self, name)
    }

    /// Opens a regular file for reading.
    pub fn read(&self, name: &str) -> io::Result<File> {
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let file: File = at::openat(&self.0, name, flags, Mode::empty())?.into();
        if !file.metadata()?.is_file() {
            return Err(io::Error::other("expected a regular file"));
        }
        Ok(file)
    }

    /// Opens a file for writing, which may exist already.
    pub fn write(&self, name: &str) -> io::Result<File> {
        self.write_with(name, OFlags::empty())
    }

    pub fn write_new(&self, name: &str) -> io::Result<File> {
        self.write_with(name, OFlags::EXCL)
    }

    fn write_with(&self, name: &str, flags: OFlags) -> io::Result<File> {
        let flags = flags | OFlags::WRONLY | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        Ok(at::openat(&self.0, name, flags, Mode::from_raw_mode(0o666))?.into())
    }

    pub fn names(&self) -> io::Result<Vec<OsString>> {
        let mut names = Vec::new();
        for entry in at::Dir::read_from(&self.0)? {
            let entry = entry?;
            let name = OsStr::from_bytes(entry.file_name().to_bytes());
            if name != "." && name != ".." {
                names.push(name.to_owned());
            }
        }
        Ok(names)
    }

    /// What takes up this name, if anything, and its revision.
    pub fn look(&self, name: &str) -> io::Result<Option<(Kind, Revision)>> {
        let stat = match at::statat(&self.0, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            Err(Errno::NOENT) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let kind = match FileType::from_raw_mode(stat.st_mode) {
            FileType::RegularFile => Kind::File,
            FileType::Directory => Kind::Folder,
            _ => Kind::Other,
        };
        Ok(Some((kind, revised(&stat))))
    }

    /// What takes up this name, if anything.
    pub fn kind(&self, name: &str) -> io::Result<Option<Kind>> {
        Ok(self.look(name)?.map(|(kind, _)| kind))
    }

    /// Whether something has exactly this name.
    // Where names ignore case, only the list tells how this one is spelled.
    pub fn has(&self, name: &str) -> io::Result<bool> {
        Ok(self.kind(name)?.is_some() && self.names()?.iter().any(|known| known == name))
    }

    /// The bytes that this user can still store here.
    pub fn free(&self) -> io::Result<u64> {
        let space = at::fstatvfs(&self.0)?;
        Ok(space.f_bavail.saturating_mul(space.f_frsize))
    }

    /// Whether this user can create and remove files here.
    pub fn writable(&self) -> bool {
        let access = Access::WRITE_OK | Access::EXEC_OK;
        at::accessat(&self.0, ".", access, AtFlags::empty()).is_ok()
    }

    /// Differs between drives.
    pub fn device(&self) -> io::Result<u64> {
        Ok(at::fstat(&self.0)?.st_dev as u64)
    }

    /// Differs between folders that files cannot move between at once.
    // The same drive can be mounted twice, which its number does not show.
    pub fn mount(&self) -> io::Result<Mount> {
        let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", self.0.as_raw_fd()));
        let id = info.unwrap_or_default();
        let id = id.lines().find_map(|line| line.strip_prefix("mnt_id:"));
        let id = id.and_then(|id| id.trim().parse().ok());
        Ok((self.device()?, id))
    }

    /// Moves a file or folder, but never over an existing one.
    pub fn rename(&self, name: &str, to: &Self, new: &str) -> io::Result<()> {
        match at::renameat_with(&self.0, name, &to.0, new, RenameFlags::NOREPLACE) {
            #[cfg(target_os = "android")]
            Err(Errno::INVAL) => self.rename_checked(name, to, new),
            result => Ok(result?),
        }
    }

    // Android's shared storage offers neither NOREPLACE nor hard links. Looking
    // first leaves a short gap in which another app could create the same name.
    #[cfg(any(target_os = "android", test))]
    fn rename_checked(&self, name: &str, to: &Self, new: &str) -> io::Result<()> {
        if to.kind(new)?.is_some() {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        Ok(at::renameat(&self.0, name, &to.0, new)?)
    }

    pub fn remove_file(&self, name: &str) -> io::Result<()> {
        Ok(at::unlinkat(&self.0, name, AtFlags::empty())?)
    }

    pub fn remove_child(&self, name: &str) -> io::Result<()> {
        Ok(at::unlinkat(&self.0, name, AtFlags::REMOVEDIR)?)
    }

    /// The dot in front of a name hides it already.
    pub fn hide(&self, _: &str) -> io::Result<()> {
        Ok(())
    }

    /// Files keep the permissions that `fit_in` gave them.
    pub fn inherit(&self, _: &str) -> io::Result<()> {
        Ok(())
    }

    /// Makes changes to the names in this folder durable.
    pub fn sync(&self) -> io::Result<()> {
        self.0.sync_all()
    }
}

pub type Mount = (u64, Option<u64>);

// Android has other types for some of these than Linux.
#[allow(clippy::unnecessary_cast)]
fn revised(stat: &Stat) -> Revision {
    let seconds = (stat.st_ctime as u64).saturating_mul(1_000_000_000);
    Revision {
        len: stat.st_size as u64,
        id: stat.st_ino as u64,
        changed: seconds.saturating_add(stat.st_ctime_nsec as u64),
    }
}

pub fn revision(file: &File) -> io::Result<Revision> {
    Ok(revised(&at::fstat(file)?))
}

/// Prepares a new file for its folder. It gets the permissions of the file it
/// replaces, or else those that any program would give it.
pub fn fit_in(file: &File, folder: &Dir, former: Option<&File>) -> io::Result<()> {
    const SHARES_GROUP: u32 = 0o2000;
    let own = file.metadata()?;
    let place = match former {
        Some(former) => former.metadata()?,
        None => folder.0.metadata()?,
    };
    let mut mode = match former {
        Some(_) => place.mode() & 0o777,
        None => own.mode() & 0o777,
    };
    let group = former.is_some() || place.mode() & SHARES_GROUP != 0;
    if group
        && place.gid() != own.gid()
        && at::fchown(file, None, Some(Gid::from_raw(place.gid()))).is_err()
    {
        mode &= !0o070; // These were meant for another group.
    }
    file.set_permissions(fs::Permissions::from_mode(mode))
}

/// Whether another program keeps the file to itself. Programs cannot do that here.
pub fn in_use(_: &io::Error) -> bool {
    false
}

/// Reserves a folder until it is dropped.
pub type Lock = OwnedFd;

/// Reserves a folder through the lock file in it.
pub fn lock(file: File, _id: [u8; 16]) -> Result<Lock, TryLockError> {
    let locked = file.try_lock().map(|()| file.into());
    #[cfg(target_os = "android")]
    let locked = or_socket(locked, _id);
    locked
}

// Android's shared storage can lack file locks. An abstract socket reserves the
// folder's marker ID across local profiles and is released even if the engine dies.
#[cfg(any(target_os = "android", test))]
fn or_socket(locked: Result<Lock, TryLockError>, id: [u8; 16]) -> Result<Lock, TryLockError> {
    use data_encoding::HEXLOWER;
    use rustix::net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType, bind, socket_with};

    match &locked {
        Err(TryLockError::Error(e))
            if matches!(
                Errno::from_io_error(e),
                Some(Errno::NOSYS | Errno::OPNOTSUPP)
            ) => {}
        _ => return locked,
    }
    let reserve = || {
        let name = format!("net.lansync.folder.{}", HEXLOWER.encode(&id));
        let address = SocketAddrUnix::new_abstract_name(name.as_bytes())?;
        let (family, kind) = (AddressFamily::UNIX, SocketType::DGRAM);
        let socket = socket_with(family, kind, SocketFlags::CLOEXEC, None)?;
        bind(&socket, &address)?;
        Ok(socket)
    };
    reserve().map_err(|e: Errno| match e {
        Errno::ADDRINUSE => TryLockError::WouldBlock,
        e => TryLockError::Error(e.into()),
    })
}

/// Ends a connection, also for a thread that waits for it.
pub fn interrupt(socket: &TcpStream) -> io::Result<()> {
    socket.shutdown(Shutdown::Both)
}

/// Creates the folder of a profile, which nobody else may read.
pub fn private_folder(path: &Path) -> Result<PathBuf> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?;
    let path = path.canonicalize()?;
    ensure!(
        fs::metadata(&path)?.permissions().mode() & 0o077 == 0,
        "state directory must be private (chmod 700 or choose another directory)"
    );
    Ok(path)
}

/// Options for a file of a profile.
pub fn private_file() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.create(true).mode(0o600);
    options
}

/// Puts a file in the place of another one, durably and at once.
pub fn replace(from: &Path, to: &Path) -> io::Result<()> {
    fs::rename(from, to)?;
    sync_folder(to.parent().unwrap_or(to))
}

/// Makes changes to the names in a folder durable.
pub fn sync_folder(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

/// The one path that leads to a folder without links.
pub fn canonical(path: &Path) -> io::Result<PathBuf> {
    path.canonicalize()
}

pub fn default_state() -> Result<PathBuf> {
    if let Some(dir) = env::var_os("XDG_STATE_HOME") {
        return Ok(PathBuf::from(dir).join("lansync"));
    }
    let home = env::var_os("HOME").context("set HOME or supply --state")?;
    Ok(PathBuf::from(home).join(".local/state/lansync"))
}

pub fn host_name() -> String {
    let system = rustix::system::uname();
    system.nodename().to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn android_unsupported_file_lock_still_excludes_other_syncs() -> Result<()> {
        let id = rand::random();
        let failed = |e: Errno| Err(TryLockError::Error(e.into()));
        let held = or_socket(failed(Errno::NOSYS), id)?;
        assert!(matches!(
            or_socket(failed(Errno::OPNOTSUPP), id),
            Err(TryLockError::WouldBlock)
        ));
        let _other = or_socket(failed(Errno::NOSYS), rand::random())?;
        drop(held);
        let _restarted = or_socket(failed(Errno::OPNOTSUPP), id)?;

        assert!(matches!(
            or_socket(Err(TryLockError::WouldBlock), id),
            Err(TryLockError::WouldBlock)
        ));
        for error in [Errno::ACCESS, Errno::IO] {
            let result = or_socket(failed(error), id);
            assert!(
                matches!(result, Err(TryLockError::Error(e)) if Errno::from_io_error(&e) == Some(error))
            );
        }
        Ok(())
    }

    #[test]
    fn a_replaced_file_passes_on_its_permissions() -> Result<()> {
        let base = tempfile::tempdir()?;
        let dir = Dir::open(base.path())?;
        let mode = |file: &File| file.metadata().map(|m| m.mode() & 0o7777);
        let former = dir.write_new("former")?;
        for (before, after) in [(0o755, 0o755), (0o4640, 0o640), (0o400, 0o400)] {
            former.set_permissions(fs::Permissions::from_mode(before))?;
            let new = dir.write("new")?;
            fit_in(&new, &dir, Some(&former))?;
            assert_eq!(mode(&new)?, after);
        }
        let usual = fs::File::create(base.path().join("usual"))?;
        let new = dir.write_new("other")?;
        fit_in(&new, &dir, None)?;
        assert_eq!(mode(&new)?, mode(&usual)?);
        Ok(())
    }

    #[test]
    fn a_folder_can_change_its_spelling() -> Result<()> {
        let base = tempfile::tempdir()?;
        let dir = Dir::open(base.path())?;
        dir.create_child("album", false)?;
        fs::write(base.path().join("album/photo"), "photo")?;
        assert!(dir.has("album")? && !dir.has("Album")?);
        // Here the names differ, but the steps are the same.
        dir.respell("album")?;
        assert_eq!(fs::read(base.path().join("album/photo"))?, b"photo");
        assert_eq!(dir.names()?, ["album"]);
        assert!(dir.writable() && dir.free()? > 0);
        assert_eq!(dir.mount()?, dir.child("album")?.mount()?);
        Ok(())
    }

    #[test]
    fn moving_without_kernel_support_never_replaces_a_name() -> Result<()> {
        let base = tempfile::tempdir()?;
        let dir = Dir::open(base.path())?;
        for name in ["new", "taken"] {
            fs::write(base.path().join(name), name)?;
        }
        std::os::unix::fs::symlink("nowhere", base.path().join("link"))?;
        for used in ["taken", "link"] {
            let error = dir.rename_checked("new", &dir, used).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        }
        dir.rename_checked("new", &dir, "free")?;
        assert_eq!(fs::read(base.path().join("free"))?, b"new");
        assert_eq!(fs::read(base.path().join("taken"))?, b"taken");
        Ok(())
    }
}
