//! Operator-only client-install diagnostic (F-059).
//!
//! `postquay doctor` is the client diagnostic named by `docs/installation.md`.
//! It is an allowlist, not a scrubber: every check copies only booleans, counts,
//! versions, state words, byte totals and timestamps. It never reads a message
//! body, subject, attachment name, launcher, token, header, profile or channel
//! name, and a path is represented only as `present`, `absent`, `owner_only` or
//! `unmanaged`. It never starts, stops, pauses or migrates the service and never
//! writes a journal row; the journal is opened read-only through
//! [`crate::journal::diagnose`].

use crate::domain::{self, Envelope, ErrorBody, PROTOCOL_MINOR, PROTOCOL_VERSION};
use crate::journal;
use crate::lifecycle::Lifecycle;
use crate::service;
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// The managed install record written by the client installer (F-057/F-061).
/// It carries versions, a target triple and paths only; no secret is stored.
pub const INSTALL_RECORD: &str = "install.json";
/// The content-free self-update state file (S11-R2 keeps update state in files).
pub const UPDATE_RECORD: &str = "updates/state.json";
/// The phase of the update in progress, or of the last one.
const PENDING_RECORD: &str = "updates/pending.json";
/// Below this much free space an update is a warning, never a failure.
pub const UPDATE_HEADROOM_BYTES: u64 = 512 * 1024 * 1024;
/// The server's pilot thresholds, reported as informational only (F-031).
pub const SERVER_ALERT_PERCENT: u64 = 70;
pub const SERVER_REFUSE_PERCENT: u64 = 85;
/// Bound on the state directory walk so a huge spool cannot stall the doctor.
const MAX_WALK_ENTRIES: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckStatus {
    Ok,
    Warn,
    Fail,
}

impl CheckStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Fail => "fail",
        }
    }

    fn rank(self) -> u8 {
        match self {
            Self::Ok => 0,
            Self::Warn => 1,
            Self::Fail => 2,
        }
    }
}

/// One content-free check. `detail` carries state words, counts and versions
/// only; `code` is a stable machine code for a non-ok result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub name: &'static str,
    pub status: CheckStatus,
    pub code: Option<&'static str>,
    pub detail: String,
}

impl Check {
    pub(crate) fn ok(name: &'static str, detail: impl Into<String>) -> Self {
        Self {
            name,
            status: CheckStatus::Ok,
            code: None,
            detail: detail.into(),
        }
    }

    pub(crate) fn warn(name: &'static str, code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            name,
            status: CheckStatus::Warn,
            code: Some(code),
            detail: detail.into(),
        }
    }

    fn fail(name: &'static str, code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            name,
            status: CheckStatus::Fail,
            code: Some(code),
            detail: detail.into(),
        }
    }

    fn to_json(&self) -> Value {
        let mut object = json!({
            "name": self.name,
            "status": self.status.as_str(),
            "detail": self.detail,
        });
        if let Some(code) = self.code {
            object["code"] = json!(code);
        }
        object
    }
}

/// The doctor options that affect the checks. `--json` is a presentation choice
/// handled by the CLI and is deliberately absent here.
#[derive(Debug, Clone, Default)]
pub struct Options {
    pub bundle: Option<PathBuf>,
    pub require_service: bool,
}

#[derive(Debug)]
pub enum DoctorError {
    /// A state directory exists but `journal.sqlite` does not, and no bundle was
    /// requested (exit 3).
    NotFound,
    /// An existing file, symlink or missing parent for `--bundle` (exit 2).
    InvalidPath,
    /// A newer journal that this build must not read (exit 2).
    SchemaNewer,
    /// An unversioned or invalid journal (exit 2).
    UnsupportedSchema,
    /// An internal error while writing the bundle (exit 1).
    Internal,
}

impl DoctorError {
    pub fn to_error_body(&self) -> ErrorBody {
        match self {
            Self::NotFound => ErrorBody::new(
                "not_found",
                false,
                "No local journal was found. Run the service once or pass --bundle PATH to collect a diagnostic for a broken install.",
            ),
            Self::InvalidPath => ErrorBody::new(
                "invalid_path",
                false,
                "--bundle must name a new file in an existing directory; an existing file or symlink is refused.",
            ),
            Self::SchemaNewer => ErrorBody::new(
                "schema_newer",
                false,
                "The local journal schema is newer than this client; it is never migrated.",
            ),
            Self::UnsupportedSchema => ErrorBody::new(
                "unsupported_schema",
                false,
                "The local journal has an invalid or unsupported schema; it is never migrated.",
            ),
            Self::Internal => ErrorBody::new(
                "internal_error",
                false,
                "The diagnostic bundle could not be written.",
            ),
        }
    }

    pub fn exit_code(&self) -> u8 {
        match self {
            Self::NotFound => 3,
            Self::InvalidPath | Self::SchemaNewer | Self::UnsupportedSchema => 2,
            Self::Internal => 1,
        }
    }
}

/// The complete, content-free report. `ok` inside the data object is the health
/// of the installation; the envelope's own `ok` only says the doctor ran.
#[derive(Debug, Clone)]
pub struct Report {
    pub checks: Vec<Check>,
    pub version: String,
    pub target: String,
    pub release_version: Option<String>,
    pub schema_version: Option<i64>,
    pub protocol_major: u64,
}

impl Report {
    pub fn status(&self) -> CheckStatus {
        self.checks
            .iter()
            .map(|check| check.status)
            .max_by_key(|status| status.rank())
            .unwrap_or(CheckStatus::Ok)
    }

