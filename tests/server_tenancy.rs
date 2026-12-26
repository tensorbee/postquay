//! Integration tests for F-020 organisation membership and administrator
//! grants against the real `postquay serve` binary. Two synthetic organisations
//! are bootstrapped from configuration and two synthetic accounts sign in
//! through the in-process OIDC issuer. No real provider, keyring or identity is
//! used.

mod support;

use rusqlite::params;
use serde_json::{Value, json};
use support::oidc::TestIssuer;
use support::server::{
    OrganisationSeed, TestServer, config_text, delete, get, patch, post, private_tempdir,
    wait_until_ready,
};

const ORG_A: &str = "11111111-1111-4111-8111-111111111111";
const ORG_B: &str = "22222222-2222-4222-8222-222222222222";
const NAME_A: &str = "Synthetic A";
const NAME_B: &str = "Synthetic B";

fn start(issuer: &TestIssuer) -> TestServer {
    let directory = private_tempdir();
    let config = directory.path().join("server.toml");
    let seeds = [
        OrganisationSeed {
            id: ORG_A,
            name: NAME_A,
            bootstrap_subject: "subject-a",
        },
        OrganisationSeed {
            id: ORG_B,
            name: NAME_B,
            bootstrap_subject: "subject-b",
        },
    ];
    std::fs::write(
        &config,
        config_text(directory.path(), "127.0.0.1:0", issuer.issuer(), &seeds),
    )
    .expect("write config");
    let server = TestServer::start(&config, directory);
    wait_until_ready(server.address);
    server
}

fn exchange(
    server: &TestServer,
    issuer: &TestIssuer,
    subject: &str,
    nonce: &str,
    organisation_id: Option<&str>,
    hostname: &str,
) -> (u16, Value) {
    let token = issuer.browser_token(subject, nonce);
    let mut body = json!({
        "id_token": token,
        "flow": "browser",
        "nonce": nonce,
        "device": {"hostname_label": hostname, "platform": "linux"},
    });
    if let Some(organisation_id) = organisation_id {
        body["organisation_id"] = json!(organisation_id);
    }
    post(server.address, "/v1/auth/exchange", &body, None)
}

fn exchange_ok(
    server: &TestServer,
    issuer: &TestIssuer,
    subject: &str,
    nonce: &str,
    organisation_id: Option<&str>,
    hostname: &str,
) -> Value {
    let (status, body) = exchange(server, issuer, subject, nonce, organisation_id, hostname);
    assert_eq!(status, 200, "exchange failed: {body}");
    body
}

fn access(body: &Value) -> String {
    body["access_token"]
        .as_str()
        .expect("access token")
        .to_owned()
}

fn refresh(body: &Value) -> String {
    body["refresh_secret"]
        .as_str()
        .expect("refresh secret")
        .to_owned()
}

fn account(body: &Value) -> String {
    body["account"]["account_id"]
        .as_str()
        .expect("account id")
        .to_owned()
}

fn device(body: &Value) -> String {
    body["device"]["device_id"]
        .as_str()
        .expect("device id")
        .to_owned()
}

fn members(server: &TestServer, token: &str) -> Vec<Value> {
    let (status, body) = get(server.address, "/v1/admin/members", Some(token));
    assert_eq!(status, 200, "member list failed: {body}");
    body["members"].as_array().expect("members array").clone()
}

fn find_member<'a>(members: &'a [Value], account_id: &str) -> &'a Value {
    members
        .iter()
        .find(|member| member["account_id"].as_str() == Some(account_id))
        .unwrap_or_else(|| panic!("member {account_id} not listed: {members:?}"))
}

fn audit_count(database: &std::path::Path, org_id: &str, action: &str) -> i64 {
    let connection = rusqlite::Connection::open(database).expect("open database");
    connection
        .query_row(
            "SELECT count(*) FROM org_audit WHERE org_id = ?1 AND action = ?2",
            params![org_id, action],
            |row| row.get(0),
        )
        .expect("audit count")
}

fn active_human_admins(database: &std::path::Path, org_id: &str) -> i64 {
    let connection = rusqlite::Connection::open(database).expect("open database");
    connection
        .query_row(
            "SELECT count(*) FROM org_memberships
             WHERE org_id = ?1 AND role = 'admin' AND kind = 'human' AND state = 'active'",
            params![org_id],
            |row| row.get(0),
        )
        .expect("admin count")
}

