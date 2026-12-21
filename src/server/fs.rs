//! Filesystem hardening for the server data directory.
//!
//! The data directory is created owner-only (0700) under a restrictive umask
//! (0077). Existing directories must be real directories owned by the current
//! user with no group or other permission bits; symlinks and Windows reparse
//! points are refused and an existing mode is never changed silently. The
//! server database file is owner-only (0600) and must not be a symlink.
//!
//! The server takes an exclusive, non-blocking lock on `server.lock` in the
//! data directory before it opens or migrates the database and holds it for
//! the process lifetime. The kernel releases the lock when the process exits,
//! including an abrupt kill, and the lock file is never deleted based on a
//! stale PID.

use std::fmt;
use std::path::Path;

#[cfg(unix)]
pub const DATA_DIR_MODE: u32 = 0o700;
#[cfg(unix)]
pub const DATABASE_MODE: u32 = 0o600;
#[cfg(unix)]
pub const LOCK_FILE_MODE: u32 = 0o600;
pub const DATABASE_FILE: &str = "server.sqlite3";
pub const LOCK_FILE: &str = "server.lock";

#[derive(Debug)]
pub enum FsError {
    Insecure(&'static str),
    Locked(&'static str),
}

impl FsError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Insecure(_) => "insecure_data_dir",
            Self::Locked(_) => "data_dir_locked",
        }
    }

    pub fn description(&self) -> &'static str {
        match self {
            Self::Insecure(message) | Self::Locked(message) => message,
        }
    }
}

impl fmt::Display for FsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.description())
    }
}

impl std::error::Error for FsError {}

/// Create or validate the server data directory.
pub fn prepare_data_dir(path: &Path) -> Result<(), FsError> {
    #[cfg(unix)]
    // Restrict files created by this process and its SQLite writer.
    unsafe {
        libc::umask(0o077);
    }

    #[cfg(unix)]
    let existed = std::fs::symlink_metadata(path).is_ok();
    std::fs::create_dir_all(path)
        .map_err(|_| FsError::Insecure("The server data directory could not be created."))?;

    let metadata = std::fs::symlink_metadata(path)
        .map_err(|_| FsError::Insecure("The server data directory could not be inspected."))?;
    if is_symlink_or_reparse(&metadata) {
        return Err(FsError::Insecure(
            "The server data directory must not be a symlink or reparse point.",
        ));
    }
    if !metadata.is_dir() {
        return Err(FsError::Insecure(
            "The server data directory must be a directory.",
        ));
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if metadata.uid() != unsafe { libc::geteuid() } {
            return Err(FsError::Insecure(
                "The server data directory must be owned by the current user.",
            ));
        }

        if !existed {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(DATA_DIR_MODE))
                .map_err(|_| {
                    FsError::Insecure("The server data directory permissions could not be set.")
                })?;
        }

        // Re-read after repairing a newly created directory. An existing
        // directory is never chmodded; a wider mode fails closed instead.
        let mode = std::fs::metadata(path)
            .map_err(|_| FsError::Insecure("The server data directory could not be inspected."))?
            .permissions()
            .mode();
        if mode & 0o077 != 0 || mode & 0o700 != 0o700 {
            return Err(FsError::Insecure(
                "The server data directory must be owner-only (0700); group or other permission bits are refused.",
            ));
        }
    }

    Ok(())
}

/// An exclusive, non-blocking lock on the server data directory.
///
/// The lock is released when this value is dropped or the process exits. The
/// lock file is never removed, so a file left by a crashed process does not
/// block a later start.
#[derive(Debug)]
pub struct DataDirLock {
    _file: std::fs::File,
}