    /// 4 when any check failed, otherwise 0. Warnings pass (S11-R11).
    pub fn exit_code(&self) -> u8 {
        if self.status() == CheckStatus::Fail {
            4
        } else {
            0
        }
    }

    pub fn to_json(&self) -> Value {
        let checks: Vec<Value> = self.checks.iter().map(Check::to_json).collect();
        let problems: Vec<Value> = self
            .checks
            .iter()
            .filter(|check| check.status != CheckStatus::Ok)
            .map(Check::to_json)
            .collect();
        json!({
            "ok": self.status() != CheckStatus::Fail,
            "status": self.status().as_str(),
            "checks": checks,
            "problems": problems,
            "version": self.version,
            "target": self.target,
            "release_version": self.release_version,
            "schema_version": self.schema_version,
            "protocol_major": self.protocol_major,
        })
    }

    pub fn envelope(&self) -> Value {
        Envelope::success(
            domain::request_id(),
            json!({"service": "operator"}),
            self.to_json(),
        )
        .to_json()
    }

    pub(crate) fn print_setup(&self, width: usize) {
        println!("Setup in this checkout");
        for (key, label) in [
            ("workspace_binding", "Workspace"),
            ("server_connection", "Server connection"),
            ("harness_delivery", "Harness delivery"),
            ("manual_inbox", "Manual inbox"),
            ("binary", "Executable"),
            ("install", "Installation"),
            ("service", "Local service"),
        ] {
            let Some(check) = self.checks.iter().find(|check| check.name == key) else {
                continue;
            };
            println!("{label} ({})", check.status.as_str());
            let mut line = String::from("  ");
            for word in check.detail.split_whitespace() {
                if line.len() > 2 && line.chars().count() + word.chars().count() + 1 > width {
                    println!("{line}");
                    line.truncate(2);
                }
                if line.len() > 2 {
                    line.push(' ');
                }
                line.push_str(word);
            }
            println!("{line}");
        }
        println!("For all checks, run postquay doctor.");
    }

    /// Human output for `postquay doctor` without `--json`. No path is printed.
    pub fn print_human(&self) {
        for check in &self.checks {
            match check.code {
                Some(code) => println!(
                    "{}: {} ({}) {}",
                    check.name,
                    check.status.as_str(),
                    code,
                    check.detail
                ),
                None => println!("{}: {} {}", check.name, check.status.as_str(), check.detail),
            }
        }
        println!("status: {}", self.status().as_str());
    }
}

/// Write the JSON envelope to a new owner-only file. An existing file, a
/// symlink or a missing parent directory is `invalid_path`; the content never
/// contains the bundle path.
pub fn write_bundle(path: &Path, envelope: &Value) -> Result<(), DoctorError> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => return Err(DoctorError::InvalidPath),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(DoctorError::InvalidPath),
    }
    // A bare file name means the current folder.
    let parent = match path.parent().ok_or(DoctorError::InvalidPath)? {
        parent if parent.as_os_str().is_empty() => Path::new("."),
        parent => parent,
    };
    if !parent.is_dir() {
        return Err(DoctorError::InvalidPath);
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::AlreadyExists {
            DoctorError::InvalidPath
        } else {
            DoctorError::Internal
        }
    })?;
    use std::io::Write;
    file.write_all(envelope.to_string().as_bytes())
        .map_err(|_| DoctorError::Internal)?;
    file.write_all(b"\n").map_err(|_| DoctorError::Internal)?;
    file.flush().map_err(|_| DoctorError::Internal)?;
    Ok(())
}

/// Run every check against the real client state. The order follows the
/// documented surface: binary, install, state, journal, service, profiles,
/// channels, disk, login and updates.
pub fn run(options: &Options) -> Result<Report, DoctorError> {
    let mut checks = Vec::new();
    let version = env!("CARGO_PKG_VERSION").to_owned();
    let target = env!("POSTQUAY_TARGET").to_owned();

    let state = service::state_dir();
    let state_path = state.as_ref().ok().cloned();
    // The installer and the updater keep their records beside the releases, not
    // in the state directory.
    let install_root = crate::self_update::managed_install_root();
    let install = match install_root.as_ref() {
        Some(path) => read_install_record(path),
        None => InstallRecordRead::Absent,
    };
    let release_version = install.release_version();

    checks.push(binary_check(&version, &target, release_version.as_deref()));
    checks.push(install_check(&install));
    checks.push(state_check(state_path.as_deref()));

    let mut schema_version = None;
    let mut journal_connection: Option<Connection> = None;
    let journal_path = state_path.as_ref().map(|path| path.join("journal.sqlite"));
    let state_present = state_path.as_deref().is_some_and(holds_state);
    match journal_path.as_deref() {
        Some(path) if path.exists() => match journal::diagnose(path) {
            Ok(diagnosis) => {
                schema_version = Some(diagnosis.version);
                checks.push(journal_check(&diagnosis, owner_only_file(path)));
                if diagnosis.supported && diagnosis.complete {
                    journal_connection = open_read_only(path).ok();
                }
            }
            Err(journal::JournalError::UnsupportedSchema { .. }) => {
                return Err(DoctorError::SchemaNewer);
            }
            Err(journal::JournalError::InvalidSchema { .. })
            | Err(journal::JournalError::UnversionedNonEmpty) => {
                return Err(DoctorError::UnsupportedSchema);
            }
            Err(error) => checks.push(Check::fail(
                "journal",
                "journal_error",
                format!(
                    "the journal could not be diagnosed: {}",
                    journal_error_class(&error)
                ),
            )),
        },
        _ if state_present => {
            if options.bundle.is_some() {
                checks.push(Check::fail(
                    "journal",
                    "not_found",
                    "journal.sqlite is absent from an existing state directory",
                ));
            } else {
                return Err(DoctorError::NotFound);
            }
        }
        _ => checks.push(Check::ok("journal", "absent (fresh install)")),
    }

    checks.push(service_check(options.require_service));
    checks.push(profiles_check(journal_connection.as_ref()));
    checks.push(channels_check(journal_connection.as_ref()));
    checks.push(disk_check(state_path.as_deref()));
    checks.push(login_check(journal_connection.as_ref()));
    checks.push(updates_check(&install, install_root.as_deref()));

    Ok(Report {
        checks,
        version,
        target,
        release_version,
        schema_version,
        protocol_major: PROTOCOL_VERSION,
    })
}