#[test]
fn two_tenants_sign_in_and_only_see_their_own_organisation() {
    let issuer = TestIssuer::start();
    let server = start(&issuer);

    let a = exchange_ok(&server, &issuer, "subject-a", "nonce-a", None, "host-a");
    let b = exchange_ok(&server, &issuer, "subject-b", "nonce-b", None, "host-b");
    assert_eq!(a["organisation"]["org_id"].as_str(), Some(ORG_A));
    assert_eq!(a["organisation"]["name"].as_str(), Some(NAME_A));
    assert_eq!(b["organisation"]["org_id"].as_str(), Some(ORG_B));
    assert_eq!(b["organisation"]["name"].as_str(), Some(NAME_B));

    let a_token = access(&a);
    let b_token = access(&b);
    let (status, session) = get(server.address, "/v1/session", Some(&a_token));
    assert_eq!(status, 200, "{session}");
    assert_eq!(session["org"]["id"].as_str(), Some(ORG_A));
    assert_eq!(session["org"]["name"].as_str(), Some(NAME_A));
    assert_eq!(session["org"]["role"].as_str(), Some("admin"));
    assert_eq!(session["org"]["kind"].as_str(), Some("human"));

    let (status, session) = get(server.address, "/v1/session", Some(&b_token));
    assert_eq!(status, 200, "{session}");
    assert_eq!(session["org"]["id"].as_str(), Some(ORG_B));

    let (status, org) = get(server.address, "/v1/org", Some(&a_token));
    assert_eq!(status, 200, "{org}");
    assert_eq!(org["org_id"].as_str(), Some(ORG_A));
    assert_eq!(org["name"].as_str(), Some(NAME_A));
    assert_eq!(org["role"].as_str(), Some("admin"));
    assert!(org.get("orgs").is_none(), "only the caller's organisation");

    let a_members = members(&server, &a_token);
    assert_eq!(a_members.len(), 1);
    assert_eq!(
        a_members[0]["account_id"].as_str(),
        Some(account(&a).as_str())
    );
    assert_eq!(a_members[0]["role"].as_str(), Some("admin"));
    let b_members = members(&server, &b_token);
    assert_eq!(b_members.len(), 1);
    assert_eq!(
        b_members[0]["account_id"].as_str(),
        Some(account(&b).as_str())
    );

    let _ = server.stop_gracefully();
}

