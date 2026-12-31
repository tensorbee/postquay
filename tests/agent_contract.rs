//! F-049 versioned agent command contract. Each fixture runs against one real
//! disposable daemon and asserts the documented exit, envelope shape and data
//! keys.

#![cfg(unix)]

mod support;

use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use support::agent::{self, ServiceGuard};
use uuid::Uuid;

#[derive(Deserialize)]
struct Fixture {
    name: String,
    argv: Vec<String>,
    #[serde(default)]
    stdin: Option<String>,
    #[serde(default = "default_session")]
    session: String,
    expect: Expect,
}

#[derive(Deserialize)]
struct Expect {
    exit: i32,
    ok: bool,
    #[serde(default)]
    error_code: Option<String>,
    #[serde(default)]
    data_keys: Vec<String>,
    #[serde(default)]
    context_keys: Vec<String>,
    #[serde(default)]
    data_at_least: HashMap<String, i64>,
}

fn default_session() -> String {
    "infra".to_owned()
}

struct Harness {
    home: PathBuf,
    guard: Option<ServiceGuard>,
    infra_binding: String,
    owner_binding: String,
    infra_ws: PathBuf,
    owner_ws: PathBuf,
    placeholders: HashMap<String, String>,
}

impl Harness {
    fn new() -> Self {
        let home = agent::home();
        let guard = agent::start(&home);
        agent::wait_ready(&home);
        let created = agent::run(
            &home,
            &["channel", "create", "cleanroom", "--agent", "infra"],
        );
        assert!(
            created.status.success(),
            "channel create: {}",
            String::from_utf8_lossy(&created.stdout)
        );
        let infra_ws = home.join("infra-ws");
        let owner_ws = home.join("owner-ws");
        fs::create_dir_all(&infra_ws).expect("infra workspace");
        fs::create_dir_all(&owner_ws).expect("owner workspace");
        let infra_binding = agent::bind(&home, &infra_ws, "cleanroom", "infra");
        let owner_binding = agent::bind(&home, &owner_ws, "cleanroom", "owner");
        let started = agent::run(&home, &["channel", "start", "cleanroom"]);
        assert!(
            started.status.success(),
            "channel start: {}",
            String::from_utf8_lossy(&started.stdout)
        );

        let mut harness = Self {
            home,
            guard: Some(guard),
            infra_binding,
            owner_binding,
            infra_ws,
            owner_ws,
            placeholders: HashMap::new(),
        };
        harness.seed_threads();
        harness
    }

    /// Seed one resolved thread, one open thread and one answered-but-unresolved
    /// thread so every read fixture has a stable, content-free target.
    fn seed_threads(&mut self) {
        let (thread_id, question_id) = self.send_question("Synthetic resolved question");
        let answer = self.reply(&thread_id, "answer", "Resolved answer");
        let resolved = self.resolve(&answer, "Synthetic resolution");
        assert!(resolved.status.success(), "seed resolve failed");
        self.placeholders.insert("thread_id".into(), thread_id);
        self.placeholders.insert("question_id".into(), question_id);

        let (open_thread, _) = self.send_question("Synthetic open question");
        self.placeholders
            .insert("open_thread_id".into(), open_thread);

        let (answerable_thread, _) = self.send_question("Synthetic answerable question");
        let answerable_answer = self.reply(&answerable_thread, "answer", "Answerable answer");
        self.placeholders
            .insert("answerable_thread_id".into(), answerable_thread);
        self.placeholders
            .insert("answerable_answer_id".into(), answerable_answer);
    }

    fn send_question(&self, subject: &str) -> (String, String) {
        let payload = json!({
            "operation_id": Uuid::new_v4().to_string(),
            "to": "owner",
            "kind": "question",
            "subject": subject,
            "body": "Synthetic contract body.",
        });
        let output = agent::session_run_stdin(
            &self.home,
            &self.infra_ws,
            &self.infra_binding,
            &["agent", "send", "--stdin", "--json"],
            payload.to_string().as_bytes(),
        );
        let value = agent::envelope(&output);
        assert!(output.status.success(), "seed send failed: {value}");
        (
            value["data"]["thread_id"]
                .as_str()
                .expect("thread")
                .to_owned(),
            value["data"]["message_id"]
                .as_str()
                .expect("message")
                .to_owned(),
        )
    }

