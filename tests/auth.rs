//! Integration tests for server authentication against an in-process synthetic
//! OIDC provider. The real `postquay serve` binary is spawned with a temporary
//! configuration; no real identity provider, key or user data is used.

mod support;

use base64::Engine as _;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, Command, Stdio};
use std::time::{Duration, Instant};
use support::oidc::{CLIENT_ID, TestIssuer};

const WAIT: Duration = Duration::from_secs(15);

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

fn config_text(
    data_dir: &Path,
    listen: &str,
    issuer: &str,
    device_code: bool,
    access_ttl: u64,
) -> String {
    // One operator-pinned organisation whose bootstrap administrator is the
    // synthetic subject every test signs in as.
    format!(
        "[server]\nlisten = \"{listen}\"\ndata_dir = '{}'\n\
         [auth]\nissuer = \"{issuer}\"\nclient_id = \"{CLIENT_ID}\"\n\
         allow_loopback_issuer = true\ndevice_code = {device_code}\n\
         access_token_ttl_seconds = {access_ttl}\nrefresh_token_ttl_seconds = 2592000\n\
         [[organisations]]\nid = \"{}\"\nname = \"Synthetic A\"\n\
         bootstrap_admin_issuer = \"{issuer}\"\nbootstrap_admin_subject = \"subject-1\"\n",
        data_dir.display(),
        "00000000-0000-4000-8000-0000000000a1"
    )
}

struct Server {
    child: Child,
    address: SocketAddr,
    stderr: Option<ChildStderr>,
    directory: tempfile::TempDir,
}

fn spawn_server(config: &Path) -> (Child, SocketAddr) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_postquay"))
        .args(["serve", "--config"])
        .arg(config)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn the server");

    let stdout = child.stdout.take().expect("server stdout");
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    let read = reader.read_line(&mut line).expect("read readiness line");
    if read == 0 {
        let status = child.wait().expect("wait for the server");
        let mut stderr = String::new();
        if let Some(mut pipe) = child.stderr.take() {
            let _ = pipe.read_to_string(&mut stderr);
        }
        panic!("server exited before printing readiness ({status:?}): {stderr}");
    }
    let readiness: Value = serde_json::from_str(line.trim())
        .unwrap_or_else(|error| panic!("invalid readiness line {line:?}: {error}"));
    assert_eq!(readiness["ready"].as_bool(), Some(true));
    assert_eq!(readiness["schema_version"].as_u64(), Some(15));
    let address: SocketAddr = readiness["listen"]
        .as_str()
        .expect("listen string")
        .parse()
        .expect("socket address");
    (child, address)
}

fn start_server(issuer: &str, device_code: bool, access_ttl: u64) -> Server {
    let directory = private_tempdir();
    let config = directory.path().join("server.toml");
    std::fs::write(
        &config,
        config_text(
            directory.path(),
            "127.0.0.1:0",
            issuer,
            device_code,
            access_ttl,
        ),
    )
    .expect("write config");

    let (mut child, address) = spawn_server(&config);
    let server = Server {
        stderr: child.stderr.take(),
        child,
        address,
        directory,
    };
    wait_until_ready(address);
    server
}

