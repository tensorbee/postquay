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
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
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
    /// The release base URL recorded by the installer (F-062). Only `https://`
    /// and `file://` are accepted; plain `http://` is never used.
    pub base_url: Option<String>,
    /// `package` refuses `self update`; an unmanaged source build has none.
    pub managed_by: Option<String>,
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
    /// A running daemon owned by this install was stopped first (finding 4).
    pub stopped_service: bool,
    /// The owned systemd unit or launchd plist pointing at this install was
    /// removed (finding 4).
    pub login_unit_removed: bool,
}

impl UninstallReport {
    pub fn to_json(&self) -> Value {
        json!({
            "removed_files": self.removed_files,
            "removed_bin_link": self.removed_bin_link,
            "removed_path_block": self.removed_path_block,
            "data_purged": self.data_purged,
            "state_present": self.state_present,
            "stopped_service": self.stopped_service,
            "login_unit_removed": self.login_unit_removed,
        })
    }
}

/// The managed install root containing the running executable, if its path is
/// `releases/<version>/postquay` or `current/postquay` with an `install.json`,
/// or a link to one of these, such as the one on the `PATH`.
pub fn managed_install_root() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    install_root_for_exe(&exe)
}

/// The program that a managed install starts. An uninstall removes it.
pub fn managed_program() -> Option<PathBuf> {
    let program = managed_install_root()?.join("current").join(BIN_NAME);
    program.is_file().then_some(program)
}

/// The path a login item should start. A managed install keeps its releases side
/// by side and moves the `current` link, so the item must follow that link and
/// not the release that happened to create it.
#[cfg(any(unix, test))]
pub fn login_executable(exe: &Path) -> PathBuf {
    install_root_for_exe(exe)
        .map(|root| root.join("current").join(BIN_NAME))
        .filter(|current| current.is_file())
        .unwrap_or_else(|| exe.to_path_buf())
}

pub fn install_root_for_exe(exe: &Path) -> Option<PathBuf> {
    // macOS names a program as it was called, so by the link of the installer.
    // One link at a time keeps the path as the installer wrote it.
    let mut exe = exe.to_path_buf();
    for _ in 0..8 {
        if let Some(root) = root_above(&exe) {
            return Some(root);
        }
        let target = fs::read_link(&exe).ok()?;
        exe = exe.parent()?.join(target);
    }
    None
}

