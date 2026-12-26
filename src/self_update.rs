//! Managed install record, release layout, version source, journal snapshot and
//! uninstall ownership for F-057.
//!
//! The install tree contains binaries and release metadata only; user data stays
//! in `service::state_dir()`. No private key or credential is stored here. The
//! installer (F-061) writes `install.json`; this module reads it for `--version`,
//! verifies recorded ownership before `uninstall`, and takes the operator-visible
//! migration snapshot used by F-062.

use crate::domain::ErrorBody;
use crate::journal;
use crate::release;
use crate::service;
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use std::fs::{self, OpenOptions};
use std::io::{self, IsTerminal, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};
use uuid::Uuid;

/// The managed install record written by the client installer (F-061).
pub const INSTALL_RECORD: &str = "install.json";
/// Content-free self-update state (S11-R2 keeps update state in files).
pub const UPDATE_STATE: &str = "updates/state.json";
pub const SNAPSHOT_DIR: &str = "snapshots";
pub const SNAPSHOT_INDEX: &str = "index.json";
const SNAPSHOT_LOCK: &str = ".index.lock";

#[cfg(windows)]
const BIN_NAME: &str = "postquay.exe";
#[cfg(not(windows))]
const BIN_NAME: &str = "postquay";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedFile {
    pub path: PathBuf,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathEdit {
    pub file: PathBuf,
    pub marker: String,
    pub added: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallRecord {
    pub format_version: u64,
    pub version: String,
    pub release_version: String,
    pub release_seq: u64,
    pub target: String,
    pub channel: String,
    pub install_id: String,
    pub install_root: PathBuf,
    pub bin_dir: Option<PathBuf>,
    pub releases_dir: Option<PathBuf>,
    pub current: Option<PathBuf>,
    pub previous_release: Option<String>,
    pub trust_store: Option<PathBuf>,
    pub trust_expires_at: Option<String>,
    pub path_edit: Option<PathEdit>,
    pub owned_files: Vec<OwnedFile>,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotReport {
    pub snapshot_id: String,
    pub schema_version: i64,
    pub size_bytes: u64,
    pub sha256: String,
    pub created_at: String,
}

impl SnapshotReport {
    pub fn to_json(&self) -> Value {
        json!({
            "snapshot_id": self.snapshot_id,
            "schema_version": self.schema_version,
            "size_bytes": self.size_bytes,
            "sha256": self.sha256,
            "created_at": self.created_at,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UninstallReport {
    pub removed_files: usize,
    pub removed_bin_link: bool,
    pub removed_path_block: bool,
    pub data_purged: bool,
    pub state_present: bool,
}

impl UninstallReport {
    pub fn to_json(&self) -> Value {
        json!({
            "removed_files": self.removed_files,
            "removed_bin_link": self.removed_bin_link,
            "removed_path_block": self.removed_path_block,
            "data_purged": self.data_purged,
            "state_present": self.state_present,
        })
    }
}

/// The managed install root containing the running executable, if its path is
/// `releases/<version>/postquay` or `current/postquay` with an `install.json`.
pub fn managed_install_root() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    install_root_for_exe(&exe)
}

pub fn install_root_for_exe(exe: &Path) -> Option<PathBuf> {
    if exe.file_name().and_then(|name| name.to_str()) != Some(BIN_NAME) {
        return None;
    }
    let parent = exe.parent()?;
    if parent
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        == Some("releases")
    {
        let root = parent.parent()?.parent()?;
        if root.join(INSTALL_RECORD).is_file() {
            return Some(root.to_path_buf());
        }
    }
    if parent.file_name().and_then(|name| name.to_str()) == Some("current") {
        let root = parent.parent()?;
        if root.join(INSTALL_RECORD).is_file() {
            return Some(root.to_path_buf());
        }
    }
    None
}

/// The truthful version surface (S11-R4): the compiled version is the binary
/// version; the managed record only adds the release label, sequence and target.
pub fn version_json() -> Result<Value, ErrorBody> {
    let compiled = env!("CARGO_PKG_VERSION");
    match managed_install_root() {
        Some(root) => {
            let record = read_install_record(&root)?;
            Ok(json!({
                "version": compiled,
                "release_version": record.release_version,
                "release_seq": record.release_seq,
                "target": record.target,
                "managed": true,
            }))
        }
        None => Ok(json!({
            "version": compiled,
            "release_version": Value::Null,
            "release_seq": Value::Null,
            "target": env!("POSTQUAY_TARGET"),
            "managed": false,
        })),
    }
}

pub fn read_install_record(root: &Path) -> Result<InstallRecord, ErrorBody> {
    let path = root.join(INSTALL_RECORD);
    let metadata = fs::symlink_metadata(&path).map_err(|_| invalid_record())?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(invalid_record());
    }
    let bytes = fs::read(&path).map_err(|_| invalid_record())?;
    parse_install_record(&bytes, root)
}

pub fn parse_install_record(bytes: &[u8], root: &Path) -> Result<InstallRecord, ErrorBody> {
    let value: Value = serde_json::from_slice(bytes).map_err(|_| invalid_record())?;
    let object = value.as_object().ok_or_else(invalid_record)?;
    let format_version = object
        .get("format_version")
        .and_then(Value::as_u64)
        .ok_or_else(invalid_record)?;
    if format_version != 1 {
        return Err(invalid_record());
    }
    let string = |key: &str| {
        object
            .get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    let install_root = string("install_root").ok_or_else(invalid_record)?;
    let install_root = PathBuf::from(install_root);
    if !install_root.is_absolute() || !same_path(&install_root, root) {
        return Err(invalid_record());
    }
    let version = string("version")
        .filter(|value| release::version_word(value))
        .ok_or_else(invalid_record)?;
    let release_version = string("release_version")
        .filter(|value| release::version_word(value))
        .ok_or_else(invalid_record)?;
    let release_seq = object
        .get("release_seq")
        .and_then(Value::as_u64)
        .ok_or_else(invalid_record)?;
    let target = string("target")
        .filter(|value| release::target_word(value))
        .ok_or_else(invalid_record)?;
    let channel = string("channel").ok_or_else(invalid_record)?;
    if channel.len() > 16
        || !channel
            .chars()
            .all(|character| character.is_ascii_lowercase())
    {
        return Err(invalid_record());
    }
    let install_id = string("install_id").ok_or_else(invalid_record)?;
    if install_id.len() > 64
        || !install_id
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
    {
        return Err(invalid_record());
    }

    let mut owned_files = Vec::new();
    if let Some(entries) = object.get("owned_files").and_then(Value::as_array) {
        for entry in entries {
            let entry = entry.as_object().ok_or_else(invalid_record)?;
            let path = entry
                .get("path")
                .and_then(Value::as_str)
                .and_then(safe_owned_path)
                .ok_or_else(invalid_record)?;
            let sha256 = entry
                .get("sha256")
                .and_then(Value::as_str)
                .filter(|value| release::sha256_word(value))
                .ok_or_else(invalid_record)?;
            owned_files.push(OwnedFile {
                path,
                sha256: sha256.to_owned(),
            });
        }
    }
    for (index, entry) in owned_files.iter().enumerate() {
        if entry.path == Path::new(INSTALL_RECORD)
            || owned_files[..index]
                .iter()
                .any(|earlier| earlier.path == entry.path)
        {
            return Err(invalid_record());
        }
    }

    let path_of = |key: &str| {
        string(key).map(PathBuf::from).filter(|path| {
            path.is_absolute()
                && !path
                    .components()
                    .any(|component| matches!(component, Component::ParentDir))
        })
    };
    let releases_dir = path_of("releases_dir");
    let current = path_of("current");
    for path in [&releases_dir, &current].into_iter().flatten() {
        if !path.starts_with(root) {
            return Err(invalid_record());
        }
    }
    let bin_dir = path_of("bin_dir");
    let previous_release = string("previous_release").filter(|value| release::version_word(value));

    let trust = object.get("trust_store");
    let (trust_store, trust_expires_at) = match trust {
        Some(Value::Object(entry)) => {
            let path = entry
                .get("path")
                .and_then(Value::as_str)
                .map(PathBuf::from)
                .filter(|path| {
                    path.is_absolute()
                        && path.starts_with(root)
                        && !path
                            .components()
                            .any(|component| matches!(component, Component::ParentDir))
                })
                .ok_or_else(invalid_record)?;
            let expires_at = entry
                .get("expires_at")
                .and_then(Value::as_str)
                .filter(|value| release::parse_rfc3339(value).is_some())
                .map(str::to_owned);
            (Some(path), expires_at)
        }
        Some(Value::String(path)) => {
            let path = PathBuf::from(path);
            if !path.is_absolute()
                || !path.starts_with(root)
                || path
                    .components()
                    .any(|component| matches!(component, Component::ParentDir))
            {
                return Err(invalid_record());
            }
            (Some(path), None)
        }
        None | Some(Value::Null) => (None, None),
        _ => return Err(invalid_record()),
    };

    let path_edit = match object.get("path_edit") {
        Some(Value::Object(edit)) => {
            let file = edit
                .get("file")
                .and_then(Value::as_str)
                .map(PathBuf::from)
                .filter(|path| {
                    path.is_absolute()
                        && !path
                            .components()
                            .any(|component| matches!(component, Component::ParentDir))
                })
                .ok_or_else(invalid_record)?;
            let marker = edit
                .get("marker")
                .and_then(Value::as_str)
                .filter(|value| {
                    !value.is_empty()
                        && value.len() <= 64
                        && value.chars().all(|character| {
                            character.is_ascii_alphanumeric() || matches!(character, '-' | '_')
                        })
                })
                .ok_or_else(invalid_record)?;
            let added = edit
                .get("added")
                .and_then(Value::as_bool)
                .ok_or_else(invalid_record)?;
            Some(PathEdit {
                file,
                marker: marker.to_owned(),
                added,
            })
        }
        None | Some(Value::Null) => None,
        _ => return Err(invalid_record()),
    };

    Ok(InstallRecord {
        format_version,
        version,
        release_version,
        release_seq,
        target,
        channel,
        install_id,
        install_root,
        bin_dir,
        releases_dir,
        current,
        previous_release,
        trust_store,
        trust_expires_at,
        path_edit,
        owned_files,
        created_at: string("created_at"),
        updated_at: string("updated_at"),
    })
}

fn invalid_record() -> ErrorBody {
    ErrorBody::new(
        "invalid_request",
        false,
        "The managed install record is missing or invalid.",
    )
}

fn same_path(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    match (left.canonicalize(), right.canonicalize()) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

fn safe_owned_path(value: &str) -> Option<PathBuf> {
    let path = Path::new(value);
    if path.is_absolute() {
        return None;
    }
    let mut components = path.components();
    let first = components.next()?;
    if !matches!(first, Component::Normal(_)) {
        return None;
    }
    if components.any(|component| !matches!(component, Component::Normal(_))) {
        return None;
    }
    let first = first.as_os_str().to_str()?;
    if !matches!(first, "releases" | "trust" | "updates") {
        return None;
    }
    Some(path.to_path_buf())
}

fn not_found() -> ErrorBody {
    ErrorBody::new("not_found", false, "The local journal is missing.")
}

fn write_failed() -> ErrorBody {
    ErrorBody::write_failed()
}

/// Take one consistent SQLite online backup of the local journal. It never
/// migrates or writes a journal row; the source is opened read-only.
pub fn snapshot(out: Option<&Path>) -> Result<SnapshotReport, ErrorBody> {
    let state = service::state_dir().map_err(|_| invalid_record())?;
    let journal_path = state.join(crate::ipc::JOURNAL_FILE);
    if !journal_path.is_file() {
        return Err(not_found());
    }
    let diagnosis = match journal::diagnose(&journal_path) {
        Ok(diagnosis) => diagnosis,
        Err(journal::JournalError::UnsupportedSchema { .. }) => {
            return Err(ErrorBody::schema_newer());
        }
        Err(_) => return Err(invalid_record()),
    };
    if !diagnosis.complete {
        return Err(invalid_record());
    }
    let schema_version = diagnosis.version;
    let directory = out
        .map(Path::to_path_buf)
        .unwrap_or_else(|| state.join(SNAPSHOT_DIR));
    prepare_directory(&directory)?;

    let source_size = fs::metadata(&journal_path).map_err(|_| not_found())?.len();
    if let Some(headroom) = crate::server::uploads::headroom(&directory)
        && headroom.available < source_size.saturating_add(1024 * 1024)
    {
        return Err(ErrorBody::new(
            "insufficient_storage",
            true,
            "The snapshot destination does not have enough free space.",
        ));
    }

    let snapshot_id = Uuid::new_v4().to_string();
    let created_at = crate::server::events::rfc3339_utc(SystemTime::now());
    let stamp = created_at.replace(['-', ':'], "");
    let file_name = format!("journal-{schema_version}-{stamp}-{snapshot_id}.sqlite");
    let final_path = directory.join(&file_name);
    let temp_path = directory.join(format!(".{file_name}.tmp"));
    if final_path.exists() || temp_path.exists() {
        return Err(write_failed());
    }

    copy_journal(&journal_path, &temp_path)?;
    let result = (|| -> Result<SnapshotReport, ErrorBody> {
        set_mode(&temp_path, 0o600)?;
        let sha256 = release::sha256_file(&temp_path)?;
        let size_bytes = fs::metadata(&temp_path).map_err(|_| write_failed())?.len();
        fs::rename(&temp_path, &final_path).map_err(|_| write_failed())?;
        let entry = json!({
            "snapshot_id": snapshot_id,
            "schema_version": schema_version,
            "size_bytes": size_bytes,
            "sha256": sha256,
            "created_at": created_at,
        });
        let _index_lock = acquire_index_lock(&directory)?;
        append_index(&directory, &entry)?;
        Ok(SnapshotReport {
            snapshot_id,
            schema_version,
            size_bytes,
            sha256,
            created_at,
        })
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
        let _ = fs::remove_file(&final_path);
    }
    result
}

fn prepare_directory(directory: &Path) -> Result<(), ErrorBody> {
    if let Ok(metadata) = fs::symlink_metadata(directory)
        && (metadata.file_type().is_symlink() || !metadata.is_dir())
    {
        return Err(invalid_record());
    }
    fs::create_dir_all(directory).map_err(|_| write_failed())?;
    set_mode(directory, 0o700)
}

fn copy_journal(source_path: &Path, destination_path: &Path) -> Result<(), ErrorBody> {
    let source = Connection::open_with_flags(
        source_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|_| not_found())?;
    let _ = source.busy_timeout(Duration::from_secs(5));
    let _ = source.pragma_update(None, "query_only", true);
    let mut destination = Connection::open(destination_path).map_err(|_| write_failed())?;
    destination
        .busy_timeout(Duration::from_secs(5))
        .map_err(|_| write_failed())?;
    {
        let backup = rusqlite::backup::Backup::new(&source, &mut destination)
            .map_err(|_| invalid_record())?;
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match backup.step(256) {
                Ok(rusqlite::backup::StepResult::Done) => break,
                Ok(rusqlite::backup::StepResult::More) => {}
                Ok(rusqlite::backup::StepResult::Busy | rusqlite::backup::StepResult::Locked) => {
                    if Instant::now() >= deadline {
                        return Err(ErrorBody::new(
                            "service_busy",
                            true,
                            "The local service is holding the journal; retry the snapshot.",
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Ok(_) | Err(_) => return Err(invalid_record()),
            }
        }
    }
    let _ = destination.execute_batch("PRAGMA journal_mode = DELETE");
    drop(destination);
    drop(source);
    remove_sidecars(destination_path);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(destination_path)
        .map_err(|_| write_failed())?;
    file.sync_all().map_err(|_| write_failed())?;
    Ok(())
}

fn remove_sidecars(path: &Path) {
    for suffix in ["-wal", "-shm"] {
        let mut sidecar = path.as_os_str().to_os_string();
        sidecar.push(suffix);
        let _ = fs::remove_file(PathBuf::from(sidecar));
    }
}

struct IndexLock {
    path: PathBuf,
}

impl Drop for IndexLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Serialise index appends between concurrent `self snapshot` invocations. A
/// lock older than a minute is treated as stale and reclaimed once.
fn acquire_index_lock(directory: &Path) -> Result<IndexLock, ErrorBody> {
    let path = directory.join(SNAPSHOT_LOCK);
    for _ in 0..2 {
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut file) => {
                let _ = writeln!(file, "{}", std::process::id());
                let _ = file.sync_all();
                return Ok(IndexLock { path });
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let stale = fs::metadata(&path)
                    .and_then(|metadata| metadata.modified())
                    .ok()
                    .and_then(|modified| SystemTime::now().duration_since(modified).ok())
                    .is_some_and(|age| age > Duration::from_secs(60));
                if stale {
                    let _ = fs::remove_file(&path);
                    continue;
                }
                return Err(ErrorBody::new(
                    "service_busy",
                    true,
                    "Another snapshot is updating the index; retry the snapshot.",
                ));
            }
            Err(_) => return Err(write_failed()),
        }
    }
    Err(ErrorBody::new(
        "service_busy",
        true,
        "Another snapshot is updating the index; retry the snapshot.",
    ))
}

fn append_index(directory: &Path, entry: &Value) -> Result<(), ErrorBody> {
    let path = directory.join(SNAPSHOT_INDEX);
    let value = if path.exists() {
        let metadata = fs::symlink_metadata(&path).map_err(|_| write_failed())?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(write_failed());
        }
        let bytes = fs::read(&path).map_err(|_| write_failed())?;
        let value: Value = serde_json::from_slice(&bytes).map_err(|_| write_failed())?;
        let object = value.as_object().ok_or_else(write_failed)?;
        if object.get("format_version").and_then(Value::as_u64) != Some(1) {
            return Err(write_failed());
        }
        let mut snapshots = object
            .get("snapshots")
            .and_then(Value::as_array)
            .cloned()
            .ok_or_else(write_failed)?;
        snapshots.push(entry.clone());
        json!({"format_version": 1, "snapshots": snapshots})
    } else {
        json!({"format_version": 1, "snapshots": [entry.clone()]})
    };
    let bytes = serde_json::to_vec(&value).map_err(|_| write_failed())?;
    write_atomic(&path, &bytes, 0o600)
}

/// Remove only the paths recorded as owned by `install.json`. A digest mismatch
/// or an unmanaged executable refuses with `uninstall_conflict` before any
/// removal. `--purge-data` additionally erases the state directory after the
/// exact `DELETE` phrase or `--yes`.
pub fn uninstall(yes: bool, purge_data: bool) -> Result<UninstallReport, ErrorBody> {
    let root = managed_install_root().ok_or_else(ErrorBody::uninstall_conflict)?;
    let record = read_install_record(&root).map_err(|_| ErrorBody::uninstall_conflict())?;
    if !same_path(&record.install_root, &root) {
        return Err(ErrorBody::uninstall_conflict());
    }

    let mut owned = Vec::with_capacity(record.owned_files.len());
    for entry in &record.owned_files {
        let path = root.join(&entry.path);
        let metadata = fs::symlink_metadata(&path).map_err(|_| ErrorBody::uninstall_conflict())?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(ErrorBody::uninstall_conflict());
        }
        if release::sha256_file(&path).map_err(|_| ErrorBody::uninstall_conflict())? != entry.sha256
        {
            return Err(ErrorBody::uninstall_conflict());
        }
        owned.push(path);
    }

    let current = record
        .current
        .clone()
        .unwrap_or_else(|| root.join("current"));
    let current_link = symlink_under(&current, &root)?;
    let bin_dir = record
        .bin_dir
        .clone()
        .ok_or_else(ErrorBody::uninstall_conflict)?;
    let bin_link = bin_dir.join(BIN_NAME);
    let bin_removal = symlink_under(&bin_link, &root)?;
    let path_edit = record.path_edit.clone().filter(|edit| edit.added);
    if let Some(edit) = &path_edit {
        match fs::symlink_metadata(&edit.file) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() || !metadata.is_file() {
                    return Err(ErrorBody::uninstall_conflict());
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return Err(ErrorBody::uninstall_conflict()),
        }
    }

    let state = if purge_data {
        let state = service::state_dir().map_err(|_| invalid_record())?;
        if same_path(&state, &root) || state.starts_with(&root) || root.starts_with(&state) {
            return Err(ErrorBody::uninstall_conflict());
        }
        Some(state)
    } else {
        None
    };
    if state.is_some() && !yes {
        if !io::stdin().is_terminal() {
            return Err(ErrorBody::confirmation_required());
        }
        if !typed_confirmation("Type DELETE to erase local data: ", "DELETE") {
            return Err(ErrorBody::confirmation_required());
        }
    }

    // Remove the reversible pieces first so a failed profile write leaves every
    // owned file and `install.json` intact for a retry.
    let removed_path_block = match path_edit {
        Some(edit) => remove_path_block(&edit)?,
        None => false,
    };
    if let Some(link) = current_link {
        fs::remove_file(&link).map_err(|_| ErrorBody::uninstall_conflict())?;
    }
    let removed_bin_link = match bin_removal {
        Some(link) => {
            fs::remove_file(&link).map_err(|_| ErrorBody::uninstall_conflict())?;
            true
        }
        None => false,
    };
    let mut removed_files = 0;
    for path in owned {
        fs::remove_file(&path).map_err(|_| ErrorBody::uninstall_conflict())?;
        removed_files += 1;
    }
    remove_empty_directories(&root);
    fs::remove_file(root.join(INSTALL_RECORD)).map_err(|_| ErrorBody::uninstall_conflict())?;
    remove_empty_directories(&root);

    let mut data_purged = false;
    let mut state_present = false;
    if let Some(state) = state
        && state.exists()
    {
        state_present = true;
        fs::remove_dir_all(&state).map_err(|_| ErrorBody::uninstall_conflict())?;
        data_purged = true;
    }

    Ok(UninstallReport {
        removed_files,
        removed_bin_link,
        removed_path_block,
        data_purged,
        state_present,
    })
}

fn symlink_under(path: &Path, root: &Path) -> Result<Option<PathBuf>, ErrorBody> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if !metadata.file_type().is_symlink() {
                return Err(ErrorBody::uninstall_conflict());
            }
            let target = fs::read_link(path).map_err(|_| ErrorBody::uninstall_conflict())?;
            let target = if target.is_absolute() {
                target
            } else {
                path.parent().unwrap_or(root).join(target)
            };
            if target
                .components()
                .any(|component| matches!(component, Component::ParentDir))
            {
                return Err(ErrorBody::uninstall_conflict());
            }
            if !target.starts_with(root) {
                return Err(ErrorBody::uninstall_conflict());
            }
            Ok(Some(path.to_path_buf()))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(ErrorBody::uninstall_conflict()),
    }
}

fn remove_path_block(edit: &PathEdit) -> Result<bool, ErrorBody> {
    let metadata = match fs::symlink_metadata(&edit.file) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(_) => return Err(ErrorBody::uninstall_conflict()),
    };
    let mode = file_mode(&metadata);
    let bytes = fs::read(&edit.file).map_err(|_| ErrorBody::uninstall_conflict())?;
    let text = String::from_utf8(bytes).map_err(|_| ErrorBody::uninstall_conflict())?;
    let start_marker = format!("# >>> {} >>>", edit.marker);
    let end_marker = format!("# <<< {} <<<", edit.marker);
    let mut lines: Vec<&str> = text.lines().collect();
    let Some(start) = lines.iter().position(|line| line.trim() == start_marker) else {
        return Ok(false);
    };
    let Some(offset) = lines[start..]
        .iter()
        .position(|line| line.trim() == end_marker)
    else {
        return Ok(false);
    };
    lines.drain(start..=start + offset);
    let mut updated = lines.join("\n");
    if text.ends_with('\n') {
        updated.push('\n');
    }
    write_atomic(&edit.file, updated.as_bytes(), mode)?;
    Ok(true)
}

fn remove_empty_directories(root: &Path) {
    let releases = root.join("releases");
    if let Ok(entries) = fs::read_dir(&releases) {
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                let _ = fs::remove_dir(entry.path());
            }
        }
    }
    let _ = fs::remove_dir(&releases);
    for name in ["trust", "updates"] {
        let _ = fs::remove_dir(root.join(name));
    }
    let _ = fs::remove_dir(root);
}

fn typed_confirmation(prompt: &str, expected: &str) -> bool {
    eprint!("{prompt}");
    if io::stderr().flush().is_err() {
        return false;
    }
    let mut line = String::new();
    io::stdin().read_line(&mut line).is_ok() && line.trim() == expected
}

fn write_atomic(path: &Path, bytes: &[u8], mode: u32) -> Result<(), ErrorBody> {
    let parent = path.parent().ok_or_else(write_failed)?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file");
    let temp = parent.join(format!(".{name}.tmp-{}", Uuid::new_v4()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)
        .map_err(|_| write_failed())?;
    file.write_all(bytes).map_err(|_| write_failed())?;
    file.sync_all().map_err(|_| write_failed())?;
    drop(file);
    set_mode(&temp, mode)?;
    #[cfg(windows)]
    {
        let _ = fs::remove_file(path);
    }
    fs::rename(&temp, path).map_err(|_| {
        let _ = fs::remove_file(&temp);
        write_failed()
    })
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> Result<(), ErrorBody> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(|_| write_failed())
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) -> Result<(), ErrorBody> {
    Ok(())
}

#[cfg(unix)]
fn file_mode(metadata: &fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o777
}

#[cfg(not(unix))]
fn file_mode(_metadata: &fs::Metadata) -> u32 {
    0
}
