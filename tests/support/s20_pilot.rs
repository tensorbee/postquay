//! The synthetic fleet exit, using production CLI, local MCP and Web routes.

use super::{
    Computer, ORG, TestServer, configure_fixture_bridge, error_code, fixture_git, fs, github_stub,
    inside_disposable_keyring, invite_link, private_tempdir, start_server, support, text,
    unlock_keyring, wait_for_fixture,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;
use uuid::Uuid;

const PROJECT: &str = "fixture-pilot";
const PASSWORD: &str = "synthetic violet pilot approval phrase";
const REFUSED: &str = "AKIATTTTTTTTTTTTTTTT";
const BIN: &str = env!("CARGO_BIN_EXE_postquay");

#[track_caller]
fn command(home: &Computer, args: &[&str]) -> Value {
    let mut json_args = args.to_vec();
    json_args.push("--json");
    serde_json::from_str::<Value>(&text(&home.run(&json_args))).unwrap()["data"].clone()
}

fn git(path: &Path, args: &[&str]) {
    let result = fixture_git::fixture(path).args(args).output().unwrap();
    assert!(result.status.success(), "{args:?}: {result:?}");
}

fn origin(directory: &Path, name: &str) {
    let path = directory.join(name);
    fs::create_dir(&path).unwrap();
    git(&path, &["init", "--quiet", "--initial-branch=main"]);
    fs::create_dir(path.join("src")).unwrap();
    fs::write(
        path.join("src/shared.rs"),
        b"// synthetic initial revision\n",
    )
    .unwrap();
    git(&path, &["add", "--", "src/shared.rs"]);
    git(
        &path,
        &[
            "-c",
            "user.name=Fixture Author",
            "-c",
            "user.email=fixture@example.test",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--quiet",
            "-m",
            "Synthetic initial revision",
        ],
    );
}

fn clone_repo(home: &Computer, origins: &Path, repo: &str) {
    let git_dir = home.home.path().join(repo);
    git(
        home.folder.path(),
        &[
            "clone",
            "--quiet",
            "--separate-git-dir",
            git_dir.to_str().unwrap(),
            "--",
            origins.join(repo).to_str().unwrap(),
            home.folder.path().to_str().unwrap(),
        ],
    );
    fs::write(git_dir.join("info/exclude"), "*\n!src/\n!src/shared.rs\n").unwrap();
}

struct Browser {
    origin: String,
    cookie: String,
    csrf: String,
}

impl Browser {
    fn join(server: &TestServer, origin: &str) -> Self {
        let response = support::server::agent()
            .post(&format!("{origin}/web/api/join/password"))
            .set("origin", origin)
            .send_json(json!({
                "code":support::server::invite(server.address,"sam",None),
                "password":PASSWORD,
            }))
            .unwrap();
        assert_eq!(response.status(), 204);
        let cookies = response
            .all("set-cookie")
            .into_iter()
            .map(|value| value.split(';').next().unwrap())
            .collect::<Vec<_>>();
        Self {
            origin: origin.to_owned(),
            cookie: cookies.join("; "),
            csrf: cookies
                .iter()
                .find_map(|value| value.strip_prefix("postquay-csrf="))
                .unwrap()
                .to_owned(),
        }
    }

    fn get(&self, endpoint: &str) -> Value {
        support::server::agent()
            .get(&format!("{}/web/api{endpoint}", self.origin))
            .set("cookie", &self.cookie)
            .call()
            .unwrap()
            .into_json()
            .unwrap()
    }

    fn post(&self, endpoint: &str, input: Value) -> (u16, Value) {
        let response = support::server::agent()
            .post(&format!("{}/web/api{endpoint}", self.origin))
            .set("origin", &self.origin)
            .set("cookie", &self.cookie)
            .set("x-postquay-csrf", &self.csrf)
            .send_json(input);
        match response {
            Ok(response) | Err(ureq::Error::Status(_, response)) => {
                let status = response.status();
                (status, response.into_json().unwrap())
            }
            Err(error) => panic!("pilot Web request failed: {error}"),
        }
    }

    fn write(&self, endpoint: &str, input: Value) -> Value {
        let (status, value) = self.post(endpoint, input);
        assert_eq!(status, 200, "{endpoint}: {value}");
        value
    }
}

struct Waiter(Option<Child>);

impl Waiter {
    fn start(home: &Computer) -> Self {
        let mut child = Command::new(BIN)
            .args([
                "run",
                BIN,
                "agent",
                "wait",
                "--heartbeat",
                "1s",
                "--timeout",
                "23",
                "--json",
            ])
            .current_dir(home.folder.path())
            .env("POSTQUAY_HOME", home.home.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(200));
        assert!(child.try_wait().unwrap().is_none());
        Self(Some(child))
    }

    fn finish(mut self, code: i32) -> Value {
        let output = self.0.take().unwrap().wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(code), "{output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    }
}

impl Drop for Waiter {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn address(role: &str, body: &str) -> Value {
    json!({
        "operation_id":Uuid::new_v4().to_string(),
        "destination":{"kind":"role","name":role},
        "subject":"Synthetic checkpoint",
        "body":body,
    })
}

fn settled_decision(waiter: Waiter, decided: &Value) {
    let wake = waiter.finish(11);
    assert_eq!(wake["data"]["reason"], "approval_decided");
    assert_eq!(&wake["data"]["item"], decided);
    let key = URL_SAFE_NO_PAD
        .decode(decided["public_key"].as_str().unwrap())
        .unwrap();
    let signature = URL_SAFE_NO_PAD
        .decode(decided["signature"].as_str().unwrap())
        .unwrap();
    let signed = decided["signed_payload"].as_str().unwrap();
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, key)
        .verify(signed.as_bytes(), &signature)
        .unwrap();
    let scope: Value = serde_json::from_str(signed).unwrap();
    assert_eq!(scope["scope"], "synthetic production");
    assert_eq!(scope["artifact_digest"], "da".repeat(32));
    assert_eq!(decided["result"], "approved");
}

fn lock_races(operator: &Computer, first: &Computer, second: &Computer) {
    let lock = |home: &Computer| {
        let output = home.run(&["lock", "acquire", "migration:core:V0034", "--json"]);
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let (left, right) = std::thread::scope(|scope| {
        let left = scope.spawn(|| lock(first));
        let right = lock(second);
        (left.join().unwrap(), right)
    });
    let (winner, refused) = if left["ok"] == true {
        (left, right)
    } else {
        (right, left)
    };
    assert_eq!(winner["ok"], true);
    assert_eq!(refused["error"]["code"], "lock_held");
    assert_eq!(
        winner["data"]["holder_role"],
        refused["error"]["details"]["holder_role"]
    );

    let key = "story-keys:F";
    command(
        operator,
        &[
            "sequence",
            "create",
            key,
            "--project",
            PROJECT,
            "--start",
            "101",
            "--prefix",
            "F",
        ],
    );
    let take = |home: &Computer| {
        home.agent(
            &[
                "sequence",
                "take",
                key,
                "--count",
                "2",
                "--operation-id",
                &Uuid::new_v4().to_string(),
            ],
            "",
        )
    };
    let (left, right) = std::thread::scope(|scope| {
        let left = scope.spawn(|| take(first));
        let right = take(second);
        (left.join().unwrap(), right)
    });
    let mut ranges = [left, right].map(|value| {
        (
            value["first"].as_i64().unwrap(),
            value["last"].as_i64().unwrap(),
        )
    });
    ranges.sort_unstable();
    assert_eq!(ranges, [(101, 102), (103, 104)]);
}

fn check_workstation(home: &Computer) {
    text(&home.run(&["service", "stop"]));
    let path = home.home.path().join("service.lock");
    wait_for_fixture(|| {
        !path.exists()
            || fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&path)
                .is_ok_and(|file| file.try_lock().is_ok())
    });
    let database = home.home.path().join("journal.sqlite");
    assert!(database.is_file());
    let stored = support::leak::stored(&database);
    for secret in [REFUSED, PASSWORD, github_stub::TOKEN] {
        assert!(!stored.contains(secret));
    }
}

#[test]
fn five_repositories_share_a_durable_guarded_fleet() {
    if !inside_disposable_keyring("s20_pilot::five_repositories_share_a_durable_guarded_fleet") {
        return;
    }
    unlock_keyring();
    let repos = private_tempdir();
    for name in [
        "infra-repo",
        "app-repo",
        "proto-repo",
        "docs-repo",
        "checks-repo",
    ] {
        origin(repos.path(), name);
    }
    let stub = github_stub::Stub::start();
    let (server, _) = start_server();
    let config = server
        .directory
        .as_ref()
        .unwrap()
        .path()
        .join("server.toml");
    let origin = server.pin_origin(&config);
    configure_fixture_bridge(&config, &stub, PROJECT, "infra", "review", false);
    let server = server.restart();
    let web = Browser::join(&server, &origin);
    let lead = Computer::new();
    let deputy = Computer::new();
    let build = Computer::new();
    let reviewer = Computer::new();
    let docs = Computer::new();
    let validator = Computer::new();
    let spare = Computer::new();
    let members = [
        (&lead, "sam", "infra", "infra-repo", "codex"),
        (&deputy, "lee", "integration", "app-repo", "claude-code"),
        (&build, "maya", "build", "app-repo", "codex"),
        (&reviewer, "robin", "review", "proto-repo", "claude-code"),
        (&docs, "devon", "docs", "docs-repo", "codex"),
        (
            &validator,
            "jules",
            "validator",
            "checks-repo",
            "claude-code",
        ),
    ];
    for (home, account, role, repo, harness) in members {
        clone_repo(home, repos.path(), repo);
        if role == "build" {
            git(
                home.folder.path(),
                &["switch", "--quiet", "-c", "fixture-build"],
            );
        }
        text(&home.run(&["connect", &invite_link(&origin, account), "--yes"]));
        if role == "infra" {
            command(home, &["project", "create", PROJECT, "--agent", role]);
        } else {
            let account: String = server.open_db().query_row(
                "SELECT a.account_id FROM accounts a JOIN org_memberships m ON m.account_id = a.account_id
                 WHERE a.subject = ?1 AND m.org_id = ?2",
                [account, ORG], |row| row.get(0),
            ).unwrap();
            command(&lead, &["project", "grant", PROJECT, &account]);
        }
        text(&home.run(&[
            "here",
            "--project",
            PROJECT,
            "--role",
            role,
            "--harness",
            harness,
            "--yes",
        ]));
    }
    let cockpit = format!("/fleet/{PROJECT}");
    build.agent(&["job", "start", "--label", "Synthetic build"], "");
    build.agent(
        &[
            "job",
            "progress",
            "--label",
            "Synthetic build",
            "--stage",
            "Compile",
            "--percent",
            "60",
        ],
        "",
    );
    let snapshot = web.get(&cockpit);
    let roles = snapshot["roles"].as_array().unwrap();
    assert_eq!(roles.len(), 6);
    for (_, _, role, repo, harness) in members {
        let card = roles.iter().find(|card| card["role"] == role).unwrap();
        assert_eq!(card["repo"], repo);
        assert_eq!(card["harness"], harness);
        if role == "build" {
            assert_eq!(card["job"]["percent"], 60);
            assert_eq!(card["branch"], "fixture-build");
        }
    }
    assert_eq!(
        roles
            .iter()
            .map(|card| card["repo"].as_str().unwrap())
            .collect::<BTreeSet<_>>()
            .len(),
        5
    );
    let mcp = deputy.memory_tool("postquay_brief", json!({}));
    assert_eq!(mcp["role"]["name"], "integration", "{mcp}");

    clone_repo(&spare, repos.path(), "infra-repo");
    text(&spare.run(&["connect", &invite_link(&origin, "sam"), "--yes"]));
    let old = Waiter::start(&lead);
    let moved = command(
        &spare,
        &[
            "role",
            "claim",
            "infra",
            "--project",
            PROJECT,
            "--force-handover",
            "--expected-epoch",
            "1",
            "--harness",
            "claude-code",
        ],
    );
    assert_eq!(moved["lease_epoch"], 2);
    assert_eq!(old.finish(13)["error"]["code"], "lease_revoked");

    lock_races(&lead, &build, &deputy);
    for home in [&deputy, &build] {
        fs::write(
            home.folder.path().join("src/shared.rs"),
            b"// synthetic parallel edit\n",
        )
        .unwrap();
    }
    assert_eq!(
        deputy.agent(&["sync-check", "--from-git"], "")["overlaps"],
        json!([])
    );
    let overlap = build.agent(&["sync-check", "--from-git"], "");
    assert_eq!(
        overlap["overlaps"],
        json!([{"path":"src/shared.rs","roles":["integration"]}])
    );
    fs::write(
        docs.folder.path().join("src/shared.rs"),
        b"// synthetic unrelated repo edit\n",
    )
    .unwrap();
    assert_eq!(
        docs.agent(&["sync-check", "--from-git"], "")["overlaps"],
        json!([])
    );

    command(&spare, &["role", "check"]);
    command(
        &lead,
        &[
            "coordinator",
            "configure",
            "infra",
            "--project",
            PROJECT,
            "--deputies",
            "integration",
            "--heartbeat-seconds",
            "12",
        ],
    );
    command(&spare, &["lock", "acquire", "branch:infra-repo:main"]);
    text(&spare.run(&["service", "stop"]));
    let offline = Waiter::start(&deputy).finish(12);
    assert_eq!(
        offline["data"]["reason"], "coordinator_offline",
        "{offline}"
    );
    let status = web.get(&cockpit);
    assert_eq!(status["coordinator"]["status"], "offline");
    let old_lock = status["locks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["key"] == "branch:infra-repo:main")
        .unwrap();
    assert_eq!(old_lock["status"], "holder_offline");
    let sent = docs.agent(
        &["broker", "submit", "--stdin"],
        &json!({
            "action":"ask","operation_id":Uuid::new_v4().to_string(),"role":"integration",
            "body":"Spokes are carrying the fixture work.",
        })
        .to_string(),
    );
    assert!(sent["request"]["broker_id"].is_string());
    let revision = status["coordinator"]["coordinator_revision"]
        .as_i64()
        .unwrap();
    let promoted = web.write(
        &format!("{cockpit}/promote"),
        json!({
            "role":"integration","expected_revision":revision,
        }),
    );
    assert_eq!(promoted["coordinator_revision"], revision + 1);
    command(
        &lead,
        &[
            "lock",
            "reclaim",
            "branch:infra-repo:main",
            "--project",
            PROJECT,
            "--force",
            "--reason",
            "Synthetic handover validated against the replacement worktree",
        ],
    );
    let audit: (String, i64) = server.open_db().query_row(
        "SELECT holder_role, holder_epoch FROM fleet_lock_reclaims WHERE reason LIKE 'Synthetic handover%'",
        [], |row| Ok((row.get(0)?, row.get(1)?)),
    ).unwrap();
    assert_eq!(audit, ("infra".to_owned(), 2));
    let spoke_delivery = deputy.agent(&["broker", "inbox"], "");
    assert!(
        spoke_delivery["requests"]
            .as_array()
            .unwrap()
            .iter()
            .any(|request| request["broker_id"] == sent["request"]["broker_id"])
    );

    for home in [&build, &validator, &reviewer] {
        assert_eq!(
            command(home, &["role", "check"])["reason"],
            "coordinator_offline"
        );
    }

    let invalid = build.run_in(
        build.folder.path(),
        &["run", BIN, "agent", "send", "--stdin", "--json"],
        &json!({
            "operation_id":Uuid::new_v4().to_string(),"to":"review","kind":"question",
            "body":REFUSED,"subject":"Synthetic guard attempt",
        })
        .to_string(),
    );
    assert_eq!(error_code(&invalid), "content_policy_rejected");
    assert!(!String::from_utf8_lossy(&invalid.stdout).contains(REFUSED));
    assert!(!String::from_utf8_lossy(&invalid.stderr).contains(REFUSED));
    build.agent(&["job", "finish", "--label", "Synthetic build"], "");
    let (_, blocked) = web.post(&format!("{cockpit}/send"), address("review", REFUSED));
    assert_eq!(blocked["error"]["code"], "content_policy_rejected");
    assert!(!blocked.to_string().contains(REFUSED));

    let approval = build.agent(&["approval", "request", "--stdin"], &json!({
        "operation_id":Uuid::new_v4().to_string(),"action_class":"deploy",
        "target":"synthetic infrastructure", "scope":"synthetic production", "digest":"da".repeat(32),
    }).to_string());
    let id = approval["request"]["request_id"].as_str().unwrap();
    assert_eq!(web.get(&cockpit)["approvals"][0]["request_id"], id);
    command(&deputy, &["role", "check"]);
    let approval_wait = Waiter::start(&build);
    let decision = web.write(
        &format!("/action-approvals/{id}"),
        json!({
            "decision":"approved","proof":{"password":PASSWORD},
        }),
    );
    settled_decision(approval_wait, &decision);

    command(&deputy, &["role", "check"]);
    let direct = Waiter::start(&validator);
    let notice = web.write(
        &format!("{cockpit}/send"),
        address("validator", "Synthetic validation can begin."),
    );
    let delivered = direct.finish(10);
    assert_eq!(
        delivered["data"]["item"]["message_id"],
        notice["message_ids"][0]
    );
    let thread = validator.agent(&["thread", notice["message_ids"][0].as_str().unwrap()], "");
    assert_eq!(
        thread["messages"][0]["body"],
        "Synthetic validation can begin."
    );

    command(&deputy, &["role", "check"]);
    let provider = Waiter::start(&reviewer);
    stub.phase(1);
    let wake = provider.finish(10);
    let item = &wake["data"]["item"];
    let thread = reviewer.agent(&["thread", item["message_id"].as_str().unwrap()], "");
    assert_eq!(thread["messages"][0]["subject"], "GitHub PR opened");
    reviewer.agent(&["ack", &item["seq"].as_i64().unwrap().to_string()], "");
    let requested = command(&reviewer, &["role", "check"]);
    let item = &requested["item"];
    let thread = reviewer.agent(&["thread", item["message_id"].as_str().unwrap()], "");
    assert_eq!(thread["messages"][0]["subject"], "GitHub review requested");
    reviewer.agent(&["ack", &item["seq"].as_i64().unwrap().to_string()], "");
    let check = command(&reviewer, &["role", "check"]);
    let thread = reviewer.agent(
        &["thread", check["item"]["message_id"].as_str().unwrap()],
        "",
    );
    assert_eq!(thread["messages"][0]["subject"], "GitHub CI green");
    assert!(
        stub.requests
            .lock()
            .unwrap()
            .iter()
            .any(|request| request.path.contains("/check-runs"))
    );

    let durable = support::leak::stored(&server.database());
    for (home, ..) in members {
        check_workstation(home);
    }
    check_workstation(&spare);
    let (exit, diagnostics) = server.stop_gracefully();
    assert!(exit.unwrap().success());
    for artifact in [durable, diagnostics] {
        for secret in [REFUSED, PASSWORD, github_stub::TOKEN] {
            assert!(!artifact.contains(secret));
        }
    }
}
