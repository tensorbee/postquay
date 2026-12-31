//! F-061 POSIX installer: file:// mirror install, verification refusal, reruns,
//! PATH handling and uninstall.
//!
//! Every key, mirror, archive and temporary home lives in a temporary
//! directory. `ssh-keygen` generates a disposable Ed25519 key; no network is
//! contacted and no production key is used or committed.

#![cfg(unix)]

#[path = "support/scratch.rs"]
mod scratch;

use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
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
        let path = scratch::dir(format!("pq-installer-{}-{}", std::process::id(), &id[..8]));
        fs::create_dir_all(&path).expect("temp home");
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

fn install_script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("packaging/install.sh")
}

fn base_command(home: &Path) -> Command {
    let mut command = Command::new("sh");
    command
        .arg(install_script())
        .env("HOME", home)
        .env_remove("POSTQUAY_HOME")
        .env_remove("XDG_STATE_HOME")
        .env_remove("XDG_CONFIG_HOME")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

fn run_install(home: &Path, args: &[&str]) -> Output {
    let mut command = base_command(home);
    command.args(args);
    command.output().expect("run packaging/install.sh")
}

fn run_install_with_path(home: &Path, args: &[&str], shim: &Path) -> Output {
    let mut command = base_command(home);
    let path = std::env::var("PATH").unwrap_or_default();
    command
        .env("PATH", format!("{}:{}", shim.display(), path))
        .args(args);
    command
        .output()
        .expect("run packaging/install.sh with a shim")
}

fn run_install_with_env(home: &Path, args: &[&str], key: &str, value: &str) -> Output {
    let mut command = base_command(home);
    command.env(key, value).args(args);
    command
        .output()
        .expect("run packaging/install.sh with an environment")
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
    release_target: &str,
    version: &str,
    release_seq: u64,
    binary: &Path,
    key: &Path,
    expires_at: &str,
) -> Value {
    build_release_with_key_id(
        out,
        release_target,
        version,
        release_seq,
        binary,
        key,
        "test-key",
        expires_at,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_release_with_key_id(
    out: &Path,
    release_target: &str,
    version: &str,
    release_seq: u64,
    binary: &Path,
    key: &Path,
    key_id: &str,
    expires_at: &str,
) -> Value {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/release.py");
    let status = Command::new("python3")
        .arg(&script)
        .args([
            "build",
            "--target",
            release_target,
            "--version",
            version,
            "--out",
        ])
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
            "30",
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
    let manifest_path = out
        .join(release_target)
        .join("stable")
        .join("manifest.json");
    let manifest: Value = serde_json::from_slice(&fs::read(&manifest_path).expect("read manifest"))
        .expect("parse manifest");
    manifest
}

fn fake_binary(directory: &Path, marker: &Path) -> PathBuf {
    let path = directory.join(format!("fake-postquay-{}", Uuid::new_v4()));
    let script = format!(
        "#!/bin/sh\ncase \"${{1:-}}\" in\n  --version) printf 'postquay 0.1.0\\n' ;;\n  doctor) printf 'status: ok\\n'; exit 0 ;;\n  uninstall) printf 'x' > \"{}\"; exit 0 ;;\n  *) exit 0 ;;\nesac\n",
        marker.display()
    );
    fs::write(&path, script).expect("write fake binary");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod fake binary");
    path
}

fn marker_binary(directory: &Path, marker: &Path) -> PathBuf {
    let path = directory.join(format!("marker-postquay-{}", Uuid::new_v4()));
    let script = format!("#!/bin/sh\nprintf x > \"{}\"\nexit 0\n", marker.display());
    fs::write(&path, script).expect("write marker binary");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod marker binary");
    path
}

fn assert_error(output: &Output, code: &str, exit: i32) {
    assert_eq!(output.status.code(), Some(exit), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(code),
        "expected {code} in stderr: {stderr:?}"
    );
}

fn install_root(home: &Path) -> PathBuf {
    home.join(".local/share/postquay")
}

fn bin_dir(home: &Path) -> PathBuf {
    home.join(".local/bin")
}

fn state_dir(home: &Path) -> PathBuf {
    home.join(".local/state/postquay")
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).expect("read JSON")).expect("parse JSON")
}

fn sha256_file(path: &Path) -> String {
    let bytes = fs::read(path).expect("read file");
    format!("{:x}", Sha256::digest(bytes))
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).expect("create copy destination");
    for entry in fs::read_dir(from).expect("read source directory") {
        let entry = entry.expect("directory entry");
        let path = entry.path();
        if path.is_file() {
            fs::copy(&path, to.join(path.file_name().expect("file name"))).expect("copy file");
        }
    }
}

fn mirror_args(base: &Path, trust_key: &Path) -> Vec<String> {
    vec![
        "--base-url".to_owned(),
        format!("file://{}", base.display()),
        "--trust-key".to_owned(),
        trust_key.display().to_string(),
    ]
}

fn run_install_args(home: &Path, args: &[String]) -> Output {
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    run_install(home, &refs)
}

/// On macOS a late helper process can interrupt one progress line. Printing is
/// not worth stopping an install for, so it must finish with no output at all.
#[test]
fn an_install_finishes_when_its_progress_cannot_be_printed() {
    let directory = temp_home();
    let (key, public) = keypair(&directory);
    let mirror = directory.join("mirror");
    let fake = fake_binary(&directory, &directory.join("uninstall-called"));
    let expires = "2099-01-01T00:00:00Z";
    build_release(&mirror, target(), "0.1.0", 1, &fake, &key, expires);
    let mut args = mirror_args(&mirror, &public);
    args.extend(["--yes".to_owned(), "--no-path".to_owned()]);
    let installer = base_command(&directory);
    let mut command = Command::new("sh");
    command.args(["-c", "exec \"$@\" 1</dev/null", "sh"]);
    command
        .arg(installer.get_program())
        .args(installer.get_args());
    for (name, value) in installer.get_envs() {
        match value {
            Some(value) => command.env(name, value),
            None => command.env_remove(name),
        };
    }
    let output = command.args(&args).output().expect("run the installer");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(directory.join(".local/bin/postquay").exists());
}

#[test]
fn clean_install_reports_version_and_doctor() {
    let directory = temp_home();
    let (key, public) = keypair(&directory);
    let mirror = directory.join("mirror");
    let marker = directory.join("uninstall-called");
    let fake = fake_binary(&directory, &marker);
    build_release(
        &mirror,
        target(),
        "0.1.0",
        1,
        &fake,
        &key,
        "2099-01-01T00:00:00Z",
    );
    build_release(
        &mirror,
        target(),
        "0.1.1",
        2,
        &fake,
        &key,
        "2099-01-01T00:00:00Z",
    );
    let mut args = mirror_args(&mirror, &public);
    args.extend(["--yes".to_owned(), "--path".to_owned()]);
    let output = run_install_args(&directory, &args);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Postquay 0.1.1 installed."), "{stdout}");
    assert!(stdout.contains("postquay 0.1.0"), "{stdout}");
    assert!(stdout.contains("status: ok"), "{stdout}");

    let root = install_root(&directory);
    let record = read_json(&root.join("install.json"));
    assert_eq!(record["format_version"].as_u64(), Some(1));
    assert_eq!(record["version"].as_str(), Some("0.1.0"));
    assert_eq!(record["release_version"].as_str(), Some("0.1.1"));
    assert_eq!(record["release_seq"].as_u64(), Some(2));
    assert_eq!(record["target"].as_str(), Some(target()));
    assert_eq!(record["channel"].as_str(), Some("stable"));
    assert_eq!(
        record["install_root"].as_str(),
        Some(root.to_str().expect("root path"))
    );
    assert_eq!(
        record["bin_dir"].as_str(),
        Some(bin_dir(&directory).to_str().expect("bin path"))
    );
    assert_eq!(record["path_edit"]["added"].as_bool(), Some(true));
    let owned = record["owned_files"].as_array().expect("owned files");
    assert!(
        owned.iter().any(|entry| entry["path"]
            .as_str()
            .is_some_and(|path| path == "releases/0.1.1/postquay")),
        "{owned:?}"
    );
    assert!(
        owned.iter().any(|entry| entry["path"]
            .as_str()
            .is_some_and(|path| path == "trust/keys.json")),
        "{owned:?}"
    );
    assert!(root.join("trust/keys.json").is_file());
    assert_eq!(
        fs::read_link(root.join("current")).expect("current link"),
        PathBuf::from("releases/0.1.1")
    );
    assert!(bin_dir(&directory).join("postquay").is_symlink());

    let installed = root.join("current/postquay");
    let version = Command::new(&installed)
        .arg("--version")
        .output()
        .expect("run installed --version");
    assert_eq!(version.status.code(), Some(0), "{version:?}");
    assert_eq!(String::from_utf8_lossy(&version.stdout), "postquay 0.1.0\n");
    let doctor = Command::new(&installed)
        .arg("doctor")
        .output()
        .expect("run installed doctor");
    assert_eq!(doctor.status.code(), Some(0), "{doctor:?}");

    assert!(
        !state_dir(&directory).exists(),
        "the installer must not create the state directory"
    );
    assert!(
        !directory
            .join(".config/systemd/user/postquay.service")
            .exists()
    );
    assert!(
        !directory
            .join("Library/LaunchAgents/dev.postquay.service.plist")
            .exists()
    );
    assert!(!directory.join(".postquay/skills.json").exists());
    assert!(!directory.join(".config/postquay/server.toml").exists());
    let profile = fs::read_to_string(directory.join(".profile")).expect("profile");
    assert!(profile.contains("# >>> postquay installer >>>"));
    assert!(profile.contains("# <<< postquay installer <<<"));
}