impl Server {
    fn stop_gracefully(mut self) -> (Option<std::process::ExitStatus>, String) {
        #[cfg(unix)]
        unsafe {
            libc::kill(self.child.id() as i32, libc::SIGTERM);
        }
        #[cfg(not(unix))]
        {
            let _ = self.child.kill();
        }
        let deadline = Instant::now() + WAIT;
        let status = loop {
            match self.child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) => {}
                Err(_) => break None,
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                let _ = self.child.wait();
                break None;
            }
            std::thread::sleep(Duration::from_millis(25));
        };
        let stderr = self
            .stderr
            .take()
            .map(|mut pipe| {
                let mut text = String::new();
                let _ = pipe.read_to_string(&mut text);
                text
            })
            .unwrap_or_default();
        (status, stderr)
    }

    fn database(&self) -> PathBuf {
        self.directory.path().join("server.sqlite3")
    }

    /// Stop the running child and start a new one on the same data directory,
    /// proving credentials persist in SQLite across a server restart.
    fn restart(self) -> Server {
        self.restart_with(|_| {})
    }

    /// Stop, let the caller edit the stopped database (S7-R11), and restart.
    fn restart_with(mut self, edit: impl FnOnce(&Path)) -> Server {
        #[cfg(unix)]
        unsafe {
            libc::kill(self.child.id() as i32, libc::SIGTERM);
        }
        #[cfg(not(unix))]
        {
            let _ = self.child.kill();
        }
        let deadline = Instant::now() + WAIT;
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) => {}
                Err(_) => break,
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                let _ = self.child.wait();
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        edit(&self.database());
        // Drop the old stderr pipe; the restart check asserts credentials.
        self.stderr = None;
        let config = self.directory.path().join("server.toml");
        let (child, address) = spawn_server(&config);
        self.child = child;
        self.address = address;
        self.stderr = self.child.stderr.take();
        wait_until_ready(address);
        self
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// A raw server child for tests that do not build a full `Server`. Dropping it
/// kills and waits, so a failed assertion never leaves a listener behind.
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
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn wait_until_ready(address: SocketAddr) {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Ok(response) = ureq::get(&format!("http://{address}/readyz")).call()
            && response.status() == 200
        {
            return;
        }
        if Instant::now() >= deadline {
            panic!("server did not become ready at {address}");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(15))
        .build()
}

fn post(address: SocketAddr, path: &str, body: &Value) -> (u16, Value) {
    let url = format!("http://{address}{path}");
    match agent().post(&url).send_json(body.clone()) {
        Ok(response) => {
            let status = response.status();
            (status, read_json(response))
        }
        Err(ureq::Error::Status(status, response)) => (status, read_json(response)),
        Err(error) => panic!("POST {path} failed: {error}"),
    }
}

fn get(address: SocketAddr, path: &str, token: Option<&str>) -> (u16, Value) {
    let url = format!("http://{address}{path}");
    let mut request = agent().get(&url);
    if let Some(token) = token {
        request = request.set("authorization", &format!("Bearer {token}"));
    }
    match request.call() {
        Ok(response) => {
            let status = response.status();
            (status, read_json(response))
        }
        Err(ureq::Error::Status(status, response)) => (status, read_json(response)),
        Err(error) => panic!("GET {path} failed: {error}"),
    }
}

fn read_json(response: ureq::Response) -> Value {
    let mut text = String::new();
    response
        .into_reader()
        .read_to_string(&mut text)
        .expect("read body");
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("invalid body {text:?}: {error}"))
}

fn exchange_body(id_token: &str, flow: &str, nonce: Option<&str>) -> Value {
    let mut body = json!({
        "id_token": id_token,
        "flow": flow,
        "device": {"hostname_label": "synthetic-host", "platform": "linux"},
    });
    if let Some(nonce) = nonce {
        body["nonce"] = json!(nonce);
    }
    body
}

fn exchange(server: &Server, body: Value) -> (u16, Value) {
    post(server.address, "/v1/auth/exchange", &body)
}

fn exchange_ok(server: &Server, id_token: &str, nonce: &str) -> Value {
    let (status, body) = exchange(server, exchange_body(id_token, "browser", Some(nonce)));
    assert_eq!(status, 200, "exchange failed: {body}");
    body
}