impl DataDirLock {
    pub fn acquire(data_dir: &Path) -> Result<Self, FsError> {
        let path = data_dir.join(LOCK_FILE);
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) => {
                if is_symlink_or_reparse(&metadata) {
                    return Err(FsError::Insecure(
                        "The server data directory lock file must not be a symlink or reparse point.",
                    ));
                }
                if !metadata.is_file() {
                    return Err(FsError::Insecure(
                        "The server data directory lock file must be a regular file.",
                    ));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => {
                return Err(FsError::Insecure(
                    "The server data directory lock file could not be inspected.",
                ));
            }
        }

        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(LOCK_FILE_MODE).custom_flags(libc::O_NOFOLLOW);
        }
        let file = options.open(&path).map_err(|_| {
            FsError::Insecure("The server data directory lock file could not be opened.")
        })?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(LOCK_FILE_MODE))
                .map_err(|_| {
                    FsError::Insecure(
                        "The server data directory lock file permissions could not be set.",
                    )
                })?;
        }

        try_lock(&file).map_err(|error| {
            if lock_is_held(&error) {
                FsError::Locked(
                    "The server data directory is already in use by another server process.",
                )
            } else {
                FsError::Insecure("The server data directory lock could not be acquired.")
            }
        })?;

        Ok(Self { _file: file })
    }
}

#[cfg(unix)]
fn try_lock(file: &std::fs::File) -> std::io::Result<()> {
    use std::os::unix::io::AsRawFd;
    let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(unix)]
fn lock_is_held(error: &std::io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(code) if code == libc::EWOULDBLOCK || code == libc::EAGAIN
    )
}

#[cfg(windows)]
fn try_lock(file: &std::fs::File) -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::Storage::FileSystem::{
        LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx,
    };
    use windows_sys::Win32::System::IO::OVERLAPPED;

    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    let result = unsafe {
        LockFileEx(
            file.as_raw_handle(),
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            1,
            0,
            &mut overlapped,
        )
    };
    if result != 0 {
        Ok(())
    } else {
        Err(std::io::Error::from_raw_os_error(
            unsafe { GetLastError() } as i32
        ))
    }
}

#[cfg(windows)]
fn lock_is_held(error: &std::io::Error) -> bool {
    use windows_sys::Win32::Foundation::ERROR_LOCK_VIOLATION;
    error.raw_os_error() == Some(ERROR_LOCK_VIOLATION as i32)
}