/// Whether the service ever ran here. An update leaves its own notes in this
/// folder, and `service stop`, `pause` and `resume` leave what was asked for,
/// also on a computer where nobody started the service yet.
fn holds_state(path: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(path) else {
        return path.is_dir();
    };
    let names: Vec<_> = entries.flatten().map(|entry| entry.file_name()).collect();
    names.is_empty()
        || names
            .iter()
            .any(|name| name != "updates" && name != "service.lock" && name != "lifecycle.json")
}

fn journal_error_class(error: &journal::JournalError) -> &'static str {
    match error {
        journal::JournalError::Sqlite(_) => "sqlite",
        journal::JournalError::UnsupportedSchema { .. } => "schema_newer",
        journal::JournalError::InvalidSchema { .. } => "invalid_schema",
        journal::JournalError::UnversionedNonEmpty => "unversioned",
        journal::JournalError::IncompleteSchema { .. } => "incomplete_schema",
    }
}

fn open_read_only(path: &Path) -> Result<Connection, rusqlite::Error> {
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let _ = connection.busy_timeout(std::time::Duration::from_secs(5));
    let _ = connection.pragma_update(None, "query_only", true);
    Ok(connection)
}

// ---------------------------------------------------------------------------
// binary
// ---------------------------------------------------------------------------

fn binary_check(version: &str, target: &str, release_version: Option<&str>) -> Check {
    let release = release_version.unwrap_or("source");
    Check::ok(
        "binary",
        format!(
            "version {version}; release {release}; target {target}; protocol {PROTOCOL_VERSION}.{PROTOCOL_MINOR}"
        ),
    )
}

// ---------------------------------------------------------------------------
// install
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum InstallRecordRead {
    Absent,
    Invalid,
    Present(Box<InstallRecord>),
}

#[derive(Debug, Clone, Default)]
struct InstallRecord {
    release_version: Option<String>,
    target: Option<String>,
    previous_release: Option<String>,
    releases_dir: Option<PathBuf>,
    current: Option<PathBuf>,
    trust_store: Option<PathBuf>,
    trust_expires_at: Option<String>,
    bin_dir: Option<PathBuf>,
}

impl InstallRecordRead {
    fn release_version(&self) -> Option<String> {
        match self {
            Self::Present(record) => record.release_version.clone(),
            _ => None,
        }
    }
}

/// A release version is printed only when it is a bounded version word. This
/// keeps a corrupt install record from turning an arbitrary string (such as a
/// token) into diagnostic output.
fn version_value(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() || value.len() > 64 {
        return None;
    }
    if !value
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || matches!(character, '.' | '+' | '-'))
    {
        return None;
    }
    Some(value.to_owned())
}

/// A target triple is printed only when it looks like a triple. A token has no
/// hyphen and is much longer than a documented target.
fn target_value(value: &str) -> Option<String> {
    let value = value.trim();
    if !(10..=40).contains(&value.len()) || !value.contains('-') {
        return None;
    }
    if !value
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
    {
        return None;
    }
    Some(value.to_owned())
}

/// A self-update phase or outcome is printed only when it is a bounded state
/// word (lowercase, digits, `_` and `-`), never an arbitrary string.
fn state_value(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() || value.len() > 32 {
        return None;
    }
    if !value.chars().all(|character| {
        character.is_ascii_lowercase()
            || character.is_ascii_digit()
            || matches!(character, '_' | '-')
    }) {
        return None;
    }
    Some(value.to_owned())
}

fn read_install_record(state: &Path) -> InstallRecordRead {
    let path = state.join(INSTALL_RECORD);
    let metadata = match std::fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return InstallRecordRead::Absent;
        }
        Err(_) => return InstallRecordRead::Invalid,
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return InstallRecordRead::Invalid;
    }
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(_) => return InstallRecordRead::Invalid,
    };
    let value: Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(_) => return InstallRecordRead::Invalid,
    };
    let Some(object) = value.as_object() else {
        return InstallRecordRead::Invalid;
    };
    let string = |key: &str| {
        object
            .get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    let path_of = |key: &str| string(key).map(PathBuf::from);
    let trust = object.get("trust_store");
    let (trust_store, trust_expires_at) = match trust {
        Some(Value::Object(entry)) => (
            entry
                .get("path")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from),
            entry
                .get("expires_at")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_owned),
        ),
        Some(Value::String(path)) if !path.is_empty() => (Some(PathBuf::from(path)), None),
        _ => (None, None),
    };
    InstallRecordRead::Present(Box::new(InstallRecord {
        release_version: string("release_version").and_then(|value| version_value(&value)),
        target: string("target").and_then(|value| target_value(&value)),
        previous_release: string("previous_release").and_then(|value| version_value(&value)),
        releases_dir: path_of("releases_dir"),
        current: path_of("current"),
        trust_store,
        trust_expires_at,
        bin_dir: path_of("bin_dir"),
    }))
}