#[test]
fn exchange_issues_credentials_and_session_reads_them() {
    let issuer = TestIssuer::start();
    let server = start_server(issuer.issuer(), true, 900);
    let token = issuer.browser_token("subject-1", "nonce-1");

    let issued = exchange_ok(&server, &token, "nonce-1");
    let access_token = issued["access_token"]
        .as_str()
        .expect("access token")
        .to_owned();
    let refresh_secret = issued["refresh_secret"]
        .as_str()
        .expect("refresh secret")
        .to_owned();
    assert!(access_token.starts_with("pqa_"));
    assert!(refresh_secret.starts_with("pqr_"));
    assert_eq!(
        issued["account"]["username"].as_str(),
        Some("synthetic-user")
    );
    assert_eq!(issued["account"]["subject"].as_str(), Some("subject-1"));
    assert_eq!(issued["account"]["issuer"].as_str(), Some(issuer.issuer()));
    assert_eq!(
        issued["device"]["hostname_label"].as_str(),
        Some("synthetic-host")
    );
    assert!(issued["access_expires_at"].as_str().is_some());
    assert!(issued["refresh_expires_at"].as_str().is_some());
    assert_eq!(
        issued["organisation_id"].as_str(),
        Some("00000000-0000-4000-8000-0000000000a1")
    );
    assert_eq!(
        issued["organisation"]["org_id"].as_str(),
        Some("00000000-0000-4000-8000-0000000000a1")
    );
    assert_eq!(issued["organisation"]["name"].as_str(), Some("Synthetic A"));

    let (status, session) = get(server.address, "/v1/session", Some(&access_token));
    assert_eq!(status, 200, "session failed: {session}");
    assert_eq!(
        session["account_id"].as_str(),
        issued["account"]["account_id"].as_str()
    );
    assert_eq!(
        session["device_id"].as_str(),
        issued["device"]["device_id"].as_str()
    );
    assert_eq!(
        session["org"]["id"].as_str(),
        Some("00000000-0000-4000-8000-0000000000a1")
    );
    assert_eq!(session["org"]["name"].as_str(), Some("Synthetic A"));
    assert_eq!(session["org"]["role"].as_str(), Some("admin"));
    assert_eq!(session["org"]["kind"].as_str(), Some("human"));
    assert!(session["expires_at"].as_str().is_some());
    assert!(
        session.get("grant_id").is_none(),
        "no credential id is exposed"
    );

    let _ = server.stop_gracefully();
}

