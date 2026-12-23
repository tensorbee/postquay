//! Read-only diagnostics for `postquay serve --config PATH --check-config`.
//!
//! The command validates the configuration and the data directory and then
//! stops. It never binds a listener, takes the data-directory lock, creates the
//! data directory or a state subdirectory, opens or migrates the database,
//! bootstraps an organisation or prints a readiness line. The database is
//! inspected by reading its 100-byte SQLite header, so no WAL sidecar is
//! created and no connection is opened.
//!
//! Output is one JSON object `{"ok":bool,"checks":[{"name","ok","code"?,
//! "detail"}]}`. Exit status is 0 when every check passes, 2 when the
//! configuration itself is unusable, and 1 for a data or runtime failure.

use crate::server::config;
use crate::server::fs::{self, DatabaseInspection, PathState};
use crate::server::migrate::{APPLICATION_ID, SCHEMA_VERSION};
use crate::server::uploads::{self, DISK_ALERT_PERCENT, DISK_REFUSE_PERCENT};
use serde_json::{Value, json};
use std::path::Path;
use std::process::ExitCode;

pub const CHECK_CONFIG: &str = "config";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckItem {
    pub name: &'static str,
    pub ok: bool,
    pub code: Option<&'static str>,
    pub detail: String,
}

impl CheckItem {
    fn passed(name: &'static str, detail: impl Into<String>) -> Self {
        Self {
            name,
            ok: true,
            code: None,
            detail: detail.into(),
        }
    }