    fn reply(&self, parent_id: &str, kind: &str, body: &str) -> String {
        let payload = json!({
            "operation_id": Uuid::new_v4().to_string(),
            "parent_id": parent_id,
            "kind": kind,
            "body": body,
        });
        let output = agent::session_run_stdin(
            &self.home,
            &self.owner_ws,
            &self.owner_binding,
            &["agent", "reply", "--stdin", "--json"],
            payload.to_string().as_bytes(),
        );
        let value = agent::envelope(&output);
        assert!(output.status.success(), "seed reply failed: {value}");
        value["data"]["message_id"]
            .as_str()
            .expect("reply message")
            .to_owned()
    }

    fn resolve(&self, parent_id: &str, body: &str) -> std::process::Output {
        let payload = json!({
            "operation_id": Uuid::new_v4().to_string(),
            "parent_id": parent_id,
            "body": body,
        });
        agent::session_run_stdin(
            &self.home,
            &self.infra_ws,
            &self.infra_binding,
            &["agent", "resolve", "--stdin", "--json"],
            payload.to_string().as_bytes(),
        )
    }

    fn run_fixture(&mut self, fixture: &Fixture) -> Value {
        self.placeholders
            .insert("operation_id".into(), Uuid::new_v4().to_string());
        self.placeholders
            .insert("random_uuid".into(), Uuid::new_v4().to_string());
        self.placeholders
            .insert("oversized_body".into(), "x".repeat(65_537));
        let mut argv = vec!["agent".to_owned()];
        argv.extend(
            fixture
                .argv
                .iter()
                .map(|argument| substitute(argument, &self.placeholders)),
        );
        let argv_refs = argv.iter().map(String::as_str).collect::<Vec<_>>();
        let stdin = fixture
            .stdin
            .as_deref()
            .map(|text| substitute(text, &self.placeholders));
        let output = if fixture.session == "none" {
            match &stdin {
                Some(stdin) => {
                    agent::run_stdin(&self.home, &self.infra_ws, &argv_refs, stdin.as_bytes())
                }
                None => agent::run_in(&self.home, &self.infra_ws, &argv_refs),
            }
        } else {
            let (binding, workspace) = match fixture.session.as_str() {
                "owner" => (&self.owner_binding, &self.owner_ws),
                _ => (&self.infra_binding, &self.infra_ws),
            };
            match &stdin {
                Some(stdin) => agent::session_run_stdin(
                    &self.home,
                    workspace,
                    binding,
                    &argv_refs,
                    stdin.as_bytes(),
                ),
                None => agent::session_run_in(&self.home, workspace, binding, &argv_refs),
            }
        };
        let value = agent::envelope(&output);
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            !stdout.contains("SANDBOX") && !stdout.contains("guest@demo-"),
            "{} leaked a demo marker: {stdout}",
            fixture.name
        );
        let exit = output.status.code().unwrap_or(-1);
        assert_eq!(
            exit,
            fixture.expect.exit,
            "{} exit: {value} stderr={}",
            fixture.name,
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            value["ok"].as_bool(),
            Some(fixture.expect.ok),
            "{} ok: {value}",
            fixture.name
        );
        if let Some(code) = &fixture.expect.error_code {
            assert_eq!(
                value["error"]["code"].as_str(),
                Some(code.as_str()),
                "{} error: {value}",
                fixture.name
            );
        }
        assert_keys(&value, "data", &fixture.expect.data_keys, &fixture.name);
        for (key, minimum) in &fixture.expect.data_at_least {
            let actual = value["data"]
                .get(key)
                .and_then(Value::as_i64)
                .unwrap_or_else(|| {
                    panic!("{}: `data.{key}` is not numeric in {value}", fixture.name)
                });
            assert!(
                actual >= *minimum,
                "{}: `data.{key}` is {actual}, below {minimum}",
                fixture.name
            );
        }
        assert_keys(
            &value,
            "context",
            &fixture.expect.context_keys,
            &fixture.name,
        );
        if let Some(operation_id) = value["data"]["operation_id"].as_str() {
            self.placeholders
                .insert("last_operation_id".into(), operation_id.to_owned());
        }
        if let Some(message_id) = value["data"]["message_id"].as_str() {
            self.placeholders
                .insert("last_message_id".into(), message_id.to_owned());
        }
        value
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        drop(self.guard.take());
        agent::cleanup(&self.home);
    }
}

fn substitute(text: &str, placeholders: &HashMap<String, String>) -> String {
    let mut substituted = text.to_owned();
    for (key, value) in placeholders {
        substituted = substituted.replace(&format!("{{{{{key}}}}}"), value);
    }
    substituted
}