#[test]
fn authenticated_at_is_set_at_exchange_and_copied_on_refresh() {
    let issuer = TestIssuer::start();
    let server = start_server(issuer.issuer(), true, 900);
    let token = issuer.browser_token("subject-1", "nonce-1");
    let issued = exchange_ok(&server, &token, "nonce-1");
    let refresh_secret = issued["refresh_secret"].as_str().unwrap().to_owned();

    // The exchange records the sign-in time, equal to the grant issue time.
    let (issued_at, authenticated_at): (String, String) =
        rusqlite::Connection::open(server.database())
            .expect("database")
            .query_row(
                "SELECT issued_at, authenticated_at FROM refresh_credentials
         WHERE consumed_at IS NULL AND revoked_at IS NULL",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("credential row");
    assert!(
        !authenticated_at.is_empty(),
        "exchange sets authenticated_at"
    );
    assert_eq!(
        authenticated_at, issued_at,
        "the sign-in time is the exchange time"
    );

    // Rotation copies the sign-in time; it never counts as a fresh sign-in.
    let fixed = "2026-01-01T00:00:00.000Z";
    let server = server.restart_with(|database| {
        let connection = rusqlite::Connection::open(database).expect("database");
        let updated = connection
            .execute(
                "UPDATE refresh_credentials SET authenticated_at = ?1
                 WHERE consumed_at IS NULL AND revoked_at IS NULL",
                rusqlite::params![fixed],
            )
            .expect("edit authenticated_at");
        assert_eq!(updated, 1);
    });
    let (status, rotated) = post(
        server.address,
        "/v1/auth/refresh",
        &json!({"refresh_secret": refresh_secret}),
    );
    assert_eq!(status, 200, "{rotated}");
    let rotated_at: String = rusqlite::Connection::open(server.database())
        .expect("database")
        .query_row(
            "SELECT authenticated_at FROM refresh_credentials
             WHERE consumed_at IS NULL AND revoked_at IS NULL",
            [],
            |row| row.get(0),
        )
        .expect("rotated row");
    assert_eq!(
        rotated_at, fixed,
        "refresh copies the exchange time instead of recording now"
    );

    // A credential that predates schema 011 reads '' and keeps it on rotation.
    let server = server.restart_with(|database| {
        let connection = rusqlite::Connection::open(database).expect("database");
        connection
            .execute(
                "UPDATE refresh_credentials SET authenticated_at = ''
                 WHERE consumed_at IS NULL AND revoked_at IS NULL",
                [],
            )
            .expect("blank authenticated_at");
    });
    let new_refresh = rotated["refresh_secret"].as_str().unwrap().to_owned();
    let (status, rotated_again) = post(
        server.address,
        "/v1/auth/refresh",
        &json!({"refresh_secret": new_refresh}),
    );
    assert_eq!(status, 200, "{rotated_again}");
    let blank: String = rusqlite::Connection::open(server.database())
        .expect("database")
        .query_row(
            "SELECT authenticated_at FROM refresh_credentials
             WHERE consumed_at IS NULL AND revoked_at IS NULL",
            [],
            |row| row.get(0),
        )
        .expect("blank row");
    assert_eq!(blank, "", "an old credential must sign in again");

    let _ = server.stop_gracefully();
}

#[test]
fn credentials_survive_a_server_restart() {
    let issuer = TestIssuer::start();
    let server = start_server(issuer.issuer(), true, 900);
    let token = issuer.browser_token("subject-1", "nonce-1");
    let issued = exchange_ok(&server, &token, "nonce-1");
    let access_token = issued["access_token"].as_str().unwrap().to_owned();
    let refresh_secret = issued["refresh_secret"].as_str().unwrap().to_owned();

    let server = server.restart();

    let (status, session) = get(server.address, "/v1/session", Some(&access_token));
    assert_eq!(status, 200, "the access token survives restart: {session}");
    assert_eq!(
        session["org"]["id"].as_str(),
        Some("00000000-0000-4000-8000-0000000000a1")
    );

    let (status, rotated) = post(
        server.address,
        "/v1/auth/refresh",
        &json!({"refresh_secret": refresh_secret}),
    );
    assert_eq!(
        status, 200,
        "the refresh secret survives restart: {rotated}"
    );
    let new_access = rotated["access_token"].as_str().unwrap().to_owned();
    let (status, session) = get(server.address, "/v1/session", Some(&new_access));
    assert_eq!(status, 200, "{session}");

    let _ = server.stop_gracefully();
}

#[test]
fn refresh_rotates_credentials_and_reuse_revokes_the_device() {
    let issuer = TestIssuer::start();
    let server = start_server(issuer.issuer(), true, 900);
    let token = issuer.browser_token("subject-1", "nonce-1");
    let issued = exchange_ok(&server, &token, "nonce-1");
    let old_access = issued["access_token"].as_str().unwrap().to_owned();
    let old_refresh = issued["refresh_secret"].as_str().unwrap().to_owned();

    let (status, rotated) = post(
        server.address,
        "/v1/auth/refresh",
        &json!({"refresh_secret": old_refresh}),
    );
    assert_eq!(status, 200, "refresh failed: {rotated}");
    let new_access = rotated["access_token"].as_str().unwrap().to_owned();
    let new_refresh = rotated["refresh_secret"].as_str().unwrap().to_owned();
    assert_ne!(new_access, old_access);
    assert_ne!(new_refresh, old_refresh);

    let (status, session) = get(server.address, "/v1/session", Some(&new_access));
    assert_eq!(status, 200, "rotated access token works: {session}");

    // Presenting the consumed secret is reuse: the whole device is revoked.
    let (status, body) = post(
        server.address,
        "/v1/auth/refresh",
        &json!({"refresh_secret": old_refresh}),
    );
    assert_eq!(status, 401);
    assert_eq!(body["error"]["code"].as_str(), Some("refresh_reuse"));

    let (status, _) = get(server.address, "/v1/session", Some(&new_access));
    assert_eq!(status, 401, "reuse revokes the device access tokens");
    let (status, _) = get(server.address, "/v1/session", Some(&old_access));
    assert_eq!(status, 401, "reuse revokes every device access token");
    let (status, body) = post(
        server.address,
        "/v1/auth/refresh",
        &json!({"refresh_secret": new_refresh}),
    );
    assert_eq!(status, 401);
    assert_eq!(body["error"]["code"].as_str(), Some("grant_revoked"));

    let _ = server.stop_gracefully();
}

#[test]
fn logout_revokes_after_access_expiry_and_is_idempotent() {
    let issuer = TestIssuer::start();
    // A one-second access token expires before the logout call.
    let server = start_server(issuer.issuer(), true, 1);
    let token = issuer.browser_token("subject-1", "nonce-1");
    let issued = exchange_ok(&server, &token, "nonce-1");
    let access_token = issued["access_token"].as_str().unwrap().to_owned();
    let refresh_secret = issued["refresh_secret"].as_str().unwrap().to_owned();

    std::thread::sleep(Duration::from_secs(2));
    let (status, body) = get(server.address, "/v1/session", Some(&access_token));
    assert_eq!(status, 401);
    assert_eq!(body["error"]["code"].as_str(), Some("token_expired"));

    let (status, body) = post(
        server.address,
        "/v1/auth/logout",
        &json!({"refresh_secret": refresh_secret}),
    );
    assert_eq!(status, 200, "logout works after access expiry: {body}");
    assert_eq!(body["revoked"].as_bool(), Some(true));

    // Idempotent: the already-revoked secret is accepted.
    let (status, body) = post(
        server.address,
        "/v1/auth/logout",
        &json!({"refresh_secret": refresh_secret}),
    );
    assert_eq!(status, 200, "logout is idempotent: {body}");

    let (status, body) = post(
        server.address,
        "/v1/auth/refresh",
        &json!({"refresh_secret": refresh_secret}),
    );
    assert_eq!(status, 401);
    assert_eq!(body["error"]["code"].as_str(), Some("grant_revoked"));

    let _ = server.stop_gracefully();
}

#[test]
fn replay_is_refused_before_any_credential_write() {
    let issuer = TestIssuer::start();
    let server = start_server(issuer.issuer(), true, 900);
    let token = issuer.browser_token("subject-1", "nonce-1");
    exchange_ok(&server, &token, "nonce-1");

    let (status, body) = exchange(&server, exchange_body(&token, "browser", Some("nonce-1")));
    assert_eq!(status, 401);
    assert_eq!(body["error"]["code"].as_str(), Some("id_token_replayed"));
    assert!(body.get("access_token").is_none());
    assert!(body.get("refresh_secret").is_none());

    let connection = rusqlite::Connection::open(server.database()).expect("open database");
    let tokens: i64 = connection
        .query_row("SELECT count(*) FROM access_tokens", [], |row| row.get(0))
        .expect("count access tokens");
    assert_eq!(tokens, 1, "the replay issued nothing new");
    let replays: i64 = connection
        .query_row("SELECT count(*) FROM exchanged_id_tokens", [], |row| {
            row.get(0)
        })
        .expect("count replay rows");
    assert_eq!(replays, 1);

    let _ = server.stop_gracefully();
}

#[test]
fn replay_of_a_malleated_signature_is_refused_without_writing_credentials() {
    let issuer = TestIssuer::start();
    let server = start_server(issuer.issuer(), true, 900);
    let token = issuer.browser_token("subject-1", "nonce-1");
    exchange_ok(&server, &token, "nonce-1");

    // ES256 accepts both `(r, s)` and `(r, n - s)`. Re-keying replay on the
    // compact token would let this captured token be exchanged a second time.
    let reencoded = support::oidc::malleate_signature(&token);
    assert_ne!(token, reencoded, "the signature encoding must change");

    let (status, body) = exchange(
        &server,
        exchange_body(&reencoded, "browser", Some("nonce-1")),
    );
    assert_eq!(status, 401, "the malleated token must be refused: {body}");
    assert_eq!(body["error"]["code"].as_str(), Some("id_token_replayed"));
    assert!(body.get("access_token").is_none());
    assert!(body.get("refresh_secret").is_none());

    let connection = rusqlite::Connection::open(server.database()).expect("open database");
    for (table, expected) in [
        ("accounts", 1),
        ("devices", 1),
        ("refresh_credentials", 1),
        ("access_tokens", 1),
        ("exchanged_id_tokens", 1),
    ] {
        let count: i64 = connection
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .expect("count rows");
        assert_eq!(count, expected, "the replay wrote no new {table} row");
    }

    let _ = server.stop_gracefully();
}

#[test]
fn reenrolment_reuses_a_presented_device_and_replaces_a_revoked_one() {
    let issuer = TestIssuer::start();
    let server = start_server(issuer.issuer(), true, 900);
    let first_token = issuer.browser_token("subject-1", "nonce-1");
    let issued = exchange_ok(&server, &first_token, "nonce-1");
    let device_id = issued["device"]["device_id"]
        .as_str()
        .expect("device id")
        .to_owned();
    let refresh_secret = issued["refresh_secret"]
        .as_str()
        .expect("refresh secret")
        .to_owned();

    let (status, body) = post(
        server.address,
        "/v1/auth/logout",
        &json!({"refresh_secret": refresh_secret}),
    );
    assert_eq!(status, 200, "logout failed: {body}");

    // Re-login presents the previous device id, as the CLI preflight does.
    let second_token = issuer.browser_token("subject-1", "nonce-2");
    let mut body = exchange_body(&second_token, "browser", Some("nonce-2"));
    body["device"]["device_id"] = json!(device_id);
    let (status, reissued) = exchange(&server, body);
    assert_eq!(status, 200, "re-login failed: {reissued}");
    assert_eq!(
        reissued["device"]["device_id"].as_str(),
        Some(device_id.as_str()),
        "a non-revoked device is reused"
    );
    assert_eq!(reissued["account"]["subject"].as_str(), Some("subject-1"));

    // Simulate an operator revoking the device (administration is F-020).
    let connection = rusqlite::Connection::open(server.database()).expect("open database");
    connection
        .execute(
            "UPDATE devices SET revoked_at = '2026-01-01T00:00:00Z' WHERE device_id = ?1",
            rusqlite::params![device_id],
        )
        .expect("revoke the device row");
    drop(connection);

    let third_token = issuer.browser_token("subject-1", "nonce-3");
    let mut body = exchange_body(&third_token, "browser", Some("nonce-3"));
    body["device"]["device_id"] = json!(device_id);
    let (status, replaced) = exchange(&server, body);
    assert_eq!(status, 200, "post-revoke login failed: {replaced}");
    assert_ne!(
        replaced["device"]["device_id"].as_str(),
        Some(device_id.as_str()),
        "a revoked device is replaced"
    );

    let _ = server.stop_gracefully();
}

#[test]
fn rejects_wrong_issuer_audience_nonce_and_signature() {
    let issuer = TestIssuer::start();
    let server = start_server(issuer.issuer(), true, 900);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;

    let claims = |iss: &str, aud: &str, nonce: &str| {
        json!({
            "iss": iss,
            "aud": aud,
            "sub": "subject-1",
            "iat": now,
            "nbf": now,
            "exp": now + 900,
            "nonce": nonce,
        })
    };

    let wrong_issuer = issuer.key().sign(
        "test-key",
        &claims("https://evil.example.test", CLIENT_ID, "nonce-1"),
    );
    let (status, body) = exchange(
        &server,
        exchange_body(&wrong_issuer, "browser", Some("nonce-1")),
    );
    assert_eq!(status, 401, "{body}");

    let wrong_audience = issuer.key().sign(
        "test-key",
        &claims(issuer.issuer(), "another-client", "nonce-1"),
    );
    let (status, body) = exchange(
        &server,
        exchange_body(&wrong_audience, "browser", Some("nonce-1")),
    );
    assert_eq!(status, 401, "{body}");

    let good = issuer
        .key()
        .sign("test-key", &claims(issuer.issuer(), CLIENT_ID, "nonce-1"));
    let (status, body) = exchange(&server, exchange_body(&good, "browser", Some("nonce-2")));
    assert_eq!(status, 401, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("nonce_mismatch"));

    let (status, body) = exchange(&server, exchange_body(&good, "browser", None));
    assert_eq!(status, 401, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("nonce_mismatch"));

    // A different signing key with the expected kid is rejected.
    let other_key = support::oidc::TestKey::new();
    let bad_signature = other_key.sign("test-key", &claims(issuer.issuer(), CLIENT_ID, "nonce-1"));
    let (status, body) = exchange(
        &server,
        exchange_body(&bad_signature, "browser", Some("nonce-1")),
    );
    assert_eq!(status, 401, "{body}");

    // An unknown kid triggers a bounded refetch and is still rejected.
    let unknown_kid = issuer.key().sign(
        "unknown-kid",
        &claims(issuer.issuer(), CLIENT_ID, "nonce-1"),
    );
    let (status, body) = exchange(
        &server,
        exchange_body(&unknown_kid, "browser", Some("nonce-1")),
    );
    assert_eq!(status, 401, "{body}");

    let _ = server.stop_gracefully();
}

#[test]
fn rejects_expired_and_future_tokens() {
    let issuer = TestIssuer::start();
    let server = start_server(issuer.issuer(), true, 900);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;

    let expired = issuer.key().sign(
        "test-key",
        &json!({
            "iss": issuer.issuer(),
            "aud": CLIENT_ID,
            "sub": "subject-1",
            "iat": now - 900,
            "nbf": now - 900,
            "exp": now - 600,
            "nonce": "nonce-1",
        }),
    );
    let (status, body) = exchange(&server, exchange_body(&expired, "browser", Some("nonce-1")));
    assert_eq!(status, 401, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("token_expired"));

    let future = issuer.key().sign(
        "test-key",
        &json!({
            "iss": issuer.issuer(),
            "aud": CLIENT_ID,
            "sub": "subject-1",
            "iat": now + 600,
            "nbf": now + 600,
            "exp": now + 1_200,
            "nonce": "nonce-1",
        }),
    );
    let (status, body) = exchange(&server, exchange_body(&future, "browser", Some("nonce-1")));
    assert_eq!(status, 401, "{body}");

    let _ = server.stop_gracefully();
}

#[test]
fn device_flow_token_without_nonce_is_accepted_when_enabled() {
    let issuer = TestIssuer::start();
    let server = start_server(issuer.issuer(), true, 900);
    let token = issuer.device_token("subject-1");

    let mut body = json!({
        "id_token": token,
        "flow": "device",
        "device": {"hostname_label": "synthetic-host", "platform": "linux"},
    });
    let (status, issued) = post(server.address, "/v1/auth/exchange", &body);
    assert_eq!(status, 200, "device flow failed: {issued}");
    assert!(issued["access_token"].as_str().is_some());

    // The same shape as a browser flow without a nonce is refused.
    body["flow"] = json!("browser");
    let (status, body) = post(server.address, "/v1/auth/exchange", &body);
    assert_eq!(status, 401, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("nonce_mismatch"));

    let _ = server.stop_gracefully();
}

#[test]
fn jwks_failure_is_a_retryable_service_unavailable() {
    // Point the server at a loopback issuer with no listener: discovery fails.
    let directory = private_tempdir();
    let config = directory.path().join("server.toml");
    std::fs::write(
        &config,
        config_text(
            directory.path(),
            "127.0.0.1:0",
            "http://127.0.0.1:1",
            true,
            900,
        ),
    )
    .expect("write config");
    let mut child = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_postquay"))
            .args(["serve", "--config"])
            .arg(&config)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn the server"),
    );
    let stdout = child.stdout.take().expect("server stdout");
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).expect("readiness");
    let readiness: Value = serde_json::from_str(line.trim()).expect("readiness json");
    let address: SocketAddr = readiness["listen"].as_str().unwrap().parse().unwrap();
    wait_until_ready(address);

    // A structurally valid token cannot be verified because the keys are down.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let key = support::oidc::TestKey::new();
    let token = key.sign(
        "test-key",
        &json!({
            "iss": "http://127.0.0.1:1",
            "aud": CLIENT_ID,
            "sub": "subject-1",
            "iat": now,
            "nbf": now,
            "exp": now + 900,
            "nonce": "nonce-1",
        }),
    );
    let (status, body) = post(
        address,
        "/v1/auth/exchange",
        &exchange_body(&token, "browser", Some("nonce-1")),
    );
    assert_eq!(status, 503, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("jwks_unavailable"));
    assert_eq!(body["error"]["retryable"].as_bool(), Some(true));

    #[cfg(unix)]
    unsafe {
        libc::kill(child.id() as i32, libc::SIGTERM);
    }
    #[cfg(not(unix))]
    {
        let _ = child.kill();
    }
    let _ = child.wait();
}