#[cfg(not(any(unix, windows)))]
fn try_lock(_file: &std::fs::File) -> std::io::Result<()> {
    // No portable exclusive lock exists on this target; the operational rule
    // against two writers still applies.
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn lock_is_held(_error: &std::io::Error) -> bool {
    false
}

/// Refuse a database path that is a symlink, reparse point or not a regular
/// file. A missing path is fine; SQLite creates it inside the owner-only
/// directory.
pub fn verify_database_path(path: &Path) -> Result<(), FsError> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => {
            if is_symlink_or_reparse(&metadata) {
                return Err(FsError::Insecure(
                    "The server database must not be a symlink or reparse point.",
                ));
            }
            if !metadata.is_file() {
                return Err(FsError::Insecure(
                    "The server database path must be a regular file.",
                ));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => {
            return Err(FsError::Insecure(
                "The server database path could not be inspected.",
            ));
        }
    }
    Ok(())
}

/// Restrict the database file to the current user.
pub fn secure_database(path: &Path) -> Result<(), FsError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(DATABASE_MODE))
            .map_err(|_| FsError::Insecure("The server database permissions could not be set."))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn is_symlink_or_reparse(metadata: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    metadata.file_type().is_symlink()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn creates_an_owner_only_data_directory() {
        let root = tempfile::tempdir().expect("temp dir");
        let data = root.path().join("server-data");
        prepare_data_dir(&data).expect("prepared");
        assert!(data.is_dir());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&data)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, DATA_DIR_MODE);
        }
    }

    #[test]
    fn preparing_an_existing_owner_only_directory_is_idempotent() {
        let root = tempfile::tempdir().expect("temp dir");
        let data = root.path().join("server-data");
        std::fs::create_dir(&data).expect("data dir");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&data, std::fs::Permissions::from_mode(DATA_DIR_MODE))
                .expect("chmod");
        }
        prepare_data_dir(&data).expect("first");
        prepare_data_dir(&data).expect("second");
    }

    #[cfg(unix)]
    #[test]
    fn refuses_an_existing_directory_with_group_or_other_bits() {
        use std::os::unix::fs::PermissionsExt;
        for mode in [0o750, 0o755] {
            let root = tempfile::tempdir().expect("temp dir");
            let data = root.path().join("server-data");
            std::fs::create_dir(&data).expect("data dir");
            std::fs::set_permissions(&data, std::fs::Permissions::from_mode(mode)).expect("chmod");
            let error = prepare_data_dir(&data).expect_err("refused");
            assert_eq!(error.code(), "insecure_data_dir", "mode {mode:o}");
            assert_eq!(
                std::fs::metadata(&data)
                    .expect("metadata")
                    .permissions()
                    .mode()
                    & 0o777,
                mode,
                "the existing directory mode is not changed silently"
            );
        }
    }

    #[test]
    fn acquires_and_releases_the_data_directory_lock() {
        let root = tempfile::tempdir().expect("temp dir");
        let data = root.path().join("server-data");
        prepare_data_dir(&data).expect("prepared");

        let first = DataDirLock::acquire(&data).expect("first lock");
        assert!(data.join(LOCK_FILE).is_file(), "lock file exists");
        drop(first);

        DataDirLock::acquire(&data).expect("lock is released on drop");
    }

    #[test]
    fn refuses_a_second_lock_on_the_same_directory() {
        let root = tempfile::tempdir().expect("temp dir");
        let data = root.path().join("server-data");
        prepare_data_dir(&data).expect("prepared");

        let first = DataDirLock::acquire(&data).expect("first lock");
        let error = DataDirLock::acquire(&data).expect_err("second lock refused");
        assert_eq!(error.code(), "data_dir_locked");
        drop(first);

        DataDirLock::acquire(&data).expect("lock is released when the holder drops");
    }

    #[cfg(unix)]
    #[test]
    fn the_lock_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().expect("temp dir");
        let data = root.path().join("server-data");
        prepare_data_dir(&data).expect("prepared");

        let lock_path = data.join(LOCK_FILE);
        std::fs::write(&lock_path, b"").expect("lock file");
        std::fs::set_permissions(&lock_path, std::fs::Permissions::from_mode(0o644))
            .expect("chmod");

        let _lock = DataDirLock::acquire(&data).expect("lock");
        let mode = std::fs::metadata(&lock_path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "a pre-existing lock file is restricted");
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_symlinked_data_directory() {
        let root = tempfile::tempdir().expect("temp dir");
        let target = root.path().join("target");
        std::fs::create_dir(&target).expect("target");
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&target, &link).expect("symlink");
        let error = prepare_data_dir(&link).expect_err("refused");
        assert_eq!(error.code(), "insecure_data_dir");
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_symlinked_database_path() {
        let root = tempfile::tempdir().expect("temp dir");
        let target = root.path().join("elsewhere");
        std::fs::write(&target, b"not a database").expect("target");
        let link = root.path().join(DATABASE_FILE);
        std::os::unix::fs::symlink(&target, &link).expect("symlink");
        let error = verify_database_path(&link).expect_err("refused");
        assert_eq!(error.code(), "insecure_data_dir");
    }

    #[cfg(unix)]
    #[test]
    fn secures_the_database_file() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().expect("temp dir");
        let db = root.path().join(DATABASE_FILE);
        std::fs::write(&db, b"").expect("file");
        std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o644)).expect("chmod");
        secure_database(&db).expect("secured");
        let mode = std::fs::metadata(&db)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, DATABASE_MODE);
    }

    #[test]
    fn accepts_a_missing_database_path() {
        let root: PathBuf = tempfile::tempdir().expect("temp dir").path().join("db");
        verify_database_path(&root).expect("missing is fine");
    }
}
