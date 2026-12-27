//! What Windows does in its own way. `unix.rs` offers the same.
use crate::{files::Revision, names::allowed};
use anyhow::{Context, Result};
use std::{
    env,
    ffi::OsString,
    fs::{self, File, OpenOptions, TryLockError},
    io,
    net::{Shutdown, TcpStream},
    os::windows::{
        ffi::OsStrExt,
        fs::OpenOptionsExt,
        io::{AsRawHandle, AsRawSocket},
    },
    path::{Path, PathBuf},
    ptr,
};
use windows_sys::Win32::{
    Foundation::{
        ERROR_FILE_NOT_FOUND, ERROR_LOCK_VIOLATION, ERROR_PATH_NOT_FOUND, ERROR_SHARING_VIOLATION,
        ERROR_SUCCESS, HANDLE, INVALID_HANDLE_VALUE,
    },
    Security::{
        ACL, ACL_REVISION, Authorization::SE_FILE_OBJECT, Authorization::SetNamedSecurityInfoW,
        DACL_SECURITY_INFORMATION, InitializeAcl, UNPROTECTED_DACL_SECURITY_INFORMATION,
    },
    Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN,
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_BASIC_INFO, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
        FileBasicInfo, FindClose, FindFirstFileW, GetDiskFreeSpaceExW, GetFileInformationByHandle,
        GetFileInformationByHandleEx, MOVEFILE_WRITE_THROUGH, MoveFileExW, SetFileAttributesW,
        WIN32_FIND_DATAW,
    },
    System::IO::CancelIoEx,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    File,
    Folder,
    /// A link or another thing that never syncs.
    Other,
}

/// An open folder. Its methods take the name of something directly in it and
/// never follow a link.
// While its handle is open, nobody can move or replace the folder or one above
// it. That makes it safe to reach what is in it by path.
pub struct Dir {
    path: PathBuf,
    handle: File,
}

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain([0]).collect()
}

fn done(result: i32) -> io::Result<()> {
    match result {
        0 => Err(io::Error::last_os_error()),
        _ => Ok(()),
    }
}

impl Dir {
    /// Opens the folder that a path or link leads to.
    pub fn open(path: &Path) -> io::Result<Self> {
        // This form of a path has no limit on its length and no special names.
        Self::open_direct(path.canonicalize()?)
    }

