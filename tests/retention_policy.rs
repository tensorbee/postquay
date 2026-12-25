//! F-048 standing retention policy on the real `postquay serve` binary.
//!
//! Synthetic accounts, devices, an in-process OIDC issuer and a disposable
//! temporary database only. Time moves only through a stopped server's SQLite
//! fixture (S7-R11, S8-R11). No real identity provider, channel, message,
//! backup or credential is contacted.

mod support;

use serde_json::{Value, json};
use support::oidc::TestIssuer;
use support::server::{
    OrganisationSeed, TestServer, config_text, get, post, private_tempdir, wait_until_ready,
};
use uuid::Uuid;

const ORG: &str = "77777777-7777-4777-8777-777777777777";
const ORG_TWO: &str = "78787878-7878-4878-8878-787878787878";

fn start(issuer: &TestIssuer) -> TestServer {
    let directory = private_tempdir();
    let config = directory.path().join("server.toml");
    let seeds = [
        OrganisationSeed {
            id: ORG,
            name: "Synthetic",
            bootstrap_subject: "subject-a",
        },
        OrganisationSeed {
            id: ORG_TWO,
            name: "Other",
            bootstrap_subject: "subject-e",
        },
    ];
    let text = config_text(directory.path(), "127.0.0.1:0", issuer.issuer(), &seeds);
    std::fs::write(&config, text).expect("write config");
    let server = TestServer::start(&config, directory);
    wait_until_ready(server.address);
    server
}

fn exchange(
    server: &TestServer,
    issuer: &TestIssuer,
    subject: &str,
    nonce: &str,
    hostname: &str,
    organisation: &str,
) -> Value {
    let token = issuer.browser_token(subject, nonce);
    let body = json!({
        "id_token": token,
        "flow": "browser",
        "nonce": nonce,
        "organisation_id": organisation,
        "device": {"hostname_label": hostname, "platform": "linux"},
    });
    let (status, value) = post(server.address, "/v1/auth/exchange", &body, None);
    assert_eq!(status, 200, "exchange failed: {value}");
    value
}

fn access(value: &Value) -> String {
    value["access_token"]
        .as_str()
        .expect("access token")
        .to_owned()
}

fn account(value: &Value) -> String {
    value["account"]["account_id"]
        .as_str()
        .expect("account id")
        .to_owned()
}

fn add_member(server: &TestServer, issuer: &TestIssuer, admin_token: &str, subject: &str) {
    let (status, body) = post(
        server.address,
        "/v1/admin/members",
        &json!({"role": "member", "kind": "human", "issuer": issuer.issuer(), "subject": subject}),
        Some(admin_token),
    );
    assert_eq!(status, 201, "add member failed: {body}");
}

fn create_channel(server: &TestServer, token: &str, name: &str, agent: &str) -> Value {
    let (status, body) = post(
        server.address,
        "/v1/channels",
        &json!({"name": name, "agent": agent}),
        Some(token),
    );
    assert_eq!(status, 201, "channel creation failed: {body}");
    body
}

#[allow(clippy::too_many_arguments)]
fn join(
    server: &TestServer,
    issuer: &TestIssuer,
    admin_token: &str,
    channel_id: &str,
    subject: &str,
    agent_name: &str,
    nonce: &str,
    hostname: &str,
) -> (String, String, String) {
    add_member(server, issuer, admin_token, subject);
    let value = exchange(server, issuer, subject, nonce, hostname, ORG);
    let token = access(&value);
    let account_id = account(&value);
    let (status, invitation) = post(
        server.address,
        &format!("/v1/channels/{channel_id}/invitations"),
        &json!({"intended_account_id": account_id, "agent_name": agent_name}),
        Some(admin_token),
    );
    assert_eq!(status, 201, "{invitation}");
    let invite = invitation["invite"].as_str().expect("invite");
    let rest = invite.strip_prefix("postquay://").expect("invite scheme");
    let (_origin, rest) = rest.split_once("/join/").expect("join path");
    let (invite_id, secret) = rest.split_once('#').expect("invite id and secret");
    let (status, redeemed) = post(
        server.address,
        "/v1/invitations/redeem",
        &json!({"invite_id": invite_id, "secret": secret}),
        Some(&token),
    );
    assert_eq!(status, 200, "{redeemed}");
    let agent_id = redeemed["agent_id"].as_str().expect("agent").to_owned();
    (token, account_id, agent_id)
}

