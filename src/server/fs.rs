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
use std::io::Read;
use std::path::Path;

#[cfg(unix)]
pub const DATA_DIR_MODE: u32 = 0o700;
#[cfg(unix)]
pub const DATABASE_MODE: u32 = 0o600;
#[cfg(unix)]
pub const LOCK_FILE_MODE: u32 = 0o600;
pub const DATABASE_FILE: &str = "server.sqlite3";
pub const LOCK_FILE: &str = "server.lock";

/// The first 100 bytes of a SQLite database header: magic string, page count,
/// user version and application id. The diagnostic reads them directly so it
/// never opens the database, creates a WAL sidecar or takes a lock.
const SQLITE_HEADER_BYTES: usize = 100;
const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";

#[derive(Debug)]
pub enum FsError {
    Missing(&'static str),
    Insecure(&'static str),
    Locked(&'static str),
    InvalidDatabase(&'static str),
    Unreadable(&'static str),
}

impl FsError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Missing(_) => crate::domain::diagnostics::DATA_DIR_MISSING,
            Self::Insecure(_) => "insecure_data_dir",
            Self::Locked(_) => "data_dir_locked",
            Self::InvalidDatabase(_) => "invalid_schema",
            Self::Unreadable(_) => crate::domain::diagnostics::DATABASE_UNREADABLE,
        }
    }

    pub fn description(&self) -> &'static str {
        match self {
            Self::Missing(message)
            | Self::Insecure(message)
            | Self::Locked(message)
            | Self::InvalidDatabase(message)
            | Self::Unreadable(message) => message,
        }
    }
}

/// Read-only state of a directory or file inside the data directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathState {
    Absent,
    Present { mode: Option<u32> },
}

/// Read-only inspection of the server database file. A missing database is
/// expected before the first start; an empty file is created by SQLite on the
/// first start; a present file is described by its header only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DatabaseInspection {
    Missing,
    Empty,
    Present {
        application_id: i32,
        user_version: i32,
        page_count: u32,
    },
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
        Self::acquire_file(&data_dir.join(LOCK_FILE))
    }

    pub(crate) fn acquire_file(path: &Path) -> Result<Self, FsError> {
        match std::fs::symlink_metadata(path) {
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
        let file = options.open(path).map_err(|_| {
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

/// Create one state directory owner-only (0700) inside the data directory, or
/// verify an existing one. A symlink, a reparse point, a non-directory, another
/// owner and any group or other permission bit are refused; an existing
/// directory is never chmodded silently. Used by the backup lease, the backup
/// set and the restored tree (F-032).
pub fn prepare_state_dir(path: &Path) -> Result<(), FsError> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => {
            if is_symlink_or_reparse(&metadata) {
                return Err(FsError::Insecure(
                    "A server state directory must not be a symlink or reparse point.",
                ));
            }
            if !metadata.is_dir() {
                return Err(FsError::Insecure(
                    "A server state directory must be a directory.",
                ));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir(path)
                .map_err(|_| FsError::Insecure("A server state directory could not be created."))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(DATA_DIR_MODE))
                    .map_err(|_| {
                        FsError::Insecure("A server state directory permissions could not be set.")
                    })?;
            }
        }
        Err(_) => {
            return Err(FsError::Insecure(
                "A server state directory could not be inspected.",
            ));
        }
    }
    let metadata = std::fs::metadata(path)
        .map_err(|_| FsError::Insecure("A server state directory could not be inspected."))?;
    owner_only(&metadata)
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

/// Inspect the server data directory without creating, chmodding or locking it.
///
/// The diagnostic path must stay strictly read-only: a missing directory, a
/// symlink, a non-directory, a directory owned by another user or any group or
/// other permission bit is reported as a failure and left unchanged.
pub fn inspect_data_dir(path: &Path) -> Result<(), FsError> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(FsError::Missing(
                "The server data directory does not exist; create it owner-only (0700) before checking.",
            ));
        }
        Err(_) => {
            return Err(FsError::Insecure(
                "The server data directory could not be inspected.",
            ));
        }
    };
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
    owner_only(&metadata)
}

/// Inspect one state subdirectory (`files/`, `stage/` or `maintenance/`)
/// without creating or changing it. A missing subdirectory is reported as
/// absent and is fine: the server creates it on first use.
pub fn inspect_subdirectory(data_dir: &Path, name: &str) -> Result<PathState, FsError> {
    inspect_path(&data_dir.join(name), false)
}