#[test]
fn exchange_resolves_memberships_and_pre_provisions_people() {
    let issuer = TestIssuer::start();
    let server = start(&issuer);
    let a = exchange_ok(&server, &issuer, "subject-a", "nonce-a", None, "host-a");
    let b = exchange_ok(&server, &issuer, "subject-b", "nonce-b", None, "host-b");
    let a_token = access(&a);
    let b_token = access(&b);

    // No membership: the caller learns its verified issuer and subject.
    let (status, body) = exchange(
        &server,
        &issuer,
        "subject-none",
        "nonce-none",
        None,
        "host-x",
    );
    assert_eq!(status, 403, "{body}");
    assert_eq!(
        body["error"]["code"].as_str(),
        Some("org_membership_required")
    );
    assert_eq!(body["issuer"].as_str(), Some(issuer.issuer()));
    assert_eq!(body["subject"].as_str(), Some("subject-none"));

    // An administrator pre-provisions a second person before first sign-in.
    let (status, created) = post(
        server.address,
        "/v1/admin/members",
        &json!({
            "role": "member",
            "kind": "human",
            "issuer": issuer.issuer(),
            "subject": "subject-c",
        }),
        Some(&a_token),
    );
    assert_eq!(status, 201, "{created}");
    assert_eq!(created["state"].as_str(), Some("active"));
    let subject_c_account = created["account_id"].as_str().expect("account").to_owned();

    let c = exchange_ok(&server, &issuer, "subject-c", "nonce-c", None, "host-c");
    assert_eq!(c["organisation"]["org_id"].as_str(), Some(ORG_A));
    assert_eq!(account(&c), subject_c_account);
    let c_token = access(&c);

    // A non-admin in the same organisation is forbidden, not a 404.
    let (status, body) = get(server.address, "/v1/admin/members", Some(&c_token));
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("forbidden"));
    let (status, body) = patch(
        server.address,
        &format!("/v1/admin/members/{}", account(&a)),
        &json!({"role": "member"}),
        Some(&c_token),
    );
    assert_eq!(status, 403, "{body}");

    // A duplicate membership and a missing account are distinct errors.
    let (status, body) = post(
        server.address,
        "/v1/admin/members",
        &json!({
            "role": "member",
            "kind": "human",
            "issuer": issuer.issuer(),
            "subject": "subject-c",
        }),
        Some(&a_token),
    );
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("member_exists"));
    let (status, body) = post(
        server.address,
        "/v1/admin/members",
        &json!({
            "role": "member",
            "kind": "human",
            "account_id": "00000000-0000-4000-8000-00000000dead",
        }),
        Some(&a_token),
    );
    assert_eq!(status, 404, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("account_not_found"));

    // An account with two memberships must select one; each selection pins it.
    let (status, _) = post(
        server.address,
        "/v1/admin/members",
        &json!({
            "role": "member",
            "kind": "human",
            "issuer": issuer.issuer(),
            "subject": "subject-multi",
        }),
        Some(&a_token),
    );
    assert_eq!(status, 201);
    let (status, _) = post(
        server.address,
        "/v1/admin/members",
        &json!({
            "role": "member",
            "kind": "human",
            "issuer": issuer.issuer(),
            "subject": "subject-multi",
        }),
        Some(&b_token),
    );
    assert_eq!(status, 201);

    let (status, body) = exchange(
        &server,
        &issuer,
        "subject-multi",
        "nonce-multi-1",
        None,
        "host-m",
    );
    assert_eq!(status, 400, "{body}");
    assert_eq!(
        body["error"]["code"].as_str(),
        Some("organisation_required")
    );
    let organisations = body["organisations"].as_array().expect("organisations");
    assert_eq!(organisations.len(), 2);
    let ids: Vec<&str> = organisations
        .iter()
        .filter_map(|organisation| organisation["org_id"].as_str())
        .collect();
    assert!(ids.contains(&ORG_A));
    assert!(ids.contains(&ORG_B));

    let multi_a = exchange_ok(
        &server,
        &issuer,
        "subject-multi",
        "nonce-multi-2",
        Some(ORG_A),
        "host-m",
    );
    assert_eq!(multi_a["organisation"]["org_id"].as_str(), Some(ORG_A));
    let multi_b = exchange_ok(
        &server,
        &issuer,
        "subject-multi",
        "nonce-multi-3",
        Some(ORG_B),
        "host-m",
    );
    assert_eq!(multi_b["organisation"]["org_id"].as_str(), Some(ORG_B));

    // A membership can also be added by account ID.
    let (status, other) = post(
        server.address,
        "/v1/admin/members",
        &json!({
            "role": "member",
            "kind": "workload",
            "issuer": issuer.issuer(),
            "subject": "subject-d",
        }),
        Some(&b_token),
    );
    assert_eq!(status, 201, "{other}");
    let d_account = other["account_id"].as_str().expect("account").to_owned();
    let (status, added) = post(
        server.address,
        "/v1/admin/members",
        &json!({
            "role": "member",
            "kind": "workload",
            "account_id": d_account,
        }),
        Some(&a_token),
    );
    assert_eq!(status, 201, "{added}");
    let d = exchange_ok(
        &server,
        &issuer,
        "subject-d",
        "nonce-d",
        Some(ORG_A),
        "host-d",
    );
    assert_eq!(d["organisation"]["org_id"].as_str(), Some(ORG_A));

    let _ = server.stop_gracefully();
}

#[test]
fn a_revoked_device_fails_the_next_request_and_refresh_while_others_work() {
    let issuer = TestIssuer::start();
    let server = start(&issuer);
    let d1 = exchange_ok(&server, &issuer, "subject-a", "nonce-d1", None, "host-1");
    let d2 = exchange_ok(&server, &issuer, "subject-a", "nonce-d2", None, "host-2");
    let b = exchange_ok(&server, &issuer, "subject-b", "nonce-b", None, "host-b");
    assert_ne!(device(&d1), device(&d2), "each enrolment is a device");
    let d1_token = access(&d1);
    let d2_token = access(&d2);
    let d2_refresh = refresh(&d2);

    let (status, body) = post(
        server.address,
        &format!("/v1/admin/devices/{}/revoke", device(&d2)),
        &json!({}),
        Some(&d1_token),
    );
    assert_eq!(status, 204, "{body}");

    let (status, body) = get(server.address, "/v1/session", Some(&d2_token));
    assert_eq!(status, 401, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("device_revoked"));

    let (status, body) = post(
        server.address,
        "/v1/auth/refresh",
        &json!({"refresh_secret": d2_refresh}),
        None,
    );
    assert_eq!(status, 401, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("device_revoked"));

    let (status, body) = get(server.address, "/v1/session", Some(&d1_token));
    assert_eq!(status, 200, "the other device keeps working: {body}");
    let (status, body) = get(server.address, "/v1/session", Some(&access(&b)));
    assert_eq!(status, 200, "the other organisation keeps working: {body}");

    // Revocation is idempotent, but an unknown device is the uniform 404.
    let (status, _) = post(
        server.address,
        &format!("/v1/admin/devices/{}/revoke", device(&d2)),
        &json!({}),
        Some(&d1_token),
    );
    assert_eq!(status, 204);
    let (status, body) = post(
        server.address,
        &format!(
            "/v1/admin/devices/{}/revoke",
            "00000000-0000-4000-8000-00000000beef"
        ),
        &json!({}),
        Some(&d1_token),
    );
    assert_eq!(status, 404, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("not_found"));

    let _ = server.stop_gracefully();
}