fn create_session(server: &TestServer, token: &str, channel_id: &str, agent_id: &str) -> String {
    let (status, body) = post(
        server.address,
        "/v1/sessions",
        &json!({"channel_id": channel_id, "agent_id": agent_id, "tool_label": "postquay"}),
        Some(token),
    );
    assert_eq!(status, 201, "session creation failed: {body}");
    body["session_id"].as_str().expect("session id").to_owned()
}

fn publish(server: &TestServer, token: &str, channel_id: &str, body: &Value) -> (u16, Value) {
    post(
        server.address,
        &format!("/v1/channels/{channel_id}/messages"),
        body,
        Some(token),
    )
}

fn policy(server: &TestServer, token: &str, channel_id: &str, body: &Value) -> (u16, Value) {
    post(
        server.address,
        &format!("/v1/admin/channels/{channel_id}/retention/policy"),
        body,
        Some(token),
    )
}

fn policy_status(server: &TestServer, token: &str, channel_id: &str) -> (u16, Value) {
    get(
        server.address,
        &format!("/v1/admin/channels/{channel_id}/retention/policy"),
        Some(token),
    )
}

fn restart_with(server: TestServer, edit: impl FnOnce(&rusqlite::Connection)) -> TestServer {
    let (status, _stderr, directory) = server.stop_keep_directory();
    assert_eq!(status.and_then(|status| status.code()), Some(0));
    {
        let connection =
            rusqlite::Connection::open(directory.path().join("server.sqlite3")).expect("database");
        edit(&connection);
    }
    let config = directory.path().join("server.toml");
    let restarted = TestServer::start(&config, directory);
    wait_until_ready(restarted.address);
    restarted
}

fn resolved_thread(server: &TestServer, token: &str, channel_id: &str, session: &str, label: &str) {
    let message_id = Uuid::new_v4().to_string();
    let (status, message) = publish(
        server,
        token,
        channel_id,
        &json!({
            "message_id": message_id,
            "operation_id": Uuid::new_v4().to_string(),
            "generation": 1,
            "session_id": session,
            "kind": "status",
            "subject": format!("synthetic subject {label}"),
            "body": format!("synthetic body {label}"),
        }),
    );
    assert_eq!(status, 201, "{message}");
}

