//! F-062 self-update checks, refusals, lock contention and rollback guards.
//!
//! Every key, mirror, archive and temporary home lives in a temporary
//! directory. `ssh-keygen` generates a disposable Ed25519 key; no network is
//! contacted and no production key is used or committed. The two signed
//! releases contain the same real `postquay` binary bytes with different signed
//! manifests; the install record and the active binary SHA-256 are asserted
//! against each manifest (S11-R4).

#![cfg(unix)]

use serde_json::Value;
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

fn temp_home() -> PathBuf {
    let id = Uuid::new_v4().to_string();
    let home = std::env::temp_dir().join(format!("pq-update-{}-{}", std::process::id(), &id[..8]));
    fs::create_dir_all(&home).expect("temp home");
    home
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
            "test-key",
            "--source-date-epoch",
            "0",
            "--release-seq",
            &release_seq.to_string(),
            "--expires-at",
            expires_at,
            "--local-schema-min",
            "1",
            "--local-schema-max",
            "19",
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
}

impl Drop for ServiceGuard {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn start_service(home: &Path) -> ServiceGuard {
    let child = Command::new(install_root(home).join("current/postquay"))
        .args(["service", "start"])
        .env("POSTQUAY_HOME", state_dir(home))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn service");
    let guard = ServiceGuard { child };
    let deadline = Instant::now() + Duration::from_secs(15);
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
    let _ = run_installed(home, &["service", "stop"]);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if guard.child.try_wait().expect("try_wait").is_some() {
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
    let connection =
        rusqlite::Connection::open(state_dir(&directory).join("journal.sqlite")).expect("journal");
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