#[test]
fn rerun_same_version_is_unchanged() {
    let directory = temp_home();
    let (key, public) = keypair(&directory);
    let mirror = directory.join("mirror");
    let marker = directory.join("uninstall-called");
    let fake = fake_binary(&directory, &marker);
    build_release(
        &mirror,
        target(),
        "0.1.0",
        1,
        &fake,
        &key,
        "2099-01-01T00:00:00Z",
    );
    build_release(
        &mirror,
        target(),
        "0.1.1",
        2,
        &fake,
        &key,
        "2099-01-01T00:00:00Z",
    );
    let mut args = mirror_args(&mirror, &public);
    args.push("--yes".to_owned());
    let first = run_install_args(&directory, &args);
    assert_eq!(first.status.code(), Some(0), "{first:?}");
    let record_path = install_root(&directory).join("install.json");
    let before = fs::read(&record_path).expect("read record");
    let second = run_install_args(&directory, &args);
    assert_eq!(second.status.code(), Some(0), "{second:?}");
    let stdout = String::from_utf8_lossy(&second.stdout);
    assert!(stdout.contains("unchanged"), "{stdout}");
    let after = fs::read(&record_path).expect("read record");
    assert_eq!(
        before, after,
        "a same-version rerun must not rewrite install.json"
    );
}

#[test]
fn pinned_install_switches_release_and_preserves_path() {
    let directory = temp_home();
    let (key, public) = keypair(&directory);
    let mirror = directory.join("mirror");
    let marker = directory.join("uninstall-called");
    let fake = fake_binary(&directory, &marker);
    build_release(
        &mirror,
        target(),
        "0.1.0",
        1,
        &fake,
        &key,
        "2099-01-01T00:00:00Z",
    );
    build_release(
        &mirror,
        target(),
        "0.1.1",
        2,
        &fake,
        &key,
        "2099-01-01T00:00:00Z",
    );
    let mut args = mirror_args(&mirror, &public);
    args.extend(["--yes".to_owned(), "--path".to_owned()]);
    assert_eq!(run_install_args(&directory, &args).status.code(), Some(0));
    let mut pinned = mirror_args(&mirror, &public);
    pinned.extend([
        "--version".to_owned(),
        "0.1.0".to_owned(),
        "--allow-downgrade".to_owned(),
        "--yes".to_owned(),
    ]);
    let output = run_install_args(&directory, &pinned);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let root = install_root(&directory);
    assert_eq!(
        fs::read_link(root.join("current")).expect("current link"),
        PathBuf::from("releases/0.1.0")
    );
    let record = read_json(&root.join("install.json"));
    assert_eq!(record["release_version"].as_str(), Some("0.1.0"));
    assert_eq!(record["previous_release"].as_str(), Some("0.1.1"));
    assert_eq!(record["path_edit"]["added"].as_bool(), Some(true));
    let profile = fs::read_to_string(directory.join(".profile")).expect("profile");
    assert!(profile.contains("# >>> postquay installer >>>"));
    let owned = record["owned_files"].as_array().expect("owned files");
    assert!(
        owned.iter().any(|entry| entry["path"]
            .as_str()
            .is_some_and(|path| path == "releases/0.1.0/postquay")),
        "{owned:?}"
    );
    assert!(
        owned.iter().any(|entry| entry["path"]
            .as_str()
            .is_some_and(|path| path == "releases/0.1.1/postquay")),
        "{owned:?}"
    );
}

#[test]
fn same_version_repair_recreates_current_and_bin_links() {
    let directory = temp_home();
    let (key, public) = keypair(&directory);
    let mirror = directory.join("mirror");
    let marker = directory.join("uninstall-called");
    let fake = fake_binary(&directory, &marker);
    build_release(
        &mirror,
        target(),
        "0.1.0",
        1,
        &fake,
        &key,
        "2099-01-01T00:00:00Z",
    );
    build_release(
        &mirror,
        target(),
        "0.1.1",
        2,
        &fake,
        &key,
        "2099-01-01T00:00:00Z",
    );
    let mut args = mirror_args(&mirror, &public);
    args.push("--yes".to_owned());
    assert_eq!(run_install_args(&directory, &args).status.code(), Some(0));
    let root = install_root(&directory);
    fs::remove_file(root.join("current")).expect("remove current link");
    fs::remove_file(bin_dir(&directory).join("postquay")).expect("remove bin link");
    let output = run_install_args(&directory, &args);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        fs::read_link(root.join("current")).expect("current link"),
        PathBuf::from("releases/0.1.1")
    );
    assert!(bin_dir(&directory).join("postquay").is_symlink());
    let record = read_json(&root.join("install.json"));
    assert_eq!(record["release_version"].as_str(), Some("0.1.1"));
}

#[test]
fn same_version_path_repair_preserves_record_identity() {
    let directory = temp_home();
    let (key, public) = keypair(&directory);
    let mirror = directory.join("mirror");
    let marker = directory.join("uninstall-called");
    let fake = fake_binary(&directory, &marker);
    build_release(
        &mirror,
        target(),
        "0.1.0",
        1,
        &fake,
        &key,
        "2099-01-01T00:00:00Z",
    );
    build_release(
        &mirror,
        target(),
        "0.1.1",
        2,
        &fake,
        &key,
        "2099-01-01T00:00:00Z",
    );
    let mut stable = mirror_args(&mirror, &public);
    stable.extend(["--yes".to_owned(), "--path".to_owned()]);
    assert_eq!(run_install_args(&directory, &stable).status.code(), Some(0));
    let mut pinned = mirror_args(&mirror, &public);
    pinned.extend([
        "--version".to_owned(),
        "0.1.0".to_owned(),
        "--allow-downgrade".to_owned(),
        "--yes".to_owned(),
    ]);
    assert_eq!(run_install_args(&directory, &pinned).status.code(), Some(0));
    let record_path = install_root(&directory).join("install.json");
    let before = read_json(&record_path);
    assert_eq!(before["previous_release"].as_str(), Some("0.1.1"));
    let install_id = before["install_id"]
        .as_str()
        .expect("install id")
        .to_owned();
    let created = before["created_at"]
        .as_str()
        .expect("created at")
        .to_owned();
    // Simulate a user removing the marked block, then repair it with the same
    // pinned version. The record rewrite must keep the install identity and the
    // previous release rather than minting a new install.
    // The last line of a file that a person wrote may have no end.
    fs::write(directory.join(".profile"), b"# user profile").expect("profile");
    let mut repair = mirror_args(&mirror, &public);
    repair.extend([
        "--version".to_owned(),
        "0.1.0".to_owned(),
        "--yes".to_owned(),
        "--path".to_owned(),
    ]);
    let output = run_install_args(&directory, &repair);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let after = read_json(&record_path);
    assert_eq!(after["install_id"].as_str(), Some(install_id.as_str()));
    assert_eq!(after["created_at"].as_str(), Some(created.as_str()));
    assert_eq!(after["previous_release"].as_str(), Some("0.1.1"));
    assert_eq!(after["path_edit"]["added"].as_bool(), Some(true));
    let profile = fs::read_to_string(directory.join(".profile")).expect("profile");
    assert!(profile.contains("# >>> postquay installer >>>"));
    assert!(profile.lines().any(|line| line == "# user profile"));
    assert!(
        profile
            .lines()
            .any(|line| line == "# >>> postquay installer >>>")
    );
}

#[test]
fn noninteractive_without_yes_is_refused() {
    let directory = temp_home();
    let (key, public) = keypair(&directory);
    let mirror = directory.join("mirror");
    let marker = directory.join("uninstall-called");
    let fake = fake_binary(&directory, &marker);
    build_release(
        &mirror,
        target(),
        "0.1.1",
        2,
        &fake,
        &key,
        "2099-01-01T00:00:00Z",
    );
    let args = mirror_args(&mirror, &public);
    let output = run_install_args(&directory, &args);
    assert_error(&output, "confirmation_required", 2);
    assert!(!install_root(&directory).exists());
}