/// Raise a check's severity without ever downgrading it. A later warning must
/// not hide an earlier failure in the same check.
fn escalate(
    status: &mut CheckStatus,
    code: &mut Option<&'static str>,
    next: CheckStatus,
    next_code: &'static str,
) {
    if next.rank() > status.rank() {
        *status = next;
        *code = Some(next_code);
    }
}

fn install_check(install: &InstallRecordRead) -> Check {
    match install {
        InstallRecordRead::Absent => {
            Check::ok("install", "source install (no managed install record)")
        }
        InstallRecordRead::Invalid => Check::fail(
            "install",
            "install_invalid",
            "the managed install record is present but unreadable",
        ),
        InstallRecordRead::Present(record) => {
            let mut status = CheckStatus::Ok;
            let mut code: Option<&'static str> = None;
            let mut parts: Vec<String> = Vec::new();

            match &record.release_version {
                Some(release) => parts.push(format!("managed release {release}")),
                None => {
                    escalate(
                        &mut status,
                        &mut code,
                        CheckStatus::Fail,
                        "install_incomplete",
                    );
                    parts.push("managed install record has no release version".to_owned());
                }
            }
            if let Some(target) = &record.target {
                parts.push(format!("target {target}"));
            }
            match record.releases_dir.as_deref() {
                Some(path) if path.is_dir() => parts.push("release directory present".to_owned()),
                Some(_) => {
                    escalate(
                        &mut status,
                        &mut code,
                        CheckStatus::Fail,
                        "install_incomplete",
                    );
                    parts.push("release directory absent".to_owned());
                }
                None => parts.push("release directory unmanaged".to_owned()),
            }
            match record.current.as_deref() {
                Some(path) if path.exists() => parts.push("current link present".to_owned()),
                Some(_) => {
                    escalate(
                        &mut status,
                        &mut code,
                        CheckStatus::Fail,
                        "install_incomplete",
                    );
                    parts.push("current link absent".to_owned());
                }
                None => parts.push("current link unmanaged".to_owned()),
            }
            match record.trust_store.as_deref() {
                Some(path) if path.is_file() => {
                    if let Some(expires_at) = &record.trust_expires_at {
                        match parse_rfc3339(expires_at) {
                            Some(expiry) if expiry <= now_seconds() => {
                                escalate(
                                    &mut status,
                                    &mut code,
                                    CheckStatus::Warn,
                                    "trust_store_expired",
                                );
                                parts.push("trust store expired".to_owned());
                            }
                            Some(_) => parts.push("trust store present and unexpired".to_owned()),
                            None => {
                                escalate(
                                    &mut status,
                                    &mut code,
                                    CheckStatus::Warn,
                                    "trust_store_invalid",
                                );
                                parts.push("trust store expiry is unreadable".to_owned());
                            }
                        }
                    } else {
                        escalate(
                            &mut status,
                            &mut code,
                            CheckStatus::Warn,
                            "trust_store_invalid",
                        );
                        parts.push("trust store expiry is not recorded".to_owned());
                    }
                }
                Some(_) => {
                    escalate(
                        &mut status,
                        &mut code,
                        CheckStatus::Warn,
                        "trust_store_missing",
                    );
                    parts.push("trust store absent".to_owned());
                }
                None => parts.push("trust store unmanaged".to_owned()),
            }
            if let Some(bin_dir) = record.bin_dir.as_deref() {
                if path_entry_present(bin_dir) {
                    parts.push("PATH entry present".to_owned());
                } else {
                    escalate(
                        &mut status,
                        &mut code,
                        CheckStatus::Warn,
                        "path_entry_missing",
                    );
                    parts.push("PATH entry absent".to_owned());
                }
            }
            match status {
                CheckStatus::Ok => Check::ok("install", parts.join("; ")),
                CheckStatus::Warn => Check::warn(
                    "install",
                    code.unwrap_or("install_warning"),
                    parts.join("; "),
                ),
                CheckStatus::Fail => Check::fail(
                    "install",
                    code.unwrap_or("install_incomplete"),
                    parts.join("; "),
                ),
            }
        }
    }
}

fn path_entry_present(bin_dir: &Path) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|entry| {
        entry == bin_dir
            || (entry
                .canonicalize()
                .ok()
                .is_some_and(|entry| bin_dir.canonicalize().ok().is_some_and(|bin| entry == bin)))
    })
}

// ---------------------------------------------------------------------------
// state
// ---------------------------------------------------------------------------