    fn open_direct(path: PathBuf) -> io::Result<Self> {
        let handle = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&path)?;
        if !handle.metadata()?.is_dir() {
            return Err(io::ErrorKind::NotADirectory.into());
        }
        Ok(Self { path, handle })
    }

    // Every name passes through here. Others could lead out of the folder.
    fn at(&self, name: &str) -> io::Result<PathBuf> {
        if !allowed(name) {
            let message = format!("Windows does not allow the name {name:?}");
            return Err(io::Error::new(io::ErrorKind::InvalidFilename, message));
        }
        Ok(self.path.join(name))
    }

    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            path: self.path.clone(),
            handle: self.handle.try_clone()?,
        })
    }

    pub fn child(&self, name: &str) -> io::Result<Self> {
        Self::open_direct(self.at(name)?)
    }

    /// Creates a folder that is as private as this one.
    pub fn create_child(&self, name: &str, _private: bool) -> io::Result<()> {
        fs::create_dir(self.at(name)?)
    }

    /// Gives a folder that exists with other upper and lower case this name.
    // Not every system takes a direct move for a change.
    pub fn respell(&self, name: &str) -> io::Result<()> {
        let between = format!("lansync-renaming-{:016x}", rand::random::<u64>());
        self.rename(name, self, &between)?;
        self.rename(&between, self, name)
    }

    /// Opens a regular file for reading.
    pub fn read(&self, name: &str) -> io::Result<File> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(self.at(name)?)?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::other("expected a regular file"));
        }
        Ok(file)
    }

    /// Opens a file for writing, which may exist already.
    pub fn write(&self, name: &str) -> io::Result<File> {
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(self.at(name)?)
    }

    pub fn write_new(&self, name: &str) -> io::Result<File> {
        File::create_new(self.at(name)?)
    }

    pub fn names(&self) -> io::Result<Vec<OsString>> {
        fs::read_dir(&self.path)?
            .map(|entry| Ok(entry?.file_name()))
            .collect()
    }

    // Finds what has this name, in whatever upper and lower case.
    fn find(&self, name: &str) -> io::Result<Option<WIN32_FIND_DATAW>> {
        let path = wide(&self.at(name)?);
        let mut found = WIN32_FIND_DATAW::default();
        // SAFETY: the path ends with a zero, and `found` outlives the call.
        let handle = unsafe { FindFirstFileW(path.as_ptr(), &mut found) };
        if handle == INVALID_HANDLE_VALUE {
            let error = io::Error::last_os_error();
            return match error.raw_os_error().map(|code| code as u32) {
                Some(ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND) => Ok(None),
                _ => Err(error),
            };
        }
        // SAFETY: the search handle is valid and not used again.
        unsafe { FindClose(handle) };
        Ok(Some(found))
    }

    /// What takes up this name, if anything.
    pub fn kind(&self, name: &str) -> io::Result<Option<Kind>> {
        if !allowed(name) {
            return Ok(Some(Kind::Other)); // Another system can have created it.
        }
        // Cloud storage also uses reparse points. Only this bit marks a link.
        const LINK: u32 = 0x2000_0000;
        Ok(self.find(name)?.map(|found| {
            let is = |attribute| found.dwFileAttributes & attribute != 0;
            if is(FILE_ATTRIBUTE_REPARSE_POINT) && found.dwReserved0 & LINK != 0 {
                Kind::Other
            } else if is(FILE_ATTRIBUTE_DIRECTORY) {
                Kind::Folder
            } else {
                Kind::File
            }
        }))
    }

    /// What takes up this name, if anything, and its revision.
    // Reading only this works even if another program keeps the file to itself.
    pub fn look(&self, name: &str) -> io::Result<Option<(Kind, Revision)>> {
        let kind = match self.kind(name)? {
            Some(Kind::File) => Kind::File,
            other => return Ok(other.map(|kind| (kind, Revision::default()))),
        };
        let file = OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(self.at(name)?);
        match file {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            file => Ok(Some((kind, revision(&file?)?))),
        }
    }

    /// The bytes that this user can still store here.
    pub fn free(&self) -> io::Result<u64> {
        let (path, mut free) = (wide(&self.path), 0);
        let none = ptr::null_mut();
        // SAFETY: the path ends with a zero, and `free` outlives the call.
        done(unsafe { GetDiskFreeSpaceExW(path.as_ptr(), &mut free, none, none) })?;
        Ok(free)
    }

    /// Only an attempt tells.
    pub fn writable(&self) -> bool {
        true
    }

    /// Other drives appear in a folder as links, which never sync.
    pub fn device(&self) -> io::Result<u64> {
        Ok(0)
    }

    pub fn mount(&self) -> io::Result<Mount> {
        Ok(Mount)
    }

    /// Whether something has exactly this name.
    pub fn has(&self, name: &str) -> io::Result<bool> {
        if !allowed(name) {
            return Ok(false);
        }
        Ok(self.find(name)?.is_some_and(|found| {
            let known = found.cFileName.iter().copied();
            known.take_while(|c| *c != 0).eq(name.encode_utf16())
        }))
    }

    /// Moves a file or folder, but never over an existing one.
    pub fn rename(&self, name: &str, to: &Self, new: &str) -> io::Result<()> {
        let (from, to) = (wide(&self.at(name)?), wide(&to.at(new)?));
        // SAFETY: both paths end with a zero.
        done(unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), MOVEFILE_WRITE_THROUGH) })
    }

    pub fn remove_file(&self, name: &str) -> io::Result<()> {
        fs::remove_file(self.at(name)?)
    }

    pub fn remove_child(&self, name: &str) -> io::Result<()> {
        fs::remove_dir(self.at(name)?)
    }

    pub fn hide(&self, name: &str) -> io::Result<()> {
        let path = wide(&self.at(name)?);
        // SAFETY: the path ends with a zero.
        done(unsafe { SetFileAttributesW(path.as_ptr(), FILE_ATTRIBUTE_HIDDEN) })
    }

    /// Gives a file that came from elsewhere the access rights of this folder.
    pub fn inherit(&self, name: &str) -> io::Result<()> {
        let path = wide(&self.at(name)?);
        // An empty list of rights lets those of the folder take effect.
        let mut rights = ACL::default();
        // SAFETY: the list has the size given, the path ends with a zero, and
        // both outlive the calls. The remaining values are optional.
        let error = unsafe {
            done(InitializeAcl(
                &mut rights,
                size_of::<ACL>() as u32,
                ACL_REVISION,
            ))?;
            SetNamedSecurityInfoW(
                path.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | UNPROTECTED_DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                &rights,
                ptr::null(),
            )
        };
        match error {
            ERROR_SUCCESS => Ok(()),
            code => Err(io::Error::from_raw_os_error(code as i32)),
        }
    }

    /// Makes changes to the names in this folder durable.
    // A move is by the time it returns. NTFS keeps the order of all others, so
    // they are once a later move is or a file is synced.
    pub fn sync(&self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(PartialEq)]
