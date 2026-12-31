//! F-062 self-update checks, refusals, lock contention and rollback guards.
//!
//! Every key, mirror, archive and temporary home lives in a temporary
//! directory. `ssh-keygen` generates a disposable Ed25519 key; no network is
//! contacted and no production key is used or committed. The two signed
//! releases contain the same real `postquay` binary bytes with different signed
//! manifests; the install record and the active binary SHA-256 are asserted
//! against each manifest (S11-R4).

#![cfg(unix)]

#[path = "support/scratch.rs"]
mod scratch;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};
use uuid::Uuid;

fn target() -> &'static str {
    env!("POSTQUAY_TARGET")
}

fn temp_home() -> TempHome {
    TempHome::new("pq-update")
}

/// Removes the disposable home, mirror and key on success and failure.
struct TempHome {
    path: PathBuf,
}

impl TempHome {
    fn new(prefix: &str) -> Self {
        let id = Uuid::new_v4().to_string();
        let path = scratch::dir(format!("{prefix}-{}-{}", std::process::id(), &id[..8]));
        fs::create_dir_all(&path).expect("temp home");
        Self { path }
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        stop_any_service(&self.path);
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

fn install_script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("packaging/install.sh")
}

fn install_root(home: &Path) -> PathBuf {
    home.join(".local/share/postquay")
}

fn state_dir(home: &Path) -> PathBuf {
    home.join("state")
}

fn keypair(directory: &Path) -> (PathBuf, PathBuf) {
    let private = directory.join(format!("key-{}", Uuid::new_v4()));
    let status = Command::new("ssh-keygen")
        .args(["-t", "ed25519", "-N", "", "-C", "postquay-test", "-f"])
        .arg(&private)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .status()
        .expect("run ssh-keygen");
    assert!(status.success(), "ssh-keygen must create a disposable key");
    let public = PathBuf::from(format!("{}.pub", private.display()));
    assert!(public.is_file());
    (private, public)
}

fn build_release(
    out: &Path,
    version: &str,
    release_seq: u64,
    binary: &Path,
    key: &Path,
    expires_at: &str,
) {
    build_release_with_key_id(
        out,
        version,
        release_seq,
        binary,
        key,
        "test-key",
        expires_at,
    );
}

#[allow(clippy::too_many_arguments)]
fn build_release_with_key_id(
    out: &Path,
    version: &str,
    release_seq: u64,
    binary: &Path,
    key: &Path,
    key_id: &str,
    expires_at: &str,
) {
    build_release_for_schema(
        out,
        version,
        release_seq,
        binary,
        key,
        key_id,
        expires_at,
        "32",
    );
}

#[allow(clippy::too_many_arguments)]
fn build_release_for_schema(
    out: &Path,
    version: &str,
    release_seq: u64,
    binary: &Path,
    key: &Path,
    key_id: &str,
    expires_at: &str,
    schema_max: &str,
) {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/release.py");
    let output = Command::new("python3")
        .arg(&script)
        .args(["build", "--target", target(), "--version", version, "--out"])
        .arg(out)
        .args(["--binary"])
        .arg(binary)
        .args(["--signing-key"])
        .arg(key)
        .args([
            "--key-id",
            key_id,
            "--source-date-epoch",
            "0",
            "--release-seq",
            &release_seq.to_string(),
            "--expires-at",
            expires_at,
            "--local-schema-min",
            "1",
            "--local-schema-max",
            schema_max,
            "--protocol-major",
            "1",
        ])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run scripts/release.py");
    assert!(
        output.status.success(),
        "release script must build the fixture: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn sign_rotation(mirror: &Path, rotation: &Value, key: &Path) {
    let directory = mirror.join(target()).join("stable");
    let rotation_path = directory.join("rotation.json");
    let signature_path = directory.join("rotation.json.sig");
    fs::write(
        &rotation_path,
        serde_json::to_vec(rotation).expect("rotation JSON"),
    )
    .expect("write rotation");
    let status = Command::new("ssh-keygen")
        .args(["-Y", "sign", "-n", "postquay-release", "-f"])
        .arg(key)
        .arg(&rotation_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .status()
        .expect("run ssh-keygen -Y sign");
    assert!(status.success(), "the rotation must be signed");
    assert!(
        signature_path.is_file(),
        "ssh-keygen must write the signature"
    );
}

/// Build 0.1.1 then 0.1.0 so `stable` first points at 0.1.0 while both release
/// directories exist. Promoting 0.1.1 again rebuilds the same deterministic
/// archive and moves `stable` to it.
/// Stage one copy of the real binary for both releases. Debug binaries carry
/// full debuginfo, so a stripped copy keeps the drill inside its time budget;
/// both manifests describe exactly these bytes (S11-R4).
fn release_binary(directory: &Path) -> PathBuf {
    let path = directory.join("release-postquay");
    if !path.is_file() {
        fs::copy(env!("CARGO_BIN_EXE_postquay"), &path).expect("copy the release binary");
        let status = Command::new("strip")
            .arg(&path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("run strip");
        assert!(status.success(), "strip must prepare the release binary");
    }
    path
}

fn build_mirror(directory: &Path, key: &Path, binary: &Path) -> (PathBuf, PathBuf) {
    let mirror = directory.join("mirror");
    build_release(&mirror, "0.1.1", 2, binary, key, "2099-01-01T00:00:00Z");
    build_release(&mirror, "0.1.0", 1, binary, key, "2099-01-01T00:00:00Z");
    (mirror, binary.to_path_buf())
}

fn promote_011(mirror: &Path, key: &Path, binary: &Path) {
    build_release(mirror, "0.1.1", 2, binary, key, "2099-01-01T00:00:00Z");
}

fn install(home: &Path, mirror: &Path, public: &Path) -> Output {
    Command::new("sh")
        .arg(install_script())
        .args([
            "--base-url",
            &format!("file://{}", mirror.display()),
            "--trust-key",
        ])
        .arg(public)
        .args(["--yes", "--path"])
        .env("HOME", home)
        .env_remove("POSTQUAY_HOME")
        .env_remove("XDG_STATE_HOME")
        .env_remove("XDG_CONFIG_HOME")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run packaging/install.sh")
}

fn run_installed(home: &Path, args: &[&str]) -> Output {
    Command::new(install_root(home).join("current/postquay"))
        .args(args)
        .env("POSTQUAY_HOME", state_dir(home))
        // Removing an install looks for its login unit there.
        .env("HOME", home)
        .env_remove("XDG_CONFIG_HOME")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run installed postquay")
}

fn envelope(output: &Output) -> Value {
    let stdout = String::from_utf8(output.stdout.clone()).expect("stdout is UTF-8");
    serde_json::from_str(stdout.trim())
        .unwrap_or_else(|error| panic!("invalid envelope {stdout:?}: {error}"))
}

fn assert_error(output: &Output, code: &str, exit: u8) {
    assert_eq!(output.status.code(), Some(i32::from(exit)), "{output:?}");
    let value = envelope(output);
    assert_eq!(value["ok"].as_bool(), Some(false));
    assert_eq!(value["error"]["code"].as_str(), Some(code), "{value}");
}

struct ServiceGuard {
    child: Child,
    home: PathBuf,
}

impl Drop for ServiceGuard {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        // `self update` / `self rollback` may have replaced `self.child` with a
        // detached `postquay service start`. Stop it and wait for its lock to
        // release before the temp home is removed.
        stop_any_service(&self.home);
    }
}

fn service_lock_free(state: &Path) -> bool {
    let lock_path = state.join("service.lock");
    if !lock_path.exists() {
        return true;
    }
    let Ok(file) = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
    else {
        return true;
    };
    file.try_lock().is_ok()
}

fn stop_any_service(home: &Path) {
    let state = state_dir(home);
    if service_lock_free(&state) {
        return;
    }
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut last_stop = Instant::now() - Duration::from_secs(1);
    loop {
        if last_stop.elapsed() >= Duration::from_millis(250) {
            let _ = Command::new(env!("CARGO_BIN_EXE_postquay"))
                .args(["service", "stop"])
                .env("POSTQUAY_HOME", &state)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            last_stop = Instant::now();
        }
        if service_lock_free(&state) || Instant::now() >= deadline {
            return;
        }
        sleep(Duration::from_millis(25));
    }
}

fn start_service(home: &Path) -> ServiceGuard {
    start_service_with(home, "current")
}

/// The program that `interrupt_an_update` puts in place only stands for one, so
/// the earlier release has to look after what is left there.
fn start_service_with(home: &Path, release: &str) -> ServiceGuard {
    let child = Command::new(install_root(home).join(release).join("postquay"))
        .args(["service", "start"])
        .env("POSTQUAY_HOME", state_dir(home))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn service");
    let guard = ServiceGuard {
        child,
        home: home.to_path_buf(),
    };
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let output = run_installed(home, &["service", "status"]);
        if envelope(&output)["data"]["state"].as_str() == Some("running") {
            return guard;
        }
        if Instant::now() >= deadline {
            panic!("service did not become ready");
        }
        sleep(Duration::from_millis(25));
    }
}

fn stop_service(home: &Path, mut guard: ServiceGuard) {
    stop_any_service(home);
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if guard.child.try_wait().expect("try_wait").is_some()
            && service_lock_free(&state_dir(home))
        {
            return;
        }
        if Instant::now() >= deadline {
            panic!("service did not stop");
        }
        sleep(Duration::from_millis(25));
    }
}

fn ensure_journal(home: &Path) {
    let guard = start_service(home);
    stop_service(home, guard);
    assert!(state_dir(home).join("journal.sqlite").is_file());
}

fn journal_schema(home: &Path) -> i64 {
    rusqlite::Connection::open_with_flags(
        state_dir(home).join("journal.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("open journal")
    .query_row("PRAGMA user_version", [], |row| row.get(0))
    .expect("read journal schema")
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).expect("read JSON")).expect("parse JSON")
}

fn sha256_file(path: &Path) -> String {
    format!("{:x}", Sha256::digest(fs::read(path).expect("read file")))
}

fn prepare(directory: &Path) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
    let (key, public) = keypair(directory);
    let binary = release_binary(directory);
    let (mirror, _) = build_mirror(directory, &key, &binary);
    let output = install(directory, &mirror, &public);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    (key, public, mirror, binary)
}

