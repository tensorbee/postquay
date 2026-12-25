//! Opt-in Linux credential-store integration test.
//!
//! The automated suite never touches the developer keyring. This test re-execs
//! itself inside a disposable `dbus-run-session` with a temporary `HOME`,
//! `XDG_*` and a `gnome-keyring-daemon` instance. When those tools are absent it
//! prints `SKIPPED: no disposable Secret Service` and passes; it never silently
//! passes. It drives a real `postquay login --device-code` against the synthetic
//! issuer and the real server binary, then verifies the stored refresh secret
//! and `profile logout`.

#![cfg(target_os = "linux")]

mod support;

use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::SocketAddr;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};
use support::oidc::{CLIENT_ID, TestIssuer};

const ENV_MARKER: &str = "POSTQUAY_DISPOSABLE_SECRET_SERVICE";
const TEST_NAME: &str = "disposable_secret_service_login_and_logout";

fn tools_available() -> bool {
    let dbus = Command::new("dbus-run-session")
        .arg("--version")
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false);
    let keyring = Command::new("gnome-keyring-daemon")
        .arg("--version")
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false);
    dbus && keyring
}

fn private_dir(path: &Path) {
    std::fs::create_dir_all(path).expect("create directory");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).expect("chmod");
    }
}

#[test]
fn disposable_secret_service_login_and_logout() {
    if std::env::var_os(ENV_MARKER).is_none() {
        if !tools_available() {
            eprintln!("SKIPPED: no disposable Secret Service");
            return;
        }
        let temp = tempfile::tempdir().expect("temp dir");
        let runtime = temp.path().join("run");
        let data = temp.path().join("data");
        let config = temp.path().join("config");
        let cache = temp.path().join("cache");
        for path in [&runtime, &data, &config, &cache] {
            private_dir(path);
        }
        let status = Command::new("dbus-run-session")
            .arg("--")
            .arg(std::env::current_exe().expect("current test binary"))
            .arg(TEST_NAME)
            .arg("--exact")
            .arg("--nocapture")
            .env(ENV_MARKER, "1")
            .env("HOME", temp.path())
            .env("XDG_RUNTIME_DIR", &runtime)
            .env("XDG_DATA_HOME", &data)
            .env("XDG_CONFIG_HOME", &config)
            .env("XDG_CACHE_HOME", &cache)
            .env_remove("POSTQUAY_HOME")
            .status()
            .expect("run dbus-run-session");
        assert!(
            status.success(),
            "the disposable Secret Service login/logout flow failed"
        );
        return;
    }

    run_disposable_flow();
}

/// A disposable child. Dropping it kills and waits so a failed assertion never
/// leaves the server or the daemon running.
struct ChildGuard {
    child: Child,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self { child }
    }
}

impl std::ops::Deref for ChildGuard {
    type Target = Child;

    fn deref(&self) -> &Child {
        &self.child
    }
}