fn state_check(state: Option<&Path>) -> Check {
    let Some(state) = state else {
        return Check::fail(
            "state",
            "invalid_state_directory",
            "the state directory could not be resolved",
        );
    };
    match std::fs::symlink_metadata(state) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Check::ok("state", "absent (fresh install)");
        }
        Err(_) => {
            return Check::fail(
                "state",
                "invalid_state_directory",
                "the state directory could not be inspected",
            );
        }
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Check::fail(
                    "state",
                    "invalid_state_directory",
                    "the state directory is a symlink",
                );
            }
            if !metadata.is_dir() {
                return Check::fail(
                    "state",
                    "invalid_state_directory",
                    "the state path is not a directory",
                );
            }
        }
    }
    if !owner_only_dir(state) {
        return Check::fail(
            "state",
            "invalid_state_directory",
            "the state directory is not owner-only",
        );
    }
    let mut parts = vec!["present and owner-only".to_owned()];
    let mut status = CheckStatus::Ok;
    let mut code: Option<&'static str> = None;
    match Lifecycle::load(state) {
        Ok(lifecycle) => {
            let preferences = lifecycle.preferences();
            parts.push(format!(
                "lifecycle manual_stop={} paused={}",
                preferences.manual_stop, preferences.paused
            ));
        }
        Err(_) => {
            status = CheckStatus::Fail;
            code = Some("lifecycle_error");
            parts.push("lifecycle file invalid".to_owned());
        }
    }
    for (label, name) in [("spool", "spool"), ("cache", "cache")] {
        let path = state.join(name);
        match std::fs::symlink_metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                parts.push(format!("{label} absent"));
            }
            Err(_) => {
                status = CheckStatus::Fail;
                code = Some("invalid_state_directory");
                parts.push(format!("{label} unreadable"));
            }
            Ok(metadata) if metadata.file_type().is_symlink() => {
                status = CheckStatus::Fail;
                code = Some("invalid_state_directory");
                parts.push(format!("{label} is a symlink"));
            }
            Ok(metadata) if !metadata.is_dir() => {
                status = CheckStatus::Fail;
                code = Some("invalid_state_directory");
                parts.push(format!("{label} is not a directory"));
            }
            Ok(_) => {
                let (bytes, truncated) = dir_bytes(&path);
                parts.push(format!(
                    "{label} present, {bytes} bytes{}",
                    if truncated { " (bounded)" } else { "" }
                ));
            }
        }
    }
    match status {
        CheckStatus::Ok => Check::ok("state", parts.join("; ")),
        CheckStatus::Warn => {
            Check::warn("state", code.unwrap_or("state_warning"), parts.join("; "))
        }
        CheckStatus::Fail => Check::fail(
            "state",
            code.unwrap_or("invalid_state_directory"),
            parts.join("; "),
        ),
    }
}

#[cfg(unix)]
fn owner_only_dir(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => {
            metadata.is_dir()
                && metadata.mode() & 0o077 == 0
                && metadata.uid() == unsafe { libc::geteuid() }
        }
        Err(_) => false,
    }
}

#[cfg(not(unix))]
fn owner_only_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir())
}

#[cfg(unix)]
fn owner_only_file(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => {
            !metadata.file_type().is_symlink()
                && metadata.is_file()
                && metadata.mode() & 0o077 == 0
                && metadata.mode() & 0o600 == 0o600
        }
        Err(_) => false,
    }
}

#[cfg(not(unix))]
fn owner_only_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file())
}

/// Bounded byte total for one state subdirectory. Symlinks are never followed
/// and the walk stops after `MAX_WALK_ENTRIES`, so a huge spool cannot stall
/// the diagnostic.
fn dir_bytes(root: &Path) -> (u64, bool) {
    let mut stack = vec![root.to_path_buf()];
    let mut total = 0u64;
    let mut entries = 0usize;
    while let Some(path) = stack.pop() {
        let Ok(read) = std::fs::read_dir(&path) else {
            continue;
        };
        for entry in read.flatten() {
            entries += 1;
            if entries > MAX_WALK_ENTRIES {
                return (total, true);
            }
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if metadata.file_type().is_symlink() {
                continue;
            }
            if metadata.is_dir() {
                stack.push(entry.path());
            } else if metadata.is_file() {
                total = total.saturating_add(metadata.len());
            }
        }
    }
    (total, false)
}

// ---------------------------------------------------------------------------
// journal
// ---------------------------------------------------------------------------

fn journal_check(diagnosis: &journal::JournalDiagnosis, mode_ok: bool) -> Check {
    let mut status = CheckStatus::Ok;
    let mut code: Option<&'static str> = None;
    let mut parts = vec![format!(
        "schema {}; {} objects; quick_check {}",
        diagnosis.version, diagnosis.objects, diagnosis.quick_check
    )];
    if !diagnosis.supported {
        escalate(
            &mut status,
            &mut code,
            CheckStatus::Warn,
            "unsupported_schema",
        );
        parts.push(format!(
            "this build supports schema {}; the journal is reported and never migrated",
            journal::SCHEMA_VERSION
        ));
    }
    if !diagnosis.complete {
        escalate(&mut status, &mut code, CheckStatus::Fail, "journal_error");
        parts.push(format!(
            "{} required schema objects are missing",
            diagnosis.missing.len()
        ));
    }
    if diagnosis.quick_check != "ok" {
        escalate(&mut status, &mut code, CheckStatus::Fail, "journal_error");
        parts.push("quick_check reported an inconsistency".to_owned());
    }
    if !mode_ok {
        escalate(
            &mut status,
            &mut code,
            CheckStatus::Fail,
            "invalid_state_directory",
        );
        parts.push("journal file is not owner-only".to_owned());
    }
    parts.push(format!(
        "wal_present={}",
        if diagnosis.wal_present {
            "true"
        } else {
            "false"
        }
    ));
    match status {
        CheckStatus::Ok => Check::ok("journal", parts.join("; ")),
        CheckStatus::Warn => Check::warn(
            "journal",
            code.unwrap_or("journal_warning"),
            parts.join("; "),
        ),
        CheckStatus::Fail => {
            Check::fail("journal", code.unwrap_or("journal_error"), parts.join("; "))
        }
    }
}

