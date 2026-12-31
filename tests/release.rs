//! F-057 release verification, truthful version and uninstall ownership.
//!
//! Every key, archive, manifest and managed install lives in a temporary
//! directory. `ssh-keygen` generates disposable Ed25519 keys only for the test;
//! no private key is committed and no release host is contacted.

#![cfg(unix)]

#[path = "support/scratch.rs"]
mod scratch;

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use uuid::Uuid;

fn target() -> &'static str {
    env!("POSTQUAY_TARGET")
}

fn home() -> TempHome {
    TempHome::new()
}

/// Removes the disposable home and all keys, archives and installs on success
/// and failure.
struct TempHome {
    path: PathBuf,
}

impl TempHome {
    fn new() -> Self {
        let id = Uuid::new_v4().to_string();
        let path = scratch::dir(format!("pq-release-{}-{}", std::process::id(), &id[..8]));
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

fn run(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_postquay"))
        .args(args)
        .env("POSTQUAY_HOME", home)
        // Removing an install looks for its login unit there.
        .env("HOME", home)
        .env_remove("XDG_CONFIG_HOME")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run postquay")
}

fn run_exe(exe: &Path, home: &Path, args: &[&str]) -> Output {
    Command::new(exe)
        .args(args)
        .env("POSTQUAY_HOME", home)
        // Removing an install looks for its login unit there.
        .env("HOME", home)
        .env_remove("XDG_CONFIG_HOME")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run the copied postquay binary")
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

fn public_text(path: &Path) -> String {
    fs::read_to_string(path)
        .expect("read the public key")
        .trim()
        .to_owned()
}

fn canonical(value: &Value) -> Vec<u8> {
    serde_json::to_vec(value).expect("canonical JSON")
}

fn write_json(path: &Path, value: &Value) {
    fs::write(path, canonical(value)).expect("write JSON");
}

fn sign_manifest(directory: &Path, name: &str, value: &Value, key: &Path) -> (PathBuf, PathBuf) {
    let manifest = directory.join(name);
    fs::write(&manifest, canonical(value)).expect("write manifest");
    let status = Command::new("ssh-keygen")
        .args(["-Y", "sign", "-f"])
        .arg(key)
        .args(["-n", "postquay-release"])
        .arg(&manifest)
        .current_dir(directory)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .status()
        .expect("run ssh-keygen sign");
    assert!(status.success(), "ssh-keygen must sign the manifest");
    let signature = PathBuf::from(format!("{}.sig", manifest.display()));
    assert!(signature.is_file());
    (manifest, signature)
}

fn ssh_verify(
    directory: &Path,
    key_id: &str,
    public_key: &Path,
    signature: &Path,
    manifest: &Path,
) -> Output {
    let allowed = directory.join("allowed_signers");
    fs::write(
        &allowed,
        format!("{} {}\n", key_id, public_text(public_key)),
    )
    .expect("write allowed signers");
    let mut child = Command::new("ssh-keygen")
        .args(["-Y", "verify", "-f"])
        .arg(&allowed)
        .args(["-I", key_id, "-n", "postquay-release", "-s"])
        .arg(signature)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn ssh-keygen verify");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(&fs::read(manifest).expect("read manifest"))
        .or_else(|error| match error.kind() {
            // The command refused its arguments without reading its input.
            std::io::ErrorKind::BrokenPipe => Ok(()),
            _ => Err(error),
        })
        .expect("write stdin");
    child.wait_with_output().expect("wait for ssh-keygen")
}

struct Fixture {
    archive: PathBuf,
    manifest: Value,
}

fn fixture(directory: &Path, key_id: &str, release_seq: u64) -> Fixture {
    let binary = directory.join("postquay-fake");
    fs::write(&binary, b"#!/bin/sh\nexit 0\n").expect("write fake binary");
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).expect("chmod fake binary");
    let out = directory.join("out");
    let release_seq_text = release_seq.to_string();
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/release.py");
    let status = Command::new("python3")
        .arg(&script)
        .args(["build", "--target", target(), "--version", "0.1.0", "--out"])
        .arg(&out)
        .args(["--binary"])
        .arg(&binary)
        .args([
            "--source-date-epoch",
            "0",
            "--release-seq",
            release_seq_text.as_str(),
            "--key-id",
            key_id,
            "--expires-at",
            "2099-01-01T00:00:00Z",
            "--notes",
            "synthetic",
            "--local-schema-min",
            "1",
            "--local-schema-max",
            "31",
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
        status.status.success(),
        "release script must build the fixture: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    let stable = out.join(target()).join("stable");
    let manifest_path = stable.join("manifest.json");
    let manifest: Value =
        serde_json::from_slice(&fs::read(&manifest_path).expect("read fixture manifest"))
            .expect("parse fixture manifest");
    Fixture {
        archive: stable.join(format!("postquay-0.1.0-{}.tar.gz", target())),
        manifest,
    }
}

fn with_field(base: &Value, key: &str, value: Value) -> Value {
    let mut object: Map<String, Value> = base.as_object().expect("manifest object").clone();
    object.insert(key.to_owned(), value);
    Value::Object(object)
}

fn trust_key(key_id: &str, public_key: &Path) -> Value {
    json!({
        "key_id": key_id,
        "algorithm": "ssh-ed25519",
        "public_key": public_text(public_key),
    })
}

fn trust_store(directory: &Path, rotation_seq: u64, keys: Vec<Value>) -> PathBuf {
    let path = directory.join("keys.json");
    write_json(
        &path,
        &json!({
            "format_version": 1,
            "rotation_seq": rotation_seq,
            "keys": keys,
            "revoked": [],
        }),
    );
    path
}

fn rotation(
    directory: &Path,
    name: &str,
    rotation_seq: u64,
    add_keys: Vec<Value>,
    revoke_keys: Vec<&str>,
    signer: &Path,
) -> (PathBuf, PathBuf) {
    let value = json!({
        "format_version": 1,
        "rotation_seq": rotation_seq,
        "add_keys": add_keys,
        "revoke_keys": revoke_keys,
    });
    sign_manifest(directory, name, &value, signer)
}

fn run_verify(
    home: &Path,
    manifest: &Path,
    signature: &Path,
    archive: &Path,
    extra: &[&str],
) -> Output {
    let mut args = vec![
        "self",
        "verify",
        "--manifest",
        manifest.to_str().expect("manifest path"),
        "--signature",
        signature.to_str().expect("signature path"),
        "--archive",
        archive.to_str().expect("archive path"),
        "--json",
    ];
    args.extend_from_slice(extra);
    run(home, &args)
}

fn file_sha256(path: &Path) -> String {
    let bytes = fs::read(path).expect("read file");
    format!("{:x}", Sha256::digest(bytes))
}

fn managed_install(
    directory: &Path,
    release_version: &str,
    release_seq: u64,
) -> (PathBuf, PathBuf) {
    let root = directory.join("install");
    let release = root.join("releases").join("0.1.0");
    fs::create_dir_all(&release).expect("release dir");
    fs::create_dir_all(root.join("trust")).expect("trust dir");
    fs::create_dir_all(root.join("updates")).expect("updates dir");
    let bin_dir = directory.join("bin");
    fs::create_dir_all(&bin_dir).expect("bin dir");

    let binary = release.join("postquay");
    fs::copy(env!("CARGO_BIN_EXE_postquay"), &binary).expect("copy binary");
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).expect("chmod binary");

    let trust = root.join("trust").join("keys.json");
    fs::write(&trust, b"{\"format_version\":1,\"keys\":[]}").expect("write trust store");
    fs::write(
        root.join("updates").join("state.json"),
        b"{\"format_version\":1,\"last_release_seq\":1}",
    )
    .expect("write update state");

    std::os::unix::fs::symlink("releases/0.1.0", root.join("current")).expect("current link");
    std::os::unix::fs::symlink(
        root.join("current").join("postquay"),
        bin_dir.join("postquay"),
    )
    .expect("bin link");

    let profile = directory.join("profile.sh");
    fs::write(
        &profile,
        "# user profile\nexport PATH=\"$HOME/.local/bin:$PATH\"\n# >>> postquay >>>\nexport PATH=\"$HOME/.local/bin:$PATH\"\n# <<< postquay <<<\n",
    )
    .expect("write profile");

    let record = json!({
        "format_version": 1,
        "version": "0.1.0",
        "release_version": release_version,
        "release_seq": release_seq,
        "target": target(),
        "channel": "stable",
        "install_id": Uuid::new_v4().to_string(),
        "install_root": root.to_str().expect("root path"),
        "bin_dir": bin_dir.to_str().expect("bin path"),
        "releases_dir": root.join("releases").to_str().expect("releases path"),
        "current": root.join("current").to_str().expect("current path"),
        "previous_release": Value::Null,
        "trust_store": {
            "path": trust.to_str().expect("trust path"),
            "expires_at": "2099-01-01T00:00:00Z",
        },
        "path_edit": {
            "file": profile.to_str().expect("profile path"),
            "marker": "postquay",
            "added": true,
        },
        "owned_files": [
            {
                "path": "releases/0.1.0/postquay",
                "sha256": file_sha256(&binary),
            },
            {
                "path": "trust/keys.json",
                "sha256": file_sha256(&trust),
            },
        ],
        "created_at": "2026-01-01T00:00:00Z",
        "updated_at": "2026-01-01T00:00:00Z",
    });
    write_json(&root.join("install.json"), &record);
    (root, binary)
}

#[test]
fn valid_manifest_verifies_with_rust_and_ssh_keygen() {
    let directory = home();
    fs::create_dir_all(&directory).expect("temp dir");
    let (key, public) = keypair(&directory);
    let fixture = fixture(&directory, "test-key", 1);
    let (manifest, signature) = sign_manifest(&directory, "manifest.json", &fixture.manifest, &key);

    let output = run_verify(
        &directory,
        &manifest,
        &signature,
        &fixture.archive,
        &["--trust-key", public.to_str().expect("public path")],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let value = envelope(&output);
    assert_eq!(value["data"]["verified"].as_bool(), Some(true));
    assert_eq!(value["data"]["version"].as_str(), Some("0.1.0"));
    assert_eq!(value["data"]["release_seq"].as_u64(), Some(1));
    assert_eq!(value["data"]["target"].as_str(), Some(target()));

    let ssh = ssh_verify(&directory, "test-key", &public, &signature, &manifest);
    assert_eq!(ssh.status.code(), Some(0), "{ssh:?}");

    let store = trust_store(&directory, 0, vec![trust_key("test-key", &public)]);
    let output = run_verify(
        &directory,
        &manifest,
        &signature,
        &fixture.archive,
        &["--trust-store", store.to_str().expect("store path")],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
}

#[test]
fn tampered_manifest_is_refused_by_both_verifiers() {
    let directory = home();
    fs::create_dir_all(&directory).expect("temp dir");
    let (key, public) = keypair(&directory);
    let fixture = fixture(&directory, "test-key", 1);
    let (manifest, signature) = sign_manifest(&directory, "manifest.json", &fixture.manifest, &key);
    let tampered = with_field(&fixture.manifest, "notes", json!("tampered"));
    fs::write(&manifest, canonical(&tampered)).expect("tamper manifest");

    let output = run_verify(
        &directory,
        &manifest,
        &signature,
        &fixture.archive,
        &["--trust-key", public.to_str().expect("public path")],
    );
    assert_error(&output, "release_unverified", 8);

    let ssh = ssh_verify(&directory, "test-key", &public, &signature, &manifest);
    assert_ne!(ssh.status.code(), Some(0));
}

#[test]
fn tampered_archive_is_refused_before_execution() {
    let directory = home();
    fs::create_dir_all(&directory).expect("temp dir");
    let (key, public) = keypair(&directory);
    let marker = directory.join("executed");
    let binary = directory.join("postquay-fake");
    fs::write(
        &binary,
        format!("#!/bin/sh\nprintf x > '{}'\n", marker.display()),
    )
    .expect("write marker binary");
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).expect("chmod");

    let out = directory.join("out");
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/release.py");
    assert!(
        Command::new("python3")
            .arg(&script)
            .args(["build", "--target", target(), "--version", "0.1.0", "--out",])
            .arg(&out)
            .args(["--binary"])
            .arg(&binary)
            .args([
                "--source-date-epoch",
                "0",
                "--release-seq",
                "1",
                "--key-id",
                "test-key",
                "--expires-at",
                "2099-01-01T00:00:00Z",
                "--local-schema-min",
                "1",
                "--local-schema-max",
                "31",
                "--protocol-major",
                "1",
            ])
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .output()
            .expect("run release script")
            .status
            .success()
    );
    let stable = out.join(target()).join("stable");
    let manifest_path = stable.join("manifest.json");
    let manifest_value: Value =
        serde_json::from_slice(&fs::read(&manifest_path).expect("manifest")).expect("JSON");
    let archive = stable.join(format!("postquay-0.1.0-{}.tar.gz", target()));
    let (manifest, signature) = sign_manifest(&directory, "manifest.json", &manifest_value, &key);

    // The signature still verifies for the unchanged manifest, but the archive
    // hash no longer matches, so the Rust verifier refuses and never runs it.
    let ssh = ssh_verify(&directory, "test-key", &public, &signature, &manifest);
    assert_eq!(ssh.status.code(), Some(0));

    // Flip one byte in place so the size still matches and only SHA-256 can
    // reject it; the verifier never extracts or executes the archive.
    let mut tampered = fs::read(&archive).expect("read archive");
    let index = tampered.len() / 2;
    tampered[index] ^= 0xff;
    fs::write(&archive, tampered).expect("tamper archive");

    let output = run_verify(
        &directory,
        &manifest,
        &signature,
        &archive,
        &["--trust-key", public.to_str().expect("public path")],
    );
    assert_error(&output, "release_unverified", 8);
    assert!(
        !marker.exists(),
        "the verifier must never execute the archive"
    );
}

#[test]
fn wrong_size_target_version_and_schema_are_refused() {
    let directory = home();
    fs::create_dir_all(&directory).expect("temp dir");
    let (key, public) = keypair(&directory);
    let fixture = fixture(&directory, "test-key", 1);

    let cases = [
        (
            "size_bytes",
            json!(fixture.manifest["size_bytes"].as_u64().unwrap() + 1),
            "release_unverified",
            8,
        ),
        (
            "target",
            json!(if cfg!(target_arch = "aarch64") {
                "x86_64-unknown-linux-gnu"
            } else {
                "aarch64-unknown-linux-gnu"
            }),
            "release_incompatible",
            2,
        ),
        ("version", json!("9.9.9"), "release_incompatible", 2),
        ("channel", json!("beta"), "release_incompatible", 2),
        ("protocol_major", json!(2), "release_incompatible", 2),
        ("local_schema_max", json!(20), "release_incompatible", 2),
    ];
    for (index, (field, value, code, exit)) in cases.into_iter().enumerate() {
        let manifest_value = with_field(&fixture.manifest, field, value);
        let (manifest, signature) = sign_manifest(
            &directory,
            &format!("manifest-{index}.json"),
            &manifest_value,
            &key,
        );
        let output = run_verify(
            &directory,
            &manifest,
            &signature,
            &fixture.archive,
            &["--trust-key", public.to_str().expect("public path")],
        );
        assert_error(&output, code, exit);
    }

    // A manifest that requires a newer local schema than this build carries.
    let newer = with_field(
        &with_field(&fixture.manifest, "local_schema_min", json!(999)),
        "local_schema_max",
        json!(999),
    );
    let (manifest, signature) = sign_manifest(&directory, "newer-schema.json", &newer, &key);
    let output = run_verify(
        &directory,
        &manifest,
        &signature,
        &fixture.archive,
        &["--trust-key", public.to_str().expect("public path")],
    );
    assert_error(&output, "release_incompatible", 2);
}

#[test]
fn expired_metadata_is_refused() {
    let directory = home();
    fs::create_dir_all(&directory).expect("temp dir");
    let (key, public) = keypair(&directory);
    let fixture = fixture(&directory, "test-key", 1);
    let manifest_value = with_field(
        &fixture.manifest,
        "expires_at",
        json!("2000-01-01T00:00:00Z"),
    );
    let (manifest, signature) = sign_manifest(&directory, "expired.json", &manifest_value, &key);
    let output = run_verify(
        &directory,
        &manifest,
        &signature,
        &fixture.archive,
        &["--trust-key", public.to_str().expect("public path")],
    );
    assert_error(&output, "release_expired", 8);
}

#[test]
fn replayed_release_seq_is_refused_without_downgrade() {
    let directory = home();
    fs::create_dir_all(&directory).expect("temp dir");
    let (key, public) = keypair(&directory);
    let fixture = fixture(&directory, "test-key", 5);
    let (manifest, signature) = sign_manifest(&directory, "manifest.json", &fixture.manifest, &key);

    let install_root = directory.join("install-root");
    fs::create_dir_all(install_root.join("updates")).expect("updates dir");
    write_json(
        &install_root.join("updates").join("state.json"),
        &json!({"format_version": 1, "last_release_seq": 5}),
    );
    let output = run_verify(
        &directory,
        &manifest,
        &signature,
        &fixture.archive,
        &[
            "--trust-key",
            public.to_str().expect("public path"),
            "--install-root",
            install_root.to_str().expect("install root"),
        ],
    );
    assert_error(&output, "release_replay", 6);

    let output = run_verify(
        &directory,
        &manifest,
        &signature,
        &fixture.archive,
        &[
            "--trust-key",
            public.to_str().expect("public path"),
            "--install-root",
            install_root.to_str().expect("install root"),
            "--allow-downgrade",
        ],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        envelope(&output)["data"]["downgrade"].as_bool(),
        Some(false)
    );

    let lower = with_field(&fixture.manifest, "release_seq", json!(4));
    let (manifest, signature) = sign_manifest(&directory, "lower.json", &lower, &key);
    let output = run_verify(
        &directory,
        &manifest,
        &signature,
        &fixture.archive,
        &[
            "--trust-key",
            public.to_str().expect("public path"),
            "--install-root",
            install_root.to_str().expect("install root"),
        ],
    );
    assert_error(&output, "release_replay", 6);
    let output = run_verify(
        &directory,
        &manifest,
        &signature,
        &fixture.archive,
        &[
            "--trust-key",
            public.to_str().expect("public path"),
            "--install-root",
            install_root.to_str().expect("install root"),
            "--allow-downgrade",
        ],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(envelope(&output)["data"]["downgrade"].as_bool(), Some(true));
}

#[test]
fn unknown_and_revoked_keys_are_refused() {
    let directory = home();
    fs::create_dir_all(&directory).expect("temp dir");
    let (_trusted_key, trusted_public) = keypair(&directory);
    let (other_key, other_public) = keypair(&directory);
    let fixture = fixture(&directory, "test-key", 1);
    let (manifest, signature) =
        sign_manifest(&directory, "manifest.json", &fixture.manifest, &other_key);

    let output = run_verify(
        &directory,
        &manifest,
        &signature,
        &fixture.archive,
        &[
            "--trust-key",
            trusted_public.to_str().expect("trusted path"),
        ],
    );
    assert_error(&output, "release_unverified", 8);

    let store = trust_store(&directory, 0, vec![trust_key("test-key", &trusted_public)]);
    let output = run_verify(
        &directory,
        &manifest,
        &signature,
        &fixture.archive,
        &["--trust-store", store.to_str().expect("store path")],
    );
    assert_error(&output, "release_unverified", 8);

    let revoked = json!({
        "format_version": 1,
        "rotation_seq": 0,
        "keys": [trust_key("test-key", &other_public)],
        "revoked": ["test-key"],
    });
    let revoked_path = directory.join("revoked.json");
    write_json(&revoked_path, &revoked);
    let output = run_verify(
        &directory,
        &manifest,
        &signature,
        &fixture.archive,
        &[
            "--trust-store",
            revoked_path.to_str().expect("revoked store path"),
        ],
    );
    assert_error(&output, "release_unverified", 8);
}

#[test]
fn signed_rotation_adds_a_key_and_revokes_the_old_one() {
    let directory = home();
    fs::create_dir_all(&directory).expect("temp dir");
    let (old_key, old_public) = keypair(&directory);
    let (new_key, new_public) = keypair(&directory);
    let (other_key, _other_public) = keypair(&directory);

    let fixture = fixture(&directory, "old", 1);
    let (old_manifest, old_signature) =
        sign_manifest(&directory, "old.json", &fixture.manifest, &old_key);
    let new_value = with_field(&fixture.manifest, "key_id", json!("new"));
    let (new_manifest, new_signature) = sign_manifest(&directory, "new.json", &new_value, &new_key);

    let store = trust_store(&directory, 0, vec![trust_key("old", &old_public)]);
    let (rotation_path, rotation_signature) = rotation(
        &directory,
        "rotation.json",
        1,
        vec![trust_key("new", &new_public)],
        vec!["old"],
        &old_key,
    );

    let output = run_verify(
        &directory,
        &new_manifest,
        &new_signature,
        &fixture.archive,
        &[
            "--trust-store",
            store.to_str().expect("store path"),
            "--rotation",
            rotation_path.to_str().expect("rotation path"),
            "--rotation-signature",
            rotation_signature
                .to_str()
                .expect("rotation signature path"),
        ],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");

    // The old key is revoked by the rotation, so its manifest is refused.
    let output = run_verify(
        &directory,
        &old_manifest,
        &old_signature,
        &fixture.archive,
        &[
            "--trust-store",
            store.to_str().expect("store path"),
            "--rotation",
            rotation_path.to_str().expect("rotation path"),
            "--rotation-signature",
            rotation_signature
                .to_str()
                .expect("rotation signature path"),
        ],
    );
    assert_error(&output, "release_unverified", 8);

    // A rotation signed by an untrusted key is refused.
    let (untrusted_rotation, untrusted_signature) = rotation(
        &directory,
        "untrusted-rotation.json",
        2,
        vec![trust_key("new", &new_public)],
        vec![],
        &other_key,
    );
    let output = run_verify(
        &directory,
        &new_manifest,
        &new_signature,
        &fixture.archive,
        &[
            "--trust-store",
            store.to_str().expect("store path"),
            "--rotation",
            untrusted_rotation.to_str().expect("rotation path"),
            "--rotation-signature",
            untrusted_signature
                .to_str()
                .expect("rotation signature path"),
        ],
    );
    assert_error(&output, "release_unverified", 8);

    // A rotation that the store already has changes nothing, so a key that only
    // an old copy of it names is still not trusted.
    let replay_store = trust_store(&directory, 1, vec![trust_key("old", &old_public)]);
    let (replay_rotation, replay_signature) = rotation(
        &directory,
        "replay-rotation.json",
        1,
        vec![trust_key("new", &new_public)],
        vec![],
        &old_key,
    );
    let output = run_verify(
        &directory,
        &new_manifest,
        &new_signature,
        &fixture.archive,
        &[
            "--trust-store",
            replay_store.to_str().expect("store path"),
            "--rotation",
            replay_rotation.to_str().expect("rotation path"),
            "--rotation-signature",
            replay_signature.to_str().expect("rotation signature path"),
        ],
    );
    assert_error(&output, "release_unverified", 8);
}

#[test]
fn version_is_truthful_for_source_and_managed_install() {
    let directory = home();
    fs::create_dir_all(&directory).expect("temp dir");

    let output = run(&directory, &["--version"]);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        String::from_utf8(output.stdout).expect("UTF-8"),
        format!("postquay {}\n", env!("CARGO_PKG_VERSION"))
    );
    assert!(output.stderr.is_empty());

    let output = run(&directory, &["--version", "--json"]);
    assert_eq!(output.status.code(), Some(0));
    let value = envelope(&output);
    assert_eq!(value["version"].as_str(), Some(env!("CARGO_PKG_VERSION")));
    assert_eq!(value["managed"].as_bool(), Some(false));
    assert!(value["release_version"].is_null());

    let (root, binary) = managed_install(&directory, "9.9.9", 7);
    let output = run_exe(&binary, &directory.join("state"), &["--version", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let value = envelope(&output);
    assert_eq!(value["version"].as_str(), Some(env!("CARGO_PKG_VERSION")));
    assert_eq!(value["release_version"].as_str(), Some("9.9.9"));
    assert_eq!(value["release_seq"].as_u64(), Some(7));
    assert_eq!(value["target"].as_str(), Some(target()));
    assert_eq!(value["managed"].as_bool(), Some(true));

    fs::write(root.join("install.json"), b"not json").expect("tamper record");
    let output = run_exe(&binary, &directory.join("state"), &["--version", "--json"]);
    assert_error(&output, "invalid_request", 2);
    let output = run_exe(&binary, &directory.join("state"), &["--version"]);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        String::from_utf8(output.stdout).expect("UTF-8"),
        format!("postquay {}\n", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn uninstall_removes_only_owned_files_and_preserves_data() {
    let directory = home();
    fs::create_dir_all(&directory).expect("temp dir");
    let (root, binary) = managed_install(&directory, "0.1.0", 1);
    let state = directory.join("state");
    fs::create_dir_all(&state).expect("state dir");
    fs::write(state.join("journal.sqlite"), b"synthetic").expect("state file");
    let profile = directory.join("profile.sh");
    let bin_dir = directory.join("bin");
    let foreign = root.join("updates").join("note.txt");
    fs::write(&foreign, b"own").expect("a file of somebody else");
    let unfinished = root.join("updates").join(".pending.json.tmp-0");
    fs::write(&unfinished, b"synthetic").expect("a write that was cut off");
    for (version, part) in [("9.9.8", ".postquay.tmp.7"), ("9.9.9", ".postquay.tmp-7")] {
        let release = root.join("releases").join(version);
        fs::create_dir_all(&release).expect("a release that was cut off");
        fs::write(release.join(part), b"synthetic").expect("a part of a program");
    }

    let output = run_exe(&binary, &state, &["uninstall", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let value = envelope(&output);
    assert_eq!(value["data"]["removed_files"].as_u64(), Some(2));
    assert_eq!(value["data"]["removed_bin_link"].as_bool(), Some(true));
    assert_eq!(value["data"]["removed_path_block"].as_bool(), Some(true));
    assert_eq!(value["data"]["data_purged"].as_bool(), Some(false));

    assert!(!root.join("install.json").exists());
    assert!(!root.join("releases").exists());
    assert!(!root.join("trust").exists());
    // The updater's notes would keep the installer out of this folder. A file
    // that is not ours stays.
    assert!(!root.join("updates").join("state.json").exists());
    assert!(!unfinished.exists());
    assert_eq!(fs::read(&foreign).expect("a file of somebody else"), b"own");
    assert!(!bin_dir.join("postquay").exists());
    assert!(
        !fs::read_to_string(&profile)
            .expect("profile")
            .contains("postquay")
    );
    assert!(state.join("journal.sqlite").exists());
}

#[test]
fn uninstall_refuses_digest_mismatch_and_unmanaged_target() {
    let directory = home();
    fs::create_dir_all(&directory).expect("temp dir");
    let (root, binary) = managed_install(&directory, "0.1.0", 1);
    fs::write(root.join("trust").join("keys.json"), b"changed").expect("tamper trust key");

    let output = run_exe(&binary, &directory.join("state"), &["uninstall", "--json"]);
    assert_error(&output, "uninstall_conflict", 6);
    assert!(root.join("install.json").exists());

    let output = run(&directory, &["uninstall", "--json"]);
    assert_error(&output, "uninstall_conflict", 6);
}

#[test]
fn uninstall_purge_requires_confirmation() {
    let directory = home();
    fs::create_dir_all(&directory).expect("temp dir");
    let (root, binary) = managed_install(&directory, "0.1.0", 1);
    let state = directory.join("state");
    fs::create_dir_all(&state).expect("state dir");
    fs::write(state.join("journal.sqlite"), b"synthetic").expect("state file");

    let output = run_exe(&binary, &state, &["uninstall", "--purge-data", "--json"]);
    assert_error(&output, "confirmation_required", 2);
    assert!(root.join("install.json").exists());
    assert!(state.join("journal.sqlite").exists());

    // A service that starts or ends does not answer, but it holds its lock.
    struct ChildGuard(Option<std::process::Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(mut child) = self.0.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
    let lock = fs::File::create(state.join("service.lock")).expect("lock file");
    lock.lock().expect("lock");
    let mut uninstall = ChildGuard(Some(
        Command::new(&binary)
            .args(["uninstall", "--purge-data", "--yes", "--json"])
            .env("POSTQUAY_HOME", &state)
            .env("HOME", &state)
            .env_remove("XDG_CONFIG_HOME")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("uninstall"),
    ));
    std::thread::sleep(std::time::Duration::from_secs(1));
    assert!(
        uninstall
            .0
            .as_mut()
            .expect("uninstall")
            .try_wait()
            .expect("still waiting")
            .is_none()
    );
    assert!(binary.exists() && state.join("journal.sqlite").exists());
    drop(lock);
    let output = uninstall
        .0
        .take()
        .expect("uninstall")
        .wait_with_output()
        .expect("uninstall");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let value = envelope(&output);
    assert_eq!(value["data"]["data_purged"].as_bool(), Some(true));
    assert_eq!(value["data"]["state_present"].as_bool(), Some(true));
    assert!(!state.exists());
}

#[test]
fn expired_or_not_yet_valid_signing_keys_are_refused() {
    let directory = home();
    fs::create_dir_all(&directory).expect("temp dir");
    let (key, public) = keypair(&directory);
    let fixture = fixture(&directory, "test-key", 1);
    let (manifest, signature) = sign_manifest(&directory, "manifest.json", &fixture.manifest, &key);

    let expired = with_field(
        &trust_key("test-key", &public),
        "not_after",
        json!("2000-01-01T00:00:00Z"),
    );
    let store = trust_store(&directory, 0, vec![expired]);
    let output = run_verify(
        &directory,
        &manifest,
        &signature,
        &fixture.archive,
        &["--trust-store", store.to_str().expect("store path")],
    );
    assert_error(&output, "release_expired", 8);

    let future = with_field(
        &trust_key("test-key", &public),
        "not_before",
        json!("2099-01-01T00:00:00Z"),
    );
    let store = trust_store(&directory, 0, vec![future]);
    let output = run_verify(
        &directory,
        &manifest,
        &signature,
        &fixture.archive,
        &["--trust-store", store.to_str().expect("store path")],
    );
    assert_error(&output, "release_unverified", 8);
}

#[test]
fn uninstall_purge_refuses_a_state_directory_inside_the_install_root() {
    let directory = home();
    fs::create_dir_all(&directory).expect("temp dir");
    let (root, binary) = managed_install(&directory, "0.1.0", 1);
    let state = root.join("state");
    fs::create_dir_all(&state).expect("state dir");
    fs::write(state.join("journal.sqlite"), b"synthetic").expect("state file");

    let output = run_exe(
        &binary,
        &state,
        &["uninstall", "--purge-data", "--yes", "--json"],
    );
    assert_error(&output, "uninstall_conflict", 6);
    assert!(root.join("install.json").exists());
    assert!(state.join("journal.sqlite").exists());
}