/// Inspect `server.lock` informationally without acquiring it. A missing lock
/// file is fine; a symlink or non-regular file is refused because the server
/// would refuse it. A wider mode is reported and the server restricts it to
/// 0600 when it acquires the lock.
pub fn inspect_lock(path: &Path) -> Result<PathState, FsError> {
    inspect_path(path, true)
}

fn inspect_path(path: &Path, lock: bool) -> Result<PathState, FsError> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(PathState::Absent);
        }
        Err(_) => {
            return Err(FsError::Insecure(if lock {
                "The server data directory lock file could not be inspected."
            } else {
                "A server state directory could not be inspected."
            }));
        }
    };
    if is_symlink_or_reparse(&metadata) {
        return Err(FsError::Insecure(if lock {
            "The server data directory lock file must not be a symlink or reparse point."
        } else {
            "A server state directory must not be a symlink or reparse point."
        }));
    }
    if lock && !metadata.is_file() {
        return Err(FsError::Insecure(
            "The server data directory lock file must be a regular file.",
        ));
    }
    if !lock && !metadata.is_dir() {
        return Err(FsError::Insecure(
            "A server state directory must be a directory.",
        ));
    }
    if !lock {
        owner_only(&metadata)?;
    }
    Ok(PathState::Present {
        mode: mode_bits(&metadata),
    })
}

/// Inspect the server database header without opening the database. A missing
/// file or an empty file is expected before the first start; a present file
/// must carry the SQLite magic, and its `application_id`, `user_version` and
/// page count are read from the 100-byte header.
pub fn inspect_database(path: &Path) -> Result<DatabaseInspection, FsError> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(DatabaseInspection::Missing);
        }
        Err(_) => {
            return Err(FsError::Insecure(
                "The server database path could not be inspected.",
            ));
        }
    };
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
    if metadata.len() == 0 {
        return Ok(DatabaseInspection::Empty);
    }

    let mut header = [0u8; SQLITE_HEADER_BYTES];
    let mut file = std::fs::File::open(path)
        .map_err(|_| FsError::Unreadable("The server database file could not be read."))?;
    file.read_exact(&mut header).map_err(|_| {
        FsError::InvalidDatabase("The server database file is shorter than a SQLite header.")
    })?;
    if &header[0..16] != SQLITE_MAGIC {
        return Err(FsError::InvalidDatabase(
            "The server database file is not a SQLite database.",
        ));
    }

    Ok(DatabaseInspection::Present {
        application_id: i32::from_be_bytes([header[68], header[69], header[70], header[71]]),
        user_version: i32::from_be_bytes([header[60], header[61], header[62], header[63]]),
        page_count: u32::from_be_bytes([header[28], header[29], header[30], header[31]]),
    })
}

fn owner_only(metadata: &std::fs::Metadata) -> Result<(), FsError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if metadata.uid() != unsafe { libc::geteuid() } {
            return Err(FsError::Insecure(
                "Server state directories must be owned by the current user.",
            ));
        }
        let mode = metadata.permissions().mode();
        if mode & 0o077 != 0 || mode & 0o700 != 0o700 {
            return Err(FsError::Insecure(
                "Server state directories must be owner-only (0700); group or other permission bits are refused.",
            ));
        }
    }
    #[cfg(not(unix))]
    let _ = metadata;
    Ok(())
}

fn mode_bits(metadata: &std::fs::Metadata) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        Some(metadata.permissions().mode() & 0o777)
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        None
    }
}

