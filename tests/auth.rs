//! Connecting, refreshing and signing out against the real `postquay serve`
//! binary. Each person joins through a one-use invite printed by the server's
//! own command line, and a script through a key created there. No real keyring,
//! browser or user data is involved.

mod support;

use rusqlite::Connection;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::time::Duration;
use support::server::{
    OrganisationSeed, TestServer, config_text, get, invite, invite_link, operator, post,
    private_tempdir, wait_until_ready,
};

const ORG: &str = "00000000-0000-4000-8000-0000000000a1";

fn start_with(access_ttl: u64) -> TestServer {
    let directory = private_tempdir();
    let config = directory.path().join("server.toml");
    let seeds = [OrganisationSeed {
        id: ORG,
        name: "Synthetic A",
        admin: "subject-1",
    }];
    let text = config_text(directory.path(), "127.0.0.1:0", &seeds).replace(
        "access_token_ttl_seconds = 900",
        &format!("access_token_ttl_seconds = {access_ttl}"),
    );
    std::fs::write(&config, text).expect("write config");
    let server = TestServer::start(&config, directory);
    wait_until_ready(server.address);
    server
}

fn start() -> TestServer {
    start_with(900)
}

fn restart(server: TestServer) -> TestServer {
    let (_, _, directory) = server.stop_keep_directory();
    let config = directory.path().join("server.toml");
    let server = TestServer::start(&config, directory);
    wait_until_ready(server.address);
    server
}

fn device() -> Value {
    json!({"hostname_label": "synthetic-host", "platform": "linux"})
}

fn exchange(server: &TestServer, body: &Value) -> (u16, Value) {
    post(server.address, "/v1/auth/exchange", body, None)
}

fn connect(server: &TestServer) -> Value {
    let code = invite(server.address, "subject-1", None);
    let (status, body) = exchange(server, &json!({"invite": code, "device": device()}));
    assert_eq!(status, 200, "exchange failed: {body}");
    body
}

fn refresh(server: &TestServer, secret: &str) -> (u16, Value) {
    post(
        server.address,
        "/v1/auth/refresh",
        &json!({"refresh_secret": secret}),
        None,
    )
}

fn text(value: &Value, field: &str) -> String {
    value[field]
        .as_str()
        .unwrap_or_else(|| panic!("{field} in {value}"))
        .to_owned()
}

fn code_of(body: &Value) -> Option<&str> {
    body["error"]["code"].as_str()
}

fn database(server: &TestServer) -> Connection {
    Connection::open(server.database()).expect("database")
}

fn credentials(server: &TestServer) -> i64 {
    database(server)
        .query_row("SELECT count(*) FROM refresh_credentials", [], |row| {
            row.get(0)
        })
        .expect("credential count")
}

#[test]
fn an_invite_issues_credentials_and_session_reads_them() {
    let server = start();
    let issued = connect(&server);
    let access_token = text(&issued, "access_token");
    assert!(access_token.starts_with("pqa_"));
    assert!(text(&issued, "refresh_secret").starts_with("pqr_"));
    assert_eq!(issued["account"]["subject"].as_str(), Some("subject-1"));
    assert_eq!(issued["account"]["issuer"].as_str(), Some("local"));
    assert_eq!(
        issued["device"]["hostname_label"].as_str(),
        Some("synthetic-host")
    );
    assert!(issued["access_expires_at"].as_str().is_some());
    assert!(issued["refresh_expires_at"].as_str().is_some());
    assert_eq!(issued["organisation"]["org_id"].as_str(), Some(ORG));
    assert_eq!(issued["organisation"]["name"].as_str(), Some("Synthetic A"));

    let (status, session) = get(server.address, "/v1/session", Some(&access_token));
    assert_eq!(status, 200, "session failed: {session}");
    assert_eq!(session["account_id"], issued["account"]["account_id"]);
    assert_eq!(session["device_id"], issued["device"]["device_id"]);
    assert_eq!(session["org"]["id"].as_str(), Some(ORG));
    assert_eq!(session["org"]["role"].as_str(), Some("admin"));
    assert_eq!(session["org"]["kind"].as_str(), Some("human"));
    assert!(
        session.get("grant_id").is_none(),
        "no credential id is exposed"
    );
}

#[test]
fn an_invite_connects_one_computer_once() {
    let server = start();
    let code = invite(server.address, "subject-1", None);
    let body = json!({"invite": code, "device": device()});
    assert_eq!(exchange(&server, &body).0, 200);
    let before = credentials(&server);

    let (status, refused) = exchange(&server, &body);
    assert_eq!(status, 410, "{refused}");
    assert_eq!(code_of(&refused), Some("invite_consumed"));

    // A newer link replaces an unused older one.
    let old = invite(server.address, "subject-1", None);
    let _new = invite(server.address, "subject-1", None);
    let (status, refused) = exchange(&server, &json!({"invite": old, "device": device()}));
    assert_ne!(status, 200, "{refused}");

    let (status, refused) = exchange(
        &server,
        &json!({"invite": "2".repeat(24), "device": device()}),
    );
    assert_eq!(status, 404, "{refused}");
    assert_eq!(code_of(&refused), Some("invite_not_found"));
    assert_eq!(credentials(&server), before, "a refusal issues nothing");
}