#[test]
fn a_server_policy_defaults_off_and_needs_admin_a_fresh_sign_in_and_the_phrase() {
    let issuer = TestIssuer::start();
    let server = start(&issuer);
    let admin = exchange(&server, &issuer, "subject-a", "nonce-a", "admin-host", ORG);
    let admin_token = access(&admin);
    let admin_account = account(&admin);
    let channel = create_channel(&server, &admin_token, "pilot", "infra");
    let channel_id = channel["channel_id"]
        .as_str()
        .expect("channel id")
        .to_owned();
    let admin_agent = channel["agent_id"].as_str().expect("agent").to_owned();
    let admin_session = create_session(&server, &admin_token, &channel_id, &admin_agent);
    let id8 = &channel_id[..8];
    let phrase = format!("POLICY pilot {id8} 1");

    // Both scopes default off and the server estimate is computed without a
    // ticket.
    let (status, body) = policy_status(&server, &admin_token, &channel_id);
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["enabled"].as_bool(), Some(false));
    assert_eq!(body["scope"].as_str(), Some("server"));
    assert_eq!(body["min_age_seconds"].as_i64(), Some(2_592_000));
    assert_eq!(body["max_batch_threads"].as_i64(), Some(100));
    assert_eq!(body["max_batch_bytes"].as_i64(), Some(536_870_912));
    assert_eq!(body["interval_seconds"].as_i64(), Some(604_800));
    assert_eq!(body["estimate"]["threads"].as_i64(), Some(0));
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    let previews: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM retention_previews WHERE channel_id = ?1",
            rusqlite::params![channel_id],
            |row| row.get(0),
        )
        .expect("preview count");
    assert_eq!(previews, 0, "a status read never mints a ticket");

    // An agent session body is refused before any lookup.
    let (status, body) = policy(
        &server,
        &admin_token,
        &channel_id,
        &json!({
            "operation_id": Uuid::new_v4().to_string(),
            "action": "grant",
            "min_age_seconds": 86_400,
            "confirm": phrase,
            "session_id": admin_session,
        }),
    );
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("operator_forbidden"));

    // A missing or wrong phrase is refused.
    let (status, body) = policy(
        &server,
        &admin_token,
        &channel_id,
        &json!({
            "operation_id": Uuid::new_v4().to_string(),
            "action": "grant",
            "min_age_seconds": 86_400,
            "confirm": "POLICY pilot wrong 1",
        }),
    );
    assert_eq!(status, 400, "{body}");
    assert_eq!(
        body["error"]["code"].as_str(),
        Some("confirmation_required")
    );

    // A member who is not a channel admin is refused.
    let (member_token, _, _) = join(
        &server,
        &issuer,
        &admin_token,
        &channel_id,
        "subject-b",
        "helper",
        "nonce-b",
        "member-host",
    );
    let (status, body) = policy(
        &server,
        &member_token,
        &channel_id,
        &json!({
            "operation_id": Uuid::new_v4().to_string(),
            "action": "grant",
            "min_age_seconds": 86_400,
            "confirm": phrase,
        }),
    );
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("forbidden"));

    // Another organisation sees the uniform 404.
    let other = exchange(
        &server,
        &issuer,
        "subject-e",
        "nonce-e",
        "other-host",
        ORG_TWO,
    );
    let (status, body) = policy(
        &server,
        &access(&other),
        &channel_id,
        &json!({
            "operation_id": Uuid::new_v4().to_string(),
            "action": "grant",
            "min_age_seconds": 86_400,
            "confirm": phrase,
        }),
    );
    assert_eq!(status, 404, "{body}");

    // The exact immutable-ID phrase grants the policy, records one audit row and
    // one account-keyed receipt, and the status read reports it enabled.
    let operation_id = Uuid::new_v4().to_string();
    let (status, body) = policy(
        &server,
        &admin_token,
        &channel_id,
        &json!({
            "operation_id": operation_id,
            "action": "grant",
            "min_age_seconds": 86_400,
            "max_batch_threads": 10,
            "interval_seconds": 3_600,
            "expires_in_seconds": 3_600,
            "confirm": phrase,
        }),
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["enabled"].as_bool(), Some(true));
    assert_eq!(body["min_age_seconds"].as_i64(), Some(86_400));
    assert_eq!(body["max_batch_threads"].as_i64(), Some(10));
    assert_eq!(body["interval_seconds"].as_i64(), Some(3_600));

    // The same operation ID and digest replays the receipt without a second row.
    let (status, replay) = policy(
        &server,
        &admin_token,
        &channel_id,
        &json!({
            "operation_id": operation_id,
            "action": "grant",
            "min_age_seconds": 86_400,
            "max_batch_threads": 10,
            "interval_seconds": 3_600,
            "expires_in_seconds": 3_600,
            "confirm": phrase,
        }),
    );
    assert_eq!(status, 200, "{replay}");
    assert_eq!(replay["replayed"].as_bool(), Some(true));

    let connection = rusqlite::Connection::open(server.database()).expect("database");
    let audits: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM retention_audit
             WHERE channel_id = ?1 AND action = 'policy_grant'",
            rusqlite::params![channel_id],
            |row| row.get(0),
        )
        .expect("audit count");
    assert_eq!(audits, 1, "a replay writes no second audit row");
    let receipts: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM mutation_receipts
             WHERE channel_id = ?1 AND kind = 'retention_policy'",
            rusqlite::params![channel_id],
            |row| row.get(0),
        )
        .expect("receipt count");
    assert_eq!(receipts, 1);

    let (status, body) = policy_status(&server, &admin_token, &channel_id);
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["enabled"].as_bool(), Some(true));
    assert!(body["next_due_at"].as_str().is_some());
    assert!(body["expires_at"].as_str().is_some());
    assert!(body.get("granted_by_account_id").is_some());
    assert!(body["last_report"].as_object().is_some());

    // Revoke needs the immutable-ID revoke phrase and stops future runs.
    let revoke = format!("POLICY pilot {id8} REVOKE");
    let (status, body) = policy(
        &server,
        &admin_token,
        &channel_id,
        &json!({
            "operation_id": Uuid::new_v4().to_string(),
            "action": "revoke",
            "confirm": revoke,
        }),
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["enabled"].as_bool(), Some(false));
    assert!(body["revoked_at"].as_str().is_some());
    let (status, body) = policy_status(&server, &admin_token, &channel_id);
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["enabled"].as_bool(), Some(false));

    // A grant needs a sign-in inside the 600 s window, not just a live token.
    let account_id = admin_account.clone();
    let server = restart_with(server, move |connection| {
        connection
            .execute(
                "UPDATE refresh_credentials SET authenticated_at = '2020-01-01T00:00:00Z'
                 WHERE account_id = ?1",
                rusqlite::params![account_id],
            )
            .expect("stale sign-in");
    });
    let (status, body) = policy(
        &server,
        &admin_token,
        &channel_id,
        &json!({
            "operation_id": Uuid::new_v4().to_string(),
            "action": "grant",
            "min_age_seconds": 86_400,
            "confirm": phrase,
        }),
    );
    assert_eq!(status, 401, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("reauth_required"));
    let _ = server.stop_gracefully();
}