fn assert_keys(value: &Value, path: &str, expected: &[String], name: &str) {
    if expected.is_empty() {
        return;
    }
    let object = value
        .get(path)
        .and_then(Value::as_object)
        .unwrap_or_else(|| panic!("{name}: missing `{path}` in {value}"));
    for key in expected {
        assert!(
            object.contains_key(key),
            "{name}: `{path}` missing `{key}` in {value}"
        );
    }
}

fn fixtures() -> Vec<Fixture> {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/agent_contract");
    let mut paths = fs::read_dir(&directory)
        .expect("fixture directory")
        .map(|entry| entry.expect("fixture entry").path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "json")
        })
        .collect::<Vec<_>>();
    paths.sort();
    paths
        .into_iter()
        .map(|path| {
            let text = fs::read_to_string(&path).expect("read fixture");
            serde_json::from_str(&text)
                .unwrap_or_else(|error| panic!("invalid fixture {}: {error}", path.display()))
        })
        .collect()
}

#[test]
fn every_contract_fixture_matches_the_shipped_surface() {
    let mut harness = Harness::new();
    let cases = fixtures();
    assert!(!cases.is_empty(), "the fixture directory is empty");
    for fixture in cases {
        harness.run_fixture(&fixture);
    }
}

#[test]
fn context_publishes_the_documented_capability_block() {
    let harness = Harness::new();
    let output = agent::session_run_in(
        &harness.home,
        &harness.infra_ws,
        &harness.infra_binding,
        &["agent", "context", "--json"],
    );
    let value = agent::envelope(&output);
    assert!(output.status.success(), "context: {value}");
    let context = &value["context"];
    assert_eq!(context["protocol"]["major"].as_u64(), Some(1));
    assert_eq!(context["protocol"]["minor"].as_u64(), Some(1));
    assert_eq!(
        context["commands"],
        json!([
            "context",
            "inbox",
            "thread",
            "send",
            "reply",
            "resolve",
            "receipt",
            "wait",
            "attachment",
            "review",
            "memory",
        ])
    );
    assert_eq!(context["features"]["attachments"].as_bool(), Some(true));
    assert_eq!(context["features"]["claims"].as_bool(), Some(false));
    assert_eq!(context["features"]["coordination"].as_bool(), Some(false));
    assert_eq!(context["features"]["handovers"].as_bool(), Some(false));
    assert_eq!(context["limits"]["stdin_bytes"].as_u64(), Some(131_072));
    assert_eq!(
        context["limits"]["memory_record_bytes"].as_u64(),
        Some(8192)
    );
    assert_eq!(context["limits"]["memory_page_size"].as_u64(), Some(16));
    assert_eq!(context["limits"]["body_bytes"].as_u64(), Some(65_536));
    assert_eq!(context["limits"]["subject_bytes"].as_u64(), Some(512));
    assert_eq!(context["limits"]["inbox_max"].as_u64(), Some(100));
    assert_eq!(context["limits"]["thread_max"].as_u64(), Some(200));
    assert_eq!(context["limits"]["attachments_max"].as_u64(), Some(16));
    assert_eq!(
        context["limits"]["attachment_bytes"].as_u64(),
        Some(268_435_456)
    );
    assert_eq!(
        context["limits"]["message_bytes"].as_u64(),
        Some(536_870_912)
    );
    assert_eq!(context["limits"]["wait_max_seconds"].as_u64(), Some(300));
}