/// Somebody may have copied the old credential of a computer that connects again.
#[test]
fn a_computer_that_connects_again_ends_its_old_credential() {
    let server = start();
    let first = connect(&server);
    let other = connect(&server);
    let used = text(&first, "refresh_secret");
    let (status, renewed) = refresh(&server, &used);
    assert_eq!(status, 200, "{renewed}");
    let mut device = device();
    device["device_id"] = first["device"]["device_id"].clone();
    let code = invite(server.address, "subject-1", None);
    let (status, second) = exchange(&server, &json!({"invite": code, "device": device}));
    assert_eq!(status, 200, "{second}");
    assert_eq!(second["device"]["device_id"], first["device"]["device_id"]);
    let old = text(&renewed, "access_token");
    assert_eq!(get(server.address, "/v1/session", Some(&old)).0, 401);
    // Showing one of them does not end the new sign-in either.
    for old in [used, text(&renewed, "refresh_secret")] {
        assert_eq!(refresh(&server, &old).0, 401);
    }
    for still in [&second, &other] {
        assert_eq!(refresh(&server, &text(still, "refresh_secret")).0, 200);
    }
}

#[test]
fn an_expired_invite_is_refused() {
    let server = start();
    let code = invite(server.address, "subject-1", None);
    database(&server)
        .execute(
            "UPDATE invites SET expires_at = '2020-01-01T00:00:00.000Z'",
            [],
        )
        .expect("expire the invite");
    let (status, refused) = exchange(&server, &json!({"invite": code, "device": device()}));
    assert_eq!(status, 410, "{refused}");
    assert_eq!(code_of(&refused), Some("invite_expired"));
}

#[test]
fn a_script_key_works_until_it_is_revoked() {
    let server = start();
    let created = operator(
        server.address,
        &[
            "key",
            "create",
            "--user",
            "subject-1",
            "--label",
            "nightly",
            "--expires",
            "30d",
        ],
    );
    let key = text(&created, "key");
    assert!(key.starts_with("pqk_"));

    let (status, issued) = exchange(&server, &json!({"key": key}));
    assert_eq!(status, 200, "{issued}");
    let access = text(&issued, "access_token");
    assert_eq!(get(server.address, "/v1/session", Some(&access)).0, 200);
    // The key says which computer it is; a caller cannot claim another.
    let (status, refused) = exchange(&server, &json!({"key": key, "device": device()}));
    assert_eq!(status, 400, "{refused}");

    operator(
        server.address,
        &["key", "revoke", created["key_id"].as_str().expect("key id")],
    );
    assert_eq!(get(server.address, "/v1/session", Some(&access)).0, 401);
    assert_eq!(refresh(&server, &text(&issued, "refresh_secret")).0, 401);
    assert_eq!(exchange(&server, &json!({"key": key})).0, 401);
}

#[test]
fn credentials_survive_a_server_restart() {
    let server = start();
    let issued = connect(&server);
    let server = restart(server);
    let access = text(&issued, "access_token");
    assert_eq!(get(server.address, "/v1/session", Some(&access)).0, 200);
    let (status, rotated) = refresh(&server, &text(&issued, "refresh_secret"));
    assert_eq!(status, 200, "{rotated}");
}

#[test]
fn refresh_rotates_credentials_and_reuse_revokes_the_device() {
    let server = start();
    let issued = connect(&server);
    let first = text(&issued, "refresh_secret");
    let (status, rotated) = refresh(&server, &first);
    assert_eq!(status, 200, "{rotated}");
    let second = text(&rotated, "refresh_secret");
    assert_ne!(first, second);
    let access = text(&rotated, "access_token");
    assert_eq!(get(server.address, "/v1/session", Some(&access)).0, 200);

    // A second use of a spent secret means it was copied.
    let (status, refused) = refresh(&server, &first);
    assert_eq!(status, 401, "{refused}");
    assert_eq!(code_of(&refused), Some("refresh_reuse"));
    assert_eq!(get(server.address, "/v1/session", Some(&access)).0, 401);
    assert_eq!(refresh(&server, &second).0, 401);
}

#[test]
fn logout_revokes_after_access_expiry_and_is_idempotent() {
    let server = start_with(1);
    let issued = connect(&server);
    std::thread::sleep(Duration::from_millis(1_200));
    let (status, expired) = get(
        server.address,
        "/v1/session",
        Some(&text(&issued, "access_token")),
    );
    assert_eq!(status, 401);
    assert_eq!(code_of(&expired), Some("token_expired"));

    let secret = text(&issued, "refresh_secret");
    for _ in 0..2 {
        let (status, body) = post(
            server.address,
            "/v1/auth/logout",
            &json!({"refresh_secret": secret}),
            None,
        );
        assert!((200..300).contains(&status), "{status} {body}");
    }
    assert_eq!(refresh(&server, &secret).0, 401);
}

