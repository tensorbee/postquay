//! F-059 client diagnostic acceptance: the real `postquay doctor` binary against
//! disposable synthetic state. No credential, identity provider, server or real
//! host is contacted. Every journal row is synthetic and disposable.

#[path = "support/scratch.rs"]
mod scratch;

use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};
use uuid::Uuid;

const BODY_MARKER: &str = "PQ-DOCTOR-BODY-MARKER-7f3a";
const SUBJECT_MARKER: &str = "PQ-DOCTOR-SUBJECT-MARKER-91bc";
const ATTACHMENT_MARKER: &str = "PQ-DOCTOR-ATTACHMENT-MARKER-4d2e";
const LAUNCHER_MARKER: &str = "PQ-DOCTOR-LAUNCHER-MARKER-c05f";
const TOKEN_MARKER: &str = "PQ-DOCTOR-TOKEN-MARKER-a17b";
const PROFILE_NAME_MARKER: &str = "PQ-DOCTOR-PROFILE-MARKER-33aa";
const CHANNEL_NAME_MARKER: &str = "PQ-DOCTOR-CHANNEL-MARKER-58ce";
const AGENT_NAME_MARKER: &str = "PQ-DOCTOR-AGENT-MARKER-6b91";

fn home() -> TempHome {
    TempHome::new()
}

/// Removes the disposable home, journal and bundles on success and failure.
struct TempHome {
    path: PathBuf,
}

impl TempHome {
    fn new() -> Self {
        let id = Uuid::new_v4().to_string();
        let path = scratch::dir(format!("pq-doctor-{}-{}", std::process::id(), &id[..8]));
        Self { path }
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

impl std::ops::Deref for TempHome {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.path
    }
}

impl AsRef<Path> for TempHome {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

fn private_home(home: &Path) {
    fs::create_dir_all(home).expect("home");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(home, fs::Permissions::from_mode(0o700)).expect("chmod");
    }
}

fn command(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_postquay"));
    command.env("POSTQUAY_HOME", home);
    command
}

fn run(home: &Path, args: &[&str]) -> Output {
    command(home).args(args).output().expect("run postquay")
}

fn run_with_env(home: &Path, args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut command = command(home);
    command.args(args);
    for (name, value) in envs {
        command.env(name, value);
    }
    command.output().expect("run postquay")
}

fn envelope(output: &Output) -> Value {
    let stdout = String::from_utf8(output.stdout.clone()).expect("stdout is UTF-8");
    serde_json::from_str(stdout.trim())
        .unwrap_or_else(|error| panic!("invalid envelope {stdout:?}: {error}"))
}

struct ServiceGuard {
    child: Child,
    home: PathBuf,
}

impl ServiceGuard {
    fn start(home: &Path) -> Self {
        let child = command(home)
            .args(["service", "start"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn service");
        let guard = Self {
            child,
            home: home.to_path_buf(),
        };
        guard.wait_ready();
        guard
    }

    fn wait_ready(&self) {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let output = run(&self.home, &["service", "status"]);
            if envelope(&output)["data"]["state"].as_str() == Some("running") {
                return;
            }
            if Instant::now() >= deadline {
                panic!("service did not become ready");
            }
            sleep(Duration::from_millis(25));
        }
    }

    fn stop(mut self) {
        let _ = run(&self.home, &["service", "stop"]);
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if Instant::now() < deadline => sleep(Duration::from_millis(25)),
                _ => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    return;
                }
            }
        }
    }
}

impl Drop for ServiceGuard {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = run(&self.home, &["service", "stop"]);
            let deadline = Instant::now() + Duration::from_secs(60);
            loop {
                match self.child.try_wait() {
                    Ok(Some(_)) => return,
                    Ok(None) if Instant::now() < deadline => sleep(Duration::from_millis(25)),
                    _ => {
                        let _ = self.child.kill();
                        let _ = self.child.wait();
                        return;
                    }
                }
            }
        }
    }
}

fn sha256_file(path: &Path) -> String {
    let mut hasher = Sha256::new();
    hasher.update(fs::read(path).expect("read file"));
    format!("{:x}", hasher.finalize())
}