// ---------------------------------------------------------------------------
// service
// ---------------------------------------------------------------------------

fn service_check(require_service: bool) -> Check {
    match service::state() {
        Ok(value) => {
            let data = value.get("data");
            let state_word = data
                .and_then(|data| data.get("state"))
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let paused = data
                .and_then(|data| data.get("paused"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let manual_stop = data
                .and_then(|data| data.get("manual_stop"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if state_word == "running" {
                let word = if paused { "paused" } else { "running" };
                return Check::ok(
                    "service",
                    format!("{word}; IPC reachable; protocol {PROTOCOL_VERSION}.{PROTOCOL_MINOR}"),
                );
            }
            let word = if manual_stop {
                "stopped (manual stop)"
            } else {
                "stopped"
            };
            if require_service {
                Check::fail(
                    "service",
                    "service_unavailable",
                    format!("{word}; --require-service was requested"),
                )
            } else {
                Check::ok(
                    "service",
                    format!(
                        "{word}; informational: a freshly installed client is not required to run; IPC unreachable"
                    ),
                )
            }
        }
        Err(_) => {
            if require_service {
                Check::fail(
                    "service",
                    "service_unavailable",
                    "unreachable; --require-service was requested",
                )
            } else {
                Check::ok(
                    "service",
                    "unreachable; informational: a freshly installed client is not required to run",
                )
            }
        }
    }
}

// ---------------------------------------------------------------------------
// profiles, channels and login
// ---------------------------------------------------------------------------

fn table_exists(connection: &Connection, table: &str) -> bool {
    connection
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [table],
            |row| row.get::<_, i64>(0),
        )
        .is_ok_and(|count| count > 0)
}

fn group_counts(connection: &Connection, table: &str, column: &str) -> Vec<(String, i64)> {
    if !table_exists(connection, table) {
        return Vec::new();
    }
    let sql = format!("SELECT {column}, count(*) FROM {table} GROUP BY {column} ORDER BY {column}");
    let Ok(mut statement) = connection.prepare(&sql) else {
        return Vec::new();
    };
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    });
    match rows {
        Ok(rows) => rows.flatten().collect(),
        Err(_) => Vec::new(),
    }
}

fn row_count(connection: &Connection, table: &str) -> i64 {
    if !table_exists(connection, table) {
        return 0;
    }
    connection
        .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap_or(0)
}

fn format_counts(label: &str, counts: &[(String, i64)]) -> String {
    if counts.is_empty() {
        return format!("{label} none");
    }
    let parts: Vec<String> = counts
        .iter()
        .map(|(state, count)| format!("{state} {count}"))
        .collect();
    format!("{label} {}", parts.join(", "))
}

fn profiles_check(connection: Option<&Connection>) -> Check {
    let mut by_state: std::collections::BTreeMap<String, i64> = match connection {
        Some(connection) => group_counts(connection, "profiles", "observed_state")
            .into_iter()
            .collect(),
        None => std::collections::BTreeMap::new(),
    };
    for state in [
        "connected",
        "offline",
        "reauth_required",
        "locked",
        "logged_out",
        "signed_out",
    ] {
        by_state.entry(state.to_owned()).or_insert(0);
    }
    let counts: Vec<(String, i64)> = by_state.into_iter().collect();
    Check::ok("profiles", format_counts("observed", &counts))
}

fn channels_check(connection: Option<&Connection>) -> Check {
    let (desired, observed, queued, uncertain, held, quarantined) = match connection {
        Some(connection) => {
            let outbox = group_counts(connection, "outbox", "state");
            let queued = outbox
                .iter()
                .find(|(state, _)| state == "queued")
                .map(|(_, count)| *count)
                .unwrap_or(0);
            let uncertain = outbox
                .iter()
                .find(|(state, _)| state == "uncertain")
                .map(|(_, count)| *count)
                .unwrap_or(0);
            (
                group_counts(connection, "channels", "desired_state"),
                group_counts(connection, "channels", "observed_state"),
                queued,
                uncertain,
                row_count(connection, "held_drafts"),
                row_count(connection, "sync_quarantine"),
            )
        }
        None => (Vec::new(), Vec::new(), 0, 0, 0, 0),
    };
    Check::ok(
        "channels",
        format!(
            "{}; {}; queued {queued}, uncertain {uncertain}, held {held}, quarantined {quarantined}",
            format_counts("desired", &desired),
            format_counts("observed", &observed)
        ),
    )
}

fn login_check(connection: Option<&Connection>) -> Check {
    let counts = match connection {
        Some(connection) => group_counts(connection, "profiles", "observed_state"),
        None => Vec::new(),
    };
    let reauth = counts
        .iter()
        .find(|(state, _)| state == "reauth_required")
        .map(|(_, count)| *count)
        .unwrap_or(0);
    let locked = counts
        .iter()
        .find(|(state, _)| state == "locked")
        .map(|(_, count)| *count)
        .unwrap_or(0);
    let detail = format!(
        "reauth_required {reauth}, locked {locked}; refresh expiry is not recorded locally"
    );
    if reauth > 0 {
        Check::warn("login", "reauth_required", detail)
    } else {
        Check::ok("login", detail)
    }
}

// ---------------------------------------------------------------------------
// disk
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct DiskUsage {
    available: u64,
    total: u64,
}

fn disk_check(state: Option<&Path>) -> Check {
    let Some(state) = state else {
        return Check::ok(
            "disk",
            "unavailable: the state directory could not be resolved",
        );
    };
    let Some(anchor) = existing_ancestor(state) else {
        return Check::ok("disk", "unavailable: no existing ancestor directory");
    };
    let Some(usage) = disk_usage(&anchor) else {
        return Check::ok("disk", "unavailable on this platform");
    };
    if usage.total == 0 {
        return Check::ok("disk", "unavailable: the volume reports no capacity");
    }
    let used = usage.total.saturating_sub(usage.available);
    let percent = used.saturating_mul(100) / usage.total;
    let detail = format!(
        "free {} bytes of {} ({}% used); server thresholds alert {SERVER_ALERT_PERCENT}%, refuse {SERVER_REFUSE_PERCENT}%; update headroom {} bytes",
        usage.available, usage.total, percent, UPDATE_HEADROOM_BYTES
    );
    if usage.available < UPDATE_HEADROOM_BYTES {
        Check::warn("disk", "disk_headroom", detail)
    } else {
        Check::ok("disk", detail)
    }
}

fn existing_ancestor(path: &Path) -> Option<PathBuf> {
    let mut current = path;
    loop {
        if current.exists() {
            return Some(current.to_path_buf());
        }
        current = current.parent()?;
    }
}

#[cfg(unix)]
fn disk_usage(path: &Path) -> Option<DiskUsage> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stats: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(path.as_ptr(), &mut stats) } != 0 {
        return None;
    }
    let block = stats.f_frsize.max(1) as u64;
    Some(DiskUsage {
        available: (stats.f_bavail as u64).saturating_mul(block),
        total: (stats.f_blocks as u64).saturating_mul(block),
    })
}

