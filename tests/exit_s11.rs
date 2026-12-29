//! F-062 exit drill: a verified client self-update that preserves queued work
//! and stopped channels, recovers an interrupted update and rolls back.
//!
//! Every key, mirror, archive, channel, message and temporary home is synthetic
//! and disposable. `ssh-keygen` generates the Ed25519 key inside the temporary
//! directory; no network, release host, real key, credential store or share is
//! contacted (S11-O3, S10-O1). This file has no skip path (S11-R6): it fails if
//! the environment cannot run it. The drill runs on Linux natively here and on
//! macOS in the `macos-native` CI job; Windows is deferred by S11-O1.
//!
//! Both signed releases carry the same real `postquay` bytes with different
//! signed manifests (S11-R4 allows this). The drill asserts the install record
//! against each manifest and the active binary's SHA-256 against the staged
//! binary, so a manifest cannot silently describe different bytes.

#![cfg(unix)]

#[path = "support/scratch.rs"]
mod scratch;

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

fn temp_home() -> TempHome {
    TempHome::new()
}

/// Removes the disposable home, mirror and key on success and failure.
struct TempHome {
    path: PathBuf,
}

impl TempHome {
    fn new() -> Self {
        let id = Uuid::new_v4().to_string();
        let path = scratch::dir(format!("pq-exit-s11-{}-{}", std::process::id(), &id[..8]));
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

fn current_binary(home: &Path) -> PathBuf {
    install_root(home).join("current/postquay")
}

fn keypair(directory: &Path) -> (PathBuf, PathBuf) {
    let private = directory.join(format!("key-{}", Uuid::new_v4()));
    let status = Command::new("ssh-keygen")
        .args(["-t", "ed25519", "-N", "", "-C", "postquay-exit-s11", "-f"])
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

/// One stripped copy of the real binary is used for every release. Debug
/// binaries carry full debuginfo; stripping keeps this drill inside 120 s while
/// both manifests still describe exactly these bytes.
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

fn build_release(
    mirror: &Path,
    version: &str,
    release_seq: u64,
    binary: &Path,
    key: &Path,
    expires_at: &str,
) -> Value {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/release.py");
    let output = Command::new("python3")
        .arg(&script)
        .args(["build", "--target", target(), "--version", version, "--out"])
        .arg(mirror)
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
            "20",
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
    read_json(&mirror.join(target()).join("stable").join("manifest.json"))
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).expect("read JSON")).expect("parse JSON")
}

fn sha256_file(path: &Path) -> String {
    format!("{:x}", Sha256::digest(fs::read(path).expect("read file")))
}

fn run_install(home: &Path, mirror: &Path, public: &Path, extra: &[&str]) -> Output {
    let mut command = Command::new("sh");
    command
        .arg(install_script())
        .args([
            "--base-url",
            &format!("file://{}", mirror.display()),
            "--trust-key",
        ])
        .arg(public)
        .args(["--yes", "--path"]);
    command.args(extra);
    command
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
    Command::new(current_binary(home))
        .args(args)
        .env("POSTQUAY_HOME", state_dir(home))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run installed postquay")
}

/// Run with a disposable `HOME` so login registration and uninstall inspect the
/// test home rather than the developer's real one.
fn run_installed_with_home(home: &Path, args: &[&str]) -> Output {
    Command::new(current_binary(home))
        .args(args)
        .env("HOME", home)
        .env("POSTQUAY_HOME", state_dir(home))
        .env_remove("XDG_CONFIG_HOME")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run installed postquay with HOME")
}

fn wait_phase(pending: &Path, phase: &str, child: &mut Child) -> Option<String> {
    // The slowest supported test machine needs well over 20 seconds here.
    let deadline = Instant::now() + Duration::from_secs(180);
    loop {
        if let Ok(bytes) = fs::read(pending)
            && let Ok(value) = serde_json::from_slice::<Value>(&bytes)
            && let Some(observed) = value["phase"].as_str()
            && observed == phase
        {
            return Some(observed.to_owned());
        }
        if let Some(status) = child.try_wait().expect("try_wait") {
            eprintln!("the updater ended before {phase}: {status}");
            return None;
        }
        if Instant::now() >= deadline {
            eprintln!("the updater did not reach {phase} in time");
            return None;
        }
        sleep(Duration::from_millis(1));
    }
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

fn journal(home: &Path) -> rusqlite::Connection {
    let connection =
        rusqlite::Connection::open(state_dir(home).join("journal.sqlite")).expect("open journal");
    connection
        .busy_timeout(Duration::from_secs(5))
        .expect("busy timeout");
    connection
}

fn channel_state(home: &Path, name: &str) -> (String, String) {
    journal(home)
        .query_row(
            "SELECT desired_state, observed_state FROM channels WHERE name = ?1",
            [name],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("channel state")
}

fn queued_count(home: &Path) -> i64 {
    journal(home)
        .query_row(
            "SELECT COUNT(*) FROM outbox WHERE state = 'queued'",
            [],
            |row| row.get(0),
        )
        .expect("queued count")
}

fn seed_queued_message(home: &Path, channel: &str) {
    let connection = journal(home);
    let channel_id: String = connection
        .query_row(
            "SELECT channel_id FROM channels WHERE name = ?1",
            [channel],
            |row| row.get(0),
        )
        .expect("channel id");
    let agent_id: String = connection
        .query_row(
            "SELECT agent_id FROM memberships WHERE channel_id = ?1 LIMIT 1",
            [&channel_id],
            |row| row.get(0),
        )
        .expect("member id");
    connection
        .execute(
            "INSERT INTO outbox (channel_id, sender_agent_id, operation_id, message_id,
                 generation, digest, staged_files, state, retry_at, expires_at, result,
                 created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, 1, ?5, '[]', 'queued', NULL, NULL, NULL, ?6, ?6)",
            rusqlite::params![
                channel_id,
                agent_id,
                Uuid::new_v4().to_string(),
                Uuid::new_v4().to_string(),
                "0".repeat(64),
                "2026-01-01T00:00:00Z",
            ],
        )
        .expect("seed queued row");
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
        // The updater may have started its own daemon from `current/postquay`;
        // stop it and wait for its lock before the temp home is removed.
        stop_any_service(&self.home);
    }
}

fn start_service(home: &Path) -> ServiceGuard {
    let child = Command::new(current_binary(home))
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
    wait_service(home, "running");
    guard
}

fn wait_service(home: &Path, state: &str) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let output = run_installed(home, &["service", "status"]);
        let value = envelope(&output);
        let observed = value["data"]["state"].as_str().unwrap_or("stopped");
        if observed == state {
            return;
        }
        if Instant::now() >= deadline {
            panic!("service did not reach {state}: {value}");
        }
        sleep(Duration::from_millis(25));
    }
}