fn user_version(path: &Path) -> i64 {
    let connection = open_db(path);
    connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("user_version")
}

fn count(connection: &rusqlite::Connection, table: &str) -> i64 {
    connection
        .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .expect("row count")
}

fn check<'a>(report: &'a Value, name: &str) -> &'a Value {
    report["data"]["checks"]
        .as_array()
        .expect("checks")
        .iter()
        .find(|check| check["name"].as_str() == Some(name))
        .unwrap_or_else(|| panic!("check {name} missing in {report}"))
}

#[test]
fn doctor_reports_a_healthy_install_without_writing() {
    let home = home();
    private_home(&home);
    ServiceGuard::start(&home).stop();

    let journal = home.join("journal.sqlite");
    let before_digest = sha256_file(&journal);
    let before_version = user_version(&journal);
    let connection = open_db(&journal);
    let before_profiles = count(&connection, "profiles");
    let before_channels = count(&connection, "channels");
    drop(connection);

    let output = run(&home, &["doctor", "--json"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let value = envelope(&output);
    assert_eq!(value["ok"].as_bool(), Some(true));
    assert_eq!(value["data"]["ok"].as_bool(), Some(true));
    assert_eq!(value["data"]["status"].as_str(), Some("ok"));
    assert_eq!(value["data"]["version"].as_str(), Some("0.1.0"));
    assert_eq!(value["data"]["schema_version"].as_i64(), Some(29));
    assert_eq!(value["data"]["protocol_major"].as_u64(), Some(1));
    assert!(
        value["data"]["target"]
            .as_str()
            .is_some_and(|target| !target.is_empty())
    );
    for name in [
        "binary", "install", "state", "journal", "service", "profiles", "channels", "disk",
        "login", "updates",
    ] {
        assert!(check(&value, name).is_object(), "{name} missing");
    }
    assert_eq!(check(&value, "journal")["status"].as_str(), Some("ok"));
    assert!(
        check(&value, "journal")["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("schema 29") && detail.contains("quick_check ok"))
    );
    assert_eq!(check(&value, "service")["status"].as_str(), Some("ok"));
    assert!(
        check(&value, "service")["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("stopped"))
    );
    assert_eq!(
        check(&value, "install")["detail"].as_str(),
        Some("source install (no managed install record)")
    );
    assert!(
        check(&value, "profiles")["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("connected 0"))
    );

    // Read-only proof: the journal bytes, version and row counts are unchanged.
    assert_eq!(sha256_file(&journal), before_digest);
    assert_eq!(user_version(&journal), before_version);
    let connection = open_db(&journal);
    assert_eq!(count(&connection, "profiles"), before_profiles);
    assert_eq!(count(&connection, "channels"), before_channels);
    drop(connection);

    // No local path leaks into the output.
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stdout.contains(home.to_str().unwrap()));
    assert!(!stderr.contains(home.to_str().unwrap()));
}

#[test]
fn doctor_treats_a_missing_state_directory_as_a_fresh_install() {
    let home = home();
    assert!(!home.exists());
    let output = run(&home, &["doctor", "--json"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let value = envelope(&output);
    assert_eq!(value["data"]["status"].as_str(), Some("ok"));
    assert_eq!(
        check(&value, "state")["detail"].as_str(),
        Some("absent (fresh install)")
    );
    assert_eq!(
        check(&value, "journal")["detail"].as_str(),
        Some("absent (fresh install)")
    );
    assert!(
        check(&value, "channels")["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("queued 0"))
    );
    assert!(
        !home.exists(),
        "the doctor must not create the state directory"
    );
}

/// An update leaves its notes there before the service ever ran, and the next
/// update asks the doctor whether the new release works.
#[test]
fn doctor_accepts_a_computer_that_was_only_updated() {
    let home = home();
    std::fs::create_dir_all(home.join("updates")).expect("updates");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let private = std::fs::Permissions::from_mode(0o700);
        std::fs::set_permissions(&home, private).expect("private");
    }
    std::fs::write(home.join("updates/health.json"), "{}").expect("health");
    let output = run(&home, &["doctor", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    // Asked to pause before its first start.
    for command in ["pause", "resume", "stop"] {
        let _ = run(&home, &["service", command]);
        let output = run(&home, &["doctor", "--json"]);
        assert_eq!(output.status.code(), Some(0), "{command}: {output:?}");
    }
    assert!(home.join("lifecycle.json").exists());
    // The service makes this folder, so its journal was lost.
    std::fs::create_dir(home.join("spool")).expect("spool");
    let output = run(&home, &["doctor", "--json"]);
    assert_eq!(output.status.code(), Some(3), "{output:?}");
}

#[test]
fn doctor_exit_codes_follow_the_documented_contract() {
    let home = home();
    private_home(&home);

    let unknown = run(&home, &["doctor", "--bogus"]);
    assert_eq!(unknown.status.code(), Some(2));
    assert_eq!(
        envelope(&unknown)["error"]["code"].as_str(),
        Some("unsupported_command")
    );

    for args in [
        vec!["doctor", "--json", "--json"],
        vec!["doctor", "--require-service", "--require-service"],
        vec!["doctor", "--bundle", "a", "--bundle", "b"],
        vec!["doctor", "--bundle"],
    ] {
        let output = run(&home, &args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert_eq!(
            envelope(&output)["error"]["code"].as_str(),
            Some("invalid_request"),
            "{args:?}"
        );
    }

    // A missing journal in an existing state directory is exit 3 without a
    // bundle, and a reported failure with a bundle.
    let missing = run(&home, &["doctor", "--json"]);
    assert_eq!(missing.status.code(), Some(3));
    assert_eq!(
        envelope(&missing)["error"]["code"].as_str(),
        Some("not_found")
    );

    let bundle = home.join("diagnostics.json");
    let bundled = run(
        &home,
        &["doctor", "--json", "--bundle", bundle.to_str().unwrap()],
    );
    assert_eq!(bundled.status.code(), Some(4));
    let value = envelope(&bundled);
    assert_eq!(value["data"]["status"].as_str(), Some("fail"));
    assert_eq!(check(&value, "journal")["code"].as_str(), Some("not_found"));
    let stored: Value =
        serde_json::from_slice(&fs::read(&bundle).expect("bundle")).expect("bundle JSON");
    assert_eq!(stored, value);

    // An existing bundle target or a symlink is invalid_path.
    let existing = home.join("existing.json");
    fs::write(&existing, b"{}").expect("existing");
    let refused = run(
        &home,
        &["doctor", "--json", "--bundle", existing.to_str().unwrap()],
    );
    assert_eq!(refused.status.code(), Some(2));
    assert_eq!(
        envelope(&refused)["error"]["code"].as_str(),
        Some("invalid_path")
    );
    #[cfg(unix)]
    {
        let target = home.join("target.json");
        fs::write(&target, b"{}").expect("target");
        let link = home.join("link.json");
        std::os::unix::fs::symlink(&target, &link).expect("symlink");
        let refused = run(
            &home,
            &["doctor", "--json", "--bundle", link.to_str().unwrap()],
        );
        assert_eq!(refused.status.code(), Some(2));
        assert_eq!(
            envelope(&refused)["error"]["code"].as_str(),
            Some("invalid_path")
        );
    }

    // --require-service makes a stopped service a failure once local state
    // exists.
    let ready_home = self::home();
    private_home(&ready_home);
    ServiceGuard::start(&ready_home).stop();
    let required = run(&ready_home, &["doctor", "--json", "--require-service"]);
    assert_eq!(required.status.code(), Some(4));
    assert_eq!(
        check(&envelope(&required), "service")["code"].as_str(),
        Some("service_unavailable")
    );
}

#[test]
fn doctor_reports_older_and_newer_schemas_without_migrating() {
    let home = home();
    private_home(&home);
    ServiceGuard::start(&home).stop();
    let journal = home.join("journal.sqlite");

    {
        let connection = open_db(&journal);
        connection
            .pragma_update(None, "user_version", 19)
            .expect("set user_version");
    }
    let older = run(&home, &["doctor", "--json"]);
    assert_eq!(
        older.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&older.stdout)
    );
    let value = envelope(&older);
    assert_eq!(value["data"]["status"].as_str(), Some("warn"));
    assert_eq!(
        check(&value, "journal")["code"].as_str(),
        Some("unsupported_schema")
    );
    assert_eq!(user_version(&journal), 19, "the doctor must never migrate");

    {
        let connection = open_db(&journal);
        connection
            .pragma_update(None, "user_version", 999)
            .expect("set user_version");
    }
    let newer = run(&home, &["doctor", "--json"]);
    assert_eq!(newer.status.code(), Some(2));
    assert_eq!(
        envelope(&newer)["error"]["code"].as_str(),
        Some("schema_newer")
    );
    assert_eq!(user_version(&journal), 999);
}

/// Seed a synthetic journal with unique markers in every place a diagnostic
/// could accidentally copy: names, bodies, subjects, attachment names, a
/// launcher, a credential reference, staged payloads and a cache path.
fn seed_marked_journal(home: &Path) {
    let journal = home.join("journal.sqlite");
    let connection = rusqlite::Connection::open(&journal).expect("journal");
    connection
        .busy_timeout(Duration::from_secs(5))
        .expect("busy timeout");
    let channel_id = Uuid::new_v4().to_string();
    let agent_id = Uuid::new_v4().to_string();
    let binding_id = Uuid::new_v4().to_string();
    let message_id = Uuid::new_v4().to_string();
    let operation_id = Uuid::new_v4().to_string();
    let spool_id = Uuid::new_v4().to_string();
    let profile_id = Uuid::new_v4().to_string();
    let manifest_path = env!("CARGO_MANIFEST_DIR");
    let launcher_path = format!("{manifest_path}/{LAUNCHER_MARKER}");
    let cache_path = format!("{manifest_path}/cache/{ATTACHMENT_MARKER}");
    let digest = "0".repeat(64);
    let timestamp = "2026-12-20T00:00:00Z";

    connection
        .execute(
            "INSERT INTO profiles (profile_id, name, origin, organisation_id, organisation_name,
                 subject, account_id, device_id, credential_ref, desired_state, observed_state,
                 last_error, created_at, updated_at)
             VALUES (?1, ?2, 'https://issuer.example.test', NULL, NULL, ?3, 'account', 'device',
                 ?4, 'signed_in', 'reauth_required', NULL, ?5, ?5)",
            rusqlite::params![
                profile_id,
                PROFILE_NAME_MARKER,
                SUBJECT_MARKER,
                TOKEN_MARKER,
                timestamp
            ],
        )
        .expect("profile");
    connection
        .execute(
            "INSERT INTO channels (channel_id, generation, name, desired_state, observed_state,
                 policy_revision, last_error, created_at, updated_at, profile_id)
             VALUES (?1, 1, ?2, 'running', 'stopped', 0, NULL, ?3, ?3, ?4)",
            rusqlite::params![channel_id, CHANNEL_NAME_MARKER, timestamp, profile_id],
        )
        .expect("channel");
    connection
        .execute(
            "INSERT INTO agents (agent_id, display_name, created_at) VALUES (?1, ?2, ?3)",
            rusqlite::params![agent_id, AGENT_NAME_MARKER, timestamp],
        )
        .expect("agent");
    connection
        .execute(
            "INSERT INTO memberships (channel_id, agent_id, display_name, joined_at, origin)
             VALUES (?1, ?2, ?3, ?4, 'local')",
            rusqlite::params![channel_id, agent_id, AGENT_NAME_MARKER, timestamp],
        )
        .expect("membership");
    connection
        .execute(
            "INSERT INTO bindings (binding_id, channel_id, agent_id, canonical_root, enabled, created_at)
             VALUES (?1, ?2, ?3, ?4, 1, ?5)",
            rusqlite::params![binding_id, channel_id, agent_id, manifest_path, timestamp],
        )
        .expect("binding");
    connection
        .execute(
            "INSERT INTO messages (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                 recipient_agent_id, kind, requires_response, subject, body, manifest_digest,
                 created_at)
             VALUES (?1, ?2, ?2, NULL, ?3, NULL, 'question', 1, ?4, ?5, NULL, ?6)",
            rusqlite::params![
                channel_id,
                message_id,
                agent_id,
                SUBJECT_MARKER,
                BODY_MARKER,
                timestamp
            ],
        )
        .expect("message");
    connection
        .execute(
            "INSERT INTO spool_files (spool_id, channel_id, profile_id, name, size_bytes, sha256,
                 state, created_at, staged_at)
             VALUES (?1, ?2, ?3, ?4, 12, ?5, 'staged', ?6, ?6)",
            rusqlite::params![
                spool_id,
                channel_id,
                profile_id,
                ATTACHMENT_MARKER,
                digest,
                timestamp
            ],
        )
        .expect("spool");
    connection
        .execute(
            "INSERT INTO message_attachments (channel_id, message_id, attachment_index, origin,
                 name, size_bytes, sha256, spool_id, blob_id, cache_path, verification_state,
                 error, verified_at, created_at)
             VALUES (?1, ?2, 1, 'local', ?3, 12, ?4, ?5, NULL, ?6, 'verified', NULL, ?7, ?7)",
            rusqlite::params![
                channel_id,
                message_id,
                ATTACHMENT_MARKER,
                digest,
                spool_id,
                cache_path,
                timestamp
            ],
        )
        .expect("attachment");
    connection
        .execute(
            "INSERT INTO held_drafts (channel_id, sender_agent_id, operation_id, message_id,
                 generation, digest, payload, reason, held_at)
             VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6, 'profile_logged_out', ?7)",
            rusqlite::params![
                channel_id,
                agent_id,
                operation_id,
                message_id,
                digest,
                format!("{{\"body\":\"{BODY_MARKER}\"}}"),
                timestamp
            ],
        )
        .expect("held draft");
    connection
        .execute(
            "INSERT INTO outbox (channel_id, sender_agent_id, operation_id, message_id, generation,
                 digest, staged_files, state, allow_queue, queued_at, expires_at, payload,
                 created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6, 'queued', 1, ?7, ?7, ?8, ?7, ?7)",
            rusqlite::params![
                channel_id,
                agent_id,
                operation_id,
                message_id,
                digest,
                format!("[\"{ATTACHMENT_MARKER}\"]"),
                timestamp,
                format!("{{\"body\":\"{BODY_MARKER}\"}}")
            ],
        )
        .expect("outbox");
    connection
        .execute(
            "INSERT INTO wake_settings (binding_id, channel_id, agent_id, enabled, host,
                 launcher_program, launcher_args_json, coalesce_seconds, rate_limit_per_hour,
                 max_runtime_seconds, verified_at, last_wake_at, updated_at)
             VALUES (?1, ?2, ?3, 1, 'codex', ?4, '[]', 60, 6, 300, NULL, NULL, ?5)",
            rusqlite::params![binding_id, channel_id, agent_id, launcher_path, timestamp],
        )
        .expect("wake settings");
    connection
        .execute(
            "INSERT INTO sync_quarantine (channel_id, sender_agent_id, operation_id, message_id,
                 generation, digest, payload, staged_files, source_state, original_reason,
                 reason, quarantined_at)
             VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6, '[]', 'queued', 'profile_logged_out',
                 'channel_purged', ?7)",
            rusqlite::params![
                channel_id,
                agent_id,
                operation_id,
                message_id,
                digest,
                format!("{{\"body\":\"{BODY_MARKER}\"}}"),
                timestamp
            ],
        )
        .expect("quarantine");

    // A synthetic cache and spool file whose names carry the attachment marker;
    // the doctor reports byte counts only.
    fs::create_dir_all(home.join("cache").join("attachments")).expect("cache dir");
    fs::write(
        home.join("cache")
            .join("attachments")
            .join(ATTACHMENT_MARKER),
        b"synthetic",
    )
    .expect("cache file");
    fs::create_dir_all(home.join("spool")).expect("spool dir");
    fs::write(home.join("spool").join(spool_id), b"synthetic").expect("spool file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(home.join("cache"), fs::Permissions::from_mode(0o700)).expect("chmod");
        fs::set_permissions(home.join("spool"), fs::Permissions::from_mode(0o700)).expect("chmod");
    }
}

