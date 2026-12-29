//! Mirror path rules and the cross-process writer lock.

use std::{
    ffi::OsStr,
    fs::{self, File, Metadata, OpenOptions, TryLockError},
    io,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

use super::MirrorError;

const SIDECAR_SUFFIXES: [&str; 3] = ["-wal", "-shm", "-journal"];
const LOCK_SUFFIX: &str = ".lock";

/// A mirror location whose parent directory is canonical.
#[derive(Debug)]
pub(super) struct MirrorPath {
    parent: PathBuf,
    database: PathBuf,
}

impl MirrorPath {
    pub fn resolve(path: &Path) -> Result<Self, MirrorError> {
        let name = path
            .file_name()
            .ok_or(MirrorError::InvalidPath("path does not name a file"))?;
        // Case-insensitive filesystems resolve these names in any case.
        let lowercase = name.as_encoded_bytes().to_ascii_lowercase();
        if SIDECAR_SUFFIXES
            .iter()
            .chain([&LOCK_SUFFIX])
            .any(|suffix| lowercase.ends_with(suffix.as_bytes()))
        {
            return Err(MirrorError::InvalidPath(
                "name is reserved for a database sidecar or lock",
            ));
        }
        let parent = match path.parent() {
            Some(parent) if parent != Path::new("") => parent,
            _ => Path::new("."),
        };
        let parent = parent.canonicalize().map_err(MirrorError::Io)?;
        let database = parent.join(name);
        Ok(Self { parent, database })
    }

    pub fn parent(&self) -> &Path {
        &self.parent
    }

    pub fn database(&self) -> &Path {
        &self.database
    }

    fn sibling(&self, suffix: &str) -> PathBuf {
        let mut name = self.database.as_os_str().to_owned();
        name.push(OsStr::new(suffix));
        name.into()
    }

    /// Checks the database and its sidecars; `None` means no mirror exists yet.
    pub fn inspect(&self) -> Result<Option<FileIdentity>, MirrorError> {
        // Sidecars first: a concurrent creator makes the database before them, so
        // the reverse order could mistake its new sidecars for orphans.
        let mut has_sidecar = false;
        for suffix in SIDECAR_SUFFIXES {
            has_sidecar |= regular_file(&self.sibling(suffix))?.is_some();
        }
        let database = regular_file(&self.database)?;
        if database.is_none() && has_sidecar {
            return Err(MirrorError::InvalidPath(
                "sidecar files exist without their database",
            ));
        }
        Ok(database)
    }
}

/// Never obtained by opening the file: closing a second descriptor of a database
/// would drop the POSIX locks SQLite holds on it in this process.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct FileIdentity {
    device: u64,
    inode: u64,
}

impl From<&Metadata> for FileIdentity {
    fn from(metadata: &Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
        }
    }
}

fn regular_file(path: &Path) -> Result<Option<FileIdentity>, MirrorError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(MirrorError::Io(error)),
    };
    if !metadata.is_file() {
        return Err(MirrorError::InvalidPath(
            "database, sidecars and lock must be regular files",
        ));
    }
    if metadata.nlink() > 1 {
        return Err(MirrorError::InvalidPath(
            "database, sidecars and lock must not have other hard links",
        ));
    }
    Ok(Some(FileIdentity::from(&metadata)))
}

/// The exclusive lock on a mirror's sidecar lock file, released on process death.
#[derive(Debug)]
pub(super) struct WriterLock {
    file: File,
    path: PathBuf,
    identity: FileIdentity,
}

impl WriterLock {
    pub fn acquire(mirror: &MirrorPath) -> Result<Self, MirrorError> {
        let path = mirror.sibling(LOCK_SUFFIX);
        let created = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path);
        let file = match created {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                regular_file(&path)?;
                File::open(&path)
            }
            result => result,
        }
        .map_err(MirrorError::Io)?;
        let metadata = file.metadata().map_err(MirrorError::Io)?;
        if metadata.len() != 0 {
            return Err(MirrorError::InvalidPath("lock file is not empty"));
        }
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(MirrorError::OwnerActive),
            Err(TryLockError::Error(error)) => return Err(MirrorError::Io(error)),
        }
        let lock = Self {
            identity: FileIdentity::from(&metadata),
            file,
            path,
        };
        lock.verify()?;
        Ok(lock)
    }

    fn verify(&self) -> Result<(), MirrorError> {
        verify_identity(&self.path, self.identity)
    }
}

impl Drop for WriterLock {
    fn drop(&mut self) {
        // Closing is not enough: a child being spawned by another thread briefly
        // holds a copy of the descriptor, which would keep the lock alive.
        let _ = self.file.unlock();
    }
}

/// Proof that this writer owns the files currently at the mirror's path.
#[derive(Debug)]
pub(super) struct Ownership {
    pub lock: WriterLock,
    pub database: PathBuf,
    pub identity: FileIdentity,
}

impl Ownership {
    pub fn verify(&self) -> Result<(), MirrorError> {
        self.lock.verify()?;
        verify_identity(&self.database, self.identity)
    }
}

fn verify_identity(path: &Path, expected: FileIdentity) -> Result<(), MirrorError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if FileIdentity::from(&metadata) == expected => Ok(()),
        _ => Err(MirrorError::OwnershipLost),
    }
}