pub(crate) fn is_symlink_or_reparse(metadata: &std::fs::Metadata) -> bool {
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

#[cfg(test)]
mod inspection_tests {
    use super::*;

    fn private_dir(root: &Path) -> std::path::PathBuf {
        let data = root.join("server-data");
        std::fs::create_dir(&data).expect("data dir");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&data, std::fs::Permissions::from_mode(DATA_DIR_MODE))
                .expect("chmod");
        }
        data
    }

    #[test]
    fn inspects_an_owner_only_data_directory_without_creating_anything() {
        let root = tempfile::tempdir().expect("temp dir");
        let data = private_dir(root.path());
        inspect_data_dir(&data).expect("owner-only directory");
        assert!(!data.join(LOCK_FILE).exists());
        assert!(!data.join(DATABASE_FILE).exists());
    }

    #[test]
    fn refuses_a_missing_data_directory_without_creating_it() {
        let root = tempfile::tempdir().expect("temp dir");
        let missing = root.path().join("absent");
        let error = inspect_data_dir(&missing).expect_err("refused");
        assert_eq!(error.code(), "data_dir_missing");
        assert!(!missing.exists());
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_group_readable_subdirectory_without_changing_it() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().expect("temp dir");
        let data = private_dir(root.path());
        let stage = data.join("stage");
        std::fs::create_dir(&stage).expect("stage");
        std::fs::set_permissions(&stage, std::fs::Permissions::from_mode(0o750)).expect("chmod");
        let error = inspect_subdirectory(&data, "stage").expect_err("refused");
        assert_eq!(error.code(), "insecure_data_dir");
        assert_eq!(
            std::fs::metadata(&stage)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777,
            0o750
        );
    }

    #[test]
    fn reports_a_missing_subdirectory_as_absent() {
        let root = tempfile::tempdir().expect("temp dir");
        let data = private_dir(root.path());
        assert_eq!(
            inspect_subdirectory(&data, "maintenance").expect("absent"),
            PathState::Absent
        );
    }

    #[test]
    fn reports_a_missing_database_as_absent_and_an_empty_file_as_empty() {
        let root = tempfile::tempdir().expect("temp dir");
        let data = private_dir(root.path());
        assert_eq!(
            inspect_database(&data.join(DATABASE_FILE)).expect("missing"),
            DatabaseInspection::Missing
        );
        std::fs::write(data.join(DATABASE_FILE), b"").expect("empty file");
        assert_eq!(
            inspect_database(&data.join(DATABASE_FILE)).expect("empty"),
            DatabaseInspection::Empty
        );
    }

    #[test]
    fn reads_the_database_header_without_opening_the_database() {
        let root = tempfile::tempdir().expect("temp dir");
        let data = private_dir(root.path());
        let database = data.join(DATABASE_FILE);
        let connection = rusqlite::Connection::open(&database).expect("open");
        connection
            .execute_batch("PRAGMA user_version = 7; PRAGMA application_id = 1347507030;")
            .expect("pragmas");
        drop(connection);
        match inspect_database(&database).expect("inspected") {
            DatabaseInspection::Present {
                application_id,
                user_version,
                page_count,
            } => {
                assert_eq!(application_id, 1347507030);
                assert_eq!(user_version, 7);
                assert!(page_count >= 1);
            }
            other => panic!("unexpected inspection: {other:?}"),
        }
    }

    #[test]
    fn refuses_a_non_sqlite_database_file() {
        let root = tempfile::tempdir().expect("temp dir");
        let data = private_dir(root.path());
        let database = data.join(DATABASE_FILE);
        std::fs::write(&database, b"this is not a sqlite database").expect("write");
        let error = inspect_database(&database).expect_err("refused");
        assert_eq!(error.code(), "invalid_schema");
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_symlinked_database_inspection() {
        let root = tempfile::tempdir().expect("temp dir");
        let data = private_dir(root.path());
        let target = root.path().join("elsewhere");
        std::fs::write(&target, b"x").expect("target");
        std::os::unix::fs::symlink(&target, data.join(DATABASE_FILE)).expect("symlink");
        let error = inspect_database(&data.join(DATABASE_FILE)).expect_err("refused");
        assert_eq!(error.code(), "insecure_data_dir");
    }

    #[cfg(unix)]
    #[test]
    fn reports_a_lock_file_without_acquiring_or_changing_it() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().expect("temp dir");
        let data = private_dir(root.path());
        let lock = data.join(LOCK_FILE);
        std::fs::write(&lock, b"").expect("lock");
        std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o644)).expect("chmod");
        assert_eq!(
            inspect_lock(&lock).expect("lock state"),
            PathState::Present { mode: Some(0o644) }
        );
        assert_eq!(
            std::fs::metadata(&lock)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777,
            0o644
        );
        // The diagnostic did not acquire the lock: another holder can.
        let _holder = DataDirLock::acquire(&data).expect("lock is free");
    }
}