fn assert_no_marker(haystack: &str, marker: &str, where_: &str) {
    assert!(
        !haystack.contains(marker),
        "{where_} leaked the marker {marker:?}"
    );
}

#[test]
fn doctor_redacts_credentials_content_and_paths() {
    let home = home();
    private_home(&home);
    ServiceGuard::start(&home).stop();
    seed_marked_journal(&home);

    let bundle = home.join("diagnostics.json");
    let output = run_with_env(
        &home,
        &["doctor", "--json", "--bundle", bundle.to_str().unwrap()],
        &[
            ("POSTQUAY_DOCTOR_TOKEN", TOKEN_MARKER),
            ("POSTQUAY_DOCTOR_BODY", BODY_MARKER),
        ],
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "{} {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let mut bundle_bytes = Vec::new();
    fs::File::open(&bundle)
        .expect("bundle")
        .read_to_end(&mut bundle_bytes)
        .expect("read bundle");
    let stored = String::from_utf8(bundle_bytes).expect("bundle is UTF-8");

    for marker in [
        BODY_MARKER,
        SUBJECT_MARKER,
        ATTACHMENT_MARKER,
        LAUNCHER_MARKER,
        TOKEN_MARKER,
        PROFILE_NAME_MARKER,
        CHANNEL_NAME_MARKER,
        AGENT_NAME_MARKER,
        env!("CARGO_MANIFEST_DIR"),
    ] {
        assert_no_marker(&stdout, marker, "stdout");
        assert_no_marker(&stderr, marker, "stderr");
        assert_no_marker(&stored, marker, "the bundle");
    }
    assert!(!stdout.contains(home.to_str().unwrap()));
    assert!(!stored.contains(home.to_str().unwrap()));

    // The counts and state words are still present, without names.
    let value = envelope(&output);
    assert!(check(&value, "profiles")["detail"].as_str().is_some());
    assert!(
        check(&value, "profiles")["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("reauth_required 1"))
    );
    assert_eq!(check(&value, "login")["status"].as_str(), Some("warn"));
    assert_eq!(
        check(&value, "login")["code"].as_str(),
        Some("reauth_required")
    );
    assert!(
        check(&value, "channels")["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("queued 1")
                && detail.contains("held 1")
                && detail.contains("quarantined 1")
                && detail.contains("stopped 1"))
    );
    assert!(
        check(&value, "state")["detail"]
            .as_str()
            .is_some_and(
                |detail| detail.contains("spool present") && detail.contains("cache present")
            )
    );
    assert_eq!(
        stored.trim(),
        stdout.trim(),
        "the bundle is the printed envelope"
    );
}

#[cfg(unix)]
#[test]
fn doctor_bundle_is_owner_only() {
    use std::os::unix::fs::PermissionsExt;
    let home = home();
    private_home(&home);
    ServiceGuard::start(&home).stop();
    let bundle = home.join("diagnostics.json");
    let output = run(
        &home,
        &["doctor", "--json", "--bundle", bundle.to_str().unwrap()],
    );
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        fs::metadata(&bundle).expect("bundle").permissions().mode() & 0o777,
        0o600
    );
}

#[test]
fn doctor_reports_stopped_service_as_informational() {
    let home = home();
    private_home(&home);
    let guard = ServiceGuard::start(&home);
    let running = run(&home, &["doctor", "--json"]);
    assert_eq!(running.status.code(), Some(0));
    let value = envelope(&running);
    assert!(check(&value, "service")["detail"].as_str().is_some());
    assert!(
        check(&value, "service")["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("running"))
    );
    guard.stop();

    let stopped = run(&home, &["doctor", "--json"]);
    assert_eq!(stopped.status.code(), Some(0));
    let value = envelope(&stopped);
    assert_eq!(check(&value, "service")["status"].as_str(), Some("ok"));
    assert!(
        check(&value, "service")["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("stopped") && detail.contains("informational"))
    );
}

#[allow(dead_code)]
fn open_db(path: impl AsRef<std::path::Path>) -> rusqlite::Connection {
    let connection = rusqlite::Connection::open(path).expect("open database");
    connection
        .busy_timeout(std::time::Duration::from_secs(5))
        .expect("set busy timeout");
    connection
}