fn root_above(exe: &Path) -> Option<PathBuf> {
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
    if !install_root.is_absolute()
        || install_root
            .components()
            .any(|component| matches!(component, Component::ParentDir))
        || !same_path(&install_root, root)
    {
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
    let base_url = match object.get("base_url") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let value = value.as_str().ok_or_else(invalid_record)?;
            if !valid_base_url(value) {
                return Err(invalid_record());
            }
            Some(value.to_owned())
        }
    };
    let managed_by = match object.get("managed_by") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let value = value.as_str().ok_or_else(invalid_record)?;
            if value != "package" {
                return Err(invalid_record());
            }
            Some(value.to_owned())
        }
    };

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
        if !path_under_root(path, root, &install_root) {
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
                .filter(|path| path_under_root(path, root, &install_root))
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
            if !path_under_root(&path, root, &install_root) {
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
        base_url,
        managed_by,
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

fn path_under_root(path: &Path, root: &Path, recorded_root: &Path) -> bool {
    path.is_absolute()
        && !path
            .components()
            .any(|component| matches!(component, Component::ParentDir))
        && (path.starts_with(root) || path.starts_with(recorded_root))
}

/// True when `state` overlaps the managed install tree under any lexical or
/// canonical spelling of `state`, `root`, or `recorded_root` (C48-OPS-002).
fn purge_paths_overlap(state: &Path, root: &Path, recorded_root: &Path) -> bool {
    let state_real = fs::canonicalize(state).unwrap_or_else(|_| state.to_path_buf());
    let root_real = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let recorded_real =
        fs::canonicalize(recorded_root).unwrap_or_else(|_| recorded_root.to_path_buf());
    let state_forms = [state, state_real.as_path()];
    let root_forms = [
        root,
        root_real.as_path(),
        recorded_root,
        recorded_real.as_path(),
    ];
    state_forms.iter().any(|s| {
        root_forms
            .iter()
            .any(|r| same_path(s, r) || s.starts_with(r) || r.starts_with(s))
    })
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
    take_snapshot(out, false)
}

/// The same for an update, which removes it again when it is of no more use.
fn copy_for_update() -> Result<SnapshotReport, ErrorBody> {
    take_snapshot(None, true)
}

fn take_snapshot(out: Option<&Path>, for_update: bool) -> Result<SnapshotReport, ErrorBody> {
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
    match out {
        Some(chosen) => prepare_chosen_directory(chosen)?,
        None => prepare_directory(&directory)?,
    }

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

    let result = (|| -> Result<SnapshotReport, ErrorBody> {
        // The folder may be open to others. SQLite would make a file that they
        // can read, and it keeps the mode of one that is there.
        create_private(&temp_path, 0o600)?;
        copy_journal(&journal_path, &temp_path)?;
        let sha256 = release::sha256_file(&temp_path)?;
        let size_bytes = fs::metadata(&temp_path).map_err(|_| write_failed())?.len();
        let mut entry = json!({
            "snapshot_id": snapshot_id,
            "schema_version": schema_version,
            "size_bytes": size_bytes,
            "sha256": sha256,
            "created_at": created_at,
        });
        let publish = || fs::rename(&temp_path, &final_path).map_err(|_| write_failed());
        let _index_lock = acquire_index_lock(&directory)?;
        if for_update {
            // In this order nothing can be left that `remove_old_copies` does
            // not know. An entry without its file does no harm.
            entry["for_update"] = json!(true);
            append_index(&directory, &entry)?;
            publish()?;
        } else {
            publish()?;
            append_index(&directory, &entry)?;
        }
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

/// A folder that somebody named may be there for others too. Only a new one is
/// closed to them; the copy itself always is.
fn prepare_chosen_directory(directory: &Path) -> Result<(), ErrorBody> {
    match fs::symlink_metadata(directory) {
        Ok(metadata) if metadata.is_dir() => Ok(()),
        _ => prepare_directory(directory),
    }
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
    hold_snapshot(&source).map_err(|_| invalid_record())?;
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

/// Read one state of a database until this connection closes. A copy in steps
/// would otherwise start again whenever somebody writes in between.
pub fn hold_snapshot(source: &Connection) -> rusqlite::Result<()> {
    source.execute_batch("BEGIN")?;
    source.query_row("SELECT COUNT(*) FROM sqlite_master", [], |_| Ok(()))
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

/// What one uninstall removes. Finding it changes nothing.
struct UninstallPlan {
    record: InstallRecord,
    owned: Vec<PathBuf>,
    current_link: Option<PathBuf>,
    bin_removal: Option<PathBuf>,
    path_edit: Option<PathEdit>,
    state: Option<PathBuf>,
}

fn plan_uninstall(root: &Path, purge_data: bool) -> Result<UninstallPlan, ErrorBody> {
    let record = read_install_record(root).map_err(|_| ErrorBody::uninstall_conflict())?;
    if !same_path(&record.install_root, root) {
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
    let current_link = symlink_under(&current, root, &record.install_root)?;
    let bin_dir = record
        .bin_dir
        .clone()
        .ok_or_else(ErrorBody::uninstall_conflict)?;
    let bin_link = bin_dir.join(BIN_NAME);
    let bin_removal = symlink_under(&bin_link, root, &record.install_root)?;
    let path_edit = record.path_edit.clone().filter(|edit| edit.added);
    if let Some(edit) = &path_edit {
        // It may be a link, for people who keep these files elsewhere. The
        // installer follows it too.
        match fs::metadata(&edit.file) {
            Ok(metadata) => {
                if !metadata.is_file() {
                    return Err(ErrorBody::uninstall_conflict());
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return Err(ErrorBody::uninstall_conflict()),
        }
    }

    let state = if purge_data {
        let state = service::state_dir().map_err(|_| invalid_record())?;
        if purge_paths_overlap(&state, root, &record.install_root) {
            return Err(ErrorBody::uninstall_conflict());
        }
        Some(state)
    } else {
        None
    };
    Ok(UninstallPlan {
        record,
        owned,
        current_link,
        bin_removal,
        path_edit,
        state,
    })
}

/// Remove only the paths recorded as owned by `install.json`. A digest mismatch
/// or an unmanaged executable refuses with `uninstall_conflict` before any
/// removal. `--purge-data` additionally erases the state directory after the
/// exact `DELETE` phrase or `--yes`.
pub fn uninstall(yes: bool, purge_data: bool, may_ask: bool) -> Result<UninstallReport, ErrorBody> {
    let root = managed_install_root().ok_or_else(ErrorBody::uninstall_conflict)?;
    let plan = plan_uninstall(&root, purge_data)?;
    if plan.state.is_some() && !yes {
        if !may_ask || !io::stdin().is_terminal() {
            return Err(ErrorBody::confirmation_required());
        }
        if !typed_confirmation("Type DELETE to erase local data: ", "DELETE") {
            return Err(ErrorBody::confirmation_required());
        }
    }

    // An update or rollback changes the same files and would put some of them
    // back. One may have run while the question was open, so what is there is
    // read again now that no updater can change it (C58-OPS-001).
    let mut update_lock = Some(acquire_update_lock(&root)?);
    let UninstallPlan {
        record,
        owned,
        current_link,
        bin_removal,
        path_edit,
        state,
    } = plan_uninstall(&root, purge_data)?;
    let root_real = fs::canonicalize(&root).unwrap_or_else(|_| root.clone());

    // A running daemon and the owned login unit are stopped/removed before the
    // binary is deleted, so uninstall cannot leave a process running from a
    // deleted executable or a login unit pointing at a missing path (finding 4).
    let mut stopped_service = false;
    let running = service::state_dir().map_err(|_| ErrorBody::uninstall_conflict())?;
    if let Ok(value) = service::state()
        && value["data"]["state"].as_str() == Some("running")
    {
        let _ = service::stop();
        stopped_service = true;
    }
    // One that starts, ends or is stuck does not answer, and still writes its
    // journal. Only its lock tells when it is gone.
    // It is kept until the programs are gone, so that nothing starts again.
    let mut held = if ran_here(&running) {
        Some(wait_until_stopped(&running, STOP_TIMEOUT)?)
    } else {
        None
    };
    let login_unit_removed = crate::supervisor::uninstall_for_install(&[
        root.as_path(),
        record.install_root.as_path(),
        root_real.as_path(),
    ])
    .map_err(|_| ErrorBody::uninstall_conflict())?
    .is_some();

    // Remove the reversible pieces first so a failed profile write leaves every
    // owned file and `install.json` intact for a retry.
    let removed_path_block = match path_edit {
        Some(edit) => remove_path_blocks(&edit)?,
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
    // The updater's own notes are about an install that is gone, and would keep
    // the installer from using this folder again.
    let _ = cleanup_staging(&root);
    for name in [UPDATE_STATE, UPDATE_PENDING] {
        let _ = fs::remove_file(root.join(name));
    }
    remove_unfinished_writes(&root);
    remove_empty_directories(&root);
    fs::remove_file(root.join(INSTALL_RECORD)).map_err(|_| ErrorBody::uninstall_conflict())?;
    // Until the record is gone, another updater must see the same lock file.
    if cfg!(windows) {
        // An open file cannot be deleted there.
        update_lock = None;
    }
    let _ = fs::remove_file(root.join(UPDATE_LOCK));
    remove_empty_directories(&root);
    drop(update_lock);

    let mut data_purged = false;
    let mut state_present = false;
    if let Some(state) = state
        && state.exists()
    {
        state_present = true;
        if cfg!(windows) {
            // An open file cannot be deleted there, and no program is left.
            held = None;
        }
        fs::remove_dir_all(&state).map_err(|_| ErrorBody::uninstall_conflict())?;
        data_purged = true;
    }
    drop(held);

    Ok(UninstallReport {
        removed_files,
        removed_bin_link,
        removed_path_block,
        data_purged,
        state_present,
        stopped_service,
        login_unit_removed,
    })
}

fn symlink_under(
    path: &Path,
    root: &Path,
    recorded_root: &Path,
) -> Result<Option<PathBuf>, ErrorBody> {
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
            if !target.starts_with(root) && !target.starts_with(recorded_root) {
                return Err(ErrorBody::uninstall_conflict());
            }
            Ok(Some(path.to_path_buf()))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(ErrorBody::uninstall_conflict()),
    }
}

/// What the installer writes around its line. Its record names the marker
/// `postquay-installer`, and only the first of the files it changed.
const INSTALLER_MARKER: &str = "postquay installer";

fn remove_path_blocks(edit: &PathEdit) -> Result<bool, ErrorBody> {
    let mut files = vec![edit.file.clone()];
    for name in [".profile", ".zshrc"] {
        let file = edit.file.with_file_name(name);
        if file != edit.file && fs::metadata(&file).is_ok_and(|found| found.is_file()) {
            files.push(file);
        }
    }
    let mut removed = false;
    for file in files {
        for marker in [edit.marker.as_str(), INSTALLER_MARKER] {
            removed |= remove_path_block(&PathEdit {
                file: file.clone(),
                marker: marker.to_owned(),
                added: true,
            })?;
        }
    }
    Ok(removed)
}

fn remove_path_block(edit: &PathEdit) -> Result<bool, ErrorBody> {
    let file = match fs::canonicalize(&edit.file) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(_) => return Err(ErrorBody::uninstall_conflict()),
    };
    let metadata = fs::metadata(&file).map_err(|_| ErrorBody::uninstall_conflict())?;
    let mode = file_mode(&metadata);
    let bytes = fs::read(&file).map_err(|_| ErrorBody::uninstall_conflict())?;
    let start_marker = format!("# >>> {} >>>", edit.marker);
    let end_marker = format!("# <<< {} <<<", edit.marker);
    // Everything else stays as it is, whatever its encoding.
    let mut lines: Vec<&[u8]> = bytes.split_inclusive(|byte| *byte == b'\n').collect();
    let at = |lines: &[&[u8]], marker: &str| {
        lines
            .iter()
            .position(|line| line.trim_ascii() == marker.as_bytes())
    };
    let Some(start) = at(&lines, &start_marker) else {
        return Ok(false);
    };
    let Some(offset) = at(&lines[start..], &end_marker) else {
        return Ok(false);
    };
    lines.drain(start..=start + offset);
    write_atomic(&file, &lines.concat(), mode)?;
    Ok(true)
}

/// Remove the programs that no rollback can go to any more. One that somebody
/// changed is not ours and stays.
fn remove_old_releases(root: &Path, state: &UpdateState) -> Result<(), ErrorBody> {
    let path = root.join(INSTALL_RECORD);
    let bytes = fs::read(&path).map_err(|_| invalid_record())?;
    let mut value: Value = serde_json::from_slice(&bytes).map_err(|_| invalid_record())?;
    let entries = value
        .get_mut("owned_files")
        .and_then(Value::as_array_mut)
        .ok_or_else(invalid_record)?;
    let mut old = Vec::new();
    entries.retain(|entry| {
        let field = |key: &str| entry.get(key).and_then(Value::as_str).unwrap_or_default();
        let version = field("path")
            .strip_prefix("releases/")
            .and_then(|rest| rest.strip_suffix(&format!("/{BIN_NAME}")))
            .filter(|version| !version.is_empty() && !version.contains(['/', '\\']));
        let Some(version) = version else { return true };
        if version == state.current_version || Some(version) == state.previous_version.as_deref() {
            return true;
        }
        let directory = root.join("releases").join(version);
        let ours = release::sha256_file(&directory.join(BIN_NAME))
            .is_ok_and(|digest| digest == field("sha256"));
        if ours {
            old.push(directory);
        }
        !ours
    });
    if old.is_empty() {
        return Ok(());
    }
    // The record first: an uninstall also removes a program it does not name.
    let bytes = serde_json::to_vec(&value).map_err(|_| write_failed())?;
    write_atomic(&path, &bytes, 0o600)?;
    for directory in old {
        remove_unrecorded_release(&directory);
    }
    Ok(())
}

/// An update that failed or was cut off leaves a program that no record knows.
/// A folder that holds anything else is not touched.
fn remove_unrecorded_release(directory: &Path) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    let mut programs = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else { return };
        let name = entry.file_name();
        let ours = name == BIN_NAME || is_unfinished(&name.to_string_lossy(), BIN_NAME);
        if !ours || !entry.file_type().is_ok_and(|kind| kind.is_file()) {
            return;
        }
        programs.push(entry.path());
    }
    for program in programs {
        let _ = fs::remove_file(program);
    }
    let _ = fs::remove_dir(directory);
}

/// Whether `file` is what a cut-off write of `name` left. `packaging/install.sh`
/// puts a dot before its number, and this program a hyphen.
fn is_unfinished(file: &str, name: &str) -> bool {
    file.strip_prefix(&format!(".{name}.tmp"))
        .is_some_and(|rest| rest.starts_with(['-', '.']))
}

/// A write that was cut off leaves its temporary file, here or by
/// `packaging/install.sh`. Only names that they use are removed.
fn remove_unfinished_writes(root: &Path) {
    for (directory, names) in [
        ("", &["current", "install.json"][..]),
        ("trust", &["keys", "keys.json"]),
        ("updates", &["state.json", "pending.json"]),
    ] {
        let Ok(entries) = fs::read_dir(root.join(directory)) else {
            continue;
        };
        for entry in entries.flatten() {
            let file = entry.file_name();
            let file = file.to_string_lossy();
            let ours = names.iter().any(|name| is_unfinished(&file, name));
            if ours && entry.file_type().is_ok_and(|kind| !kind.is_dir()) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

fn remove_empty_directories(root: &Path) {
    let releases = root.join("releases");
    if let Ok(entries) = fs::read_dir(&releases) {
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                remove_unrecorded_release(&entry.path());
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
    let mut file = create_private(&temp, mode)?;
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    let result = written
        .map_err(|_| write_failed())
        .and_then(|()| set_mode(&temp, mode))
        .and_then(|()| {
            #[cfg(windows)]
            {
                let _ = fs::remove_file(path);
            }
            fs::rename(&temp, path).map_err(|_| write_failed())
        });
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

/// A new file that never has more permissions than `mode`.
fn create_private(path: &Path, mode: u32) -> Result<fs::File, ErrorBody> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, mode);
    #[cfg(not(unix))]
    let _ = mode;
    options.open(path).map_err(|_| write_failed())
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
// ---------------------------------------------------------------------------
// F-062 verified client self-update, restart journal and rollback.
//
// Update state is files beside the install (`updates/update.lock`,
// `updates/state.json`, `updates/pending.json`) and in the state directory
// (`snapshots/`, `updates/health.json`). No local migration is added (S11-R2):
// the journal stays at 19 and every write here is a temp-file-plus-rename.
// ---------------------------------------------------------------------------

pub const UPDATE_DIR: &str = "updates";
pub const UPDATE_LOCK: &str = "updates/update.lock";
pub const UPDATE_PENDING: &str = "updates/pending.json";
pub const UPDATE_HEALTH: &str = "updates/health.json";
pub const DEFAULT_BASE_URL: &str = "https://tensorbee.github.io/postquay";
const UPDATE_FORMAT_VERSION: u64 = 1;
const STAGING_PREFIX: &str = "staging-";
const MAX_MANIFEST_BYTES: usize = 64 * 1024;
const MAX_SIGNATURE_BYTES: usize = 16 * 1024;
const MAX_ROTATION_BYTES: usize = 64 * 1024;

/// A rotation file and its detached signature, when a release carries one.
type RotationFiles = Option<(Vec<u8>, Vec<u8>)>;
const MAX_ARCHIVE_BYTES: u64 = 512 * 1024 * 1024;
const HEADROOM_BYTES: u64 = 64 * 1024 * 1024;
const HEALTH_TIMEOUT: Duration = Duration::from_secs(10);
/// Long enough for a transfer or a request in flight to end.
pub const STOP_TIMEOUT: Duration = Duration::from_secs(30);
const SERVICE_TIMEOUT: Duration = Duration::from_secs(30);

/// Every phase of the restart journal. Terminal phases are `committed`,
/// `failed` and `rolled_back`; everything else is resumed or discarded.
pub const PHASE_REQUESTED: &str = "requested";
pub const PHASE_LOCKED: &str = "locked";
pub const PHASE_STAGED: &str = "staged";
pub const PHASE_VERIFIED: &str = "verified";
pub const PHASE_SNAPSHOT_TAKEN: &str = "snapshot_taken";
pub const PHASE_REPLACED: &str = "replaced";
pub const PHASE_SERVICE_STARTED: &str = "service_started";
pub const PHASE_HEALTH_CHECKED: &str = "health_checked";
pub const PHASE_COMMITTED: &str = "committed";
pub const PHASE_ROLLED_BACK: &str = "rolled_back";
pub const PHASE_ROLLBACK_ABORTING: &str = "rollback_aborting";
pub const PHASE_FAILED: &str = "failed";

#[derive(Debug, Clone, Default)]
pub struct UpdateOptions {
    pub version: Option<String>,
    pub allow_downgrade: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckReport {
    pub current_version: String,
    pub current_release: String,
    pub current_seq: u64,
    pub available_version: String,
    pub available_seq: u64,
    pub target: String,
    pub compatible: bool,
    pub current: bool,
    pub downgrade: bool,
    pub replay: bool,
    pub expires_at: String,
    pub notes: String,
}

impl CheckReport {
    pub fn to_json(&self) -> Value {
        json!({
            "command": "update_check",
            "current_version": self.current_version,
            "current_release": self.current_release,
            "current_release_seq": self.current_seq,
            "available_version": self.available_version,
            "available_release_seq": self.available_seq,
            "target": self.target,
            "compatible": self.compatible,
            "current": self.current,
            "downgrade": self.downgrade,
            "replay": self.replay,
            "expires_at": self.expires_at,
            "notes": self.notes,
            "installed": false,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateReport {
    pub outcome: String,
    pub from_version: String,
    pub to_version: String,
    pub release_seq: u64,
    pub current_version: String,
    pub snapshot_id: Option<String>,
    pub service_state: String,
    pub paused: bool,
    pub queued: i64,
    pub held: i64,
    pub recovered: Option<String>,
}

impl UpdateReport {
    pub fn to_json(&self) -> Value {
        json!({
            "command": "update",
            "outcome": self.outcome,
            "from_version": self.from_version,
            "to_version": self.to_version,
            "release_seq": self.release_seq,
            "current_version": self.current_version,
            "snapshot_id": self.snapshot_id,
            "service_state": self.service_state,
            "paused": self.paused,
            "queued": self.queued,
            "held": self.held,
            "recovered": self.recovered,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RollbackReport {
    pub outcome: String,
    pub from_version: String,
    pub to_version: String,
    pub release_seq: u64,
    pub schema_version: i64,
    pub queued: i64,
    pub held: i64,
    pub newer_writes: bool,
    pub snapshot_restored: bool,
    pub service_state: String,
}

impl RollbackReport {
    pub fn to_json(&self) -> Value {
        json!({
            "command": "rollback",
            "outcome": self.outcome,
            "from_version": self.from_version,
            "to_version": self.to_version,
            "release_seq": self.release_seq,
            "schema_version": self.schema_version,
            "queued": self.queued,
            "held": self.held,
            "newer_writes": self.newer_writes,
            "snapshot_restored": self.snapshot_restored,
            "service_state": self.service_state,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusReport {
    pub managed: bool,
    pub current_version: Option<String>,
    pub current_release: Option<String>,
    pub current_seq: Option<u64>,
    pub previous_version: Option<String>,
    pub pending_phase: Option<String>,
    pub last_outcome: Option<String>,
    pub rollback_available: bool,
    pub queued: i64,
    pub held: i64,
    pub schema_version: Option<i64>,
    /// The rotation sequence persisted in the pinned trust store (S11-R12).
    pub trust_rotation_seq: Option<u64>,
}

impl StatusReport {
    pub fn to_json(&self) -> Value {
        json!({
            "command": "update_status",
            "managed": self.managed,
            "current_version": self.current_version,
            "current_release": self.current_release,
            "current_release_seq": self.current_seq,
            "previous_version": self.previous_version,
            "pending_phase": self.pending_phase,
            "last_outcome": self.last_outcome,
            "rollback_available": self.rollback_available,
            "queued": self.queued,
            "held": self.held,
            "schema_version": self.schema_version,
            "trust_rotation_seq": self.trust_rotation_seq,
        })
    }
}

#[derive(Debug, Clone)]
struct UpdateState {
    last_release_seq: u64,
    current_version: String,
    current_seq: u64,
    current_schema_min: i64,
    current_schema_max: i64,
    current_protocol_major: u64,
    previous_version: Option<String>,
    previous_seq: u64,
    previous_schema_min: i64,
    previous_schema_max: i64,
    previous_protocol_major: u64,
    previous_archive_sha256: Option<String>,
    trust_rotation_seq: u64,
    snapshot_id: Option<String>,
    journal_fingerprint: Option<String>,
    last_service_state: String,
    last_outcome: String,
}

/// The outcome of an installation that no update has written down yet.
const INSTALLED: &str = "installed";

impl UpdateState {
    fn from_record(record: &InstallRecord) -> Self {
        Self {
            last_release_seq: record.release_seq,
            current_version: record.release_version.clone(),
            current_seq: record.release_seq,
            current_schema_min: 1,
            current_schema_max: journal::SCHEMA_VERSION,
            current_protocol_major: crate::domain::PROTOCOL_VERSION,
            previous_version: record.previous_release.clone(),
            previous_seq: 0,
            previous_schema_min: 1,
            previous_schema_max: journal::SCHEMA_VERSION,
            previous_protocol_major: crate::domain::PROTOCOL_VERSION,
            previous_archive_sha256: None,
            trust_rotation_seq: 0,
            snapshot_id: None,
            journal_fingerprint: None,
            last_service_state: "unknown".to_owned(),
            last_outcome: INSTALLED.to_owned(),
        }
    }

    /// The release this one replaced, for example by a rollback. Going back to it
    /// replays nothing.
    fn was_previous(&self, manifest: &release::Manifest) -> bool {
        self.previous_version.as_deref() == Some(manifest.version.as_str())
            && self.previous_seq == manifest.release_seq
    }

    /// The installer replaces the program without touching this record. Take over
    /// what it did, once `current` shows that it finished.
    fn follow_installer(mut self, root: &Path, record: &InstallRecord) -> Self {
        self.last_release_seq = self.last_release_seq.max(record.release_seq);
        let installed = Path::new("releases").join(&record.release_version);
        if self.current_version == record.release_version
            || !fs::read_link(root.join("current")).is_ok_and(|link| link.ends_with(&installed))
        {
            return self;
        }
        let mut next = Self::from_record(record);
        if next.previous_version.as_deref() == Some(self.current_version.as_str()) {
            next.previous_seq = self.current_seq;
            next.previous_schema_min = self.current_schema_min;
            next.previous_schema_max = self.current_schema_max;
            next.previous_protocol_major = self.current_protocol_major;
        }
        next.last_release_seq = self.last_release_seq;
        next.trust_rotation_seq = self.trust_rotation_seq;
        next.last_service_state = self.last_service_state;
        next
    }

    fn to_json(&self) -> Value {
        json!({
            "format_version": UPDATE_FORMAT_VERSION,
            "last_release_seq": self.last_release_seq,
            "current_version": self.current_version,
            "current_release_seq": self.current_seq,
            "current_schema_min": self.current_schema_min,
            "current_schema_max": self.current_schema_max,
            "current_protocol_major": self.current_protocol_major,
            "previous_version": self.previous_version,
            "previous_release_seq": self.previous_seq,
            "previous_schema_min": self.previous_schema_min,
            "previous_schema_max": self.previous_schema_max,
            "previous_protocol_major": self.previous_protocol_major,
            "previous_archive_sha256": self.previous_archive_sha256,
            "trust_rotation_seq": self.trust_rotation_seq,
            "snapshot_id": self.snapshot_id,
            "journal_fingerprint": self.journal_fingerprint,
            "last_service_state": self.last_service_state,
            "last_outcome": self.last_outcome,
        })
    }

    fn from_json(value: &Value, record: &InstallRecord) -> Result<Self, ErrorBody> {
        let mut state = Self::from_record(record);
        let object = value.as_object().ok_or_else(invalid_record)?;
        if object.get("format_version").and_then(Value::as_u64) != Some(UPDATE_FORMAT_VERSION) {
            return Err(invalid_record());
        }
        let u64_field = |key: &str| {
            object
                .get(key)
                .and_then(Value::as_u64)
                .ok_or_else(invalid_record)
        };
        let i64_field = |key: &str| {
            object
                .get(key)
                .and_then(Value::as_i64)
                .ok_or_else(invalid_record)
        };
        let string_field = |key: &str| {
            object
                .get(key)
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        };
        state.last_release_seq = u64_field("last_release_seq")?;
        state.current_version = string_field("current_version").ok_or_else(invalid_record)?;
        state.current_seq = u64_field("current_release_seq")?;
        state.current_schema_min = i64_field("current_schema_min")?;
        state.current_schema_max = i64_field("current_schema_max")?;
        state.current_protocol_major = u64_field("current_protocol_major")?;
        state.previous_version = string_field("previous_version");
        state.previous_seq = u64_field("previous_release_seq")?;
        state.previous_schema_min = i64_field("previous_schema_min")?;
        state.previous_schema_max = i64_field("previous_schema_max")?;
        state.previous_protocol_major = u64_field("previous_protocol_major")?;
        state.previous_archive_sha256 = string_field("previous_archive_sha256");
        state.trust_rotation_seq = u64_field("trust_rotation_seq")?;
        state.snapshot_id = string_field("snapshot_id");
        state.journal_fingerprint = string_field("journal_fingerprint");
        state.last_service_state = string_field("last_service_state").ok_or_else(invalid_record)?;
        state.last_outcome = string_field("last_outcome").ok_or_else(invalid_record)?;
        Ok(state)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ChannelSwitch {
    channel_id: String,
    desired: String,
    observed: String,
    generation: i64,
}

#[derive(Debug, Clone)]
struct PendingUpdate {
    phase: String,
    from_version: String,
    to_version: String,
    target: String,
    archive_sha256: String,
    archive_size: u64,
    local_schema_min: i64,
    local_schema_max: i64,
    protocol_major: u64,
    snapshot_id: Option<String>,
    /// The journals and the protocol that the release before can read, written
    /// down by itself: oldest journal, newest journal, protocol. Whoever goes on
    /// with this update may be the new release, which cannot know it.
    from_limits: Option<(i64, i64, u64)>,
    prior_service_state: String,
    prior_channel_states: Vec<ChannelSwitch>,
    staging: Option<String>,
    /// The rotation sequence actually written to the pinned trust store by this
    /// update. It is persisted so a resumed update can commit the applied value
    /// instead of the pre-update state (S11-R12).
    trust_rotation_seq: Option<u64>,
    /// The journal as the new release found or made it. Later messages show in
    /// comparison: from then on the copy from before is too old to go back to.
    new_journal: Option<String>,
    started_at: String,
    updated_at: String,
}

impl PendingUpdate {
    fn to_json(&self) -> Value {
        let channels: Vec<Value> = self
            .prior_channel_states
            .iter()
            .map(|channel| {
                json!({
                    "channel_id": channel.channel_id,
                    "desired": channel.desired,
                    "observed": channel.observed,
                    "generation": channel.generation,
                })
            })
            .collect();
        json!({
            "format_version": UPDATE_FORMAT_VERSION,
            "phase": self.phase,
            "from_version": self.from_version,
            "to_version": self.to_version,
            "target": self.target,
            "archive_sha256": self.archive_sha256,
            "archive_size": self.archive_size,
            "local_schema_min": self.local_schema_min,
            "local_schema_max": self.local_schema_max,
            "protocol_major": self.protocol_major,
            "snapshot_id": self.snapshot_id,
            "from_schema_min": self.from_limits.map(|limits| limits.0),
            "from_schema_max": self.from_limits.map(|limits| limits.1),
            "from_protocol_major": self.from_limits.map(|limits| limits.2),
            "prior_service_state": self.prior_service_state,
            "prior_channel_states": channels,
            "staging": self.staging,
            "trust_rotation_seq": self.trust_rotation_seq,
            "new_journal": self.new_journal,
            "started_at": self.started_at,
            "updated_at": self.updated_at,
        })
    }

    fn from_json(value: &Value) -> Result<Self, ErrorBody> {
        let object = value.as_object().ok_or_else(invalid_record)?;
        if object.get("format_version").and_then(Value::as_u64) != Some(UPDATE_FORMAT_VERSION) {
            return Err(invalid_record());
        }
        let string = |key: &str| {
            object
                .get(key)
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .ok_or_else(invalid_record)
        };
        let number = |key: &str| {
            object
                .get(key)
                .and_then(Value::as_u64)
                .ok_or_else(invalid_record)
        };
        let phase = string("phase")?;
        if !matches!(
            phase.as_str(),
            PHASE_REQUESTED
                | PHASE_LOCKED
                | PHASE_STAGED
                | PHASE_VERIFIED
                | PHASE_SNAPSHOT_TAKEN
                | PHASE_REPLACED
                | PHASE_SERVICE_STARTED
                | PHASE_HEALTH_CHECKED
                | PHASE_COMMITTED
                | PHASE_ROLLED_BACK
                | PHASE_ROLLBACK_ABORTING
                | PHASE_FAILED
        ) {
            return Err(invalid_record());
        }
        let mut channels = Vec::new();
        for entry in object
            .get("prior_channel_states")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default()
        {
            let entry = entry.as_object().ok_or_else(invalid_record)?;
            channels.push(ChannelSwitch {
                channel_id: entry
                    .get("channel_id")
                    .and_then(Value::as_str)
                    .ok_or_else(invalid_record)?
                    .to_owned(),
                desired: entry
                    .get("desired")
                    .and_then(Value::as_str)
                    .ok_or_else(invalid_record)?
                    .to_owned(),
                observed: entry
                    .get("observed")
                    .and_then(Value::as_str)
                    .ok_or_else(invalid_record)?
                    .to_owned(),
                generation: entry
                    .get("generation")
                    .and_then(Value::as_i64)
                    .ok_or_else(invalid_record)?,
            });
        }
        Ok(Self {
            phase,
            from_version: string("from_version")?,
            to_version: string("to_version")?,
            target: string("target")?,
            archive_sha256: string("archive_sha256")?,
            archive_size: number("archive_size")?,
            local_schema_min: object
                .get("local_schema_min")
                .and_then(Value::as_i64)
                .ok_or_else(invalid_record)?,
            local_schema_max: object
                .get("local_schema_max")
                .and_then(Value::as_i64)
                .ok_or_else(invalid_record)?,
            protocol_major: number("protocol_major")?,
            snapshot_id: object
                .get("snapshot_id")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_owned),
            from_limits: (|| {
                Some((
                    object.get("from_schema_min")?.as_i64()?,
                    object.get("from_schema_max")?.as_i64()?,
                    object.get("from_protocol_major")?.as_u64()?,
                ))
            })(),
            prior_service_state: string("prior_service_state")?,
            prior_channel_states: channels,
            staging: object
                .get("staging")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_owned),
            trust_rotation_seq: object.get("trust_rotation_seq").and_then(Value::as_u64),
            new_journal: object
                .get("new_journal")
                .and_then(Value::as_str)
                .map(str::to_owned),
            started_at: string("started_at")?,
            updated_at: string("updated_at")?,
        })
    }
}

fn update_unmanaged() -> ErrorBody {
    ErrorBody::new(
        "invalid_request",
        false,
        "This executable is not a managed install; run packaging/install.sh first.",
    )
}

fn download_failed() -> ErrorBody {
    ErrorBody::new(
        "download_failed",
        true,
        "The release metadata or archive could not be fetched.",
    )
}

fn staging_failed() -> ErrorBody {
    ErrorBody::new(
        "write_failed",
        false,
        "The update could not be staged on the destination filesystem.",
    )
}

/// Only `https://` and `file://` base URLs are accepted; plain `http://` is
/// never fetched (S11-R7).
pub fn valid_base_url(value: &str) -> bool {
    (value.starts_with("https://") && value.len() > "https://".len())
        || (value.starts_with("file://") && value.len() > "file://".len())
}

fn base_url(record: &InstallRecord) -> Result<String, ErrorBody> {
    let url = record
        .base_url
        .clone()
        .unwrap_or_else(|| DEFAULT_BASE_URL.to_owned());
    if !valid_base_url(&url) {
        return Err(invalid_record());
    }
    Ok(url)
}

fn fetch_bytes(base: &str, relative: &str, max: usize) -> Result<Vec<u8>, ErrorBody> {
    if let Some(path) = base.strip_prefix("file://") {
        let path = Path::new(path).join(relative);
        let metadata = fs::metadata(&path).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                ErrorBody::new("not_found", false, "The requested release file is missing.")
            } else {
                download_failed()
            }
        })?;
        if metadata.len() > max as u64 {
            return Err(ErrorBody::release_unverified());
        }
        return fs::read(&path).map_err(|_| download_failed());
    }
    let url = format!("{}/{}", base.trim_end_matches('/'), relative);
    let response = ureq::get(&url)
        .timeout(Duration::from_secs(15))
        .call()
        .map_err(|error| match error {
            ureq::Error::Status(404, _) => {
                ErrorBody::new("not_found", false, "The requested release file is missing.")
            }
            _ => download_failed(),
        })?;
    let mut reader = response.into_reader().take(max as u64 + 1);
    let mut bytes = Vec::new();
    reader
        .read_to_end(&mut bytes)
        .map_err(|_| download_failed())?;
    if bytes.len() > max {
        return Err(ErrorBody::release_unverified());
    }
    Ok(bytes)
}

fn release_dir(version: Option<&str>) -> Result<String, ErrorBody> {
    let target = env!("POSTQUAY_TARGET");
    match version {
        Some(version) => {
            if !release::version_word(version) {
                return Err(ErrorBody::invalid_request());
            }
            Ok(format!("{target}/releases/{version}"))
        }
        None => Ok(format!("{target}/stable")),
    }
}

fn fetch_metadata(
    base: &str,
    version: Option<&str>,
) -> Result<(Vec<u8>, Vec<u8>, String), ErrorBody> {
    let dir = release_dir(version)?;
    let manifest = match fetch_bytes(base, &format!("{dir}/manifest.json"), MAX_MANIFEST_BYTES) {
        Ok(bytes) => bytes,
        Err(error) if version.is_some() && error.code == "not_found" => {
            return Err(ErrorBody::version_unavailable());
        }
        Err(error) => return Err(error),
    };
    let signature = fetch_bytes(
        base,
        &format!("{dir}/manifest.json.sig"),
        MAX_SIGNATURE_BYTES,
    )?;
    Ok((manifest, signature, dir))
}

fn parse_manifest_bytes(bytes: &[u8]) -> Result<release::Manifest, ErrorBody> {
    release::parse_manifest(bytes)
}

/// A mirror may hold another signed release under the name of this one.
fn is_asked_for(options: &UpdateOptions, manifest: &release::Manifest) -> Result<(), ErrorBody> {
    match &options.version {
        Some(version) if *version != manifest.version => Err(ErrorBody::version_unavailable()),
        _ => Ok(()),
    }
}

/// Fetch the optional signed rotation. There is one for every version, beside
/// the stable release. A missing one is `None`; one without its signature is a
/// download failure.
fn fetch_rotation(base: &str) -> Result<RotationFiles, ErrorBody> {
    let dir = release_dir(None)?;
    let rotation = match fetch_bytes(base, &format!("{dir}/rotation.json"), MAX_ROTATION_BYTES) {
        Ok(bytes) => bytes,
        Err(error) if error.code == "not_found" => return Ok(None),
        Err(error) => return Err(error),
    };
    let signature = fetch_bytes(
        base,
        &format!("{dir}/rotation.json.sig"),
        MAX_SIGNATURE_BYTES,
    )?;
    Ok(Some((rotation, signature)))
}

/// `self update --check`: verify the signed metadata and report it. It takes no
/// lock and writes nothing; the archive is never downloaded.
pub fn update_check(options: &UpdateOptions) -> Result<CheckReport, ErrorBody> {
    let root = managed_install_root().ok_or_else(update_unmanaged)?;
    let record = read_install_record(&root)?;
    let base = base_url(&record)?;
    let (manifest_bytes, signature_bytes, _) = fetch_metadata(&base, options.version.as_deref())?;
    let manifest = parse_manifest_bytes(&manifest_bytes)?;
    is_asked_for(options, &manifest)?;
    let trust = root.join("trust/keys.json");
    let rotation = fetch_rotation(&base)?;
    release::verify_metadata_bytes_with_rotation(
        &manifest_bytes,
        &signature_bytes,
        &trust,
        Some(&root),
        true,
        rotation
            .as_ref()
            .map(|(rotation, signature)| (rotation.as_slice(), signature.as_slice())),
    )?;
    let state = read_update_state(&root, &record)?;
    let current =
        record.release_version == manifest.version && record.release_seq == manifest.release_seq;
    Ok(CheckReport {
        current_version: env!("CARGO_PKG_VERSION").to_owned(),
        current_release: record.release_version.clone(),
        current_seq: record.release_seq,
        available_version: manifest.version.clone(),
        available_seq: manifest.release_seq,
        target: manifest.target.clone(),
        compatible: true,
        current,
        downgrade: manifest.release_seq < state.last_release_seq,
        replay: manifest.release_seq <= state.last_release_seq
            && !current
            && !state.was_previous(&manifest),
        expires_at: manifest.expires_at.clone(),
        notes: manifest.notes.clone(),
    })
}

/// Settle any non-terminal `updates/pending.json` restart journal under
/// `updates/update.lock` before checking remote metadata or asking for
/// confirmation (S11-R12, C56-OPS-001). Never touches remote mirrors and is
/// never called by read-only `self update --check`.
pub fn recover_pending() -> Result<Option<String>, ErrorBody> {
    let root = managed_install_root().ok_or_else(update_unmanaged)?;
    let record = read_install_record(&root)?;
    if record.managed_by.as_deref() == Some("package") {
        return Err(ErrorBody::package_managed().with_details(json!({
            "upgrade": "use the package manager's upgrade command",
        })));
    }
    let state_dir = service::state_dir().map_err(|_| invalid_record())?;
    let lock = acquire_update_lock(&root)?;
    let recovered = recover_pending_locked(&root, &state_dir, true)?;
    drop(lock);
    Ok(recovered)
}

/// `self update`: install the stable (or pinned) release. The caller has already
/// obtained the operator's confirmation. Returns a no-op report when current.
pub fn update(options: &UpdateOptions) -> Result<UpdateReport, ErrorBody> {
    let root = managed_install_root().ok_or_else(update_unmanaged)?;
    let record = read_install_record(&root)?;
    if record.managed_by.as_deref() == Some("package") {
        return Err(ErrorBody::package_managed().with_details(json!({
            "upgrade": "use the package manager's upgrade command",
        })));
    }
    let state_dir = service::state_dir().map_err(|_| invalid_record())?;
    let base = base_url(&record)?;
    let lock = acquire_update_lock(&root)?;
    let recovered = recover_pending_locked(&root, &state_dir, true)?;

    // Recovery may have committed the interrupted release, so the record and
    // state must be read again before the replay and current checks (S11-R12).
    let record = read_install_record(&root)?;
    let (manifest_bytes, signature_bytes, dir) = fetch_metadata(&base, options.version.as_deref())?;
    let manifest = parse_manifest_bytes(&manifest_bytes)?;
    let state = read_update_state(&root, &record)?;

    if manifest.release_seq < state.last_release_seq && !options.allow_downgrade {
        return Err(ErrorBody::downgrade_refused());
    }
    if manifest.release_seq == state.last_release_seq
        && record.release_version != manifest.version
        && !state.was_previous(&manifest)
    {
        return Err(ErrorBody::release_replay());
    }
    is_asked_for(options, &manifest)?;
    let trust = root.join("trust/keys.json");
    let rotation = fetch_rotation(&base)?;
    release::verify_metadata_bytes_with_rotation(
        &manifest_bytes,
        &signature_bytes,
        &trust,
        Some(&root),
        options.allow_downgrade,
        rotation
            .as_ref()
            .map(|(rotation, signature)| (rotation.as_slice(), signature.as_slice())),
    )?;
    // Only a signed, unexpired release may say that nothing newer exists.
    if record.release_version == manifest.version && record.release_seq == manifest.release_seq {
        let (queued, held) = journal_counts(&state_dir)?;
        return Ok(UpdateReport {
            outcome: "current".to_owned(),
            from_version: record.release_version.clone(),
            to_version: manifest.version.clone(),
            release_seq: manifest.release_seq,
            current_version: env!("CARGO_PKG_VERSION").to_owned(),
            snapshot_id: None,
            service_state: "unchanged".to_owned(),
            paused: false,
            queued,
            held,
            recovered,
        });
    }
    check_free_space(&root, &state_dir, manifest.size_bytes)?;

    let staging_name = format!("{STAGING_PREFIX}{}", Uuid::new_v4());
    let staging = root.join(UPDATE_DIR).join(&staging_name);
    let now = crate::server::events::rfc3339_utc(SystemTime::now());
    let mut pending = PendingUpdate {
        phase: PHASE_REQUESTED.to_owned(),
        from_version: record.release_version.clone(),
        to_version: manifest.version.clone(),
        target: manifest.target.clone(),
        archive_sha256: manifest.sha256.clone(),
        archive_size: manifest.size_bytes,
        local_schema_min: manifest.local_schema_min,
        local_schema_max: manifest.local_schema_max,
        protocol_major: manifest.protocol_major,
        snapshot_id: None,
        from_limits: Some((
            state.current_schema_min,
            state.current_schema_max,
            state.current_protocol_major,
        )),
        prior_service_state: "unknown".to_owned(),
        prior_channel_states: channel_switches(&state_dir)?,
        staging: Some(staging_name.clone()),
        trust_rotation_seq: None,
        new_journal: None,
        started_at: now.clone(),
        updated_at: now,
    };
    write_pending(&root, &pending)?;

    let result = run_update(
        &root,
        &state_dir,
        &record,
        &state,
        &manifest,
        &manifest_bytes,
        &signature_bytes,
        &dir,
        &base,
        &staging,
        &mut pending,
        true,
        false,
    );
    if result.is_err() {
        fail_pending(&root, &mut pending);
    }
    drop(lock);
    result.map(|mut report| {
        report.recovered = recovered;
        report
    })
}

/// The restart-journal recovery used by `self update` and `service start`.
/// Returns a content-free description of what was recovered, if anything.
pub fn recover_pending_before_start(state: &Path) -> Result<Option<String>, ErrorBody> {
    let Some(root) = managed_install_root() else {
        return Ok(None);
    };
    recover_pending_before_start_at(&root, state)
}

fn recover_pending_before_start_at(root: &Path, state: &Path) -> Result<Option<String>, ErrorBody> {
    let lock = match acquire_update_lock(root) {
        Ok(lock) => lock,
        // An active updater owns the restart journal and will commit or roll
        // back itself. The daemon it starts must not fight that lock.
        Err(error) if error.code == "update_in_progress" => return Ok(None),
        Err(error) => return Err(error),
    };
    // The update paused a running service while it worked. Only clear that
    // pause once recovery actually leaves pending.json in a terminal state so
    // a failed recovery never lets a subsequent update/rollback spawn an
    // unverified target binary unpaused (C42-OPS-001).
    let pause_is_ours = holds_a_pause(root)?;
    let recovered = recover_pending_locked(root, state, false);
    let unpause = if pause_is_ours && !holds_a_pause(root).unwrap_or(true) {
        crate::lifecycle::Lifecycle::load(state)
            .and_then(|mut lifecycle| lifecycle.set_paused(false))
            .map_err(|_| write_failed())
    } else {
        Ok(())
    };
    drop(lock);
    match (recovered, unpause) {
        (Ok(summary), Ok(())) => Ok(summary),
        (Ok(_), Err(error)) => Err(error),
        (Err(error), _) => Err(error),
    }
}

/// True while an unfinished update answers for the pause of a service that was
/// running.
fn holds_a_pause(root: &Path) -> Result<bool, ErrorBody> {
    Ok(read_pending(root)?.is_some_and(|pending| {
        pending.prior_service_state == "running"
            && !matches!(
                pending.phase.as_str(),
                PHASE_COMMITTED | PHASE_FAILED | PHASE_ROLLED_BACK
            )
    }))
}

fn recover_pending_locked(
    root: &Path,
    state_dir: &Path,
    spawn_service: bool,
) -> Result<Option<String>, ErrorBody> {
    // `service start` ends the pause itself, before it gets here.
    let paused = spawn_service && holds_a_pause(root)?;
    let recovered = recover_pending_steps(root, state_dir, spawn_service);
    // Once the update is over, nothing tells any more whose pause it was.
    if paused && !holds_a_pause(root).unwrap_or(true) {
        let _ = service::resume();
    }
    recovered
}

fn recover_pending_steps(
    root: &Path,
    state_dir: &Path,
    spawn_service: bool,
) -> Result<Option<String>, ErrorBody> {
    let Some(mut pending) = read_pending(root)? else {
        // No journal references a staging directory, so every staging tree is
        // stale (S11-R12).
        cleanup_staging(root)?;
        return Ok(None);
    };
    if let Some(reason) = cannot_resume(root, &pending) {
        end_pending(root, &mut pending);
        return Ok(Some(format!(
            "gave up an interrupted update to {}: {reason}",
            pending.to_version
        )));
    }
    match pending.phase.as_str() {
        PHASE_COMMITTED | PHASE_FAILED | PHASE_ROLLED_BACK => {
            cleanup_staging(root)?;
            Ok(Some(format!("previous update phase {}", pending.phase)))
        }
        PHASE_REQUESTED | PHASE_LOCKED => {
            if pending.prior_service_state != "unknown" {
                finish_rollback(root, state_dir, &pending, spawn_service)?;
            }
            // Nothing was staged yet; discard the journal and any staging left
            // behind before the first verified phase.
            let _ = fs::remove_file(root.join(UPDATE_PENDING));
            cleanup_staging(root)?;
            Ok(Some(
                "discarded an update interrupted before staging".to_owned(),
            ))
        }
        PHASE_ROLLBACK_ABORTING => {
            abort_rollback(root, state_dir, &pending, spawn_service)?;
            let _ = fs::remove_file(root.join(UPDATE_PENDING));
            cleanup_staging(root)?;
            Ok(Some(format!(
                "restored {} after a failed rollback to {}",
                pending.from_version, pending.to_version
            )))
        }
        PHASE_STAGED | PHASE_VERIFIED | PHASE_SNAPSHOT_TAKEN => {
            let record = read_install_record(root)?;
            let state = state_before(root, state_dir, &record, &pending)?;
            let staging_name = pending.staging.clone().ok_or_else(staging_failed)?;
            let staging = root.join(UPDATE_DIR).join(&staging_name);
            let manifest_path = staging.join("manifest.json");
            let signature_path = staging.join("manifest.json.sig");
            let manifest_bytes = fs::read(&manifest_path).map_err(|_| staging_failed())?;
            let signature_bytes = fs::read(&signature_path).map_err(|_| staging_failed())?;
            let manifest = parse_manifest_bytes(&manifest_bytes)?;
            let result = run_update(
                root,
                state_dir,
                &record,
                &state,
                &manifest,
                &manifest_bytes,
                &signature_bytes,
                "",
                "",
                &staging,
                &mut pending,
                spawn_service,
                true,
            );
            match result {
                Ok(report) => Ok(Some(format!(
                    "resumed an interrupted update to {}",
                    report.to_version
                ))),
                Err(error) => {
                    fail_pending(root, &mut pending);
                    Err(error)
                }
            }
        }
        PHASE_REPLACED | PHASE_SERVICE_STARTED | PHASE_HEALTH_CHECKED => {
            let record = read_install_record(root)?;
            let state = state_before(root, state_dir, &record, &pending)?;
            let staging_name = pending.staging.clone().ok_or_else(staging_failed)?;
            let staging = root.join(UPDATE_DIR).join(&staging_name);
            // The program in use was verified before it was put there. When its
            // files no longer are, because they expired or were damaged, nothing
            // is recorded from them. The next update does it again, and the
            // service starts meanwhile.
            let Ok(manifest) = verify_replaced_update(root, &staging) else {
                end_pending(root, &mut pending);
                return Ok(Some(format!(
                    "gave up recording an update to {}: its downloaded files can no longer be verified",
                    pending.to_version
                )));
            };
            let result = finish_replacement(
                root,
                state_dir,
                &record,
                &state,
                &manifest,
                &[],
                &[],
                &staging,
                &mut pending,
                spawn_service,
                true,
            );
            match result {
                Ok(report) => Ok(Some(format!(
                    "completed an interrupted update to {}",
                    report.to_version
                ))),
                Err(error) => {
                    fail_pending(root, &mut pending);
                    Err(error)
                }
            }
        }
        _ => Err(invalid_record()),
    }
}

/// A rollback was cut off. Its journal has the phase `requested`, which every
/// release drops without harm, and unlike an update it knows by then what the
/// service was doing. Verify the rollback target is healthy before blessing it;
/// if it fails health checks, restore `from_version` instead of launching an
/// unhealthy binary (C38-OPS-001).
fn finish_rollback(
    root: &Path,
    state_dir: &Path,
    pending: &PendingUpdate,
    spawn_service: bool,
) -> Result<(), ErrorBody> {
    let record = read_install_record(root)?;
    let state = read_update_state(root, &record)?;
    if let Some(active) = active_release(root)
        && active != state.current_version
        && active == pending.to_version
        && state.previous_version.as_ref() == Some(&active)
    {
        let prior = &pending.prior_service_state;
        let health = (|| -> Result<(), ErrorBody> {
            run_version(&root.join("current").join(BIN_NAME))?;
            check_schema_bounds(
                state_dir,
                state.previous_schema_min,
                state.previous_schema_max,
            )?;
            if spawn_service && (prior == "running" || prior == "paused") {
                if prior == "running" {
                    crate::lifecycle::Lifecycle::load(state_dir)
                        .and_then(|mut lifecycle| lifecycle.set_paused(true))
                        .map_err(|_| write_failed())?;
                }
                spawn_daemon(&root.join("current").join(BIN_NAME))?;
                wait_service_running()?;
            }
            doctor_check_bounds(
                &root.join("current").join(BIN_NAME),
                state.previous_schema_min,
                state.previous_schema_max,
            )?;
            Ok(())
        })();
        if health.is_err() {
            return abort_rollback(root, state_dir, pending, spawn_service);
        }
        record_rollback(
            root,
            state_dir,
            &record,
            &state,
            &active,
            &pending.prior_service_state,
        )?;
        if spawn_service && prior == "running" {
            let _ = service::resume();
        }
        return Ok(());
    }
    if let Some(active) = active_release(root)
        && active != state.current_version
        && active == pending.from_version
        && state.previous_version.as_ref() == Some(&active)
    {
        return abort_rollback(root, state_dir, pending, spawn_service);
    }
    if active_release(root).as_ref() == Some(&state.current_version)
        && record.release_version != state.current_version
    {
        // It was cut off between the two records.
        record_release(root, &state)?;
    }
    let prior = &pending.prior_service_state;
    let _ = restart_prior_service(prior, prior == "paused", spawn_service);
    Ok(())
}

/// Complete an aborted rollback by restoring `pending.from_version` and
/// reconciling `updates/state.json` and `install.json` before restarting the
/// prior service (C38-OPS-001).
fn abort_rollback(
    root: &Path,
    state_dir: &Path,
    pending: &PendingUpdate,
    spawn_service: bool,
) -> Result<(), ErrorBody> {
    let record = read_install_record(root)?;
    let state = read_update_state(root, &record)?;
    if active_release(root).as_deref() == Some(pending.to_version.as_str()) {
        // When `spawn_service` is false, `service::run_foreground` already
        // exclusively holds `service.lock`; calling `stop_service_and_hold`
        // would self-deadlock for STOP_TIMEOUT (C39-OPS-001).
        let held = if spawn_service {
            stop_service_and_hold(state_dir).map_err(|_| still_running(&pending.to_version))?
        } else {
            None
        };
        let restored = restore_current(root, &pending.from_version);
        drop(held);
        restored?;
    }
    if state.current_version != pending.from_version {
        if state.previous_version.as_deref() == Some(pending.from_version.as_str()) {
            let mut restored = state.clone();
            restored.current_version = pending.from_version.clone();
            restored.current_seq = state.previous_seq;
            restored.current_schema_min = state.previous_schema_min;
            restored.current_schema_max = state.previous_schema_max;
            restored.current_protocol_major = state.previous_protocol_major;
            restored.previous_version = Some(state.current_version.clone());
            restored.previous_seq = state.current_seq;
            restored.previous_schema_min = state.current_schema_min;
            restored.previous_schema_max = state.current_schema_max;
            restored.previous_protocol_major = state.current_protocol_major;
            restored.previous_archive_sha256 = owned_digest(
                &record,
                &format!("releases/{}/{BIN_NAME}", state.current_version),
            );
            restored.last_service_state = pending.prior_service_state.clone();
            restored.last_outcome = "rollback_failed".to_owned();
            record_release(root, &restored)?;
        }
    } else if record.release_version != state.current_version {
        record_release(root, &state)?;
    }
    let prior = &pending.prior_service_state;
    let _ = restart_prior_service(prior, prior == "paused", spawn_service);
    Ok(())
}

/// Whether both `install.json` and `updates/state.json` record `version` as the
/// active release.
fn records_match_version(root: &Path, version: &str) -> bool {
    read_install_record(root)
        .and_then(|record| {
            let state = read_update_state(root, &record)?;
            Ok(record.release_version == version && state.current_version == version)
        })
        .unwrap_or(false)
}

/// Write down that the previous release is the current one, and the other way
/// around.
fn record_rollback(
    root: &Path,
    state_dir: &Path,
    record: &InstallRecord,
    state: &UpdateState,
    previous: &str,
    prior_state: &str,
) -> Result<UpdateState, ErrorBody> {
    let mut next = state.clone();
    next.previous_version = Some(state.current_version.clone());
    next.previous_seq = state.current_seq;
    next.previous_schema_min = state.current_schema_min;
    next.previous_schema_max = state.current_schema_max;
    next.previous_protocol_major = state.current_protocol_major;
    next.previous_archive_sha256 = owned_digest(
        record,
        &format!("releases/{}/{BIN_NAME}", state.current_version),
    );
    next.current_version = previous.to_owned();
    next.current_seq = state.previous_seq;
    next.current_schema_min = state.previous_schema_min;
    next.current_schema_max = state.previous_schema_max;
    next.current_protocol_major = state.previous_protocol_major;
    // Rollback never lowers the replay floor.
    next.last_release_seq = state.last_release_seq;
    next.journal_fingerprint = journal_fingerprint(state_dir)
        .ok()
        .filter(|value| !value.is_empty());
    next.last_service_state = prior_state.to_owned();
    next.last_outcome = "rolled_back".to_owned();
    record_release(root, &next)?;
    Ok(next)
}

/// Write the release in use to both records.
fn record_release(root: &Path, state: &UpdateState) -> Result<(), ErrorBody> {
    write_update_state(root, state)?;
    update_install_record(
        root,
        state.previous_version.as_deref().unwrap_or_default(),
        &state.current_version,
        state.current_seq,
        &run_version_output(&root.join("current").join(BIN_NAME))
            .unwrap_or_else(|_| env!("CARGO_PKG_VERSION").to_owned()),
        &format!("releases/{}/{BIN_NAME}", state.current_version),
        None,
    )
}

/// Why an interrupted update must not go on, if there is a reason. The release
/// in use stays then, and the service starts with it.
fn cannot_resume(root: &Path, pending: &PendingUpdate) -> Option<&'static str> {
    if pending.phase == PHASE_ROLLBACK_ABORTING
        || (pending.phase == PHASE_REQUESTED && pending.prior_service_state != "unknown")
    {
        let active = active_release(root)?;
        if active != pending.from_version && active != pending.to_version {
            return Some("another release is in use now");
        }
        if pending.phase == PHASE_ROLLBACK_ABORTING
            && !root
                .join("releases")
                .join(&pending.from_version)
                .join(BIN_NAME)
                .is_file()
        {
            return Some("another release is in use now");
        }
        return None;
    }
    let replaced = match pending.phase.as_str() {
        PHASE_STAGED | PHASE_VERIFIED | PHASE_SNAPSHOT_TAKEN => false,
        PHASE_REPLACED | PHASE_SERVICE_STARTED | PHASE_HEALTH_CHECKED => true,
        _ => return None,
    };
    let active = active_release(root)?;
    // The installer may have put another release in place meanwhile, and a
    // failed update may have gone back already without being able to say so.
    if active != pending.to_version && (replaced || active != pending.from_version) {
        return Some("another release is in use now");
    }
    let staged = pending.staging.as_ref().is_some_and(|name| {
        let staging = root.join(UPDATE_DIR).join(name);
        staging.join("manifest.json").is_file() && staging.join("manifest.json.sig").is_file()
    });
    (!staged).then_some("its downloaded files are gone")
}

/// Every recovery path that cannot finish marks the journal terminal and
/// removes the referenced staging tree, so a later command never fails on a
/// stale journal (S11-R12).
///
/// Once the new release is in use, only its health check may turn it down, and
/// that sets the phase itself. Anything else that went wrong, such as a full
/// disk, leaves the update to be finished later, with all it needs for that.
fn fail_pending(root: &Path, pending: &mut PendingUpdate) {
    if matches!(
        pending.phase.as_str(),
        PHASE_REPLACED | PHASE_SERVICE_STARTED | PHASE_HEALTH_CHECKED | PHASE_COMMITTED
    ) || active_release(root).as_deref() == Some(pending.to_version.as_str())
    {
        return;
    }
    end_pending(root, pending);
}

/// Write down that the update failed. Its files go only after that: a journal
/// that still asks for them could not be finished without them.
fn end_pending(root: &Path, pending: &mut PendingUpdate) {
    pending.phase = PHASE_FAILED.to_owned();
    pending.updated_at = crate::server::events::rfc3339_utc(SystemTime::now());
    if write_pending(root, pending).is_ok() {
        let _ = cleanup_staging(root);
    }
}

/// The release that `current` points to.
fn active_release(root: &Path) -> Option<String> {
    let target = fs::read_link(root.join("current")).ok()?;
    Some(target.file_name()?.to_str()?.to_owned())
}

/// Verify the staged files of a program that is already in use once more.
fn verify_replaced_update(root: &Path, staging: &Path) -> Result<release::Manifest, ErrorBody> {
    let manifest_path = staging.join("manifest.json");
    let manifest_bytes = fs::read(&manifest_path).map_err(|_| staging_failed())?;
    let manifest = parse_manifest_bytes(&manifest_bytes)?;
    let signature_path = staging.join("manifest.json.sig");
    let archive_name = format!("postquay-{}-{}.tar.gz", manifest.version, manifest.target);
    let archive_path = staging.join(&archive_name);
    let rotation = rotation_from_staging(staging)?;
    let mut verify = release::VerifyOptions {
        manifest: manifest_path,
        signature: signature_path,
        archive: archive_path,
        trust_store: Some(root.join("trust/keys.json")),
        install_root: Some(root.to_path_buf()),
        allow_downgrade: true,
        ..release::VerifyOptions::default()
    };
    if rotation.is_some() {
        verify.rotation = Some(staging.join("rotation.json"));
        verify.rotation_signature = Some(staging.join("rotation.json.sig"));
    }
    release::verify_release(&verify)?;
    Ok(manifest)
}

#[allow(clippy::too_many_arguments)]
fn run_update(
    root: &Path,
    state_dir: &Path,
    record: &InstallRecord,
    state: &UpdateState,
    manifest: &release::Manifest,
    manifest_bytes: &[u8],
    signature_bytes: &[u8],
    remote_dir: &str,
    base: &str,
    staging: &Path,
    pending: &mut PendingUpdate,
    spawn_service: bool,
    resume: bool,
) -> Result<UpdateReport, ErrorBody> {
    prepare_directory(&root.join(UPDATE_DIR))?;
    if resume {
        match fs::symlink_metadata(staging) {
            Ok(metadata) if !metadata.file_type().is_symlink() && metadata.is_dir() => {}
            _ => return Err(staging_failed()),
        }
    } else {
        if let Ok(metadata) = fs::symlink_metadata(staging)
            && (metadata.file_type().is_symlink() || !metadata.is_dir())
        {
            return Err(staging_failed());
        }
        fs::create_dir_all(staging).map_err(|_| staging_failed())?;
        set_mode(staging, 0o700)?;
        write_atomic(&staging.join("manifest.json"), manifest_bytes, 0o600)?;
        write_atomic(&staging.join("manifest.json.sig"), signature_bytes, 0o600)?;
    }

    // Optional signed key rotation. It is applied to the
    // pinned store only after the release metadata verifies. A resume reads the
    // already-fetched files and never downloads again (S11-R12).
    let rotation_path = staging.join("rotation.json");
    let rotation_signature_path = staging.join("rotation.json.sig");
    let rotation = if resume {
        rotation_from_staging(staging)?
    } else {
        let fetched = fetch_rotation(base)?;
        if let Some((bytes, signature)) = &fetched {
            write_atomic(&rotation_path, bytes, 0o600)?;
            write_atomic(&rotation_signature_path, signature, 0o600)?;
        }
        fetched
    };

    let archive_name = format!("postquay-{}-{}.tar.gz", manifest.version, manifest.target);
    let archive_path = staging.join(&archive_name);
    if !resume {
        let archive_bytes = fetch_archive(
            base,
            &format!("{remote_dir}/{archive_name}"),
            &archive_path,
            manifest,
        )?;
        if archive_bytes != manifest.size_bytes {
            return Err(ErrorBody::release_unverified());
        }
    }

    // Re-verify the staged bytes from disk in both paths: signature, size and
    // SHA-256 are checked again before anything is extracted or activated.
    let mut verify = release::VerifyOptions {
        manifest: staging.join("manifest.json"),
        signature: staging.join("manifest.json.sig"),
        archive: archive_path.clone(),
        trust_store: Some(root.join("trust/keys.json")),
        install_root: Some(root.to_path_buf()),
        allow_downgrade: true,
        ..release::VerifyOptions::default()
    };
    if rotation.is_some() {
        verify.rotation = Some(rotation_path.clone());
        verify.rotation_signature = Some(rotation_signature_path.clone());
    }
    release::verify_release(&verify)?;

    let already_active = resumed_with_target_active(root, resume, &manifest.version);
    if !already_active {
        pending.phase = PHASE_STAGED.to_owned();
        pending.updated_at = crate::server::events::rfc3339_utc(SystemTime::now());
        write_pending(root, pending)?;
    }

    let extract_dir = staging.join("extract");
    prepare_directory(&extract_dir)?;
    let binary = extract_binary(&archive_path, &extract_dir, manifest)?;
    if !already_active {
        pending.phase = PHASE_VERIFIED.to_owned();
        pending.updated_at = crate::server::events::rfc3339_utc(SystemTime::now());
        write_pending(root, pending)?;
    }

    // Record the prior daemon and channel state, then stop the daemon so the
    // executable is not in use. A running daemon is paused first so the queue
    // is not released before the health check passes.
    let prior = if resume && pending.prior_service_state != "unknown" {
        // The interrupted run may have stopped the service already.
        pending.prior_service_state.clone()
    } else if spawn_service {
        prior_service_state(state_dir)
    } else {
        service_state()
    };
    pending.prior_service_state = prior.clone();
    pending.prior_channel_states = channel_switches(state_dir)?;
    pending.updated_at = crate::server::events::rfc3339_utc(SystemTime::now());
    write_pending(root, pending)?;

    let paused = prior == "paused";
    if spawn_service && prior == "running" {
        let _ = service::pause();
    }
    // A service that finishes the update while it starts holds the lock itself.
    let held = if spawn_service {
        match stop_service_and_hold(state_dir) {
            Ok(held) => held,
            Err(error) => {
                // The old program still runs, so nothing may change underneath it.
                if !already_active && prior == "running" {
                    let _ = service::resume();
                }
                return Err(error);
            }
        }
    } else {
        None
    };

    if spawn_service && prior == "running" {
        // Durably enforce `paused = true` while `held` (`service.lock`) is
        // owned so a failed `service::pause()` or concurrent `service resume`
        // cannot let an external supervisor or `service start` spawn the
        // unverified new binary unpaused between `drop(held)` and
        // `finish_replacement` (C44-OPS-001).
        if crate::lifecycle::Lifecycle::load(state_dir)
            .and_then(|mut lifecycle| lifecycle.set_paused(true))
            .is_err()
        {
            drop(held);
            if !already_active {
                let _ = restart_prior_service(&prior, paused, spawn_service);
            }
            return Err(write_failed());
        }
    }

    // The new program changes the journal when it knows a newer schema, and the
    // old one cannot read the result. Copy it now that nothing writes to it.
    let copied = (|| {
        if !already_active && may_migrate(state_dir, manifest)? {
            pending.snapshot_id = Some(copy_for_update()?.snapshot_id);
            pending.phase = PHASE_SNAPSHOT_TAKEN.to_owned();
            pending.updated_at = crate::server::events::rfc3339_utc(SystemTime::now());
            write_pending(root, pending)?;
        }
        Ok(())
    })();
    if let Err(error) = copied {
        drop(held);
        if !already_active {
            let _ = restart_prior_service(&prior, paused, spawn_service);
        }
        return Err(error);
    }

    if let Err(error) = activate_release(root, &manifest.version, &binary) {
        // Never clobber an unmanaged `<root>/current` on `install_conflict`,
        // and never drop `service.lock` to unpause/spawn unless `<root>/current`
        // is verified back on `pending.from_version` (C45-OPS-001).
        let safe_to_restart = if already_active || error.code == "install_conflict" {
            false
        } else if active_release(root).as_deref() == Some(pending.from_version.as_str()) {
            true
        } else {
            restore_current(root, &pending.from_version).is_ok()
                && active_release(root).as_deref() == Some(pending.from_version.as_str())
        };
        drop(held);
        if safe_to_restart {
            let _ = restart_prior_service(&prior, paused, spawn_service);
        }
        return Err(error);
    }
    let phase_before_replace = pending.phase.clone();
    pending.phase = PHASE_REPLACED.to_owned();
    pending.updated_at = crate::server::events::rfc3339_utc(SystemTime::now());
    let recorded = write_pending(root, pending);
    if let Err(error) = recorded {
        // Restore `current` while the service lock is still held so we never
        // unpause or spawn an unverified new binary.
        let restored =
            restore_after_record_failure(root, pending, &phase_before_replace, already_active);
        drop(held);
        if restored {
            let _ = restart_prior_service(&prior, paused, spawn_service);
        }
        return Err(error);
    }
    drop(held);

    finish_replacement(
        root,
        state_dir,
        record,
        state,
        manifest,
        manifest_bytes,
        signature_bytes,
        staging,
        pending,
        spawn_service,
        already_active,
    )
    .map(|mut report| {
        report.paused = prior == "paused";
        report.service_state = prior;
        report
    })
}

/// True when a resumed `run_update` enters with `current` already pointing at
/// the target release (for example after a crash between `activate_release` and
/// `write_pending(PHASE_REPLACED)`).
fn resumed_with_target_active(root: &Path, resume: bool, version: &str) -> bool {
    resume && active_release(root).as_deref() == Some(version)
}

/// After `write_pending(PHASE_REPLACED)` fails, restore `current` to
/// `from_version` while `held` is still owned. Returns `true` only when the
/// previous release is back in place and safe to restart.
fn restore_after_record_failure(
    root: &Path,
    pending: &mut PendingUpdate,
    phase_before_replace: &str,
    already_active: bool,
) -> bool {
    if !already_active && restore_current(root, &pending.from_version).is_ok() {
        pending.phase = phase_before_replace.to_owned();
        true
    } else {
        false
    }
}

/// Read a rotation that was already fetched into the staging directory. Both
/// files must exist together; a half-written rotation is a staging failure.
fn rotation_from_staging(staging: &Path) -> Result<RotationFiles, ErrorBody> {
    let rotation_path = staging.join("rotation.json");
    let signature_path = staging.join("rotation.json.sig");
    let rotation = match fs::symlink_metadata(&rotation_path) {
        Ok(metadata) if !metadata.file_type().is_symlink() && metadata.is_file() => {
            Some(fs::read(&rotation_path).map_err(|_| staging_failed())?)
        }
        Ok(_) => return Err(staging_failed()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(_) => return Err(staging_failed()),
    };
    let Some(rotation) = rotation else {
        return Ok(None);
    };
    let signature = fs::read(&signature_path).map_err(|_| staging_failed())?;
    Ok(Some((rotation, signature)))
}

/// After a failed check, return to the release and the journal before. While
/// the new service may still run nothing is touched: it would go on writing to a
/// journal that is no longer there. The update stays open then, and the next
/// start of the service or the next update finishes it. Then the new release may
/// have been at work for days (`resumed`). When it has written anything that the
/// previous one cannot read, it stays, and the answer is `false`.
fn put_previous_back(
    root: &Path,
    state_dir: &Path,
    readable_schema: i64,
    pending: &mut PendingUpdate,
    stopped: Result<Option<fs::File>, ErrorBody>,
    resumed: bool,
) -> Result<bool, ErrorBody> {
    let held = stopped.map_err(|_| still_running(&pending.to_version))?;
    // The previous program must be able to read the journal it gets back.
    let schema_now = journal_schema(state_dir).unwrap_or(journal::SCHEMA_VERSION);
    if schema_now > readable_schema && resumed {
        let journal = journal_fingerprint(state_dir).ok();
        if journal.is_none() || journal != pending.new_journal {
            return Ok(false);
        }
    }
    // The journal comes first. Until it is back, only the new release can read
    // what is there, and that one can also read the old journal. If this stops
    // here, the update stays open and the next start tries again.
    if schema_now > readable_schema
        && let Some(snapshot_id) = pending.snapshot_id.as_deref()
    {
        restore_snapshot(state_dir, snapshot_id)
            .map_err(|error| still_in_place(&pending.to_version, &error))?;
    }
    restore_current(root, &pending.from_version)
        .map_err(|error| still_in_place(&pending.to_version, &error))?;
    drop(held);
    Ok(true)
}

/// The newest journal that the release before `version` can read. An earlier
/// attempt may have got as far as recording `version` as the current one.
fn readable_before(state: &UpdateState, version: &str) -> i64 {
    if state.current_version == version {
        state.previous_schema_max
    } else {
        state.current_schema_max
    }
}

fn still_in_place(version: &str, error: &ErrorBody) -> ErrorBody {
    let mut error = error.clone();
    error.description = format!(
        "{} Release {version} did not pass its check, and going back did not work. Release {version} and your messages stay in place. Check that the disk is not full, then run `postquay self update` again.",
        error.description
    );
    error
}

fn still_running(version: &str) -> ErrorBody {
    ErrorBody::new(
        "service_still_running",
        true,
        format!(
            "The service of release {version} did not pass its check and did not stop in time. It may still run, so release {version} and its data stay in place. Look with `postquay service status`. Once it runs or has stopped, run `postquay self update` again."
        ),
    )
}

#[allow(clippy::too_many_arguments)]
fn finish_replacement(
    root: &Path,
    state_dir: &Path,
    record: &InstallRecord,
    state: &UpdateState,
    manifest: &release::Manifest,
    _manifest_bytes: &[u8],
    _signature_bytes: &[u8],
    staging: &Path,
    pending: &mut PendingUpdate,
    spawn_service: bool,
    resumed: bool,
) -> Result<UpdateReport, ErrorBody> {
    let binary = root.join("current").join(BIN_NAME);
    let prior = pending.prior_service_state.clone();

    let health = (|| -> Result<(), ErrorBody> {
        run_version(&binary)?;
        check_schema(state_dir, manifest)?;
        if spawn_service && (prior == "running" || prior == "paused") {
            if prior == "running" {
                crate::lifecycle::Lifecycle::load(state_dir)
                    .and_then(|mut lifecycle| lifecycle.set_paused(true))
                    .map_err(|_| write_failed())?;
            }
            spawn_daemon(&binary)?;
            pending.phase = PHASE_SERVICE_STARTED.to_owned();
            pending.updated_at = crate::server::events::rfc3339_utc(SystemTime::now());
            write_pending(root, pending)?;
            wait_service_running()?;
            // It is paused, so nothing has been sent or received yet.
            if !resumed {
                pending.new_journal = journal_fingerprint(state_dir).ok();
                write_pending(root, pending)?;
            }
        }
        doctor_check(&binary, manifest)?;
        Ok(())
    })();

    let mut kept = None;
    if let Err(error) = health {
        // In `service start` recovery no daemon is running, and the state lock
        // is already held by this process, so never send a stop request there.
        let stopped = if spawn_service {
            stop_service_and_hold(state_dir)
        } else {
            Ok(None)
        };
        let readable = readable_before(state, &manifest.version);
        let went_back = put_previous_back(root, state_dir, readable, pending, stopped, resumed);
        if went_back.is_ok() {
            let _ = restart_prior_service(&prior, prior == "paused", spawn_service);
        }
        let went_back = went_back?;
        let mut failed = error.clone();
        if went_back {
            failed.description = format!(
                "{} The previous release {} remains active. Recovery steps: run `postquay self update` again after fixing the release, or `postquay self rollback` if the previous release is still active.",
                error.description, pending.from_version
            );
            let _ = write_health(state_dir, manifest, "failed", Some(&error));
            // The install record does not know it, so an uninstall would leave it.
            let failed_release = format!("releases/{}/{}", manifest.version, BIN_NAME);
            if owned_digest(record, &failed_release).is_none()
                && active_release(root).as_ref() != Some(&manifest.version)
            {
                remove_unrecorded_release(&root.join("releases").join(&manifest.version));
            }
            end_pending(root, pending);
            let _ = remove_old_copies(state_dir, state.snapshot_id.as_deref());
            return Err(failed);
        }
        failed.description = format!(
            "{} Release {} did not pass its check, but it has written messages since the update that release {} cannot read. So it stays in use. Look with `postquay doctor`.",
            error.description, pending.to_version, pending.from_version
        );
        kept = Some(failed);
    }

    // A rollback compares with what is there now, so nothing that is accepted
    // from here on goes unnoticed.
    if !resumed && kept.is_none() && pending.new_journal.is_some() {
        pending.new_journal = journal_fingerprint(state_dir).ok();
    }
    // Messages flow again also when the rest cannot be written down.
    if spawn_service && prior == "running" {
        let _ = service::resume();
    }
    pending.phase = PHASE_HEALTH_CHECKED.to_owned();
    pending.updated_at = crate::server::events::rfc3339_utc(SystemTime::now());
    write_pending(root, pending)?;
    let health = if kept.is_none() { "ok" } else { "failed" };
    let _ = write_health(state_dir, manifest, health, kept.as_ref());

    // The new keys are kept only with the release that brought them. Written
    // earlier, a release that fails its checks would leave them behind without
    // an install record that knows them.
    pending.trust_rotation_seq = Some(apply_rotation(
        root,
        &rotation_from_staging(staging)?,
        state,
    )?);
    write_pending(root, pending)?;

    // What was written while the update was open counts as well. Never store
    // `Some("")` for an unknown or unreadable fingerprint (C42-OPS-002).
    let fingerprint = match &pending.new_journal {
        Some(before) if !resumed && !before.is_empty() => Some(before.clone()),
        Some(before) if resumed && pending.snapshot_id.is_some() && !before.is_empty() => {
            Some(before.clone())
        }
        None if resumed && pending.snapshot_id.is_some() => None,
        _ => journal_fingerprint(state_dir)
            .ok()
            .filter(|value| !value.is_empty()),
    };
    let compiled =
        run_version_output(&binary).unwrap_or_else(|_| env!("CARGO_PKG_VERSION").to_owned());
    let mut next = UpdateState {
        last_release_seq: state.last_release_seq.max(manifest.release_seq),
        current_version: manifest.version.clone(),
        current_seq: manifest.release_seq,
        current_schema_min: manifest.local_schema_min,
        current_schema_max: manifest.local_schema_max,
        current_protocol_major: manifest.protocol_major,
        previous_version: Some(record.release_version.clone()),
        previous_seq: record.release_seq,
        previous_schema_min: state.current_schema_min,
        previous_schema_max: state.current_schema_max,
        previous_protocol_major: state.current_protocol_major,
        previous_archive_sha256: owned_digest(
            record,
            &format!("releases/{}/{}", record.release_version, BIN_NAME),
        ),
        trust_rotation_seq: pending
            .trust_rotation_seq
            .unwrap_or(state.trust_rotation_seq),
        snapshot_id: pending.snapshot_id.clone(),
        journal_fingerprint: fingerprint,
        last_service_state: prior.clone(),
        last_outcome: "committed".to_owned(),
    };
    if next.previous_version.as_deref() == Some(manifest.version.as_str()) {
        next.previous_version = state.previous_version.clone();
        next.previous_seq = state.previous_seq;
    }
    if state.current_version == manifest.version {
        // An earlier attempt got this far: what was current before is not in
        // `current_*` any more.
        next.previous_schema_min = state.previous_schema_min;
        next.previous_schema_max = state.previous_schema_max;
        next.previous_protocol_major = state.previous_protocol_major;
        next.previous_archive_sha256 = state.previous_archive_sha256.clone();
    }
    write_update_state(root, &next)?;
    let previous = next
        .previous_version
        .as_deref()
        .unwrap_or(&pending.from_version);
    update_install_record(
        root,
        previous,
        &manifest.version,
        manifest.release_seq,
        &compiled,
        &format!("releases/{}/{}", manifest.version, BIN_NAME),
        Some(&manifest.expires_at),
    )?;
    pending.phase = PHASE_COMMITTED.to_owned();
    pending.updated_at = crate::server::events::rfc3339_utc(SystemTime::now());
    write_pending(root, pending)?;
    let _ = cleanup_staging(root);
    let _ = fs::remove_dir(staging);
    let _ = remove_old_copies(state_dir, pending.snapshot_id.as_deref());
    let _ = remove_old_releases(root, &next);
    if let Some(failed) = kept {
        return Err(failed);
    }
    let (queued, held) = journal_counts(state_dir)?;
    Ok(UpdateReport {
        outcome: "updated".to_owned(),
        from_version: previous.to_owned(),
        to_version: manifest.version.clone(),
        release_seq: manifest.release_seq,
        current_version: compiled,
        snapshot_id: pending.snapshot_id.clone(),
        service_state: prior,
        paused: false,
        queued,
        held,
        recovered: None,
    })
}

/// The rollback impact preview. It performs the same availability and
/// fingerprint checks as `rollback`. Like `rollback` it first finishes an
/// interrupted update, so that both speak of the same two releases.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RollbackPreview {
    pub current_version: String,
    pub previous_version: String,
    pub schema_version: i64,
    pub queued: i64,
    pub held: i64,
    pub newer_writes: bool,
    /// An earlier rollback was cut off, and this finished it. Another one would
    /// go forward again.
    pub finished: bool,
}

impl RollbackPreview {
    pub fn to_json(&self) -> Value {
        json!({
            "command": "rollback_preview",
            "current_version": self.current_version,
            "previous_version": self.previous_version,
            "schema_version": self.schema_version,
            "queued": self.queued,
            "held": self.held,
            "newer_writes": self.newer_writes,
            "finished": self.finished,
            "confirmation": "ROLLBACK",
        })
    }
}

pub fn rollback_preview() -> Result<RollbackPreview, ErrorBody> {
    let root = managed_install_root().ok_or_else(update_unmanaged)?;
    let record = read_install_record(&root)?;
    if record.managed_by.as_deref() == Some("package") {
        return Err(ErrorBody::package_managed());
    }
    let state_dir = service::state_dir().map_err(|_| invalid_record())?;
    let lock = acquire_update_lock(&root)?;
    let cut_off = cut_off_rollback(&root)?;
    recover_pending_locked(&root, &state_dir, true)?;
    drop(lock);
    let record = read_install_record(&root)?;
    let state = read_update_state(&root, &record)?;
    let finished = cut_off.as_ref() == Some(&state.current_version);
    let previous = state
        .previous_version
        .clone()
        .or_else(|| record.previous_release.clone())
        .ok_or_else(ErrorBody::rollback_unavailable)?;
    let previous_binary = root.join("releases").join(&previous).join(BIN_NAME);
    let metadata =
        fs::symlink_metadata(&previous_binary).map_err(|_| ErrorBody::rollback_unavailable())?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(ErrorBody::rollback_unavailable());
    }
    let expected = owned_digest(&record, &format!("releases/{previous}/{BIN_NAME}"))
        .ok_or_else(ErrorBody::rollback_unavailable)?;
    if release::sha256_file(&previous_binary).map_err(|_| ErrorBody::rollback_unavailable())?
        != expected
    {
        return Err(ErrorBody::rollback_unavailable());
    }
    let schema = journal_schema(&state_dir)?;
    let (queued, held) = journal_counts(&state_dir)?;
    let fingerprint = journal_fingerprint(&state_dir)?;
    let newer_writes = has_newer_writes(&state, schema, &fingerprint);
    Ok(RollbackPreview {
        current_version: state.current_version,
        previous_version: previous,
        schema_version: schema,
        queued,
        held,
        newer_writes,
        finished,
    })
}

/// Whether going back would lose something. When the old journal has to come
/// back, not to know is a reason against it: an update that was finished later
/// does not know what was written before that.
fn has_newer_writes(state: &UpdateState, schema: i64, fingerprint: &str) -> bool {
    let restores = !(state.previous_schema_min..=state.previous_schema_max).contains(&schema);
    if fingerprint.is_empty() {
        return true;
    }
    match state.journal_fingerprint.as_deref() {
        Some("") => true,
        Some(recorded) => recorded != fingerprint,
        None => restores,
    }
}

/// The release that a rollback was going to when it was cut off. Unlike an
/// update it knows from the start what the service was doing.
fn cut_off_rollback(root: &Path) -> Result<Option<String>, ErrorBody> {
    Ok(read_pending(root)?
        .filter(|pending| {
            pending.phase == PHASE_REQUESTED && pending.prior_service_state != "unknown"
        })
        .map(|pending| pending.to_version))
}

/// `self rollback`: preview and restore the previous verified release. It never
/// lowers `last_release_seq` and refuses when the journal fingerprint shows
/// newer writes.
pub fn rollback() -> Result<RollbackReport, ErrorBody> {
    let root = managed_install_root().ok_or_else(update_unmanaged)?;
    let record = read_install_record(&root)?;
    if record.managed_by.as_deref() == Some("package") {
        return Err(ErrorBody::package_managed());
    }
    let state_dir = service::state_dir().map_err(|_| invalid_record())?;
    let lock = acquire_update_lock(&root)?;
    let cut_off = cut_off_rollback(&root)?;
    recover_pending_locked(&root, &state_dir, true)?;
    // Recovery may have finished an interrupted update, so read this again.
    let record = read_install_record(&root)?;
    let state = read_update_state(&root, &record)?;
    if cut_off.as_ref() == Some(&state.current_version) {
        let (queued, held) = journal_counts(&state_dir)?;
        return Ok(RollbackReport {
            outcome: "rolled_back".to_owned(),
            from_version: state.previous_version.unwrap_or_default(),
            to_version: state.current_version,
            release_seq: state.current_seq,
            schema_version: journal_schema(&state_dir)?,
            queued,
            held,
            newer_writes: false,
            snapshot_restored: false,
            service_state: state.last_service_state,
        });
    }
    let previous = state
        .previous_version
        .clone()
        .or_else(|| record.previous_release.clone())
        .ok_or_else(ErrorBody::rollback_unavailable)?;
    if previous == state.current_version {
        return Err(ErrorBody::rollback_unavailable());
    }
    let previous_binary = root.join("releases").join(&previous).join(BIN_NAME);
    let metadata =
        fs::symlink_metadata(&previous_binary).map_err(|_| ErrorBody::rollback_unavailable())?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(ErrorBody::rollback_unavailable());
    }
    let expected = owned_digest(&record, &format!("releases/{previous}/{BIN_NAME}"))
        .ok_or_else(ErrorBody::rollback_unavailable)?;
    if release::sha256_file(&previous_binary).map_err(|_| ErrorBody::rollback_unavailable())?
        != expected
    {
        return Err(ErrorBody::rollback_unavailable());
    }

    let schema = journal_schema(&state_dir)?;
    let (queued, held) = journal_counts(&state_dir)?;
    let fingerprint = journal_fingerprint(&state_dir)?;
    let newer_writes = has_newer_writes(&state, schema, &fingerprint);
    let would_lose_writes = || {
        ErrorBody::rollback_would_lose_writes().with_details(json!({
            "current_release": state.current_version,
            "previous_release": previous,
            "queued": queued,
            "held": held,
            "recovery": [
                "keep the current release",
                "or restore the pre-update snapshot explicitly and accept the data loss"
            ],
        }))
    };
    if newer_writes {
        return Err(would_lose_writes());
    }

    let prior = prior_service_state(&state_dir);
    let prior_state = if prior == "unknown" {
        state.last_service_state.clone()
    } else {
        prior
    };
    // Written before anything changes. If this is cut off, the next start or
    // command brings the records in line with the program that is in use then.
    let now = crate::server::events::rfc3339_utc(SystemTime::now());
    let mut pending = PendingUpdate {
        phase: PHASE_REQUESTED.to_owned(),
        from_version: state.current_version.clone(),
        to_version: previous.clone(),
        target: record.target.clone(),
        archive_sha256: expected,
        archive_size: 0,
        local_schema_min: state.previous_schema_min,
        local_schema_max: state.previous_schema_max,
        protocol_major: state.previous_protocol_major,
        snapshot_id: state.snapshot_id.clone(),
        from_limits: None,
        prior_service_state: prior_state.clone(),
        prior_channel_states: Vec::new(),
        staging: None,
        trust_rotation_seq: Some(state.trust_rotation_seq),
        new_journal: None,
        started_at: now.clone(),
        updated_at: now,
    };
    write_pending(&root, &pending)?;
    let mut snapshot_restored = false;
    let mut aborted_and_restarted = false;
    let switched = (|| {
        let lock_held = stop_for_rollback(&state_dir, &prior_state)?;
        if prior_state == "running" {
            // Durably enforce `paused = true` while `lock_held` is owned so a
            // failed `service::pause()` or concurrent `service resume` cannot
            // allow the unverified rollback target to start unpaused
            // (C43-OPS-001).
            if crate::lifecycle::Lifecycle::load(&state_dir)
                .and_then(|mut lifecycle| lifecycle.set_paused(true))
                .is_err()
            {
                drop(lock_held);
                let _ = restart_prior_service(&prior_state, prior_state == "paused", true);
                return Err(write_failed());
            }
        }
        if schema > state.previous_schema_max || schema < state.previous_schema_min {
            let Some(snapshot_id) = state.snapshot_id.as_deref() else {
                drop(lock_held);
                let _ = restart_prior_service(&prior_state, prior_state == "paused", true);
                return Err(ErrorBody::rollback_unavailable());
            };
            // The service could still take messages after the first look. Now it is
            // gone and cannot come back, so this one counts.
            let restored = if journal_fingerprint(&state_dir)
                .is_ok_and(|now| !now.is_empty() && now == fingerprint)
            {
                restore_snapshot(&state_dir, snapshot_id)
            } else {
                Err(would_lose_writes())
            };
            if let Err(error) = restored {
                // The journal is as it was, so the current program can go on.
                drop(lock_held);
                let _ = restart_prior_service(&prior_state, prior_state == "paused", true);
                return Err(error);
            }
            snapshot_restored = true;
        }

        // The verified previous release is already in `releases/<previous>/`;
        // switch `current` directly without copying the binary over itself (C37-OPS-004).
        let activated = restore_current(&root, &previous);
        if let Err(error) = activated {
            // Keep `lock_held` until verifying `<root>/current`. Never restart
            // `state.current_version` against a reverted pre-migration snapshot
            // or if `<root>/current` was left on the unverified rollback target
            // or hit `install_conflict` (C45-OPS-001).
            let safe_to_restart = if snapshot_restored || error.code == "install_conflict" {
                false
            } else if active_release(&root).as_deref() == Some(state.current_version.as_str()) {
                true
            } else {
                restore_current(&root, &state.current_version).is_ok()
                    && active_release(&root).as_deref() == Some(state.current_version.as_str())
            };
            drop(lock_held);
            if safe_to_restart {
                let _ = restart_prior_service(&prior_state, prior_state == "paused", true);
            }
            return Err(ErrorBody::rollback_failed().with_details(json!({
                "reason": error.description,
                "previous_release": previous,
            })));
        }
        drop(lock_held);

        let health = (|| -> Result<(), ErrorBody> {
            // Verify the rollback target BEFORE mutating `updates/state.json`
            // or `install.json` so a failed health check or recovery fault can
            // never leave metadata inverted or restart an unhealthy binary
            // (C38-OPS-001).
            run_version(&root.join("current").join(BIN_NAME))?;
            check_schema_bounds(
                &state_dir,
                state.previous_schema_min,
                state.previous_schema_max,
            )?;
            if prior_state == "running" || prior_state == "paused" {
                if prior_state == "running" {
                    crate::lifecycle::Lifecycle::load(&state_dir)
                        .and_then(|mut lifecycle| lifecycle.set_paused(true))
                        .map_err(|_| write_failed())?;
                }
                spawn_daemon(&root.join("current").join(BIN_NAME))?;
                wait_service_running()?;
            }
            doctor_check_bounds(
                &root.join("current").join(BIN_NAME),
                state.previous_schema_min,
                state.previous_schema_max,
            )?;
            Ok(())
        })();
        if let Err(error) = health {
            // Mark the rollback as aborting before attempting recovery so that
            // if stopping the service, restoring `current`, or reconciling
            // records fails, subsequent recovery restores `from_version` rather
            // than blessing the unhealthy target (C38-OPS-001).
            pending.phase = PHASE_ROLLBACK_ABORTING.to_owned();
            pending.updated_at = crate::server::events::rfc3339_utc(SystemTime::now());
            let _ = write_pending(&root, &pending);
            // Best effort: keep the current release active again. Never call
            // `service::resume()` on the unhealthy rollback target if it fails
            // to stop (C39-OPS-003, matching C37-OPS-003).
            let held = stop_service_and_hold(&state_dir).map_err(|_| still_running(&previous))?;
            if let Err(restore_err) = restore_current(&root, &state.current_version) {
                drop(held);
                return Err(ErrorBody::rollback_failed().with_details(json!({
                    "reason": format!(
                        "{}; could not restore current release {}: {}",
                        error.description, state.current_version, restore_err.description
                    ),
                    "previous_release": previous,
                    "active_release": previous,
                })));
            }
            if !records_match_version(&root, &state.current_version)
                && let Err(record_err) = record_release(&root, &state)
            {
                drop(held);
                return Err(ErrorBody::rollback_failed().with_details(json!({
                    "reason": format!(
                        "{}; could not reconcile install records for {}: {}",
                        error.description, state.current_version, record_err.description
                    ),
                    "previous_release": previous,
                    "restored_current": state.current_version,
                })));
            }
            drop(held);
            let _ = restart_prior_service(&prior_state, prior_state == "paused", true);
            aborted_and_restarted = true;
            return Err(ErrorBody::rollback_failed().with_details(json!({
                "reason": error.description,
                "previous_release": previous,
                "restored_current": state.current_version,
            })));
        }
        let mut next =
            record_rollback(&root, &state_dir, &record, &state, &previous, &prior_state)?;
        // Once more, now that the service wrote to the journal, and before any
        // message is accepted.
        next.journal_fingerprint = journal_fingerprint(&state_dir)
            .ok()
            .filter(|value| !value.is_empty());
        if prior_state == "running" {
            let _ = service::resume();
        }
        write_update_state(&root, &next)?;
        Ok(())
    })();
    if let Err(error) = switched {
        if (!snapshot_restored || aborted_and_restarted)
            && active_release(&root).as_deref() == Some(state.current_version.as_str())
            && records_match_version(&root, &state.current_version)
        {
            end_pending(&root, &mut pending);
        }
        return Err(error);
    }
    pending.phase = PHASE_ROLLED_BACK.to_owned();
    pending.updated_at = crate::server::events::rfc3339_utc(SystemTime::now());
    write_pending(&root, &pending)?;
    let _ = cleanup_staging(&root);
    drop(lock);
    Ok(RollbackReport {
        outcome: "rolled_back".to_owned(),
        from_version: state.current_version,
        to_version: previous,
        release_seq: state.previous_seq,
        schema_version: journal_schema(&state_dir)?,
        queued,
        held,
        newer_writes: false,
        snapshot_restored,
        service_state: prior_state,
    })
}

/// The local-only status shown by the TUI Settings → Updates screen. It never
/// contacts a release host.
pub fn update_status() -> Result<StatusReport, ErrorBody> {
    let state_dir = service::state_dir().map_err(|_| invalid_record())?;
    let Some(root) = managed_install_root() else {
        let (queued, held) = journal_counts(&state_dir)?;
        return Ok(StatusReport {
            managed: false,
            current_version: None,
            current_release: None,
            current_seq: None,
            previous_version: None,
            pending_phase: None,
            last_outcome: None,
            rollback_available: false,
            queued,
            held,
            schema_version: journal_schema(&state_dir).ok(),
            trust_rotation_seq: None,
        });
    };
    let record = read_install_record(&root)?;
    let state = read_update_state(&root, &record)?;
    let pending = read_pending(&root)?;
    let previous = state
        .previous_version
        .clone()
        .or_else(|| record.previous_release.clone());
    let previous_verified = previous.as_deref().is_some_and(|previous| {
        let path = root.join("releases").join(previous).join(BIN_NAME);
        path.is_file()
            && owned_digest(&record, &format!("releases/{previous}/{BIN_NAME}")).is_some_and(
                |digest| release::sha256_file(&path).is_ok_and(|actual| actual == digest),
            )
    });
    let (queued, held) = journal_counts(&state_dir)?;
    Ok(StatusReport {
        managed: true,
        current_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        current_release: Some(record.release_version.clone()),
        current_seq: Some(record.release_seq),
        previous_version: previous,
        pending_phase: pending.as_ref().map(|pending| pending.phase.clone()),
        last_outcome: Some(state.last_outcome.clone()),
        rollback_available: previous_verified,
        queued,
        held,
        schema_version: journal_schema(&state_dir).ok(),
        trust_rotation_seq: Some(state.trust_rotation_seq),
    })
}

// ---------------------------------------------------------------------------
// Helpers: lock, staging, replacement, health, fingerprint, counts.
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct UpdateLock {
    _file: fs::File,
}

fn acquire_update_lock(root: &Path) -> Result<UpdateLock, ErrorBody> {
    let dir = root.join(UPDATE_DIR);
    prepare_directory(&dir)?;
    let path = root.join(UPDATE_LOCK);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|_| write_failed())?;
    set_mode(&path, 0o600)?;
    match file.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => {
            return Err(ErrorBody::update_in_progress());
        }
        Err(std::fs::TryLockError::Error(_)) => return Err(write_failed()),
    }
    // A crashed updater leaves its staging directory behind, but the lock must
    // not delete a directory named by a non-terminal pending journal: recovery
    // reads those staged files (S11-R12). Stale-staging cleanup runs only after
    // recovery has finished.
    Ok(UpdateLock { _file: file })
}

fn read_pending(root: &Path) -> Result<Option<PendingUpdate>, ErrorBody> {
    let path = root.join(UPDATE_PENDING);
    match fs::symlink_metadata(&path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return Err(invalid_record());
            }
            let bytes = fs::read(&path).map_err(|_| invalid_record())?;
            let value: Value = serde_json::from_slice(&bytes).map_err(|_| invalid_record())?;
            Ok(Some(PendingUpdate::from_json(&value)?))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(invalid_record()),
    }
}

fn write_pending(root: &Path, pending: &PendingUpdate) -> Result<(), ErrorBody> {
    let bytes = serde_json::to_vec(&pending.to_json()).map_err(|_| write_failed())?;
    write_atomic(&root.join(UPDATE_PENDING), &bytes, 0o600)
}

fn cleanup_staging(root: &Path) -> Result<(), ErrorBody> {
    let dir = root.join(UPDATE_DIR);
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            if entry
                .file_name()
                .to_string_lossy()
                .starts_with(STAGING_PREFIX)
            {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
    }
    Ok(())
}

fn read_update_state(root: &Path, record: &InstallRecord) -> Result<UpdateState, ErrorBody> {
    let path = root.join(UPDATE_STATE);
    match fs::symlink_metadata(&path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return Err(invalid_record());
            }
            let bytes = fs::read(&path).map_err(|_| invalid_record())?;
            let value: Value = serde_json::from_slice(&bytes).map_err(|_| invalid_record())?;
            Ok(UpdateState::from_json(&value, record)?.follow_installer(root, record))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            Ok(UpdateState::from_record(record))
        }
        Err(_) => Err(invalid_record()),
    }
}

/// The records as they were when this update began. An installation that was
/// never updated has none, and what is then assumed about the release in use is
/// true only of the program that runs now. That may be the new one already.
fn state_before(
    root: &Path,
    state_dir: &Path,
    record: &InstallRecord,
    pending: &PendingUpdate,
) -> Result<UpdateState, ErrorBody> {
    let mut state = read_update_state(root, record)?;
    if state.current_version != pending.from_version {
        return Ok(state);
    }
    if let Some((oldest, newest, protocol)) = pending.from_limits {
        state.current_schema_min = oldest;
        state.current_schema_max = newest;
        state.current_protocol_major = protocol;
    } else if state.last_outcome == INSTALLED
        && let Some(snapshot_id) = pending.snapshot_id.as_deref()
    {
        // An older release began this. Its journal was copied because the new
        // one changes it, and it reads what it wrote itself.
        state.current_schema_max = snapshot_entry(state_dir, snapshot_id)?.1;
    }
    Ok(state)
}

fn write_update_state(root: &Path, state: &UpdateState) -> Result<(), ErrorBody> {
    let bytes = serde_json::to_vec(&state.to_json()).map_err(|_| write_failed())?;
    write_atomic(&root.join(UPDATE_STATE), &bytes, 0o600)
}

/// Free space = archive + extracted estimate + snapshot + 64 MiB headroom. The
/// extracted estimate is the archive size, a conservative bound for the single
/// executable inside it.
pub fn required_space(archive: u64, extracted: u64, snapshot: u64) -> u64 {
    archive
        .saturating_add(extracted)
        .saturating_add(snapshot)
        .saturating_add(HEADROOM_BYTES)
}

/// The pure free-space decision, so a fake filesystem can exercise it without
/// touching the real one.
pub fn free_space_allows(available: u64, required: u64) -> bool {
    available >= required
}

fn check_free_space(root: &Path, state_dir: &Path, archive: u64) -> Result<(), ErrorBody> {
    let snapshot = fs::metadata(state_dir.join(crate::ipc::JOURNAL_FILE))
        .map(|metadata| metadata.len())
        .unwrap_or(0);
    let required = required_space(archive, archive, snapshot);
    if let Some(headroom) = crate::server::uploads::headroom(root)
        && !free_space_allows(headroom.available, required)
    {
        return Err(ErrorBody::insufficient_storage().with_details(json!({
            "required_bytes": required,
            "available_bytes": headroom.available,
        })));
    }
    Ok(())
}

fn fetch_archive(
    base: &str,
    relative: &str,
    destination: &Path,
    manifest: &release::Manifest,
) -> Result<u64, ErrorBody> {
    if manifest.size_bytes > MAX_ARCHIVE_BYTES {
        return Err(ErrorBody::release_unverified());
    }
    if let Some(path) = base.strip_prefix("file://") {
        let source = Path::new(path).join(relative);
        let metadata = fs::metadata(&source).map_err(|_| download_failed())?;
        if metadata.len() != manifest.size_bytes {
            return Err(ErrorBody::release_unverified());
        }
        let mut input = fs::File::open(&source).map_err(|_| download_failed())?;
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(destination)
            .map_err(|_| staging_failed())?;
        let copied = io::copy(&mut input, &mut output).map_err(|_| staging_failed())?;
        output.sync_all().map_err(|_| staging_failed())?;
        set_mode(destination, 0o600)?;
        return Ok(copied);
    }
    let url = format!("{}/{}", base.trim_end_matches('/'), relative);
    // A slow connection may take as long as it needs, but not stand still. The
    // signed size limits how much is read.
    let response = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(15))
        .timeout_read(Duration::from_secs(60))
        .build()
        .get(&url)
        .call()
        .map_err(|_| download_failed())?;
    let reader = response.into_reader();
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)
        .map_err(|_| staging_failed())?;
    let copied = io::copy(&mut reader.take(manifest.size_bytes + 1), &mut output)
        .map_err(|_| download_failed())?;
    output.sync_all().map_err(|_| staging_failed())?;
    set_mode(destination, 0o600)?;
    if copied != manifest.size_bytes {
        return Err(ErrorBody::release_unverified());
    }
    Ok(copied)
}

fn extract_binary(
    archive_path: &Path,
    extract_dir: &Path,
    manifest: &release::Manifest,
) -> Result<PathBuf, ErrorBody> {
    let file = fs::File::open(archive_path).map_err(|_| staging_failed())?;
    let decoder = flate2::read::GzDecoder::new(file);
    let mut archive = tar::Archive::new(decoder);
    archive
        .unpack(extract_dir)
        .map_err(|_| ErrorBody::release_unverified())?;
    let expected = extract_dir
        .join(format!("postquay-{}-{}", manifest.version, manifest.target))
        .join(BIN_NAME);
    let metadata = fs::symlink_metadata(&expected).map_err(|_| ErrorBody::release_unverified())?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(ErrorBody::release_unverified());
    }
    Ok(expected)
}

#[cfg(unix)]
fn activate_release(root: &Path, version: &str, source: &Path) -> Result<(), ErrorBody> {
    use std::os::unix::fs::symlink;
    let releases = root.join("releases");
    prepare_directory(&releases)?;
    let directory = releases.join(version);
    prepare_directory(&directory)?;
    let temp = directory.join(format!(".{BIN_NAME}.tmp-{}", Uuid::new_v4()));
    fs::copy(source, &temp).map_err(|_| staging_failed())?;
    set_mode(&temp, 0o755)?;
    let file = fs::File::open(&temp).map_err(|_| staging_failed())?;
    file.sync_all().map_err(|_| staging_failed())?;
    drop(file);
    if fs::rename(&temp, directory.join(BIN_NAME)).is_err() {
        let _ = fs::remove_file(&temp);
        return Err(staging_failed());
    }
    sync_directory(&directory)?;

    let current = root.join("current");
    if let Ok(metadata) = fs::symlink_metadata(&current)
        && !metadata.file_type().is_symlink()
    {
        return Err(ErrorBody::install_conflict());
    }
    let temp_link = root.join(format!(".current.tmp-{}", Uuid::new_v4()));
    symlink(format!("releases/{version}"), &temp_link).map_err(|_| staging_failed())?;
    if fs::rename(&temp_link, &current).is_err() {
        let _ = fs::remove_file(&temp_link);
        return Err(staging_failed());
    }
    sync_directory(root)?;
    Ok(())
}

#[cfg(windows)]
fn activate_release(_root: &Path, _version: &str, _source: &Path) -> Result<(), ErrorBody> {
    // Windows native self-update is deferred by S11-O1. The path is compiled
    // but refused rather than claiming an unverified replacement.
    Err(ErrorBody::unsupported_platform())
}

#[cfg(not(any(unix, windows)))]
fn activate_release(_root: &Path, _version: &str, _source: &Path) -> Result<(), ErrorBody> {
    Err(ErrorBody::unsupported_platform())
}

#[cfg(unix)]
fn sync_directory(path: &Path) -> Result<(), ErrorBody> {
    let directory = fs::File::open(path).map_err(|_| write_failed())?;
    directory.sync_all().map_err(|_| write_failed())
}

#[cfg(not(unix))]
fn sync_directory(_path: &Path) -> Result<(), ErrorBody> {
    Ok(())
}

#[cfg(unix)]
fn restore_current(root: &Path, version: &str) -> Result<(), ErrorBody> {
    use std::os::unix::fs::symlink;
    let current = root.join("current");
    if let Ok(metadata) = fs::symlink_metadata(&current)
        && !metadata.file_type().is_symlink()
    {
        return Err(ErrorBody::install_conflict());
    }
    let temp_link = root.join(format!(".current.tmp-{}", Uuid::new_v4()));
    symlink(format!("releases/{version}"), &temp_link).map_err(|_| write_failed())?;
    if fs::rename(&temp_link, &current).is_err() {
        let _ = fs::remove_file(&temp_link);
        return Err(write_failed());
    }
    sync_directory(root)?;
    Ok(())
}

#[cfg(not(unix))]
fn restore_current(_root: &Path, _version: &str) -> Result<(), ErrorBody> {
    Err(ErrorBody::unsupported_platform())
}

fn service_state() -> String {
    match service::state() {
        Ok(value) => {
            let data = &value["data"];
            let state = data
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or("stopped");
            let paused = data.get("paused").and_then(Value::as_bool).unwrap_or(false);
            let manual_stop = data
                .get("manual_stop")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if manual_stop {
                "manual_stop".to_owned()
            } else if state == "running" && paused {
                "paused".to_owned()
            } else if state == "running" {
                "running".to_owned()
            } else {
                "stopped".to_owned()
            }
        }
        Err(_) => "stopped".to_owned(),
    }
}

/// `service_state` before files are replaced. One that is only starting does not
/// answer yet, and neither does one that is stuck, but both hold the lock.
fn prior_service_state(state_dir: &Path) -> String {
    let state = service_state();
    // To try the lock makes its file, so not where no service ever ran.
    if matches!(state.as_str(), "running" | "paused")
        || !ran_here(state_dir)
        || !matches!(
            crate::ipc::acquire_lock(state_dir),
            Err(crate::ipc::Error::AlreadyRunning)
        )
    {
        return state;
    }
    let paused = crate::lifecycle::Lifecycle::load(state_dir)
        .is_ok_and(|lifecycle| lifecycle.preferences().paused);
    if paused { "paused" } else { "running" }.to_owned()
}

/// Whether a service ever started with this folder. The first thing it does is
/// to make its lock.
fn ran_here(state_dir: &Path) -> bool {
    [crate::ipc::LOCK_FILE, crate::ipc::JOURNAL_FILE]
        .iter()
        .any(|name| state_dir.join(name).exists())
}

/// Stop the service and keep its lock. Only the lock proves that the process is
/// gone, and while it is held no other one starts. `None` when no service
/// ever ran here.
fn stop_service_and_hold(state_dir: &Path) -> Result<Option<fs::File>, ErrorBody> {
    if !ran_here(state_dir) {
        return Ok(None);
    }
    if let Ok(lock) = crate::ipc::acquire_lock(state_dir) {
        return Ok(Some(lock));
    }
    let asked_before = crate::lifecycle::Lifecycle::load(state_dir)
        .is_ok_and(|lifecycle| lifecycle.preferences().manual_stop);
    let _ = service::stop();
    let lock = wait_until_stopped(state_dir, STOP_TIMEOUT);
    // This stop is not the user's wish: a login item may start the service
    // again when this process does not get to it.
    if !asked_before {
        let _ = crate::lifecycle::Lifecycle::load(state_dir)
            .and_then(|mut lifecycle| lifecycle.set_manual_stop(false));
    }
    lock.map(Some)
}

fn wait_until_stopped(state_dir: &Path, limit: Duration) -> Result<fs::File, ErrorBody> {
    let deadline = Instant::now() + limit;
    loop {
        match crate::ipc::acquire_lock(state_dir) {
            Ok(lock) => return Ok(lock),
            Err(_) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(_) => {
                return Err(ErrorBody::new(
                    "service_still_running",
                    true,
                    "The local service did not stop in time, so no program was changed. It may still stop: look with `postquay service status`, start it again if you need it, and try again later.",
                ));
            }
        }
    }
}

fn stop_for_rollback(state_dir: &Path, prior: &str) -> Result<Option<fs::File>, ErrorBody> {
    if prior == "running" {
        let _ = service::pause();
    }
    let stopped = stop_service_and_hold(state_dir);
    if stopped.is_err() && prior == "running" {
        let _ = service::resume();
    }
    stopped
}

/// True when the release knows a newer journal schema than the one in use.
fn may_migrate(state_dir: &Path, manifest: &release::Manifest) -> Result<bool, ErrorBody> {
    if !state_dir.join(crate::ipc::JOURNAL_FILE).is_file() {
        return Ok(false);
    }
    Ok(manifest.local_schema_max > journal_schema(state_dir)?)
}

/// The release `current` names, if this is a managed install.
pub fn current_release() -> Option<PathBuf> {
    fs::read_link(managed_install_root()?.join("current")).ok()
}

/// True when this process runs another release than the one `current` names.
pub fn is_superseded() -> bool {
    let Some(root) = managed_install_root() else {
        return false;
    };
    let current = fs::canonicalize(root.join("current").join(BIN_NAME));
    let running = std::env::current_exe().and_then(fs::canonicalize);
    matches!((current, running), (Ok(current), Ok(running)) if current != running)
}

/// Continue as the program that recovery has just made current. Without this
/// the old program would go on serving after the new one was recorded.
pub fn continue_as_current() -> Result<(), ErrorBody> {
    let root = managed_install_root().ok_or_else(update_unmanaged)?;
    let mut command = Command::new(root.join("current").join(BIN_NAME));
    command.args(std::env::args_os().skip(1));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let _ = command.exec();
    }
    Err(ErrorBody::new(
        "restart_required",
        true,
        "An interrupted update was finished. Start the service again to use the new version.",
    ))
}

fn restart_prior_service(prior: &str, paused: bool, spawn: bool) -> Result<(), ErrorBody> {
    if !spawn || !(prior == "running" || prior == "paused") {
        return Ok(());
    }
    // The pause outlives the service, and the update is over. End it before the
    // start, which may fail or take longer than this waits.
    if prior == "running" && !paused {
        let _ = service::resume();
    }
    let root = managed_install_root().ok_or_else(update_unmanaged)?;
    spawn_daemon(&root.join("current").join(BIN_NAME))?;
    wait_service_running()?;
    if prior == "running" && !paused {
        let _ = service::resume();
    }
    Ok(())
}

fn spawn_daemon(binary: &Path) -> Result<(), ErrorBody> {
    service::background_start(binary)
        .spawn()
        .map(|_| ())
        .map_err(|_| ErrorBody::update_health_failed())
}

fn wait_service_running() -> Result<(), ErrorBody> {
    let deadline = Instant::now() + SERVICE_TIMEOUT;
    loop {
        if let Ok(value) = service::status()
            && value["data"]["state"].as_str() == Some("running")
        {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(ErrorBody::update_health_failed().with_details(json!({
                "check": "service_handshake",
            })));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn run_version(binary: &Path) -> Result<(), ErrorBody> {
    let _ = run_version_output(binary)?;
    Ok(())
}

fn run_version_output(binary: &Path) -> Result<String, ErrorBody> {
    let output = run_bounded(binary, &["--version"], HEALTH_TIMEOUT)?;
    if !output.status.success() {
        return Err(ErrorBody::update_health_failed().with_details(json!({
            "check": "version",
        })));
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    let Some(version) = text.strip_prefix("postquay ") else {
        return Err(ErrorBody::update_health_failed().with_details(json!({
            "check": "version",
        })));
    };
    if version.is_empty() || !release::version_word(version) {
        return Err(ErrorBody::update_health_failed().with_details(json!({
            "check": "version",
        })));
    }
    Ok(version.to_owned())
}

fn doctor_check(binary: &Path, manifest: &release::Manifest) -> Result<(), ErrorBody> {
    doctor_check_bounds(binary, manifest.local_schema_min, manifest.local_schema_max)
}

fn doctor_check_bounds(binary: &Path, schema_min: i64, schema_max: i64) -> Result<(), ErrorBody> {
    let output = run_bounded(binary, &["doctor", "--json"], Duration::from_secs(15))?;
    if !output.status.success() {
        return Err(ErrorBody::update_health_failed().with_details(json!({
            "check": "doctor",
        })));
    }
    let value: Value =
        serde_json::from_slice(&output.stdout).map_err(|_| ErrorBody::update_health_failed())?;
    if value.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(ErrorBody::update_health_failed().with_details(json!({
            "check": "doctor",
        })));
    }
    // The report itself is inside the envelope's `data`.
    let report = value.get("data").unwrap_or(&Value::Null);
    if report.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(ErrorBody::update_health_failed().with_details(json!({
            "check": "doctor",
        })));
    }
    let protocol = report.get("protocol_major").and_then(Value::as_u64);
    if protocol != Some(crate::domain::PROTOCOL_VERSION) {
        return Err(ErrorBody::update_health_failed().with_details(json!({
            "check": "protocol_major",
            "found": protocol,
        })));
    }
    // `null` where there is no journal yet.
    let schema = report.get("schema_version");
    if !schema.is_some_and(|schema| {
        schema.is_null()
            || schema
                .as_i64()
                .is_some_and(|schema| (schema_min..=schema_max).contains(&schema))
    }) {
        return Err(ErrorBody::update_health_failed().with_details(json!({
            "check": "schema",
            "found": schema,
        })));
    }
    if !report
        .get("checks")
        .and_then(Value::as_array)
        .is_some_and(|checks| {
            !checks.is_empty()
                && checks.iter().all(|check| {
                    check
                        .get("status")
                        .and_then(Value::as_str)
                        .is_some_and(|status| status != "fail")
                })
        })
    {
        return Err(ErrorBody::update_health_failed().with_details(json!({
            "check": "doctor",
        })));
    }
    Ok(())
}

fn run_bounded(
    binary: &Path,
    args: &[&str],
    timeout: Duration,
) -> Result<std::process::Output, ErrorBody> {
    let mut child = Command::new(binary)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|_| ErrorBody::update_health_failed())?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {}
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(ErrorBody::update_health_failed());
            }
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(ErrorBody::update_health_failed().with_details(json!({
                "check": "timeout",
            })));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    child
        .wait_with_output()
        .map_err(|_| ErrorBody::update_health_failed())
}

fn check_schema(state_dir: &Path, manifest: &release::Manifest) -> Result<(), ErrorBody> {
    check_schema_bounds(
        state_dir,
        manifest.local_schema_min,
        manifest.local_schema_max,
    )
}

fn check_schema_bounds(state_dir: &Path, min: i64, max: i64) -> Result<(), ErrorBody> {
    let path = state_dir.join(crate::ipc::JOURNAL_FILE);
    if !path.is_file() {
        return Ok(());
    }
    let schema = journal_schema(state_dir)?;
    if schema < min || schema > max {
        return Err(ErrorBody::update_health_failed().with_details(json!({
            "check": "schema",
            "found": schema,
            "local_schema_min": min,
            "local_schema_max": max,
        })));
    }
    Ok(())
}

fn journal_schema(state_dir: &Path) -> Result<i64, ErrorBody> {
    let path = state_dir.join(crate::ipc::JOURNAL_FILE);
    if !path.is_file() {
        return Ok(journal::SCHEMA_VERSION);
    }
    match journal::diagnose(&path) {
        Ok(diagnosis) if diagnosis.complete => Ok(diagnosis.version),
        Ok(_) => Err(invalid_record()),
        Err(journal::JournalError::UnsupportedSchema { found, .. }) => Ok(found),
        Err(_) => Err(invalid_record()),
    }
}

fn channel_switches(state_dir: &Path) -> Result<Vec<ChannelSwitch>, ErrorBody> {
    let path = state_dir.join(crate::ipc::JOURNAL_FILE);
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let connection = Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|_| invalid_record())?;
    let _ = connection.busy_timeout(Duration::from_secs(5));
    let mut statement = connection
        .prepare(
            "SELECT channel_id, desired_state, observed_state, generation FROM channels ORDER BY channel_id",
        )
        .map_err(|_| invalid_record())?;
    let rows = statement
        .query_map([], |row| {
            Ok(ChannelSwitch {
                channel_id: row.get(0)?,
                desired: row.get(1)?,
                observed: row.get(2)?,
                generation: row.get(3)?,
            })
        })
        .map_err(|_| invalid_record())?;
    let mut switches = Vec::new();
    for row in rows {
        switches.push(row.map_err(|_| invalid_record())?);
    }
    Ok(switches)
}

fn journal_counts(state_dir: &Path) -> Result<(i64, i64), ErrorBody> {
    let path = state_dir.join(crate::ipc::JOURNAL_FILE);
    if !path.is_file() {
        return Ok((0, 0));
    }
    let connection = Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|_| invalid_record())?;
    let _ = connection.busy_timeout(Duration::from_secs(5));
    let queued = connection
        .query_row(
            "SELECT COUNT(*) FROM outbox WHERE state IN ('queued','uncertain')",
            [],
            |row| row.get(0),
        )
        .unwrap_or(0);
    let held = connection
        .query_row("SELECT COUNT(*) FROM held_drafts", [], |row| row.get(0))
        .unwrap_or(0);
    Ok((queued, held))
}

/// A versioned digest of one journal snapshot. The update record stores only
/// the digest. The new domain tag makes older aggregate fingerprints fail
/// closed when compared with the current journal.
pub fn journal_fingerprint(state_dir: &Path) -> Result<String, ErrorBody> {
    use rusqlite::types::ValueRef;

    let path = state_dir.join(crate::ipc::JOURNAL_FILE);
    let mut hasher = Sha256::new();
    hasher.update(b"postquay journal fingerprint v2");
    match path.symlink_metadata() {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            hasher.update(b"no-journal");
            return Ok(format!("{:x}", hasher.finalize()));
        }
        Ok(metadata) if metadata.is_file() => {}
        _ => return Err(invalid_record()),
    }
    let connection = Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|_| invalid_record())?;
    connection
        .busy_timeout(Duration::from_secs(5))
        .map_err(|_| invalid_record())?;
    let tx = connection
        .unchecked_transaction()
        .map_err(|_| invalid_record())?;
    let version: i64 = tx
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(|_| invalid_record())?;
    hasher.update(version.to_be_bytes());
    let tables = tx
        .prepare(
            "SELECT name, sql FROM sqlite_schema
             WHERE type = 'table' AND (name NOT GLOB 'sqlite_*' OR name = 'sqlite_sequence')
             ORDER BY name",
        )
        .map_err(|_| invalid_record())?
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|_| invalid_record())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| invalid_record())?;
    for (table, definition) in tables {
        hasher.update([0]);
        hash_fingerprint_field(&mut hasher, definition.as_bytes());
        let quoted = format!("\"{}\"", table.replace('"', "\"\""));
        let mut statement = tx
            .prepare(&format!("SELECT _rowid_, * FROM {quoted} ORDER BY _rowid_"))
            .map_err(|_| invalid_record())?;
        let columns = statement.column_count();
        let mut rows = statement.query([]).map_err(|_| invalid_record())?;
        while let Some(row) = rows.next().map_err(|_| invalid_record())? {
            hasher.update([1]);
            for index in 0..columns {
                match row.get_ref(index).map_err(|_| invalid_record())? {
                    ValueRef::Null => hasher.update([2]),
                    ValueRef::Integer(value) => {
                        hasher.update([3]);
                        hasher.update(value.to_be_bytes());
                    }
                    ValueRef::Real(value) => {
                        hasher.update([4]);
                        hasher.update(value.to_bits().to_be_bytes());
                    }
                    ValueRef::Text(value) => {
                        hasher.update([5]);
                        hash_fingerprint_field(&mut hasher, value);
                    }
                    ValueRef::Blob(value) => {
                        hasher.update([6]);
                        hash_fingerprint_field(&mut hasher, value);
                    }
                }
            }
        }
    }
    tx.commit().map_err(|_| invalid_record())?;
    Ok(format!("{:x}", hasher.finalize()))
}

fn hash_fingerprint_field(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_be_bytes());
    hasher.update(bytes);
}

fn write_health(
    state_dir: &Path,
    manifest: &release::Manifest,
    status: &str,
    error: Option<&ErrorBody>,
) -> Result<(), ErrorBody> {
    // This may be the first thing ever written there.
    if !state_dir.exists() {
        prepare_directory(state_dir)?;
    }
    let directory = state_dir.join(UPDATE_DIR);
    prepare_directory(&directory)?;
    let check = error
        .and_then(|error| error.details.as_ref())
        .and_then(|details| details.get("check"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let value = json!({
        "format_version": UPDATE_FORMAT_VERSION,
        "release_version": manifest.version,
        "release_seq": manifest.release_seq,
        "status": status,
        "check": check,
        "schema_version": journal::SCHEMA_VERSION,
        "protocol_major": crate::domain::PROTOCOL_VERSION,
        "checked_at": crate::server::events::rfc3339_utc(SystemTime::now()),
    });
    let bytes = serde_json::to_vec(&value).map_err(|_| write_failed())?;
    write_atomic(&state_dir.join(UPDATE_HEALTH), &bytes, 0o600)
}

fn owned_digest(record: &InstallRecord, relative: &str) -> Option<String> {
    record
        .owned_files
        .iter()
        .find(|entry| entry.path == Path::new(relative))
        .map(|entry| entry.sha256.clone())
}

/// Update `install.json` atomically. The release binary digest is added to
/// `owned_files` so `uninstall` still verifies every file it removes. A new
/// release brings the date until which its signature counts; going back to an
/// earlier one adds nothing.
#[allow(clippy::too_many_arguments)]
fn update_install_record(
    root: &Path,
    previous_release: &str,
    release_version: &str,
    release_seq: u64,
    compiled_version: &str,
    relative_binary: &str,
    new_until: Option<&str>,
) -> Result<(), ErrorBody> {
    let path = root.join(INSTALL_RECORD);
    let bytes = fs::read(&path).map_err(|_| invalid_record())?;
    let mut value: Value = serde_json::from_slice(&bytes).map_err(|_| invalid_record())?;
    let object = value.as_object_mut().ok_or_else(invalid_record)?;
    object.insert("version".into(), json!(compiled_version));
    object.insert("release_version".into(), json!(release_version));
    object.insert("release_seq".into(), json!(release_seq));
    object.insert("previous_release".into(), json!(previous_release));
    object.insert(
        "updated_at".into(),
        json!(crate::server::events::rfc3339_utc(SystemTime::now())),
    );
    if let Some(expires_at) = new_until {
        if let Some(trust) = object.get_mut("trust_store").and_then(Value::as_object_mut) {
            trust.insert("expires_at".into(), json!(expires_at));
        }
        let binary = root.join(relative_binary);
        let digest = release::sha256_file(&binary).map_err(|_| staging_failed())?;
        set_owned(object, relative_binary, &digest);
    }
    let trust_relative = "trust/keys.json";
    let trust = root.join(trust_relative);
    if trust.is_file() {
        let digest = release::sha256_file(&trust).map_err(|_| staging_failed())?;
        set_owned(object, trust_relative, &digest);
    }
    let bytes = serde_json::to_vec(&value).map_err(|_| write_failed())?;
    write_atomic(&path, &bytes, 0o600)
}

fn set_owned(object: &mut serde_json::Map<String, Value>, relative: &str, digest: &str) {
    let entry = json!({"path": relative, "sha256": digest});
    match object.get_mut("owned_files").and_then(Value::as_array_mut) {
        Some(entries) => {
            if let Some(existing) = entries
                .iter_mut()
                .find(|existing| existing.get("path").and_then(Value::as_str) == Some(relative))
            {
                *existing = entry;
            } else {
                entries.push(entry);
            }
        }
        None => {
            object.insert("owned_files".into(), json!([entry]));
        }
    }
}

/// Persist an applied signed key rotation and return the rotation sequence that
/// is now in the trust store. The install record is updated in the commit step
/// (`finish_replacement`) so a crash between rotation and commit cannot leave a
/// stale release record; the recovery path finishes the commit (S11-R12).
fn apply_rotation(
    root: &Path,
    rotation: &RotationFiles,
    state: &UpdateState,
) -> Result<u64, ErrorBody> {
    let Some((rotation_bytes, signature_bytes)) = rotation else {
        return Ok(state.trust_rotation_seq);
    };
    let trust_path = root.join("trust/keys.json");
    let bytes = fs::read(&trust_path).map_err(|_| invalid_record())?;
    let mut store = release::parse_trust_store(&bytes)?;
    let before = store.rotation_seq;
    release::apply_pending_rotation(&mut store, rotation_bytes, signature_bytes)?;
    if store.rotation_seq == before {
        // An earlier attempt applied it, or this computer does not need it.
        return Ok(before);
    }
    let value = json!({
        "format_version": release::TRUST_FORMAT_VERSION,
        "rotation_seq": store.rotation_seq,
        "keys": store.keys.iter().map(|key| json!({
            "key_id": key.key_id,
            "algorithm": key.algorithm,
            "public_key": key.public_key,
            "not_before": key.not_before,
            "not_after": key.not_after,
        })).collect::<Vec<_>>(),
        "revoked": store.revoked,
    });
    let bytes = serde_json::to_vec(&value).map_err(|_| write_failed())?;
    write_atomic(&trust_path, &bytes, 0o600)?;
    Ok(store.rotation_seq)
}

/// Remove what a copy that was cut off left. One that is still being made is
/// younger.
fn remove_unfinished_copies(directory: &Path, prefix: &str) {
    for entry in fs::read_dir(directory).into_iter().flatten().flatten() {
        let old = entry.metadata().is_ok_and(|metadata| {
            metadata.is_file()
                && metadata.modified().is_ok_and(|time| {
                    time.elapsed()
                        .is_ok_and(|age| age > Duration::from_secs(3600))
                })
        });
        if old && entry.file_name().to_string_lossy().starts_with(prefix) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Remove the copies that updates made, except the one a rollback may still
/// need. They hold every message there was, also those deleted since.
fn remove_old_copies(state_dir: &Path, keep: Option<&str>) -> Result<(), ErrorBody> {
    let directory = state_dir.join(SNAPSHOT_DIR);
    remove_unfinished_copies(&directory, ".journal-");
    remove_unfinished_copies(state_dir, ".journal.restore-");
    let path = directory.join(SNAPSHOT_INDEX);
    if !path.is_file() {
        return Ok(());
    }
    let _index_lock = acquire_index_lock(&directory)?;
    let bytes = fs::read(&path).map_err(|_| write_failed())?;
    let mut index: Value = serde_json::from_slice(&bytes).map_err(|_| write_failed())?;
    let entries = index
        .get_mut("snapshots")
        .and_then(Value::as_array_mut)
        .ok_or_else(write_failed)?;
    let before = entries.len();
    entries.retain(|entry| {
        let id = entry.get("snapshot_id").and_then(Value::as_str);
        if entry.get("for_update") != Some(&json!(true)) || id == keep {
            return true;
        }
        // One that cannot be removed now stays known, for the next time.
        id.and_then(|id| find_snapshot(state_dir, id).ok())
            .is_some_and(|(file, _)| {
                fs::remove_file(file).is_err_and(|error| error.kind() != io::ErrorKind::NotFound)
            })
    });
    if entries.len() == before {
        return Ok(());
    }
    let bytes = serde_json::to_vec(&index).map_err(|_| write_failed())?;
    write_atomic(&path, &bytes, 0o600)
}

/// Where a snapshot is and the SHA-256 it had when it was made.
fn find_snapshot(state_dir: &Path, snapshot_id: &str) -> Result<(PathBuf, String), ErrorBody> {
    snapshot_entry(state_dir, snapshot_id).map(|(path, _, sha256)| (path, sha256))
}

/// The file of a snapshot, the schema of the journal in it and its checksum.
fn snapshot_entry(
    state_dir: &Path,
    snapshot_id: &str,
) -> Result<(PathBuf, i64, String), ErrorBody> {
    let index = state_dir.join(SNAPSHOT_DIR).join(SNAPSHOT_INDEX);
    let bytes = fs::read(&index).map_err(|_| ErrorBody::rollback_unavailable())?;
    let value: Value =
        serde_json::from_slice(&bytes).map_err(|_| ErrorBody::rollback_unavailable())?;
    let entry = value
        .get("snapshots")
        .and_then(Value::as_array)
        .and_then(|snapshots| {
            snapshots
                .iter()
                .find(|entry| entry.get("snapshot_id").and_then(Value::as_str) == Some(snapshot_id))
        })
        .ok_or_else(ErrorBody::rollback_unavailable)?;
    let schema = entry
        .get("schema_version")
        .and_then(Value::as_i64)
        .ok_or_else(ErrorBody::rollback_unavailable)?;
    let created = entry
        .get("created_at")
        .and_then(Value::as_str)
        .ok_or_else(ErrorBody::rollback_unavailable)?;
    let sha256 = entry
        .get("sha256")
        .and_then(Value::as_str)
        .ok_or_else(ErrorBody::rollback_unavailable)?;
    let stamp = created.replace(['-', ':'], "");
    let path = state_dir
        .join(SNAPSHOT_DIR)
        .join(format!("journal-{schema}-{stamp}-{snapshot_id}.sqlite"));
    Ok((path, schema, sha256.to_owned()))
}

fn restore_snapshot(state_dir: &Path, snapshot_id: &str) -> Result<(), ErrorBody> {
    let (source, sha256) = find_snapshot(state_dir, snapshot_id)?;
    let journal = state_dir.join(crate::ipc::JOURNAL_FILE);
    let temp = state_dir.join(format!(".journal.restore-{}", Uuid::new_v4()));
    let copied = (|| {
        fs::copy(&source, &temp).map_err(|_| ErrorBody::rollback_failed())?;
        set_mode(&temp, 0o600)?;
        let file = fs::File::open(&temp).map_err(|_| ErrorBody::rollback_failed())?;
        file.sync_all().map_err(|_| ErrorBody::rollback_failed())?;
        // The journal in use is replaced only by a copy that is still intact.
        if release::sha256_file(&temp)? != sha256 {
            return Err(ErrorBody::rollback_failed());
        }
        Ok(())
    })();
    if let Err(error) = copied {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    for suffix in ["-wal", "-shm"] {
        let mut sidecar = journal.as_os_str().to_os_string();
        sidecar.push(suffix);
        let _ = fs::remove_file(PathBuf::from(sidecar));
    }
    fs::rename(&temp, &journal).map_err(|_| ErrorBody::rollback_failed())?;
    sync_directory(state_dir).map_err(|_| ErrorBody::rollback_failed())?;
    Ok(())
}

#[cfg(test)]
mod update_tests {
    use super::*;
    use rusqlite::Connection;
    use tempfile::tempdir;

    fn state_journal(directory: &Path) -> Connection {
        let connection = Connection::open(directory.join(crate::ipc::JOURNAL_FILE)).unwrap();
        connection
            .execute_batch(
                "PRAGMA user_version = 19;
                 CREATE TABLE channels (
                     channel_id TEXT PRIMARY KEY,
                     desired_state TEXT NOT NULL,
                     observed_state TEXT NOT NULL,
                     generation INTEGER NOT NULL,
                     updated_at TEXT NOT NULL
                 );
                 CREATE TABLE outbox (
                     channel_id TEXT NOT NULL,
                     state TEXT NOT NULL,
                     updated_at TEXT NOT NULL
                 );",
            )
            .unwrap();
        connection
    }

    #[test]
    fn only_an_intact_copy_replaces_the_journal() {
        let directory = tempdir().unwrap();
        let state = directory.path();
        let journal = state.join(crate::ipc::JOURNAL_FILE);
        fs::write(&journal, "in use").unwrap();
        fs::create_dir(state.join(SNAPSHOT_DIR)).unwrap();
        let copy = state
            .join(SNAPSHOT_DIR)
            .join("journal-1-20260101T000000Z-one.sqlite");
        fs::write(&copy, "the copy").unwrap();
        let index = json!({"snapshots": [{
            "snapshot_id": "one",
            "schema_version": 1,
            "created_at": "2026-01-01T00:00:00Z",
            "sha256": release::sha256_file(&copy).unwrap(),
        }]});
        fs::write(
            state.join(SNAPSHOT_DIR).join(SNAPSHOT_INDEX),
            index.to_string(),
        )
        .unwrap();
        fs::write(&copy, "the c").unwrap();
        assert!(restore_snapshot(state, "one").is_err());
        assert_eq!(fs::read_to_string(&journal).unwrap(), "in use");
        assert_eq!(fs::read_dir(state).unwrap().count(), 2, "nothing is left");
        fs::write(&copy, "the copy").unwrap();
        restore_snapshot(state, "one").unwrap();
        assert_eq!(fs::read_to_string(&journal).unwrap(), "the copy");
    }

    #[test]
    fn free_space_requires_archive_extracted_snapshot_and_headroom() {
        assert_eq!(required_space(10, 10, 10), 30 + HEADROOM_BYTES);
        assert_eq!(required_space(u64::MAX, u64::MAX, 0), u64::MAX);
        assert!(!free_space_allows(HEADROOM_BYTES - 1, HEADROOM_BYTES));
        assert!(free_space_allows(HEADROOM_BYTES, HEADROOM_BYTES));
    }

    fn sample_pending() -> PendingUpdate {
        PendingUpdate {
            phase: PHASE_REQUESTED.to_owned(),
            from_version: "0.1.0".to_owned(),
            to_version: "0.1.1".to_owned(),
            target: env!("POSTQUAY_TARGET").to_owned(),
            archive_sha256: "0".repeat(64),
            archive_size: 1,
            local_schema_min: 1,
            local_schema_max: 19,
            protocol_major: 1,
            snapshot_id: None,
            from_limits: None,
            prior_service_state: "running".to_owned(),
            prior_channel_states: Vec::new(),
            staging: Some("staging-test".to_owned()),
            trust_rotation_seq: Some(4),
            new_journal: None,
            started_at: "2026-01-01T00:00:00Z".to_owned(),
            updated_at: "2026-01-01T00:00:00Z".to_owned(),
        }
    }

    #[test]
    fn every_phase_round_trips_and_an_unknown_phase_is_refused() {
        for phase in [
            PHASE_REQUESTED,
            PHASE_LOCKED,
            PHASE_STAGED,
            PHASE_VERIFIED,
            PHASE_SNAPSHOT_TAKEN,
            PHASE_REPLACED,
            PHASE_SERVICE_STARTED,
            PHASE_HEALTH_CHECKED,
            PHASE_COMMITTED,
            PHASE_ROLLED_BACK,
            PHASE_FAILED,
        ] {
            let pending = PendingUpdate {
                phase: phase.to_owned(),
                ..sample_pending()
            };
            let parsed = PendingUpdate::from_json(&pending.to_json()).unwrap();
            assert_eq!(parsed.phase, phase);
            assert_eq!(parsed.trust_rotation_seq, Some(4));
        }
        let mut value = json!({
            "format_version": UPDATE_FORMAT_VERSION,
            "phase": "bogus",
            "from_version": "0.1.0",
            "to_version": "0.1.1",
            "target": env!("POSTQUAY_TARGET"),
            "archive_sha256": "0".repeat(64),
            "archive_size": 1,
            "local_schema_min": 1,
            "local_schema_max": 19,
            "protocol_major": 1,
            "snapshot_id": null,
            "prior_service_state": "running",
            "prior_channel_states": [],
            "staging": "staging-test",
            "started_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z"
        });
        assert!(PendingUpdate::from_json(&value).is_err());
        value["phase"] = json!(PHASE_STAGED);
        assert!(PendingUpdate::from_json(&value).is_ok());
    }

    #[test]
    fn the_fingerprint_detects_in_place_writes_without_exposing_content() {
        let directory = tempdir().unwrap();
        let connection = state_journal(directory.path());
        connection
            .execute(
                "INSERT INTO channels VALUES ('a', 'running', 'running', 1, '2026-01-01T00:00:00Z')",
                [],
            )
            .unwrap();
        let first = journal_fingerprint(directory.path()).unwrap();
        assert_eq!(first.len(), 64);
        assert!(first.chars().all(|character| character.is_ascii_hexdigit()));
        connection
            .execute(
                "INSERT INTO outbox VALUES ('a', 'queued', '2026-01-01T00:00:00Z')",
                [],
            )
            .unwrap();
        let second = journal_fingerprint(directory.path()).unwrap();
        assert_ne!(
            first, second,
            "an in-place insert must change the fingerprint"
        );
        connection
            .execute("UPDATE channels SET desired_state = 'stopped'", [])
            .unwrap();
        let updated = journal_fingerprint(directory.path()).unwrap();
        assert_ne!(
            second, updated,
            "an update with unchanged row counts and timestamps must change the fingerprint"
        );
        assert!(!updated.contains("stopped"));
        assert!(!first.contains("running"));
        assert!(!second.contains("queued"));
    }

    #[test]
    fn a_stopped_channel_stays_stopped_and_is_only_recorded() {
        let directory = tempdir().unwrap();
        let connection = state_journal(directory.path());
        connection
            .execute_batch(
                "INSERT INTO channels VALUES ('running-id', 'running', 'running', 4, '2026-01-01T00:00:00Z');
                 INSERT INTO channels VALUES ('stopped-id', 'stopped', 'stopped', 7, '2026-01-01T00:00:00Z');",
            )
            .unwrap();
        let switches = channel_switches(directory.path()).unwrap();
        assert_eq!(switches.len(), 2);
        let stopped = switches
            .iter()
            .find(|channel| channel.channel_id == "stopped-id")
            .unwrap();
        assert_eq!(stopped.desired, "stopped");
        assert_eq!(stopped.observed, "stopped");
        assert_eq!(stopped.generation, 7);
        let observed: String = connection
            .query_row(
                "SELECT desired_state FROM channels WHERE channel_id = 'stopped-id'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            observed, "stopped",
            "recording must not start a stopped channel"
        );
    }

    #[test]
    fn a_service_that_holds_its_lock_counts_as_running() {
        let directory = tempdir().unwrap();
        let lock = crate::ipc::acquire_lock(directory.path()).unwrap();
        let limit = Duration::from_millis(60);
        let refused = wait_until_stopped(directory.path(), limit).unwrap_err();
        assert_eq!(refused.code, "service_still_running");
        let unused = tempdir().unwrap();
        prior_service_state(unused.path());
        assert!(stop_service_and_hold(unused.path()).unwrap().is_none());
        assert_eq!(fs::read_dir(unused.path()).unwrap().count(), 0);
        // It does not answer, as one that only starts.
        assert_eq!(prior_service_state(directory.path()), "running");
        drop(lock);
        let held = stop_service_and_hold(directory.path()).unwrap();
        assert!(held.is_some());
        assert!(
            crate::ipc::acquire_lock(directory.path()).is_err(),
            "nothing starts while files are replaced"
        );
        drop(held);
        assert!(crate::ipc::acquire_lock(directory.path()).is_ok());
    }

    #[test]
    fn an_update_in_use_is_finished_later_when_it_cannot_be_recorded() {
        let directory = tempdir().unwrap();
        let root = directory.path();
        let staging = root.join("updates/staging-live");
        for (phase, kept) in [
            (PHASE_VERIFIED, false),
            (PHASE_REPLACED, true),
            (PHASE_HEALTH_CHECKED, true),
        ] {
            std::fs::create_dir_all(&staging).unwrap();
            let mut pending = PendingUpdate {
                phase: phase.to_owned(),
                ..sample_pending()
            };
            fail_pending(root, &mut pending);
            assert_eq!(staging.exists(), kept, "{phase}");
            assert_eq!(pending.phase == PHASE_FAILED, !kept, "{phase}");
        }
    }

    #[test]
    fn the_update_lock_refuses_a_second_updater() {
        let directory = tempdir().unwrap();
        let root = directory.path();
        let first = acquire_update_lock(root).unwrap();
        let second = acquire_update_lock(root);
        assert_eq!(second.unwrap_err().code, "update_in_progress");
        drop(first);
        assert!(acquire_update_lock(root).is_ok());
    }

    #[test]
    fn the_update_lock_never_deletes_a_staging_directory() {
        let directory = tempdir().unwrap();
        let root = directory.path();
        let staging = root.join("updates/staging-live");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::write(staging.join("manifest.json"), b"{}").unwrap();
        let lock = acquire_update_lock(root).unwrap();
        assert!(
            staging.is_dir(),
            "the lock must not delete a staging tree that recovery needs (S11-R12)"
        );
        drop(lock);
        cleanup_staging(root).unwrap();
        assert!(!staging.exists(), "cleanup after recovery removes it");
    }

    #[test]
    fn a_base_url_must_be_https_or_file_and_never_plain_http() {
        assert!(valid_base_url("https://get.postquay.dev"));
        assert!(valid_base_url("file:///tmp/mirror"));
        assert!(!valid_base_url("http://get.postquay.dev"));
        assert!(!valid_base_url("ftp://example"));
        assert!(!valid_base_url("https://"));
    }

    #[cfg(unix)]
    #[test]
    fn the_new_version_must_report_that_it_is_healthy() {
        use std::os::unix::fs::PermissionsExt;
        let folder = tempfile::tempdir().expect("folder");
        let answer = folder.path().join("answer");
        let binary = folder.path().join(BIN_NAME);
        fs::write(&binary, format!("#!/bin/sh\ncat '{}'\n", answer.display())).expect("script");
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).expect("mode");
        let check = |text: &str| {
            fs::write(&answer, text).expect("answer");
            doctor_check_bounds(&binary, 1, 20).is_ok()
        };
        let report = |protocol: &str, schema: &str, checks: &str| {
            format!(r#"{{"ok":true,"data":{{"ok":true{protocol}{schema}{checks}}}}}"#)
        };
        let protocol = format!(r#","protocol_major":{}"#, crate::domain::PROTOCOL_VERSION);
        let (schema, checks) = (
            r#","schema_version":20"#,
            r#","checks":[{"status":"pass"}]"#,
        );
        assert!(check(&report(&protocol, schema, checks)));
        // A computer without a journal.
        assert!(check(&report(
            &protocol,
            r#","schema_version":null"#,
            checks
        )));
        for bad in [
            report("", schema, checks),
            report(r#","protocol_major":99"#, schema, checks),
            report(&protocol, "", checks),
            report(&protocol, r#","schema_version":"20""#, checks),
            report(&protocol, r#","schema_version":21"#, checks),
            report(&protocol, schema, ""),
            report(&protocol, schema, r#","checks":[]"#),
            report(&protocol, schema, r#","checks":[{}]"#),
            report(&protocol, schema, r#","checks":[{"status":"fail"}]"#),
        ] {
            assert!(!check(&bad), "{bad}");
        }
        for bad in [
            "{}",
            r#"{"ok":true}"#,
            r#"{"ok":false,"data":{"ok":true}}"#,
            r#"{"ok":true,"data":{"ok":false}}"#,
        ] {
            assert!(!check(bad), "{bad}");
        }
    }

    #[test]
    fn a_login_item_follows_the_current_release() {
        let folder = tempfile::tempdir().expect("folder");
        let root = folder.path();
        for dir in ["releases/0.1.0", "current"] {
            fs::create_dir_all(root.join(dir)).expect("folders");
            fs::write(root.join(dir).join(BIN_NAME), b"").expect("binary");
        }
        let release = root.join("releases/0.1.0").join(BIN_NAME);
        assert_eq!(login_executable(&release), release, "not a managed install");
        fs::write(root.join(INSTALL_RECORD), b"{}").expect("record");
        assert_eq!(
            login_executable(&release),
            root.join("current").join(BIN_NAME)
        );
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    /// An update to 2 from 1, stopped in `phase`, on a computer that uses `active`.
    fn stopped(phase: &str, active: &str, staged: bool) -> (tempfile::TempDir, PendingUpdate) {
        let root = tempfile::tempdir().expect("root");
        symlink(format!("releases/{active}"), root.path().join("current")).expect("link");
        let staging = root.path().join(UPDATE_DIR).join("staging-synthetic");
        fs::create_dir_all(&staging).expect("staging");
        if staged {
            fs::write(staging.join("manifest.json"), "{}").expect("manifest");
            fs::write(staging.join("manifest.json.sig"), "").expect("signature");
        }
        let pending = PendingUpdate {
            phase: phase.to_owned(),
            from_version: "1".to_owned(),
            to_version: "2".to_owned(),
            target: "synthetic".to_owned(),
            archive_sha256: "0".repeat(64),
            archive_size: 0,
            local_schema_min: 1,
            local_schema_max: 1,
            protocol_major: 1,
            snapshot_id: None,
            from_limits: None,
            prior_service_state: "running".to_owned(),
            prior_channel_states: Vec::new(),
            staging: Some("staging-synthetic".to_owned()),
            trust_rotation_seq: None,
            new_journal: None,
            started_at: "2026-01-01T00:00:00Z".to_owned(),
            updated_at: "2026-01-01T00:00:00Z".to_owned(),
        };
        (root, pending)
    }

    /// A new service that hangs has the journal open.
    #[test]
    fn a_failed_update_changes_nothing_under_a_service_that_still_runs() {
        let (root, mut pending) = stopped(PHASE_SERVICE_STARTED, "2", true);
        let state = tempfile::tempdir().expect("state");
        let journal = state.path().join(crate::ipc::JOURNAL_FILE);
        fs::write(&journal, "in use").expect("journal");
        let hangs = Err(still_running("2"));
        let refused = put_previous_back(root.path(), state.path(), 1, &mut pending, hangs, false);
        assert_eq!(refused.unwrap_err().code, "service_still_running");
        assert_eq!(active_release(root.path()).as_deref(), Some("2"));
        assert_eq!(pending.phase, PHASE_SERVICE_STARTED);
        assert_eq!(fs::read(&journal).expect("journal"), b"in use");

        let back = put_previous_back(
            root.path(),
            state.path(),
            i64::MAX,
            &mut pending,
            Ok(None),
            false,
        );
        assert!(back.expect("back"));
        assert_eq!(active_release(root.path()).as_deref(), Some("1"));
    }

    /// The old release cannot read the new journal, so it must not come back alone.
    #[test]
    fn a_release_does_not_go_back_without_its_journal() {
        let (root, mut pending) = stopped(PHASE_SERVICE_STARTED, "2", true);
        let state = tempfile::tempdir().expect("state");
        let journal = state.path().join(crate::ipc::JOURNAL_FILE);
        Connection::open(&journal)
            .and_then(|journal| journal.execute_batch("PRAGMA user_version = 21"))
            .expect("journal");
        pending.snapshot_id = Some("missing".to_owned());
        let refused =
            put_previous_back(root.path(), state.path(), 20, &mut pending, Ok(None), false);
        let told = refused.unwrap_err().description;
        assert!(told.contains("Release 2 and your messages stay"), "{told}");
        assert_eq!(active_release(root.path()).as_deref(), Some("2"));
        assert_eq!(pending.phase, PHASE_SERVICE_STARTED, "it can go on later");
        assert!(journal.exists());
    }

    /// The update was left open, and the new release worked on.
    #[test]
    fn messages_written_since_an_update_are_not_given_up() {
        let (root, mut pending) = stopped(PHASE_SERVICE_STARTED, "2", true);
        let state = tempfile::tempdir().expect("state");
        let journal = Connection::open(state.path().join(crate::ipc::JOURNAL_FILE)).expect("open");
        journal
            .execute_batch("PRAGMA user_version = 21; CREATE TABLE messages (body TEXT);")
            .expect("journal");
        let back = |pending: &mut PendingUpdate, resumed| {
            put_previous_back(root.path(), state.path(), 20, pending, Ok(None), resumed)
                .expect("answer")
        };
        assert!(!back(&mut pending, true), "nobody knows what was written");
        pending.new_journal = journal_fingerprint(state.path()).ok();
        journal
            .execute("INSERT INTO messages VALUES ('synthetic')", [])
            .expect("message");
        assert!(!back(&mut pending, true));
        assert_eq!(active_release(root.path()).as_deref(), Some("2"));
        journal
            .execute("DELETE FROM messages", [])
            .expect("as before");
        assert!(back(&mut pending, true));
        assert_eq!(active_release(root.path()).as_deref(), Some("1"));
    }

    /// The first update has no records from before. The program that goes on
    /// with it may be the new one, which reads more than the old one.
    #[test]
    fn a_first_update_that_was_cut_off_knows_what_the_old_release_reads() {
        let (root, mut pending) = stopped(PHASE_SERVICE_STARTED, "2", true);
        let state = tempfile::tempdir().expect("state");
        let record = InstallRecord {
            format_version: 1,
            version: "1".to_owned(),
            release_version: "1".to_owned(),
            release_seq: 1,
            target: "synthetic".to_owned(),
            channel: "stable".to_owned(),
            install_id: "synthetic".to_owned(),
            base_url: None,
            managed_by: None,
            install_root: root.path().to_owned(),
            bin_dir: None,
            releases_dir: None,
            current: None,
            previous_release: None,
            trust_store: None,
            trust_expires_at: None,
            path_edit: None,
            owned_files: Vec::new(),
            created_at: None,
            updated_at: None,
        };
        let readable = |pending: &PendingUpdate| {
            let read = PendingUpdate::from_json(&pending.to_json()).expect("written down");
            let before = state_before(root.path(), state.path(), &record, &read).expect("before");
            readable_before(&before, "2")
        };
        // Nothing was copied, so the new release changes nothing in the journal.
        assert_eq!(readable(&pending), journal::SCHEMA_VERSION);
        pending.from_limits = Some((1, 7, 1));
        assert_eq!(readable(&pending), 7);

        // An older release began it, and only its copy of the journal tells.
        pending.from_limits = None;
        pending.snapshot_id = Some("copy".to_owned());
        fs::create_dir_all(state.path().join(SNAPSHOT_DIR)).expect("folder");
        let index = json!({"snapshots": [{
            "snapshot_id": "copy", "schema_version": 6, "sha256": "0",
            "created_at": "2026-01-01T00:00:00Z",
        }]});
        fs::write(
            state.path().join(SNAPSHOT_DIR).join(SNAPSHOT_INDEX),
            index.to_string(),
        )
        .expect("index");
        assert_eq!(readable(&pending), 6);
    }

    #[test]
    fn an_update_that_was_almost_recorded_knows_what_the_old_release_reads() {
        let state = synthetic_state();
        assert_eq!(readable_before(&state, "5"), state.current_schema_max);
        assert_eq!(
            readable_before(&state, "4"),
            state.previous_schema_max,
            "recorded already"
        );
    }

    fn synthetic_state() -> UpdateState {
        UpdateState {
            last_release_seq: 4,
            current_version: "4".to_owned(),
            current_seq: 4,
            current_schema_min: 1,
            current_schema_max: 32,
            current_protocol_major: 1,
            previous_version: Some("3".to_owned()),
            previous_seq: 3,
            previous_schema_min: 1,
            previous_schema_max: 20,
            previous_protocol_major: 1,
            previous_archive_sha256: None,
            trust_rotation_seq: 0,
            snapshot_id: None,
            journal_fingerprint: None,
            last_service_state: "running".to_owned(),
            last_outcome: "committed".to_owned(),
        }
    }

    /// An update that a later start finished does not know what was written
    /// before that.
    #[test]
    fn going_back_over_an_unknown_journal_is_refused() {
        let mut state = synthetic_state();
        assert!(has_newer_writes(&state, 21, "now"), "nobody knows");
        assert!(!has_newer_writes(&state, 20, "now"), "nothing is restored");
        state.journal_fingerprint = Some("now".to_owned());
        assert!(!has_newer_writes(&state, 21, "now"));
        assert!(has_newer_writes(&state, 21, "later"));
    }

    #[test]
    fn programs_that_no_rollback_needs_are_removed() {
        let root = tempfile::tempdir().expect("root");
        let mut owned = vec![json!({"path": "trust/keys.json", "sha256": ""})];
        for version in ["1", "2", "3", "4"] {
            let directory = root.path().join("releases").join(version);
            fs::create_dir_all(&directory).expect("folder");
            let program = directory.join(BIN_NAME);
            fs::write(&program, version).expect("program");
            let sha256 = release::sha256_file(&program).expect("digest");
            let path = format!("releases/{version}/{BIN_NAME}");
            owned.push(json!({"path": path, "sha256": sha256}));
        }
        // Somebody put another program there.
        fs::write(root.path().join("releases/2").join(BIN_NAME), "x").expect("changed");
        let record = root.path().join(INSTALL_RECORD);
        fs::write(&record, json!({"owned_files": owned}).to_string()).expect("record");
        remove_old_releases(root.path(), &synthetic_state()).expect("removed");
        let left = ["1", "2", "3", "4"].map(|v| root.path().join("releases").join(v).exists());
        assert_eq!(left, [false, true, true, true]);
        let value: Value =
            serde_json::from_slice(&fs::read(&record).expect("record")).expect("json");
        assert_eq!(value["owned_files"].as_array().expect("list").len(), 4);
    }

    #[test]
    fn copies_made_for_updates_do_not_pile_up() {
        let state = tempfile::tempdir().expect("state");
        let directory = state.path().join(SNAPSHOT_DIR);
        fs::create_dir(&directory).expect("folder");
        let created = "2026-01-01T00:00:00Z";
        for (id, for_update) in [("old", true), ("mine", false), ("last", true)] {
            let mut entry = json!({"snapshot_id": id, "schema_version": 1, "sha256": "",
                                   "created_at": created});
            if for_update {
                entry["for_update"] = json!(true);
            }
            append_index(&directory, &entry).expect("entry");
            let (file, _) = find_snapshot(state.path(), id).expect("place");
            fs::write(file, "synthetic").expect("copy");
        }
        let left = |keep: Option<&str>| {
            remove_old_copies(state.path(), keep).expect("removed");
            ["old", "mine", "last"]
                .map(|id| find_snapshot(state.path(), id).is_ok_and(|(file, _)| file.exists()))
        };
        assert_eq!(left(Some("last")), [false, true, true]);
        assert_eq!(left(None), [false, true, false]);
        let files = fs::read_dir(&directory).expect("folder").flatten();
        let copies = files.filter(|file| file.path().extension() == Some("sqlite".as_ref()));
        assert_eq!(copies.count(), 1);
    }

    /// They hold every message, and no list names them.
    #[test]
    fn copies_that_were_cut_off_are_removed() {
        let state = tempfile::tempdir().expect("state");
        let directory = state.path().join(SNAPSHOT_DIR);
        fs::create_dir(&directory).expect("folder");
        let old = [
            directory.join(".journal-20-20260101T000000Z-1.sqlite.tmp"),
            state.path().join(".journal.restore-1"),
        ];
        let kept = [
            directory.join(".journal-20-20260101T000000Z-2.sqlite.tmp"),
            directory.join("journal-20-20260101T000000Z-3.sqlite"),
            state.path().join("journal.sqlite"),
        ];
        let long_ago = SystemTime::now() - Duration::from_secs(7200);
        for file in old.iter().chain(&kept) {
            fs::write(file, "synthetic").expect("copy");
            if file != &kept[0] {
                let file = fs::File::options().write(true).open(file).expect("open");
                file.set_modified(long_ago).expect("time");
            }
        }
        remove_old_copies(state.path(), None).expect("removed");
        assert_eq!(old.map(|file| file.exists()), [false; 2]);
        assert_eq!(kept.map(|file| file.exists()), [true; 3]);
    }

    /// The service starts with the release that is there, whatever an
    /// interrupted update left behind.
    #[test]
    fn an_update_goes_on_only_over_the_release_it_knows() {
        for (phase, active, staged, goes_on) in [
            (PHASE_STAGED, "1", true, true),
            (PHASE_SNAPSHOT_TAKEN, "2", true, true),
            (PHASE_STAGED, "3", true, false),
            (PHASE_STAGED, "1", false, false),
            (PHASE_REPLACED, "2", true, true),
            (PHASE_REPLACED, "3", true, false),
            (PHASE_SERVICE_STARTED, "1", false, false),
        ] {
            let (root, pending) = stopped(phase, active, staged);
            let reason = cannot_resume(root.path(), &pending);
            assert_eq!(reason.is_none(), goes_on, "{phase} {active}: {reason:?}");
            if goes_on {
                continue;
            }
            write_pending(root.path(), &pending).expect("pending");
            let told = recover_pending_locked(root.path(), root.path(), false).expect("recovered");
            assert!(told.is_some_and(|told| told.contains("gave up")));
            let ended = read_pending(root.path()).expect("read").expect("pending");
            assert_eq!(ended.phase, PHASE_FAILED);
        }
    }

    /// What a journal still asks for is kept until the journal says otherwise.
    #[test]
    fn staged_files_outlive_a_journal_that_cannot_be_written() {
        let (root, mut pending) = stopped(PHASE_STAGED, "1", true);
        let journal = root.path().join(UPDATE_PENDING);
        fs::create_dir_all(journal.join("in the way")).expect("obstacle");
        let staged = root.path().join(UPDATE_DIR).join("staging-synthetic");
        end_pending(root.path(), &mut pending);
        assert!(staged.is_dir());
        fs::remove_dir_all(&journal).expect("remove");
        end_pending(root.path(), &mut pending);
        assert!(!staged.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_for_a_copy_keeps_its_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let base = tempfile::tempdir().expect("base");
        let mode = |path: &Path| fs::metadata(path).expect("metadata").permissions().mode() & 0o777;
        let shared = base.path().join("shared");
        fs::create_dir(&shared).expect("shared");
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o755)).expect("mode");
        prepare_chosen_directory(&shared).expect("shared");
        assert_eq!(mode(&shared), 0o755);
        let new = base.path().join("new");
        prepare_chosen_directory(&new).expect("new");
        assert_eq!(mode(&new), 0o700);
        fs::write(base.path().join("file"), "synthetic").expect("file");
        assert!(prepare_chosen_directory(&base.path().join("file")).is_err());
    }

    /// A folder that others can enter must not show them the copy while it is
    /// written, and a write that fails leaves nothing behind.
    #[cfg(unix)]
    #[test]
    fn a_file_is_private_from_its_first_moment() {
        use std::os::unix::fs::PermissionsExt;
        let base = tempfile::tempdir().expect("base");
        let mode = |path: &Path| fs::metadata(path).expect("metadata").permissions().mode() & 0o777;
        let source = base.path().join("source.sqlite");
        let connection = Connection::open(&source).expect("source");
        connection
            .execute_batch("CREATE TABLE synthetic (value TEXT)")
            .expect("table");
        let copy = base.path().join("copy.sqlite");
        drop(create_private(&copy, 0o600).expect("new"));
        assert_eq!(mode(&copy), 0o600);
        assert!(create_private(&copy, 0o600).is_err(), "it is there");
        copy_journal(&source, &copy).expect("copied");
        assert_eq!(mode(&copy), 0o600);
        // A folder of that name is in the way.
        fs::create_dir_all(base.path().join("taken/inside")).expect("folder");
        assert!(write_atomic(&base.path().join("taken"), b"synthetic", 0o600).is_err());
        let left = fs::read_dir(base.path()).expect("folder").flatten();
        assert!(!left.into_iter().any(|entry| {
            let name = entry.file_name();
            name.to_string_lossy().contains(".tmp-")
        }));
    }

    /// These are the lines and the record that `packaging/install.sh` writes.
    #[test]
    fn the_lines_of_the_installer_are_removed_from_every_file() {
        let installer = include_str!("../packaging/install.sh");
        let start = format!("# >>> {INSTALLER_MARKER} >>>");
        let end = format!("# <<< {INSTALLER_MARKER} <<<");
        assert!(installer.contains(&format!("PATH_START='{start}'")));
        assert!(installer.contains(&format!("PATH_END='{end}'")));
        let home = tempfile::tempdir().expect("home");
        for name in [".profile", ".zshrc"] {
            // The first line is not UTF-8, the last has the line end of Windows.
            let mut text = b"# caf\xe9\n".to_vec();
            text.extend(
                format!("{start}\nexport PATH=synthetic\n{end}\nalso mine\r\n").into_bytes(),
            );
            fs::write(home.path().join(name), text).expect("profile");
        }
        // Many people keep these files elsewhere and link to them.
        let kept = home.path().join("dotfiles");
        fs::rename(home.path().join(".zshrc"), &kept).expect("move");
        symlink(&kept, home.path().join(".zshrc")).expect("link");
        let edit = PathEdit {
            file: home.path().join(".profile"),
            marker: "postquay-installer".to_owned(),
            added: true,
        };
        assert!(remove_path_blocks(&edit).expect("removed"));
        for name in [".profile", ".zshrc"] {
            let left = fs::read(home.path().join(name)).expect("profile");
            assert_eq!(left, b"# caf\xe9\nalso mine\r\n");
        }
        assert!(home.path().join(".zshrc").is_symlink());
        assert!(!remove_path_blocks(&edit).expect("nothing left"));
    }

    /// When `activate_release` already ran in an interrupted update, a resumed
    /// `put_previous_back` must preserve newer writes on a higher schema instead
    /// of blindly restoring the pre-update snapshot.
    #[test]
    fn resumed_replace_failure_preserves_newer_writes_on_higher_schema() {
        let base = tempfile::tempdir().expect("base");
        let root = base.path().join("install");
        let state = base.path().join("state");
        fs::create_dir_all(root.join("releases/0.1.0")).expect("old");
        fs::create_dir_all(root.join("releases/0.1.1")).expect("new");
        fs::create_dir_all(&state).expect("state");
        #[cfg(unix)]
        std::os::unix::fs::symlink("releases/0.1.1", root.join("current")).expect("link");
        let journal = state.join(crate::ipc::JOURNAL_FILE);
        let connection = Connection::open(&journal).expect("journal");
        connection
            .execute_batch(
                "PRAGMA user_version = 21;
                 CREATE TABLE probe (id INTEGER PRIMARY KEY);",
            )
            .expect("schema");
        drop(connection);
        let mut pending = PendingUpdate {
            phase: PHASE_VERIFIED.to_owned(),
            from_version: "0.1.0".to_owned(),
            to_version: "0.1.1".to_owned(),
            target: "aarch64-unknown-linux-gnu".to_owned(),
            archive_sha256: "0".repeat(64),
            archive_size: 1,
            local_schema_min: 1,
            local_schema_max: 32,
            protocol_major: 1,
            snapshot_id: Some("snap-1".to_owned()),
            from_limits: None,
            prior_service_state: "running".to_owned(),
            prior_channel_states: Vec::new(),
            staging: None,
            trust_rotation_seq: None,
            new_journal: None,
            started_at: "2026-01-01T00:00:00Z".to_owned(),
            updated_at: "2026-01-01T00:00:00Z".to_owned(),
        };
        // With `resumed = true` (because `current` was already 0.1.1 on entry),
        // `put_previous_back` keeps 0.1.1 and returns `Ok(false)` instead of
        // rolling back over unknown newer writes.
        let went_back = put_previous_back(&root, &state, 20, &mut pending, Ok(None), true)
            .expect("put_previous_back");
        assert!(!went_back, "must keep the active release when resumed");
        assert!(resumed_with_target_active(&root, true, "0.1.1"));
        assert!(!resumed_with_target_active(&root, false, "0.1.1"));

        // When `write_pending(PHASE_REPLACED)` fails on a fresh activation,
        // `current` is restored to `from_version` and `pending.phase` reverts.
        pending.phase = PHASE_REPLACED.to_owned();
        assert!(restore_after_record_failure(
            &root,
            &mut pending,
            PHASE_VERIFIED,
            false
        ));
        assert_eq!(pending.phase, PHASE_VERIFIED);
        #[cfg(unix)]
        assert_eq!(
            fs::read_link(root.join("current")).expect("link"),
            PathBuf::from("releases/0.1.0")
        );
        // When `already_active` is true, do not overwrite `current` or restart.
        #[cfg(unix)]
        {
            fs::remove_file(root.join("current")).expect("unlink");
            std::os::unix::fs::symlink("releases/0.1.1", root.join("current")).expect("link");
        }
        pending.phase = PHASE_REPLACED.to_owned();
        assert!(!restore_after_record_failure(
            &root,
            &mut pending,
            PHASE_VERIFIED,
            true
        ));
        assert_eq!(pending.phase, PHASE_REPLACED);

        // C36-OPS-001: fail_pending never marks failed or deletes staging while
        // `current` already points to `pending.to_version`, even if pending.phase
        // is still PHASE_VERIFIED (e.g. crash/ENOSPC before PHASE_REPLACED).
        #[cfg(unix)]
        {
            let staging_dir = root.join(UPDATE_DIR).join("stage-keep");
            fs::create_dir_all(&staging_dir).expect("staging");
            fs::write(staging_dir.join("manifest.json"), "{}").expect("manifest");
            pending.phase = PHASE_VERIFIED.to_owned();
            pending.staging = Some("stage-keep".to_owned());
            fail_pending(&root, &mut pending);
            assert_eq!(pending.phase, PHASE_VERIFIED);
            assert!(staging_dir.join("manifest.json").is_file());
        }
    }

    #[cfg(unix)]
    #[test]
    fn rollback_aborting_and_unhealthy_recovery_restore_from_version() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("dir");
        let root = dir.path().join("install");
        let state_dir = dir.path().join("state");
        fs::create_dir_all(root.join("releases/0.1.0")).unwrap();
        fs::create_dir_all(root.join("releases/0.1.1")).unwrap();
        fs::create_dir_all(root.join(UPDATE_DIR)).unwrap();
        fs::create_dir_all(&state_dir).unwrap();
        let _j = crate::journal::Journal::open(state_dir.join(crate::ipc::JOURNAL_FILE)).unwrap();

        // 0.1.0 fails `--version` / doctor; 0.1.1 succeeds.
        let bin_010 = root.join("releases/0.1.0").join(BIN_NAME);
        let bin_011 = root.join("releases/0.1.1").join(BIN_NAME);
        fs::write(&bin_010, "#!/bin/sh\nexit 1\n").unwrap();
        fs::write(&bin_011, "#!/bin/sh\necho postquay 0.1.1\n").unwrap();
        fs::set_permissions(&bin_010, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&bin_011, fs::Permissions::from_mode(0o755)).unwrap();

        let digest_010 = release::sha256_file(&bin_010).unwrap();
        let digest_011 = release::sha256_file(&bin_011).unwrap();
        let target = env!("POSTQUAY_TARGET");
        let install_json = json!({
            "format_version": 1,
            "install_id": "00000000-0000-4000-8000-000000000099",
            "version": env!("CARGO_PKG_VERSION"),
            "release_version": "0.1.1",
            "release_seq": 2,
            "previous_release": "0.1.0",
            "target": target,
            "channel": "stable",
            "install_root": root.display().to_string(),
            "base_url": "https://example.invalid/releases",
            "trust_store": {
                "path": root.join("trust/keys.json").display().to_string(),
                "expires_at": "2099-01-01T00:00:00Z"
            },
            "owned_files": [
                {"path": format!("releases/0.1.0/{BIN_NAME}"), "sha256": digest_010},
                {"path": format!("releases/0.1.1/{BIN_NAME}"), "sha256": digest_011}
            ]
        });
        fs::write(
            root.join(INSTALL_RECORD),
            serde_json::to_vec_pretty(&install_json).unwrap(),
        )
        .unwrap();
        let state = UpdateState {
            current_version: "0.1.1".to_owned(),
            current_seq: 2,
            last_release_seq: 2,
            current_schema_min: 1,
            current_schema_max: 32,
            current_protocol_major: 1,
            previous_version: Some("0.1.0".to_owned()),
            previous_seq: 1,
            previous_schema_min: 1,
            previous_schema_max: 32,
            previous_protocol_major: 1,
            previous_archive_sha256: Some(digest_010.clone()),
            snapshot_id: None,
            journal_fingerprint: None,
            last_service_state: "stopped".to_owned(),
            last_outcome: "committed".to_owned(),
            trust_rotation_seq: 1,
        };
        write_update_state(&root, &state).unwrap();

        // Case 1 (C38-OPS-001 + C39-OPS-001): pending.json is PHASE_ROLLBACK_ABORTING
        // with `current -> releases/0.1.0` while `service.lock` is ALREADY held
        // (matching `service::run_foreground` -> `recover_pending_before_start`
        // with `spawn_service = false`). Must restore 0.1.1 immediately without
        // self-deadlocking for 30 s against `service.lock`.
        let _service_lock = crate::ipc::acquire_lock(&state_dir).expect("hold service.lock");
        std::os::unix::fs::symlink("releases/0.1.0", root.join("current")).unwrap();
        let pending = PendingUpdate {
            phase: PHASE_ROLLBACK_ABORTING.to_owned(),
            from_version: "0.1.1".to_owned(),
            to_version: "0.1.0".to_owned(),
            target: target.to_owned(),
            archive_sha256: digest_010,
            archive_size: 0,
            local_schema_min: 1,
            local_schema_max: 20,
            protocol_major: 1,
            snapshot_id: None,
            from_limits: None,
            prior_service_state: "stopped".to_owned(),
            prior_channel_states: Vec::new(),
            staging: None,
            trust_rotation_seq: Some(1),
            new_journal: None,
            started_at: "2026-01-01T00:00:00Z".to_owned(),
            updated_at: "2026-01-01T00:00:00Z".to_owned(),
        };
        write_pending(&root, &pending).unwrap();
        // cut_off_rollback must NOT treat an aborting rollback as completed.
        assert_eq!(cut_off_rollback(&root).unwrap(), None);
        let started = std::time::Instant::now();
        recover_pending_steps(&root, &state_dir, false).unwrap();
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "abort_rollback must not wait on service.lock when spawn_service=false"
        );
        assert_eq!(active_release(&root).as_deref(), Some("0.1.1"));
        assert!(records_match_version(&root, "0.1.1"));
        assert!(!root.join(UPDATE_PENDING).exists());

        // Case 2 (C38-OPS-001 + C39-OPS-001): even if write_pending(PHASE_ROLLBACK_ABORTING)
        // also failed (leaving PHASE_REQUESTED) with `current -> releases/0.1.0`
        // (unhealthy), finish_rollback checks health before blessing 0.1.0 and
        // restores 0.1.1 instead without self-deadlocking on `service.lock`.
        fs::remove_file(root.join("current")).unwrap();
        std::os::unix::fs::symlink("releases/0.1.0", root.join("current")).unwrap();
        let mut requested = pending;
        requested.phase = PHASE_REQUESTED.to_owned();
        write_pending(&root, &requested).unwrap();
        recover_pending_steps(&root, &state_dir, false).unwrap();
        assert_eq!(active_release(&root).as_deref(), Some("0.1.1"));
        assert!(records_match_version(&root, "0.1.1"));
        assert_eq!(
            read_update_state(&root, &read_install_record(&root).unwrap())
                .unwrap()
                .current_version,
            "0.1.1"
        );

        // Case 3 (C38-OPS-001): if install.json and updates/state.json were
        // inverted while `current -> releases/0.1.1`, records_match_version
        // returns false and abort_rollback reconciles both records to 0.1.1.
        let mut inverted = state.clone();
        inverted.current_version = "0.1.0".to_owned();
        inverted.previous_version = Some("0.1.1".to_owned());
        record_release(&root, &inverted).unwrap();
        assert!(!records_match_version(&root, "0.1.1"));
        let mut aborting = requested;
        aborting.phase = PHASE_ROLLBACK_ABORTING.to_owned();
        write_pending(&root, &aborting).unwrap();
        recover_pending_steps(&root, &state_dir, false).unwrap();
        assert_eq!(active_release(&root).as_deref(), Some("0.1.1"));
        assert!(records_match_version(&root, "0.1.1"));

        // Case 4 (C39-OPS-002): if `install.sh` installed a newer release 0.1.2
        // while a stale PHASE_ROLLBACK_ABORTING (0.1.1 -> 0.1.0) remained,
        // `cannot_resume` abandons the stale journal and preserves 0.1.2.
        fs::create_dir_all(root.join("releases/0.1.2")).unwrap();
        let bin_012 = root.join("releases/0.1.2").join(BIN_NAME);
        fs::write(&bin_012, "#!/bin/sh\necho postquay 0.1.2\n").unwrap();
        fs::set_permissions(&bin_012, fs::Permissions::from_mode(0o755)).unwrap();
        fs::remove_file(root.join("current")).unwrap();
        std::os::unix::fs::symlink("releases/0.1.2", root.join("current")).unwrap();
        let mut installed_012 = state;
        installed_012.current_version = "0.1.2".to_owned();
        installed_012.current_seq = 3;
        installed_012.last_release_seq = 3;
        installed_012.previous_version = Some("0.1.1".to_owned());
        installed_012.previous_seq = 2;
        record_release(&root, &installed_012).unwrap();
        write_pending(&root, &aborting).unwrap();
        assert!(cannot_resume(&root, &aborting).is_some());
        recover_pending_steps(&root, &state_dir, false).unwrap();
        assert_eq!(active_release(&root).as_deref(), Some("0.1.2"));
        assert!(records_match_version(&root, "0.1.2"));
        assert_eq!(
            read_pending(&root).unwrap().map(|p| p.phase),
            Some(PHASE_FAILED.to_owned())
        );
    }

    #[cfg(unix)]
    #[test]
    fn put_previous_back_returns_error_when_current_cannot_be_restored() {
        // C37-OPS-003 regression test: when `restore_current` fails because the
        // install root is read-only, `put_previous_back` returns Err rather than
        // reporting `restored_previous` while the new release stays active.
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("dir");
        let root = dir.path().join("install");
        let state_dir = dir.path().join("state");
        fs::create_dir_all(root.join("releases/0.1.0")).unwrap();
        fs::create_dir_all(root.join("releases/0.1.1")).unwrap();
        fs::create_dir_all(root.join(UPDATE_DIR)).unwrap();
        fs::create_dir_all(&state_dir).unwrap();
        std::os::unix::fs::symlink("releases/0.1.1", root.join("current")).unwrap();
        let mut pending = PendingUpdate {
            phase: PHASE_REPLACED.to_owned(),
            from_version: "0.1.0".to_owned(),
            to_version: "0.1.1".to_owned(),
            target: env!("POSTQUAY_TARGET").to_owned(),
            archive_sha256: "0".repeat(64),
            archive_size: 1,
            local_schema_min: 1,
            local_schema_max: 20,
            protocol_major: 1,
            snapshot_id: None,
            from_limits: None,
            prior_service_state: "stopped".to_owned(),
            prior_channel_states: Vec::new(),
            staging: None,
            trust_rotation_seq: Some(1),
            new_journal: None,
            started_at: "2026-01-01T00:00:00Z".to_owned(),
            updated_at: "2026-01-01T00:00:00Z".to_owned(),
        };
        let _j = crate::journal::Journal::open(state_dir.join(crate::ipc::JOURNAL_FILE)).unwrap();
        // Make install root read-only so restore_current fails (unless root user).
        fs::set_permissions(&root, fs::Permissions::from_mode(0o500)).unwrap();
        let res = put_previous_back(&root, &state_dir, 20, &mut pending, Ok(None), false);
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        if unsafe { libc::geteuid() } != 0 {
            assert!(
                res.is_err(),
                "put_previous_back must report error when restore_current fails"
            );
            assert_eq!(active_release(&root).as_deref(), Some("0.1.1"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn cycle40_finish_replacement_recovery_preserves_previous_release() {
        // C40-OPS-002: crashing after `update_install_record` wrote 0.1.1 as
        // `release_version` (with `previous_release = "0.1.0"`) and before
        // `write_pending(PHASE_COMMITTED)` must preserve `previous_release = "0.1.0"`
        // in `install.json` and report `from_version = "0.1.0"` on recovery.
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("dir");
        let root = dir.path().join("install");
        let state_dir = dir.path().join("state");
        fs::create_dir_all(root.join("releases/0.1.0")).unwrap();
        fs::create_dir_all(root.join("releases/0.1.1")).unwrap();
        fs::create_dir_all(root.join("trust")).unwrap();
        fs::create_dir_all(root.join(UPDATE_DIR)).unwrap();
        fs::create_dir_all(&state_dir).unwrap();
        let bin_010 = root.join("releases/0.1.0").join(BIN_NAME);
        let bin_011 = root.join("releases/0.1.1").join(BIN_NAME);
        let script_010 = "#!/bin/sh\necho postquay 0.1.0\n";
        let script_011 = "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo postquay 0.1.1; exit 0; fi\nprintf '{\"ok\":true,\"data\":{\"ok\":true,\"protocol_major\":1,\"schema_version\":VERSION,\"checks\":[{\"name\":\"journal\",\"status\":\"ok\"}]}}\\n'\n";
        let script_011 = script_011.replace("VERSION", &journal::SCHEMA_VERSION.to_string());
        fs::write(&bin_010, script_010).unwrap();
        fs::write(&bin_011, script_011).unwrap();
        fs::set_permissions(&bin_010, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&bin_011, fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink("releases/0.1.1", root.join("current")).unwrap();
        let _j = crate::journal::Journal::open(state_dir.join(crate::ipc::JOURNAL_FILE)).unwrap();

        let digest_010 = release::sha256_file(&bin_010).unwrap();
        let digest_011 = release::sha256_file(&bin_011).unwrap();
        let install_json = json!({
            "format_version": 1,
            "install_root": root,
            "version": "0.1.1",
            "release_version": "0.1.1",
            "release_seq": 2,
            "previous_release": "0.1.0",
            "target": env!("POSTQUAY_TARGET"),
            "channel": "stable",
            "install_id": "test-install-1",
            "owned_files": [
                {"path": format!("releases/0.1.0/{BIN_NAME}"), "sha256": digest_010},
                {"path": format!("releases/0.1.1/{BIN_NAME}"), "sha256": digest_011}
            ],
            "trust_store": {
                "path": root.join("trust/keys.json"),
                "expires_at": "2030-01-01T00:00:00Z"
            }
        });
        fs::write(
            root.join(INSTALL_RECORD),
            serde_json::to_vec(&install_json).unwrap(),
        )
        .unwrap();
        let record = read_install_record(&root).unwrap();
        let state = UpdateState {
            last_release_seq: 2,
            current_version: "0.1.1".to_owned(),
            current_seq: 2,
            current_schema_min: 1,
            current_schema_max: journal::SCHEMA_VERSION,
            current_protocol_major: 1,
            previous_version: Some("0.1.0".to_owned()),
            previous_seq: 1,
            previous_schema_min: 1,
            previous_schema_max: journal::SCHEMA_VERSION,
            previous_protocol_major: 1,
            previous_archive_sha256: Some(digest_010),
            trust_rotation_seq: 0,
            snapshot_id: None,
            journal_fingerprint: None,
            last_service_state: "stopped".to_owned(),
            last_outcome: "committed".to_owned(),
        };
        write_update_state(&root, &state).unwrap();
        let staging = root.join(UPDATE_DIR).join("staging");
        fs::create_dir_all(&staging).unwrap();
        let manifest = release::Manifest {
            format_version: 1,
            release_seq: 2,
            channel: "stable".to_owned(),
            version: "0.1.1".to_owned(),
            target: env!("POSTQUAY_TARGET").to_owned(),
            archive: "postquay.tar.gz".to_owned(),
            size_bytes: 1,
            sha256: "0".repeat(64),
            created_at: "2026-01-01T00:00:00Z".to_owned(),
            expires_at: "2030-01-01T00:00:00Z".to_owned(),
            key_id: "test-key".to_owned(),
            local_schema_min: 1,
            local_schema_max: journal::SCHEMA_VERSION,
            protocol_major: 1,
            notes: String::new(),
        };
        let mut pending = PendingUpdate {
            phase: PHASE_HEALTH_CHECKED.to_owned(),
            from_version: "0.1.0".to_owned(),
            to_version: "0.1.1".to_owned(),
            target: env!("POSTQUAY_TARGET").to_owned(),
            archive_sha256: "0".repeat(64),
            archive_size: 1,
            local_schema_min: 1,
            local_schema_max: journal::SCHEMA_VERSION,
            protocol_major: 1,
            snapshot_id: None,
            from_limits: None,
            prior_service_state: "stopped".to_owned(),
            prior_channel_states: Vec::new(),
            staging: Some(staging.to_string_lossy().into_owned()),
            trust_rotation_seq: Some(0),
            new_journal: None,
            started_at: "2026-01-01T00:00:00Z".to_owned(),
            updated_at: "2026-01-01T00:00:00Z".to_owned(),
        };
        let report = finish_replacement(
            &root,
            &state_dir,
            &record,
            &state,
            &manifest,
            &[],
            &[],
            &staging,
            &mut pending,
            false,
            true,
        )
        .expect("finish_replacement recovery");
        assert_eq!(
            report.from_version, "0.1.0",
            "recovered UpdateReport must report original from_version"
        );
        let raw: Value =
            serde_json::from_slice(&fs::read(root.join(INSTALL_RECORD)).unwrap()).unwrap();
        assert_eq!(
            raw["previous_release"].as_str(),
            Some("0.1.0"),
            "recovered install.json must preserve previous_release 0.1.0, not overwrite with 0.1.1"
        );
    }

    #[cfg(unix)]
    #[test]
    fn cycle42_self_update_regressions() {
        use std::os::unix::fs::PermissionsExt;

        // 1. C42-OPS-001: recover_pending_before_start_at must NOT clear
        //    lifecycle.json paused=true when recovery fails leaving pending.json
        //    open, and MUST clear it once recovery reaches a terminal phase.
        {
            let dir = tempfile::tempdir().expect("dir");
            let root = dir.path().join("install");
            let state_dir = dir.path().join("state");
            fs::create_dir_all(root.join("releases/0.1.0")).unwrap();
            fs::create_dir_all(root.join("releases/0.1.1")).unwrap();
            fs::create_dir_all(root.join(UPDATE_DIR)).unwrap();
            fs::create_dir_all(&state_dir).unwrap();
            let bin_010 = root.join("releases/0.1.0").join(BIN_NAME);
            let bin_011 = root.join("releases/0.1.1").join(BIN_NAME);
            fs::write(&bin_010, "#!/bin/sh\necho postquay 0.1.0\n").unwrap();
            fs::write(&bin_011, "#!/bin/sh\necho postquay 0.1.1\n").unwrap();
            fs::set_permissions(&bin_010, fs::Permissions::from_mode(0o755)).unwrap();
            fs::set_permissions(&bin_011, fs::Permissions::from_mode(0o755)).unwrap();
            std::os::unix::fs::symlink("releases/0.1.1", root.join("current")).unwrap();
            let mut lifecycle = crate::lifecycle::Lifecycle::load(&state_dir).unwrap();
            lifecycle.set_paused(true).unwrap();

            // Write an open PHASE_ROLLBACK_ABORTING pending record while
            // install.json is missing so abort_rollback fails leaving
            // pending.json open.
            let pending = PendingUpdate {
                phase: PHASE_ROLLBACK_ABORTING.to_owned(),
                from_version: "0.1.0".to_owned(),
                to_version: "0.1.1".to_owned(),
                target: env!("POSTQUAY_TARGET").to_owned(),
                archive_sha256: "0".repeat(64),
                archive_size: 1,
                local_schema_min: 1,
                local_schema_max: 32,
                protocol_major: 1,
                snapshot_id: None,
                from_limits: None,
                prior_service_state: "running".to_owned(),
                prior_channel_states: Vec::new(),
                staging: None,
                trust_rotation_seq: Some(0),
                new_journal: None,
                started_at: "2026-01-01T00:00:00Z".to_owned(),
                updated_at: "2026-01-01T00:00:00Z".to_owned(),
            };
            write_pending(&root, &pending).unwrap();

            let err = recover_pending_before_start_at(&root, &state_dir)
                .expect_err("missing install.json must fail recovery");
            assert_eq!(err.code, "invalid_request");
            assert!(
                holds_a_pause(&root).unwrap(),
                "pending.json must remain open after failed abort_rollback"
            );
            assert!(
                crate::lifecycle::Lifecycle::load(&state_dir)
                    .unwrap()
                    .preferences()
                    .paused,
                "lifecycle.json must stay paused when recovery fails with pending.json still open"
            );

            // Now provide install.json and state.json so recovery finishes cleanly.
            let digest_010 = release::sha256_file(&bin_010).unwrap();
            let digest_011 = release::sha256_file(&bin_011).unwrap();
            let install_json = json!({
                "format_version": 1,
                "install_root": root,
                "version": "0.1.0",
                "release_version": "0.1.0",
                "release_seq": 1,
                "previous_release": null,
                "target": env!("POSTQUAY_TARGET"),
                "channel": "stable",
                "install_id": "test-install-c42",
                "owned_files": [
                    {"path": format!("releases/0.1.0/{BIN_NAME}"), "sha256": digest_010},
                    {"path": format!("releases/0.1.1/{BIN_NAME}"), "sha256": digest_011}
                ],
                "trust_store": {
                    "path": root.join("trust/keys.json"),
                    "expires_at": "2030-01-01T00:00:00Z"
                }
            });
            fs::write(
                root.join(INSTALL_RECORD),
                serde_json::to_vec(&install_json).unwrap(),
            )
            .unwrap();
            let mut state = synthetic_state();
            state.current_version = "0.1.0".to_owned();
            state.current_seq = 1;
            state.previous_version = None;
            write_update_state(&root, &state).unwrap();

            recover_pending_before_start_at(&root, &state_dir)
                .expect("recovery succeeds once install record is readable");
            assert!(
                !holds_a_pause(&root).unwrap(),
                "pending.json must reach terminal state"
            );
            assert!(
                !crate::lifecycle::Lifecycle::load(&state_dir)
                    .unwrap()
                    .preferences()
                    .paused,
                "lifecycle.json must be unpaused once recovery finishes"
            );
        }

        // 2. C42-OPS-002: empty recorded or observed fingerprint must fail
        //    closed (never evaluate "" == "" as false), and journal_fingerprint
        //    must return Err on an unreadable/corrupt journal file rather than
        //    collapsing SQLite errors to 0/"".
        {
            let mut state = synthetic_state();
            state.journal_fingerprint = Some(String::new());
            assert!(
                has_newer_writes(&state, 21, ""),
                "Some(\"\") compared against \"\" must fail closed"
            );
            assert!(
                has_newer_writes(&state, 20, ""),
                "empty observed fingerprint must always fail closed"
            );
            state.journal_fingerprint = Some("abc".to_owned());
            assert!(
                has_newer_writes(&state, 20, ""),
                "empty observed fingerprint must fail closed against non-empty recorded value"
            );

            let corrupt_dir = tempfile::tempdir().expect("corrupt dir");
            fs::write(
                corrupt_dir.path().join(crate::ipc::JOURNAL_FILE),
                b"not a valid sqlite database",
            )
            .unwrap();
            assert!(
                journal_fingerprint(corrupt_dir.path()).is_err(),
                "corrupt journal must fail journal_fingerprint instead of returning a hash"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn cycle45_restore_current_refuses_non_symlink_install_conflict() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        fs::create_dir_all(root.join("releases/0.1.0")).unwrap();
        let current = root.join("current");
        fs::write(&current, b"unmanaged-regular-file").unwrap();

        let err = restore_current(root, "0.1.0")
            .expect_err("restore_current must refuse non-symlink current");
        assert_eq!(err.code, "install_conflict");
        assert_eq!(
            fs::read(&current).unwrap(),
            b"unmanaged-regular-file",
            "unmanaged current file must remain intact"
        );
        let leftovers: Vec<_> = fs::read_dir(root)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().starts_with(".current.tmp-"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "restore_current must not leave temporary symlink files behind"
        );
    }

    #[cfg(unix)]
    #[test]
    fn cycle48_purge_paths_overlap_catches_lexical_vs_canonical_symlink_aliases() {
        let dir = tempfile::tempdir().expect("tempdir");
        let real_parent = dir.path().join("real");
        let link_parent = dir.path().join("link");
        let real_root = real_parent.join("postquay");
        let real_child = real_root.join("data");
        let sibling_state = dir.path().join("state");
        fs::create_dir_all(&real_child).unwrap();
        fs::create_dir_all(&sibling_state).unwrap();
        std::os::unix::fs::symlink(&real_parent, &link_parent).unwrap();
        let lexical_root = link_parent.join("postquay");

        // Canonical ancestor of a lexical root (e.g. macOS /private/tmp vs /tmp).
        assert!(
            purge_paths_overlap(&real_parent, &lexical_root, &lexical_root),
            "canonical ancestor of lexical install root must be refused"
        );
        // Canonical descendant of a lexical root.
        assert!(
            purge_paths_overlap(&real_child, &lexical_root, &lexical_root),
            "canonical descendant of lexical install root must be refused"
        );
        // Separate sibling state directory must still be allowed.
        assert!(
            !purge_paths_overlap(&sibling_state, &lexical_root, &lexical_root),
            "disjoint sibling state dir must be allowed"
        );
    }
}