#[test]
fn authorize_and_token_endpoints_complete_the_browser_flow() {
    let issuer = TestIssuer::start();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("callback listener");
    let callback = format!(
        "http://127.0.0.1:{}/callback",
        listener.local_addr().unwrap().port()
    );
    let verifier = "synthetic-pkce-verifier-with-enough-length-1234567890";
    let challenge = {
        use sha2::Digest;
        let digest = sha2::Sha256::digest(verifier.as_bytes());
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest)
    };

    // Drive the authorize endpoint with redirects disabled so the code is read
    // from the Location header.
    let url = format!(
        "{}/authorize?response_type=code&client_id={CLIENT_ID}&redirect_uri={}&scope=openid%20profile&state=state-1&nonce=nonce-1&code_challenge={challenge}&code_challenge_method=S256",
        issuer.issuer(),
        url::form_urlencoded::byte_serialize(callback.as_bytes()).collect::<String>()
    );
    let agent = ureq::AgentBuilder::new().redirects(0).build();
    let response = match agent.get(&url).call() {
        Ok(response) => response,
        Err(ureq::Error::Status(303, response)) => response,
        Err(error) => panic!("authorize failed: {error}"),
    };
    assert_eq!(response.status(), 303);
    let location = response
        .header("location")
        .expect("location header")
        .to_owned();
    let parsed = url::Url::parse(&location).expect("redirect url");
    let code = parsed
        .query_pairs()
        .find(|(key, _)| key == "code")
        .map(|(_, value)| value.into_owned())
        .expect("code");
    let state = parsed
        .query_pairs()
        .find(|(key, _)| key == "state")
        .map(|(_, value)| value.into_owned())
        .expect("state");
    assert_eq!(state, "state-1");

    // The token endpoint is form-encoded, not JSON.
    let token_url = format!("{}/token", issuer.issuer());
    let response = agent
        .post(&token_url)
        .send_form(&[
            ("grant_type", "authorization_code"),
            ("code", code.as_str()),
            ("redirect_uri", callback.as_str()),
            ("client_id", CLIENT_ID),
            ("code_verifier", verifier),
        ])
        .expect("token response");
    let mut text = String::new();
    response
        .into_reader()
        .read_to_string(&mut text)
        .expect("token body");
    let tokens: Value = serde_json::from_str(&text).expect("token json");
    assert!(tokens["id_token"].as_str().is_some());

    drop(listener);
}