#[test]
fn check_verifies_metadata_without_writing() {
    let directory = temp_home();
    let (key, _public, mirror, binary) = prepare(&directory);
    promote_011(&mirror, &key, &binary);
    let root = install_root(&directory);
    assert!(
        !root.join("updates").exists(),
        "a check must not create update state"
    );
    let before = fs::read(root.join("install.json")).expect("install record");
    let output = run_installed(&directory, &["self", "update", "--check", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let value = envelope(&output);
    assert_eq!(value["ok"].as_bool(), Some(true), "{value}");
    assert_eq!(value["data"]["current_release"].as_str(), Some("0.1.0"));
    assert_eq!(value["data"]["available_version"].as_str(), Some("0.1.1"));
    assert_eq!(value["data"]["available_release_seq"].as_u64(), Some(2));
    assert_eq!(value["data"]["current"].as_bool(), Some(false));
    assert_eq!(value["data"]["compatible"].as_bool(), Some(true));
    assert!(!root.join("updates").exists(), "a check wrote update state");
    assert_eq!(
        fs::read(root.join("install.json")).expect("install record"),
        before
    );
}

#[test]
fn a_tampered_archive_expired_metadata_and_replay_are_refused() {
    let directory = temp_home();
    let (key, _public, mirror, binary) = prepare(&directory);
    promote_011(&mirror, &key, &binary);
    let root = install_root(&directory);
    let archive = mirror
        .join(target())
        .join("stable")
        .join(format!("postquay-0.1.1-{}.tar.gz", target()));
    let original = fs::read(&archive).expect("read archive");
    fs::write(&archive, vec![b'x'; original.len()]).expect("tamper archive");
    let output = run_installed(&directory, &["self", "update", "--yes", "--json"]);
    assert_error(&output, "release_unverified", 8);
    assert_eq!(
        fs::read_link(root.join("current")).expect("current link"),
        PathBuf::from("releases/0.1.0")
    );
    fs::write(&archive, &original).expect("restore archive");

    build_release(&mirror, "0.1.2", 3, &binary, &key, "2000-01-01T00:00:00Z");
    let output = run_installed(&directory, &["self", "update", "--yes", "--json"]);
    assert_error(&output, "release_expired", 8);
    assert_eq!(
        fs::read_link(root.join("current")).expect("current link"),
        PathBuf::from("releases/0.1.0")
    );

    // A successful update records release_seq 2; an equal sequence with a
    // different version is a replay, not a downgrade.
    promote_011(&mirror, &key, &binary);
    ensure_journal(&directory);
    let output = run_installed(&directory, &["self", "update", "--yes", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    build_release(&mirror, "0.1.9", 2, &binary, &key, "2099-01-01T00:00:00Z");
    let output = run_installed(&directory, &["self", "update", "--yes", "--json"]);
    assert_error(&output, "release_replay", 6);
    assert_eq!(
        fs::read_link(root.join("current")).expect("current link"),
        PathBuf::from("releases/0.1.1")
    );
}

#[test]
fn old_metadata_never_passes_for_being_up_to_date() {
    let directory = temp_home();
    let (key, _public, mirror, binary) = prepare(&directory);
    build_release(&mirror, "0.1.0", 1, &binary, &key, "2000-01-01T00:00:00Z");
    let output = run_installed(&directory, &["self", "update", "--yes", "--json"]);
    assert_error(&output, "release_expired", 8);
}

#[test]
fn doctor_reads_the_record_of_the_installed_release() {
    let directory = temp_home();
    let _ = prepare(&directory);
    ensure_journal(&directory);
    let output = run_installed(&directory, &["doctor", "--json"]);
    let value = envelope(&output);
    assert_eq!(
        value["data"]["release_version"].as_str(),
        Some("0.1.0"),
        "{value}"
    );
    // An update that stopped halfway shows here.
    let updates = install_root(&directory).join("updates");
    fs::create_dir_all(&updates).expect("updates");
    for (pending, detail) in [
        ("{\"phase\":\"replaced\"}", "update phase replaced"),
        ("broken", "update phase unreadable"),
    ] {
        fs::write(updates.join("pending.json"), pending).expect("pending update");
        let output = run_installed(&directory, &["doctor", "--json"]);
        let text = envelope(&output).to_string();
        assert!(text.contains(detail), "{text}");
    }
}

#[test]
fn a_pinned_older_release_needs_allow_downgrade() {
    let directory = temp_home();
    let (key, _public, mirror, binary) = prepare(&directory);
    promote_011(&mirror, &key, &binary);
    ensure_journal(&directory);
    let output = run_installed(&directory, &["self", "update", "--yes", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");

    let output = run_installed(
        &directory,
        &["self", "update", "--version", "0.1.0", "--yes", "--json"],
    );
    assert_error(&output, "downgrade_refused", 2);
    let output = run_installed(
        &directory,
        &[
            "self",
            "update",
            "--version",
            "0.1.0",
            "--allow-downgrade",
            "--yes",
            "--json",
        ],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let value = envelope(&output);
    assert_eq!(value["data"]["outcome"].as_str(), Some("updated"));
    let record = read_json(&install_root(&directory).join("install.json"));
    assert_eq!(record["release_version"].as_str(), Some("0.1.0"));
    let state = read_json(&install_root(&directory).join("updates/state.json"));
    assert_eq!(
        state["last_release_seq"].as_u64(),
        Some(2),
        "a downgrade must not lower the replay floor"
    );
}

#[test]
fn a_second_updater_is_refused_while_the_lock_is_held() {
    let directory = temp_home();
    let (key, _public, mirror, binary) = prepare(&directory);
    promote_011(&mirror, &key, &binary);
    ensure_journal(&directory);
    let root = install_root(&directory);
    fs::create_dir_all(root.join("updates")).expect("updates directory");
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join("updates/update.lock"))
        .expect("open lock");
    lock.try_lock().expect("hold the update lock");
    let output = run_installed(&directory, &["self", "update", "--yes", "--json"]);
    assert_error(&output, "update_in_progress", 6);
    drop(lock);
}

/// C58-OPS-001: an update that is running would put back what an uninstall
/// removed.
#[test]
fn an_uninstall_waits_for_no_update_and_changes_nothing_while_one_runs() {
    let directory = temp_home();
    let _ = prepare(&directory);
    let root = install_root(&directory);
    let path = root.join("updates/update.lock");
    // Without the confirmation nothing is written, not even the lock.
    let _ = fs::remove_file(&path);
    let output = run_installed(&directory, &["uninstall", "--purge-data", "--json"]);
    assert_error(&output, "confirmation_required", 2);
    assert!(!path.exists());

    ensure_journal(&directory);
    let guard = start_service(&directory);
    fs::create_dir_all(root.join("updates")).expect("updates directory");
    let lock = fs::File::create(&path).expect("open lock");
    lock.try_lock().expect("hold the update lock");
    let record = fs::read(root.join("install.json")).expect("record");
    for args in [
        &["uninstall", "--yes", "--json"][..],
        &["uninstall", "--yes", "--purge-data", "--json"],
    ] {
        let output = run_installed(&directory, args);
        assert_error(&output, "update_in_progress", 6);
        assert_eq!(fs::read(root.join("install.json")).expect("kept"), record);
        assert!(root.join("current/postquay").exists());
        assert!(state_dir(&directory).join("journal.sqlite").exists());
        assert!(
            !service_lock_free(&state_dir(&directory)),
            "the service was stopped"
        );
    }
    drop(lock);
    stop_service(&directory, guard);
    let output = run_installed(&directory, &["uninstall", "--yes", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(!root.exists(), "something was left");
}

#[test]
fn a_package_managed_install_refuses_and_never_replaces_the_binary() {
    let directory = temp_home();
    let (key, _public, mirror, binary) = prepare(&directory);
    promote_011(&mirror, &key, &binary);
    let root = install_root(&directory);
    let record_path = root.join("install.json");
    let mut record = read_json(&record_path);
    record["managed_by"] = Value::String("package".to_owned());
    fs::write(&record_path, serde_json::to_vec(&record).unwrap()).expect("write record");
    let before = sha256_file(&root.join("current/postquay"));
    let output = run_installed(&directory, &["self", "update", "--yes", "--json"]);
    assert_error(&output, "package_managed", 2);
    assert_eq!(sha256_file(&root.join("current/postquay")), before);
    assert_eq!(
        fs::read_link(root.join("current")).expect("current link"),
        PathBuf::from("releases/0.1.0")
    );
}

#[test]
fn update_is_a_no_op_when_current_and_rollback_refuses_newer_writes() {
    let directory = temp_home();
    let (key, _public, mirror, binary) = prepare(&directory);
    promote_011(&mirror, &key, &binary);
    ensure_journal(&directory);
    let root = install_root(&directory);
    let output = run_installed(&directory, &["self", "update", "--yes", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let record_before = fs::read(root.join("install.json")).expect("install record");
    let state_before = fs::read(root.join("updates/state.json")).expect("update state");
    let output = run_installed(&directory, &["self", "update", "--yes", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let value = envelope(&output);
    assert_eq!(value["data"]["outcome"].as_str(), Some("current"));
    assert_eq!(
        fs::read(root.join("install.json")).expect("install record"),
        record_before
    );
    assert_eq!(
        fs::read(root.join("updates/state.json")).expect("update state"),
        state_before
    );

    // Simulate a newer write after the update commit.
    let connection = open_db(state_dir(&directory).join("journal.sqlite"));
    connection
        .execute_batch(
            "CREATE TABLE IF NOT EXISTS update_write_probe (id INTEGER PRIMARY KEY, updated_at TEXT);
             INSERT INTO update_write_probe (updated_at) VALUES ('2099-01-01T00:00:00Z');",
        )
        .expect("write a probe row");
    drop(connection);
    let output = run_installed(&directory, &["self", "rollback", "--yes", "--json"]);
    assert_error(&output, "rollback_would_lose_writes", 6);
    assert_eq!(
        fs::read_link(root.join("current")).expect("current link"),
        PathBuf::from("releases/0.1.1")
    );
}

#[test]
fn a_missing_previous_release_is_rollback_unavailable() {
    let directory = temp_home();
    let _ = prepare(&directory);
    let output = run_installed(&directory, &["self", "rollback", "--yes", "--json"]);
    assert_error(&output, "rollback_unavailable", 3);
}

#[test]
fn a_signed_rotation_is_persisted_and_used_for_the_next_release() {
    let directory = temp_home();
    let (old_key, old_public) = keypair(&directory);
    let (new_key, new_public) = keypair(&directory);
    let listed = Command::new("ssh-keygen")
        .arg("-lf")
        .arg(&new_public)
        .output()
        .expect("run ssh-keygen -l");
    let listed = String::from_utf8(listed.stdout).expect("text");
    let new_id = listed.split_whitespace().nth(1).expect("key ID").to_owned();
    let binary = release_binary(&directory);
    let mirror = directory.join("mirror");
    build_release(
        &mirror,
        "0.1.0",
        1,
        &binary,
        &old_key,
        "2099-01-01T00:00:00Z",
    );
    let output = install(&directory, &mirror, &old_public);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    ensure_journal(&directory);

    // The next release is signed by the new key. The rotation is signed by the
    // currently trusted old key, adds the new key and revokes the old one.
    build_release_with_key_id(
        &mirror,
        "0.1.1",
        2,
        &binary,
        &new_key,
        &new_id,
        "2099-01-01T00:00:00Z",
    );
    let rotated = Command::new("python3")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/release.py"))
        .args(["rotate", "--rotation-seq", "1", "--revoke", "test-key"])
        .arg("--signing-key")
        .arg(&old_key)
        .arg("--add-key")
        .arg(&new_public)
        .arg("--out")
        .arg(&mirror)
        .stdin(Stdio::null())
        .output()
        .expect("run release.py rotate");
    assert!(rotated.status.success(), "{rotated:?}");

    // Whoever confirms an update names the version that was shown.
    let named = ["--version", "0.1.1", "--json"];
    let check = run_installed(
        &directory,
        &[&["self", "update", "--check"][..], &named].concat(),
    );
    assert_eq!(check.status.code(), Some(0), "{check:?}");
    let update = run_installed(
        &directory,
        &[&["self", "update", "--yes"][..], &named].concat(),
    );
    assert_eq!(update.status.code(), Some(0), "{update:?}");
    let root = install_root(&directory);
    let record = read_json(&root.join("install.json"));
    assert_eq!(record["release_version"].as_str(), Some("0.1.1"));
    let trust = read_json(&root.join("trust/keys.json"));
    assert_eq!(trust["rotation_seq"].as_u64(), Some(1));
    assert!(
        trust["revoked"]
            .as_array()
            .expect("revoked")
            .iter()
            .any(|key| key.as_str() == Some("test-key")),
        "{trust}"
    );
    assert!(
        trust["keys"]
            .as_array()
            .expect("keys")
            .iter()
            .any(|key| key["key_id"].as_str() == Some(new_id.as_str())),
        "{trust}"
    );
    let state = read_json(&root.join("updates/state.json"));
    assert_eq!(
        state["trust_rotation_seq"].as_u64(),
        Some(1),
        "the applied rotation sequence must be persisted through the commit"
    );
    let status = run_installed(&directory, &["self", "update", "status", "--json"]);
    assert_eq!(status.status.code(), Some(0), "{status:?}");
    let value = envelope(&status);
    assert_eq!(
        value["data"]["trust_rotation_seq"].as_u64(),
        Some(1),
        "{value}"
    );

    // The rotation stays where it is for computers that still need it.
    let check = run_installed(&directory, &["self", "update", "--check", "--json"]);
    assert_eq!(check.status.code(), Some(0), "{check:?}");
    // The new key verifies the next release; the revoked old key is refused.
    build_release_with_key_id(
        &mirror,
        "0.1.2",
        3,
        &binary,
        &new_key,
        &new_id,
        "2099-01-01T00:00:00Z",
    );
    let update = run_installed(&directory, &["self", "update", "--yes", "--json"]);
    assert_eq!(update.status.code(), Some(0), "{update:?}");
    build_release_with_key_id(
        &mirror,
        "0.1.3",
        4,
        &binary,
        &old_key,
        "test-key",
        "2099-01-01T00:00:00Z",
    );
    let refused = run_installed(&directory, &["self", "update", "--yes", "--json"]);
    assert_error(&refused, "release_unverified", 8);
    assert_eq!(
        fs::read_link(root.join("current")).expect("current link"),
        PathBuf::from("releases/0.1.2")
    );
}

/// The file that replaced the key stays on the mirror. It must not stop those
/// who were set up afterwards, or whose installer brought the new key.
#[test]
fn a_computer_that_knows_the_new_key_updates_past_its_rotation() {
    let directory = temp_home();
    let (old_key, old_public) = keypair(&directory);
    let (new_key, new_public) = keypair(&directory);
    let binary = release_binary(&directory);
    let mirror = directory.join("mirror");
    let release = |version, seq| {
        let expires = "2099-01-01T00:00:00Z";
        build_release_with_key_id(&mirror, version, seq, &binary, &new_key, "new-key", expires);
    };
    release("0.1.0", 1);
    let public = |path: &Path| fs::read_to_string(path).expect("key").trim().to_owned();
    let rotation = json!({
        "format_version": 1,
        "rotation_seq": 1,
        "add_keys": [{"key_id": "new-key", "algorithm": "ssh-ed25519",
                      "public_key": public(&new_public)}],
        "revoke_keys": ["test-key"]
    });
    sign_rotation(&mirror, &rotation, &old_key);
    let output = install(&directory, &mirror, &new_public);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    ensure_journal(&directory);
    let trust_path = install_root(&directory).join("trust/keys.json");

    release("0.1.1", 2);
    let update = ["self", "update", "--yes", "--json"];
    let updated = run_installed(&directory, &update);
    assert_eq!(updated.status.code(), Some(0), "{updated:?}");
    let mut trust = read_json(&trust_path);
    assert_eq!(trust["rotation_seq"], 0, "nobody vouched for it: {trust}");
    assert_eq!(trust["revoked"], json!([]));

    // The new installer ran over an installation that knew the old key.
    let old = json!({"key_id": "test-key", "algorithm": "ssh-ed25519",
                     "public_key": public(&old_public), "not_before": null, "not_after": null});
    trust["keys"].as_array_mut().expect("keys").push(old);
    fs::write(&trust_path, trust.to_string()).expect("trust store");
    release("0.1.2", 3);
    let updated = run_installed(&directory, &update);
    assert_eq!(updated.status.code(), Some(0), "{updated:?}");
    let trust = read_json(&trust_path);
    assert_eq!(trust["rotation_seq"], 1, "{trust}");
    assert_eq!(trust["revoked"], json!(["test-key"]));
    assert_eq!(trust["keys"].as_array().expect("keys").len(), 2, "{trust}");
}

/// The mirror holds a signed release under the number of another one.
#[test]
fn an_update_takes_only_the_version_that_was_named() {
    let directory = temp_home();
    let (key, _, mirror, binary) = prepare(&directory);
    let expires = "2099-01-01T00:00:00Z";
    build_release(&mirror, "0.1.2", 3, &binary, &key, expires);
    let releases = mirror.join(target()).join("releases");
    fs::rename(releases.join("0.1.2"), releases.join("0.1.5")).expect("move");
    let named = ["self", "update", "--version", "0.1.5", "--yes", "--json"];
    let refused = run_installed(&directory, &named);
    assert_eq!(envelope(&refused)["error"]["code"], "version_unavailable");
    let current = fs::read_link(install_root(&directory).join("current")).expect("current");
    assert_eq!(current, PathBuf::from("releases/0.1.0"));
}

#[test]
fn an_unmanaged_source_build_refuses_update() {
    let directory = temp_home();
    let output = Command::new(env!("CARGO_BIN_EXE_postquay"))
        .args(["self", "update", "--check", "--json"])
        .env("POSTQUAY_HOME", state_dir(&directory))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run source build");
    assert_error(&output, "invalid_request", 2);
    let output = Command::new(env!("CARGO_BIN_EXE_postquay"))
        .args(["self", "rollback", "--yes", "--json"])
        .env("POSTQUAY_HOME", state_dir(&directory))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run source build");
    assert_error(&output, "invalid_request", 2);
}

/// The old program cannot read a journal that the new one has changed, so the
/// update keeps a copy even though the new one still accepts the old journal.
#[test]
fn an_update_that_may_change_the_journal_copies_it_first() {
    let directory = temp_home();
    let (key, _, mirror, binary) = prepare(&directory);
    ensure_journal(&directory);
    let expires = "2099-01-01T00:00:00Z";
    let next_schema = (journal_schema(&directory) + 1).to_string();
    build_release_for_schema(
        &mirror,
        "0.1.1",
        2,
        &binary,
        &key,
        "test-key",
        expires,
        &next_schema,
    );
    let output = run_installed(&directory, &["self", "update", "--yes", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let value = envelope(&output);
    let snapshot = value["data"]["snapshot_id"].as_str().expect("a copy");
    let index = read_json(&state_dir(&directory).join("snapshots/index.json"));
    assert!(index.to_string().contains(snapshot), "{index}");
}

/// Messages flow again before the update is over. One that arrives then is not
/// in the copy, so going back would lose it.
#[test]
fn a_message_that_arrives_while_an_update_ends_is_not_lost_by_a_rollback() {
    let directory = temp_home();
    let (key, _, mirror, binary) = prepare(&directory);
    let expires = "2099-01-01T00:00:00Z";
    let guard = start_service(&directory);
    let next_schema = (journal_schema(&directory) + 1).to_string();
    build_release_for_schema(
        &mirror,
        "0.1.1",
        2,
        &binary,
        &key,
        "test-key",
        expires,
        &next_schema,
    );
    let lifecycle = state_dir(&directory).join("lifecycle.json");
    let database = state_dir(&directory).join("journal.sqlite");
    let arrival = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(60);
        for paused in [true, false] {
            loop {
                let now = fs::read(&lifecycle)
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                    .and_then(|value| value["paused"].as_bool());
                if now == Some(paused) {
                    break;
                }
                assert!(Instant::now() < deadline, "never paused: {paused}");
                std::thread::yield_now();
            }
        }
        let connection = rusqlite::Connection::open(database).expect("journal");
        connection
            .busy_timeout(Duration::from_secs(10))
            .expect("timeout");
        connection
            .execute_batch(
                "CREATE TABLE update_write_probe (id INTEGER PRIMARY KEY, updated_at TEXT);
                 INSERT INTO update_write_probe (updated_at) VALUES ('2099-01-01T00:00:00Z');",
            )
            .expect("write a probe row");
    });
    let output = run_installed(&directory, &["self", "update", "--yes", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    arrival.join().expect("the arrival");
    let output = run_installed(&directory, &["self", "rollback", "--yes", "--json"]);
    assert_error(&output, "rollback_would_lose_writes", 6);
    stop_service(&directory, guard);
}

/// Kills and reaps a spawned child if a test unwinds before explicit cleanup.
struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn as_mut(&mut self) -> &mut Child {
        self.0.as_mut().expect("child still present")
    }

    fn kill_and_wait(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn wait_with_output(mut self) -> std::io::Result<Output> {
        self.0
            .take()
            .expect("child still present")
            .wait_with_output()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.kill_and_wait();
    }
}

struct SentinelFile(PathBuf);

impl Drop for SentinelFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// `service start` can finish an interrupted update. The program that did so is
/// the old one, and must hand over to the new one instead of serving.
#[test]
fn a_start_that_finishes_an_update_runs_the_new_program() {
    let directory = temp_home();
    let (key, _, mirror, binary) = prepare(&directory);
    ensure_journal(&directory);
    promote_011(&mirror, &key, &binary);
    let root = install_root(&directory);
    let pending = root.join("updates/pending.json");
    // Hold service.lock deterministically so the updater blocks in
    // stop_service_and_hold right after writing `verified` (TESTB37-004).
    // `updater` is declared after `lock` so unwinding kills and reaps it
    // before `service.lock` is released.
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(state_dir(&directory).join("service.lock"))
        .expect("open service.lock");
    lock.try_lock().expect("hold service.lock");
    let mut updater = ChildGuard::new(
        Command::new(root.join("current/postquay"))
            .args(["self", "update", "--yes", "--json"])
            .env("POSTQUAY_HOME", state_dir(&directory))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn the updater"),
    );
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let phase = fs::read(&pending)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .and_then(|value| value["phase"].as_str().map(str::to_owned));
        if phase.as_deref() == Some("verified") {
            break;
        }
        assert!(
            updater.as_mut().try_wait().expect("try_wait").is_none(),
            "updater exited before verified"
        );
        assert!(Instant::now() < deadline, "the update was never verified");
        sleep(Duration::from_millis(10));
    }
    updater.kill_and_wait();
    drop(lock);
    let current = || fs::read_link(root.join("current")).expect("current link");
    assert_eq!(current(), PathBuf::from("releases/0.1.0"));
    assert_eq!(read_json(&pending)["phase"].as_str(), Some("verified"));
    // As if a running service had been paused for the update.
    let mut journal = read_json(&pending);
    journal["prior_service_state"] = "running".into();
    fs::write(&pending, journal.to_string()).expect("update journal");
    let lifecycle = state_dir(&directory).join("lifecycle.json");
    let paused = r#"{"version":1,"manual_stop":false,"paused":true}"#;
    fs::write(&lifecycle, paused).expect("pause");
    let install = root.join("install.json");
    let mut record = read_json(&install);
    record["trust_store"]["expires_at"] = "2027-01-01T00:00:00Z".into();
    fs::write(&install, record.to_string()).expect("install record");

    let old = root.join("releases/0.1.0/postquay");
    let started = Instant::now();
    let child = Command::new(&old)
        .args(["service", "start"])
        .env("POSTQUAY_HOME", state_dir(&directory))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start the old program");
    let guard = ServiceGuard {
        child,
        home: directory.to_path_buf(),
    };
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let status = run_installed(&directory, &["service", "status"]);
        if envelope(&status)["data"]["state"].as_str() == Some("running") {
            break;
        }
        assert!(Instant::now() < deadline, "the service never started");
        sleep(Duration::from_millis(25));
    }
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "service start recovery deadlocked on its own lock for {:?}",
        started.elapsed()
    );
    assert_eq!(current(), PathBuf::from("releases/0.1.1"));
    assert_eq!(read_json(&pending)["phase"].as_str(), Some("committed"));
    assert_eq!(read_json(&lifecycle)["paused"].as_bool(), Some(false));
    assert_eq!(
        read_json(&install)["trust_store"]["expires_at"],
        "2099-01-01T00:00:00Z"
    );
    let running = Command::new("ps")
        .args(["-ww", "-o", "args=", "-p", &guard.child.id().to_string()])
        .output()
        .expect("run ps");
    let running = String::from_utf8_lossy(&running.stdout).into_owned();
    assert!(running.contains("current/postquay"), "{running}");
    stop_service(&directory, guard);

    // The same when an earlier start had already finished the update.
    let guard = ServiceGuard {
        child: Command::new(&old)
            .args(["service", "start"])
            .env("POSTQUAY_HOME", state_dir(&directory))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start the old program"),
        home: directory.to_path_buf(),
    };
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let status = run_installed(&directory, &["service", "status"]);
        if envelope(&status)["data"]["state"].as_str() == Some("running") {
            break;
        }
        assert!(Instant::now() < deadline, "the service never started");
        sleep(Duration::from_millis(25));
    }
    let running = Command::new("ps")
        .args(["-ww", "-o", "args=", "-p", &guard.child.id().to_string()])
        .output()
        .expect("run ps");
    let running = String::from_utf8_lossy(&running.stdout).into_owned();
    assert!(running.contains("current/postquay"), "{running}");
    stop_service(&directory, guard);
}

/// The installer and `self update` can take turns. Both know which release is
/// here, which one was here before and which numbers were already used.
#[test]
fn the_updater_knows_what_the_installer_did() {
    let directory = temp_home();
    let (key, public, mirror, binary) = prepare(&directory);
    let root = install_root(&directory);
    let expires = "2099-01-01T00:00:00Z";
    ensure_journal(&directory);
    promote_011(&mirror, &key, &binary);
    let output = run_installed(&directory, &["self", "update", "--yes", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    build_release(&mirror, "0.1.2", 3, &binary, &key, expires);
    let output = install(&directory, &mirror, &public);
    assert_eq!(output.status.code(), Some(0), "{output:?}");

    let output = run_installed(
        &directory,
        &["self", "update", "--version", "0.1.1", "--yes", "--json"],
    );
    assert_error(&output, "downgrade_refused", 2);
    let output = run_installed(&directory, &["self", "rollback", "--yes", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let current = || fs::read_link(root.join("current")).expect("current link");
    assert_eq!(current(), PathBuf::from("releases/0.1.1"));

    // The number of the release that was left still belongs to it.
    build_release(&mirror, "0.1.9", 3, &binary, &key, expires);
    let output = install(&directory, &mirror, &public);
    assert_eq!(output.status.code(), Some(6), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("release_replay"));
    let output = run_installed(&directory, &["self", "update", "--yes", "--json"]);
    assert_error(&output, "release_replay", 6);
    // And it can come back.
    build_release(&mirror, "0.1.2", 3, &binary, &key, expires);
    let output = run_installed(&directory, &["self", "update", "--yes", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(current(), PathBuf::from("releases/0.1.2"));
}

/// An update that stops right after the new program is in place.
fn interrupt_an_update(directory: &Path) {
    let (key, _, mirror, binary) = prepare(directory);
    ensure_journal(directory);
    let root = install_root(directory);
    let ready = directory.join("ready");
    let slow = directory.join("slow-postquay");
    let script = format!(
        "#!/bin/sh\n[ -e '{}' ] || sleep 8\nexec '{}' \"$@\"\n",
        ready.display(),
        binary.display()
    );
    fs::write(&slow, script).expect("write the slow release");
    set_executable(&slow);
    promote_011(&mirror, &key, &slow);
    let mut updater = ChildGuard::new(
        Command::new(root.join("current/postquay"))
            .args(["self", "update", "--yes", "--json"])
            .env("POSTQUAY_HOME", state_dir(directory))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn the updater"),
    );
    let pending = root.join("updates/pending.json");
    let deadline = Instant::now() + Duration::from_secs(60);
    while !fs::read_to_string(&pending).is_ok_and(|text| text.contains("\"phase\":\"replaced\"")) {
        assert!(Instant::now() < deadline, "the program was never replaced");
        sleep(Duration::from_millis(5));
    }
    updater.kill_and_wait();
    // A process it was just starting has the lock until it runs its program.
    let lock = fs::File::open(root.join("updates/update.lock")).expect("lock");
    while lock.try_lock().is_err() {
        assert!(Instant::now() < deadline, "the updater is still there");
        sleep(Duration::from_millis(5));
    }
    drop(lock);
    fs::write(&ready, "").expect("ready");
}

/// The new release is in use, but its download can no longer be checked. The
/// service must still start.
#[test]
fn an_update_that_cannot_be_verified_any_more_ends() {
    let directory = temp_home();
    interrupt_an_update(&directory);
    let root = install_root(&directory);
    let path = root.join("updates/pending.json");
    let staging = read_json(&path)["staging"]
        .as_str()
        .expect("staging")
        .to_owned();
    let signature = root.join("updates").join(staging).join("manifest.json.sig");
    fs::write(signature, "damaged").expect("damage");
    let guard = start_service_with(&directory, "releases/0.1.0");
    stop_service(&directory, guard);
    assert_eq!(read_json(&path)["phase"], "failed");
    let current = fs::read_link(root.join("current")).expect("link");
    assert_eq!(current, PathBuf::from("releases/0.1.1"));
}

/// The very first update stopped after the switch. The record does not name a
/// previous release yet, but there is one.
#[test]
fn an_interrupted_update_can_be_rolled_back() {
    let directory = temp_home();
    interrupt_an_update(&directory);
    let root = install_root(&directory);
    let current = || fs::read_link(root.join("current")).expect("current link");
    assert_eq!(current(), PathBuf::from("releases/0.1.1"));

    let output = Command::new(root.join("releases/0.1.0/postquay"))
        .args(["self", "rollback", "--yes", "--json"])
        .env("POSTQUAY_HOME", state_dir(&directory))
        .stdin(Stdio::null())
        .output()
        .expect("roll back");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(current(), PathBuf::from("releases/0.1.0"));
}

/// The program was put back, but the computer stopped before that was recorded.
#[test]
fn an_interrupted_rollback_is_recorded_at_the_next_start() {
    let directory = temp_home();
    let (key, _, mirror, binary) = prepare(&directory);
    ensure_journal(&directory);
    let root = install_root(&directory);
    promote_011(&mirror, &key, &binary);
    let output = run_installed(&directory, &["self", "update", "--yes", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let path = root.join("updates/pending.json");
    let mut pending = read_json(&path);
    pending["phase"] = "requested".into();
    pending["from_version"] = "0.1.1".into();
    pending["to_version"] = "0.1.0".into();
    pending["prior_service_state"] = "stopped".into();
    fs::write(&path, pending.to_string()).expect("pending");
    fs::remove_file(root.join("current")).expect("unlink");
    std::os::unix::fs::symlink("releases/0.1.0", root.join("current")).expect("link");

    // Asked again, it finishes that one and does not go forward.
    let state_path = root.join("updates/state.json");
    let before = fs::read(&state_path).expect("state");
    let output = Command::new(root.join("releases/0.1.0/postquay"))
        .args(["self", "rollback", "--yes", "--json"])
        .env("POSTQUAY_HOME", state_dir(&directory))
        .stdin(Stdio::null())
        .output()
        .expect("roll back");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let current = fs::read_link(root.join("current")).expect("current");
    assert_eq!(current, PathBuf::from("releases/0.1.0"));
    let state = read_json(&state_path);
    assert_eq!(state["current_version"], "0.1.0", "{state}");
    fs::write(&state_path, before).expect("as before");
    fs::write(&path, pending.to_string()).expect("pending");
    let record_path = root.join("install.json");
    let mut record = read_json(&record_path);
    record["release_version"] = "0.1.1".into();
    fs::write(&record_path, record.to_string()).expect("record");

    let guard = start_service(&directory);
    stop_service(&directory, guard);
    let state = read_json(&root.join("updates/state.json"));
    assert_eq!(state["current_version"], "0.1.0", "{state}");
    assert_eq!(state["previous_version"], "0.1.1", "{state}");
    let path = root.join("install.json");
    let mut record = read_json(&path);
    assert_eq!(record["release_version"], "0.1.0", "{record}");

    // The same when it was cut off after the first of the two records.
    record["release_version"] = "0.1.1".into();
    fs::write(&path, record.to_string()).expect("record");
    fs::write(root.join("updates/pending.json"), pending.to_string()).expect("pending");
    let guard = start_service(&directory);
    stop_service(&directory, guard);
    let record = read_json(&path);
    assert_eq!(record["release_version"], "0.1.0", "{record}");
}

/// People start the program by the link on their `PATH`, and may want it back
/// after they removed it.
#[test]
fn the_command_on_the_path_can_update_and_remove_its_install() {
    let directory = temp_home();
    let (key, public, mirror, binary) = prepare(&directory);
    promote_011(&mirror, &key, &binary);
    let link = install_root(&directory).join("install.json");
    let command =
        PathBuf::from(read_json(&link)["bin_dir"].as_str().expect("bin")).join("postquay");
    let run = |args: &[&str]| {
        let output = Command::new(&command)
            .args(args)
            .env("HOME", &*directory)
            .env_remove("XDG_CONFIG_HOME")
            .env("POSTQUAY_HOME", state_dir(&directory))
            .stdin(Stdio::null())
            .output()
            .expect("run by the link");
        assert_eq!(output.status.code(), Some(0), "{args:?}: {output:?}");
    };
    run(&["self", "update", "--yes", "--json"]);
    run(&["uninstall", "--yes", "--json"]);
    assert!(!install_root(&directory).exists(), "something was left");
    let output = install(&directory, &mirror, &public);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
}

/// A rollback that finds no usable copy of the journal changes nothing, and that
/// includes the service.
#[test]
fn a_rollback_without_its_copy_leaves_the_service_running() {
    let directory = temp_home();
    let (key, _, mirror, binary) = prepare(&directory);
    let guard = start_service(&directory);
    promote_011(&mirror, &key, &binary);
    let output = run_installed(&directory, &["self", "update", "--yes", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let path = install_root(&directory).join("updates/state.json");
    let mut state = read_json(&path);
    state["previous_schema_max"] = 1.into();
    state["snapshot_id"] = "gone".into();
    fs::write(&path, state.to_string()).expect("update state");
    let output = run_installed(&directory, &["self", "rollback", "--yes", "--json"]);
    assert_error(&output, "rollback_unavailable", 3);
    let state = || envelope(&run_installed(&directory, &["service", "state"]))["data"].clone();
    let deadline = Instant::now() + Duration::from_secs(30);
    while state()["state"].as_str() != Some("running") {
        assert!(Instant::now() < deadline, "the service stayed off");
        sleep(Duration::from_millis(50));
    }
    let paused = state()["paused"].clone();
    let _ = run_installed(&directory, &["service", "stop"]);
    stop_service(&directory, guard);
    assert_eq!(paused, false, "messages must flow again");
}

/// A release that does not work must not leave the computer without a service.
#[test]
fn a_failed_update_starts_the_previous_service_again() {
    let directory = temp_home();
    let (key, _, mirror, _) = prepare(&directory);
    let guard = start_service(&directory);
    let broken = directory.join("broken-postquay");
    fs::write(&broken, "#!/bin/sh\nexit 1\n").expect("write the broken release");
    set_executable(&broken);
    promote_011(&mirror, &key, &broken);
    let output = run_installed(&directory, &["self", "update", "--yes", "--json"]);
    assert_error(&output, "update_health_failed", 8);
    let current = fs::read_link(install_root(&directory).join("current"));
    assert_eq!(current.expect("link"), PathBuf::from("releases/0.1.0"));
    let status = || envelope(&run_installed(&directory, &["service", "status"]))["data"].clone();
    let deadline = Instant::now() + Duration::from_secs(30);
    while status()["state"].as_str() != Some("running") {
        assert!(Instant::now() < deadline, "the service stayed off");
        sleep(Duration::from_millis(50));
    }
    let paused = || run_installed(&directory, &["service", "state"]);
    let paused = envelope(&paused())["data"]["paused"].clone();
    // The guard holds the first process; the one the update started stops here.
    let _ = run_installed(&directory, &["service", "stop"]);
    stop_service(&directory, guard);
    assert_eq!(paused, false, "messages must flow again");
}

/// The pause for an update ends with the update, also when the service does not
/// come up again at once.
#[test]
fn a_failed_update_leaves_no_pause_when_the_service_does_not_start() {
    let directory = temp_home();
    let (key, _, mirror, binary) = prepare(&directory);
    let guard = start_service(&directory);
    // This release fails its check, and takes the program before it along.
    let old = install_root(&directory).join("releases/0.1.0/postquay");
    let broken = directory.join("broken-postquay");
    let script = format!("#!/bin/sh\nchmod 600 '{}'\nexit 1\n", old.display());
    fs::write(&broken, script).expect("write the broken release");
    set_executable(&broken);
    promote_011(&mirror, &key, &broken);
    let output = run_installed(&directory, &["self", "update", "--yes", "--json"]);
    assert_error(&output, "update_health_failed", 8);
    let _ = binary;
    let lifecycle = state_dir(&directory).join("lifecycle.json");
    assert_eq!(read_json(&lifecycle)["paused"].as_bool(), Some(false));
    set_executable(&old);
    stop_service(&directory, guard);
}

fn set_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("make it executable");
}

/// A release that fails its checks leaves nothing behind, and that includes the
/// keys it came with. The install record would not know them, so the program
/// could neither be updated nor removed.
#[test]
fn a_failed_update_with_new_keys_can_be_repeated_and_uninstalled() {
    let directory = temp_home();
    let (key, _, mirror, binary) = prepare(&directory);
    let (new_key, new_public) = keypair(&directory);
    let broken = directory.join("broken-postquay");
    fs::write(&broken, "#!/bin/sh\nexit 1\n").expect("write the broken release");
    set_executable(&broken);
    let publish = |sequence: u64, version: &str, binary: &Path| {
        build_release_with_key_id(
            &mirror,
            version,
            sequence,
            binary,
            &new_key,
            "new-key",
            "2099-01-01T00:00:00Z",
        );
    };
    publish(2, "0.1.1", &broken);
    let rotation = json!({
        "format_version": 1,
        "rotation_seq": 1,
        "add_keys": [{
            "key_id": "new-key",
            "algorithm": "ssh-ed25519",
            "public_key": fs::read_to_string(&new_public).expect("public key").trim(),
            "not_before": null,
            "not_after": null
        }],
        "revoke_keys": ["test-key"]
    });
    sign_rotation(&mirror, &rotation, &key);
    let keys = install_root(&directory).join("trust/keys.json");
    let before = fs::read(&keys).expect("keys");
    let output = run_installed(&directory, &["self", "update", "--yes", "--json"]);
    assert_error(&output, "update_health_failed", 8);
    assert_eq!(fs::read(&keys).expect("keys"), before);
    let root = install_root(&directory);
    assert!(!root.join("releases/0.1.1").exists(), "the failed release");

    publish(3, "0.1.2", &binary);
    let output = run_installed(&directory, &["self", "update", "--yes", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(read_json(&keys)["rotation_seq"].as_u64(), Some(1));
    // One that was cut off leaves its program too, and a new install needs the
    // folder. Whatever else is there stays.
    let cut_off = root.join("releases/0.1.3");
    let other = root.join("releases/notes");
    for folder in [&cut_off, &other] {
        fs::create_dir(folder).expect("folder");
        fs::write(folder.join("postquay"), "synthetic").expect("program");
    }
    fs::write(other.join("mine.txt"), "synthetic").expect("a file of the person");
    let output = run_installed(&directory, &["uninstall", "--yes"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(!cut_off.exists());
    assert_eq!(fs::read_dir(&other).expect("kept").count(), 2);
    assert_eq!(fs::read_dir(&root).expect("root").count(), 1);
}

/// C36-OPS-002: even when the prior service was stopped, a failed update's
/// rollback must acquire `service.lock` before restoring `current` and the
/// journal, refusing rollback with `service_still_running` if a daemon started
/// concurrently during the health check and still holds the lock.
#[test]
fn a_failed_update_from_stopped_stops_a_concurrent_daemon_before_rollback() {
    let directory = temp_home();
    let (key, _, mirror, _) = prepare(&directory);
    // Start and stop the service once so `journal.sqlite` and `service.lock`
    // exist while `prior` is `"stopped"`.
    ensure_journal(&directory);
    let doctor_started = directory.join("doctor-started");
    let doctor_go = directory.join("doctor-go");
    let doctor_alive = directory.join("doctor-alive");
    fs::write(&doctor_alive, "alive").expect("write doctor sentinel");
    let _sentinel = SentinelFile(doctor_alive.clone());
    let broken = directory.join("broken-postquay");
    let script = format!(
        "#!/bin/sh\n\
         if [ \"$1\" = \"--version\" ]; then\n\
           echo 'postquay 0.1.1'\n\
           exit 0\n\
         fi\n\
         if [ \"$1\" = \"doctor\" ]; then\n\
           touch '{started}'\n\
           i=0\n\
           while [ ! -f '{go}' ] && [ -f '{alive}' ] && [ \"$i\" -lt 1500 ]; do\n\
             sleep 0.02\n\
             i=$((i + 1))\n\
           done\n\
           exit 1\n\
         fi\n\
         exit 1\n",
        started = doctor_started.display(),
        go = doctor_go.display(),
        alive = doctor_alive.display(),
    );
    fs::write(&broken, script).expect("write broken release");
    set_executable(&broken);
    promote_011(&mirror, &key, &broken);

    let child = ChildGuard::new(
        Command::new(install_root(&directory).join("current/postquay"))
            .args(["self", "update", "--yes", "--json"])
            .env("POSTQUAY_HOME", state_dir(&directory))
            .env("HOME", &*directory)
            .env_remove("XDG_CONFIG_HOME")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn self update"),
    );

    let deadline = Instant::now() + Duration::from_secs(30);
    while !doctor_started.exists() {
        assert!(Instant::now() < deadline, "doctor check never started");
        sleep(Duration::from_millis(20));
    }
    // Simulate a daemon starting concurrently while `doctor` runs.
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(state_dir(&directory).join("service.lock"))
        .expect("open service.lock");
    lock.try_lock().expect("acquire service.lock");
    fs::write(&doctor_go, "go").expect("release doctor");

    let output = child.wait_with_output().expect("wait self update");
    drop(lock);

    assert_error(&output, "service_still_running", 4);
    assert_eq!(
        fs::read_link(install_root(&directory).join("current")).expect("current link"),
        PathBuf::from("releases/0.1.1"),
        "rollback must not replace current while service.lock is held"
    );
}

#[cfg(unix)]
#[test]
fn non_tty_self_update_and_rollback_emit_clean_json_and_check_sanitizes_notes() {
    let directory = temp_home();
    let (key, _, mirror, _) = prepare(&directory);
    ensure_journal(&directory);
    let binary = release_binary(&directory);
    promote_011(&mirror, &key, &binary);

    // Rewrite 0.1.1's manifest notes with CR + bidi override and re-sign with ssh-keygen.
    for dir in [
        mirror.join(target()).join("releases").join("0.1.1"),
        mirror.join(target()).join("stable"),
    ] {
        let rel = dir.join("manifest.json");
        let mut manifest = read_json(&rel);
        manifest["notes"] = serde_json::json!("safe\rfake\u{202e}notes");
        let bytes = serde_json::to_vec(&manifest).expect("manifest json");
        fs::write(&rel, &bytes).expect("write");
        let sig = rel.with_extension("json.sig");
        let _ = fs::remove_file(&sig);
        let status = Command::new("ssh-keygen")
            .args(["-Y", "sign", "-n", "postquay-release", "-f"])
            .arg(&key)
            .arg(&rel)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .status()
            .expect("sign manifest");
        assert!(status.success(), "manifest must re-sign");
        fs::write(dir.join("stable.json"), &bytes).expect("write stable");
        fs::copy(&sig, dir.join("stable.json.sig")).expect("copy stable sig");
    }

    // CLI38-002: real `self update --check` must strip CR and bidi overrides from notes.
    let check = run_installed(&directory, &["self", "update", "--check"]);
    assert!(check.status.success(), "{check:?}");
    let check_out = String::from_utf8_lossy(&check.stdout);
    assert!(check_out.contains("notes: "), "{check_out}");
    assert!(
        !check_out.contains('\r'),
        "CR must be stripped: {check_out:?}"
    );
    assert!(
        !check_out.contains('\u{202e}'),
        "bidi override must be stripped: {check_out:?}"
    );

    // CLI38-001: non-TTY `self update` without --yes or --json must emit ONLY a
    // single valid JSON confirmation_required envelope on stdout (no prose preview).
    let update_refused = run_installed(&directory, &["self", "update"]);
    assert_eq!(update_refused.status.code(), Some(2), "{update_refused:?}");
    let update_json: Value = serde_json::from_slice(&update_refused.stdout).unwrap_or_else(|e| {
        panic!(
            "stdout must be a single JSON envelope without prose preview: {e}; got: {}",
            String::from_utf8_lossy(&update_refused.stdout)
        )
    });
    assert_eq!(update_json["error"]["code"], "confirmation_required");

    // Apply update to 0.1.1 so rollback is available, then check non-TTY `self rollback`.
    let applied = run_installed(&directory, &["self", "update", "--yes", "--json"]);
    assert!(applied.status.success(), "{applied:?}");

    let rollback_refused = run_installed(&directory, &["self", "rollback"]);
    assert_eq!(
        rollback_refused.status.code(),
        Some(2),
        "{rollback_refused:?}"
    );
    let rollback_json: Value =
        serde_json::from_slice(&rollback_refused.stdout).unwrap_or_else(|e| {
            panic!(
                "stdout must be a single JSON envelope without prose preview: {e}; got: {}",
                String::from_utf8_lossy(&rollback_refused.stdout)
            )
        });
    assert_eq!(rollback_json["error"]["code"], "confirmation_required");
}

#[allow(dead_code)]
fn open_db(path: impl AsRef<std::path::Path>) -> rusqlite::Connection {
    let connection = rusqlite::Connection::open(path).expect("open database");
    connection
        .busy_timeout(std::time::Duration::from_secs(5))
        .expect("set busy timeout");
    connection
}

/// C43-OPS-001: when `service::pause()` fails during `self rollback` (e.g.
/// transient `service_busy`) so `lifecycle.json` still has `paused = false`
/// after the old daemon stops, `rollback()` must durably enforce `paused = true`
/// BEFORE spawning the unverified rollback target binary, and unpause it only
/// after `doctor_check_bounds` succeeds.
#[cfg(unix)]
#[test]
fn cycle43_rollback_enforces_paused_before_spawning_target() {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;

    let directory = temp_home();
    let (key, _, mirror, binary) = prepare(&directory);
    let guard = start_service(&directory);
    promote_011(&mirror, &key, &binary);
    let output = run_installed(&directory, &["self", "update", "--yes", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let _ = run_installed(&directory, &["service", "stop"]);
    stop_service(&directory, guard);

    // Ensure lifecycle.json explicitly starts with paused: false.
    let sdir = state_dir(&directory);
    let lifecycle_path = sdir.join("lifecycle.json");
    let mut lc = read_json(&lifecycle_path);
    lc["paused"] = Value::Bool(false);
    fs::write(&lifecycle_path, lc.to_string()).expect("write unpaused lifecycle");

    // Wrap releases/0.1.0/postquay so that when spawned for `service start`, it
    // captures lifecycle.json BEFORE execing the real binary, and update the
    // recorded sha256 in install.json + updates/state.json.
    let observed_lifecycle = directory.join("observed-lifecycle.json");
    let bin_010 = install_root(&directory).join("releases/0.1.0/postquay");
    let real_010 = directory.join("real-010-postquay");
    fs::copy(&bin_010, &real_010).expect("copy real 0.1.0");
    set_executable(&real_010);
    let wrapper = format!(
        "#!/bin/sh\nif [ \"$1\" = \"service\" ] && [ \"$2\" = \"start\" ]; then\n  cp '{}' '{}'\nfi\nexec '{}' \"$@\"\n",
        lifecycle_path.display(),
        observed_lifecycle.display(),
        real_010.display(),
    );
    fs::write(&bin_010, wrapper).expect("write 0.1.0 wrapper");
    set_executable(&bin_010);
    let new_digest = sha256_file(&bin_010);

    let install_path = install_root(&directory).join("install.json");
    let mut install = read_json(&install_path);
    for entry in install["owned_files"].as_array_mut().expect("owned_files") {
        if entry["path"].as_str() == Some("releases/0.1.0/postquay") {
            entry["sha256"] = Value::String(new_digest.clone());
        }
    }
    fs::write(&install_path, install.to_string()).expect("update install.json");

    let state_path = install_root(&directory).join("updates/state.json");
    let mut state = read_json(&state_path);
    state["previous_sha256"] = Value::String(new_digest);
    fs::write(&state_path, state.to_string()).expect("update state.json");

    // Start a stub daemon holding `service.lock` and serving `service.sock`:
    //   - `status` -> running
    //   - `pause`  -> service_busy (so service::pause() returns without writing paused=true!)
    //   - `stop`   -> ok, remove socket, drop lock and exit
    let sock_path = sdir.join("service.sock");
    let _ = fs::remove_file(&sock_path);
    let lock_file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(sdir.join("service.lock"))
        .expect("open service.lock");
    lock_file.try_lock().expect("lock service.lock");
    struct StubServiceGuard {
        sock_path: PathBuf,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }
    impl StubServiceGuard {
        fn stop_and_join(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
            if let Ok(mut stream) = std::os::unix::net::UnixStream::connect(&self.sock_path) {
                let _ =
                    stream.write_all(br#"{"version":1,"request_id":"teardown","command":"stop"}"#);
                let _ = stream.shutdown(std::net::Shutdown::Write);
            }
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }
    impl Drop for StubServiceGuard {
        fn drop(&mut self) {
            self.stop_and_join();
        }
    }
    struct StopInstalledOnDrop<'a>(&'a Path);
    impl Drop for StopInstalledOnDrop<'_> {
        fn drop(&mut self) {
            let _ = run_installed(self.0, &["service", "stop"]);
        }
    }

    let listener = UnixListener::bind(&sock_path).expect("bind stub service.sock");
    let sock_for_thread = sock_path.clone();
    let stop_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_in_thread = std::sync::Arc::clone(&stop_flag);
    let stub = std::thread::spawn(move || {
        let _lock = lock_file;
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            if stop_in_thread.load(std::sync::atomic::Ordering::SeqCst) {
                let _ = fs::remove_file(&sock_for_thread);
                break;
            }
            let mut raw = Vec::new();
            let _ = stream.read_to_end(&mut raw);
            let req: Value = serde_json::from_slice(&raw).unwrap_or_default();
            let req_id = req["request_id"].as_str().unwrap_or("0").to_owned();
            let cmd = req["command"].as_str().unwrap_or("");
            let resp = match cmd {
                "status" => serde_json::json!({
                    "version": 1,
                    "request_id": req_id,
                    "ok": true,
                    "data": {"state": "running"}
                }),
                "pause" => serde_json::json!({
                    "version": 1,
                    "request_id": req_id,
                    "ok": false,
                    "error": {
                        "code": "service_busy",
                        "retryable": true,
                        "message": "busy"
                    }
                }),
                "stop" => {
                    let reply = serde_json::json!({
                        "version": 1,
                        "request_id": req_id,
                        "ok": true,
                        "data": {"stopping": true}
                    });
                    let _ = stream.write_all(reply.to_string().as_bytes());
                    let _ = stream.shutdown(std::net::Shutdown::Write);
                    let _ = fs::remove_file(&sock_for_thread);
                    break;
                }
                _ => serde_json::json!({
                    "version": 1,
                    "request_id": req_id,
                    "ok": false,
                    "error": {
                        "code": "unsupported",
                        "retryable": false,
                        "message": "unsupported"
                    }
                }),
            };
            let _ = stream.write_all(resp.to_string().as_bytes());
            let _ = stream.shutdown(std::net::Shutdown::Write);
        }
    });
    let mut stub_guard = StubServiceGuard {
        sock_path,
        stop: stop_flag,
        handle: Some(stub),
    };
    let _stop_daemon = StopInstalledOnDrop(&directory);

    let rolled = run_installed(&directory, &["self", "rollback", "--yes", "--json"]);
    stub_guard.stop_and_join();
    assert_eq!(rolled.status.code(), Some(0), "rollback failed: {rolled:?}");

    let captured = read_json(&observed_lifecycle);
    assert_eq!(
        captured["paused"],
        Value::Bool(true),
        "unverified rollback target must be spawned with lifecycle paused=true even when service::pause() failed"
    );
    let final_lc = read_json(&lifecycle_path);
    assert_eq!(
        final_lc["paused"],
        Value::Bool(false),
        "lifecycle must be unpaused again after rollback health check succeeds"
    );
}

#[cfg(unix)]
#[test]
fn cycle44_update_enforces_paused_before_dropping_lock() {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;

    let directory = temp_home();
    let (key, _, mirror, binary) = prepare(&directory);
    let guard = start_service(&directory);
    let _ = run_installed(&directory, &["service", "stop"]);
    stop_service(&directory, guard);

    let sdir = state_dir(&directory);
    let lifecycle_path = sdir.join("lifecycle.json");
    let mut lc = read_json(&lifecycle_path);
    lc["paused"] = Value::Bool(false);
    fs::write(&lifecycle_path, lc.to_string()).expect("write unpaused lifecycle");

    // Package a wrapped 0.1.1 binary that snapshots lifecycle.json during
    // `--version`, which runs right after `run_update` drops `service.lock`
    // and BEFORE `finish_replacement` writes `paused = true` (C44-OPS-001).
    let observed_at_version = directory.join("observed-at-version-lifecycle.json");
    let wrapped_011 = directory.join("wrapped-011-postquay");
    let wrapper = format!(
        "#!/bin/sh\nif [ \"$1\" = \"--version\" ] && [ ! -e '{}' ]; then\n  cp '{}' '{}'\nfi\nexec '{}' \"$@\"\n",
        observed_at_version.display(),
        lifecycle_path.display(),
        observed_at_version.display(),
        binary.display(),
    );
    fs::write(&wrapped_011, wrapper).expect("write 0.1.1 wrapper");
    set_executable(&wrapped_011);
    promote_011(&mirror, &key, &wrapped_011);

    let sock_path = sdir.join("service.sock");
    let _ = fs::remove_file(&sock_path);
    let lock_file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(sdir.join("service.lock"))
        .expect("open service.lock");
    lock_file.try_lock().expect("lock service.lock");

    struct StubServiceGuard {
        sock_path: PathBuf,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }
    impl StubServiceGuard {
        fn stop_and_join(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
            if let Ok(mut stream) = std::os::unix::net::UnixStream::connect(&self.sock_path) {
                let _ =
                    stream.write_all(br#"{"version":1,"request_id":"teardown","command":"stop"}"#);
                let _ = stream.shutdown(std::net::Shutdown::Write);
            }
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }
    impl Drop for StubServiceGuard {
        fn drop(&mut self) {
            self.stop_and_join();
        }
    }
    struct StopInstalledOnDrop<'a>(&'a Path);
    impl Drop for StopInstalledOnDrop<'_> {
        fn drop(&mut self) {
            let _ = run_installed(self.0, &["service", "stop"]);
        }
    }

    let listener = UnixListener::bind(&sock_path).expect("bind stub service.sock");
    let sock_for_thread = sock_path.clone();
    let stop_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_in_thread = std::sync::Arc::clone(&stop_flag);
    let stub = std::thread::spawn(move || {
        let _lock = lock_file;
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            if stop_in_thread.load(std::sync::atomic::Ordering::SeqCst) {
                let _ = fs::remove_file(&sock_for_thread);
                break;
            }
            let mut raw = Vec::new();
            let _ = stream.read_to_end(&mut raw);
            let req: Value = serde_json::from_slice(&raw).unwrap_or_default();
            let req_id = req["request_id"].as_str().unwrap_or("0").to_owned();
            let cmd = req["command"].as_str().unwrap_or("");
            let resp = match cmd {
                "status" => serde_json::json!({
                    "version": 1,
                    "request_id": req_id,
                    "ok": true,
                    "data": {"state": "running"}
                }),
                "pause" => serde_json::json!({
                    "version": 1,
                    "request_id": req_id,
                    "ok": false,
                    "error": {
                        "code": "service_busy",
                        "retryable": true,
                        "message": "busy"
                    }
                }),
                "stop" => {
                    let reply = serde_json::json!({
                        "version": 1,
                        "request_id": req_id,
                        "ok": true,
                        "data": {"stopping": true}
                    });
                    let _ = stream.write_all(reply.to_string().as_bytes());
                    let _ = stream.shutdown(std::net::Shutdown::Write);
                    let _ = fs::remove_file(&sock_for_thread);
                    break;
                }
                _ => serde_json::json!({
                    "version": 1,
                    "request_id": req_id,
                    "ok": false,
                    "error": {
                        "code": "unsupported",
                        "retryable": false,
                        "message": "unsupported"
                    }
                }),
            };
            let _ = stream.write_all(resp.to_string().as_bytes());
            let _ = stream.shutdown(std::net::Shutdown::Write);
        }
    });
    let mut stub_guard = StubServiceGuard {
        sock_path,
        stop: stop_flag,
        handle: Some(stub),
    };
    let _stop_daemon = StopInstalledOnDrop(&directory);

    let updated = run_installed(&directory, &["self", "update", "--yes", "--json"]);
    stub_guard.stop_and_join();
    assert_eq!(updated.status.code(), Some(0), "update failed: {updated:?}");

    let captured = read_json(&observed_at_version);
    assert_eq!(
        captured["paused"],
        Value::Bool(true),
        "run_update must persist paused=true while holding service.lock before --version runs"
    );
    let final_lc = read_json(&lifecycle_path);
    assert_eq!(
        final_lc["paused"],
        Value::Bool(false),
        "lifecycle must be unpaused again after update health check succeeds"
    );
}

#[cfg(unix)]
#[test]
fn cycle45_update_refuses_non_symlink_current_without_clobber() {
    let directory = temp_home();
    let (key, _, mirror, binary) = prepare(&directory);
    promote_011(&mirror, &key, &binary);

    // Replace `<root>/current` symlink with an unmanaged regular file.
    let root = install_root(&directory);
    let current = root.join("current");
    fs::remove_file(&current).expect("remove current symlink");
    fs::write(&current, b"unmanaged-current-contents").expect("write regular file");

    // Invoke the installed binary directly from releases/0.1.0/postquay so
    // `managed_install_root()` resolves `<root>` without needing `current`.
    let installed_bin = root.join("releases/0.1.0/postquay");
    let output = Command::new(&installed_bin)
        .args(["self", "update", "--yes", "--json"])
        .env("POSTQUAY_HOME", state_dir(&directory))
        .env("HOME", &*directory)
        .env_remove("XDG_CONFIG_HOME")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run self update");
    assert_ne!(output.status.code(), Some(0), "expected install_conflict");
    let body = envelope(&output);
    assert_eq!(
        body["error"]["code"], "install_conflict",
        "unexpected envelope: {body}"
    );
    let meta = fs::symlink_metadata(&current).expect("current metadata");
    assert!(
        !meta.file_type().is_symlink() && meta.is_file(),
        "unmanaged regular file at current must not be replaced by a symlink"
    );
    assert_eq!(
        fs::read(&current).expect("read current"),
        b"unmanaged-current-contents"
    );
}

#[cfg(unix)]
#[test]
fn cycle46_rollback_health_abort_after_snapshot_restore_ends_pending() {
    let directory = temp_home();
    let (key, _, mirror, binary) = prepare(&directory);
    ensure_journal(&directory);
    let expires = "2099-01-01T00:00:00Z";
    // Declare a greater schema maximum so the update creates a real
    // pre-migration snapshot recorded in updates/state.json.
    let next_schema = (journal_schema(&directory) + 1).to_string();
    build_release_for_schema(
        &mirror,
        "0.1.1",
        2,
        &binary,
        &key,
        "test-key",
        expires,
        &next_schema,
    );
    let updated = run_installed(&directory, &["self", "update", "--yes", "--json"]);
    assert_eq!(updated.status.code(), Some(0), "{updated:?}");

    // Wrap releases/0.1.0/postquay so `--version` passes, but `doctor --json`
    // fails cleanly (causing rollback's health check to abort AFTER
    // `restore_snapshot` has already set `snapshot_restored = true`).
    let root = install_root(&directory);
    let bin_010 = root.join("releases/0.1.0/postquay");
    let real_010 = directory.join("real-010-c46");
    fs::copy(&bin_010, &real_010).expect("copy 0.1.0");
    set_executable(&real_010);
    let wrapper = format!(
        "#!/bin/sh\nif [ \"$1\" = \"doctor\" ]; then\n  exit 1\nfi\nexec '{}' \"$@\"\n",
        real_010.display()
    );
    fs::write(&bin_010, wrapper).expect("write failing-doctor wrapper");
    set_executable(&bin_010);
    let new_digest = sha256_file(&bin_010);

    let install_path = root.join("install.json");
    let mut install = read_json(&install_path);
    for entry in install["owned_files"].as_array_mut().expect("owned_files") {
        if entry["path"].as_str() == Some("releases/0.1.0/postquay") {
            entry["sha256"] = Value::String(new_digest.clone());
        }
    }
    fs::write(&install_path, install.to_string()).expect("update install.json");

    // Set previous_schema_max below the current journal schema so rollback
    // restores the snapshot (`snapshot_restored = true`) before running health.
    let state_path = root.join("updates/state.json");
    let mut state = read_json(&state_path);
    state["previous_sha256"] = Value::String(new_digest);
    state["previous_schema_max"] = Value::from(20u64);
    fs::write(&state_path, state.to_string()).expect("update state.json");

    let rolled = run_installed(&directory, &["self", "rollback", "--yes", "--json"]);
    assert_ne!(rolled.status.code(), Some(0), "expected rollback_failed");
    let body = envelope(&rolled);
    assert_eq!(body["error"]["code"], "rollback_failed", "{body}");

    // Current must be restored to 0.1.1 and pending.json must be terminal
    // (`failed`, NOT stranded in `rollback_aborting`).
    let pending = read_json(&root.join("updates/pending.json"));
    assert_eq!(
        pending["phase"].as_str(),
        Some("failed"),
        "health-abort after snapshot_restored must end pending.json: {pending}"
    );
    let doc = run_installed(&directory, &["doctor", "--json"]);
    assert_eq!(doc.status.code(), Some(0), "{doc:?}");
    let doc_json = envelope(&doc);
    let checks = doc_json["data"]["checks"].to_string();
    assert!(
        !checks.contains("update_unfinished"),
        "doctor must not warn update_unfinished after completed rollback abort: {doc_json}"
    );
}

#[cfg(unix)]
#[test]
fn cycle56_self_update_without_yes_recovers_pending_rollback_and_late_crash() {
    let directory = temp_home();
    let (key, _, mirror, binary) = prepare(&directory);
    ensure_journal(&directory);
    let expires = "2099-01-01T00:00:00Z";
    build_release_for_schema(
        &mirror, "0.1.1", 2, &binary, &key, "test-key", expires, "32",
    );
    let root = install_root(&directory);

    // Upgrade cleanly to stable 0.1.1 (seq 2).
    let up = run_installed(&directory, &["self", "update", "--yes", "--json"]);
    assert_eq!(up.status.code(), Some(0), "{up:?}");

    let pending_path = root.join("updates/pending.json");
    let committed_pending = read_json(&pending_path);

    // 1. Simulate a late-stage crash in PHASE_HEALTH_CHECKED after
    //    `update_install_record` already updated install.json to 0.1.1 (seq 2),
    //    leaving a valid staged release and non-terminal pending.json.
    let staging = root.join("updates/staging-c56-late");
    fs::create_dir_all(&staging).expect("create staging");
    let release_dir = mirror.join(target()).join("releases").join("0.1.1");
    for entry in fs::read_dir(&release_dir).expect("read mirror 0.1.1") {
        let entry = entry.expect("dir entry");
        if entry.file_type().expect("file type").is_file() {
            fs::copy(entry.path(), staging.join(entry.file_name())).expect("copy staged asset");
        }
    }
    let mut pending_hc = committed_pending.clone();
    pending_hc["phase"] = Value::from("health_checked");
    pending_hc["staging"] = Value::from("staging-c56-late");
    fs::write(&pending_path, pending_hc.to_string()).expect("write health_checked pending");

    // `self update --check` must stay strictly read-only and never mutate pending.json.
    let chk = run_installed(&directory, &["self", "update", "--check", "--json"]);
    assert_eq!(chk.status.code(), Some(0), "{chk:?}");
    assert_eq!(
        read_json(&pending_path)["phase"].as_str(),
        Some("health_checked"),
        "self update --check must stay strictly read-only"
    );
    assert!(
        staging.exists(),
        "self update --check must not remove staging"
    );

    // `self update --json` WITHOUT `--yes` must NOT short-circuit past recovery
    // when install.json already matches remote stable 0.1.1.
    let rec = run_installed(&directory, &["self", "update", "--json"]);
    assert_eq!(rec.status.code(), Some(0), "{rec:?}");
    let rec_json = envelope(&rec);
    assert_eq!(rec_json["data"]["outcome"].as_str(), Some("current"));
    assert!(
        rec_json["data"]["recovered"].as_str().is_some(),
        "self update --json without --yes must report pending recovery: {rec_json}"
    );
    assert_eq!(
        read_json(&pending_path)["phase"].as_str(),
        Some("committed"),
        "late-stage crash must transition to committed without --yes"
    );
    assert!(
        !staging.exists(),
        "late-stage recovery must clean stale staging directory"
    );

    // 2. Simulate an interrupted `self rollback` from stable 0.1.1 -> 0.1.0
    //    after `<root>/current` was switched to `releases/0.1.0` while
    //    `install.json` still says 0.1.1 (seq 2).
    fs::remove_file(root.join("current")).expect("unlink current");
    std::os::unix::fs::symlink("releases/0.1.0", root.join("current")).expect("symlink 0.1.0");
    let mut pending_rb = committed_pending;
    pending_rb["phase"] = Value::from("requested");
    pending_rb["from_version"] = Value::from("0.1.1");
    pending_rb["to_version"] = Value::from("0.1.0");
    pending_rb["prior_service_state"] = Value::from("stopped");
    pending_rb["staging"] = Value::Null;
    fs::write(&pending_path, pending_rb.to_string()).expect("write interrupted rollback pending");

    // `self update --json` without `--yes` settles the interrupted rollback
    // (recording 0.1.0 in install.json and clearing pending.json),
    // then sees 0.1.1 is available and asks for confirmation instead of falsely
    // reporting 0.1.1 as current!
    let after_rb = run_installed(&directory, &["self", "update", "--json"]);
    assert_ne!(after_rb.status.code(), Some(0));
    let after_rb_json = envelope(&after_rb);
    assert_eq!(
        after_rb_json["error"]["code"].as_str(),
        Some("confirmation_required"),
        "after settling rollback to 0.1.0, self update --json without --yes must ask confirmation for 0.1.1: {after_rb_json}"
    );
    assert!(
        !pending_path.exists(),
        "settled rollback must discard updates/pending.json"
    );
    assert_eq!(
        read_json(&root.join("install.json"))["release_version"].as_str(),
        Some("0.1.0")
    );
}