    fn failed(name: &'static str, code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            name,
            ok: false,
            code: Some(code),
            detail: detail.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckReport {
    pub checks: Vec<CheckItem>,
}

impl CheckReport {
    pub fn ok(&self) -> bool {
        self.checks.iter().all(|check| check.ok)
    }

    /// 0 when every check passes, 2 when the configuration is unusable and 1
    /// for a runtime or data failure.
    pub fn exit_code(&self) -> u8 {
        if self.ok() {
            0
        } else if self
            .checks
            .iter()
            .any(|check| check.name == CHECK_CONFIG && !check.ok)
        {
            2
        } else {
            1
        }
    }

    pub fn to_json(&self) -> Value {
        let checks: Vec<Value> = self
            .checks
            .iter()
            .map(|check| {
                let mut item = json!({
                    "name": check.name,
                    "ok": check.ok,
                    "detail": check.detail,
                });
                if let Some(code) = check.code {
                    item["code"] = Value::String(code.to_owned());
                }
                item
            })
            .collect();
        json!({ "ok": self.ok(), "checks": checks })
    }
}

/// Run the diagnostic and print exactly one JSON report.
pub fn run(config_path: &str) -> ExitCode {
    let report = build(Path::new(config_path));
    {
        use std::io::Write;
        let mut stdout = std::io::stdout().lock();
        let _ = writeln!(stdout, "{}", report.to_json());
        let _ = stdout.flush();
    }
    ExitCode::from(report.exit_code())
}

/// Build the report without printing or changing anything.
pub fn build(config_path: &Path) -> CheckReport {
    let mut checks = Vec::new();
    let config = match config::load(config_path) {
        Ok(config) => {
            checks.push(CheckItem::passed(
                CHECK_CONFIG,
                format!(
                    "listen={} data_dir={} schema_target={SCHEMA_VERSION}",
                    config.listen,
                    config.data_dir.display()
                ),
            ));
            config
        }
        Err(error) => {
            checks.push(CheckItem::failed(
                CHECK_CONFIG,
                error.code(),
                error.description(),
            ));
            return CheckReport { checks };
        }
    };

    let data_dir = config.data_dir;
    checks.push(match fs::inspect_data_dir(&data_dir) {
        Ok(()) => CheckItem::passed(
            "data_dir",
            format!("owner-only data directory at {}", data_dir.display()),
        ),
        Err(error) => CheckItem::failed("data_dir", error.code(), error.description()),
    });

    checks.push(database_check(&data_dir.join(fs::DATABASE_FILE)));
    checks.push(lock_check(&data_dir.join(fs::LOCK_FILE)));

    for (name, directory) in [
        ("files_dir", "files"),
        ("stage_dir", "stage"),
        ("maintenance_dir", uploads::MAINTENANCE_DIR),
    ] {
        checks.push(subdirectory_check(&data_dir, name, directory));
    }

    checks.push(headroom_check(&data_dir));
    CheckReport { checks }
}

fn database_check(path: &Path) -> CheckItem {
    let wal_present = wal_is_present(path);
    match fs::inspect_database(path) {
        Ok(DatabaseInspection::Missing) => CheckItem::passed(
            "database",
            "absent; a schema-7 database is created on first start",
        ),
        Ok(DatabaseInspection::Empty) => CheckItem::passed(
            "database",
            format!(
                "empty file; a schema-7 database is created on first start{}",
                wal_note(wal_present)
            ),
        ),
        Ok(DatabaseInspection::Present {
            application_id,
            user_version,
            page_count,
        }) => {
            if user_version < 0 {
                return CheckItem::failed(
                    "database",
                    "invalid_schema",
                    "The server database has a negative user_version.",
                );
            }
            if user_version > SCHEMA_VERSION as i32 {
                return CheckItem::failed(
                    "database",
                    "unsupported_schema",
                    format!(
                        "The database schema version {user_version} is newer than this build supports ({SCHEMA_VERSION}); restore the matching backup or run the matching binary."
                    ),
                );
            }
            if user_version == 0 {
                if page_count > 0 {
                    return CheckItem::failed(
                        "database",
                        "unversioned_nonempty",
                        "Refusing a nonempty database without a Postquay server schema.",
                    );
                }
                if application_id != 0 {
                    return CheckItem::failed(
                        "database",
                        "foreign_database",
                        "The database does not carry the Postquay server application identifier.",
                    );
                }
            } else if application_id != APPLICATION_ID as i32 {
                return CheckItem::failed(
                    "database",
                    "foreign_database",
                    "The database does not carry the Postquay server application identifier.",
                );
            }

            if user_version == 0 {
                CheckItem::passed(
                    "database",
                    format!(
                        "empty database; schema 7 is created on first start{}",
                        wal_note(wal_present)
                    ),
                )
            } else if user_version < SCHEMA_VERSION as i32 {
                CheckItem::passed(
                    "database",
                    format!(
                        "schema {user_version}; it will be migrated to {SCHEMA_VERSION} on start{}",
                        wal_note(wal_present)
                    ),
                )
            } else {
                CheckItem::passed(
                    "database",
                    format!(
                        "schema {user_version} (read from the file header{})",
                        if wal_present {
                            "; a non-empty server.sqlite3-wal exists, so stop the service for an authoritative value"
                        } else {
                            "; no WAL sidecar is present"
                        }
                    ),
                )
            }
        }
        Err(error) => CheckItem::failed("database", error.code(), error.description()),
    }
}

/// True when a non-empty `server.sqlite3-wal` exists. The header may then be
/// older than the committed WAL contents, so the detail says the service must
/// be stopped for an authoritative schema version.
fn wal_is_present(path: &Path) -> bool {
    let mut name = path.as_os_str().to_owned();
    name.push("-wal");
    std::fs::metadata(std::path::PathBuf::from(name))
        .map(|metadata| metadata.len() > 0)
        .unwrap_or(false)
}

fn wal_note(wal_present: bool) -> &'static str {
    if wal_present {
        "; a non-empty server.sqlite3-wal exists, so stop the service for an authoritative value"
    } else {
        ""
    }
}

fn lock_check(path: &Path) -> CheckItem {
    match fs::inspect_lock(path) {
        Ok(PathState::Absent) => {
            CheckItem::passed("lock", "absent; the server creates and locks it on start")
        }
        Ok(PathState::Present { mode: Some(0o600) }) => CheckItem::passed(
            "lock",
            "present, mode 0600; the server locks it exclusively while running",
        ),
        Ok(PathState::Present { mode: Some(mode) }) => CheckItem::passed(
            "lock",
            format!(
                "present, mode {mode:04o}; the server restricts it to 0600 and locks it on start"
            ),
        ),
        Ok(PathState::Present { mode: None }) => CheckItem::passed(
            "lock",
            "present; the server locks it exclusively while running",
        ),
        Err(error) => CheckItem::failed("lock", error.code(), error.description()),
    }
}

fn subdirectory_check(data_dir: &Path, name: &'static str, directory: &str) -> CheckItem {
    match fs::inspect_subdirectory(data_dir, directory) {
        Ok(PathState::Absent) => CheckItem::passed(
            name,
            format!("{directory}/ is absent; it is created owner-only on first use"),
        ),
        Ok(PathState::Present { mode: Some(mode) }) => CheckItem::passed(
            name,
            format!("{directory}/ is owner-only (mode {mode:04o})"),
        ),
        Ok(PathState::Present { mode: None }) => {
            CheckItem::passed(name, format!("{directory}/ is present"))
        }
        Err(error) => CheckItem::failed(name, error.code(), error.description()),
    }
}

fn headroom_check(data_dir: &Path) -> CheckItem {
    if !data_dir.exists() {
        return CheckItem::passed(
            "disk_headroom",
            "not computed; the data directory does not exist (the data_dir check reports it)",
        );
    }
    let Some(headroom) = uploads::headroom(data_dir) else {
        return CheckItem::passed(
            "disk_headroom",
            "not available on this platform; the 70%/85% pilot thresholds are a Linux-server rule",
        );
    };
    if headroom.total == 0 {
        return CheckItem::passed(
            "disk_headroom",
            "filesystem size is unknown; no threshold can be computed",
        );
    }
    let used = headroom.total.saturating_sub(headroom.available);
    let percent = used.saturating_mul(100) / headroom.total;
    let detail = format!(
        "used {percent}% ({} of {} bytes available); alert at {DISK_ALERT_PERCENT}%, bulk uploads refused with insufficient_storage at {DISK_REFUSE_PERCENT}%",
        headroom.available, headroom.total
    );
    if percent >= DISK_REFUSE_PERCENT {
        CheckItem::passed(
            "disk_headroom",
            format!(
                "{detail}; free space before the pilot because new bulk uploads will be refused"
            ),
        )
    } else if percent >= DISK_ALERT_PERCENT {
        CheckItem::passed(
            "disk_headroom",
            format!("{detail}; above the alert threshold"),
        )
    } else {
        CheckItem::passed("disk_headroom", detail)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn private_tempdir() -> tempfile::TempDir {
        let directory = tempfile::tempdir().expect("temp dir");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700))
                .expect("chmod temp dir");
        }
        directory
    }

    fn config_text(data_dir: &Path) -> String {
        format!(
            "[server]\nlisten = \"127.0.0.1:8787\"\ndata_dir = '{}'\n[auth]\nissuer = \"https://id.example.test\"\nclient_id = \"postquay-client\"\n",
            data_dir.display()
        )
    }

    fn write_config(directory: &Path, data_dir: &Path) -> std::path::PathBuf {
        let path = directory.join("server.toml");
        std::fs::write(&path, config_text(data_dir)).expect("write config");
        path
    }

    #[test]
    fn accepts_a_valid_configuration_without_creating_anything() {
        let directory = private_tempdir();
        let config = write_config(directory.path(), directory.path());
        let report = build(&config);
        assert!(report.ok(), "{report:?}");
        assert_eq!(report.exit_code(), 0);
        let names: Vec<&str> = report.checks.iter().map(|check| check.name).collect();
        for expected in [
            "config",
            "data_dir",
            "database",
            "lock",
            "files_dir",
            "stage_dir",
            "maintenance_dir",
            "disk_headroom",
        ] {
            assert!(names.contains(&expected), "missing {expected}: {names:?}");
        }
        assert!(!directory.path().join(fs::LOCK_FILE).exists());
        assert!(!directory.path().join(fs::DATABASE_FILE).exists());
    }

    #[test]
    fn an_invalid_configuration_exits_two_and_stops_checking() {
        let directory = private_tempdir();
        let path = directory.path().join("bad.toml");
        std::fs::write(&path, "[server]\ndata_dir = 'relative/path'\n").expect("write");
        let report = build(&path);
        assert!(!report.ok());
        assert_eq!(report.exit_code(), 2);
        assert_eq!(report.checks.len(), 1);
        assert_eq!(report.checks[0].name, "config");
        assert_eq!(report.checks[0].code, Some("invalid_config"));
    }

    #[test]
    fn a_missing_data_directory_is_a_data_failure_and_is_not_created() {
        let directory = private_tempdir();
        let absent = directory.path().join("absent");
        let config = write_config(directory.path(), &absent);
        let report = build(&config);
        assert!(!report.ok());
        assert_eq!(report.exit_code(), 1);
        let data_dir = report
            .checks
            .iter()
            .find(|check| check.name == "data_dir")
            .expect("data_dir check");
        assert_eq!(data_dir.code, Some("data_dir_missing"));
        assert!(!absent.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_group_readable_state_directory_is_a_data_failure() {
        use std::os::unix::fs::PermissionsExt;
        let directory = private_tempdir();
        let stage = directory.path().join("stage");
        std::fs::create_dir(&stage).expect("stage");
        std::fs::set_permissions(&stage, std::fs::Permissions::from_mode(0o750)).expect("chmod");
        let config = write_config(directory.path(), directory.path());
        let report = build(&config);
        assert!(!report.ok());
        assert_eq!(report.exit_code(), 1);
        let stage_check = report
            .checks
            .iter()
            .find(|check| check.name == "stage_dir")
            .expect("stage check");
        assert_eq!(stage_check.code, Some("insecure_data_dir"));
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
    fn a_newer_schema_is_refused_and_not_modified() {
        let directory = private_tempdir();
        let database = directory.path().join(fs::DATABASE_FILE);
        let connection = rusqlite::Connection::open(&database).expect("open");
        connection
            .execute_batch("PRAGMA user_version = 99; PRAGMA application_id = 1347507030;")
            .expect("newer schema");
        drop(connection);
        let config = write_config(directory.path(), directory.path());
        let report = build(&config);
        assert!(!report.ok());
        assert_eq!(report.exit_code(), 1);
        let database_check = report
            .checks
            .iter()
            .find(|check| check.name == "database")
            .expect("database check");
        assert_eq!(database_check.code, Some("unsupported_schema"));
        let connection = rusqlite::Connection::open(&database).expect("reopen");
        let version: i64 = connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .expect("version");
        assert_eq!(version, 99);
    }

    #[test]
    fn a_foreign_database_is_refused() {
        let directory = private_tempdir();
        let database = directory.path().join(fs::DATABASE_FILE);
        let connection = rusqlite::Connection::open(&database).expect("open");
        connection
            .execute_batch("PRAGMA user_version = 3; PRAGMA application_id = 1234;")
            .expect("foreign");
        drop(connection);
        let config = write_config(directory.path(), directory.path());
        let report = build(&config);
        let database_check = report
            .checks
            .iter()
            .find(|check| check.name == "database")
            .expect("database check");
        assert_eq!(database_check.code, Some("foreign_database"));
    }

    #[test]
    fn the_json_report_has_the_documented_shape() {
        let directory = private_tempdir();
        let config = write_config(directory.path(), directory.path());
        let report = build(&config);
        let value = report.to_json();
        assert_eq!(value["ok"].as_bool(), Some(true));
        let checks = value["checks"].as_array().expect("checks array");
        assert_eq!(checks.len(), 8);
        for check in checks {
            assert!(check["name"].as_str().is_some());
            assert!(check["ok"].as_bool().is_some());
            assert!(check["detail"].as_str().is_some());
        }
        assert!(
            !value.to_string().contains("\"code\""),
            "passing checks carry no code"
        );
    }
}

#[cfg(test)]
mod wal_tests {
    use super::*;

    fn private_tempdir() -> tempfile::TempDir {
        let directory = tempfile::tempdir().expect("temp dir");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700))
                .expect("chmod temp dir");
        }
        directory
    }

    #[test]
    fn a_present_wal_is_reported_as_a_header_only_version() {
        let directory = private_tempdir();
        let database = directory.path().join(fs::DATABASE_FILE);
        let connection = rusqlite::Connection::open(&database).expect("open");
        connection
            .execute_batch("PRAGMA user_version = 7; PRAGMA application_id = 1347507030;")
            .expect("pragmas");
        drop(connection);
        std::fs::write(directory.path().join("server.sqlite3-wal"), b"synthetic").expect("wal");
        let config = directory.path().join("server.toml");
        std::fs::write(
            &config,
            format!(
                "[server]\nlisten = \"127.0.0.1:8787\"\ndata_dir = '{}'\n[auth]\nissuer = \"https://id.example.test\"\nclient_id = \"postquay-client\"\n",
                directory.path().display()
            ),
        )
        .expect("write config");
        let report = build(&config);
        let database_check = report
            .checks
            .iter()
            .find(|check| check.name == "database")
            .expect("database check");
        assert!(database_check.ok);
        assert!(
            database_check.detail.contains("server.sqlite3-wal"),
            "detail: {}",
            database_check.detail
        );
    }
}