#[cfg(windows)]
fn disk_usage(path: &Path) -> Option<DiskUsage> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    wide.push(0);
    let mut available = 0u64;
    let mut total = 0u64;
    let mut free = 0u64;
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut available, &mut total, &mut free) };
    if ok == 0 || total == 0 {
        return None;
    }
    Some(DiskUsage {
        available: available.max(free).min(total),
        total,
    })
}

#[cfg(not(any(unix, windows)))]
fn disk_usage(_path: &Path) -> Option<DiskUsage> {
    None
}

// ---------------------------------------------------------------------------
// updates
// ---------------------------------------------------------------------------

fn updates_check(install: &InstallRecordRead, root: Option<&Path>) -> Check {
    let mut parts = Vec::new();
    let mut status = CheckStatus::Ok;
    let mut code: Option<&'static str> = None;

    match install {
        InstallRecordRead::Present(record) => {
            if let Some(release) = &record.release_version {
                parts.push(format!("installed release {release}"));
            }
            let previous_present = record.previous_release.is_some()
                || record
                    .releases_dir
                    .as_deref()
                    .is_some_and(|path| release_count(path) > 1);
            parts.push(format!(
                "previous release {}",
                if previous_present {
                    "present"
                } else {
                    "absent"
                }
            ));
        }
        InstallRecordRead::Absent => parts.push("source install".to_owned()),
        InstallRecordRead::Invalid => {
            status = CheckStatus::Warn;
            code = Some("install_invalid");
            parts.push("install record unreadable".to_owned());
        }
    }

    for (file, key, label) in [
        (PENDING_RECORD, "phase", "update phase"),
        (UPDATE_RECORD, "last_outcome", "last outcome"),
    ] {
        let Some(path) = root
            .map(|root| root.join(file))
            .filter(|path| path.symlink_metadata().is_ok())
        else {
            parts.push(format!("{label} none"));
            continue;
        };
        match read_update_word(&path, key) {
            Some(word) => {
                if key == "phase"
                    && !matches!(word.as_str(), "committed" | "failed" | "rolled_back")
                {
                    status = CheckStatus::Warn;
                    code = Some("update_unfinished");
                }
                parts.push(format!("{label} {word}"));
            }
            None => {
                status = CheckStatus::Warn;
                code = Some("update_invalid");
                parts.push(format!("{label} unreadable"));
            }
        }
    }

    match status {
        CheckStatus::Ok => Check::ok("updates", parts.join("; ")),
        CheckStatus::Warn => Check::warn(
            "updates",
            code.unwrap_or("update_warning"),
            parts.join("; "),
        ),
        CheckStatus::Fail => {
            Check::fail("updates", code.unwrap_or("update_error"), parts.join("; "))
        }
    }
}

/// One word of an update file. Nothing else in it is read out.
fn read_update_word(path: &Path, key: &str) -> Option<String> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return None;
    }
    let value: Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    value.get(key)?.as_str().and_then(state_value)
}

fn release_count(path: &Path) -> usize {
    std::fs::read_dir(path)
        .map(|entries| {
            entries
                .flatten()
                .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
                .take(2)
                .count()
        })
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// time helpers
// ---------------------------------------------------------------------------

fn now_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

/// Parse the documented `YYYY-MM-DDTHH:MM:SSZ` form used by the install record.
fn parse_rfc3339(value: &str) -> Option<i64> {
    let bytes = value.as_bytes();
    if bytes.len() != 20
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || bytes[13] != b':'
        || bytes[16] != b':'
        || bytes[19] != b'Z'
    {
        return None;
    }
    for &idx in &[0, 1, 2, 3, 5, 6, 8, 9, 11, 12, 14, 15, 17, 18] {
        if !bytes[idx].is_ascii_digit() {
            return None;
        }
    }
    let year: i64 = value.get(0..4)?.parse().ok()?;
    let month: i64 = value.get(5..7)?.parse().ok()?;
    let day: i64 = value.get(8..10)?.parse().ok()?;
    let hour: i64 = value.get(11..13)?.parse().ok()?;
    let minute: i64 = value.get(14..16)?.parse().ok()?;
    let second: i64 = value.get(17..19)?.parse().ok()?;
    if !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
        return None;
    }
    if !(0..=23).contains(&hour) || !(0..=59).contains(&minute) || !(0..=59).contains(&second) {
        return None;
    }
    Some(days_from_civil(year, month, day) * 86_400 + hour * 3_600 + minute * 60 + second)
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        2 => 28,
        _ => 0,
    }
}