pub struct Mount;

/// Prepares a new file for its folder. A file stays protected against changes
/// when it is replaced.
pub fn fit_in(file: &File, _: &Dir, former: Option<&File>) -> io::Result<()> {
    let former = former.map(|file| file.metadata()).transpose()?;
    match former.map(|metadata| metadata.permissions()) {
        Some(permissions) if permissions.readonly() => file.set_permissions(permissions),
        _ => Ok(()),
    }
}

pub fn revision(file: &File) -> io::Result<Revision> {
    let handle = file.as_raw_handle();
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the handle is open, and `info` outlives the call.
    done(unsafe { GetFileInformationByHandle(handle, &mut info) })?;
    let mut basic = FILE_BASIC_INFO::default();
    let size = size_of::<FILE_BASIC_INFO>() as u32;
    // SAFETY: as above. This class of information has the type and size given.
    done(unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileBasicInfo,
            ptr::from_mut(&mut basic).cast(),
            size,
        )
    })?;
    let join = |high: u32, low: u32| (u64::from(high) << 32) | u64::from(low);
    // Simple drives such as memory cards only know when the content changed.
    let changed = match basic.ChangeTime {
        0 => basic.LastWriteTime,
        time => time,
    };
    const TICKS_BEFORE_1970: i64 = 116_444_736_000_000_000;
    let ticks = changed.saturating_sub(TICKS_BEFORE_1970).max(0) as u64;
    Ok(Revision {
        len: join(info.nFileSizeHigh, info.nFileSizeLow),
        id: join(info.nFileIndexHigh, info.nFileIndexLow),
        changed: ticks.saturating_mul(100),
    })
}

/// Whether another program keeps the file to itself.
pub fn in_use(error: &io::Error) -> bool {
    let code = error.raw_os_error().map(|code| code as u32);
    matches!(code, Some(ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION))
}

/// Reserves a folder until it is dropped.
pub type Lock = File;

/// Reserves a folder through the lock file in it.
pub fn lock(file: File, _: [u8; 16]) -> Result<Lock, TryLockError> {
    file.try_lock().map(|()| file)
}

/// Ends a connection, also for a thread that waits for it.
pub fn interrupt(socket: &TcpStream) -> io::Result<()> {
    let shutdown = socket.shutdown(Shutdown::Both);
    // That only affects later calls. This ends the one that waits.
    // SAFETY: the socket is open, and no memory is passed.
    unsafe { CancelIoEx(socket.as_raw_socket() as HANDLE, ptr::null()) };
    shutdown
}

/// Creates the folder of a profile. Those in a user's own folder are private.
pub fn private_folder(path: &Path) -> Result<PathBuf> {
    fs::create_dir_all(path)?;
    Ok(canonical(path)?)
}

/// Options for a file of a profile.
pub fn private_file() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.create(true);
    options
}

/// Puts a file in the place of another one, durably and at once.
pub fn replace(from: &Path, to: &Path) -> io::Result<()> {
    fs::rename(from, to)?;
    OpenOptions::new().write(true).open(to)?.sync_all()
}

/// Makes changes to the names in a folder durable, as `Dir::sync` does.
pub fn sync_folder(_: &Path) -> io::Result<()> {
    Ok(())
}

/// The one path that leads to a folder without links, in the form people know.
pub fn canonical(path: &Path) -> io::Result<PathBuf> {
    let path = path.canonicalize()?;
    let Some(text) = path.to_str() else {
        return Ok(path);
    };
    Ok(match text.strip_prefix(r"\\?\UNC\") {
        Some(share) => format!(r"\\{share}").into(),
        None => text.strip_prefix(r"\\?\").unwrap_or(text).into(),
    })
}

pub fn default_state() -> Result<PathBuf> {
    let data = env::var_os("LOCALAPPDATA").context("set LOCALAPPDATA or supply --state")?;
    Ok(PathBuf::from(data).join("lansync"))
}

pub fn host_name() -> String {
    env::var("COMPUTERNAME").unwrap_or_else(|_| "Windows PC".into())
}