#[test]
fn credentials_never_appear_in_logs_or_the_server_database() {
    let issuer = TestIssuer::start();
    let server = start_server(issuer.issuer(), true, 900);
    let token = issuer.browser_token("subject-1", "nonce-1");
    let issued = exchange_ok(&server, &token, "nonce-1");
    let access_token = issued["access_token"].as_str().unwrap().to_owned();
    let refresh_secret = issued["refresh_secret"].as_str().unwrap().to_owned();

    let database = std::fs::read(server.database()).expect("read database");
    let database_text = String::from_utf8_lossy(&database);
    let wal_path = PathBuf::from(format!("{}-wal", server.database().display()));
    let wal_text = std::fs::read(&wal_path)
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default();
    for secret in [&access_token, &refresh_secret, &token] {
        assert!(
            !database_text.contains(secret.as_str()),
            "the server database must contain only hashes"
        );
        assert!(
            !wal_text.contains(secret.as_str()),
            "the server WAL must contain only hashes"
        );
    }

    let connection = rusqlite::Connection::open(server.database()).expect("open database");
    let (hash_len, refresh_len): (i64, i64) = connection
        .query_row(
            "SELECT length(token_hash), (SELECT length(refresh_hash) FROM refresh_credentials LIMIT 1) FROM access_tokens LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("hash lengths");
    assert_eq!(hash_len, 32);
    assert_eq!(refresh_len, 32);

    // On non-Unix hosts the harness stops the child without a status, so the
    // binding is only asserted where an exit status exists.
    let (_status, stderr) = server.stop_gracefully();
    #[cfg(unix)]
    {
        let status = _status.expect("server exited");
        assert_eq!(status.code(), Some(0), "clean exit: {stderr}");
    }
    for secret in [&access_token, &refresh_secret, &token] {
        assert!(
            !stderr.contains(secret.as_str()),
            "the server log must not contain credentials"
        );
    }
}

#[test]
fn malformed_auth_payloads_are_rejected() {
    let issuer = TestIssuer::start();
    let server = start_server(issuer.issuer(), true, 900);
    let token = issuer.browser_token("subject-1", "nonce-1");

    for body in [
        json!({"id_token": token, "flow": "browser", "nonce": "nonce-1"}),
        json!({
            "id_token": token,
            "flow": "browser",
            "nonce": "nonce-1",
            "device": {"hostname_label": "synthetic-host"},
            "account_id": "forged",
        }),
        json!({
            "id_token": token,
            "flow": "browser",
            "nonce": "nonce-1",
            "device": {"hostname_label": "synthetic-host", "extra": true},
        }),
    ] {
        let (status, body) = post(server.address, "/v1/auth/exchange", &body);
        assert_eq!(status, 400, "{body}");
        assert_eq!(body["error"]["code"].as_str(), Some("invalid_payload"));
    }

    let _ = server.stop_gracefully();
}