#[test]
fn inbox_open_excludes_only_resolved_threads_and_pages_by_cursor() {
    let harness = Harness::new();
    let inbox = |args: &[&str]| {
        agent::session_run_in(
            &harness.home,
            &harness.owner_ws,
            &harness.owner_binding,
            args,
        )
    };

    let open = inbox(&["agent", "inbox", "--open", "--limit", "100", "--json"]);
    let value = agent::envelope(&open);
    assert!(open.status.success(), "open inbox: {value}");
    let messages = value["data"]["messages"].as_array().expect("messages");
    assert!(messages.len() >= 2, "the two open questions stay visible");
    for message in messages {
        assert_ne!(
            message["thread_state"].as_str(),
            Some("resolved"),
            "a resolved thread is excluded: {message}"
        );
    }
    let head = value["data"]["head_seq"].as_i64().expect("head_seq");
    assert!(head > 0);

    let first = inbox(&["agent", "inbox", "--limit", "1", "--json"]);
    let first_value = agent::envelope(&first);
    assert!(first.status.success(), "first page: {first_value}");
    assert_eq!(first_value["data"]["count"].as_u64(), Some(1));
    let cursor = first_value["data"]["next_cursor"]
        .as_str()
        .expect("next cursor")
        .to_owned();
    let second = inbox(&[
        "agent", "inbox", "--limit", "1", "--cursor", &cursor, "--json",
    ]);
    let second_value = agent::envelope(&second);
    assert!(second.status.success(), "second page: {second_value}");
    assert_ne!(
        first_value["data"]["messages"][0]["message_id"],
        second_value["data"]["messages"][0]["message_id"],
        "the cursor continues after the first page"
    );

    // The cursor is bound to this session's channel and agent.
    let foreign = agent::session_run_in(
        &harness.home,
        &harness.infra_ws,
        &harness.infra_binding,
        &["agent", "inbox", "--cursor", &cursor, "--json"],
    );
    assert_eq!(foreign.status.code(), Some(2));
    assert_eq!(
        agent::envelope(&foreign)["error"]["code"].as_str(),
        Some("invalid_request")
    );
}

#[test]
fn inbox_without_a_limit_returns_up_to_the_pre_f049_bound() {
    let harness = Harness::new();
    // The harness seeds three questions addressed to the owner; add 22 more so
    // the no-limit page is larger than the old 20-row default.
    for index in 0..22 {
        harness.send_question(&format!("Synthetic default bound {index}"));
    }
    let inbox = agent::session_run_in(
        &harness.home,
        &harness.owner_ws,
        &harness.owner_binding,
        &["agent", "inbox", "--json"],
    );
    let value = agent::envelope(&inbox);
    assert!(inbox.status.success(), "inbox failed: {value}");
    let count = value["data"]["count"].as_u64().expect("count");
    assert!(
        count > 20,
        "a request without `limit` is not the old 20-row page: {count}"
    );
    assert!(
        count <= 100,
        "a request without `limit` stays bounded by inbox_max: {count}"
    );
    assert!(
        value["data"]["next_cursor"].is_null(),
        "25 addressed items fit one default page"
    );
    assert!(value["data"]["head_seq"].as_i64().unwrap_or(0) > 0);

    let explicit = agent::session_run_in(
        &harness.home,
        &harness.owner_ws,
        &harness.owner_binding,
        &["agent", "inbox", "--limit", "20", "--json"],
    );
    let explicit_value = agent::envelope(&explicit);
    assert!(
        explicit.status.success(),
        "limited inbox failed: {explicit_value}"
    );
    assert_eq!(explicit_value["data"]["count"].as_u64(), Some(20));
    assert!(
        explicit_value["data"]["next_cursor"].is_string(),
        "an explicit 20-row page still carries a cursor"
    );
}

#[test]
fn an_unsafe_unknown_stdin_field_is_not_echoed() {
    let harness = Harness::new();
    let hostile = "secret-".to_owned() + &"x".repeat(200);
    let mut payload = serde_json::Map::new();
    payload.insert("to".into(), json!("owner"));
    payload.insert("body".into(), json!("hello"));
    payload.insert(hostile.clone(), json!("y"));
    let payload = Value::Object(payload);
    let output = agent::session_run_stdin(
        &harness.home,
        &harness.infra_ws,
        &harness.infra_binding,
        &["agent", "send", "--stdin", "--json"],
        payload.to_string().as_bytes(),
    );
    assert_eq!(output.status.code(), Some(2));
    let value = agent::envelope(&output);
    assert_eq!(value["error"]["code"].as_str(), Some("invalid_request"));
    let description = value["error"]["description"].as_str().unwrap_or_default();
    assert!(!description.contains(&hostile), "{description}");
    assert_eq!(description, "The payload contains an unsupported field.");

    // A safe identifier is named so a host can fix the body.
    let payload = json!({"to": "owner", "body": "hello", "fence": "1"});
    let output = agent::session_run_stdin(
        &harness.home,
        &harness.infra_ws,
        &harness.infra_binding,
        &["agent", "send", "--stdin", "--json"],
        payload.to_string().as_bytes(),
    );
    let value = agent::envelope(&output);
    assert_eq!(value["error"]["code"].as_str(), Some("invalid_request"));
    assert!(
        value["error"]["description"]
            .as_str()
            .unwrap_or_default()
            .contains("fence"),
        "{value}"
    );
}
