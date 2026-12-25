//! Single-writer discipline for a legacy role directory (F-054).
//!
//! The role lock is an advisory `<role>/.lock` file taken with `flock` on Unix
//! and `LockFileEx` on Windows through `std::fs::File::try_lock`. The adapter
//! holds it for as long as it may write, so two pollers can never publish into
//! one role directory. A publication is built in `<role>/.tmp-<uuid>/`, every
//! file is fsynced and closed, and the directory is renamed into place only
//! after its target is confirmed absent. The target check matters because
//! Unix `rename` replaces an existing target while Windows refuses it.
//!
//! Nothing here touches a peer role directory or the share root. The stale
//! temporary sweep removes only entries directly inside the caller's role
//! directory. `state.json` is advisory and regenerable from the journal.

use crate::ipc;
use crate::legacy::protocol;
use serde_json::json;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// The role's advisory lock file.
pub const LOCK_FILE: &str = ".lock";
/// The role's advisory processed-ID file.
pub const STATE_FILE: &str = "state.json";
/// The temporary publication directory prefix.
pub const TEMP_PREFIX: &str = ".tmp-";

/// Why a role lock could not be taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockFailure {
    /// Another process or open file description holds the lock.
    Conflict,
    /// The lock path is a symlink or reparse point.
    Invalid,
    /// The lock file could not be opened or locked for another reason.
    Io,
}

/// A held role lock. Dropping it releases the OS lock.
#[derive(Debug)]
pub struct RoleLock {
    _file: File,
}

/// Take the advisory role lock. The file is created read/write with mode 0600
/// on Unix and never follows a symlink.
pub fn lock_role(role_dir: &Path) -> Result<RoleLock, LockFailure> {
    let path = role_dir.join(LOCK_FILE);
    ipc::refuse_reparse(&path, "legacy role lock").map_err(|_| LockFailure::Invalid)?;
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(&path).map_err(|_| LockFailure::Io)?;
    match file.try_lock() {
        Ok(()) => Ok(RoleLock { _file: file }),
        Err(std::fs::TryLockError::WouldBlock) => Err(LockFailure::Conflict),
        Err(std::fs::TryLockError::Error(_)) => Err(LockFailure::Io),
    }
}

/// Remove every `.tmp-*` entry directly inside the caller's role directory.
/// A peer role directory is never passed here. Returns the number removed.
pub fn remove_stale_temps(role_dir: &Path) -> io::Result<usize> {
    let mut removed = 0;
    let entries = match fs::read_dir(role_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !name.starts_with(TEMP_PREFIX) {
            continue;
        }
        let path = entry.path();
        if fs::symlink_metadata(&path)
            .map(|metadata| metadata.is_dir())
            .unwrap_or(false)
        {
            fs::remove_dir_all(&path)?;
        } else {
            fs::remove_file(&path)?;
        }
        removed += 1;
    }
    Ok(removed)
}

/// Why a publication could not be renamed into place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublishFailure {
    /// The target message directory already exists.
    Collision,
    /// A filesystem operation failed.
    Io,
}

/// Rename one completed temporary directory to its final message directory.
/// The target must not exist. On Unix the caller's role lock is what excludes
/// another writer; the absence check prevents Unix `rename` from replacing an
/// existing directory. On Windows a collision is reported instead of replaced.
pub fn publish_directory(temp: &Path, target: &Path) -> Result<(), PublishFailure> {
    match fs::symlink_metadata(target) {
        Ok(_) => return Err(PublishFailure::Collision),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return Err(PublishFailure::Io),
    }
    if let Err(error) = fsync_dir(temp) {
        return Err(match error.kind() {
            io::ErrorKind::AlreadyExists => PublishFailure::Collision,
            _ => PublishFailure::Io,
        });
    }
    match fs::rename(temp, target) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            return Err(PublishFailure::Collision);
        }
        Err(_) => return Err(PublishFailure::Io),
    }
    fsync_dir(target.parent().unwrap_or_else(|| Path::new("."))).map_err(|_| PublishFailure::Io)?;
    Ok(())
}

/// A fresh temporary directory name inside the role directory.
pub fn temporary_name() -> String {
    format!("{TEMP_PREFIX}{}", Uuid::new_v4())
}

/// Create a private temporary publication directory under the role directory.
pub fn create_temporary(role_dir: &Path) -> io::Result<PathBuf> {
    let path = role_dir.join(temporary_name());
    fs::create_dir(&path)?;
    Ok(path)
}

/// Write one file and fsync it before returning.
pub fn write_file_synced(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.flush()?;
    file.sync_all()
}

/// fsync a directory where the operating system supports it. Windows has no
/// portable directory fsync; the file handles themselves are fsynced.
pub fn fsync_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        File::open(path)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

/// Read the role's advisory processed-ID list. A missing or malformed file is
/// an empty list: the journal is authoritative.
pub fn read_state(role_dir: &Path) -> Vec<String> {
    let path = role_dir.join(STATE_FILE);
    let Ok(bytes) =
        crate::legacy::share::read_regular(&path, crate::legacy::share::MAX_STATE_BYTES)
    else {
        return Vec::new();
    };
    protocol::parse_state(&bytes)
        .map(|state| state.processed)
        .unwrap_or_default()
}