#[test]
fn tampered_archive_is_refused_before_execution() {
    let directory = temp_home();
    let (key, public) = keypair(&directory);
    let mirror = directory.join("mirror");
    let marker = directory.join("executed");
    let fake = fake_binary(&directory, &directory.join("uninstall-called"));
    build_release(
        &mirror,
        target(),
        "0.1.1",
        2,
        &fake,
        &key,
        "2099-01-01T00:00:00Z",
    );
    // Build an archive whose payload would create a marker if it ran, then put
    // it in the mirror without changing the signed manifest.
    let tamper_out = directory.join("tamper");
    let marker_bin = marker_binary(&directory, &marker);
    build_release(
        &tamper_out,
        target(),
        "0.1.1",
        2,
        &marker_bin,
        &key,
        "2099-01-01T00:00:00Z",
    );
    let archive_name = format!("postquay-0.1.1-{}.tar.gz", target());
    fs::copy(
        tamper_out.join(target()).join("stable").join(&archive_name),
        mirror.join(target()).join("stable").join(&archive_name),
    )
    .expect("replace archive with tampered bytes");
    let mut args = mirror_args(&mirror, &public);
    args.push("--yes".to_owned());
    let output = run_install_args(&directory, &args);
    assert_error(&output, "release_unverified", 8);
    assert!(!marker.exists(), "the tampered binary must never run");
    assert!(!install_root(&directory).exists());
}

#[test]
fn expired_manifest_is_refused() {
    let directory = temp_home();
    let (key, public) = keypair(&directory);
    let mirror = directory.join("mirror");
    let marker = directory.join("uninstall-called");
    let fake = fake_binary(&directory, &marker);
    build_release(
        &mirror,
        target(),
        "0.1.1",
        2,
        &fake,
        &key,
        "2000-01-01T00:00:00Z",
    );
    let mut args = mirror_args(&mirror, &public);
    args.push("--yes".to_owned());
    let output = run_install_args(&directory, &args);
    assert_error(&output, "release_expired", 8);
    assert!(!install_root(&directory).exists());
}

#[test]
fn wrong_target_manifest_is_refused() {
    let directory = temp_home();
    let (key, public) = keypair(&directory);
    let mirror = directory.join("mirror");
    let marker = directory.join("uninstall-called");
    let fake = fake_binary(&directory, &marker);
    let wrong = if target().contains("linux") {
        if target().starts_with("x86_64") {
            "aarch64-unknown-linux-gnu"
        } else {
            "x86_64-unknown-linux-gnu"
        }
    } else if target().starts_with("x86_64") {
        "aarch64-apple-darwin"
    } else {
        "x86_64-apple-darwin"
    };
    build_release(
        &mirror,
        wrong,
        "0.1.1",
        2,
        &fake,
        &key,
        "2099-01-01T00:00:00Z",
    );
    copy_dir(
        &mirror.join(wrong).join("stable"),
        &mirror.join(target()).join("stable"),
    );
    let mut args = mirror_args(&mirror, &public);
    args.push("--yes".to_owned());
    let output = run_install_args(&directory, &args);
    assert_error(&output, "unsupported_target", 2);
    assert!(!install_root(&directory).exists());
}

fn write_shim(directory: &Path, name: &str, body: &str) {
    fs::create_dir_all(directory).expect("shim directory");
    let path = directory.join(name);
    fs::write(&path, body).expect("write shim");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod shim");
}

#[test]
fn unsupported_targets_are_refused_before_writing() {
    let cases = [
        (
            "mingw",
            "#!/bin/sh\ncase \"$1\" in -s) echo MINGW64_NT-10.0 ;; -m) echo x86_64 ;; *) echo MINGW64_NT-10.0 ;; esac\n",
            None,
        ),
        (
            "msys",
            "#!/bin/sh\ncase \"$1\" in -s) echo MSYS_NT-10.0 ;; -m) echo x86_64 ;; *) echo MSYS_NT-10.0 ;; esac\n",
            None,
        ),
        (
            "cygwin",
            "#!/bin/sh\ncase \"$1\" in -s) echo CYGWIN_NT-10.0 ;; -m) echo x86_64 ;; *) echo CYGWIN_NT-10.0 ;; esac\n",
            None,
        ),
        (
            "badarch",
            "#!/bin/sh\ncase \"$1\" in -s) echo Linux ;; -m) echo sparc64 ;; *) echo Linux ;; esac\n",
            None,
        ),
        (
            "oldglibc",
            "#!/bin/sh\ncase \"$1\" in -s) echo Linux ;; -m) echo x86_64 ;; *) echo Linux ;; esac\n",
            Some(("ldd", "#!/bin/sh\necho 'ldd (GNU libc) 2.17'\n")),
        ),
        (
            "oldmac",
            "#!/bin/sh\ncase \"$1\" in -s) echo Darwin ;; -m) echo arm64 ;; *) echo Darwin ;; esac\n",
            Some(("sw_vers", "#!/bin/sh\necho 11.7.10\n")),
        ),
    ];
    for (name, uname, extra) in cases {
        let directory = temp_home();
        let shim = directory.join("shim");
        write_shim(&shim, "uname", uname);
        if let Some((tool, body)) = extra {
            write_shim(&shim, tool, body);
        }
        let output = run_install_with_path(
            &directory,
            &["--base-url", "file:///nonexistent", "--yes"],
            &shim,
        );
        assert_error(&output, "unsupported_target", 2);
        assert!(
            !install_root(&directory).exists(),
            "{name} must write nothing"
        );
    }

    let directory = temp_home();
    let output = run_install_with_env(
        &directory,
        &["--base-url", "file:///nonexistent", "--yes"],
        "OS",
        "Windows_NT",
    );
    assert_error(&output, "unsupported_target", 2);
    assert!(!install_root(&directory).exists());
}

#[test]
fn rerun_preserves_state_data() {
    let directory = temp_home();
    let (key, public) = keypair(&directory);
    let mirror = directory.join("mirror");
    let marker = directory.join("uninstall-called");
    let fake = fake_binary(&directory, &marker);
    build_release(
        &mirror,
        target(),
        "0.1.0",
        1,
        &fake,
        &key,
        "2099-01-01T00:00:00Z",
    );
    build_release(
        &mirror,
        target(),
        "0.1.1",
        2,
        &fake,
        &key,
        "2099-01-01T00:00:00Z",
    );
    let mut args = mirror_args(&mirror, &public);
    args.push("--yes".to_owned());
    assert_eq!(run_install_args(&directory, &args).status.code(), Some(0));
    let state = state_dir(&directory);
    fs::create_dir_all(state.join("spool")).expect("state spool");
    fs::write(state.join("journal.sqlite"), b"synthetic journal").expect("journal");
    fs::write(state.join("spool/file.bin"), b"synthetic spool").expect("spool file");
    let journal_before = fs::read(state.join("journal.sqlite")).expect("journal");
    let spool_before = fs::read(state.join("spool/file.bin")).expect("spool");
    let mut pinned = mirror_args(&mirror, &public);
    pinned.extend([
        "--version".to_owned(),
        "0.1.0".to_owned(),
        "--allow-downgrade".to_owned(),
        "--yes".to_owned(),
    ]);
    let output = run_install_args(&directory, &pinned);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        fs::read(state.join("journal.sqlite")).expect("journal"),
        journal_before
    );
    assert_eq!(
        fs::read(state.join("spool/file.bin")).expect("spool"),
        spool_before
    );
    let record = read_json(&install_root(&directory).join("install.json"));
    assert_eq!(record["release_version"].as_str(), Some("0.1.0"));
    assert_eq!(record["previous_release"].as_str(), Some("0.1.1"));
}