#[test]
fn a_known_computer_keeps_its_identity_and_a_revoked_one_is_replaced() {
    let server = start();
    let first = connect(&server);
    let first_id = text(&first["device"], "device_id");
    let again = |id: &str| {
        let code = invite(server.address, "subject-1", None);
        let (status, body) = exchange(
            &server,
            &json!({
                "invite": code,
                "device": {"hostname_label": "synthetic-host", "device_id": id},
            }),
        );
        assert_eq!(status, 200, "{body}");
        text(&body["device"], "device_id")
    };
    assert_eq!(again(&first_id), first_id);
    database(&server)
        .execute(
            "UPDATE devices SET revoked_at = '2026-01-01T00:00:00.000Z' WHERE device_id = ?1",
            [&first_id],
        )
        .expect("revoke the device");
    assert_ne!(again(&first_id), first_id);
}

#[test]
fn malformed_auth_payloads_are_rejected() {
    let server = start();
    let code = invite(server.address, "subject-1", None);
    for body in [
        json!({"invite": code}),
        json!({"device": device()}),
        json!({"invite": code, "device": device(), "account_id": "forged"}),
        json!({"invite": code, "key": "pqk_x", "device": device()}),
        json!({"invite": code, "device": {"hostname_label": "synthetic-host", "extra": true}}),
        json!({"id_token": "header.payload.signature", "device": device()}),
    ] {
        let (status, body) = exchange(&server, &body);
        assert_eq!(status, 400, "{body}");
        assert_eq!(code_of(&body), Some("invalid_payload"));
    }
}

/// It would take the place of a browser, and a browser its place.
#[test]
fn a_computer_does_not_pass_for_a_browser() {
    let server = start();
    let code = invite(server.address, "subject-1", None);
    for platform in ["web", " Web "] {
        let device = json!({"hostname_label": "synthetic-host", "platform": platform});
        let (status, refused) = exchange(&server, &json!({"invite": code, "device": device}));
        assert_eq!(status, 400, "{refused}");
    }
    let (status, issued) = exchange(&server, &json!({"invite": code, "device": device()}));
    assert_eq!(status, 200, "{issued}");
}

#[test]
fn secrets_never_appear_in_logs_or_the_server_database() {
    let server = start();
    let code = invite(server.address, "subject-1", None);
    let (status, issued) = exchange(&server, &json!({"invite": code, "device": device()}));
    assert_eq!(status, 200, "{issued}");
    let created = operator(server.address, &["key", "create", "--user", "subject-1"]);
    let key = text(&created, "key");
    let (status, by_key) = exchange(&server, &json!({"key": key}));
    assert_eq!(status, 200, "{by_key}");
    let (status, renewed) = refresh(&server, &text(&issued, "refresh_secret"));
    assert_eq!(status, 200, "{renewed}");
    let (status, last) = refresh(&server, &text(&renewed, "refresh_secret"));
    assert_eq!(status, 200, "{last}");
    for answer in [&issued, &renewed, &by_key] {
        let token = text(answer, "access_token");
        let (status, _) = get(server.address, "/v1/session", Some(&token));
        assert!(matches!(status, 200 | 401), "{status}");
    }
    let secrets = [
        code,
        text(&issued, "access_token"),
        text(&issued, "refresh_secret"),
        text(&renewed, "access_token"),
        text(&renewed, "refresh_secret"),
        text(&by_key, "access_token"),
        key,
    ];

    let mut stored = std::fs::read(server.database()).expect("read database");
    let wal = PathBuf::from(format!("{}-wal", server.database().display()));
    stored.extend(std::fs::read(wal).unwrap_or_default());
    let stored = String::from_utf8_lossy(&stored).into_owned();
    let (_, log) = server.stop_gracefully();
    assert!(!log.is_empty(), "there is a log to look at");
    for secret in &secrets {
        assert!(!stored.contains(secret.as_str()), "only hashes are stored");
        assert!(!log.contains(secret.as_str()), "the log holds no secret");
    }
}

#[test]
fn a_link_names_the_address_it_was_asked_for() {
    let server = start();
    let origin = format!("http://{}", server.address);
    let link = invite_link(&origin, "subject-1");
    let code = link.strip_prefix(&format!("{origin}/join/")).expect("link");
    assert_eq!(code.len(), 24);
    // Opening the page spends nothing.
    for _ in 0..2 {
        assert_eq!(
            support::server::agent()
                .get(&link)
                .call()
                .expect("join page")
                .status(),
            200
        );
    }
    let (status, body) = exchange(&server, &json!({"invite": code, "device": device()}));
    assert_eq!(status, 200, "{body}");
}