#[test]
fn a_due_policy_pauses_on_volume_and_runs_once_after_missed_slots() {
    let issuer = TestIssuer::start();
    let server = start(&issuer);
    let admin = exchange(&server, &issuer, "subject-a", "nonce-a", "admin-host", ORG);
    let admin_token = access(&admin);
    let admin_account = account(&admin);
    let channel = create_channel(&server, &admin_token, "pilot", "infra");
    let channel_id = channel["channel_id"]
        .as_str()
        .expect("channel id")
        .to_owned();
    let admin_agent = channel["agent_id"].as_str().expect("agent").to_owned();
    let admin_session = create_session(&server, &admin_token, &channel_id, &admin_agent);
    let id8 = &channel_id[..8];
    let phrase = format!("POLICY pilot {id8} 1");

    resolved_thread(&server, &admin_token, &channel_id, &admin_session, "one");
    resolved_thread(&server, &admin_token, &channel_id, &admin_session, "two");

    let (status, body) = policy(
        &server,
        &admin_token,
        &channel_id,
        &json!({
            "operation_id": Uuid::new_v4().to_string(),
            "action": "grant",
            "min_age_seconds": 86_400,
            "max_batch_threads": 1,
            "interval_seconds": 3_600,
            "expires_in_seconds": 86_400,
            "confirm": phrase,
        }),
    );
    assert_eq!(status, 200, "{body}");

    // A stopped-server fixture makes both threads older than one day, keeps the
    // grantor's device current and makes the slot due. Two eligible threads
    // exceed the maximum batch, so the run pauses and creates no job.
    let channel = channel_id.clone();
    let account = admin_account.clone();
    let server = restart_with(server, move |connection| {
        let trigger_sql: String = connection
            .query_row(
                "SELECT sql FROM sqlite_master
                 WHERE type = 'trigger' AND name = 'messages_immutable_update'",
                [],
                |row| row.get(0),
            )
            .expect("immutable trigger");
        connection
            .execute_batch(
                "DROP TRIGGER messages_immutable_update;
                 UPDATE messages SET created_at = '2020-01-01T00:00:00Z';",
            )
            .expect("backdate messages");
        connection
            .execute_batch(&trigger_sql)
            .expect("restore immutable trigger");
        connection
            .execute(
                "UPDATE devices SET last_seen_at = '2026-01-01T00:00:00Z'
                 WHERE account_id = ?1",
                rusqlite::params![account],
            )
            .expect("current device");
        connection
            .execute(
                "UPDATE retention_policies
                 SET next_due_at = '2020-01-01T00:00:00Z'
                 WHERE channel_id = ?1",
                rusqlite::params![channel],
            )
            .expect("due slot");
    });

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let body = loop {
        let (status, value) = policy_status(&server, &admin_token, &channel_id);
        assert_eq!(status, 200, "{value}");
        if value["pause_reason"].as_str() == Some("volume_exceeded") {
            break value;
        }
        if std::time::Instant::now() >= deadline {
            panic!("the due policy did not pause: {value}");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    assert_eq!(body["pause_reason"].as_str(), Some("volume_exceeded"));
    assert_eq!(body["last_outcome"].as_str(), Some("paused"));
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    let jobs: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM trim_jobs WHERE channel_id = ?1",
            rusqlite::params![channel_id],
            |row| row.get(0),
        )
        .expect("job count");
    assert_eq!(jobs, 0, "a paused policy creates no job");
    let pauses: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM retention_audit
             WHERE channel_id = ?1 AND action = 'policy_pause'",
            rusqlite::params![channel_id],
            |row| row.get(0),
        )
        .expect("pause audit");
    assert_eq!(pauses, 1);

    // An update raises the maximum batch. Two missed slots collapse to one run
    // and the policy's next due moves one interval forward.
    let (status, body) = policy(
        &server,
        &admin_token,
        &channel_id,
        &json!({
            "operation_id": Uuid::new_v4().to_string(),
            "action": "update",
            "min_age_seconds": 86_400,
            "max_batch_threads": 10,
            "interval_seconds": 3_600,
            "confirm": phrase,
        }),
    );
    assert_eq!(status, 200, "{body}");
    let channel = channel_id.clone();
    let server = restart_with(server, move |connection| {
        connection
            .execute(
                "UPDATE retention_policies SET next_due_at = '2020-01-01T00:00:00Z'
                 WHERE channel_id = ?1",
                rusqlite::params![channel],
            )
            .expect("due slot");
    });

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let body = loop {
        let (status, value) = policy_status(&server, &admin_token, &channel_id);
        assert_eq!(status, 200, "{value}");
        if value["last_outcome"].as_str() == Some("completed") {
            break value;
        }
        if std::time::Instant::now() >= deadline {
            panic!("the due policy did not complete: {value}");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    assert_eq!(body["enabled"].as_bool(), Some(true));
    assert_eq!(body["pause_reason"], Value::Null);
    assert_eq!(body["last_outcome"].as_str(), Some("completed"));
    assert_eq!(body["last_report"]["retired_threads"].as_i64(), Some(2));
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    let jobs: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM trim_jobs WHERE channel_id = ?1 AND source = 'policy'",
            rusqlite::params![channel_id],
            |row| row.get(0),
        )
        .expect("policy jobs");
    assert_eq!(jobs, 1, "two missed slots create one job");
    let runs: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM retention_audit
             WHERE channel_id = ?1 AND action = 'policy_run'",
            rusqlite::params![channel_id],
            |row| row.get(0),
        )
        .expect("run audit");
    assert_eq!(runs, 1);
    let next_due: String = connection
        .query_row(
            "SELECT next_due_at FROM retention_policies WHERE channel_id = ?1",
            rusqlite::params![channel_id],
            |row| row.get(0),
        )
        .expect("next due");
    assert!(next_due.as_str() > "2020-01-01T00:00:00Z");
    drop(connection);

    // An expired grant pauses visibly and creates no further job.
    let channel = channel_id.clone();
    let server = restart_with(server, move |connection| {
        connection
            .execute(
                "UPDATE retention_policies
                 SET expires_at = '2020-01-01T00:00:00Z',
                     next_due_at = '2020-01-01T00:00:00Z'
                 WHERE channel_id = ?1",
                rusqlite::params![channel],
            )
            .expect("expired grant");
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let body = loop {
        let (status, value) = policy_status(&server, &admin_token, &channel_id);
        assert_eq!(status, 200, "{value}");
        if value["pause_reason"].as_str() == Some("grant_expired") {
            break value;
        }
        if std::time::Instant::now() >= deadline {
            panic!("the expired grant did not pause: {value}");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    assert_eq!(body["pause_reason"].as_str(), Some("grant_expired"));
    assert_eq!(body["last_outcome"].as_str(), Some("paused"));
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    let jobs: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM trim_jobs
             WHERE channel_id = ?1 AND source = 'policy'",
            rusqlite::params![channel_id],
            |row| row.get(0),
        )
        .expect("policy jobs");
    assert_eq!(jobs, 1, "an expired grant creates no new job");
    let pauses: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM retention_audit
             WHERE channel_id = ?1 AND action = 'policy_pause'",
            rusqlite::params![channel_id],
            |row| row.get(0),
        )
        .expect("pause audits");
    assert_eq!(pauses, 2, "the volume and expiry pauses are both audited");
    let _ = server.stop_gracefully();
}

/// Finding 1 (pass 3): an update keeps the grantor, so when that grantor has
/// lost administrator rights the update is refused `retention_blocked` with
/// reason `operator_revoked` (409, exit 2) and a grant from another
/// administrator resumes the policy with the new grantor (S8-R4).
#[test]
fn an_update_is_refused_when_the_grantor_is_revoked_and_a_new_grant_resumes() {
    let issuer = TestIssuer::start();
    let server = start(&issuer);
    let admin = exchange(&server, &issuer, "subject-a", "nonce-a", "admin-host", ORG);
    let admin_token = access(&admin);
    let admin_account = account(&admin);
    let channel = create_channel(&server, &admin_token, "pilot", "infra");
    let channel_id = channel["channel_id"]
        .as_str()
        .expect("channel id")
        .to_owned();
    let id8 = &channel_id[..8];
    let phrase = format!("POLICY pilot {id8} 1");

    let (status, body) = policy(
        &server,
        &admin_token,
        &channel_id,
        &json!({
            "operation_id": Uuid::new_v4().to_string(),
            "action": "grant",
            "min_age_seconds": 86_400,
            "max_batch_threads": 10,
            "interval_seconds": 3_600,
            "expires_in_seconds": 86_400,
            "confirm": phrase,
        }),
    );
    assert_eq!(status, 200, "{body}");

    // A second human member joins the organisation, then a stopped-server
    // fixture removes the first administrator's roles and promotes the second.
    add_member(&server, &issuer, &admin_token, "subject-b");
    let second = exchange(&server, &issuer, "subject-b", "nonce-b", "second-host", ORG);
    let second_token = access(&second);
    let second_account = account(&second);
    let first_account = admin_account.clone();
    let channel_grantor = admin_account.clone();
    let promoted = second_account.clone();
    let fixture_channel = channel_id.clone();
    let server = restart_with(server, move |connection| {
        connection
            .execute(
                "UPDATE org_memberships SET role = 'member' WHERE account_id = ?1",
                rusqlite::params![first_account],
            )
            .expect("revoke the grantor's organisation admin role");
        connection
            .execute(
                "UPDATE channel_memberships SET role = 'member'
                 WHERE channel_id = ?1 AND account_id = ?2",
                rusqlite::params![fixture_channel, channel_grantor],
            )
            .expect("revoke the grantor's channel admin role");
        connection
            .execute(
                "UPDATE org_memberships SET role = 'admin' WHERE account_id = ?1",
                rusqlite::params![promoted],
            )
            .expect("promote the second administrator");
    });

    // The second administrator's update is refused and writes nothing.
    let (status, body) = policy(
        &server,
        &second_token,
        &channel_id,
        &json!({
            "operation_id": Uuid::new_v4().to_string(),
            "action": "update",
            "min_age_seconds": 86_400,
            "max_batch_threads": 20,
            "interval_seconds": 3_600,
            "confirm": phrase,
        }),
    );
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("retention_blocked"));
    assert_eq!(body["reason"].as_str(), Some("operator_revoked"));
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    let (grantor, threads): (String, i64) = connection
        .query_row(
            "SELECT granted_by_account_id, max_batch_threads
             FROM retention_policies WHERE channel_id = ?1",
            rusqlite::params![channel_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("policy");
    assert_eq!(grantor, admin_account, "a refused update changes nothing");
    assert_eq!(threads, 10);
    let updates: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM retention_audit
             WHERE channel_id = ?1 AND action = 'policy_update'",
            rusqlite::params![channel_id],
            |row| row.get(0),
        )
        .expect("update audits");
    assert_eq!(updates, 0, "a refused update writes no audit row");
    drop(connection);

    // A grant from the second administrator resumes the policy and records
    // that administrator as the grantor.
    let (status, body) = policy(
        &server,
        &second_token,
        &channel_id,
        &json!({
            "operation_id": Uuid::new_v4().to_string(),
            "action": "grant",
            "min_age_seconds": 86_400,
            "max_batch_threads": 20,
            "interval_seconds": 3_600,
            "expires_in_seconds": 86_400,
            "confirm": phrase,
        }),
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["enabled"].as_bool(), Some(true));
    let (status, body) = policy_status(&server, &second_token, &channel_id);
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["enabled"].as_bool(), Some(true));
    assert_eq!(body["pause_reason"], Value::Null);
    assert_eq!(
        body["granted_by_account_id"].as_str(),
        Some(second_account.as_str())
    );
    let connection = rusqlite::Connection::open(server.database()).expect("database");
    let grantor: String = connection
        .query_row(
            "SELECT granted_by_account_id FROM retention_policies WHERE channel_id = ?1",
            rusqlite::params![channel_id],
            |row| row.get(0),
        )
        .expect("policy");
    assert_eq!(grantor, second_account);
    let grants: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM retention_audit
             WHERE channel_id = ?1 AND action = 'policy_grant'",
            rusqlite::params![channel_id],
            |row| row.get(0),
        )
        .expect("grant audits");
    assert_eq!(grants, 2, "the new grant is audited");
    let receipts: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM mutation_receipts
             WHERE channel_id = ?1 AND kind = 'retention_policy'",
            rusqlite::params![channel_id],
            |row| row.get(0),
        )
        .expect("receipts");
    assert_eq!(receipts, 2, "the refused update writes no receipt");
    drop(connection);
    let _ = server.stop_gracefully();
}