#[test]
fn cross_tenant_reads_and_writes_are_uniform_404() {
    let issuer = TestIssuer::start();
    let server = start(&issuer);
    let a = exchange_ok(&server, &issuer, "subject-a", "nonce-a", None, "host-a");
    let b = exchange_ok(&server, &issuer, "subject-b", "nonce-b", None, "host-b");
    let a_token = access(&a);
    let b_token = access(&b);
    let a_account = account(&a);
    let a_device = device(&a);

    let (status, cross) = patch(
        server.address,
        &format!("/v1/admin/members/{a_account}"),
        &json!({"role": "member"}),
        Some(&b_token),
    );
    assert_eq!(status, 404, "{cross}");
    assert_eq!(cross["error"]["code"].as_str(), Some("not_found"));
    let (status, random) = patch(
        server.address,
        &format!(
            "/v1/admin/members/{}",
            "00000000-0000-4000-8000-00000000cafe"
        ),
        &json!({"role": "member"}),
        Some(&b_token),
    );
    assert_eq!(status, 404);
    assert_eq!(
        serde_json::to_string(&cross).expect("cross"),
        serde_json::to_string(&random).expect("random"),
        "the cross-tenant body is byte-identical to a missing ID"
    );

    let (status, cross) = delete(
        server.address,
        &format!("/v1/admin/members/{a_account}"),
        Some(&b_token),
    );
    assert_eq!(status, 404, "{cross}");
    let (status, random) = delete(
        server.address,
        &format!(
            "/v1/admin/members/{}",
            "00000000-0000-4000-8000-00000000cafe"
        ),
        Some(&b_token),
    );
    assert_eq!(status, 404);
    assert_eq!(
        serde_json::to_string(&cross).expect("cross"),
        serde_json::to_string(&random).expect("random")
    );

    let (status, cross) = post(
        server.address,
        &format!("/v1/admin/devices/{a_device}/revoke"),
        &json!({}),
        Some(&b_token),
    );
    assert_eq!(status, 404, "{cross}");
    assert_eq!(cross["error"]["code"].as_str(), Some("not_found"));

    // A's rows are unchanged and its device still works.
    let a_members = members(&server, &a_token);
    let a_member = find_member(&a_members, &a_account);
    assert_eq!(a_member["state"].as_str(), Some("active"));
    assert_eq!(a_member["role"].as_str(), Some("admin"));
    let (status, _) = get(server.address, "/v1/session", Some(&a_token));
    assert_eq!(status, 200);

    // B never sees A's organisation.
    let (_, org) = get(server.address, "/v1/org", Some(&b_token));
    assert_eq!(org["org_id"].as_str(), Some(ORG_B));
    let b_members = members(&server, &b_token);
    assert!(
        b_members
            .iter()
            .all(|member| member["account_id"].as_str() != Some(a_account.as_str()))
    );

    // Identity fields in a body are rejected before any lookup.
    let (status, body) = post(
        server.address,
        "/v1/admin/members",
        &json!({
            "role": "member",
            "kind": "human",
            "account_id": a_account,
            "org_id": ORG_B,
        }),
        Some(&a_token),
    );
    assert_eq!(status, 400, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("invalid_payload"));
    let (status, body) = patch(
        server.address,
        &format!("/v1/admin/members/{a_account}"),
        &json!({"role": "member", "org_id": ORG_B}),
        Some(&a_token),
    );
    assert_eq!(status, 400, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("invalid_payload"));

    let _ = server.stop_gracefully();
}