/// Days since 1970-01-01 for a proleptic Gregorian date (Howard Hinnant).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let day_of_year = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc3339_parser_matches_known_epochs() {
        assert_eq!(parse_rfc3339("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339("2026-01-01T00:00:00Z"), Some(1_767_225_600));
        assert_eq!(parse_rfc3339("2024-02-29T12:34:56Z"), Some(1_709_210_096));
        assert_eq!(parse_rfc3339("not-a-date"), None);
        assert_eq!(parse_rfc3339("2026-13-01T00:00:00Z"), None);
    }

    #[test]
    fn report_status_and_exit_code_follow_the_checks() {
        let report = Report {
            checks: vec![
                Check::ok("binary", "ok"),
                Check::warn("disk", "disk_headroom", "low"),
            ],
            version: "0.1.0".to_owned(),
            target: "x86_64-unknown-linux-gnu".to_owned(),
            release_version: None,
            schema_version: Some(19),
            protocol_major: 1,
        };
        assert_eq!(report.status(), CheckStatus::Warn);
        assert_eq!(report.exit_code(), 0);
        let json = report.to_json();
        assert_eq!(json["ok"].as_bool(), Some(true));
        assert_eq!(json["status"].as_str(), Some("warn"));
        assert_eq!(json["problems"].as_array().unwrap().len(), 1);

        let mut failed = report.clone();
        failed
            .checks
            .push(Check::fail("journal", "journal_error", "broken"));
        assert_eq!(failed.status(), CheckStatus::Fail);
        assert_eq!(failed.exit_code(), 4);
        assert_eq!(failed.to_json()["ok"].as_bool(), Some(false));
    }

    #[test]
    fn escalation_never_downgrades_a_failure() {
        let mut status = CheckStatus::Fail;
        let mut code = Some("install_incomplete");
        escalate(
            &mut status,
            &mut code,
            CheckStatus::Warn,
            "path_entry_missing",
        );
        assert_eq!(status, CheckStatus::Fail);
        assert_eq!(code, Some("install_incomplete"));
        escalate(&mut status, &mut code, CheckStatus::Fail, "journal_error");
        assert_eq!(code, Some("install_incomplete"));
    }

    #[test]
    fn metadata_words_refuse_tokens_and_arbitrary_text() {
        let token = format!("pqa_{}", "a".repeat(64));
        assert!(version_value(&token).is_none());
        assert!(target_value(&token).is_none());
        assert!(state_value(&token).is_none());
        assert_eq!(version_value("0.1.0").as_deref(), Some("0.1.0"));
        assert_eq!(
            target_value("x86_64-unknown-linux-gnu").as_deref(),
            Some("x86_64-unknown-linux-gnu")
        );
        assert_eq!(state_value("rolled_back").as_deref(), Some("rolled_back"));
        assert!(version_value("0.1.0\nSECRET").is_none());
    }

    #[test]
    fn bundle_refuses_an_existing_file_and_symlink() {
        let directory = tempfile::tempdir().unwrap();
        let existing = directory.path().join("existing.json");
        std::fs::write(&existing, b"x").unwrap();
        assert!(matches!(
            write_bundle(&existing, &json!({})),
            Err(DoctorError::InvalidPath)
        ));
        #[cfg(unix)]
        {
            let target = directory.path().join("target.json");
            std::fs::write(&target, b"x").unwrap();
            let link = directory.path().join("link.json");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            assert!(matches!(
                write_bundle(&link, &json!({})),
                Err(DoctorError::InvalidPath)
            ));
        }
        // A bare name is a file in the current folder.
        let bare = format!("postquay-doctor-{}.json", uuid::Uuid::new_v4());
        write_bundle(Path::new(&bare), &json!({})).unwrap();
        std::fs::remove_file(&bare).unwrap();
        let fresh = directory.path().join("fresh.json");
        write_bundle(&fresh, &json!({"ok": true})).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&fresh).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        assert!(matches!(
            write_bundle(&directory.path().join("missing/child.json"), &json!({})),
            Err(DoctorError::InvalidPath)
        ));
    }

    #[test]
    fn cycle42_parse_rfc3339_rejects_signed_and_invalid_dates() {
        for invalid in [
            "2026-01-01T-9:-9:-9Z",
            "2026-+1-+1T+0:+0:+0Z",
            "2026-02-31T-1:00:00+09:00",
            "2026-01-01T00:00:00+09:00",
            "2026-01-01T00:00:00Zjunk",
            "2025-02-29T00:00:00Z",
            "2026-02-31T00:00:00Z",
        ] {
            assert_eq!(parse_rfc3339(invalid), None, "{invalid}");
        }
        assert_eq!(parse_rfc3339("2024-02-29T12:34:56Z"), Some(1_709_210_096));
    }
}