#[test]
fn uninstall_delegates_and_preserves_data() {
    let directory = temp_home();
    let (key, public) = keypair(&directory);
    let mirror = directory.join("mirror");
    let marker = directory.join("uninstall-called");
    let fake = fake_binary(&directory, &marker);
    build_release(
        &mirror,
        target(),
        "0.1.1",
        2,
        &fake,
        &key,
        "2099-01-01T00:00:00Z",
    );
    let mut args = mirror_args(&mirror, &public);
    args.extend(["--yes".to_owned(), "--path".to_owned()]);
    assert_eq!(run_install_args(&directory, &args).status.code(), Some(0));
    let state = state_dir(&directory);
    fs::create_dir_all(&state).expect("state");
    fs::write(state.join("journal.sqlite"), b"synthetic journal").expect("journal");
    let output = run_install(&directory, &["--uninstall", "--yes"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(marker.exists(), "the installer must delegate to the binary");
    assert!(!install_root(&directory).exists());
    assert!(!bin_dir(&directory).join("postquay").exists());
    assert!(state.join("journal.sqlite").exists());
    let profile = fs::read_to_string(directory.join(".profile")).expect("profile");
    assert!(!profile.contains("# >>> postquay installer >>>"));
    assert!(
        !directory
            .join(".config/systemd/user/postquay.service")
            .exists()
    );
    assert!(
        !directory
            .join("Library/LaunchAgents/dev.postquay.service.plist")
            .exists()
    );
    assert!(!directory.join(".postquay/skills.json").exists());
}

struct HandMade {
    root: PathBuf,
    bin: PathBuf,
    binary: PathBuf,
    state: PathBuf,
    login_unit: PathBuf,
    profile: PathBuf,
}

/// An install with everything a removal has to deal with.
fn hand_made_install(directory: &Path) -> HandMade {
    let root = directory.join("custom-root");
    let bin = directory.join("custom-bin");
    let release = root.join("releases/0.1.0");
    fs::create_dir_all(&release).expect("release dir");
    fs::create_dir_all(root.join("trust")).expect("trust dir");
    fs::create_dir_all(&bin).expect("bin dir");
    let binary = release.join("postquay");
    fs::write(&binary, b"#!/bin/sh\nexit 0\n").expect("binary");
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).expect("chmod binary");
    let trust = root.join("trust/keys.json");
    fs::write(&trust, b"{\"format_version\":1,\"keys\":[]}").expect("trust");
    let binary_sha = sha256_file(&binary);
    let trust_sha = sha256_file(&trust);
    std::os::unix::fs::symlink("releases/0.1.0", root.join("current")).expect("current link");
    std::os::unix::fs::symlink(root.join("current/postquay"), bin.join("postquay"))
        .expect("bin link");
    let profile = directory.join(".profile");
    fs::write(
        &profile,
        format!(
            "# >>> postquay installer >>>\nexport PATH=\"{}:$PATH\"\n# <<< postquay installer <<<\n",
            bin.display()
        ),
    )
    .expect("profile");
    let state = if cfg!(target_os = "macos") {
        directory.join("Library/Application Support/Postquay")
    } else {
        state_dir(directory)
    };
    fs::create_dir_all(&state).expect("state");
    fs::write(state.join("journal.sqlite"), b"synthetic journal").expect("journal");
    // A login unit owned by this install must be removed by the fallback too.
    let login_unit = if cfg!(target_os = "macos") {
        directory.join("Library/LaunchAgents/dev.postquay.service.plist")
    } else {
        directory.join(".config/systemd/user/postquay.service")
    };
    fs::create_dir_all(login_unit.parent().expect("unit parent")).expect("unit dir");
    let login_content = if cfg!(target_os = "macos") {
        format!(
            "<!-- Managed by Postquay; remove with: postquay service uninstall-at-login -->\n<plist><dict><key>ProgramArguments</key><array><string>{}/current/postquay</string><string>service</string><string>run</string></array></dict></plist>\n",
            root.display()
        )
    } else {
        format!(
            "# Managed by Postquay; remove with: postquay service uninstall-at-login\n[Service]\nExecStart=\"{}/current/postquay\" service run\n",
            root.display()
        )
    };
    fs::write(&login_unit, login_content).expect("login unit");
    let record = format!(
        "{{\"format_version\":1,\"version\":\"0.1.0\",\"release_version\":\"0.1.0\",\"release_seq\":1,\"target\":\"{}\",\"channel\":\"stable\",\"install_id\":\"test\",\"install_root\":\"{}\",\"bin_dir\":\"{}\",\"releases_dir\":\"{}\",\"current\":\"{}\",\"previous_release\":null,\"trust_store\":{{\"path\":\"{}\",\"expires_at\":\"2099-01-01T00:00:00Z\"}},\"path_edit\":{{\"file\":\"{}\",\"marker\":\"postquay-installer\",\"added\":true}},\"owned_files\":[{{\"path\":\"releases/0.1.0/postquay\",\"sha256\":\"{}\"}},{{\"path\":\"trust/keys.json\",\"sha256\":\"{}\"}}],\"created_at\":\"2026-01-01T00:00:00Z\",\"updated_at\":\"2026-01-01T00:00:00Z\"}}",
        target(),
        root.display(),
        bin.display(),
        root.join("releases").display(),
        root.join("current").display(),
        trust.display(),
        profile.display(),
        binary_sha,
        trust_sha
    );
    fs::write(root.join("install.json"), record).expect("install record");
    HandMade {
        root,
        bin,
        binary,
        state,
        login_unit,
        profile,
    }
}

#[test]
fn fallback_uninstall_removes_only_owned_files_when_binary_is_missing() {
    let directory = temp_home();
    let HandMade {
        root,
        bin,
        binary,
        state,
        login_unit,
        profile,
    } = hand_made_install(&directory);
    // Simulate a missing installed binary so the installer uses its
    // manifest-based fallback instead of delegating.
    fs::remove_file(&binary).expect("remove binary");
    // A failed update leaves a program that the record does not know.
    let failed = root.join("releases/9.9.9");
    fs::create_dir_all(&failed).expect("failed release");
    fs::write(failed.join("postquay"), "synthetic").expect("program");
    // Or only a part of one.
    let unfinished = root.join("releases/9.9.8");
    fs::create_dir_all(&unfinished).expect("unfinished release");
    fs::write(unfinished.join(".postquay.tmp.7"), "synthetic").expect("part");
    // So does a write that was cut off.
    fs::create_dir_all(root.join("updates")).expect("updates");
    for name in ["updates/.pending.json.tmp-0", "trust/.keys.tmp.1"] {
        fs::write(root.join(name), "synthetic").expect("unfinished");
    }
    std::os::unix::fs::symlink("releases/9.9.9", root.join(".current.tmp.1")).expect("link");
    let output = run_install(
        &directory,
        &[
            "--dir",
            root.to_str().expect("root path"),
            "--uninstall",
            "--yes",
        ],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(!root.exists());
    assert!(!bin.join("postquay").exists());
    assert!(state.join("journal.sqlite").exists());
    assert!(
        !login_unit.exists(),
        "the fallback must remove an owned login unit for this install"
    );
    let profile = fs::read_to_string(&profile).expect("profile");
    assert!(!profile.contains("# >>> postquay installer >>>"));
}

#[test]
fn rerun_merges_the_trust_store_and_never_unrevokes() {
    let directory = temp_home();
    let (key, public) = keypair(&directory);
    let mirror = directory.join("mirror");
    let marker = directory.join("uninstall-called");
    let fake = fake_binary(&directory, &marker);
    build_release(
        &mirror,
        target(),
        "0.1.0",
        1,
        &fake,
        &key,
        "2099-01-01T00:00:00Z",
    );
    build_release(
        &mirror,
        target(),
        "0.1.1",
        2,
        &fake,
        &key,
        "2099-01-01T00:00:00Z",
    );
    let mut args = mirror_args(&mirror, &public);
    args.push("--yes".to_owned());
    assert_eq!(run_install_args(&directory, &args).status.code(), Some(0));
    let trust_path = install_root(&directory).join("trust/keys.json");
    let mut trust = read_json(&trust_path);
    trust["rotation_seq"] = Value::from(7);
    trust["revoked"] = serde_json::json!(["old-key"]);
    fs::write(&trust_path, serde_json::to_vec(&trust).unwrap()).expect("write trust store");

    build_release(
        &mirror,
        target(),
        "0.1.2",
        3,
        &fake,
        &key,
        "2099-01-01T00:00:00Z",
    );
    // The same key with another comment is the same key, here and in the store.
    let words = |text: &str| {
        let words: Vec<&str> = text.split_whitespace().take(2).collect();
        words.join(" ")
    };
    let stored = trust["keys"][0]["public_key"].as_str().expect("key");
    let stored = stored.to_owned();
    assert_eq!(stored, words(&stored), "stored without its comment");
    trust["keys"][0]["public_key"] = Value::from(format!("{stored} from-before"));
    fs::write(&trust_path, serde_json::to_vec(&trust).unwrap()).expect("write trust store");
    fs::write(&public, format!("{stored} somebody@else\n")).expect("comment");
    let output = run_install_args(&directory, &args);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let merged = read_json(&trust_path);
    assert_eq!(
        merged["rotation_seq"].as_u64(),
        Some(7),
        "a rerun must keep the applied rotation sequence"
    );
    assert_eq!(
        merged["revoked"],
        serde_json::json!(["old-key"]),
        "a rerun must never un-revoke a key"
    );
    assert!(
        merged["keys"]
            .as_array()
            .expect("keys")
            .iter()
            .any(|key| key["key_id"].as_str() == Some("test-key")),
        "{merged}"
    );
    let record = read_json(&install_root(&directory).join("install.json"));
    assert_eq!(record["release_version"].as_str(), Some("0.1.2"));
}

#[test]
fn a_revoked_trust_key_is_refused_on_rerun() {
    let directory = temp_home();
    let (key, public) = keypair(&directory);
    let mirror = directory.join("mirror");
    let marker = directory.join("uninstall-called");
    let fake = fake_binary(&directory, &marker);
    build_release(
        &mirror,
        target(),
        "0.1.0",
        1,
        &fake,
        &key,
        "2099-01-01T00:00:00Z",
    );
    let mut args = mirror_args(&mirror, &public);
    args.push("--yes".to_owned());
    assert_eq!(run_install_args(&directory, &args).status.code(), Some(0));
    let trust_path = install_root(&directory).join("trust/keys.json");
    let mut trust = read_json(&trust_path);
    trust["revoked"] = serde_json::json!(["test-key"]);
    fs::write(&trust_path, serde_json::to_vec(&trust).unwrap()).expect("write trust store");
    let before = fs::read(&trust_path).expect("trust store");

    build_release(
        &mirror,
        target(),
        "0.1.1",
        2,
        &fake,
        &key,
        "2099-01-01T00:00:00Z",
    );
    let output = run_install_args(&directory, &args);
    assert_error(&output, "release_unverified", 8);
    assert_eq!(
        fs::read(&trust_path).expect("trust store"),
        before,
        "a refused rerun must not rewrite the trust store"
    );
    assert_eq!(
        fs::read_link(install_root(&directory).join("current")).expect("current link"),
        PathBuf::from("releases/0.1.0")
    );
}

#[test]
fn an_unknown_supplied_key_requires_replace_trust() {
    let directory = temp_home();
    let (old_key, old_public) = keypair(&directory);
    let (new_key, new_public) = keypair(&directory);
    let mirror = directory.join("mirror");
    let marker = directory.join("uninstall-called");
    let fake = fake_binary(&directory, &marker);
    build_release(
        &mirror,
        target(),
        "0.1.0",
        1,
        &fake,
        &old_key,
        "2099-01-01T00:00:00Z",
    );
    let mut args = mirror_args(&mirror, &old_public);
    args.push("--yes".to_owned());
    assert_eq!(run_install_args(&directory, &args).status.code(), Some(0));
    build_release_with_key_id(
        &mirror,
        target(),
        "0.1.1",
        2,
        &fake,
        &new_key,
        "new-key",
        "2099-01-01T00:00:00Z",
    );
    let mut supplied = mirror_args(&mirror, &new_public);
    supplied.push("--yes".to_owned());
    let refused = run_install_args(&directory, &supplied);
    assert_error(&refused, "release_unverified", 8);
    assert_eq!(
        fs::read_link(install_root(&directory).join("current")).expect("current link"),
        PathBuf::from("releases/0.1.0")
    );

    let mut replace = mirror_args(&mirror, &new_public);
    replace.extend(["--yes".to_owned(), "--replace-trust".to_owned()]);
    let output = run_install_args(&directory, &replace);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("replacing the pinned trust store"),
        "{stdout}"
    );
    let trust = read_json(&install_root(&directory).join("trust/keys.json"));
    assert_eq!(trust["rotation_seq"].as_u64(), Some(0));
    assert_eq!(trust["revoked"], serde_json::json!([]));
    let keys = trust["keys"].as_array().expect("keys");
    assert_eq!(keys.len(), 1);
    assert_eq!(keys[0]["key_id"].as_str(), Some("new-key"));
    let record = read_json(&install_root(&directory).join("install.json"));
    assert_eq!(record["release_version"].as_str(), Some("0.1.1"));
}

#[test]
fn a_lower_release_seq_needs_allow_downgrade_and_a_replay_is_refused() {
    let directory = temp_home();
    let (key, public) = keypair(&directory);
    let mirror = directory.join("mirror");
    let marker = directory.join("uninstall-called");
    let fake = fake_binary(&directory, &marker);
    build_release(
        &mirror,
        target(),
        "0.1.0",
        1,
        &fake,
        &key,
        "2099-01-01T00:00:00Z",
    );
    build_release(
        &mirror,
        target(),
        "0.1.1",
        2,
        &fake,
        &key,
        "2099-01-01T00:00:00Z",
    );
    let mut args = mirror_args(&mirror, &public);
    args.push("--yes".to_owned());
    assert_eq!(run_install_args(&directory, &args).status.code(), Some(0));
    let mut pinned = mirror_args(&mirror, &public);
    pinned.extend([
        "--version".to_owned(),
        "0.1.0".to_owned(),
        "--yes".to_owned(),
    ]);
    let refused = run_install_args(&directory, &pinned);
    assert_error(&refused, "downgrade_refused", 2);
    assert_eq!(
        fs::read_link(install_root(&directory).join("current")).expect("current link"),
        PathBuf::from("releases/0.1.1")
    );
    let mut downgrade = mirror_args(&mirror, &public);
    downgrade.extend([
        "--version".to_owned(),
        "0.1.0".to_owned(),
        "--allow-downgrade".to_owned(),
        "--yes".to_owned(),
    ]);
    let output = run_install_args(&directory, &downgrade);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let record = read_json(&install_root(&directory).join("install.json"));
    assert_eq!(record["release_version"].as_str(), Some("0.1.0"));
    assert_eq!(record["previous_release"].as_str(), Some("0.1.1"));

    // The updater's record remembers the newest release ever installed, so an
    // older release that was never here cannot pass for a new one.
    fs::create_dir_all(install_root(&directory).join("updates")).expect("updates");
    fs::write(
        install_root(&directory).join("updates/state.json"),
        "{\"schema\":1,\"last_release_seq\":5}",
    )
    .expect("update record");
    let older = run_install_args(&directory, &args);
    assert_error(&older, "downgrade_refused", 2);
    fs::remove_dir_all(install_root(&directory).join("updates")).expect("remove");

    // An equal release_seq with a different version is a replay.
    build_release(
        &mirror,
        target(),
        "0.1.9",
        1,
        &fake,
        &key,
        "2099-01-01T00:00:00Z",
    );
    let replay = run_install_args(&directory, &args);
    assert_error(&replay, "release_replay", 6);
    assert_eq!(
        fs::read_link(install_root(&directory).join("current")).expect("current link"),
        PathBuf::from("releases/0.1.0")
    );
}

/// What a first try leaves behind must not stand in the way of the next one.
#[test]
fn a_first_install_that_was_cut_off_can_be_run_again() {
    let directory = temp_home();
    let (key, public) = keypair(&directory);
    let mirror = directory.join("mirror");
    let fake = fake_binary(&directory, &directory.join("uninstall-called"));
    let expires = "2099-01-01T00:00:00Z";
    build_release(&mirror, target(), "0.1.1", 2, &fake, &key, expires);
    let mut args = mirror_args(&mirror, &public);
    args.push("--yes".to_owned());
    let root = install_root(&directory);

    // Another program has the name: nothing is written.
    let command = bin_dir(&directory).join("postquay");
    fs::create_dir_all(bin_dir(&directory)).expect("bin");
    fs::write(&command, b"another program").expect("command");
    let output = run_install_args(&directory, &args);
    assert_error(&output, "install_conflict", 6);
    assert!(!root.exists());
    fs::remove_file(&command).expect("remove");

    // The record cannot be written, as with a full disk.
    let shim = directory.join("shim");
    let body = "#!/bin/sh\ncase \"$*\" in *install.json*) exit 1 ;; esac\nexec /bin/mv \"$@\"\n";
    write_shim(&shim, "mv", body);
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    let output = run_install_with_path(&directory, &words, &shim);
    assert_error(&output, "write_failed", 4);
    assert!(root.join("current").exists() && !root.join("install.json").exists());
    let old = root.join("releases/0.0.9");
    fs::create_dir(&old).expect("release of an earlier try");

    let output = run_install_args(&directory, &args);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(root.join("install.json").exists());
    assert!(!old.exists() && !root.join(".unfinished-install").exists());
}

#[test]
fn install_conflict_and_corrupt_record_are_refused() {
    let directory = temp_home();
    let (key, public) = keypair(&directory);
    let mirror = directory.join("mirror");
    let marker = directory.join("uninstall-called");
    let fake = fake_binary(&directory, &marker);
    build_release(
        &mirror,
        target(),
        "0.1.1",
        2,
        &fake,
        &key,
        "2099-01-01T00:00:00Z",
    );
    let mut args = mirror_args(&mirror, &public);
    args.push("--yes".to_owned());
    let root = install_root(&directory);
    fs::create_dir_all(&root).expect("install root");
    let unmanaged = root.join("foo");
    fs::write(&unmanaged, b"keep").expect("unmanaged file");
    let output = run_install_args(&directory, &args);
    assert_error(&output, "install_conflict", 6);
    assert_eq!(fs::read(&unmanaged).expect("unmanaged"), b"keep");
    assert!(!root.join("install.json").exists());

    fs::write(root.join("install.json"), b"not json").expect("corrupt record");
    let output = run_install_args(&directory, &args);
    assert_error(&output, "install_conflict", 6);
    assert_eq!(
        fs::read(root.join("install.json")).expect("corrupt record"),
        b"not json"
    );
    let output = run_install(&directory, &["--uninstall", "--yes"]);
    assert_error(&output, "uninstall_conflict", 6);
    assert_eq!(
        fs::read(root.join("install.json")).expect("corrupt record"),
        b"not json"
    );
}

#[test]
fn dry_run_version_unavailable_and_plain_http_write_nothing() {
    let directory = temp_home();
    let (key, public) = keypair(&directory);
    let mirror = directory.join("mirror");
    let marker = directory.join("uninstall-called");
    let fake = fake_binary(&directory, &marker);
    build_release(
        &mirror,
        target(),
        "0.1.1",
        2,
        &fake,
        &key,
        "2099-01-01T00:00:00Z",
    );
    let mut dry = mirror_args(&mirror, &public);
    dry.extend(["--dry-run".to_owned(), "--yes".to_owned()]);
    let output = run_install_args(&directory, &dry);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(!install_root(&directory).exists());
    assert!(!bin_dir(&directory).exists());

    let mut missing = mirror_args(&mirror, &public);
    missing.extend([
        "--version".to_owned(),
        "9.9.9".to_owned(),
        "--yes".to_owned(),
    ]);
    let output = run_install_args(&directory, &missing);
    assert_error(&output, "version_unavailable", 3);
    assert!(!install_root(&directory).exists());

    let output = run_install(&directory, &["--base-url", "http://127.0.0.1:9", "--yes"]);
    assert_error(&output, "invalid_request", 2);
    assert!(!install_root(&directory).exists());
    let output = run_install(&directory, &["--base-url", "ftp://127.0.0.1:9", "--yes"]);
    assert_error(&output, "invalid_request", 2);
    assert!(!install_root(&directory).exists());
}

/// Local data is erased only with consent, only when nobody uses it any more,
/// and a refusal comes before anything is removed.
#[test]
fn fallback_uninstall_erases_data_only_when_it_may_and_can() {
    let directory = temp_home();
    let made = hand_made_install(&directory);
    fs::remove_file(&made.binary).expect("remove binary");
    let lock = fs::File::create(made.state.join("service.lock")).expect("lock file");
    let root = made.root.to_str().expect("root path");
    let erase = |more: &[&str]| {
        let args = [&["--dir", root, "--uninstall", "--purge-data"], more].concat();
        run_install(&directory, &args)
    };
    let untouched = || {
        assert!(made.root.join("install.json").exists());
        assert!(made.root.join("trust/keys.json").exists());
        assert!(made.login_unit.exists());
        assert!(made.state.join("journal.sqlite").exists());
    };
    let output = erase(&[]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    untouched();
    // A service that nothing can stop any more still writes there.
    lock.lock().expect("lock");
    let output = erase(&["--yes"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("service_still_running"));
    untouched();
    drop(lock);
    let output = erase(&["--yes"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(!made.root.exists());
    assert!(!made.state.exists());
}

/// A service that was told to stop writes until it has ended.
#[test]
fn fallback_uninstall_waits_for_the_service_to_end() {
    let directory = temp_home();
    let made = hand_made_install(&directory);
    // `current` is broken, yet a release can still be asked to stop the service.
    let current = made.root.join("current");
    fs::remove_file(&current).expect("remove link");
    std::os::unix::fs::symlink("releases/0.0.9", &current).expect("broken link");
    let lock = fs::File::create(made.state.join("service.lock")).expect("lock file");
    lock.lock().expect("lock");
    let journal = made.state.join("journal.sqlite");
    let service = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(2));
        let there = journal.exists();
        drop(lock);
        there
    });
    let root = made.root.to_str().expect("root path");
    let args = ["--dir", root, "--uninstall", "--purge-data", "--yes"];
    let output = run_install(&directory, &args);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(
        service.join().expect("service"),
        "erased under a running service"
    );
    assert!(!made.state.exists());
}

/// C58-OPS-001: the updater holds this lock while it changes the same files.
#[test]
fn the_installer_changes_nothing_while_an_update_runs() {
    let directory = temp_home();
    let made = hand_made_install(&directory);
    let root = made.root.to_str().expect("root path");
    fs::create_dir_all(made.root.join("updates")).expect("updates");
    let lock = fs::File::create(made.root.join("updates/update.lock")).expect("lock file");
    lock.lock().expect("lock");
    let untouched = |label: &str| {
        assert!(made.root.join("install.json").exists(), "{label}");
        assert!(made.root.join("trust/keys.json").exists(), "{label}");
        assert!(made.bin.join("postquay").is_symlink(), "{label}");
        assert!(made.login_unit.exists(), "{label}");
        assert!(made.state.join("journal.sqlite").exists(), "{label}");
    };
    let uninstall = ["--dir", root, "--uninstall", "--purge-data", "--yes"];
    // A program from before it took the lock itself is not even started.
    let called = directory.join("called");
    let program = format!("#!/bin/sh\nprintf x > \"{}\"\n", called.display());
    let old = fs::read(&made.binary).expect("program");
    let record = fs::read_to_string(made.root.join("install.json")).expect("record");
    let digest = sha256_file(&made.binary);
    fs::write(&made.binary, program).expect("program");
    let changed = record.replace(&digest, &sha256_file(&made.binary));
    fs::write(made.root.join("install.json"), changed).expect("record");
    let output = run_install(&directory, &uninstall);
    assert_error(&output, "update_in_progress", 6);
    assert!(!called.exists(), "the program ran");
    untouched("delegated");
    fs::write(&made.binary, old).expect("program");
    fs::write(made.root.join("install.json"), &record).expect("record");

    // Without a program the script does it alone.
    fs::remove_file(&made.binary).expect("remove binary");
    let output = run_install(&directory, &uninstall);
    assert_error(&output, "update_in_progress", 6);
    untouched("fallback");

    drop(lock);
    let output = run_install(&directory, &uninstall);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(!made.root.exists());
    assert!(!made.state.exists());
}

/// Installing over an install is a change as well.
#[test]
fn a_repeated_install_changes_nothing_while_an_update_runs() {
    let directory = temp_home();
    let (key, public) = keypair(&directory);
    let mirror = directory.join("mirror");
    let fake = fake_binary(&directory, &directory.join("uninstall-called"));
    let expires = "2099-01-01T00:00:00Z";
    build_release(&mirror, target(), "0.1.0", 1, &fake, &key, expires);
    let mut args = mirror_args(&mirror, &public);
    args.extend(["--yes", "--no-path"].map(str::to_owned));
    let output = run_install_args(&directory, &args);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    build_release(&mirror, target(), "0.1.1", 2, &fake, &key, expires);
    let root = install_root(&directory);
    let before = fs::read(root.join("install.json")).expect("record");
    fs::create_dir_all(root.join("updates")).expect("updates");
    let lock = fs::File::create(root.join("updates/update.lock")).expect("lock file");
    lock.lock().expect("lock");
    let output = run_install_args(&directory, &args);
    assert_error(&output, "update_in_progress", 6);
    assert!(!root.join("releases/0.1.1").exists());
    assert_eq!(fs::read(root.join("install.json")).expect("kept"), before);
    drop(lock);
    let output = run_install_args(&directory, &args);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(root.join("releases/0.1.1/postquay").exists());
    let record = read_json(&root.join("install.json"));
    assert_eq!(record["previous_release"].as_str(), Some("0.1.0"));
}

#[test]
fn fallback_uninstall_keeps_the_login_item_of_another_install() {
    let directory = temp_home();
    let made = hand_made_install(&directory);
    fs::remove_file(&made.binary).expect("remove binary");
    let root = made.root.to_str().expect("root path");
    let other = fs::read_to_string(&made.login_unit)
        .expect("login unit")
        .replace(root, &format!("{root}-staging"));
    fs::write(&made.login_unit, &other).expect("another login unit");
    let output = run_install(&directory, &["--dir", root, "--uninstall", "--yes"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(fs::read_to_string(&made.login_unit).expect("kept"), other);
}

#[cfg(target_os = "linux")]
#[test]
fn cycle46_symlinked_parent_dir_install_update_and_uninstall() {
    let directory = temp_home();
    let real_parent = directory.join("real-parent");
    let sym_parent = directory.join("sym-parent");
    fs::create_dir_all(&real_parent).expect("real parent");
    std::os::unix::fs::symlink(&real_parent, &sym_parent).expect("symlink parent");

    let (key, public) = keypair(&directory);
    let mirror = directory.join("mirror");
    let real_bin = Path::new(env!("CARGO_BIN_EXE_postquay"));
    build_release(
        &mirror,
        target(),
        "0.1.0",
        1,
        real_bin,
        &key,
        "2099-01-01T00:00:00Z",
    );

    let sym_root = sym_parent.join("postquay");
    let sym_bin_dir = sym_parent.join("bin");
    let state = state_dir(&directory);
    let mut args = mirror_args(&mirror, &public);
    args.extend([
        "--dir".to_owned(),
        sym_root.to_str().expect("sym root").to_owned(),
        "--bin-dir".to_owned(),
        sym_bin_dir.to_str().expect("sym bin").to_owned(),
        "--no-path".to_owned(),
        "--yes".to_owned(),
    ]);
    let installed = run_install_args(&directory, &args);
    assert_eq!(
        installed.status.code(),
        Some(0),
        "install under symlinked parent failed: {}",
        String::from_utf8_lossy(&installed.stderr)
    );

    let bin_link = sym_bin_dir.join("postquay");
    let run_bin = |cmd_args: &[&str]| {
        Command::new(&bin_link)
            .args(cmd_args)
            .env("POSTQUAY_HOME", &state)
            .env("HOME", &*directory)
            .env("XDG_CONFIG_HOME", directory.join("xdg-config"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("run installed postquay")
    };

    // --version --json and self update --check must accept lexical paths in install.json.
    let version = run_bin(&["--version", "--json"]);
    assert_eq!(
        version.status.code(),
        Some(0),
        "--version --json failed under symlinked parent: {}",
        String::from_utf8_lossy(&version.stdout)
    );
    let check = run_bin(&["self", "update", "--check", "--json"]);
    assert_eq!(
        check.status.code(),
        Some(0),
        "self update --check failed under symlinked parent: {}",
        String::from_utf8_lossy(&check.stdout)
    );

    // Promote 0.1.1, self update, and self rollback.
    build_release(
        &mirror,
        target(),
        "0.1.1",
        2,
        real_bin,
        &key,
        "2099-01-01T00:00:00Z",
    );
    let updated = run_bin(&["self", "update", "--yes", "--json"]);
    assert_eq!(
        updated.status.code(),
        Some(0),
        "self update failed under symlinked parent: {}",
        String::from_utf8_lossy(&updated.stdout)
    );
    let rolled = run_bin(&["self", "rollback", "--yes", "--json"]);
    assert_eq!(
        rolled.status.code(),
        Some(0),
        "self rollback failed under symlinked parent: {}",
        String::from_utf8_lossy(&rolled.stdout)
    );

    // Register the real login unit via `service install-at-login` (which writes
    // the canonical /proc/self/exe path into ExecStart=), then verify binary
    // uninstall removes both the bin link and the login unit.
    let unit = directory.join("xdg-config/systemd/user/postquay.service");
    let reg = run_bin(&["service", "install-at-login"]);
    assert_eq!(
        reg.status.code(),
        Some(0),
        "service install-at-login failed: {}",
        String::from_utf8_lossy(&reg.stdout)
    );
    assert!(unit.exists(), "login unit must be written");
    let saved_unit = fs::read_to_string(&unit).expect("read login unit");

    let uninstalled = run_bin(&["uninstall", "--yes", "--json"]);
    assert_eq!(
        uninstalled.status.code(),
        Some(0),
        "binary uninstall failed under symlinked parent: {}",
        String::from_utf8_lossy(&uninstalled.stdout)
    );
    assert!(!bin_link.exists(), "bin link must be removed");
    assert!(!unit.exists(), "owned login unit must be removed");

    // Reinstall, restore the canonical-path login unit, delete the binary to
    // force install.sh fallback uninstall, and verify install.sh removes it.
    let reinstalled = run_install_args(&directory, &args);
    assert_eq!(reinstalled.status.code(), Some(0));
    fs::create_dir_all(unit.parent().unwrap()).expect("unit dir");
    fs::write(&unit, &saved_unit).expect("rewrite login unit");
    fs::remove_file(sym_root.join("current/postquay")).expect("remove binary for fallback");
    let fallback = Command::new("sh")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("packaging/install.sh"))
        .args([
            "--dir",
            sym_root.to_str().expect("sym root"),
            "--uninstall",
            "--yes",
        ])
        .env("HOME", &*directory)
        .env("POSTQUAY_HOME", &state)
        .env("XDG_CONFIG_HOME", directory.join("xdg-config"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run fallback uninstall");
    assert_eq!(
        fallback.status.code(),
        Some(0),
        "fallback uninstall failed: {}",
        String::from_utf8_lossy(&fallback.stderr)
    );
    assert!(
        !unit.exists(),
        "fallback uninstall must remove canonical-path login unit"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn cycle49_fallback_uninstall_purge_overlap_and_preflight_conflict() {
    // 1. C49-OPS-001: require_purge_consent catches symlink-aliased overlaps
    //    (canonical parent, canonical equal, canonical child) and does not
    //    falsely match `/*` when both HOME and POSTQUAY_HOME are unset.
    {
        let directory = temp_home();
        let real_parent = directory.join("real/work");
        let sym_base = directory.join("sym");
        fs::create_dir_all(&real_parent).expect("real parent");
        std::os::unix::fs::symlink(directory.join("real"), &sym_base).expect("symlink");

        let (key, public) = keypair(&directory);
        let mirror = directory.join("mirror");
        let real_bin = Path::new(env!("CARGO_BIN_EXE_postquay"));
        build_release(
            &mirror,
            target(),
            "0.1.0",
            1,
            real_bin,
            &key,
            "2099-01-01T00:00:00Z",
        );

        let sym_root = sym_base.join("work/postquay");
        let sym_bin_dir = sym_base.join("work/bin");
        let mut args = mirror_args(&mirror, &public);
        args.extend([
            "--dir".to_owned(),
            sym_root.to_str().expect("sym root").to_owned(),
            "--bin-dir".to_owned(),
            sym_bin_dir.to_str().expect("sym bin").to_owned(),
            "--no-path".to_owned(),
            "--yes".to_owned(),
        ]);
        let installed = run_install_args(&directory, &args);
        assert_eq!(installed.status.code(), Some(0));

        // Force fallback uninstall by removing the installed binary.
        fs::remove_file(sym_root.join("current/postquay")).expect("remove binary");
        let sentinel = real_parent.join("keep.txt");
        fs::write(&sentinel, "do not delete").expect("sentinel");

        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("packaging/install.sh");
        let canonical_parent = real_parent.clone();
        let canonical_equal = real_parent.join("postquay");
        let canonical_child = real_parent.join("postquay/state");
        for (label, overlapping_state) in [
            ("canonical parent", &canonical_parent),
            ("canonical equal", &canonical_equal),
            ("canonical child", &canonical_child),
        ] {
            let output = Command::new("sh")
                .arg(&script)
                .args([
                    "--dir",
                    sym_root.to_str().expect("sym root"),
                    "--bin-dir",
                    sym_bin_dir.to_str().expect("sym bin"),
                    "--uninstall",
                    "--purge-data",
                    "--yes",
                ])
                .env("HOME", &*directory)
                .env("POSTQUAY_HOME", overlapping_state)
                .env("XDG_CONFIG_HOME", directory.join("xdg-config"))
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output()
                .expect("run fallback uninstall");
            assert_eq!(
                output.status.code(),
                Some(6),
                "{label} overlap must exit 6 uninstall_conflict: stderr={}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("uninstall_conflict"),
                "{label} overlap must report uninstall_conflict"
            );
            assert!(sentinel.exists(), "{label} overlap must preserve sentinel");
            assert!(
                sym_root.join("install.json").exists(),
                "{label} overlap must preserve install.json"
            );
        }

        // Unset HOME and POSTQUAY_HOME with explicit --dir and --bin-dir must
        // NOT falsely match `/*` as an overlap.
        let unset = Command::new("sh")
            .arg(&script)
            .args([
                "--dir",
                sym_root.to_str().expect("sym root"),
                "--bin-dir",
                sym_bin_dir.to_str().expect("sym bin"),
                "--no-path",
                "--uninstall",
                "--purge-data",
                "--yes",
            ])
            .env_remove("HOME")
            .env_remove("POSTQUAY_HOME")
            .env_remove("XDG_CONFIG_HOME")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("run fallback uninstall without HOME/POSTQUAY_HOME");
        assert_eq!(
            unset.status.code(),
            Some(0),
            "unset HOME+POSTQUAY_HOME must not fail uninstall_conflict: stderr={}",
            String::from_utf8_lossy(&unset.stderr)
        );
        assert!(sentinel.exists(), "sentinel outside install must remain");
        assert!(!sym_root.exists(), "install root must be removed");
    }

    // 2. C49-OPS-002: fallback uninstall validates all owned_files (including
    //    rejecting symlinks), current, and bin_link BEFORE removing the login
    //    unit or deleting any owned file.
    {
        // (a) Unmanaged regular file at $BIN_DIR/postquay
        let directory = temp_home();
        let made = hand_made_install(&directory);
        fs::remove_file(&made.binary).expect("remove binary");
        let bin_link = directory.join("custom-bin/postquay");
        fs::remove_file(&bin_link).expect("remove bin link");
        fs::write(&bin_link, "unmanaged binary").expect("write unmanaged bin");
        let root = made.root.to_str().expect("root path");
        let output = run_install(&directory, &["--dir", root, "--uninstall", "--yes"]);
        assert_error(&output, "uninstall_conflict", 6);
        assert!(
            made.root.join("trust/keys.json").exists(),
            "bin_link conflict must not delete trust/keys.json"
        );
        assert!(
            made.root.join("current").symlink_metadata().is_ok(),
            "bin_link conflict must not delete current"
        );
        assert!(
            made.root.join("install.json").exists(),
            "bin_link conflict must not delete install.json"
        );
        assert!(
            made.login_unit.exists(),
            "bin_link conflict must not delete owned login unit"
        );
    }
    {
        // (b) Digest mismatch on trust/keys.json
        let directory = temp_home();
        let made = hand_made_install(&directory);
        fs::remove_file(&made.binary).expect("remove binary");
        fs::write(made.root.join("trust/keys.json"), "{\"tampered\":true}\n")
            .expect("tamper trust keys");
        let root = made.root.to_str().expect("root path");
        let output = run_install(&directory, &["--dir", root, "--uninstall", "--yes"]);
        assert_error(&output, "uninstall_conflict", 6);
        assert!(
            made.login_unit.exists(),
            "digest mismatch must not delete owned login unit"
        );
        assert!(
            made.root.join("current").symlink_metadata().is_ok(),
            "digest mismatch must not delete current"
        );
        assert!(
            made.root.join("install.json").exists(),
            "digest mismatch must not delete install.json"
        );
    }
    {
        // (c) Owned file replaced with a symlink pointing to a file with the same bytes
        let directory = temp_home();
        let made = hand_made_install(&directory);
        fs::remove_file(&made.binary).expect("remove binary");
        let keys_path = made.root.join("trust/keys.json");
        let external = directory.join("external-keys.json");
        fs::copy(&keys_path, &external).expect("copy keys externally");
        fs::remove_file(&keys_path).expect("remove real keys");
        std::os::unix::fs::symlink(&external, &keys_path).expect("symlink owned file");
        let root = made.root.to_str().expect("root path");
        let output = run_install(&directory, &["--dir", root, "--uninstall", "--yes"]);
        assert_error(&output, "uninstall_conflict", 6);
        assert!(
            keys_path.symlink_metadata().is_ok(),
            "symlinked owned file must not be removed"
        );
        assert!(external.exists(), "external target must remain");
        assert!(
            made.login_unit.exists(),
            "symlinked owned file must not remove owned login unit"
        );
    }
}

#[test]
fn cycle50_uninstall_preflight_blocks_repointed_current_and_tampered_binary() {
    // C50-OPS-001: install.sh --uninstall must validate owned_files, current
    // (including .. traversal), and bin_link BEFORE delegating execution to
    // current/postquay, so a repointed current link cannot uninstall another
    // install and a tampered/symlinked binary is never executed.

    // 1. Repointing install A's current to install B (both absolute and
    //    relative releases/../../inst-b/releases/0.1.0) must refuse
    //    uninstall_conflict without executing B's real postquay binary or
    //    touching B or A.
    let real_bin = Path::new(env!("CARGO_BIN_EXE_postquay"));
    let real_sha = sha256_file(real_bin);
    for (label, relative) in [("absolute", false), ("relative-dotdot", true)] {
        let directory = temp_home();
        let root_a = directory.join("inst-a");
        let root_b = directory.join("inst-b");
        for (root, bin_sub) in [(&root_a, "bin-a"), (&root_b, "bin-b")] {
            let release = root.join("releases/0.1.0");
            let trust_dir = root.join("trust");
            let bin_dir = directory.join(bin_sub);
            fs::create_dir_all(&release).expect("release dir");
            fs::create_dir_all(&trust_dir).expect("trust dir");
            fs::create_dir_all(&bin_dir).expect("bin dir");
            let bin_path = release.join("postquay");
            fs::copy(real_bin, &bin_path).expect("copy postquay");
            fs::set_permissions(&bin_path, fs::Permissions::from_mode(0o755)).expect("chmod");
            let trust_path = trust_dir.join("keys.json");
            fs::write(&trust_path, "{\"keys\":[]}\n").expect("write trust");
            let trust_sha = sha256_file(&trust_path);
            std::os::unix::fs::symlink("releases/0.1.0", root.join("current"))
                .expect("current link");
            std::os::unix::fs::symlink(root.join("current/postquay"), bin_dir.join("postquay"))
                .expect("bin link");
            let record = format!(
                "{{\"format_version\":1,\"version\":\"0.1.0\",\"release_version\":\"0.1.0\",\"release_seq\":1,\"target\":\"{}\",\"channel\":\"stable\",\"install_id\":\"test\",\"install_root\":\"{}\",\"bin_dir\":\"{}\",\"releases_dir\":\"{}\",\"current\":\"{}\",\"previous_release\":null,\"trust_store\":{{\"path\":\"{}\",\"expires_at\":\"2099-01-01T00:00:00Z\"}},\"path_edit\":null,\"owned_files\":[{{\"path\":\"releases/0.1.0/postquay\",\"sha256\":\"{}\"}},{{\"path\":\"trust/keys.json\",\"sha256\":\"{}\"}}],\"created_at\":\"2026-01-01T00:00:00Z\",\"updated_at\":\"2026-01-01T00:00:00Z\"}}",
                target(),
                root.display(),
                bin_dir.display(),
                root.join("releases").display(),
                root.join("current").display(),
                trust_path.display(),
                real_sha,
                trust_sha
            );
            fs::write(root.join("install.json"), record).expect("write install.json");
        }
        let current_a = root_a.join("current");
        fs::remove_file(&current_a).expect("remove current A");
        let target_b = if relative {
            PathBuf::from("releases/../../inst-b/releases/0.1.0")
        } else {
            root_b.join("releases/0.1.0")
        };
        std::os::unix::fs::symlink(&target_b, &current_a).expect("repoint current A");
        let output = run_install(
            &directory,
            &["--dir", root_a.to_str().unwrap(), "--uninstall", "--yes"],
        );
        assert_error(&output, "uninstall_conflict", 6);
        assert!(
            root_b.join("install.json").exists(),
            "{label}: install B install.json must remain untouched"
        );
        assert!(
            root_b.join("releases/0.1.0/postquay").exists(),
            "{label}: install B binary must remain untouched"
        );
        assert!(
            directory.join("bin-b/postquay").symlink_metadata().is_ok(),
            "{label}: install B bin link must remain untouched"
        );
        assert!(
            root_a.join("install.json").exists(),
            "{label}: install A install.json must remain untouched"
        );
    }

    // 2. Replacing releases/0.1.0/postquay with a tampered executable (digest
    //    mismatch) or a symlink must refuse uninstall_conflict WITHOUT executing it.
    for symlink_mode in [false, true] {
        let directory = temp_home();
        let made = hand_made_install(&directory);
        let ran_marker = directory.join("tampered-ran");
        let evil = directory.join("evil-bin");
        fs::write(
            &evil,
            format!(
                "#!/bin/sh\necho ran > \"{}\"\nexit 0\n",
                ran_marker.display()
            ),
        )
        .expect("write evil");
        fs::set_permissions(&evil, fs::Permissions::from_mode(0o755)).expect("chmod evil");
        fs::remove_file(&made.binary).expect("remove original binary");
        if symlink_mode {
            std::os::unix::fs::symlink(&evil, &made.binary).expect("symlink evil");
        } else {
            fs::copy(&evil, &made.binary).expect("copy evil");
        }
        let output = run_install(
            &directory,
            &["--dir", made.root.to_str().unwrap(), "--uninstall", "--yes"],
        );
        assert_error(&output, "uninstall_conflict", 6);
        assert!(
            !ran_marker.exists(),
            "symlink_mode={symlink_mode}: unverified binary must never be executed"
        );
        assert!(made.root.join("install.json").exists());
        assert!(made.login_unit.exists());
    }

    // 3. A bin_link with `..` traversal ($INSTALL_ROOT/releases/../../other/postquay)
    //    must refuse uninstall_conflict (6), and empty owned_files must refuse (6).
    {
        let directory = temp_home();
        let made = hand_made_install(&directory);
        let bin_link = made.bin.join("postquay");
        fs::remove_file(&bin_link).expect("remove bin link");
        std::os::unix::fs::symlink(made.root.join("releases/../../other/postquay"), &bin_link)
            .expect("symlink dotdot bin");
        let output = run_install(
            &directory,
            &["--dir", made.root.to_str().unwrap(), "--uninstall", "--yes"],
        );
        assert_error(&output, "uninstall_conflict", 6);
        assert!(made.root.join("install.json").exists());
    }
    {
        let directory = temp_home();
        let made = hand_made_install(&directory);
        fs::remove_file(&made.binary).expect("remove binary");
        let record_path = made.root.join("install.json");
        let mut record: Value =
            serde_json::from_str(&fs::read_to_string(&record_path).unwrap()).unwrap();
        record["owned_files"] = serde_json::json!([]);
        fs::write(&record_path, serde_json::to_string(&record).unwrap()).unwrap();
        let output = run_install(
            &directory,
            &["--dir", made.root.to_str().unwrap(), "--uninstall", "--yes"],
        );
        assert_error(&output, "uninstall_conflict", 6);
        assert!(record_path.exists());
    }
}