#[test]
fn the_last_active_human_administrator_is_protected() {
    let issuer = TestIssuer::start();
    let server = start(&issuer);
    let a = exchange_ok(&server, &issuer, "subject-a", "nonce-a", None, "host-a");
    let a_token = access(&a);
    let a_account = account(&a);
    let a_path = format!("/v1/admin/members/{a_account}");

    for (body, expected) in [
        (json!({"role": "member"}), "last_admin"),
        (json!({"state": "disabled"}), "last_admin"),
    ] {
        let (status, response) = patch(server.address, &a_path, &body, Some(&a_token));
        assert_eq!(status, 409, "{response}");
        assert_eq!(response["error"]["code"].as_str(), Some(expected));
    }
    let (status, body) = delete(server.address, &a_path, Some(&a_token));
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("last_admin"));

    // A workload administrator never satisfies the guard.
    let (status, _) = post(
        server.address,
        "/v1/admin/members",
        &json!({
            "role": "admin",
            "kind": "workload",
            "issuer": issuer.issuer(),
            "subject": "subject-w",
        }),
        Some(&a_token),
    );
    assert_eq!(status, 201);
    let (status, body) = patch(
        server.address,
        &a_path,
        &json!({"role": "member"}),
        Some(&a_token),
    );
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("last_admin"));

    // A second human administrator allows the change.
    let (status, _) = post(
        server.address,
        "/v1/admin/members",
        &json!({
            "role": "admin",
            "kind": "human",
            "issuer": issuer.issuer(),
            "subject": "subject-e",
        }),
        Some(&a_token),
    );
    assert_eq!(status, 201);
    let e = exchange_ok(&server, &issuer, "subject-e", "nonce-e", None, "host-e");
    let e_token = access(&e);
    let (status, body) = patch(
        server.address,
        &a_path,
        &json!({"role": "member"}),
        Some(&a_token),
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["role"].as_str(), Some("member"));

    let listed = members(&server, &e_token);
    let demoted = find_member(&listed, &a_account);
    assert_eq!(demoted["role"].as_str(), Some("member"));
    assert_eq!(demoted["state"].as_str(), Some("active"));

    // A demotion takes effect on the next request, not when the access token
    // expires: the former administrator is now an in-organisation non-admin.
    let (status, body) = get(server.address, "/v1/admin/members", Some(&a_token));
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["error"]["code"].as_str(), Some("forbidden"));
    assert_eq!(
        listed
            .iter()
            .filter(|member| {
                member["role"].as_str() == Some("admin")
                    && member["kind"].as_str() == Some("human")
                    && member["state"].as_str() == Some("active")
            })
            .count(),
        1
    );

    let _ = server.stop_gracefully();
}

#[test]
fn two_concurrent_demotions_leave_exactly_one_human_administrator() {
    let issuer = TestIssuer::start();
    let server = start(&issuer);
    let b = exchange_ok(&server, &issuer, "subject-b", "nonce-b", None, "host-b");
    let b_token = access(&b);
    let b_account = account(&b);

    let (status, added) = post(
        server.address,
        "/v1/admin/members",
        &json!({
            "role": "admin",
            "kind": "human",
            "issuer": issuer.issuer(),
            "subject": "subject-f",
        }),
        Some(&b_token),
    );
    assert_eq!(status, 201, "{added}");
    let f_account = added["account_id"].as_str().expect("account").to_owned();
    let f = exchange_ok(&server, &issuer, "subject-f", "nonce-f", None, "host-f");
    let f_token = access(&f);

    let address = server.address;
    let b_path = format!("/v1/admin/members/{b_account}");
    let f_path = format!("/v1/admin/members/{f_account}");
    let first = std::thread::spawn(move || {
        patch(address, &f_path, &json!({"role": "member"}), Some(&b_token))
    });
    let second = std::thread::spawn(move || {
        patch(address, &b_path, &json!({"role": "member"}), Some(&f_token))
    });
    let first = first.join().expect("thread");
    let second = second.join().expect("thread");
    // The loser is refused as the last admin, or as a plain member when the
    // winner's commit lands before the loser is authorised.
    let (winner, loser) = if first.0 == 200 {
        (&first, &second)
    } else {
        (&second, &first)
    };
    assert_eq!(winner.0, 200, "one demotion wins: {first:?} {second:?}");
    assert!(
        matches!(
            (loser.0, loser.1["error"]["code"].as_str()),
            (409, Some("last_admin")) | (403, Some("forbidden"))
        ),
        "exactly one demotion wins: {first:?} {second:?}"
    );

    let database = server.database();
    assert_eq!(active_human_admins(&database, ORG_B), 1);
    assert_eq!(audit_count(&database, ORG_B, "role_change"), 1);

    let _ = server.stop_gracefully();
}