/// Write the role's advisory processed-ID list with temp-plus-rename. The
/// temporary file is named `.tmp-<uuid>` so the next start removes it after a
/// crash; the inventory reports it as a temporary, never as a message.
pub fn write_state(role_dir: &Path, processed: &[String], updated_at: &str) -> io::Result<()> {
    let body = json!({
        "processed": processed,
        "updated_at": updated_at,
    })
    .to_string();
    let temp = role_dir.join(temporary_name());
    write_file_synced(&temp, body.as_bytes())?;
    let target = role_dir.join(STATE_FILE);
    if let Err(error) = fs::rename(&temp, &target) {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    fsync_dir(role_dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn a_held_role_lock_refuses_a_second_writer() {
        let temp = TempDir::new().expect("temp");
        let role = temp.path().join("OWNER");
        fs::create_dir_all(&role).expect("role");
        let first = lock_role(&role).expect("first lock");
        assert_eq!(lock_role(&role).unwrap_err(), LockFailure::Conflict);
        drop(first);
        assert!(lock_role(&role).is_ok(), "the lock is released on drop");
    }

    #[test]
    fn a_symlinked_lock_file_is_refused() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let temp = TempDir::new().expect("temp");
            let role = temp.path().join("OWNER");
            fs::create_dir_all(&role).expect("role");
            let target = temp.path().join("target");
            fs::write(&target, b"").expect("target");
            symlink(&target, role.join(LOCK_FILE)).expect("symlink");
            assert_eq!(lock_role(&role).unwrap_err(), LockFailure::Invalid);
        }
    }

    #[test]
    fn a_rename_into_an_absent_target_succeeds() {
        let temp = TempDir::new().expect("temp");
        let role = temp.path().join("OWNER");
        fs::create_dir_all(&role).expect("role");
        let staging = create_temporary(&role).expect("temp dir");
        write_file_synced(&staging.join("body.txt"), b"synthetic").expect("write");
        let target = role.join("11111111-1111-4111-8111-111111111111");
        publish_directory(&staging, &target).expect("publish");
        assert!(target.join("body.txt").is_file());
        assert!(!staging.exists());
    }

    #[test]
    fn a_rename_into_an_existing_target_is_a_collision() {
        let temp = TempDir::new().expect("temp");
        let role = temp.path().join("OWNER");
        fs::create_dir_all(&role).expect("role");
        let staging = create_temporary(&role).expect("temp dir");
        write_file_synced(&staging.join("body.txt"), b"synthetic").expect("write");
        let target = role.join("11111111-1111-4111-8111-111111111111");
        fs::create_dir_all(&target).expect("target");
        fs::write(target.join("keep.txt"), b"peer bytes").expect("peer file");
        assert_eq!(
            publish_directory(&staging, &target),
            Err(PublishFailure::Collision)
        );
        assert_eq!(
            fs::read(target.join("keep.txt")).expect("peer bytes"),
            b"peer bytes",
            "a collision never replaces an existing target"
        );
        assert!(
            staging.exists(),
            "the temporary directory is left for cleanup"
        );
    }

    #[test]
    fn stale_temporaries_are_removed_only_in_the_caller_role() {
        let temp = TempDir::new().expect("temp");
        let owner = temp.path().join("OWNER");
        let infra = temp.path().join("INFRA");
        fs::create_dir_all(&owner).expect("owner");
        fs::create_dir_all(&infra).expect("infra");
        let owner_temp = create_temporary(&owner).expect("owner temp");
        fs::write(owner_temp.join("partial"), b"x").expect("partial");
        let peer_temp = create_temporary(&infra).expect("peer temp");
        fs::write(peer_temp.join("partial"), b"y").expect("peer partial");
        let removed = remove_stale_temps(&owner).expect("sweep");
        assert_eq!(removed, 1);
        assert!(!owner_temp.exists());
        assert!(peer_temp.exists(), "a peer role directory is never touched");
    }

    #[test]
    fn state_is_written_by_temp_rename_and_replaced_on_the_next_write() {
        let temp = TempDir::new().expect("temp");
        let role = temp.path().join("OWNER");
        fs::create_dir_all(&role).expect("role");
        write_state(
            &role,
            &["11111111-1111-4111-8111-111111111111".to_owned()],
            "2026-01-02T03:04:05.678Z",
        )
        .expect("state");
        assert_eq!(
            read_state(&role),
            vec!["11111111-1111-4111-8111-111111111111".to_owned()]
        );
        write_state(
            &role,
            &[
                "11111111-1111-4111-8111-111111111111".to_owned(),
                "22222222-2222-4222-8222-222222222222".to_owned(),
            ],
            "2026-01-02T03:05:06.789Z",
        )
        .expect("state");
        assert_eq!(read_state(&role).len(), 2);
        assert!(
            !fs::read_dir(&role)
                .expect("read")
                .filter_map(|entry| entry.ok())
                .any(|entry| entry.file_name().to_string_lossy().starts_with(TEMP_PREFIX)),
            "a completed state write leaves no temporary behind"
        );
    }

    #[test]
    fn a_malformed_state_file_reads_as_empty() {
        let temp = TempDir::new().expect("temp");
        let role = temp.path().join("OWNER");
        fs::create_dir_all(&role).expect("role");
        fs::write(role.join(STATE_FILE), b"{not json").expect("state");
        assert!(read_state(&role).is_empty());
    }
}