fn stop_service(home: &Path, guard: ServiceGuard) {
    let output = run_installed(home, &["service", "stop"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    stop_any_service(home);
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut guard = guard;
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

#[test]
fn verified_update_preserves_queue_and_stopped_channels_and_rolls_back() {
    let home = temp_home();
    let (key, public) = keypair(&home);
    let binary = release_binary(&home);
    let mirror = home.join("mirror");
    // Build 0.1.1 first, then 0.1.0, so `stable` starts at 0.1.0 while both
    // release directories exist. Both manifests describe the same binary bytes.
    let manifest_011 = build_release(&mirror, "0.1.1", 2, &binary, &key, "2099-01-01T00:00:00Z");
    let manifest_010 = build_release(&mirror, "0.1.0", 1, &binary, &key, "2099-01-01T00:00:00Z");

    // Install the first release through the real POSIX installer.
    let output = run_install(&home, &mirror, &public, &[]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let record = read_json(&install_root(&home).join("install.json"));
    assert_eq!(record["release_version"].as_str(), Some("0.1.0"));
    assert_eq!(
        record["release_seq"].as_u64(),
        manifest_010["release_seq"].as_u64()
    );
    assert_eq!(record["target"].as_str(), manifest_010["target"].as_str());
    let active = current_binary(&home);
    assert_eq!(
        sha256_file(&active),
        sha256_file(&binary),
        "the active binary must be the staged bytes"
    );

    let version = run_installed(&home, &["--version"]);
    assert_eq!(version.status.code(), Some(0), "{version:?}");
    assert_eq!(String::from_utf8_lossy(&version.stdout), "postquay 0.1.0\n");

    // A running channel, a stopped channel and one queued message.
    let guard = start_service(&home);
    let create = run_installed(&home, &["channel", "create", "live", "--agent", "infra"]);
    assert_eq!(create.status.code(), Some(0), "{create:?}");
    let create = run_installed(&home, &["channel", "create", "stopped", "--agent", "infra"]);
    assert_eq!(create.status.code(), Some(0), "{create:?}");
    let start = run_installed(&home, &["channel", "start", "live"]);
    assert_eq!(start.status.code(), Some(0), "{start:?}");
    stop_service(&home, guard);
    seed_queued_message(&home, "live");
    let doctor = run_installed(&home, &["doctor", "--json"]);
    assert_eq!(doctor.status.code(), Some(0), "{doctor:?}");
    let guard = start_service(&home);
    assert_eq!(channel_state(&home, "live").0, "running");
    assert_eq!(channel_state(&home, "stopped").0, "stopped");
    assert_eq!(queued_count(&home), 1);

    // Update to the second signed release while the daemon is running.
    build_release(&mirror, "0.1.1", 2, &binary, &key, "2099-01-01T00:00:00Z");
    let update = run_installed(&home, &["self", "update", "--yes", "--json"]);
    assert_eq!(update.status.code(), Some(0), "{update:?}");
    let value = envelope(&update);
    assert_eq!(
        value["data"]["outcome"].as_str(),
        Some("updated"),
        "{value}"
    );
    assert_eq!(value["data"]["to_version"].as_str(), Some("0.1.1"));
    let record = read_json(&install_root(&home).join("install.json"));
    assert_eq!(record["release_version"].as_str(), Some("0.1.1"));
    assert_eq!(
        record["release_seq"].as_u64(),
        manifest_011["release_seq"].as_u64()
    );
    assert_eq!(
        fs::read_link(install_root(&home).join("current")).expect("current link"),
        PathBuf::from("releases/0.1.1")
    );
    assert_eq!(sha256_file(&active), sha256_file(&binary));
    wait_service(&home, "running");
    assert_eq!(channel_state(&home, "live").0, "running");
    assert_eq!(channel_state(&home, "stopped").0, "stopped");
    assert_eq!(
        channel_state(&home, "stopped").1,
        "stopped",
        "a stopped channel must stay stopped"
    );
    assert_eq!(queued_count(&home), 1, "the queued row must be preserved");

    // Kill the updater after the `staged` write, then let the next command
    // resume from the staged files without re-downloading (S11-R12).
    build_release(&mirror, "0.1.2", 3, &binary, &key, "2099-01-01T00:00:00Z");
    let pending = install_root(&home).join("updates/pending.json");
    let mut child = Command::new(&active)
        .args(["self", "update", "--yes", "--json"])
        .env("POSTQUAY_HOME", state_dir(&home))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn the updater");
    let observed_phase = wait_phase(&pending, "staged", &mut child);
    let _ = child.kill();
    let _ = child.wait();
    assert_eq!(
        observed_phase.as_deref(),
        Some("staged"),
        "the updater must be killed after the staged write"
    );
    let pending_value = read_json(&pending);
    let post_kill_phase = pending_value["phase"].as_str().expect("post-kill phase");
    assert!(
        matches!(post_kill_phase, "staged" | "verified" | "snapshot_taken"),
        "child must be killed before replacement so staged recovery runs: {pending_value}"
    );
    let staging = pending_value["staging"].as_str().expect("staging name");
    assert!(
        install_root(&home).join("updates").join(staging).is_dir(),
        "the lock must not delete the staging tree named by pending.json"
    );
    let recovered = run_installed(&home, &["self", "update", "--yes", "--json"]);
    assert_eq!(recovered.status.code(), Some(0), "{recovered:?}");
    let value = envelope(&recovered);
    assert_eq!(
        value["data"]["outcome"].as_str(),
        Some("current"),
        "the resumed update must already be committed: {value}"
    );
    let recovered_note = value["data"]["recovered"].as_str().expect("recovered note");
    assert!(
        recovered_note.contains("resumed an interrupted update to 0.1.2"),
        "expected staged resume branch, got: {recovered_note}"
    );
    assert_eq!(
        fs::read_link(install_root(&home).join("current")).expect("current link"),
        PathBuf::from("releases/0.1.2")
    );
    wait_service(&home, "running");
    assert_eq!(channel_state(&home, "stopped").0, "stopped");
    assert_eq!(queued_count(&home), 1);
    let later = run_installed(&home, &["self", "update", "--yes", "--json"]);
    assert_eq!(later.status.code(), Some(0), "{later:?}");
    assert_eq!(
        envelope(&later)["data"]["outcome"].as_str(),
        Some("current"),
        "a later update must succeed after recovery"
    );

    // Kill the updater after the `replaced` write. The daemon is already
    // stopped and the new release is active; `service start` finishes the
    // health check and commits.
    build_release(&mirror, "0.1.3", 4, &binary, &key, "2099-01-01T00:00:00Z");
    let mut child = Command::new(&active)
        .args(["self", "update", "--yes", "--json"])
        .env("POSTQUAY_HOME", state_dir(&home))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn the updater");
    let observed_phase = wait_phase(&pending, "replaced", &mut child);
    let _ = child.kill();
    let _ = child.wait();
    assert_eq!(
        observed_phase.as_deref(),
        Some("replaced"),
        "the updater must be killed after the replaced write"
    );
    let post_kill_replaced = read_json(&pending);
    assert!(
        matches!(
            post_kill_replaced["phase"].as_str(),
            Some("replaced" | "service_started" | "health_checked")
        ),
        "child must be killed before commit so service start runs replaced recovery: {post_kill_replaced}"
    );
    assert_eq!(
        fs::read_link(install_root(&home).join("current")).expect("current link"),
        PathBuf::from("releases/0.1.3")
    );
    let recovery_guard = start_service(&home);
    assert_eq!(
        read_json(&pending)["phase"].as_str(),
        Some("committed"),
        "service start must finish the interrupted update"
    );
    assert_eq!(
        fs::read_link(install_root(&home).join("current")).expect("current link"),
        PathBuf::from("releases/0.1.3")
    );
    assert_eq!(channel_state(&home, "stopped").0, "stopped");
    assert_eq!(queued_count(&home), 1);
    let later = run_installed(&home, &["self", "update", "--yes", "--json"]);
    assert_eq!(later.status.code(), Some(0), "{later:?}");
    assert_eq!(
        envelope(&later)["data"]["outcome"].as_str(),
        Some("current"),
        "a later update must succeed after the replaced recovery"
    );
    stop_service(&home, recovery_guard);

    // Rollback from a settled stopped daemon so the content-free fingerprint is
    // stable; the queue and channel switches must survive.
    stop_service(&home, guard);
    let rollback = run_installed(&home, &["self", "rollback", "--yes", "--json"]);
    assert_eq!(rollback.status.code(), Some(0), "{rollback:?}");
    let value = envelope(&rollback);
    assert_eq!(value["data"]["outcome"].as_str(), Some("rolled_back"));
    assert_eq!(value["data"]["to_version"].as_str(), Some("0.1.2"));
    assert_eq!(
        fs::read_link(install_root(&home).join("current")).expect("current link"),
        PathBuf::from("releases/0.1.2")
    );
    let state = read_json(&install_root(&home).join("updates/state.json"));
    assert_eq!(
        state["last_release_seq"].as_u64(),
        Some(4),
        "rollback must not lower the replay floor"
    );
    assert_eq!(queued_count(&home), 1);
    assert_eq!(channel_state(&home, "stopped").0, "stopped");

    // Refuse a tampered artefact and expired metadata without changing current.
    // A newer sequence is used so replay protection cannot preempt the archive
    // check; the tampered bytes must be refused by signature/hash first.
    build_release(&mirror, "0.1.4", 5, &binary, &key, "2099-01-01T00:00:00Z");
    let archive = mirror
        .join(target())
        .join("stable")
        .join(format!("postquay-0.1.4-{}.tar.gz", target()));
    let original = fs::read(&archive).expect("read archive");
    fs::write(&archive, vec![b'x'; original.len()]).expect("tamper archive");
    let tampered = run_installed(&home, &["self", "update", "--yes", "--json"]);
    assert_error(&tampered, "release_unverified", 8);
    assert_eq!(
        fs::read_link(install_root(&home).join("current")).expect("current link"),
        PathBuf::from("releases/0.1.2")
    );
    build_release(&mirror, "0.1.5", 6, &binary, &key, "2000-01-01T00:00:00Z");
    let expired = run_installed(&home, &["self", "update", "--yes", "--json"]);
    assert_error(&expired, "release_expired", 8);
    assert_eq!(
        fs::read_link(install_root(&home).join("current")).expect("current link"),
        PathBuf::from("releases/0.1.2")
    );

    // Rerun the installer at a verified release and keep the journal bytes.
    let journal_before = sha256_file(&state_dir(&home).join("journal.sqlite"));
    build_release(&mirror, "0.1.4", 5, &binary, &key, "2099-01-01T00:00:00Z");
    let rerun = run_install(&home, &mirror, &public, &[]);
    assert_eq!(rerun.status.code(), Some(0), "{rerun:?}");
    let record = read_json(&install_root(&home).join("install.json"));
    assert_eq!(record["release_version"].as_str(), Some("0.1.4"));
    assert_eq!(record["previous_release"].as_str(), Some("0.1.2"));
    assert_eq!(
        sha256_file(&state_dir(&home).join("journal.sqlite")),
        journal_before,
        "the installer must not touch local data"
    );
    assert_eq!(queued_count(&home), 1);

    // Uninstall stops a running daemon and removes the owned login unit first,
    // then removes only the managed install and keeps local data.
    let _uninstall_guard = start_service(&home);
    let login = run_installed_with_home(&home, &["service", "install-at-login"]);
    assert_eq!(login.status.code(), Some(0), "{login:?}");
    let unit = home.join(if cfg!(target_os = "macos") {
        "Library/LaunchAgents/dev.postquay.service.plist"
    } else {
        ".config/systemd/user/postquay.service"
    });
    assert!(
        unit.is_file(),
        "the test login unit must be written under HOME"
    );
    let uninstall = run_installed_with_home(&home, &["uninstall", "--yes", "--json"]);
    assert_eq!(uninstall.status.code(), Some(0), "{uninstall:?}");
    let value = envelope(&uninstall);
    assert_eq!(
        value["data"]["stopped_service"].as_bool(),
        Some(true),
        "{value}"
    );
    assert_eq!(
        value["data"]["login_unit_removed"].as_bool(),
        Some(true),
        "{value}"
    );
    assert!(!unit.exists(), "uninstall must remove the owned login unit");
    assert!(
        !install_root(&home).join("install.json").exists(),
        "uninstall must remove the install record"
    );
    assert!(
        state_dir(&home).join("journal.sqlite").is_file(),
        "uninstall without --purge-data must keep the journal"
    );
    assert_eq!(queued_count(&home), 1);
}