#[test]
fn bootstrap_is_a_no_op_on_restart_and_restores_a_disabled_pinned_admin() {
    let issuer = TestIssuer::start();
    let server = start(&issuer);
    let a = exchange_ok(&server, &issuer, "subject-a", "nonce-a", None, "host-a");
    let a_token = access(&a);
    let a_account = account(&a);

    let database = server.database();
    assert_eq!(audit_count(&database, ORG_A, "bootstrap_admin"), 1);

    // A restart never adds a second bootstrap row.
    let server = server.restart();
    assert_eq!(audit_count(&server.database(), ORG_A, "bootstrap_admin"), 1);
    let (status, _) = get(server.address, "/v1/session", Some(&a_token));
    assert_eq!(status, 200, "credentials survive the restart");

    // With every human admin disabled, the pinned administrator is restored.
    let (status, stderr, directory) = server.stop_keep_directory();
    #[cfg(unix)]
    {
        let status = status.expect("server exited");
        assert_eq!(status.code(), Some(0), "clean exit: {stderr}");
    }
    #[cfg(not(unix))]
    {
        let _ = (status, stderr);
    }
    {
        let connection = rusqlite::Connection::open(directory.path().join("server.sqlite3"))
            .expect("open database");
        connection
            .execute(
                "UPDATE org_memberships SET state = 'disabled'
                 WHERE org_id = ?1 AND account_id = ?2",
                params![ORG_A, a_account],
            )
            .expect("disable the admin");
    }
    let config = directory.path().join("server.toml");
    let server = TestServer::start(&config, directory);
    wait_until_ready(server.address);
    assert_eq!(audit_count(&server.database(), ORG_A, "bootstrap_admin"), 2);
    assert_eq!(active_human_admins(&server.database(), ORG_A), 1);
    let (status, session) = get(server.address, "/v1/session", Some(&a_token));
    assert_eq!(status, 200, "{session}");
    assert_eq!(session["org"]["role"].as_str(), Some("admin"));

    // The next restart is a no-op again.
    let server = server.restart();
    assert_eq!(audit_count(&server.database(), ORG_A, "bootstrap_admin"), 2);
    let _ = server.stop_gracefully();
}

#[test]
fn tokens_and_secrets_never_appear_in_logs_or_the_server_database() {
    let issuer = TestIssuer::start();
    let server = start(&issuer);
    let a = exchange_ok(&server, &issuer, "subject-a", "nonce-a", None, "host-a");
    let a_token = access(&a);
    let a_refresh = refresh(&a);
    let a_device = device(&a);
    let _ = post(
        server.address,
        &format!("/v1/admin/devices/{a_device}/revoke"),
        &json!({}),
        Some(&a_token),
    );

    let (status, stderr, directory) = server.stop_keep_directory();
    #[cfg(unix)]
    {
        let status = status.expect("server exited");
        assert_eq!(status.code(), Some(0), "clean exit: {stderr}");
    }
    #[cfg(not(unix))]
    {
        let _ = status;
    }

    let database = directory.path().join("server.sqlite3");
    let database_bytes = std::fs::read(&database).expect("read database");
    let database_text = String::from_utf8_lossy(&database_bytes);
    let wal_path = std::path::PathBuf::from(format!("{}-wal", database.display()));
    let wal_text = std::fs::read(&wal_path)
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default();
    for secret in [&a_token, &a_refresh] {
        assert!(
            !database_text.contains(secret.as_str()),
            "the database stores only hashes"
        );
        assert!(
            !wal_text.contains(secret.as_str()),
            "the WAL stores only hashes"
        );
        assert!(
            !stderr.contains(secret.as_str()),
            "logs never carry credentials"
        );
    }

    let connection = rusqlite::Connection::open(&database).expect("open database");
    let audit_text: String = connection
        .query_row(
            "SELECT group_concat(action || '|' || coalesce(target_account_id, '') || '|' || coalesce(target_device_id, '')) FROM org_audit",
            [],
            |row| row.get(0),
        )
        .expect("audit rows");
    assert!(!audit_text.contains(&a_token));
    assert!(!audit_text.contains(&a_refresh));
}