impl std::ops::DerefMut for ChildGuard {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.child
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let running = match self.child.try_wait() {
            Ok(Some(_)) => false,
            Ok(None) => true,
            Err(_) => true,
        };
        if running {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn run_disposable_flow() {
    // Start a disposable Secret Service in this dbus session.
    let mut keyring = Command::new("gnome-keyring-daemon")
        .args(["--unlock", "--components=secrets"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start gnome-keyring-daemon");
    keyring
        .stdin
        .take()
        .expect("keyring stdin")
        .write_all(b"synthetic-unlock\n")
        .expect("write keyring password");
    let status = keyring.wait().expect("wait for gnome-keyring-daemon");
    assert!(status.success(), "gnome-keyring-daemon failed to start");
    // The daemon registers asynchronously on the session bus.
    std::thread::sleep(Duration::from_millis(500));

    let issuer = TestIssuer::start();
    let home = tempfile::tempdir().expect("state home");
    private_dir(home.path());

    let server_dir = tempfile::tempdir().expect("server dir");
    private_dir(server_dir.path());
    let config_path = server_dir.path().join("server.toml");
    std::fs::write(
        &config_path,
        format!(
            "[server]\nlisten = \"127.0.0.1:0\"\ndata_dir = '{}'\n\
             [auth]\nissuer = \"{}\"\nclient_id = \"{CLIENT_ID}\"\n\
             allow_loopback_issuer = true\ndevice_code = true\n\
             access_token_ttl_seconds = 900\nrefresh_token_ttl_seconds = 2592000\n\
             [[organisations]]\nid = \"00000000-0000-4000-8000-0000000000a1\"\n\
             name = \"Synthetic A\"\nbootstrap_admin_issuer = \"{}\"\n\
             bootstrap_admin_subject = \"synthetic-subject\"\n",
            server_dir.path().display(),
            issuer.issuer(),
            issuer.issuer()
        ),
    )
    .expect("write server config");

    let mut server = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_postquay"))
            .args(["serve", "--config"])
            .arg(&config_path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn server"),
    );
    let stdout = server.stdout.take().expect("server stdout");
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).expect("readiness");
    let readiness: Value = serde_json::from_str(line.trim()).expect("readiness json");
    assert_eq!(readiness["ready"].as_bool(), Some(true));
    let address: SocketAddr = readiness["listen"].as_str().unwrap().parse().unwrap();
    let origin = format!("http://{address}");

    let mut daemon = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_postquay"))
            .args(["service", "start"])
            .env("POSTQUAY_HOME", home.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn service"),
    );
    wait_ready(home.path());

    // Without --yes and without a TTY, the CLI refuses to save the profile
    // after the exchange and best-effort revokes the grant. Nothing is stored.
    let refused = Command::new(env!("CARGO_BIN_EXE_postquay"))
        .args([
            "login",
            "--profile",
            "engineering",
            "--origin",
            &origin,
            "--device-code",
        ])
        .env("POSTQUAY_HOME", home.path())
        .env("BROWSER", "true")
        .stdin(Stdio::null())
        .output()
        .expect("run login without confirmation");
    let refused_value = envelope(&refused);
    assert!(!refused.status.success());
    assert_eq!(
        refused_value["error"]["code"].as_str(),
        Some("confirmation_required")
    );
    for output in [&refused.stdout, &refused.stderr] {
        let text = String::from_utf8_lossy(output);
        assert!(!text.contains("pqr_"));
        assert!(!text.contains("pqa_"));
    }
    let refused_journal =
        rusqlite::Connection::open(home.path().join("journal.sqlite")).expect("journal");
    let stored: i64 = refused_journal
        .query_row("SELECT count(*) FROM profiles", [], |row| row.get(0))
        .expect("profile count");
    assert_eq!(stored, 0, "a refused login saves no profile");
    // Close the pre-login reader before the service opens the journal: a
    // connection held across a daemon restart can keep a stale WAL mapping in
    // this process and hide the daemon's later writes.
    drop(refused_journal);

    let login = Command::new(env!("CARGO_BIN_EXE_postquay"))
        .args([
            "login",
            "--profile",
            "engineering",
            "--origin",
            &origin,
            "--device-code",
            "--yes",
        ])
        .env("POSTQUAY_HOME", home.path())
        .env("BROWSER", "true")
        .output()
        .expect("run login");
    let login_value = envelope(&login);
    assert!(login.status.success(), "login failed: {login_value}");
    assert_eq!(login_value["ok"].as_bool(), Some(true), "{login_value}");
    let profile_id = login_value["data"]["profile_id"]
        .as_str()
        .expect("profile id")
        .to_owned();
    assert_eq!(login_value["data"]["profile"].as_str(), Some("engineering"));
    for marker in ["pqr_", "pqa_"] {
        assert!(
            !String::from_utf8_lossy(&login.stdout).contains(marker),
            "login output must not contain secret material"
        );
    }

    // The refresh secret really lives in the disposable Secret Service under
    // the journal's credential reference (`postquay/<profile_id>`).
    let reference = format!("postquay/{profile_id}");
    let entry = keyring::Entry::new("postquay", &reference).expect("keyring entry");
    let secret = entry.get_password().expect("stored refresh secret");
    assert!(
        secret.starts_with("pqr_"),
        "the stored value is a refresh secret"
    );
    assert!(!secret.is_empty());

    let journal = rusqlite::Connection::open(home.path().join("journal.sqlite")).expect("journal");
    let first_device_id: String = journal
        .query_row(
            "SELECT device_id FROM profiles WHERE name = 'engineering'",
            [],
            |row| row.get(0),
        )
        .expect("device id");
    let subject: Option<String> = journal
        .query_row(
            "SELECT subject FROM profiles WHERE name = 'engineering'",
            [],
            |row| row.get(0),
        )
        .expect("subject");
    assert_eq!(
        subject.as_deref(),
        Some("synthetic-subject"),
        "the verified subject is recorded"
    );
    let (organisation_id, organisation_name): (Option<String>, Option<String>) = journal
        .query_row(
            "SELECT organisation_id, organisation_name
             FROM profiles WHERE name = 'engineering'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("organisation");
    assert_eq!(
        organisation_id.as_deref(),
        Some("00000000-0000-4000-8000-0000000000a1"),
        "the verified organisation id is recorded"
    );
    assert_eq!(
        organisation_name.as_deref(),
        Some("Synthetic A"),
        "the verified organisation name is recorded"
    );
    assert!(
        String::from_utf8_lossy(&login.stderr)
            .contains("Verified organisation: Synthetic A (00000000-0000-4000-8000-0000000000a1)."),
        "the verified organisation is shown before saving"
    );

    // The secret is never echoed by the CLI and never written to the journal.
    for output in [&login.stdout, &login.stderr] {
        let text = String::from_utf8_lossy(output);
        assert!(
            !text.contains(&secret),
            "login output must not contain the refresh secret"
        );
        assert!(!text.contains("pqr_"));
        assert!(!text.contains("pqa_"));
    }
    for name in ["journal.sqlite", "journal.sqlite-wal"] {
        if let Ok(bytes) = std::fs::read(home.path().join(name)) {
            let text = String::from_utf8_lossy(&bytes);
            assert!(
                !text.contains(&secret),
                "the local journal must not contain the refresh secret"
            );
            assert!(!text.contains("pqr_"));
        }
    }

    drop(journal);

    // A restart reloads the profile row and reads the secret from the store.
    assert!(
        Command::new(env!("CARGO_BIN_EXE_postquay"))
            .args(["service", "stop"])
            .env("POSTQUAY_HOME", home.path())
            .output()
            .expect("stop service")
            .status
            .success()
    );
    wait_exit(&mut daemon);
    let mut daemon_stderr = String::new();
    if let Some(mut pipe) = daemon.stderr.take() {
        let _ = pipe.read_to_string(&mut daemon_stderr);
    }
    assert!(
        !daemon_stderr.contains(&secret),
        "the daemon log must not contain the refresh secret"
    );
    let mut daemon = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_postquay"))
            .args(["service", "start"])
            .env("POSTQUAY_HOME", home.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("restart service"),
    );
    wait_ready(home.path());

    // Logout revokes the grant, deletes the credential and marks the row.
    let logout = Command::new(env!("CARGO_BIN_EXE_postquay"))
        .args(["profile", "logout", "--profile", "engineering"])
        .env("POSTQUAY_HOME", home.path())
        .output()
        .expect("run profile logout");
    let logout_value = envelope(&logout);
    assert!(logout.status.success(), "logout failed: {logout_value}");
    assert_eq!(logout_value["data"]["logged_out"].as_bool(), Some(true));
    assert_eq!(logout_value["data"]["state"].as_str(), Some("logged_out"));

    assert!(
        matches!(entry.get_password(), Err(keyring::Error::NoEntry)),
        "the refresh secret is deleted from the credential store"
    );

    let journal = rusqlite::Connection::open(home.path().join("journal.sqlite")).expect("journal");
    let observed: String = journal
        .query_row(
            "SELECT observed_state FROM profiles WHERE name = 'engineering'",
            [],
            |row| row.get(0),
        )
        .expect("profile row");
    assert_eq!(observed, "logged_out");
    let desired: String = journal
        .query_row(
            "SELECT desired_state FROM profiles WHERE name = 'engineering'",
            [],
            |row| row.get(0),
        )
        .expect("profile row");
    assert_eq!(desired, "signed_out");

    // Signing in again over the signed-out row keeps its profile id, so the
    // credential reference stays `postquay/<profile_id>` and no second keyring
    // entry is orphaned.
    let relogin = Command::new(env!("CARGO_BIN_EXE_postquay"))
        .args([
            "login",
            "--profile",
            "engineering",
            "--origin",
            &origin,
            "--device-code",
            "--yes",
        ])
        .env("POSTQUAY_HOME", home.path())
        .env("BROWSER", "true")
        .output()
        .expect("run login again");
    let relogin_value = envelope(&relogin);
    assert!(relogin.status.success(), "re-login failed: {relogin_value}");
    assert_eq!(
        relogin_value["data"]["profile_id"].as_str(),
        Some(profile_id.as_str()),
        "a signed-out profile keeps its profile id"
    );
    let secret = entry
        .get_password()
        .expect("re-login stores the refresh secret under the same reference");
    assert!(secret.starts_with("pqr_"));
    let stored_ref: String = journal
        .query_row(
            "SELECT credential_ref FROM profiles WHERE name = 'engineering'",
            [],
            |row| row.get(0),
        )
        .expect("credential reference");
    assert_eq!(stored_ref, reference);
    let relogin_device_id: String = journal
        .query_row(
            "SELECT device_id FROM profiles WHERE name = 'engineering'",
            [],
            |row| row.get(0),
        )
        .expect("device id");
    assert_eq!(
        relogin_device_id, first_device_id,
        "re-login at the same origin reuses the device"
    );

    assert!(
        Command::new(env!("CARGO_BIN_EXE_postquay"))
            .args(["service", "stop"])
            .env("POSTQUAY_HOME", home.path())
            .output()
            .expect("stop service")
            .status
            .success()
    );
    wait_exit(&mut daemon);

    #[cfg(unix)]
    unsafe {
        libc::kill(server.id() as i32, libc::SIGTERM);
    }
    let _ = server.wait();
}

fn envelope(output: &Output) -> Value {
    let stdout = String::from_utf8(output.stdout.clone()).expect("stdout is UTF-8");
    serde_json::from_str(stdout.trim())
        .unwrap_or_else(|error| panic!("invalid envelope {stdout:?}: {error}"))
}

fn wait_ready(home: &Path) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let output = Command::new(env!("CARGO_BIN_EXE_postquay"))
            .args(["service", "status"])
            .env("POSTQUAY_HOME", home)
            .output()
            .expect("run service status");
        if envelope(&output)["data"]["state"].as_str() == Some("running") {
            return;
        }
        if Instant::now() >= deadline {
            panic!("service did not become ready");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn wait_exit(child: &mut Child) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if child.try_wait().expect("try_wait").is_some() {
            return;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            panic!("service did not exit");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}
