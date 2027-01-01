//! The commands a new person types: `connect`, `here`, `run` and `web`.
//!
//! The test runs the real client and server inside a disposable Secret Service
//! and home, so it is Linux-only; no real keyring, browser or agent is used.

#![cfg(target_os = "linux")]

#[path = "support/git.rs"]
mod fixture_git;
#[path = "support/github_stub.rs"]
mod github_stub;
#[path = "support/s20_pilot.rs"]
mod s20_pilot;
mod support;
#[path = "support/terminal.rs"]
mod terminal;

use serde_json::Value;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use support::server::{
    OrganisationSeed, TestServer, config_text, invite_link, operator, private_tempdir,
    wait_until_ready,
};

const MARKER: &str = "POSTQUAY_ONBOARD_INNER";
const ORG: &str = "00000000-0000-4000-8000-0000000000a1";

/// Run the named test again inside a private keyring. True means we are inside.
fn inside_disposable_keyring(test: &str) -> bool {
    if std::env::var_os(MARKER).is_some() {
        return true;
    }
    let present = |tool: &str| {
        Command::new(tool)
            .arg("--version")
            .output()
            .is_ok_and(|output| output.status.success())
    };
    if !present("dbus-run-session") || !present("gnome-keyring-daemon") {
        crate::support::skip::no_secret_service();
        return false;
    }
    let temp = private_tempdir();
    let folder = |name: &str| {
        let path = temp.path().join(name);
        fs::create_dir(&path).expect("folder");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).expect("chmod");
        path
    };
    let output = Command::new("dbus-run-session")
        .arg("--")
        .arg(std::env::current_exe().expect("test binary"))
        .args([test, "--exact", "--nocapture"])
        .env(MARKER, "1")
        .env("HOME", temp.path())
        .env("XDG_RUNTIME_DIR", folder("run"))
        .env("XDG_DATA_HOME", folder("data"))
        .env("XDG_CONFIG_HOME", folder("config"))
        .env("XDG_CACHE_HOME", folder("cache"))
        .env_remove("POSTQUAY_HOME")
        .output()
        .expect("run dbus-run-session");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success()
            && stdout
                .lines()
                .any(|line| line.starts_with("test result: ok. 1 passed; 0 failed; 0 ignored;")),
        "inner test {test} did not complete: {}\n{stdout}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr),
    );
    for line in String::from_utf8_lossy(&output.stderr).lines() {
        if line.starts_with("offline origin resume pilot ")
            || line.starts_with("team first-exchange rehearsal ")
            || line.starts_with("S22 team rehearsal ")
        {
            eprintln!("{line}");
        }
    }
    false
}

fn unlock_keyring() {
    let mut keyring = Command::new("gnome-keyring-daemon")
        .args(["--unlock", "--components=secrets"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start the keyring");
    keyring
        .stdin
        .take()
        .expect("stdin")
        .write_all(b"synthetic-unlock\n")
        .expect("unlock");
    assert!(keyring.wait().expect("keyring").success());
    std::thread::sleep(std::time::Duration::from_millis(500));
}

fn start_server() -> (TestServer, String) {
    start_server_for(&[OrganisationSeed {
        id: ORG,
        name: "Acme Tools",
        admin: "sam",
    }])
}

fn start_server_for(seeds: &[OrganisationSeed]) -> (TestServer, String) {
    let directory = private_tempdir();
    let config = directory.path().join("server.toml");
    fs::write(&config, config_text(directory.path(), "127.0.0.1:0", seeds)).expect("config");
    let server = TestServer::start(&config, directory);
    wait_until_ready(server.address);
    let origin = format!("http://{}", server.address);
    (server, origin)
}

struct Computer {
    home: tempfile::TempDir,
    folder: tempfile::TempDir,
}

impl Computer {
    fn new() -> Self {
        Self {
            home: private_tempdir(),
            folder: private_tempdir(),
        }
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_in(self.folder.path(), args, "")
    }

    fn run_in(&self, folder: &Path, args: &[&str], input: &str) -> Output {
        let mut child = Command::new(env!("CARGO_BIN_EXE_postquay"))
            .args(args)
            .current_dir(folder)
            .env("POSTQUAY_HOME", self.home.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("run postquay");
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(input.as_bytes())
            .or_else(|error| match error.kind() {
                // The command refused its arguments without reading its input.
                std::io::ErrorKind::BrokenPipe => Ok(()),
                _ => Err(error),
            })
            .expect("write stdin");
        child.wait_with_output().expect("wait")
    }
}

impl Computer {
    /// Run one agent command as the agent set up in this folder.
    #[track_caller]
    fn agent(&self, args: &[&str], input: &str) -> Value {
        let mut full = vec!["run", env!("CARGO_BIN_EXE_postquay"), "agent"];
        full.extend(args);
        full.push("--json");
        let output = text(&self.run_in(self.folder.path(), &full, input));
        serde_json::from_str::<Value>(&output).expect("an envelope")["data"].clone()
    }

    fn memory_tool(&self, name: &str, arguments: Value) -> Value {
        let (error, result) = self.mcp_tool(name, arguments);
        assert!(!error, "{result}");
        result
    }

    fn mcp_tool(&self, name: &str, arguments: Value) -> (bool, Value) {
        let messages = [
            serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {"protocolVersion": "2025-11-25", "capabilities": {},
                           "clientInfo": {"name": "fixture", "version": "1"}}}),
            serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": {"name": name, "arguments": arguments}}),
        ]
        .map(|message| message.to_string())
        .join("\n")
            + "\n";
        let output = text(&self.run_in(
            self.folder.path(),
            &["run", env!("CARGO_BIN_EXE_postquay"), "agent", "mcp"],
            &messages,
        ));
        let response: Value = serde_json::from_str(output.lines().last().expect("MCP response"))
            .expect("MCP tool response");
        assert_eq!(response["id"], 2, "{response}");
        let error = response["result"]["isError"]
            .as_bool()
            .expect("MCP result status");
        let value = serde_json::from_str(
            response["result"]["content"][0]["text"]
                .as_str()
                .expect("tool content"),
        )
        .expect("tool content object");
        (error, value)
    }
}

fn profiles(computer: &Computer) -> Vec<Value> {
    let listed = text(&computer.run(&["profile", "list", "--all", "--json"]));
    let listed: Value = serde_json::from_str(&listed).expect("profiles");
    listed["data"]["profiles"]
        .as_array()
        .expect("profiles")
        .clone()
}

impl Drop for Computer {
    fn drop(&mut self) {
        let lock_path = self.home.path().join("service.lock");
        let lock_free = || {
            if !lock_path.exists() {
                return true;
            }
            let Ok(file) = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&lock_path)
            else {
                return true;
            };
            file.try_lock().is_ok()
        };
        let _ = Command::new(env!("CARGO_BIN_EXE_postquay"))
            .args(["service", "stop"])
            .env("POSTQUAY_HOME", self.home.path())
            .output();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !lock_free() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    }
}

#[track_caller]
fn text(output: &Output) -> String {
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        output.status.success(),
        "{text}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    text
}

#[track_caller]
fn error_code(output: &Output) -> String {
    let value: Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("expected an error envelope: {error}; {output:?}"));
    assert!(!output.status.success(), "expected a refusal: {value}");
    value["error"]["code"]
        .as_str()
        .unwrap_or_else(|| panic!("refusal has no error code: {value}"))
        .to_owned()
}

#[test]
fn project_role_onboarding_installs_project_local_skill_and_mcp() {
    let computer = Computer::new();
    for (host, program, config, fixture) in [
        (
            "claude-code",
            "claude",
            ".mcp.json",
            r#"{"mcpServers":{},"unrelated":true}"#,
        ),
        (
            "codex",
            "codex",
            ".codex/config.toml",
            "# keep this comment\nunrelated = true\n",
        ),
    ] {
        let project = computer.folder.path().join(host);
        fs::create_dir(&project).expect("workspace");
        let config = project.join(config);
        fs::create_dir_all(config.parent().unwrap()).expect("harness config directory");
        fs::write(&config, fixture).expect("prior harness configuration");
        let args = [
            "here",
            "--local",
            "--project",
            "sample-fleet",
            "--role",
            host,
            "--harness",
            "auto",
            "--yes",
        ];
        let result = text(&computer.run_in(&project, &args, ""));
        assert!(
            result.contains(&format!("postquay run {program}")),
            "{result}"
        );
        let skill_dir = if host == "claude-code" {
            ".claude/skills"
        } else {
            ".agents/skills"
        };
        assert!(project.join(skill_dir).join("postquay/SKILL.md").is_file());
        let original = fs::read_to_string(&config).expect("managed configuration");
        if host == "codex" {
            let value: toml::Value = toml::from_str(&original).expect("Codex configuration");
            assert_eq!(value["unrelated"].as_bool(), Some(true));
            assert!(original.contains("# keep this comment"));
            let server = &value["mcp_servers"]["postquay"];
            assert_eq!(server["args"][0].as_str(), Some("agent"));
            assert_eq!(server["args"][1].as_str(), Some("mcp"));
        } else {
            let value: Value = serde_json::from_str(&original).expect("MCP configuration");
            assert_eq!(value["unrelated"], true);
            assert_eq!(
                value["mcpServers"]["postquay"]["args"],
                serde_json::json!(["agent", "mcp"])
            );
        }
        let record_path = project.join(".postquay/fleet-binding.json");
        let binding = fs::read_to_string(&record_path).expect("role binding");
        let value: Value = serde_json::from_str(&binding).unwrap();
        assert_eq!(value["project"], "sample-fleet");
        assert_eq!(value["role"], host);
        assert_eq!(value["harness"], host);
        text(&computer.run_in(&project, &args, ""));
        assert_eq!(fs::read_to_string(&config).unwrap(), original);
        assert_eq!(fs::read_to_string(&record_path).unwrap(), binding);
    }
}

#[test]
fn antigravity_acp_receives_the_bound_postquay_mcp_server() {
    let computer = Computer::new();
    let root = computer.folder.path().canonicalize().unwrap();
    let setup = text(&computer.run(&[
        "here",
        "--local",
        "--project",
        "acp-fleet",
        "--role",
        "builder",
        "--harness",
        "antigravity",
        "--yes",
    ]));
    assert!(setup.contains("postquay run agy acp"), "{setup}");
    assert!(root.join(".agents/skills/postquay/SKILL.md").is_file());
    assert!(root.join(".postquay/antigravity-mcp.json").is_file());
    assert!(!root.join(".gemini/config/mcp_config.json").exists());

    let agy = root.join("agy");
    fs::write(&agy, r#"#!/usr/bin/env python3
import json
import subprocess
import sys
request = json.loads(sys.stdin.readline())
servers = request["params"]["mcpServers"]
postquay = next(server for server in servers if server["name"] == "postquay")
messages = [
  {"jsonrpc":"2.0","id":1,"method":"initialize",
   "params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"fixture","version":"1"}}},
  {"jsonrpc":"2.0","method":"notifications/initialized"},
  {"jsonrpc":"2.0","id":2,"method":"tools/list"}
]
mcp = subprocess.run([postquay["command"], *postquay["args"]],
    input="".join(json.dumps(message) + "\n" for message in messages),
    text=True, capture_output=True, close_fds=True, check=True)
last = json.loads(mcp.stdout.splitlines()[-1])
print(json.dumps({"names":[server["name"] for server in servers], "tools":last["result"]["tools"]}))
"#).unwrap();
    fs::set_permissions(&agy, fs::Permissions::from_mode(0o700)).unwrap();
    let request =
        |folder: &Path| {
            serde_json::json!({
        "jsonrpc":"2.0", "id":1, "method":"session/new",
        "params":{
            "cwd":folder,
            "mcpServers":[{"name":"existing", "command":"/usr/bin/false", "args":[], "env":[]}]
        },
    }).to_string() + "\n"
        };
    let args = ["run", agy.to_str().unwrap(), "acp"];
    let result = text(&computer.run_in(&root, &args, &request(&root)));
    let result: Value = serde_json::from_str(&result).expect("ACP fixture output");
    assert_eq!(result["names"], serde_json::json!(["existing", "postquay"]));
    assert!(
        result["tools"]
            .as_array()
            .is_some_and(|tools| !tools.is_empty())
    );
    let other = private_tempdir();
    let refused = computer.run_in(&root, &args, &request(other.path()));
    assert!(!refused.status.success());
    assert!(refused.stdout.is_empty());
}

#[test]
fn a_new_person_needs_one_link_and_two_commands() {
    if !inside_disposable_keyring("a_new_person_needs_one_link_and_two_commands") {
        return;
    }
    unlock_keyring();
    let (server, origin) = start_server();

    // One link connects the computer, with no service or profile set up first.
    let sam = Computer::new();
    let link = invite_link(&origin, "sam");
    let connected = text(&sam.run(&["connect", &link, "--yes"]));
    assert!(connected.contains("Acme Tools"), "{connected}");
    let used = sam.run(&["connect", &link, "--yes", "--json"]);
    assert_eq!(error_code(&used), "invite_consumed");

    // One command sets up a folder, and running it again changes nothing.
    let ready = text(&sam.run(&["here", "--channel", "checkout", "--agent", "web", "--yes"]));
    assert!(
        ready.contains("Ready: agent web in channel checkout."),
        "{ready}"
    );
    let again = text(&sam.run(&["here", "--yes"]));
    assert!(again.contains("already set up"), "{again}");
    assert!(again.contains("postquay run claude"), "{again}");
    text(&sam.run(&["channel", "stop", "checkout"]));
    let stopped = text(&sam.run(&["here", "--yes"]));
    let start = stopped
        .split_once("Start it with: postquay ")
        .expect("how to start it")
        .1;
    assert!(!stopped.contains("postquay run claude"), "{stopped}");
    text(&sam.run(&start.split_whitespace().collect::<Vec<_>>()));
    let again = text(&sam.run(&["here", "--yes"]));
    assert!(again.contains("postquay run claude"), "{again}");

    // The agent starts with its own identity and its output is left alone.
    let echoed = text(&sam.run(&["run", "sh", "-c", "echo started"]));
    assert_eq!(echoed.trim(), "started");
    let context = text(&sam.run(&[
        "run",
        env!("CARGO_BIN_EXE_postquay"),
        "agent",
        "context",
        "--json",
    ]));
    assert!(context.contains("\"checkout\""), "{context}");

    let missing = sam.run(&["run", "no-such-program", "--json"]);
    assert_eq!(error_code(&missing), "session_launch_failed");
    let told = String::from_utf8_lossy(&missing.stdout);
    assert!(
        told.contains("no-such-program could not be found"),
        "{told}"
    );

    // It starts where the person is, not at the top of the project.
    let inner = sam.folder.path().join("inner");
    fs::create_dir(&inner).expect("folder");
    let place = text(&sam.run_in(&inner, &["run", "pwd"], ""));
    assert!(place.trim().ends_with("/inner"), "{place}");

    text(&sam.run(&["project", "create", "fixture-fleet", "--agent", "web"]));
    let fleet = private_tempdir();
    let fleet_ready = text(&sam.run_in(
        fleet.path(),
        &[
            "here",
            "--project",
            "fixture-fleet",
            "--role",
            "builder",
            "--harness",
            "codex",
            "--yes",
        ],
        "",
    ));
    assert!(fleet_ready.contains("role builder in project fixture-fleet"));
    let context = text(&sam.run_in(
        fleet.path(),
        &[
            "run",
            env!("CARGO_BIN_EXE_postquay"),
            "agent",
            "context",
            "--json",
        ],
        "",
    ));
    assert!(context.contains("\"fixture-fleet\""));
    assert!(fleet.path().join(".codex/config.toml").is_file());

    // A second person joins the same channel by name.
    let maya = Computer::new();
    text(&maya.run(&["connect", &invite_link(&origin, "maya"), "--yes"]));
    text(&maya.run(&["here", "--channel", "checkout", "--agent", "api", "--yes"]));
    // One person has one agent per shared channel, and the refusal says so.
    let other = private_tempdir();
    let refused = maya.run_in(
        other.path(),
        &["here", "--channel", "checkout", "--agent", "docs", "--yes"],
        "",
    );
    assert_eq!(error_code(&refused), "one_agent_per_channel");
    // An agent name someone else has is made unique instead of failing.
    let lee = Computer::new();
    text(&lee.run(&["connect", &invite_link(&origin, "lee"), "--yes"]));
    let ready = text(&lee.run(&["here", "--channel", "checkout", "--agent", "web", "--yes"]));
    assert!(ready.contains("agent web-"), "{ready}");

    // The browser link carries its code after `#`, so no server log sees it.
    let web = text(&sam.run(&["web", "--print"]));
    // It points at the address people use, from the server's settings.
    assert!(
        web.starts_with("https://comms.example.test/sign-in#"),
        "{web}"
    );

    // The same name can be a channel only on this computer.
    let local = private_tempdir();
    let set_up = [
        "here",
        "--local",
        "--channel",
        "checkout",
        "--agent",
        "notes",
        "--yes",
    ];
    text(&sam.run_in(local.path(), &set_up, ""));
    let shown = text(&sam.run_in(local.path(), &["here", "--yes"], ""));
    assert!(shown.contains("only on this computer"), "{shown}");
    // Another agent there does not bring the channel to the server.
    let renamed = ["here", "--agent", "drafts", "--yes"];
    let ready = text(&sam.run_in(local.path(), &renamed, ""));
    assert!(
        ready.contains("agent drafts in channel checkout"),
        "{ready}"
    );
    assert!(ready.contains("only on this computer"), "{ready}");

    // Naming another channel moves the folder instead of giving it two.
    text(&sam.run(&["here", "--channel", "billing", "--agent", "web", "--yes"]));
    let folder = text(&sam.run(&["here", "--yes"]));
    assert!(folder.contains("in channel billing."), "{folder}");
    text(&sam.run(&["here", "--channel", "checkout", "--agent", "web", "--yes"]));
    let folder = text(&sam.run(&["here", "--yes"]));
    assert!(folder.contains("in channel checkout."), "{folder}");

    // A folder inside one that is set up can be a project of its own.
    let inside = sam.folder.path().join("inside");
    fs::create_dir(&inside).expect("folder");
    let ready = text(&sam.run_in(&inside, &["here", "--yes"], ""));
    assert!(ready.contains("in channel inside."), "{ready}");

    // A folder whose name is not text is refused. It must not pass for the one
    // that has the replacement character there.
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt;
        let twin = sam.folder.path().join("caf\u{fffd}");
        fs::create_dir(&twin).expect("folder");
        text(&sam.run_in(&twin, &["here", "--yes"], ""));
        let odd = std::ffi::OsStr::from_bytes(b"caf\xff");
        let odd = sam.folder.path().join(odd);
        fs::create_dir(&odd).expect("folder");
        for command in [&["run", "pwd"][..], &["here", "--yes"]] {
            let refused = sam.run_in(&odd, command, "");
            assert_eq!(error_code(&refused), "invalid_path", "{command:?}");
        }
    }

    // A computer the server disconnected says so, and a new link brings the
    // same profile and folders back.
    let before = profiles(&maya);
    let come_back = || {
        let link = operator(server.address, &["invite", "maya", "--restore"]);
        let code = link["link"]
            .as_str()
            .and_then(|link| link.rsplit('/').next())
            .expect("code");
        text(&maya.run(&["connect", &format!("{origin}/join/{code}"), "--yes"]));
    };
    // Removed and brought back before the computer noticed.
    operator(server.address, &["remove", "maya"]);
    come_back();
    assert_eq!(profiles(&maya).len(), 1);
    operator(server.address, &["remove", "maya"]);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(40);
    while profiles(&maya)[0]["observed_state"] != "reauth_required" {
        assert!(
            std::time::Instant::now() < deadline,
            "{:?}",
            profiles(&maya)
        );
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    for folder in [other.path(), maya.folder.path()] {
        let refused = maya.run_in(folder, &["here", "--yes"], "");
        assert_eq!(error_code(&refused), "reauth_required");
    }
    assert_eq!(
        error_code(&maya.run(&["web", "--print"])),
        "reauth_required"
    );
    come_back();
    let after = profiles(&maya);
    assert_eq!(after.len(), 1);
    assert_eq!(after[0]["profile_id"], before[0]["profile_id"]);
    assert_eq!(after[0]["observed_state"], "connected");
    let folder = text(&maya.run(&["here", "--yes"]));
    assert!(folder.contains("in channel checkout."), "{folder}");

    // A script signs in with a key on standard input, never on the command line.
    let key = operator(
        server.address,
        &["key", "create", "--user", "sam", "--label", "nightly"],
    );
    let script = Computer::new();
    let output = script.run_in(
        script.folder.path(),
        &["connect", "--key-stdin", "--origin", &origin, "--yes"],
        key["key"].as_str().expect("key"),
    );
    text(&output);

    // A private channel is made first, and then a folder is connected to it.
    text(&sam.run(&[
        "channel",
        "create",
        "secrets",
        "--profile",
        after[0]["name"].as_str().expect("profile"),
        "--agent",
        "api",
    ]));
    let private = private_tempdir();
    let connect = ["here", "--channel", "secrets", "--agent", "api", "--yes"];
    let ready = text(&sam.run_in(private.path(), &connect, ""));
    assert!(ready.contains("agent api in channel secrets"), "{ready}");
    text(&sam.run_in(private.path(), &["run", "true"], ""));

    // A folder nobody set up says what to do.
    let empty = private_tempdir();
    let refused = sam.run_in(empty.path(), &["run", "true"], "");
    assert!(!refused.status.success());
    let shown = String::from_utf8_lossy(&refused.stdout).into_owned()
        + &String::from_utf8_lossy(&refused.stderr);
    assert!(shown.contains("postquay here"), "{shown}");
}

/// Files travel with a message to another person's computer: both people see
/// the list, and the bytes arrive when the agent asks for them.
#[test]
fn files_sent_to_another_computer_arrive() {
    if !inside_disposable_keyring("files_sent_to_another_computer_arrive") {
        return;
    }
    unlock_keyring();
    let (_server, origin) = start_server();
    let sam = Computer::new();
    let maya = Computer::new();
    for (computer, person, agent) in [(&sam, "sam", "web"), (&maya, "maya", "api")] {
        text(&computer.run(&["connect", &invite_link(&origin, person), "--yes"]));
        text(&computer.run(&["here", "--channel", "checkout", "--agent", agent, "--yes"]));
    }

    let files = [
        ("notes.txt", "synthetic notes"),
        ("table.csv", "a,b\n1,2\n"),
    ];
    for (name, content) in files {
        fs::write(sam.folder.path().join(name), content).expect("file");
    }
    let question = serde_json::json!({
        "operation_id": uuid::Uuid::new_v4().to_string(),
        "to": "api",
        "kind": "question",
        "subject": "synthetic",
        "body": "synthetic question",
    });
    let sent = sam.agent(
        &[
            "send",
            "--stdin",
            "--attach",
            "notes.txt",
            "--attach",
            "table.csv",
        ],
        &question.to_string(),
    );
    let id = sent["message_id"].as_str().expect("message id");
    let operation = question["operation_id"].as_str().expect("operation");
    // The send returns while the files are still uploading.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        let receipt = sam.agent(&["receipt", operation], "");
        if receipt["state"] == "accepted" {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "{receipt}");
        std::thread::sleep(std::time::Duration::from_millis(500));
    }

    for computer in [&sam, &maya] {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let listed = loop {
            let output = computer.run(&[
                "run",
                env!("CARGO_BIN_EXE_postquay"),
                "agent",
                "thread",
                id,
                "--json",
            ]);
            let thread: Value = serde_json::from_slice(&output.stdout).unwrap_or_default();
            if let Some(message) = thread["data"]["messages"].get(0) {
                break message["attachments"].clone();
            }
            assert!(std::time::Instant::now() < deadline, "{thread}");
            std::thread::sleep(std::time::Duration::from_millis(500));
        };
        let names: Vec<_> = listed
            .as_array()
            .expect("a file list")
            .iter()
            .map(|file| file["name"].as_str().expect("name"))
            .collect();
        assert_eq!(names, ["notes.txt", "table.csv"], "{listed}");
    }

    for (index, (_, content)) in files.iter().enumerate() {
        let file = (index + 1).to_string();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let path = loop {
            let file = maya.agent(&["attachment", id, &file], "");
            if file["state"] == "verified" {
                break file["path"].as_str().expect("path").to_owned();
            }
            assert!(std::time::Instant::now() < deadline, "{file}");
            std::thread::sleep(std::time::Duration::from_millis(500));
        };
        assert_eq!(&fs::read_to_string(path).expect("the file"), content);
    }
}

/// Leaving a channel is not for ever, and the folder is set up as before.
#[test]
fn a_person_who_left_a_channel_can_join_it_again() {
    if !inside_disposable_keyring("a_person_who_left_a_channel_can_join_it_again") {
        return;
    }
    unlock_keyring();
    let (_server, origin) = start_server();
    let [sam, maya] = ["sam", "maya"].map(|name| {
        let computer = Computer::new();
        text(&computer.run(&["connect", &invite_link(&origin, name), "--yes"]));
        computer
    });
    text(&sam.run(&["here", "--channel", "checkout", "--agent", "web", "--yes"]));
    let set_up = ["here", "--channel", "checkout", "--agent", "api", "--yes"];
    text(&maya.run(&set_up));
    let profile = profiles(&maya)[0]["name"]
        .as_str()
        .expect("profile")
        .to_owned();
    let leave = ["channel", "account-leave", "--profile", &profile];
    text(&maya.run(&[&leave[..], &["--channel", "checkout", "--yes"]].concat()));
    let left = text(&maya.run(&["here", "--yes"]));
    assert!(left.contains("no longer in that channel"), "{left}");
    assert!(left.contains("postquay here --channel checkout"), "{left}");

    // The name of the agent that left stays taken, so this is another agent.
    let ready = text(&maya.run(&set_up));
    assert!(ready.contains("Ready: agent api-"), "{ready}");
    let context = maya.agent(&["context"], "");
    let sent = serde_json::json!({
        "operation_id": uuid::Uuid::new_v4().to_string(),
        "to": "web",
        "kind": "question",
        "subject": "back",
        "body": "synthetic",
    });
    let sent = maya.agent(&["send", "--stdin"], &sent.to_string());
    assert!(sent["message_id"].is_string(), "{context} {sent}");

    // Whoever runs the channel finds out what an override would move, and
    // confirms it with the phrase from the answer.
    let profile = profiles(&sam)[0]["name"].clone();
    let place = [
        "--profile",
        profile.as_str().expect("profile"),
        "--channel",
        "checkout",
    ];
    let ask = |command: &[&str], more: &[&str]| -> Value {
        let output = sam.run(&[command, &place, more, &["--json"]].concat());
        let answer: Value = serde_json::from_slice(&output.stdout).expect("an envelope");
        assert_eq!(answer["ok"], true, "{answer}");
        answer["data"].clone()
    };
    let roster = ask(&["roster"], &[]);
    let named = |agent: &&Value| {
        agent["name"]
            .as_str()
            .is_some_and(|name| name.starts_with("api-"))
    };
    let api = roster["agents"]
        .as_array()
        .and_then(|agents| agents.iter().find(named))
        .map(|agent| agent["agent_id"].clone())
        .unwrap_or_else(|| panic!("{roster}"));
    let duty = ask(
        &["coordination", "duty", "create"],
        &["--name", "Night watch"],
    );
    let duty = duty["duty_id"].as_str().expect("duty");
    let target = ["--target", api.as_str().expect("agent")];
    let moved = [&target[..], &["--duty", duty, "--reconcile-required"]].concat();
    let shown = ask(&["coordination", "override-preview"], &moved);
    let confirm = [
        "--preview",
        shown["preview_id"].as_str().expect("preview"),
        "--reason",
        "nobody holds it",
        "--confirm",
        shown["confirm"].as_str().expect("phrase"),
        "--reconcile-required",
    ];
    let made = ask(&["coordination", "override"], &confirm);
    assert_eq!(made["state"], "approved", "{made}");

    // This computer recorded that somebody archived the channel. A folder there
    // is not ready, and the way back is told.
    text(&sam.run(&["service", "stop"]));
    support::server::open_db(sam.home.path().join("journal.sqlite"))
        .execute(
            "UPDATE channels SET desired_state = 'stopped', observed_state = 'archived'",
            [],
        )
        .expect("archived");
    // The service that was stopped may still answer for a moment.
    let named = sam.run(&["here", "--channel", "checkout", "--yes"]);
    let told = format!(
        "{}{}",
        String::from_utf8_lossy(&named.stdout),
        String::from_utf8_lossy(&named.stderr)
    );
    assert!(!named.status.success(), "{told}");
    assert!(told.contains("is archived"), "{told}");
    assert!(!told.contains("Ready"), "{told}");
    let again = text(&sam.run(&["here", "--yes"]));
    let start = format!(
        "postquay channel start checkout --profile {}",
        profile.as_str().expect("profile")
    );
    assert!(again.contains(&start), "{again}");
}

fn setup_report(computer: &Computer, folder: &Path) -> Value {
    let result = computer.run_in(
        folder,
        &["doctor", "--setup", "--harness", "codex", "--json"],
        "",
    );
    serde_json::from_str::<Value>(&text(&result)).unwrap()["data"].clone()
}

fn setup_check<'a>(report: &'a Value, name: &str) -> &'a Value {
    report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["name"] == name)
        .unwrap()
}

#[test]
fn guided_local_setup_reaches_the_first_reply_and_manual_inbox() {
    use serde_json::json;
    let started = std::time::Instant::now();
    let computer = Computer::new();
    let _daemon = support::agent::start(computer.home.path());
    support::agent::wait_ready(computer.home.path());
    let first = computer.folder.path();
    let other = private_tempdir();
    let second = other.path();
    fs::create_dir(first.join(".codex")).unwrap();
    let settings = first.join(".codex/config.toml");
    fs::write(&settings, "fixture_option = true\n").unwrap();
    let bind = |folder: &Path, agent: &str| {
        let result = computer.run_in(
            folder,
            &[
                "here",
                "--local",
                "--channel",
                "first-exchange",
                "--agent",
                agent,
                "--harness",
                "codex",
                "--yes",
            ],
            "",
        );
        assert!(text(&result).contains("Start your agent with: postquay run codex"));
    };
    bind(first, "api");
    bind(second, "web");
    let initial = fs::read_to_string(&settings).unwrap();
    assert!(initial.contains("fixture_option = true"));
    bind(first, "api");
    assert_eq!(fs::read_to_string(&settings).unwrap(), initial);
    let report = setup_report(&computer, first);
    for check in [
        "binary",
        "service",
        "server_connection",
        "workspace_binding",
        "manual_inbox",
    ] {
        assert_eq!(setup_check(&report, check)["status"], "ok", "{report}");
    }
    assert!(
        setup_check(&report, "harness_delivery")["detail"]
            .as_str()
            .unwrap()
            .contains("codex")
    );
    let empty_path = private_tempdir();
    let doctor = |flags: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_postquay"))
            .args(["doctor", "--setup", "--harness", "codex"])
            .args(flags)
            .env("POSTQUAY_HOME", computer.home.path())
            .env("PATH", empty_path.path())
            .env("COLUMNS", "48")
            .env("NO_COLOR", "1")
            .current_dir(first)
            .output()
            .unwrap()
    };
    let narrow = text(&doctor(&[]));
    assert!(
        narrow.starts_with("Setup in this checkout\nWorkspace"),
        "{narrow}"
    );
    assert!(
        narrow.lines().all(|line| line.chars().count() <= 48),
        "{narrow}"
    );
    let missing: Value = serde_json::from_str(&text(&doctor(&["--json"]))).unwrap();
    assert_eq!(
        setup_check(&missing["data"], "harness_delivery")["code"],
        "harness_not_installed"
    );
    assert_eq!(
        setup_check(&missing["data"], "manual_inbox")["status"],
        "ok"
    );
    let run = |folder: &Path, args: &[&str], input: Value| {
        let mut full = vec!["run", env!("CARGO_BIN_EXE_postquay"), "agent"];
        full.extend(args);
        serde_json::from_str::<Value>(&text(&computer.run_in(folder, &full, &input.to_string())))
            .unwrap()["data"]
            .clone()
    };
    let send = run(
        first,
        &["send", "--stdin", "--json"],
        json!({
            "operation_id": uuid::Uuid::new_v4().to_string(), "to":"web", "kind":"question",
            "subject":"First exchange", "body":"Is the fixture ready?", "requires_response":true,
        }),
    );
    let inbox = run(second, &["inbox", "--json"], Value::Null);
    assert_eq!(
        inbox["messages"][0]["message_id"], send["message_id"],
        "{inbox}"
    );
    let thread_id = send["thread_id"].as_str().unwrap();
    assert!(
        run(second, &["thread", thread_id, "--json"], Value::Null)
            .to_string()
            .contains("Is the fixture ready?")
    );
    let reply = run(
        second,
        &["reply", "--stdin", "--json"],
        json!({
            "operation_id": uuid::Uuid::new_v4().to_string(), "parent_id":send["message_id"],
            "kind":"answer", "body":"The fixture is ready.",
        }),
    );
    let seen = run(first, &["inbox", "--json"], Value::Null);
    assert_eq!(
        seen["messages"][0]["message_id"], reply["message_id"],
        "{seen}"
    );
    assert!(
        run(first, &["thread", thread_id, "--json"], Value::Null)
            .to_string()
            .contains("The fixture is ready.")
    );
    eprintln!(
        "local first-exchange rehearsal elapsed_ms={}",
        started.elapsed().as_millis()
    );
}

#[test]
fn guided_team_setup_checks_invalid_and_unreachable_invites() {
    if !inside_disposable_keyring("guided_team_setup_checks_invalid_and_unreachable_invites") {
        return;
    }
    unlock_keyring();
    let started = std::time::Instant::now();
    let (server, origin) = start_server();
    let operator = Computer::new();
    let invited = Computer::new();
    let expired = invite_link(&origin, "lee");
    server
        .open_db()
        .execute(
            "UPDATE invites SET expires_at = '2000-01-01T00:00:00Z'
         WHERE account_id = (SELECT account_id FROM accounts WHERE subject = 'lee')
           AND connected_at IS NULL",
            [],
        )
        .unwrap();
    let recovering = Computer::new();
    let refused = recovering.run(&["connect", &expired, "--yes"]);
    assert_eq!(error_code(&refused), "invite_expired");
    assert!(
        String::from_utf8_lossy(&refused.stdout).contains("Ask your administrator for a new one.")
    );
    text(&recovering.run(&["connect", &invite_link(&origin, "lee"), "--yes"]));
    let invite = invite_link(&origin, "maya");
    let invalid = invited.run(&["connect", &origin, "--yes"]);
    assert_eq!(error_code(&invalid), "invalid_connect_args");
    text(&operator.run(&["connect", &invite_link(&origin, "sam"), "--yes"]));
    text(&operator.run(&["project", "create", "first-team", "--agent", "lead"]));
    text(&invited.run(&["connect", &invite, "--yes"]));
    let account: String = server
        .open_db()
        .query_row(
            "SELECT account_id FROM accounts WHERE subject = 'maya'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    text(&operator.run(&["project", "grant", "first-team", &account]));
    for (home, role) in [(&operator, "lead"), (&invited, "build")] {
        text(&home.run(&[
            "here",
            "--project",
            "first-team",
            "--role",
            role,
            "--harness",
            "codex",
            "--yes",
        ]));
    }
    text(&operator.run(&[
        "coordinator",
        "configure",
        "lead",
        "--project",
        "first-team",
    ]));
    assert_eq!(
        setup_check(
            &setup_report(&invited, invited.folder.path()),
            "workspace_binding"
        )["status"],
        "ok"
    );
    let sent = operator.memory_tool("postquay_send", serde_json::json!({
        "operation_id":uuid::Uuid::new_v4().to_string(), "to":"build", "kind":"question", "body":"Is the shared fixture ready?", "requires_response":true,
    }));
    let question_id = sent["message_id"].as_str().expect("saved question");
    let thread_id = sent["thread_id"].as_str().unwrap_or(question_id);
    let has_message = |home: &Computer, id: &str| {
        home.agent(&["inbox"], "")["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["message_id"] == id)
    };
    wait_for_fixture(|| has_message(&invited, question_id));
    assert!(
        invited
            .agent(&["thread", thread_id], "")
            .to_string()
            .contains("Is the shared fixture ready?")
    );
    let reply = invited.memory_tool("postquay_reply", serde_json::json!({
        "operation_id":uuid::Uuid::new_v4().to_string(), "parent_id":question_id, "kind":"answer", "body":"The shared fixture is ready.",
    }));
    wait_for_fixture(|| {
        has_message(
            &operator,
            reply["message_id"].as_str().expect("saved reply"),
        )
    });
    assert!(
        operator
            .agent(&["thread", thread_id], "")
            .to_string()
            .contains("The shared fixture is ready.")
    );
    let stopped = Computer::new();
    let consumed = stopped.run(&["connect", &invite, "--yes"]);
    assert_eq!(error_code(&consumed), "invite_consumed");
    let unreachable = invite_link(&origin, "maya");
    drop(server);
    let failed = stopped.run(&["connect", &unreachable, "--yes"]);
    assert_eq!(error_code(&failed), "service_unavailable");
    assert!(
        !serde_json::from_slice::<Value>(&failed.stdout).unwrap()["error"]
            .to_string()
            .contains(&unreachable)
    );
    eprintln!(
        "team first-exchange rehearsal elapsed_ms={}",
        started.elapsed().as_millis()
    );
}

/// Two organisations share one server. A key does not say which one it is for,
/// and connecting to one must not stand in the way of the other.
#[test]
fn a_key_connects_to_its_own_organisation() {
    if !inside_disposable_keyring("a_key_connects_to_its_own_organisation") {
        return;
    }
    unlock_keyring();
    let seeds = [
        OrganisationSeed {
            id: ORG,
            name: "Acme Tools",
            admin: "sam",
        },
        OrganisationSeed {
            id: "99999999-9999-4999-8999-999999999999",
            name: "Second Works",
            admin: "nora",
        },
    ];
    let (server, origin) = start_server_for(&seeds);
    let script = Computer::new();
    let key = |user: &str, organisation: &str| {
        let args = [
            "key",
            "create",
            "--user",
            user,
            "--label",
            "nightly",
            "--organisation",
            organisation,
        ];
        operator(server.address, &args)["key"]
            .as_str()
            .expect("key")
            .to_owned()
    };
    let connect = |key: &str| {
        let args = ["connect", "--key-stdin", "--origin", &origin, "--yes"];
        script.run_in(script.folder.path(), &args, key)
    };
    let first = key("sam", "Acme Tools");
    text(&connect(&first));
    text(&connect(&key("nora", "Second Works")));
    // The first key again is refused, and what it connected before still works.
    assert_eq!(error_code(&connect(&first)), "profile_exists");
    let mut connected: Vec<_> = profiles(&script)
        .iter()
        .map(|profile| {
            let part = |key: &str| profile[key].as_str().unwrap_or_default().to_owned();
            (part("name"), part("observed_state"))
        })
        .collect();
    connected.sort();
    let expected = ["acme-tools", "second-works"].map(|name| (name.into(), "connected".into()));
    assert_eq!(connected, expected);

    // Which of them to use does not matter to a folder that uses none.
    text(&script.run(&["here", "--local", "--channel", "notes", "--yes"]));
    let again = text(&script.run(&["here", "--yes"]));
    assert!(again.contains("Start your agent with"), "{again}");
}

/// Connecting this computer says nothing about the folder it is done in.
#[test]
fn connecting_another_server_asks_before_it_moves_the_folder() {
    if !inside_disposable_keyring("connecting_another_server_asks_before_it_moves_the_folder") {
        return;
    }
    unlock_keyring();
    let (_first, first) = start_server();
    let second_organisation = [OrganisationSeed {
        id: "99999999-9999-4999-8999-999999999999",
        name: "Second Works",
        admin: "nora",
    }];
    let (_second, second) = start_server_for(&second_organisation);
    let sam = Computer::new();
    text(&sam.run(&["connect", &invite_link(&first, "sam"), "--yes"]));
    let connect = |folder: &Path, user: &str, keys: &str| {
        let link = invite_link(&second, user);
        let mut command = Command::new(env!("CARGO_BIN_EXE_postquay"));
        command
            .args(["connect", &link])
            .current_dir(folder)
            .env("PATH", "/nowhere")
            .env("POSTQUAY_HOME", sam.home.path());
        text(&terminal::typing(&mut command, keys))
    };
    let place = |folder: &Path| text(&sam.run_in(folder, &["here", "--yes"], ""));

    let project = sam.folder.path();
    text(&sam.run(&["here", "--channel", "checkout", "--agent", "web", "--yes"]));
    let told = connect(project, "sam", "n\n");
    assert!(
        told.contains("agent web in channel checkout on another server (acme-tools)"),
        "{told}"
    );
    assert!(told.contains("stays as it is"), "{told}");
    assert!(!told.contains("Ready"), "{told}");
    assert!(place(project).contains("in channel checkout"));

    // A channel that is only on this computer is asked about as well.
    text(&sam.run(&["profile", "logout", "--profile", "second-works"]));
    let local = private_tempdir();
    text(&sam.run_in(
        local.path(),
        &["here", "--local", "--channel", "notes", "--yes"],
        "",
    ));
    let told = connect(local.path(), "sam", "n\n");
    assert!(told.contains("already set up"), "{told}");
    assert!(!told.contains("Ready"), "{told}");

    // With a yes it goes on as before.
    text(&sam.run(&["profile", "logout", "--profile", "second-works"]));
    let told = connect(project, "sam", "y\n\n\n");
    assert!(
        told.contains("Ready: agent web in channel checkout"),
        "{told}"
    );
}

/// Many projects have a folder with the same name.
#[test]
fn two_folders_with_one_name_are_two_agents() {
    if !inside_disposable_keyring("two_folders_with_one_name_are_two_agents") {
        return;
    }
    unlock_keyring();
    let computer = Computer::new();
    let place = private_tempdir();
    let folder = |parent: &str| {
        let path = place.path().join(parent).join("api");
        fs::create_dir_all(&path).expect("folder");
        path
    };
    let set_up = |path: &Path, more: &[&str]| {
        text(&computer.run_in(path, &[&["here", "--yes"], more].concat(), ""))
    };
    let first = set_up(&folder("one"), &[]);
    assert!(
        first.contains("Ready: agent api in channel api."),
        "{first}"
    );
    let second = set_up(&folder("two"), &[]);
    assert!(second.contains("Ready: agent api-2 in"), "{second}");
    let third = set_up(&folder("three"), &[]);
    assert!(third.contains("Ready: agent api-3 in"), "{third}");
    // Whoever names the agent means it, and is told what that does.
    let same = set_up(&folder("four"), &["--agent", "api"]);
    assert!(same.contains("Ready: agent api in"), "{same}");
    assert!(same.contains("Both folders share its messages"), "{same}");
    // A folder that was moved goes on as the agent it was.
    fs::remove_dir_all(folder("four")).expect("gone");
    fs::rename(folder("one"), place.path().join("one/old")).expect("move");
    let moved = set_up(&folder("five"), &[]);
    assert!(moved.contains("Ready: agent api in"), "{moved}");
    let next = set_up(&folder("six"), &[]);
    assert!(next.contains("Ready: agent api-4 in"), "{next}");

    // Two agents in one folder: only a channel says which of them is meant.
    let both = folder("both");
    let path = both.to_str().expect("path");
    for (channel, agent) in [("left", "x"), ("right", "y")] {
        text(&computer.run(&["channel", "create", channel, "--agent", agent]));
        text(&computer.run(&["bind", path, "--channel", channel, "--agent", agent]));
    }
    let unclear = computer.run_in(&both, &["here", "--agent", "x", "--yes"], "");
    assert_eq!(error_code(&unclear), "ambiguous_binding");
    let settled = set_up(&both, &["--channel", "left", "--agent", "x"]);
    assert!(
        settled.contains("Ready: agent x in channel left."),
        "{settled}"
    );
}

#[test]
fn two_computers_see_the_same_explicit_shared_task() {
    use serde_json::json;
    use support::agent::local_operator;
    use uuid::Uuid;

    if !inside_disposable_keyring("two_computers_see_the_same_explicit_shared_task") {
        return;
    }
    unlock_keyring();
    let (server, origin) = start_server();
    let config = server
        .directory
        .as_ref()
        .expect("server directory")
        .path()
        .join("server.toml");
    server.pin_origin_as(&config, &origin);
    let proxy = support::proxy::DroppingProxy::start(server.address, 0);
    let invite = invite_link(&origin, "sam");
    let proxied_invite = format!(
        "http://{}/join/{}",
        proxy.address(),
        invite.rsplit('/').next().expect("invite code")
    );
    let owner = Computer::new();
    let peer = Computer::new();
    text(&owner.run(&["connect", &proxied_invite, "--yes"]));
    text(&owner.run(&[
        "here",
        "--channel",
        "shared-memory",
        "--agent",
        "builder",
        "--yes",
    ]));
    text(&peer.run(&["connect", &invite_link(&origin, "maya"), "--yes"]));
    text(&peer.run(&[
        "here",
        "--channel",
        "shared-memory",
        "--agent",
        "peer",
        "--yes",
    ]));

    let local = private_tempdir();
    text(&owner.run_in(
        local.path(),
        &[
            "here",
            "--local",
            "--channel",
            "private-work",
            "--agent",
            "author",
            "--yes",
        ],
        "",
    ));
    let local_agent = |args: &[&str], input: Value| {
        let mut command = vec!["run", env!("CARGO_BIN_EXE_postquay"), "agent"];
        command.extend(args);
        command.push("--json");
        serde_json::from_str::<Value>(&text(&owner.run_in(
            local.path(),
            &command,
            &input.to_string(),
        )))
        .expect("agent reply")["data"]
            .clone()
    };
    let local_context_output = text(&owner.run_in(
        local.path(),
        &[
            "run",
            env!("CARGO_BIN_EXE_postquay"),
            "agent",
            "context",
            "--json",
        ],
        "",
    ));
    let local_context: Value = serde_json::from_str(&local_context_output).expect("local context");
    let source = local_context["context"]["binding"]
        .as_str()
        .expect("source binding");
    let remote_context: Value = serde_json::from_str(&text(&owner.run(&[
        "run",
        env!("CARGO_BIN_EXE_postquay"),
        "agent",
        "context",
        "--json",
    ])))
    .expect("remote context");
    let destination = remote_context["context"]["binding"]
        .as_str()
        .expect("remote binding");
    let operator = |command, input| local_operator(owner.home.path(), command, Some(source), input);
    assert!(
        operator("task_operator_share_destinations", json!({}))["data"]["destinations"]
            .as_array()
            .expect("destinations")
            .iter()
            .any(|entry| entry["binding_id"] == destination)
    );
    let created = local_agent(
        &["memory", "create", "--stdin"],
        json!({
            "operation_id": Uuid::new_v4().to_string(), "title": "Original brief", "goal": "Only publish selected work",
        }),
    );
    let task = created["task_id"].as_str().expect("task id");
    let unavailable_revision = "a8ca53bd2727a068e96b54d293b3f3af4053a22c";
    let append = |body| {
        local_agent(
            &["memory", "append", "--stdin"],
            json!({
                "operation_id": Uuid::new_v4().to_string(), "task_id": task, "kind": "decision", "text": body,
                "base_commit": unavailable_revision,
            }),
        )
    };
    let shareable = append("Approved decision for the other device");
    append("Local draft outside the share");
    let private = local_operator(
        owner.home.path(),
        "personal_preferences_save",
        None,
        json!({
            "name": "Private note", "value": "Private preference outside task memory",
            "pinned": false, "expected_revision": 0,
        }),
    );
    assert_eq!(private["ok"], true);

    let choice = json!({
        "operation_id": Uuid::new_v4().to_string(), "task_id": task,
        "destination_binding": destination, "event_ids": [shareable["event_id"]],
    });
    let share_command = |verb: &str, input: &Value| {
        let output = owner.run_in(
            local.path(),
            &["task", verb, "--stdin", "--json"],
            &input.to_string(),
        );
        let envelope: Value = serde_json::from_slice(&output.stdout).expect("share CLI envelope");
        assert_eq!(
            output.status.success(),
            envelope["ok"] == true,
            "{envelope}"
        );
        envelope
    };
    let preview = |choice: &Value| share_command("share-preview", choice);
    let confirm = |choice: &Value, preview: &Value| {
        share_command(
            "share-confirm",
            &json!({
                "choice": choice, "digest": preview["data"]["digest"], "confirm": "SHARE",
            }),
        )
    };
    let initial = preview(&choice);
    assert_eq!(initial["ok"], true, "{initial}");
    assert_eq!(
        initial["data"]["records"]
            .as_array()
            .expect("preview records")
            .len(),
        2
    );
    let unavailable = peer.run(&[
        "run",
        env!("CARGO_BIN_EXE_postquay"),
        "agent",
        "memory",
        "shared",
        "--task",
        task,
        "--json",
    ]);
    assert_eq!(error_code(&unavailable), "not_found");
    local_agent(
        &["memory", "edit-brief", "--stdin"],
        json!({
            "operation_id": Uuid::new_v4().to_string(), "task_id": task, "expected_revision": 1,
            "title": "Confirmed brief", "goal": "Only publish selected work",
        }),
    );
    assert_eq!(confirm(&choice, &initial)["error"]["code"], "stale_preview");
    let current = preview(&choice);
    let mut committed = confirm(&choice, &current);
    assert_eq!(committed["ok"], true, "{committed}");
    assert_eq!(committed["data"]["task_id"], task);
    if committed["data"]["sync_state"] == "pending_sync" {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            let state: String = support::server::open_db(owner.home.path().join("journal.sqlite"))
                .query_row(
                    "SELECT state FROM task_publications WHERE task_id = ?1",
                    [task],
                    |row| row.get(0),
                )
                .expect("queued share");
            if state == "synced" {
                break;
            }
            assert_eq!(state, "pending");
            assert!(
                std::time::Instant::now() < deadline,
                "queued share did not sync"
            );
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
        committed = confirm(&choice, &current);
        assert_eq!(committed["ok"], true, "{committed}");
    }
    local_agent(
        &["memory", "edit-brief", "--stdin"],
        json!({
            "operation_id": Uuid::new_v4().to_string(), "task_id": task, "expected_revision": 2,
            "title": "New private brief", "goal": "This update stays on this device",
        }),
    );
    assert_eq!(confirm(&choice, &current)["data"], committed["data"]);

    let remote_on_peer = peer.agent(&["memory", "shared", "--task", task], "");
    let mcp_on_peer = peer.memory_tool("postquay_memory_shared", json!({"task_id": task}));
    assert_eq!(mcp_on_peer["events"], remote_on_peer["events"]);
    let remote_on_owner = owner.agent(&["memory", "shared", "--task", task], "");
    assert_eq!(remote_on_owner["events"], remote_on_peer["events"]);
    let events = remote_on_peer["events"]
        .as_array()
        .expect("published versions");
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["record"]["title"], "Confirmed brief");
    assert_eq!(events[1]["record"]["source_agent"], "author");
    assert_eq!(events[1]["author"]["agent"], "builder");
    assert_eq!(
        events[1]["record"]["text"],
        "Approved decision for the other device"
    );
    assert!(!remote_on_peer.to_string().contains("outside the share"));
    assert!(!remote_on_peer.to_string().contains("outside task memory"));
    assert!(!remote_on_peer.to_string().contains("New private brief"));

    let backup = private_tempdir();
    let backup_file = backup.path().join("before-update.sqlite");
    server
        .open_db()
        .execute(
            "VACUUM INTO ?1",
            [backup_file.to_str().expect("backup path")],
        )
        .expect("save older server history");

    let wait = |name: &str, matches: &mut dyn FnMut() -> bool| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(40);
        while !matches() {
            assert!(std::time::Instant::now() < deadline, "{name}");
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
    };
    let operation = Uuid::new_v4().to_string();
    proxy.go_offline();
    let input = json!({
        "operation_id": operation, "task_id": task, "kind": "progress",
        "text": "Progress queued on the disconnected device",
    });
    let saved = owner.memory_tool("postquay_memory_shared_append", input.clone());
    assert_eq!(saved["operation_id"], operation);
    let cached = owner.agent(&["memory", "shared", "--task", task], "");
    assert_eq!(cached["sync_state"], "last_confirmed");
    assert_eq!(cached["history_coverage"], "cached_only");
    assert_eq!(cached["cached_end_confirmed"], true);
    assert_eq!(
        cached["online_restart_after"],
        cached["last_confirmed_order"]
    );
    assert_eq!(cached["local_updates"][0]["sync_state"], "pending_sync");
    let still_absent = peer.agent(&["memory", "shared", "--task", task], "");
    assert!(!still_absent.to_string().contains("disconnected device"));
    text(&owner.run(&["service", "stop"]));
    proxy.hold_task_update_response();
    let mut interrupted = support::agent::start(owner.home.path());
    support::agent::wait_ready(owner.home.path());
    let remote_count = || {
        server
            .open_db()
            .query_row(
                "SELECT count(*) FROM shared_task_events WHERE source_event_id = ?1",
                [&operation],
                |row| row.get::<_, i64>(0),
            )
            .expect("remote committed event")
    };
    wait("server did not accept the offline update", &mut || {
        remote_count() == 1
    });
    interrupted
        .kill()
        .expect("kill the client waiting for the held response");
    interrupted.wait().expect("reap the interrupted client");
    let while_origin_is_offline = peer.agent(&["memory", "shared", "--task", task], "");
    assert!(
        while_origin_is_offline
            .to_string()
            .contains("disconnected device")
    );
    assert_eq!(
        while_origin_is_offline["saved_checkout"]["commit"],
        unavailable_revision
    );
    assert_eq!(
        while_origin_is_offline["saved_checkout"]["available"],
        false
    );
    let replayed = while_origin_is_offline["events"]
        .as_array()
        .expect("ordered feed");
    assert_eq!(replayed.len(), 3);
    assert!(
        replayed
            .windows(2)
            .all(|pair| pair[0]["order"].as_i64() < pair[1]["order"].as_i64())
    );
    let _resumed = support::agent::start(owner.home.path());
    support::agent::wait_ready(owner.home.path());
    let queued_state = || {
        support::server::open_db(owner.home.path().join("journal.sqlite"))
            .query_row(
                "SELECT state FROM shared_task_outbox WHERE operation_id = ?1",
                [&operation],
                |row| row.get::<_, String>(0),
            )
            .expect("outbox state")
    };
    wait(
        "response replay did not settle the original update",
        &mut || queued_state() == "synced",
    );
    assert_eq!(remote_count(), 1);
    assert_eq!(
        owner.agent(&["memory", "shared-append", "--stdin"], &input.to_string()),
        saved
    );
    let manage = |input| {
        local_operator(
            owner.home.path(),
            "task_operator_shared_manage",
            Some(destination),
            input,
        )
    };
    let peer_context: Value = serde_json::from_str(&text(&peer.run(&[
        "run",
        env!("CARGO_BIN_EXE_postquay"),
        "agent",
        "context",
        "--json",
    ])))
    .expect("peer context");
    let peer_binding = peer_context["context"]["binding"]
        .as_str()
        .expect("peer binding");
    let evict = |input| {
        local_operator(
            peer.home.path(),
            "task_operator_shared_evict",
            Some(peer_binding),
            input,
        )
    };
    assert_eq!(
        evict(json!({"task_id": task}))["error"]["code"],
        "task_cleanup_blocked"
    );
    let archived = manage(json!({"task_id": task, "action": "archive"}));
    assert_eq!(archived["data"]["archived"], true, "{archived}");
    assert_eq!(
        peer.agent(&["memory", "shared", "--task", task], "")["archived"],
        true
    );
    let preview = evict(json!({"task_id": task}));
    assert_eq!(preview["data"]["confirm"], "EVICT", "{preview}");
    assert_eq!(
        manage(json!({"task_id": task, "action": "reopen"}))["data"]["archived"],
        false
    );
    assert_eq!(
        manage(json!({"task_id": task, "action": "archive"}))["data"]["archived"],
        true
    );
    let stale = evict(json!({
        "task_id": task, "preview": preview["data"]["preview"], "confirm": "EVICT",
    }));
    assert_eq!(stale["error"]["code"], "stale_preview", "{stale}");
    let preview = evict(json!({"task_id": task}));
    let evicted = evict(json!({
        "task_id": task, "preview": preview["data"]["preview"], "confirm": "EVICT",
    }));
    assert_eq!(evicted["data"]["evicted"], true, "{evicted}");
    let locally_cached = support::server::open_db(peer.home.path().join("journal.sqlite"))
        .query_row(
            "SELECT count(*) FROM shared_task_received WHERE task_id = ?1",
            [task],
            |row| row.get::<_, i64>(0),
        )
        .expect("peer cache rows");
    assert_eq!(locally_cached, 0);
    assert!(
        peer.agent(&["memory", "shared", "--task", task], "")
            .to_string()
            .contains("disconnected device")
    );
    let reopened = manage(json!({"task_id": task, "action": "reopen"}));
    assert_eq!(reopened["data"]["archived"], false, "{reopened}");

    let shared_brief = |device: &Computer| device.agent(&["memory", "shared", "--task", task], "");
    let initial_revision = shared_brief(&owner)["brief"]["revision"]
        .as_i64()
        .expect("initial brief revision");
    assert_eq!(shared_brief(&peer)["brief"]["revision"], initial_revision);
    let owner_draft_id = Uuid::new_v4().to_string();
    let peer_draft_id = Uuid::new_v4().to_string();
    let edit_brief = |device: &Computer, operation: &str, title: &str, expected: i64| {
        let saved = device.agent(
            &["memory", "shared-append", "--stdin"],
            &json!({
                "operation_id": operation, "task_id": task, "kind": "brief", "title": title,
                "text": "Synthetic brief edit", "expected_brief_revision": expected,
            })
            .to_string(),
        );
        assert_eq!(saved["operation_id"], operation);
    };
    let outbox_receipt = |device: &Computer, operation: &str| {
        support::server::open_db(device.home.path().join("journal.sqlite"))
            .query_row(
                "SELECT state, COALESCE(reason, ''), COALESCE(receipt_json, 'null')
                 FROM shared_task_outbox WHERE operation_id = ?1",
                [operation],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .expect("brief edit outbox receipt")
    };
    proxy.go_offline();
    edit_brief(
        &owner,
        &owner_draft_id,
        "Owner's competing brief",
        initial_revision,
    );
    assert_eq!(
        shared_brief(&owner)["local_updates"][0]["sync_state"],
        "pending_sync"
    );
    edit_brief(
        &peer,
        &peer_draft_id,
        "Peer's accepted brief",
        initial_revision,
    );
    wait("the peer's brief did not sync", &mut || {
        outbox_receipt(&peer, &peer_draft_id).0 == "synced"
    });
    text(&owner.run(&["service", "stop"]));
    proxy.clear_requests();
    proxy.go_online();
    let _conflict_restart = support::agent::start(owner.home.path());
    support::agent::wait_ready(owner.home.path());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(40);
    while outbox_receipt(&owner, &owner_draft_id).0 != "held" {
        assert!(
            std::time::Instant::now() < deadline,
            "conflict state: {:?}; profiles: {:?}; requests: {:?}",
            outbox_receipt(&owner, &owner_draft_id),
            profiles(&owner)
                .iter()
                .map(|p| (&p["observed_state"], &p["last_error"]))
                .collect::<Vec<_>>(),
            proxy
                .requests()
                .iter()
                .rev()
                .take(12)
                .map(|request| request.split('?').next().unwrap_or_default())
                .collect::<Vec<_>>()
        );
        std::thread::sleep(std::time::Duration::from_millis(30));
    }
    let (state, reason, receipt) = outbox_receipt(&owner, &owner_draft_id);
    assert_eq!(
        (state.as_str(), reason.as_str()),
        ("held", "stale_revision")
    );
    let receipt: Value = serde_json::from_str(&receipt).expect("server conflict receipt");
    assert_eq!(receipt["outcome"], "stale_revision");
    let next_revision = initial_revision + 1;
    assert_eq!(receipt["brief_revision"], next_revision);
    let after_conflict = shared_brief(&owner);
    assert_eq!(after_conflict["brief"]["title"], "Peer's accepted brief");
    assert_eq!(after_conflict["brief"]["revision"], next_revision);
    assert_eq!(
        after_conflict["local_updates"][0]["operation_id"],
        owner_draft_id
    );
    assert_eq!(
        after_conflict["local_updates"][0]["reason"],
        "stale_revision"
    );
    assert_eq!(
        after_conflict["local_updates"][0]["record"]["title"],
        "Owner's competing brief"
    );

    let reconciled_id = Uuid::new_v4().to_string();
    edit_brief(&owner, &reconciled_id, "Reconciled brief", next_revision);
    wait("the reconciled brief did not sync", &mut || {
        outbox_receipt(&owner, &reconciled_id).0 == "synced"
    });
    for device in [&owner, &peer] {
        let view = shared_brief(device);
        assert_eq!(view["brief"]["title"], "Reconciled brief");
        assert_eq!(view["brief"]["revision"], next_revision + 1);
    }

    let other = private_tempdir();
    text(&peer.run_in(
        other.path(),
        &[
            "here",
            "--local",
            "--channel",
            "unrelated",
            "--agent",
            "local",
            "--yes",
        ],
        "",
    ));
    let refused = peer.run_in(
        other.path(),
        &[
            "run",
            env!("CARGO_BIN_EXE_postquay"),
            "agent",
            "memory",
            "shared",
            "--task",
            task,
            "--json",
        ],
        "",
    );
    assert_eq!(error_code(&refused), "unsupported");

    let last_confirmed = owner.agent(&["memory", "shared", "--task", task], "");
    assert!(last_confirmed.to_string().contains("disconnected device"));
    proxy.go_offline();
    let held_id = Uuid::new_v4().to_string();
    let later = json!({
        "operation_id": held_id, "task_id": task, "kind": "progress",
        "text": "Update awaiting a matching server history",
    });
    owner.agent(&["memory", "shared-append", "--stdin"], &later.to_string());
    text(&owner.run(&["service", "stop"]));
    let previous_address = server.address;
    let database = server.database();
    let (status, stderr, directory) = server.stop_keep_directory();
    assert!(status.is_some_and(|status| status.success()), "{stderr}");
    std::fs::copy(&backup_file, database).expect("restore the older server snapshot");
    let restored = TestServer::start(&directory.path().join("server.toml"), directory);
    assert_eq!(restored.address, previous_address);
    proxy.clear_requests();
    proxy.go_online();
    let _after_restore = support::agent::start(owner.home.path());
    support::agent::wait_ready(owner.home.path());
    // The older snapshot predates the refresh credential issued at the last
    // restart. Re-authorise this same device and profile before checking replay.
    wait(
        "restored server did not ask for re-authorisation",
        &mut || profiles(&owner)[0]["observed_state"] == "reauth_required",
    );
    let before = profiles(&owner);
    let invite = invite_link(&origin, "sam");
    let proxied_invite = format!(
        "http://{}/join/{}",
        proxy.address(),
        invite.rsplit('/').next().expect("invite code")
    );
    text(&owner.run(&["connect", &proxied_invite, "--yes"]));
    let after = profiles(&owner);
    assert_eq!(after.len(), 1);
    assert_eq!(after[0]["profile_id"], before[0]["profile_id"]);
    let held_state = || {
        support::server::open_db(owner.home.path().join("journal.sqlite"))
            .query_row(
                "SELECT state, COALESCE(reason, '')
                 FROM shared_task_outbox WHERE operation_id = ?1",
                [&held_id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .expect("held operation")
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !matches!(held_state().0.as_str(), "held" | "synced") {
        assert!(
            std::time::Instant::now() < deadline,
            "restore state: {:?}; profiles: {:?}; requests: {:?}",
            held_state(),
            profiles(&owner)
                .iter()
                .map(|p| (&p["observed_state"], &p["last_error"]))
                .collect::<Vec<_>>(),
            proxy
                .requests()
                .iter()
                .rev()
                .take(15)
                .map(|request| request.split('?').next().unwrap_or_default())
                .collect::<Vec<_>>()
        );
        std::thread::sleep(std::time::Duration::from_millis(30));
    }
    assert_eq!(held_state(), ("held".into(), "server_regression".into()));
    let stale_view = owner.run(&[
        "run",
        env!("CARGO_BIN_EXE_postquay"),
        "agent",
        "memory",
        "shared",
        "--task",
        task,
        "--json",
    ]);
    assert_eq!(error_code(&stale_view), "server_regression");
    let fresh_view = shared_brief(&owner);
    assert_eq!(fresh_view["brief"]["title"], "Confirmed brief");
    assert!(
        fresh_view["local_updates"]
            .as_array()
            .unwrap()
            .iter()
            .any(|update| {
                update["operation_id"] == held_id && update["reason"] == "server_regression"
            })
    );
    assert_eq!(
        restored
            .open_db()
            .query_row(
                "SELECT count(*) FROM shared_task_events WHERE source_event_id = ?1",
                [&held_id],
                |row| row.get::<_, i64>(0),
            )
            .expect("restored server history"),
        0
    );
    assert_eq!(
        manage(json!({"task_id": task, "action": "archive"}))["data"]["archived"],
        true
    );
    let retirement = manage(json!({"task_id": task, "action": "preview"}));
    let retired = manage(json!({
        "task_id": task, "action": "retire", "preview": retirement["data"]["preview"],
        "confirm": "RETIRE",
    }));
    assert_eq!(retired["data"]["retired"], true, "{retired}");
    let devices = retired["data"]["devices"]
        .as_array()
        .expect("cleanup devices");
    assert_eq!(devices.len(), 2);
    assert!(
        devices
            .iter()
            .all(|device| device["confirmed_at"].is_null())
    );
    let peer_view = peer.agent(&["memory", "shared", "--task", task], "");
    assert_eq!(peer_view["sync_state"], "retired", "{peer_view}");
    assert_eq!(peer_view["events"], json!([]));
    wait(
        "both devices did not acknowledge the retirement",
        &mut || {
            restored
                .open_db()
                .query_row(
                    "SELECT count(*) FROM shared_task_cleanup_receipts WHERE task_id = ?1",
                    [task],
                    |row| row.get::<_, i64>(0),
                )
                .expect("cleanup receipts")
                == 2
        },
    );
}

#[test]
fn two_computers_replay_a_review_request_and_report_a_missing_commit() {
    use serde_json::json;
    use uuid::Uuid;

    if !inside_disposable_keyring(
        "two_computers_replay_a_review_request_and_report_a_missing_commit",
    ) {
        return;
    }
    unlock_keyring();
    let (server, origin) = start_server();
    let config = server
        .directory
        .as_ref()
        .unwrap()
        .path()
        .join("server.toml");
    server.pin_origin_as(&config, &origin);
    let proxy = support::proxy::DroppingProxy::start(server.address, 0);
    let invite = invite_link(&origin, "sam");
    let proxied_invite = format!(
        "http://{}/join/{}",
        proxy.address(),
        invite.rsplit('/').next().unwrap(),
    );
    let owner = Computer::new();
    let reviewer = Computer::new();
    text(&owner.run(&["connect", &proxied_invite, "--yes"]));
    text(&owner.run(&[
        "here",
        "--channel",
        "revision-review",
        "--agent",
        "builder",
        "--yes",
    ]));
    text(&reviewer.run(&["connect", &invite_link(&origin, "maya"), "--yes"]));
    text(&reviewer.run(&[
        "here",
        "--channel",
        "revision-review",
        "--agent",
        "reviewer",
        "--yes",
    ]));
    let send = |input: &Value| {
        owner.run_in(
            owner.folder.path(),
            &[
                "run",
                env!("CARGO_BIN_EXE_postquay"),
                "agent",
                "review",
                "request",
                "--stdin",
                "--json",
            ],
            &input.to_string(),
        )
    };
    let input = json!({
        "operation_id":Uuid::new_v4().to_string(), "reviewer": "reviewer",
        "target":{"repository":"synthetic","base":"a".repeat(40),"head":"b".repeat(40),"scope":"Review the specified change"},
    });
    let db = support::server::open_db(
        server
            .directory
            .as_ref()
            .unwrap()
            .path()
            .join("server.sqlite3"),
    );
    db.execute_batch(
        "CREATE TRIGGER refuse_review_notice BEFORE INSERT ON messages
         WHEN NEW.subject LIKE 'Review requested %'
         BEGIN SELECT RAISE(ABORT, 'injected notice failure'); END;",
    )
    .expect("install notice write failure");
    assert!(!send(&input).status.success());
    for table in ["review_threads", "review_passes", "review_receipts"] {
        let count: i64 = db
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .expect("check rollback");
        assert_eq!(count, 0, "{table}");
    }
    db.execute_batch("DROP TRIGGER refuse_review_notice")
        .expect("restore notice writes");
    proxy.drop_next_review_response();
    let lost = send(&input);
    assert!(!lost.status.success(), "{lost:?}");
    let lost = support::agent::envelope(&lost);
    assert_eq!(lost["error"]["code"], "uncertain_outcome");
    assert_eq!(lost["error"]["operation_id"], input["operation_id"]);
    let receipt: Value = serde_json::from_str(&text(&send(&input))).expect("receipt");
    assert_eq!(receipt["data"]["replayed"], true);
    let replay: Value = serde_json::from_str(&text(&send(&input))).expect("replay");
    let id = receipt["data"]["review_id"].as_str().unwrap();
    assert_eq!(replay["data"]["review_id"], id);
    assert_eq!(replay["data"]["thread_id"], receipt["data"]["thread_id"]);
    assert_eq!(replay["data"]["replayed"], true);
    let mut different = input;
    different["target"]["working_tree"] = json!({});
    assert!(!send(&different).status.success());
    let fixture = private_tempdir();
    let git = fixture.path().join("git");
    fs::write(
        &git,
        "#!/bin/sh\nprintf '%s\\n' looked > \"$PQ_REVIEW_GIT_MARKER\"\nexit 1\n",
    )
    .expect("synthetic missing Git object");
    fs::set_permissions(&git, fs::Permissions::from_mode(0o700)).expect("executable Git");
    let marker = fixture.path().join("probe");
    let view = reviewer.run(&[
        "run",
        "sh",
        "-c",
        r#"export PATH="$1:$PATH" PQ_REVIEW_GIT_MARKER="$2"
exec "$3" agent review show --id "$4" --json"#,
        "review-fixture",
        fixture.path().to_str().unwrap(),
        marker.to_str().unwrap(),
        env!("CARGO_BIN_EXE_postquay"),
        id,
    ]);
    let view: Value = serde_json::from_str(&text(&view)).expect("review");
    assert_eq!(fs::read_to_string(marker).unwrap().trim(), "looked");
    assert_eq!(view["data"]["target_state"], "target_unavailable");
    assert_eq!(view["data"]["target"]["revision"]["head"], "b".repeat(40));
    assert!(view["data"]["verdict"].is_null());
    let count: i64 = support::server::open_db(
        server
            .directory
            .as_ref()
            .unwrap()
            .path()
            .join("server.sqlite3"),
    )
    .query_row(
        "SELECT count(*) FROM review_threads WHERE review_id = ?1",
        [id],
        |row| row.get(0),
    )
    .expect("row count");
    assert_eq!(count, 1);
    let mutation = |computer: &Computer, verb: &str, review: &str, pass: i64, action: Value| {
        let view = computer.agent(
            &[
                "review",
                "show",
                "--id",
                review,
                "--pass",
                &pass.to_string(),
            ],
            "",
        );
        assert!(view["pass_id"].is_string());
        let input = json!({
            "operation_id":Uuid::new_v4().to_string(), "review_id":review, "pass":pass,
            "pass_id":view["pass_id"], "action":action,
        });
        computer.agent(&["review", verb, "--stdin"], &input.to_string())
    };
    mutation(
        &reviewer,
        "block",
        id,
        1,
        json!({
            "reason":"The requested Git objects are unavailable in this checkout.",
        }),
    );
    let blocked = reviewer.agent(&["review", "list"], "");
    assert_eq!(blocked["reviews"][0]["review_id"], id);
    assert_eq!(blocked["reviews"][0]["status"], "blocked");
    let git = |folder: &Path, args: &[&str]| {
        let mut command = fixture_git::fixture(folder);
        command
            .args([
                "-c",
                "user.name=Synthetic",
                "-c",
                "user.email=synthetic@example.invalid",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args);
        text(&command.output().expect("local Git"))
    };
    for computer in [&owner, &reviewer] {
        git(computer.folder.path(), &["init", "--quiet", "--template="]);
    }
    let commit = |title: &str| {
        std::fs::write(owner.folder.path().join("change.txt"), title).expect("fixture change");
        git(owner.folder.path(), &["add", "change.txt"]);
        git(owner.folder.path(), &["commit", "--quiet", "-m", title]);
        git(owner.folder.path(), &["rev-parse", "HEAD"])
            .trim()
            .to_owned()
    };
    let base = commit("Initial commit");
    let head = commit("Candidate change");
    let fetch = |revision: &str| {
        git(
            reviewer.folder.path(),
            &[
                "fetch",
                "--quiet",
                owner.folder.path().to_str().unwrap(),
                revision,
            ],
        );
    };
    fetch(&head);
    let target = |head: &str| json!({"repository":"synthetic","base":base,"head":head,"scope":"Review the selected change"});
    let request = json!({
        "operation_id":Uuid::new_v4().to_string(),"reviewer":"reviewer","target":target(&head),
    });
    let opened = owner.agent(&["review", "request", "--stdin"], &request.to_string());
    let id = opened["review_id"].as_str().unwrap();
    let finding = mutation(
        &reviewer,
        "finding",
        id,
        1,
        json!({
            "summary":"Improve the change", "path":"change.txt","line":1,"side":"head",
        }),
    );
    mutation(
        &reviewer,
        "verdict",
        id,
        1,
        json!({
            "head":head,"result":"changes_requested","evidence":"Reviewed revision A.",
        }),
    );
    let fixed = commit("Verified change");
    fetch(&fixed);
    let pass_two = mutation(&owner, "rerequest", id, 1, json!({"target":target(&fixed)}));
    assert_eq!(pass_two["pass"], 2);
    assert_eq!(pass_two["thread_id"], opened["thread_id"]);
    mutation(
        &reviewer,
        "assess",
        id,
        2,
        json!({
            "finding_id":finding["finding_id"],"state":"verified","evidence":"Checked the fixed content.",
        }),
    );
    mutation(
        &reviewer,
        "verdict",
        id,
        2,
        json!({
            "head":fixed,"result":"clean","evidence":"Reviewed revision B.",
        }),
    );
    let active = reviewer.agent(&["review", "show", "--id", id], "");
    assert_eq!(active["verdict"]["head"], fixed);
    assert_eq!(active["findings"][0]["state"], "verified");
    let historical = reviewer.agent(&["review", "show", "--id", id, "--pass", "1"], "");
    assert_eq!(historical["verdict"]["head"], head);
    assert_eq!(historical["verdict"]["result"], "changes_requested");
    let queue = reviewer.agent(&["review", "list"], "");
    let rows = queue["reviews"].as_array().unwrap();
    assert_eq!(rows.iter().filter(|row| row["review_id"] == id).count(), 1);
    assert!(
        rows.iter()
            .any(|row| row["review_id"] == id && row["status"] == "clean" && row["head"] == fixed)
    );
    let export = reviewer.run(&["review", "export", "--id", id, "--pass", "2"]);
    let markdown = text(&export);
    assert!(markdown.contains(&format!("Head `{fixed}`")));
    assert!(markdown.contains("Reviewed revision B."));
    let database = support::server::open_db(
        server
            .directory
            .as_ref()
            .unwrap()
            .path()
            .join("server.sqlite3"),
    );
    let verdicts: Vec<String> = database
        .prepare(
            "SELECT json_extract(event_json, '$.head') FROM review_events
         WHERE review_id = ?1 AND event_kind = 'verdict' ORDER BY pass",
        )
        .unwrap()
        .query_map([id], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(verdicts, [head, fixed]);
    let answer = reviewer.agent(
        &["reply", "--stdin"],
        &json!({
            "operation_id":Uuid::new_v4().to_string(),"parent_id":opened["thread_id"],
            "kind":"answer","body":"The ordinary conversation is settled.",
        })
        .to_string(),
    );
    owner.agent(&["resolve","--stdin"], &json!({
        "operation_id":Uuid::new_v4().to_string(),"parent_id":answer["message_id"],"body":"Closing the conversation.",
    }).to_string());
    let again = json!({
        "operation_id":Uuid::new_v4().to_string(),"review_id":id,"pass":2,"pass_id":active["pass_id"],"action":{"target":target(&verdicts[1])},
    }).to_string();
    let third = owner.agent(&["review", "rerequest", "--stdin"], &again);
    assert_eq!(third["pass"], 3);
    assert_ne!(third["thread_id"], opened["thread_id"]);
    let repeated = owner.agent(&["review", "rerequest", "--stdin"], &again);
    assert_eq!(repeated["thread_id"], third["thread_id"]);
    assert_eq!(
        reviewer.agent(&["review", "show", "--id", id], "")["thread_id"],
        third["thread_id"]
    );
    let profile = profiles(&reviewer)[0]["name"].as_str().unwrap().to_owned();
    text(&reviewer.run(&[
        "channel",
        "account-leave",
        "--profile",
        &profile,
        "--channel",
        "revision-review",
        "--yes",
    ]));
    let withdrawn = reviewer.run(&[
        "run",
        env!("CARGO_BIN_EXE_postquay"),
        "agent",
        "review",
        "show",
        "--id",
        id,
        "--json",
    ]);
    assert!(!withdrawn.status.success(), "{withdrawn:?}");
    assert!(!String::from_utf8_lossy(&withdrawn.stdout).contains("Reviewed revision B."));
}

#[test]
fn fleet_projects_isolate_overlapping_roles_and_survive_restarts() {
    if !inside_disposable_keyring("fleet_projects_isolate_overlapping_roles_and_survive_restarts") {
        return;
    }
    unlock_keyring();
    let (server, _) = start_server();
    let config = server
        .directory
        .as_ref()
        .unwrap()
        .path()
        .join("server.toml");
    let origin = server.pin_origin(&config);
    let admin = Computer::new();
    let member = Computer::new();
    text(&admin.run(&["connect", &invite_link(&origin, "sam"), "--yes"]));
    text(&member.run(&["connect", &invite_link(&origin, "maya"), "--yes"]));

    let teams = private_tempdir();
    for (project, branch) in [
        ("app-fleet", "synthetic-app"),
        ("infra-fleet", "synthetic-infra"),
    ] {
        text(&admin.run(&["project", "create", project, "--agent", "operator"]));
        assert_eq!(
            error_code(&member.run(&["fleet", "--project", project, "--json"])),
            "not_found",
        );
        for (role, harness) in [("infra", "codex"), ("build", "claude-code")] {
            let repo = teams.path().join(format!("{project}-{role}"));
            fs::create_dir(&repo).unwrap();
            let git = Command::new("git")
                .args(["init", "--initial-branch", branch, "--quiet"])
                .current_dir(&repo)
                .status()
                .unwrap();
            assert!(git.success());
            text(&admin.run_in(
                &repo,
                &[
                    "here",
                    "--project",
                    project,
                    "--role",
                    role,
                    "--harness",
                    harness,
                    "--yes",
                ],
                "",
            ));
        }
    }

    let read = |computer: &Computer, cwd: &Path, args: &[&str]| -> Value {
        serde_json::from_str::<Value>(&text(&computer.run_in(cwd, args, ""))).unwrap()["data"]
            .clone()
    };
    let alpha_repo = teams.path().join("app-fleet-infra");
    let before = read(&admin, &alpha_repo, &["fleet", "--json"]);
    let beta = read(
        &admin,
        admin.folder.path(),
        &["fleet", "--project", "infra-fleet", "--json"],
    );
    assert_ne!(before["project_id"], beta["project_id"]);
    assert_eq!(before["roles"].as_array().unwrap().len(), 2);
    assert_eq!(beta["roles"].as_array().unwrap().len(), 2);
    for (index, role, harness, program) in [
        (0, "build", "claude-code", "claude"),
        (1, "infra", "codex", "codex"),
    ] {
        let item = &before["roles"][index];
        assert_eq!(item["role"], role);
        assert_eq!(item["harness"], harness);
        assert_eq!(item["repo"], format!("app-fleet-{role}"));
        assert_eq!(item["branch"], "synthetic-app");
        assert_eq!(item["resume_command"], format!("postquay run {program}"));
        assert!(
            item["machine_name"]
                .as_str()
                .is_some_and(|name| !name.is_empty())
        );
        assert_eq!(beta["roles"][index]["role"], role);
        assert_eq!(beta["roles"][index]["branch"], "synthetic-infra");
    }

    let member_id: String = server
        .open_db()
        .query_row(
            "SELECT account_id FROM accounts WHERE subject = 'maya'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    text(&admin.run(&["project", "grant", "app-fleet", &member_id]));
    assert_eq!(
        read(
            &member,
            member.folder.path(),
            &["fleet", "--project", "app-fleet", "--json"]
        )["roles"],
        before["roles"]
    );
    assert_eq!(
        error_code(&member.run(&[
            "here",
            "--project",
            "infra-fleet",
            "--role",
            "infra",
            "--harness",
            "codex",
            "--yes"
        ])),
        "not_found"
    );
    assert_eq!(
        error_code(&member.run(&[
            "here",
            "--project",
            "app-fleet",
            "--role",
            "infra",
            "--harness",
            "codex",
            "--yes"
        ])),
        "role_held"
    );

    let server = server.restart();
    text(&admin.run(&["service", "stop"]));
    let refreshed = read(&admin, &alpha_repo, &["fleet", "--json"]);
    assert_eq!(refreshed["stale"], false);
    assert_eq!(refreshed["roles"], before["roles"]);

    let (status, _, _data) = server.stop_keep_directory();
    assert!(status.is_some_and(|status| status.success()));
    text(&admin.run(&["service", "stop"]));
    let cached = read(&admin, &alpha_repo, &["fleet", "--json"]);
    assert_eq!(cached["stale"], true);
    assert_eq!(cached["checked_at"], refreshed["checked_at"]);
    assert_eq!(cached["roles"], refreshed["roles"]);
}

#[test]
fn coordinator_conversation_recovers_offline_requests_after_promotion() {
    use serde_json::json;

    if !inside_disposable_keyring(
        "coordinator_conversation_recovers_offline_requests_after_promotion",
    ) {
        return;
    }
    unlock_keyring();
    let (server, _) = start_server();
    let config = server
        .directory
        .as_ref()
        .unwrap()
        .path()
        .join("server.toml");
    let origin = server.pin_origin(&config);
    let server = server.restart();
    let http = support::server::agent();
    let login = |who: &str| {
        let response = http
            .post(&format!("{origin}/web/api/join/password"))
            .set("origin", &origin)
            .send_json(json!({
                "code":support::server::invite(server.address, who, None),
                "password":"synthetic coordinator conversation password",
            }))
            .unwrap();
        assert_eq!(response.status(), 204);
        let cookies = response
            .all("set-cookie")
            .into_iter()
            .map(|line| line.split(';').next().unwrap())
            .collect::<Vec<_>>();
        let csrf = cookies
            .iter()
            .find_map(|cookie| cookie.strip_prefix("postquay-csrf="))
            .expect("csrf cookie")
            .to_owned();
        (cookies.join("; "), csrf)
    };
    let (cookie, csrf) = login("sam");
    let (viewer, _) = login("maya");
    let former = Computer::new();
    let successor = Computer::new();
    for (home, who) in [(&former, "sam"), (&successor, "maya")] {
        text(&home.run(&["connect", &invite_link(&origin, who), "--yes"]));
    }
    text(&former.run(&["project", "create", "roles-chat", "--agent", "lead"]));
    let account: String = server
        .open_db()
        .query_row(
            "SELECT account_id FROM accounts WHERE subject = 'maya'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    text(&former.run(&["project", "grant", "roles-chat", &account]));
    for (home, role) in [(&former, "lead"), (&successor, "deputy")] {
        text(&home.run(&[
            "here",
            "--project",
            "roles-chat",
            "--role",
            role,
            "--harness",
            "codex",
            "--yes",
        ]));
    }
    text(&former.run(&[
        "coordinator",
        "configure",
        "lead",
        "--project",
        "roles-chat",
        "--deputies",
        "deputy",
    ]));
    let endpoint = format!("{origin}/web/api/fleet/roles-chat/conversation");
    let send = |request: &Value| {
        http.post(&endpoint)
            .set("origin", &origin)
            .set("cookie", &cookie)
            .set("x-postquay-csrf", &csrf)
            .send_json(request.clone())
            .map_err(Box::new)
    };
    let read = || -> Value {
        http.get(&endpoint)
            .set("cookie", &cookie)
            .call()
            .unwrap()
            .into_json()
            .unwrap()
    };
    assert!(http.get(&endpoint).set("cookie", &viewer).call().is_err());
    let db = server.open_db();
    let admin_account: String = db
        .query_row(
            "SELECT account_id FROM accounts WHERE subject = 'sam'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    db.execute(
        "UPDATE web_sessions SET strong = 0 WHERE account_id = ?1",
        [&admin_account],
    )
    .unwrap();
    assert!(http.get(&endpoint).set("cookie", &cookie).call().is_err());
    db.execute(
        "UPDATE web_sessions SET strong = 1 WHERE account_id = ?1",
        [&admin_account],
    )
    .unwrap();
    let operation = || uuid::Uuid::new_v4().to_string();
    let payload = |question: &str| {
        json!({
            "operation_id":operation(), "subject":"Fixture status", "body":question,
        })
    };
    let first = payload("What has the fixture checked?");
    drop(send(&first).unwrap());
    let retried: Value = send(&first).unwrap().into_json().unwrap();
    assert_eq!(retried["replayed"], true);
    assert_eq!(read()["requests"].as_array().unwrap().len(), 1);
    let inbox = former.agent(&["coordinator", "inbox"], "");
    assert_eq!(
        inbox,
        former.memory_tool("postquay_coordinator", json!({"action":"inbox"}))
    );
    let old_revision = inbox["coordinator_revision"].as_i64().unwrap();
    let first_id = retried["request"]["request_id"].as_str().unwrap();
    let acknowledgement = operation();
    let response = json!({
        "action":"ack","conversation_request":first_id, "operation_id":acknowledgement,
        "coordinator_revision":old_revision,
    });
    let acknowledged = former.agent(
        &["coordinator", "respond", "--stdin"],
        &response.to_string(),
    );
    assert_eq!(acknowledged["request"]["state"], "acknowledged");
    assert_eq!(
        acknowledged["request"]["acknowledged"]["author"]["role"],
        "lead"
    );
    let other = format!("{origin}/web/api/fleet/other-chat/conversation");
    text(&former.run(&["project", "create", "other-chat", "--agent", "other-lead"]));
    let other_history: Value = http
        .get(&other)
        .set("cookie", &cookie)
        .call()
        .unwrap()
        .into_json()
        .unwrap();
    assert!(other_history["requests"].as_array().unwrap().is_empty());
    assert_ne!(other_history["conversation_id"], retried["conversation_id"]);
    let refused = payload(&format!("AKIA{}", "T".repeat(16)));
    assert!(send(&refused).is_err());
    assert_eq!(read()["requests"].as_array().unwrap().len(), 1);
    let old_reply = json!({
        "action":"reply","conversation_request":first_id, "operation_id":operation(),
        "coordinator_revision":old_revision, "body":"The first fixture passed.",
    });
    let replied = former.agent(
        &["coordinator", "respond", "--stdin"],
        &old_reply.to_string(),
    );
    assert_eq!(replied["request"]["reply"]["author"]["role"], "lead");

    db.execute(
        "UPDATE role_leases SET last_heartbeat_utc = '2000-01-01T00:00:00Z'
                 WHERE role_name = 'lead'",
        [],
    )
    .unwrap();
    text(&successor.run(&["role", "check", "--json"]));
    let pending = payload("What is still blocked?");
    let saved: Value = send(&pending).unwrap().into_json().unwrap();
    let second_id = saved["request"]["request_id"].as_str().unwrap();
    assert_eq!(saved["request"]["state"], "saved");
    text(&former.run(&[
        "coordinator",
        "grant",
        "deputy",
        "--project",
        "roles-chat",
        "--json",
    ]));
    let inherited = successor.agent(&["coordinator", "inbox"], "");
    assert_eq!(inherited["conversation_id"], retried["conversation_id"]);
    assert_eq!(inherited["requests"].as_array().unwrap().len(), 1);
    assert_eq!(inherited["requests"][0]["request_id"], second_id);
    let reply = json!({
        "action":"reply","conversation_request":second_id,"operation_id":operation(),
        "coordinator_revision":inherited["coordinator_revision"],"body":"The successor checked the fixture.",
    });
    let stale = former.run_in(
        former.folder.path(),
        &[
            "run",
            env!("CARGO_BIN_EXE_postquay"),
            "agent",
            "coordinator",
            "respond",
            "--stdin",
            "--json",
        ],
        &reply.to_string(),
    );
    assert!(
        ["lease_revoked", "not_coordinator"].contains(&error_code(&stale).as_str()),
        "{stale:?}"
    );
    let mut stale_ack = reply.clone();
    stale_ack["action"] = json!("ack");
    stale_ack.as_object_mut().unwrap().remove("body");
    let stale = former.run_in(
        former.folder.path(),
        &[
            "run",
            env!("CARGO_BIN_EXE_postquay"),
            "agent",
            "coordinator",
            "respond",
            "--stdin",
            "--json",
        ],
        &stale_ack.to_string(),
    );
    assert!(
        ["lease_revoked", "not_coordinator"].contains(&error_code(&stale).as_str()),
        "{stale:?}"
    );
    let recorded = successor.agent(&["coordinator", "respond", "--stdin"], &reply.to_string());
    assert_eq!(recorded["request"]["reply"]["author"]["role"], "deputy");
    assert_eq!(
        recorded["request"]["reply"]["author"]["account_id"],
        account
    );
    assert_eq!(
        successor.agent(&["coordinator", "respond", "--stdin"], &reply.to_string())["replayed"],
        true
    );
    let history = read();
    assert_eq!(history["requests"].as_array().unwrap().len(), 2);
    assert!(history.to_string().contains("The first fixture passed."));
    assert!(
        history
            .to_string()
            .contains("The successor checked the fixture.")
    );

    db.execute(
        "UPDATE channels SET state = 'archived' WHERE name = 'roles-chat'",
        [],
    )
    .unwrap();
    assert!(send(&payload("Archived call.")).is_err());
    assert_eq!(read()["requests"].as_array().unwrap().len(), 2);
    db.execute(
        "UPDATE channels SET state = 'open' WHERE name = 'roles-chat'",
        [],
    )
    .unwrap();
    let channel: String = db
        .query_row(
            "SELECT channel_id FROM channels WHERE name = 'roles-chat'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    db.execute("INSERT INTO retention_policies
        (channel_id, org_id, enabled, min_age_seconds, max_batch_threads, max_batch_bytes,
         interval_seconds, granted_by_account_id, granted_at, expires_at, next_due_at, updated_at)
        SELECT channel_id, org_id, 1, 86400, 10, 100000, 3600, created_by,
         '2020-01-01T00:00:00Z', '2099-01-01T00:00:00Z', '2020-01-01T00:00:00Z', '2020-01-01T00:00:00Z'
         FROM channels WHERE channel_id = ?1", [&channel]).unwrap();
    db.execute("UPDATE fleet_coordinator_requests SET created_at = '2020-01-01T00:00:00Z' WHERE request_id = ?1", [first_id]).unwrap();
    db.execute("UPDATE fleet_coordinator_actions SET created_at = '2020-01-01T00:00:00Z' WHERE request_id = ?1", [first_id]).unwrap();
    let _restarted = server.restart();
    wait_for_fixture(|| {
        let view = read();
        view["requests"]
            .as_array()
            .is_some_and(|requests| requests.len() == 1)
    });
    assert!(
        send(&first).is_err(),
        "a retired retry must not restore the body"
    );
    let stored: (String, bool) = db.query_row(
        "SELECT body, retired_at IS NOT NULL FROM fleet_coordinator_requests WHERE request_id = ?1",
        [first_id], |row| Ok((row.get(0)?, row.get(1)?)),
    ).unwrap();
    db.execute(
        "UPDATE web_sessions SET revoked_at = '2020-01-01T00:00:00Z' WHERE account_id = ?1",
        [&admin_account],
    )
    .unwrap();
    assert!(http.get(&endpoint).set("cookie", &cookie).call().is_err());
    assert_eq!(stored, (String::new(), true));
}

#[test]
fn fleet_broker_routes_a_worker_question_through_the_successor() {
    use serde_json::json;

    if !inside_disposable_keyring("fleet_broker_routes_a_worker_question_through_the_successor") {
        return;
    }
    unlock_keyring();
    let started = std::time::Instant::now();
    let (server, _) = start_server();
    let config = server
        .directory
        .as_ref()
        .unwrap()
        .path()
        .join("server.toml");
    let origin = server.pin_origin(&config);
    let server = server.restart();
    let browser = support::server::agent();
    let sign_in = browser
        .post(&format!("{origin}/web/api/join/password"))
        .set("origin", &origin)
        .send_json(json!({
            "code":support::server::invite(server.address, "sam", None),
            "password":"synthetic shared rehearsal password",
        }))
        .unwrap();
    let cookies = sign_in
        .all("set-cookie")
        .into_iter()
        .map(|line| line.split(';').next().unwrap())
        .collect::<Vec<_>>();
    let csrf = cookies
        .iter()
        .find_map(|cookie| cookie.strip_prefix("postquay-csrf="))
        .unwrap();
    let cookie_header = cookies.join("; ");
    let lead = Computer::new();
    let api = Computer::new();
    let web = Computer::new();
    let deputy = Computer::new();
    for (home, who) in [
        (&lead, "sam"),
        (&api, "maya"),
        (&web, "lee"),
        (&deputy, "sam"),
    ] {
        text(&home.run(&["connect", &invite_link(&origin, who), "--yes"]));
    }
    let project = "broker-fixture";
    let endpoint = |route: &str| format!("{origin}/web/api/fleet/{project}/{route}");
    let post = |route: &str, body: Value| -> Value {
        browser
            .post(&endpoint(route))
            .set("origin", &origin)
            .set("cookie", &cookie_header)
            .set("x-postquay-csrf", csrf)
            .send_json(body)
            .unwrap()
            .into_json()
            .unwrap()
    };
    let read_chat = || -> Value {
        browser
            .get(&endpoint("conversation"))
            .set("cookie", &cookie_header)
            .call()
            .unwrap()
            .into_json()
            .unwrap()
    };
    text(&lead.run(&["project", "create", project, "--agent", "lead"]));
    let db = server.open_db();
    for who in ["maya", "lee"] {
        let id: String = db
            .query_row(
                "SELECT account_id FROM accounts WHERE subject = ?1",
                [who],
                |row| row.get(0),
            )
            .unwrap();
        text(&lead.run(&["project", "grant", project, &id]));
    }
    for (home, role) in [
        (&lead, "lead"),
        (&deputy, "deputy"),
        (&api, "api"),
        (&web, "web"),
    ] {
        text(&home.run(&[
            "here",
            "--project",
            project,
            "--role",
            role,
            "--harness",
            "codex",
            "--yes",
        ]));
    }
    text(&lead.run(&[
        "coordinator",
        "configure",
        "lead",
        "--project",
        project,
        "--deputies",
        "deputy",
    ]));
    let op = || uuid::Uuid::new_v4().to_string();
    let (failed, direct) = api.mcp_tool(
        "postquay_send",
        json!({
            "operation_id":op(), "kind":"question", "to":"web", "body":"Direct worker question.",
        }),
    );
    assert!(failed, "{direct}");
    assert_eq!(direct["code"], "coordinator_required", "{direct}");

    text(&lead.run(&["topic", "create", "fixture-topic", "--project", project]));
    let (failed, topical) = api.mcp_tool("postquay_send", json!({
        "operation_id":op(),"kind":"status","topic":"fixture-topic","body":"Direct worker topic notice.",
        "mentions":["web"],
    }));
    assert!(failed, "{topical}");
    assert_eq!(topical["code"], "coordinator_required", "{topical}");

    db.execute("UPDATE role_leases SET last_heartbeat_utc = '2000-01-01T00:00:00Z' WHERE role_name = 'lead'", []).unwrap();
    let status = json!({
        "operation_id":op(),"subject":"Project status","body":"What is still blocked in the synthetic project?",
    });
    drop(post("conversation", status.clone()));
    let saved_status = post("conversation", status);
    assert_eq!(saved_status["replayed"], true);
    assert_eq!(saved_status["request"]["state"], "saved");
    assert_eq!(read_chat()["requests"].as_array().unwrap().len(), 1);
    let ask = json!({
        "action":"ask","operation_id":op(),"body":"Please ask the web role about the synthetic response shape.","role":"web",
    });
    let saved = api.memory_tool("postquay_broker", ask.clone());
    assert!(saved["request"]["broker_id"].is_string());
    assert_eq!(api.memory_tool("postquay_broker", ask)["replayed"], true);
    assert!(
        web.agent(&["broker", "inbox"], "")["requests"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    text(&lead.run(&[
        "coordinator",
        "grant",
        "deputy",
        "--project",
        project,
        "--json",
    ]));
    let inbox = deputy.agent(&["broker", "inbox"], "");
    let status_inbox = deputy.agent(&["coordinator", "inbox"], "");
    assert_eq!(
        status_inbox["requests"][0]["request_id"],
        saved_status["request"]["request_id"]
    );
    let status_action = |action| {
        json!({
            "action":action,"conversation_request":saved_status["request"]["request_id"],
            "coordinator_revision":status_inbox["coordinator_revision"],"operation_id":op(),
        })
    };
    deputy.memory_tool("postquay_coordinator", status_action("ack"));
    assert_eq!(read_chat()["requests"][0]["state"], "acknowledged");
    let mut reply_status = status_action("reply");
    reply_status["body"] = json!("The response shape is awaiting the web role.");
    deputy.memory_tool("postquay_coordinator", reply_status);
    assert_eq!(
        read_chat()["requests"][0]["reply"]["author"]["role"],
        "deputy"
    );
    let id = &saved["request"]["broker_id"];
    assert_eq!(inbox["requests"][0]["broker_id"], *id);
    let forward = json!({
        "action":"forward","broker_id":id,"operation_id":op(),"role":"web",
        "coordinator_revision":inbox["coordinator_revision"], "body":"Which synthetic response shape is final?",
    });
    let (failed, stale) = lead.mcp_tool("postquay_broker", forward.clone());
    assert!(failed, "{stale}");
    assert!(
        ["lease_revoked", "not_coordinator"].contains(&stale["code"].as_str().unwrap()),
        "{stale}"
    );
    let sent = deputy.memory_tool("postquay_broker", forward);
    assert_eq!(sent["request"]["forward"]["author"]["role"], "deputy");
    let web_inbox = web.agent(&["broker", "inbox"], "");
    assert_eq!(web_inbox["requests"][0]["requester"]["role"], "api");
    assert!(web_inbox["requests"][0]["body"].is_null());
    let answer = json!({
        "action":"answer","broker_id":id,"operation_id":op(),"body":"The exact synthetic shape is approved for this fixture.",
    });
    let answered = web.memory_tool("postquay_broker", answer);
    assert_eq!(answered["request"]["answer"]["author"]["role"], "web");
    assert!(api.agent(&["broker", "inbox"], "")["requests"][0]["answer"].is_null());
    let relay = json!({
        "action":"relay","broker_id":id,"operation_id":op(),"coordinator_revision":inbox["coordinator_revision"],
        "body":"The web role verified the synthetic response shape.",
    });
    deputy.memory_tool("postquay_broker", relay.clone());
    assert_eq!(
        deputy.memory_tool("postquay_broker", relay)["replayed"],
        true
    );
    let finished = api.agent(&["broker", "inbox"], "");
    assert_eq!(finished["requests"][0]["answer_author"]["role"], "web");
    assert_eq!(finished["requests"][0]["relay"]["author"]["role"], "deputy");
    assert_eq!(
        finished["requests"][0]["relay"]["body"],
        "The web role verified the synthetic response shape."
    );
    assert_eq!(
        db.query_row("SELECT count(*) FROM fleet_broker_steps", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        3
    );

    let head = "b".repeat(40);
    let review = api.agent(&["review", "request", "--stdin"], &json!({
        "operation_id":op(), "reviewer":"web",
        "target":{"repository":"synthetic","base":"a".repeat(40),"head":head,"scope":"Check the fixture."},
    }).to_string());
    let notice = deputy.agent(&["broker", "inbox"], "")["requests"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["source"]["kind"] == "review")
        .unwrap()
        .clone();
    assert_eq!(notice["source"]["target_revision"], head);
    assert_eq!(notice["source"]["assigned_reviewer"], "web");
    assert_eq!(notice["source"]["review_id"], review["review_id"]);
    let reviewer_inbox = web.agent(&["broker", "inbox"], "");
    assert!(
        reviewer_inbox["requests"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["source"]["kind"] != "review")
    );
    let forward = json!({
        "action":"forward","broker_id":notice["broker_id"],"operation_id":op(),"role":"web",
        "coordinator_revision":inbox["coordinator_revision"],"body":"Read the assigned review reference.",
    });
    deputy.memory_tool("postquay_broker", forward);
    let reviewer_inbox = web.agent(&["broker", "inbox"], "");
    assert!(
        reviewer_inbox["requests"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["source"]["review_id"] == review["review_id"])
    );
    let visible = web.agent(
        &[
            "review",
            "show",
            "--id",
            review["review_id"].as_str().unwrap(),
        ],
        "",
    );
    assert_eq!(visible["target"]["revision"]["head"], head);
    let instruction = json!({
        "operation_id":op(),"destination":{"kind":"broadcast"},
        "subject":"Synthetic project instruction","body":"Hold the response shape until the review finishes.",
    });
    let message_count = || {
        db.query_row("SELECT count(*) FROM messages", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap()
    };
    let before = message_count();
    let preview = post("instruction-preview", instruction.clone());
    assert_eq!(preview["audience"], json!(["api", "deputy", "lead", "web"]));
    assert_eq!(message_count(), before);
    let confirmation = json!({"request":instruction,"confirmation":preview["confirmation"]});
    let receipt = post("instruction-confirm", confirmation.clone());
    assert_eq!(receipt["audience"], preview["audience"]);
    assert_eq!(message_count(), before + receipt["sent"].as_i64().unwrap());
    assert_eq!(
        post("instruction-confirm", confirmation)["message_ids"],
        receipt["message_ids"]
    );
    assert_eq!(message_count(), before + receipt["sent"].as_i64().unwrap());
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM fleet_topic_subscriptions",
            [],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        0,
    );
    eprintln!(
        "S22 team rehearsal elapsed_ms={}",
        started.elapsed().as_millis()
    );
}

#[test]
fn role_handover_revokes_waiter_and_coordinator_recovery_keeps_spokes_working() {
    if !inside_disposable_keyring(
        "role_handover_revokes_waiter_and_coordinator_recovery_keeps_spokes_working",
    ) {
        return;
    }
    use std::time::{Duration, Instant};

    unlock_keyring();
    let (server, origin) = start_server();
    let old = Computer::new();
    let replacement = Computer::new();
    let spoke = Computer::new();
    for (home, who) in [(&old, "sam"), (&replacement, "sam"), (&spoke, "maya")] {
        text(&home.run(&["connect", &invite_link(&origin, who), "--yes"]));
    }
    text(&old.run(&["project", "create", "launch-fleet", "--agent", "operator"]));
    let member: String = server
        .open_db()
        .query_row(
            "SELECT account_id FROM accounts WHERE subject = 'maya'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    text(&old.run(&["project", "grant", "launch-fleet", &member]));
    for (home, role) in [(&old, "infra"), (&spoke, "build")] {
        text(&home.run(&[
            "here",
            "--project",
            "launch-fleet",
            "--role",
            role,
            "--harness",
            "codex",
            "--yes",
        ]));
    }
    text(&old.run(&[
        "coordinator",
        "configure",
        "infra",
        "--project",
        "launch-fleet",
        "--deputies",
        "build",
    ]));

    let send = |subject: &str| {
        let content = serde_json::json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "to": "operator", "kind": "question", "subject": subject, "body": "Synthetic fleet work",
        });
        spoke.agent(&["send", "--stdin"], &content.to_string())
    };
    let check = |home: &Computer| {
        serde_json::from_str::<Value>(&text(&home.run(&["role", "check", "--json"]))).unwrap()["data"].clone()
    };
    let first = send("First synthetic question");
    let seen = check(&old);
    assert_eq!(
        seen["item"]["message_id"], first["message_id"],
        "{seen} {first}"
    );
    let first_seq = seen["item"]["seq"].as_i64().unwrap().to_string();
    text(&old.run(&["role", "ack", &first_seq, "--json"]));

    let bin = env!("CARGO_BIN_EXE_postquay");
    let mut waiter = Command::new(bin)
        .args(["run", bin, "agent", "wait", "--timeout", "20", "--json"])
        .current_dir(old.folder.path())
        .env("POSTQUAY_HOME", old.home.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(1100));
    assert!(waiter.try_wait().unwrap().is_none());
    let op = uuid::Uuid::new_v4().to_string();
    let command = [
        "role",
        "claim",
        "infra",
        "--project",
        "launch-fleet",
        "--force-handover",
        "--harness",
        "codex",
        "--operation-id",
        &op,
        "--expected-epoch",
        "1",
        "--json",
    ];
    let moved: Value = serde_json::from_str(&text(&replacement.run(&command))).unwrap();
    let history: Value = serde_json::from_str(&text(&replacement.run(&[
        "search",
        "lease handover",
        "--project",
        "launch-fleet",
        "--json",
    ])))
    .unwrap();
    assert_eq!(history["data"]["hits"][0]["kind"], "lease");
    assert_eq!(history["data"]["hits"][0]["id"], "infra/2");
    assert_eq!(moved["data"]["lease_epoch"], 2);
    assert_eq!(
        moved["data"]["acknowledged_seq"]
            .as_i64()
            .unwrap()
            .to_string(),
        first_seq
    );
    let retried: Value = serde_json::from_str(&text(&replacement.run(&command))).unwrap();
    assert_eq!(retried["data"]["replayed"], true);
    assert_eq!(retried["data"]["lease_epoch"], 2);
    let ended = waiter.wait_with_output().unwrap();
    assert_eq!(ended.status.code(), Some(13), "{ended:?}");
    assert_eq!(error_code(&ended), "lease_revoked");
    let second = send("Second synthetic question");
    let resumed = check(&replacement);
    assert_eq!(
        resumed["item"]["message_id"], second["message_id"],
        "{resumed} {second}"
    );
    text(&replacement.run(&[
        "role",
        "ack",
        &resumed["item"]["seq"].as_i64().unwrap().to_string(),
        "--json",
    ]));
    assert_eq!(check(&replacement)["reason"], "idle");

    text(&replacement.run(&["lock", "acquire", "branch/main", "--json"]));
    server.open_db().execute(
        "UPDATE role_leases SET last_heartbeat_utc = '2020-01-01T00:00:00Z' WHERE role_name = 'infra'",
        [],
    ).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let alerts: i64 = server
            .open_db()
            .query_row("SELECT count(*) FROM fleet_coordinator_alerts", [], |row| {
                row.get(0)
            })
            .unwrap();
        if alerts == 1 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "missing durable coordinator alert"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    let scoped = spoke.run(&["run", bin, "role", "check", "--json"]);
    let alert = serde_json::from_str::<Value>(&text(&scoped)).unwrap()["data"].clone();
    assert_eq!(alert["reason"], "coordinator_offline", "{alert}");
    let stale = replacement.run(&["role", "check", "--coordinator-revision", "2", "--json"]);
    assert_eq!(error_code(&stale), "coordinator_superseded");
    let offline = spoke.memory_tool("postquay_broker", serde_json::json!({
        "action":"ask", "operation_id":uuid::Uuid::new_v4().to_string(), "body":"Spoke can still send",
    }));
    assert!(offline["request"]["broker_id"].is_string());
    text(&spoke.run(&["lock", "acquire", "branch/spoke", "--json"]));
    let locks: Value =
        serde_json::from_str(&text(&spoke.run(&["lock", "list", "--json"]))).unwrap();
    assert_eq!(
        locks["data"]["locks"][0]["status"], "holder_offline",
        "{locks}"
    );
    assert_eq!(
        error_code(&spoke.run(&["lock", "acquire", "branch/main", "--json"])),
        "lock_held"
    );
    assert_eq!(
        error_code(&spoke.run(&["coordinator", "claim", "--json"])),
        "forbidden"
    );
    let promoted: Value = serde_json::from_str(&text(&old.run(&[
        "coordinator",
        "grant",
        "build",
        "--project",
        "launch-fleet",
        "--json",
    ])))
    .unwrap();
    assert_eq!(promoted["data"]["role"], "build");
    assert_eq!(promoted["data"]["coordinator_revision"], 4);
    let reason = "Replace unreachable holder after the synthetic check";
    text(&old.run(&[
        "lock",
        "reclaim",
        "branch/main",
        "--project",
        "launch-fleet",
        "--force",
        "--reason",
        reason,
        "--json",
    ]));
    let recorded: (String, i64, String, bool) = server.open_db().query_row(
        "SELECT holder_role, holder_epoch, reason, actor_account_id <> '' FROM fleet_lock_reclaims",
        [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    ).unwrap();
    assert_eq!(recorded, ("infra".into(), 2, reason.into(), true));
    text(&spoke.run(&["lock", "acquire", "branch/main", "--json"]));
}

#[test]
fn fleet_wake_routes_topics_and_distinguishes_job_health_and_wait_outcomes() {
    if !inside_disposable_keyring(
        "fleet_wake_routes_topics_and_distinguishes_job_health_and_wait_outcomes",
    ) {
        return;
    }
    unlock_keyring();
    let (server, origin) = start_server();
    let publisher = Computer::new();
    let build = Computer::new();
    let docs = Computer::new();
    for (home, who) in [(&publisher, "sam"), (&build, "maya"), (&docs, "lee")] {
        text(&home.run(&["connect", &invite_link(&origin, who), "--yes"]));
    }
    text(&publisher.run(&["project", "create", "release-fleet", "--agent", "lead"]));
    for who in ["maya", "lee"] {
        let member: String = server
            .open_db()
            .query_row(
                "SELECT account_id FROM accounts WHERE subject = ?1",
                [who],
                |row| row.get(0),
            )
            .unwrap();
        text(&publisher.run(&["project", "grant", "release-fleet", &member]));
    }
    for (home, role) in [(&publisher, "lead"), (&build, "build"), (&docs, "docs")] {
        text(&home.run(&[
            "here",
            "--project",
            "release-fleet",
            "--role",
            role,
            "--harness",
            "codex",
            "--yes",
        ]));
    }
    text(&publisher.run(&[
        "coordinator",
        "configure",
        "lead",
        "--project",
        "release-fleet",
        "--deputies",
        "build",
    ]));
    text(&publisher.run(&[
        "topic",
        "create",
        "#releases",
        "--project",
        "release-fleet",
        "--json",
    ]));
    for home in [&build, &docs] {
        assert_eq!(
            home.agent(&["topic", "subscribe", "#releases"], "")["topic"],
            "releases"
        );
    }
    let view = |home: &Computer| -> Value {
        serde_json::from_str::<Value>(&text(&home.run(&["fleet", "--json"]))).unwrap()["data"]
            .clone()
    };
    let first_view = view(&publisher);
    let repository = first_view["roles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|role| role["role"] == "lead")
        .unwrap()["repo"]
        .clone();
    let payload = serde_json::json!({
        "operation_id": uuid::Uuid::new_v4().to_string(),
        "to": "#releases", "kind": "status", "subject": "Synthetic release ready",
        "body": "@build check the disposable candidate", "mentions": ["build", "@build"],
        "blocking": true, "priority": "urgent",
        "git_ref": {"repo": repository, "branch": "fixture", "commit_sha": "a".repeat(40)},
    });
    let sent = publisher.agent(&["send", "--stdin"], &payload.to_string());
    let replayed = publisher.agent(&["send", "--stdin"], &payload.to_string());
    assert_eq!(replayed["replayed"], true);
    assert_eq!(replayed["message_id"], sent["message_id"]);
    let row_counts: (i64, i64) = server.open_db().query_row(
        "SELECT (SELECT count(*) FROM fleet_topic_messages), (SELECT count(*) FROM fleet_topic_deliveries)",
        [], |row| Ok((row.get(0)?, row.get(1)?)),
    ).unwrap();
    assert_eq!(row_counts, (1, 2));

    let wait = |home: &Computer, seconds: &str, exit: i32| -> Value {
        let output = home.run(&[
            "run",
            env!("CARGO_BIN_EXE_postquay"),
            "agent",
            "wait",
            "--heartbeat",
            "1s",
            "--timeout",
            seconds,
            "--json",
        ]);
        assert_eq!(output.status.code(), Some(exit), "{output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    };
    for home in [&build, &docs] {
        let item = wait(home, "4", 10)["data"]["item"].clone();
        assert_eq!(item["message_id"], sent["message_id"]);
        assert_eq!(item["topic"], "releases");
        assert_eq!(item["blocking"], true);
        assert_eq!(item["priority"], "urgent");
        assert_eq!(item["mentions"], serde_json::json!(["build"]));
        assert_eq!(item["git_ref"]["branch"], "fixture");
        let id = item["message_id"].as_str().unwrap();
        assert_eq!(
            home.agent(&["topic", "show", id], "")["subject"],
            "Synthetic release ready"
        );
        let seq = item["seq"].as_i64().unwrap().to_string();
        assert_eq!(home.agent(&["ack", &seq, "--topic"], "")["stream"], "topic");
    }
    text(&build.run(&["service", "stop"]));
    assert_eq!(view(&build)["project"], "release-fleet");
    assert_eq!(wait(&build, "2", 0)["data"]["reason"], "timeout");

    assert_eq!(
        build.agent(&["job", "start", "--label", "Synthetic build"], "")["status"],
        "building"
    );
    let progress = build.agent(
        &[
            "job",
            "progress",
            "--label",
            "Synthetic build",
            "--stage",
            "link",
            "--percent",
            "60",
        ],
        "",
    );
    assert_eq!(progress["percent"], 60);
    let job = |view: Value| {
        view["roles"]
            .as_array()
            .unwrap()
            .iter()
            .find(|role| role["role"] == "build")
            .unwrap()
            .clone()
    };
    assert_eq!(job(view(&build))["job"]["stage"], "link");
    server.open_db().execute(
        "UPDATE role_leases SET last_heartbeat_utc = '2020-01-01T00:00:00Z' WHERE role_name = 'build'",
        [],
    ).unwrap();
    assert_eq!(job(view(&build))["status"], "stalled");
    assert_eq!(wait(&build, "2", 0)["data"]["reason"], "timeout");
    assert_eq!(job(view(&build))["status"], "building");
    assert_eq!(
        build.agent(&["job", "finish", "--label", "Synthetic build"], "")["status"],
        "finished"
    );

    let approval = uuid::Uuid::new_v4().to_string();
    server
        .open_db()
        .execute(
            "INSERT INTO approvals (approval_id, org_id, account_id, channel_id, action, digest,
             summary_json, created_at, expires_at, method, approved_at)
         SELECT ?1, c.org_id, a.account_id, c.channel_id, 'archive', 'fixture', '{}',
             '2027-01-01T00:00:00Z', '2099-01-01T00:00:00Z', 'server', '2027-01-01T00:00:01Z'
         FROM accounts a JOIN channels c ON c.name = 'release-fleet' WHERE a.subject = 'maya'",
            [&approval],
        )
        .unwrap();
    let approved = wait(&build, "4", 11);
    assert_eq!(approved["data"]["reason"], "approval_decided");
    assert_eq!(approved["data"]["item"]["approval_id"], approval);

    server.open_db().execute(
        "UPDATE role_leases SET last_heartbeat_utc = '2020-01-01T00:00:00Z' WHERE role_name = 'lead'", [],
    ).unwrap();
    assert_eq!(
        wait(&build, "4", 12)["data"]["reason"],
        "coordinator_offline"
    );
    let (status, _, _data) = server.stop_keep_directory();
    assert!(status.is_some_and(|exit| exit.success()));
    assert_eq!(wait(&build, "4", 4)["error"]["code"], "server_unreachable");
}

#[test]
fn pre_send_policy_blocks_cli_and_daemon_before_queue_and_spool_writes() {
    if !inside_disposable_keyring(
        "pre_send_policy_blocks_cli_and_daemon_before_queue_and_spool_writes",
    ) {
        return;
    }
    unlock_keyring();
    let (server, origin) = start_server();
    let home = Computer::new();
    text(&home.run(&["connect", &invite_link(&origin, "sam"), "--yes"]));
    text(&home.run(&["project", "create", "guard-fleet", "--agent", "lead"]));
    text(&home.run(&[
        "here",
        "--project",
        "guard-fleet",
        "--role",
        "lead",
        "--harness",
        "codex",
        "--yes",
    ]));

    let set = |project: Option<&str>, pattern: &str, rule: &str| {
        let mut args = vec!["policy", "set", "--stdin", "--json"];
        if let Some(project) = project {
            args.extend(["--project", project]);
        }
        text(
            &home.run_in(
                home.folder.path(),
                &args,
                &serde_json::json!({
                    "rules": [{"id": rule, "pattern": pattern}]
                })
                .to_string(),
            ),
        );
    };
    set(None, "retired[ ]org[ ]phrase", "org-language");
    set(
        Some("guard-fleet"),
        "retired[ ]project[ ]phrase",
        "project-language",
    );
    let local = home.folder.path().join(".postquay");
    fs::create_dir_all(&local).unwrap();
    fs::write(
        local.join("policy.toml"),
        "[[rules]]\nid = 'workspace-language'\npattern = 'retired[ ]local[ ]phrase'\n",
    )
    .unwrap();

    let marker = format!("AKIA{}", "W".repeat(16));
    let attach = "synthetic.txt";
    fs::write(
        home.folder.path().join(attach),
        format!("Report\n{marker}\n"),
    )
    .unwrap();
    let run_send = |body: &str, attachment: Option<&str>| {
        let mut args = vec![
            "run",
            env!("CARGO_BIN_EXE_postquay"),
            "agent",
            "send",
            "--stdin",
            "--json",
        ];
        if let Some(attachment) = attachment {
            args.extend(["--attach", attachment]);
        }
        home.run_in(
            home.folder.path(),
            &args,
            &serde_json::json!({
                "operation_id": uuid::Uuid::new_v4().to_string(), "kind": "status", "to": "*",
                "subject": "Synthetic guard check", "body": body,
            })
            .to_string(),
        )
    };
    for (body, attachment, rule, field) in [
        (marker.as_str(), None, "aws-access-key", "body"),
        ("retired org phrase", None, "org-language", "body"),
        ("retired project phrase", None, "project-language", "body"),
        ("retired local phrase", None, "workspace-language", "body"),
        (
            "Synthetic report",
            Some(attach),
            "aws-access-key",
            "attachment",
        ),
    ] {
        let output = run_send(body, attachment);
        let response: Value = serde_json::from_slice(&output.stdout).expect("response JSON");
        assert_eq!(output.status.code(), Some(2), "{response} {output:?}");
        assert_eq!(response["error"]["code"], "content_policy_rejected");
        assert_eq!(response["error"]["details"]["rule_id"], rule);
        assert_eq!(response["error"]["details"]["location"]["field"], field);
        assert!(
            !output
                .stdout
                .windows(marker.len())
                .any(|w| w == marker.as_bytes())
        );
        assert!(
            !output
                .stderr
                .windows(marker.len())
                .any(|w| w == marker.as_bytes())
        );
    }

    let journal = rusqlite::Connection::open(home.home.path().join("journal.sqlite")).unwrap();
    let pending: i64 = journal
        .query_row("SELECT count(*) FROM outbox", [], |row| row.get(0))
        .unwrap();
    assert_eq!(pending, 0);
    let server_counts: (i64, i64) = server
        .open_db()
        .query_row(
            "SELECT (SELECT count(*) FROM messages), (SELECT count(*) FROM uploads)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(server_counts, (0, 0));
    fn assert_absent(dir: &Path, fixture: &[u8]) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                assert_absent(&entry.path(), fixture);
            } else if kind.is_file() {
                let bytes = fs::read(entry.path()).unwrap();
                assert!(!bytes.windows(fixture.len()).any(|window| window == fixture));
            }
        }
    }
    assert_absent(home.home.path(), marker.as_bytes());
    let (_, logs) = server.stop_gracefully();
    assert!(!logs.contains(&marker));
}

#[test]
fn pinned_decisions_keep_provenance_and_scope_through_supersession() {
    if !inside_disposable_keyring("pinned_decisions_keep_provenance_and_scope_through_supersession")
    {
        return;
    }
    unlock_keyring();
    let (server, origin) = start_server();
    let home = Computer::new();
    text(&home.run(&["connect", &invite_link(&origin, "sam"), "--yes"]));
    text(&home.run(&["project", "create", "fixture-decisions", "--agent", "lead"]));
    text(&home.run(&[
        "here",
        "--project",
        "fixture-decisions",
        "--role",
        "lead",
        "--harness",
        "codex",
        "--yes",
    ]));
    let recipient = Computer::new();
    text(&recipient.run(&["connect", &invite_link(&origin, "maya"), "--yes"]));
    let account: String = server
        .open_db()
        .query_row(
            "SELECT account_id FROM accounts WHERE subject = 'maya'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    text(&home.run(&["project", "grant", "fixture-decisions", &account]));
    text(&recipient.run(&[
        "here",
        "--project",
        "fixture-decisions",
        "--role",
        "review",
        "--harness",
        "codex",
        "--yes",
    ]));
    text(&home.run(&[
        "coordinator",
        "configure",
        "lead",
        "--project",
        "fixture-decisions",
    ]));
    let announcement = home.agent(
        &["send", "--stdin"],
        &serde_json::json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "kind": "question", "to": "review", "subject": "Synthetic policy",
            "body": "Use the disposable checklist."
        })
        .to_string(),
    );
    let thread = announcement["message_id"].as_str().unwrap();
    let pin_payload = serde_json::json!({
        "decision": "Use the synthetic blue plan.",
        "source_thread": thread,
        "operation_id": uuid::Uuid::new_v4().to_string(),
    });
    let pinned = home.agent(&["decision", "pin", "--stdin"], &pin_payload.to_string());
    let retried = home.agent(&["decision", "pin", "--stdin"], &pin_payload.to_string());
    assert_eq!(retried["decision_id"], pinned["decision_id"]);
    assert_eq!(retried["replayed"], true);
    let successor = home.agent(
        &["decision", "supersede", "--stdin"],
        &serde_json::json!({
            "decision": "Use the synthetic green plan.",
            "predecessor": pinned["decision_id"],
            "operation_id": uuid::Uuid::new_v4().to_string(),
        })
        .to_string(),
    );
    let current = home.agent(&["decisions", "--active"], "");
    assert_eq!(current["decisions"].as_array().unwrap().len(), 1);
    assert_eq!(
        current["decisions"][0]["decision_id"],
        successor["decision_id"]
    );
    assert_eq!(current["decisions"][0]["source"]["thread_id"], thread);
    assert_eq!(current["decisions"][0]["author"]["label"], "lead");
    let history = home.agent(&["decisions"], "");
    assert_eq!(history["decisions"].as_array().unwrap().len(), 2);
    assert_eq!(history["decisions"][0]["active"], false);
    assert_eq!(
        history["decisions"][1]["predecessor"],
        pinned["decision_id"]
    );
    assert!(history["decisions"][0]["created_at"].is_string());
    assert_eq!(
        home.agent(&["decisions", "--scope", "channel"], "")["decisions"],
        serde_json::json!([])
    );
    home.agent(
        &["decision", "pin", "--stdin", "--scope", "channel"],
        &serde_json::json!({
            "decision": "Channel-only ruling.",
            "operation_id": uuid::Uuid::new_v4().to_string(),
        })
        .to_string(),
    );
    assert_eq!(
        home.agent(&["decisions", "--active", "--scope", "channel"], "")["decisions"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        home.agent(&["decisions", "--active"], "")["decisions"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let found: Value = serde_json::from_str(&text(&home.run(&[
        "search",
        "blue plan",
        "--project",
        "fixture-decisions",
        "--json",
    ])))
    .unwrap();
    let hit = &found["data"]["hits"][0];
    assert_eq!(hit["kind"], "decision");
    assert_eq!(hit["id"], pinned["decision_id"]);
    assert_eq!(hit["thread_id"], thread);
    let markdown = text(&home.run(&["thread", thread, "--export", "md"]));
    assert!(markdown.starts_with("# Thread "));
    assert!(markdown.contains("Use the disposable checklist."));
    let blocked = home.run_in(
        home.folder.path(),
        &[
            "run",
            env!("CARGO_BIN_EXE_postquay"),
            "agent",
            "decision",
            "pin",
            "--stdin",
            "--json",
        ],
        &serde_json::json!({
            "decision": format!("AKIA{}", "Q".repeat(16)),
            "operation_id": uuid::Uuid::new_v4().to_string(),
        })
        .to_string(),
    );
    assert_eq!(error_code(&blocked), "content_policy_rejected");
    let total: i64 = server
        .open_db()
        .query_row("SELECT count(*) FROM pinned_decisions", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(total, 3);
}

#[test]
fn fleet_checklist_is_durable_and_briefing_excludes_executed_items() {
    if !inside_disposable_keyring("fleet_checklist_is_durable_and_briefing_excludes_executed_items")
    {
        return;
    }
    unlock_keyring();
    let (server, origin) = start_server();
    let config = server
        .directory
        .as_ref()
        .unwrap()
        .path()
        .join("server.toml");
    server.pin_origin(&config);
    let home = Computer::new();
    text(&home.run(&["connect", &invite_link(&origin, "sam"), "--yes"]));
    text(&home.run(&["project", "create", "fixture-ops", "--agent", "operator"]));
    text(&home.run(&[
        "here",
        "--project",
        "fixture-ops",
        "--role",
        "operator",
        "--harness",
        "codex",
        "--yes",
    ]));

    let add = |title: &str, operation_id: &str| {
        home.agent(
        &["checklist", "add", "--stdin"],
        &serde_json::json!({
            "title": title, "merge_ref": "refs/heads/fixture-upgrade", "operation_id": operation_id,
        }).to_string(),
    )
    };
    let operation = uuid::Uuid::new_v4().to_string();
    let drain = add("Pause the synthetic importer", &operation);
    let replay = add("Pause the synthetic importer", &operation);
    assert_eq!(replay["item_id"], drain["item_id"]);
    assert_eq!(replay["replayed"], true);
    let job = add(
        "Verify the disposable queue",
        &uuid::Uuid::new_v4().to_string(),
    );
    let pending = home.agent(&["checklist", "list"], "")["items"].clone();
    assert_eq!(pending.as_array().unwrap().len(), 2);
    assert_eq!(
        home.agent(&["brief", "--format", "json"], "")["pending_checklist"],
        pending
    );

    let server = server.restart();
    wait_until_ready(server.address);
    assert_eq!(home.agent(&["checklist", "list"], "")["items"], pending);
    assert_eq!(
        home.agent(&["brief", "--format", "json"], "")["pending_checklist"],
        pending
    );

    let item = drain["item_id"].as_str().unwrap();
    let evidence = serde_json::json!({
        "operation_id": uuid::Uuid::new_v4().to_string(),
        "evidence": "The synthetic importer recorded its pause.",
    });
    let done = home.agent(
        &["checklist", "done", item, "--stdin"],
        &evidence.to_string(),
    );
    assert_eq!(done["state"], "done");
    let retried = home.agent(
        &["checklist", "done", item, "--stdin"],
        &evidence.to_string(),
    );
    assert_eq!(retried["replayed"], true);
    let remaining = home.agent(&["checklist", "list"], "")["items"].clone();
    assert_eq!(remaining.as_array().unwrap().len(), 1);
    assert_eq!(remaining[0]["item_id"], job["item_id"]);
    assert_eq!(
        home.agent(&["brief", "--format", "json"], "")["pending_checklist"],
        remaining
    );
    let markdown = text(&home.run(&[
        "run",
        env!("CARGO_BIN_EXE_postquay"),
        "agent",
        "brief",
        "--format",
        "md",
    ]));
    assert!(markdown.contains("## Pending deploy actions"));
    assert!(markdown.contains("Verify the disposable queue"));
    assert!(!markdown.contains("Pause the synthetic importer"));
    let history = home.agent(&["checklist", "list", "--all"], "");
    assert_eq!(
        history["items"][0]["execution"]["evidence"],
        evidence["evidence"]
    );
    assert_eq!(history["items"][0]["execution"]["role"], "operator");
    assert!(history["items"][0]["execution"]["account_id"].is_string());

    let other = Computer::new();
    text(&other.run(&["connect", &invite_link(&origin, "sam"), "--yes"]));
    text(&other.run(&["project", "create", "other-ops", "--agent", "operator"]));
    text(&other.run(&[
        "here",
        "--project",
        "other-ops",
        "--role",
        "operator",
        "--harness",
        "codex",
        "--yes",
    ]));
    let refused = other.run_in(other.folder.path(), &[
        "run", env!("CARGO_BIN_EXE_postquay"), "agent", "checklist", "done",
        job["item_id"].as_str().unwrap(), "--stdin", "--json",
    ], &serde_json::json!({
        "operation_id": uuid::Uuid::new_v4().to_string(), "evidence": "Synthetic cross-scope attempt",
    }).to_string());
    assert_eq!(error_code(&refused), "not_found");
    assert_eq!(
        other.agent(&["checklist", "list", "--all"], "")["items"],
        serde_json::json!([])
    );

    let refused = home.run_in(
        home.folder.path(),
        &[
            "run",
            env!("CARGO_BIN_EXE_postquay"),
            "agent",
            "checklist",
            "done",
            job["item_id"].as_str().unwrap(),
            "--stdin",
            "--json",
        ],
        &serde_json::json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "evidence": "MRN: SYNTHETIC7777",
        })
        .to_string(),
    );
    assert_eq!(error_code(&refused), "content_policy_rejected");
    let counts: (i64, i64) = server
        .open_db()
        .query_row(
            "SELECT count(*), sum(executed_at IS NOT NULL) FROM fleet_checklist_items",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(counts, (2, 1));
}

#[test]
fn role_brief_and_handoff_survive_restart_and_harness_rotation() {
    if !inside_disposable_keyring("role_brief_and_handoff_survive_restart_and_harness_rotation") {
        return;
    }
    unlock_keyring();
    let (server, origin) = start_server();
    let config = server
        .directory
        .as_ref()
        .unwrap()
        .path()
        .join("server.toml");
    server.pin_origin(&config);
    let lead = Computer::new();
    let peer = Computer::new();
    text(&lead.run(&["connect", &invite_link(&origin, "sam"), "--yes"]));
    text(&peer.run(&["connect", &invite_link(&origin, "maya"), "--yes"]));
    text(&lead.run(&["project", "create", "fixture-brief", "--agent", "lead"]));
    let account: String = server
        .open_db()
        .query_row(
            "SELECT account_id FROM accounts WHERE subject = 'maya'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    text(&lead.run(&["project", "grant", "fixture-brief", &account]));
    let here = |home: &Computer, role: &str, harness: &str| {
        text(&home.run(&[
            "here",
            "--project",
            "fixture-brief",
            "--role",
            role,
            "--harness",
            harness,
            "--yes",
        ]));
    };
    here(&lead, "lead", "codex");
    here(&peer, "build", "codex");
    text(&lead.run(&[
        "coordinator",
        "configure",
        "build",
        "--project",
        "fixture-brief",
    ]));
    let send = |home: &Computer, to: &str, subject: &str| {
        home.agent(
        &["send", "--stdin"], &serde_json::json!({
            "operation_id": uuid::Uuid::new_v4().to_string(), "kind": "question",
            "to": to, "subject": subject, "body": "Review the synthetic build.", "requires_response": true,
        }).to_string()
    )
    };
    let outgoing = send(&lead, "build", "Outgoing fixture question");
    let incoming = send(&peer, "lead", "Incoming fixture question");
    text(&lead.run(&[
        "topic",
        "create",
        "#brief-fixture",
        "--project",
        "fixture-brief",
        "--json",
    ]));
    lead.agent(&["topic", "subscribe", "#brief-fixture"], "");
    let fleet: Value = serde_json::from_str(&text(&peer.run(&["fleet", "--json"]))).unwrap();
    let peer_repo = &fleet["data"]["roles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|role| role["role"] == "build")
        .unwrap()["repo"];
    let blocker = peer.agent(
        &["send", "--stdin"],
        &serde_json::json!({
            "operation_id": uuid::Uuid::new_v4().to_string(), "kind": "status",
            "to": "#brief-fixture", "subject": "Fixture blocker", "body": "Review deployment plan.",
            "blocking": true, "priority": "high",
            "git_ref": {"repo": peer_repo, "pr_url": "https://example.test/pull/57"},

        })
        .to_string(),
    );
    let decision = lead.agent(&["decision", "pin", "--stdin"], &serde_json::json!({
        "operation_id": uuid::Uuid::new_v4().to_string(), "decision": "Use the synthetic blue build.",
    }).to_string());
    let action = lead.agent(&["checklist", "add", "--stdin"], &serde_json::json!({
        "operation_id": uuid::Uuid::new_v4().to_string(), "title": "Check the synthetic deploy log",
    }).to_string());
    text(&lead.run(&["lock", "acquire", "branch/main", "--json"]));
    lead.agent(
        &[
            "job",
            "start",
            "--label",
            "synthetic-brief-build",
            "--stage",
            "checks",
        ],
        "",
    );
    let old = lead.agent(&["handoff", "--note", "First synthetic note."], "");
    assert_eq!(old["version"], 1);
    let operation = uuid::Uuid::new_v4().to_string();
    let handoff_args = [
        "handoff",
        "--note",
        "Current synthetic handoff.",
        "--operation-id",
        &operation,
    ];
    let new = lead.agent(&handoff_args, "");
    assert_eq!(new["version"], 2);
    assert_eq!(lead.agent(&handoff_args, "")["replayed"], true);

    let before = lead.agent(&["brief", "--format", "json"], "");
    assert_eq!(
        before["open_outbox"][0]["thread_id"],
        outgoing["message_id"]
    );
    assert_eq!(before["open_inbox"][0]["thread_id"], incoming["message_id"]);
    assert_eq!(before["blocking"][0]["message_id"], blocker["message_id"]);
    assert_eq!(
        before["recent_topics"][0]["git_ref"]["pr_url"],
        "https://example.test/pull/57"
    );
    assert_eq!(
        before["active_decisions"]["project"][0]["decision_id"],
        decision["decision_id"]
    );
    assert_eq!(before["pending_checklist"][0]["item_id"], action["item_id"]);
    assert_eq!(before["locks"][0]["key"], "branch/main");
    assert_eq!(before["role"]["job"]["label"], "synthetic-brief-build");
    assert_eq!(
        before["latest_handoff"]["note"],
        "Current synthetic handoff."
    );
    assert_eq!(before["recent_threads"].as_array().unwrap().len(), 2);

    let server = server.restart();
    wait_until_ready(server.address);
    here(&lead, "lead", "claude-code");
    let after = lead.agent(&["brief", "--format", "json"], "");
    assert_eq!(before["role"]["harness"], "codex");
    assert_eq!(after["role"]["harness"], "claude-code");
    for key in [
        "active_decisions",
        "pending_checklist",
        "latest_handoff",
        "open_inbox",
        "open_outbox",
        "blocking",
        "recent_threads",
        "locks",
    ] {
        assert_eq!(before[key], after[key], "{key}");
    }
    assert_eq!(after, lead.agent(&["brief", "--format", "json"], ""));
    assert_eq!(
        after,
        lead.memory_tool("postquay_brief", serde_json::json!({}))
    );
    let notes: Value = serde_json::from_str(&text(&lead.run(&[
        "search",
        "current synthetic handoff",
        "--json",
    ])))
    .unwrap();
    assert_eq!(notes["data"]["hits"][0]["kind"], "handoff");
    assert!(
        notes["data"]["hits"][0]["snippet"]
            .as_str()
            .unwrap()
            .contains("Current synthetic handoff")
    );
    let peer_context = peer.agent(&["brief", "--format", "json"], "");
    assert!(peer_context["latest_handoff"].is_null());
    assert!(peer_context["blocking"].as_array().unwrap().is_empty());
    let rendered = text(&lead.run(&[
        "run",
        env!("CARGO_BIN_EXE_postquay"),
        "agent",
        "brief",
        "--format",
        "md",
    ]));
    for excerpt in [
        "Incoming fixture question",
        "Outgoing fixture question",
        "Fixture blocker",
        "Use the synthetic blue build.",
        "Check the synthetic deploy log",
        "branch/main",
        "https://example.test/pull/57",
        "Current synthetic handoff.",
        "synthetic-brief-build",
    ] {
        assert!(rendered.contains(excerpt), "{excerpt}: {rendered}");
    }
    let refused = lead.run(&[
        "run",
        env!("CARGO_BIN_EXE_postquay"),
        "agent",
        "handoff",
        "--json",
        "--note",
        "MRN: SYNTHETIC0000",
    ]);
    assert_eq!(error_code(&refused), "content_policy_rejected");
    let count: i64 = server
        .open_db()
        .query_row("SELECT count(*) FROM fleet_handoffs", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 2);
}

#[test]
fn full_local_mcp_routes_tools_through_approved_fleet_sessions() {
    use serde_json::json;

    if !inside_disposable_keyring("full_local_mcp_routes_tools_through_approved_fleet_sessions") {
        return;
    }
    unlock_keyring();
    let (server, origin) = start_server();
    let lead = Computer::new();
    let peer = Computer::new();
    let mut origin_daemon = support::agent::start(lead.home.path());
    support::agent::wait_ready(lead.home.path());
    text(&lead.run(&["connect", &invite_link(&origin, "sam"), "--yes"]));
    text(&peer.run(&["connect", &invite_link(&origin, "maya"), "--yes"]));
    text(&lead.run(&["project", "create", "fixture-mcp", "--agent", "lead"]));
    let account: String = server
        .open_db()
        .query_row(
            "SELECT account_id FROM accounts WHERE subject = 'maya'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    text(&lead.run(&["project", "grant", "fixture-mcp", &account]));
    for (home, role) in [(&lead, "lead"), (&peer, "build")] {
        text(&home.run(&[
            "here",
            "--project",
            "fixture-mcp",
            "--role",
            role,
            "--harness",
            "codex",
            "--yes",
        ]));
    }
    text(&lead.run(&[
        "coordinator",
        "configure",
        "lead",
        "--project",
        "fixture-mcp",
    ]));
    let id = || uuid::Uuid::new_v4().to_string();
    let question = lead.memory_tool(
        "postquay_send",
        json!({
            "to":"build","operation_id":id(),"kind":"question","subject":"MCP fixture",
            "body":"Please check the synthetic report.","requires_response":true,
        }),
    );
    let reply = peer.memory_tool("postquay_reply", json!({
        "operation_id": id(),"parent_id":question["message_id"],"kind":"answer","body":"Can confirm the fixture.",
    }));
    assert!(reply["message_id"].is_string());
    assert!(
        lead.memory_tool("postquay_inbox", json!({"open":true}))
            .is_object()
    );

    text(&lead.run(&[
        "topic",
        "create",
        "#mcp-fixture",
        "--project",
        "fixture-mcp",
        "--json",
    ]));
    peer.agent(&["topic", "subscribe", "#mcp-fixture"], "");
    let sent = lead.memory_tool("postquay_send", json!({
        "to":"#mcp-fixture","operation_id":id(),"kind":"status","subject":"Topic fixture","body":"Ready",
    }));
    assert_eq!(
        peer.memory_tool("postquay_ack", json!({"seq":sent["seq"],"topic":true}))["acknowledged_seq"],
        sent["seq"],
    );

    let handoff = lead.memory_tool(
        "postquay_handoff",
        json!({"note":"Resume the synthetic handoff."}),
    );
    assert_eq!(handoff["version"], 1);
    let decision = lead.memory_tool(
        "postquay_decisions",
        json!({
            "action":"pin","operation_id":id(),"decision":"Keep the synthetic role briefing.",
        }),
    );
    assert_eq!(
        lead.memory_tool("postquay_decisions", json!({"action":"list","active":true}))["decisions"]
            [0]["decision_id"],
        decision["decision_id"]
    );
    let item = lead.memory_tool(
        "postquay_checklist",
        json!({
            "action":"add","operation_id":id(),"title":"Check the synthetic fixture",
        }),
    );
    assert_eq!(
        lead.memory_tool("postquay_checklist", json!({"action":"list"}))["items"][0]["item_id"],
        item["item_id"]
    );
    assert_eq!(lead.memory_tool("postquay_checklist", json!({
        "action":"done","operation_id":id(),"item_id":item["item_id"],"evidence":"Synthetic check passed.",
    }))["state"], "done");
    assert_eq!(
        lead.memory_tool(
            "postquay_lock",
            json!({"action":"acquire","key":"branch/main"})
        )["holder_role"],
        "lead"
    );
    assert_eq!(
        lead.memory_tool("postquay_lock", json!({"action":"list"}))["locks"][0]["key"],
        "branch/main"
    );
    assert_eq!(
        lead.memory_tool("postquay_job", json!({"action":"start","label":"fixture"}))["status"],
        "building"
    );
    assert_eq!(
        lead.memory_tool("postquay_brief", json!({})),
        lead.agent(&["brief", "--format", "json"], "")
    );
    lead.memory_tool("postquay_decisions", json!({
        "action":"supersede", "operation_id":id(), "decision":"Use the current synthetic decision.",
        "predecessor":decision["decision_id"],
    }));
    let context: Value = serde_json::from_str(&text(&lead.run(&[
        "run",
        env!("CARGO_BIN_EXE_postquay"),
        "agent",
        "context",
        "--json",
    ])))
    .unwrap();
    let created = lead.agent(&["memory", "create", "--stdin"], &json!({
        "operation_id":id(), "title":"Shared focused fixture", "goal":"Recover the published task.",
    }).to_string());
    let task = created["task_id"].as_str().unwrap();
    let blocker = lead.agent(&["memory", "append", "--stdin"], &json!({
        "operation_id":id(), "task_id":task, "kind":"blocker", "text":"Check the shared blocker.",
    }).to_string());
    lead.agent(&["memory", "append", "--stdin"], &json!({
        "operation_id":id(), "task_id":task, "kind":"progress", "text":"Private unshared progress.",
    }).to_string());
    let choice = json!({
        "operation_id":id(), "task_id":task, "destination_binding":context["context"]["binding"],
        "event_ids":[blocker["event_id"]],
    });
    let share = |verb, input: Value| {
        serde_json::from_str::<Value>(&text(&lead.run_in(
            lead.folder.path(),
            &["task", verb, "--stdin", "--json"],
            &input.to_string(),
        )))
        .unwrap()["data"]
            .clone()
    };
    let preview = share("share-preview", choice.clone());
    share(
        "share-confirm",
        json!({"choice":choice,"digest":preview["digest"],"confirm":"SHARE"}),
    );
    wait_for_fixture(|| {
        server
            .open_db()
            .query_row(
                "SELECT count(*) FROM shared_task_events WHERE task_id = ?1",
                [task],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
            == 2
    });
    let task_notices = lead.agent(&["broker", "inbox"], "");
    assert!(task_notices["requests"].as_array().unwrap().iter()
        .any(|notice| notice["source"]["kind"] == "task" && notice["source"]["task_id"] == task));
    let unanswered = lead.memory_tool(
        "postquay_send",
        json!({
            "to":"build", "operation_id":id(), "kind":"question",
            "subject":"Unanswered synthetic request", "body":"Is the fixture still blocked?",
            "requires_response":true,
        }),
    );
    origin_daemon
        .kill()
        .expect("interrupt the publishing workstation");
    origin_daemon.wait().expect("reap the origin daemon");
    let started = std::time::Instant::now();
    let ordinary = peer.agent(&["brief", "--format", "json"], "");
    let ordinary_elapsed = started.elapsed();
    let started = std::time::Instant::now();
    let packet = peer.agent(&["brief", "--task", task, "--format", "json"], "");
    let focused_elapsed = started.elapsed();
    assert!(
        ordinary["open_inbox"]
            .as_array()
            .unwrap()
            .iter()
            .any(|thread| thread["thread_id"] == unanswered["message_id"])
    );
    assert!(!packet.to_string().contains("Is the fixture still blocked?"));
    let ordinary_json = ordinary.to_string();
    let focused_json = packet.to_string();
    let facts = [
        "Recover the published task.",
        "Check the shared blocker.",
        "Use the current synthetic decision.",
    ];
    let retained = |view: &str| facts.iter().filter(|fact| view.contains(**fact)).count();
    assert_eq!(retained(&focused_json), facts.len());
    assert!(!ordinary_json.contains("Private unshared progress."));
    eprintln!(
        "offline origin resume pilot ordinary: facts={} bytes={} us={}; focused: facts={} bytes={} us={}",
        retained(&ordinary_json),
        ordinary_json.len(),
        ordinary_elapsed.as_micros(),
        retained(&focused_json),
        focused_json.len(),
        focused_elapsed.as_micros(),
    );
    let _reconnected_origin = support::agent::start(lead.home.path());
    support::agent::wait_ready(lead.home.path());
    assert_eq!(
        packet,
        peer.memory_tool("postquay_brief", json!({"focus":{"task_id":task}}))
    );
    let packet = &packet["focused_briefing"];
    assert_eq!(packet["items"][0]["text"], "Recover the published task.");
    assert_eq!(packet["items"][1]["text"], "Check the shared blocker.");
    assert!(
        packet
            .to_string()
            .contains("Use the current synthetic decision.")
    );
    assert!(
        !packet
            .to_string()
            .contains("Keep the synthetic role briefing.")
    );
    assert!(!packet.to_string().contains("Private unshared progress."));
    let revision = packet["context_revision"].as_str().unwrap();
    let counts = || {
        server.open_db().query_row(
        "SELECT (SELECT count(*) FROM messages),(SELECT count(*) FROM message_receipts),(SELECT count(*) FROM shared_task_events)",
        [], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?)),
    ).unwrap()
    };
    let before = counts();
    let preview = peer.agent(
        &[
            "brief",
            "--task",
            task,
            "--preview",
            "--revision",
            revision,
            "--explain-omissions",
            "--format",
            "json",
        ],
        "",
    );
    assert_eq!(preview["focused_briefing"], *packet);
    assert_eq!(preview["revision_matches"], true);
    assert_eq!(preview["omissions"], json!([]));
    assert_eq!(preview, peer.memory_tool("postquay_brief", json!({
        "focus":{"task_id":task,"view":{"preview":true,"revision":revision,"explain_omissions":true}},
    })));
    assert_eq!(counts(), before);
    let markdown = text(&peer.run(&[
        "run",
        env!("CARGO_BIN_EXE_postquay"),
        "agent",
        "brief",
        "--task",
        task,
        "--preview",
        "--revision",
        revision,
    ]));
    assert!(markdown.contains(revision));
    assert!(markdown.contains("Recover the published task."));
    assert!(markdown.contains("task blocker report"));
    let peer_context: Value = serde_json::from_str(&text(&peer.run(&[
        "run",
        env!("CARGO_BIN_EXE_postquay"),
        "agent",
        "context",
        "--json",
    ])))
    .unwrap();
    let fixture = private_tempdir();
    let codex = fixture.path().join("codex");
    fs::write(&codex, r#"#!/bin/sh
printf '%s' '{"hook_event_name":"SessionStart","source":"startup","session_id":"4dcab5a4-1959-4fe9-af50-6882a141fdac"}' |
    "$1" agent briefing-start --host codex
"#).unwrap();
    fs::set_permissions(&codex, fs::Permissions::from_mode(0o700)).unwrap();
    let started: Value = serde_json::from_str(&text(&peer.run(&[
        "session",
        "launch",
        "--binding",
        peer_context["context"]["binding"].as_str().unwrap(),
        "--brief-task",
        task,
        "--brief-shared",
        "--",
        codex.to_str().unwrap(),
        env!("CARGO_BIN_EXE_postquay"),
    ])))
    .unwrap();
    let attached = started["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(attached.contains("Recover the published task."));
    assert!(attached.contains(revision));
    assert!(!attached.contains("Private unshared progress."));
    let manage = |input| {
        support::agent::local_operator(
            lead.home.path(),
            "task_operator_shared_manage",
            context["context"]["binding"].as_str(),
            input,
        )
    };
    assert_eq!(
        manage(json!({"task_id":task,"action":"archive"}))["data"]["archived"],
        true
    );
    let retire = manage(json!({"task_id":task,"action":"preview"}));
    let retired = manage(json!({
        "task_id":task,"action":"retire","preview":retire["data"]["preview"],"confirm":"RETIRE",
    }));
    assert_eq!(retired["data"]["retired"], true, "{retired}");
    let missing = |task: &str| {
        let output = peer.run(&[
            "run",
            env!("CARGO_BIN_EXE_postquay"),
            "agent",
            "brief",
            "--task",
            task,
            "--preview",
            "--explain-omissions",
            "--format",
            "json",
        ]);
        assert_eq!(error_code(&output), "not_found");
        serde_json::from_slice::<Value>(&output.stdout).unwrap()["error"].clone()
    };
    assert_eq!(missing(task), missing(&id()));
    let task_notices = lead.agent(&["broker", "inbox"], "");
    assert!(
        task_notices["requests"]
            .as_array()
            .unwrap()
            .iter()
            .all(|notice| notice["source"]["task_id"] != task)
    );

    assert_eq!(
        lead.memory_tool("postquay_job", json!({"action":"finish","label":"fixture"}))["status"],
        "finished"
    );

    let approval = json!({
        "operation_id":id(),"action_class":"deploy","target":"synthetic",
        "scope":"fixture","digest":"a".repeat(64),
    });
    let mcp = lead.memory_tool("postquay_approval_request", approval.clone());
    assert!(mcp["request"]["request_id"].is_string());
    assert_eq!(
        mcp,
        lead.agent(&["approval", "request", "--stdin"], &approval.to_string())
    );
    let synthetic = format!("AKIA{}", "T".repeat(16));
    let (failed, error) = lead.mcp_tool(
        "postquay_send",
        json!({
            "operation_id":id(),"kind":"status","body":synthetic,
        }),
    );
    assert!(failed);
    assert_eq!(error["code"], "content_policy_rejected");
    assert!(!error.to_string().contains(&synthetic));
    let (failed, error) = lead.mcp_tool("postquay_brief", json!({"session":"fixture-forgery"}));
    assert!(failed);
    assert_eq!(error["code"], "invalid_payload");

    let unbound = lead.run_in(lead.folder.path(), &["agent", "mcp"], "");
    assert_eq!(unbound.status.code(), Some(5));
    assert!(unbound.stdout.is_empty());
    assert_mcp_revocation(&lead);
}

fn assert_mcp_revocation(home: &Computer) {
    use std::io::{BufRead, BufReader};

    let context = home.folder.path().join("mcp-context.json");
    let program = env!("CARGO_BIN_EXE_postquay");
    let mut child = Command::new(program)
        .args([
            "run",
            "sh",
            "-c",
            r#""$0" agent context --json >"$1"; exec "$0" agent mcp"#,
            program,
        ])
        .arg(&context)
        .current_dir(home.folder.path())
        .env("POSTQUAY_HOME", home.home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    writeln!(input, r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":"2025-11-25"}}}}"#).unwrap();
    writeln!(
        input,
        r#"{{"jsonrpc":"2.0","method":"notifications/initialized"}}"#
    )
    .unwrap();
    let mut line = String::new();
    output.read_line(&mut line).unwrap();
    assert_eq!(serde_json::from_str::<Value>(&line).unwrap()["id"], 1);
    let context: Value = serde_json::from_slice(&fs::read(context).unwrap()).unwrap();
    let session_id = context["context"]["session_id"].as_str().unwrap();
    text(&home.run(&["session", "revoke", session_id]));
    let sent = writeln!(
        input,
        r#"{{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{{"name":"postquay_brief","arguments":{{}}}}}}"#
    );
    drop(input);
    line.clear();
    if sent.is_ok() && output.read_line(&mut line).unwrap() > 0 {
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["result"]["isError"], true, "{reply}");
        let error: Value =
            serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert!(
            matches!(
                error["code"].as_str(),
                Some("session_revoked" | "session_invalid")
            ),
            "{error}"
        );
    }
    child.wait().unwrap();
}

#[test]
fn project_allocation_races_are_disjoint_and_replay_safely() {
    if !inside_disposable_keyring("project_allocation_races_are_disjoint_and_replay_safely") {
        return;
    }
    unlock_keyring();
    let (server, _) = start_server();
    let config = server
        .directory
        .as_ref()
        .unwrap()
        .path()
        .join("server.toml");
    let origin = server.pin_origin(&config);
    let lead = Computer::new();
    let build = Computer::new();
    for (home, account) in [(&lead, "sam"), (&build, "maya")] {
        text(&home.run(&["connect", &invite_link(&origin, account), "--yes"]));
    }
    text(&lead.run(&["project", "create", "allocations", "--agent", "lead"]));
    let member: String = server
        .open_db()
        .query_row(
            "SELECT account_id FROM accounts WHERE subject = 'maya'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    text(&lead.run(&["project", "grant", "allocations", &member]));
    for (home, role) in [(&lead, "lead"), (&build, "build")] {
        text(&home.run(&[
            "here",
            "--project",
            "allocations",
            "--role",
            role,
            "--harness",
            "codex",
            "--yes",
        ]));
    }

    let key = "migrations:root:V0034";
    let lock = |home: &Computer| -> Value {
        let output = home.run(&["lock", "acquire", key, "--json"]);
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let (left, right) = std::thread::scope(|scope| {
        let left = scope.spawn(|| lock(&lead));
        let right = lock(&build);
        (left.join().unwrap(), right)
    });
    let (holder, guest, role, winner, conflict) = if left["ok"] == true {
        (&lead, &build, "lead", left, right)
    } else {
        (&build, &lead, "build", right, left)
    };
    assert_eq!(winner["data"]["holder_role"], role, "{winner}");
    assert_eq!(conflict["error"]["code"], "lock_held", "{conflict}");
    assert_eq!(conflict["error"]["details"]["holder_role"], role);
    assert_eq!(conflict["error"]["details"]["status"], "held");
    let release = uuid::Uuid::new_v4().to_string();
    let released = holder.agent(&["lock", "release", key, "--operation-id", &release], "");
    assert_eq!(released["released"], true);
    assert_eq!(lock(guest)["ok"], true);
    assert_eq!(
        holder.memory_tool(
            "postquay_lock",
            serde_json::json!({
                "action":"release", "key":key, "operation_id":release,
            })
        ),
        released
    );
    assert_eq!(lock(holder)["error"]["code"], "lock_held");
    let audit: (String, i64, bool) = server
        .open_db()
        .query_row(
            "SELECT holder_role, holder_epoch, actor_account_id <> '' FROM fleet_lock_releases",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(audit, (role.into(), 1, true));

    let pool = "story-keys:F-Z";
    let create = [
        "sequence",
        "create",
        pool,
        "--project",
        "allocations",
        "--start",
        "25",
        "--prefix",
        "F-Z",
        "--json",
    ];
    assert_eq!(error_code(&build.run(&create)), "forbidden");
    text(&lead.run(&create));
    let operations = [
        uuid::Uuid::new_v4().to_string(),
        uuid::Uuid::new_v4().to_string(),
    ];
    let take = |home: &Computer, operation: &str| {
        home.agent(
            &[
                "sequence",
                "take",
                pool,
                "--operation-id",
                operation,
                "--count",
                "2",
            ],
            "",
        )
    };
    let (first, second) = std::thread::scope(|scope| {
        let first = scope.spawn(|| take(&lead, &operations[0]));
        let second = take(&build, &operations[1]);
        (first.join().unwrap(), second)
    });
    let mut values = [
        (
            first["first"].as_i64().unwrap(),
            first["last"].as_i64().unwrap(),
        ),
        (
            second["first"].as_i64().unwrap(),
            second["last"].as_i64().unwrap(),
        ),
    ];
    values.sort();
    assert_eq!(values, [(25, 26), (27, 28)]);
    let labels = if first["first"] == 25 {
        &first["labels"]
    } else {
        &second["labels"]
    };
    assert_eq!(labels, &serde_json::json!(["F-Z025", "F-Z026"]));
    let server = server.restart();
    assert_eq!(take(&lead, &operations[0]), first);
    assert_eq!(take(&build, &operations[1]), second);
    let mismatch = build.run(&[
        "run",
        env!("CARGO_BIN_EXE_postquay"),
        "agent",
        "sequence",
        "take",
        pool,
        "--operation-id",
        &operations[1],
        "--count",
        "1",
        "--json",
    ]);
    assert_eq!(error_code(&mismatch), "operation_conflict");
    text(&lead.run(&create));
    assert_eq!(take(&lead, &uuid::Uuid::new_v4().to_string())["first"], 29);

    text(&lead.run(&["project", "create", "isolated", "--agent", "lead"]));
    text(&lead.run(&[
        "sequence",
        "create",
        pool,
        "--project",
        "isolated",
        "--start",
        "1",
        "--json",
    ]));
    let next: i64 = server
        .open_db()
        .query_row(
            "SELECT last_value FROM fleet_sequence_pools s JOIN projects p USING(project_id)
         WHERE p.name = 'isolated' AND s.name = ?1",
            [pool],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(next, 0);
}

#[test]
fn sync_check_reports_exact_overlaps_and_clears_inactive_edits() {
    if !inside_disposable_keyring("sync_check_reports_exact_overlaps_and_clears_inactive_edits") {
        return;
    }
    use serde_json::json;

    unlock_keyring();
    let (server, origin) = start_server();
    let lead = Computer::new();
    let build = Computer::new();
    let docs = Computer::new();
    for (home, account) in [(&lead, "sam"), (&build, "maya"), (&docs, "lee")] {
        text(&home.run(&["connect", &invite_link(&origin, account), "--yes"]));
    }
    text(&lead.run(&["project", "create", "sync-fixture", "--agent", "lead"]));
    for account in ["maya", "lee"] {
        let member: String = server
            .open_db()
            .query_row(
                "SELECT account_id FROM accounts WHERE subject = ?1",
                [account],
                |row| row.get(0),
            )
            .unwrap();
        text(&lead.run(&["project", "grant", "sync-fixture", &member]));
    }
    for (home, role, repo) in [
        (&lead, "lead", "acme-app"),
        (&build, "build", "acme-app"),
        (&docs, "docs", "acme-infra"),
    ] {
        let git = home.home.path().join(repo);
        assert!(
            Command::new("git")
                .args([
                    "init",
                    "--initial-branch",
                    "main",
                    "--quiet",
                    "--separate-git-dir"
                ])
                .arg(&git)
                .current_dir(home.folder.path())
                .status()
                .unwrap()
                .success()
        );
        fs::write(git.join("info/exclude"), "*\n!src/\n!src/shared.rs\n").unwrap();
        text(&home.run(&[
            "here",
            "--project",
            "sync-fixture",
            "--role",
            role,
            "--harness",
            "codex",
            "--yes",
        ]));
    }

    let sync_lead = || {
        lead.agent(
            &[
                "sync-check",
                "--repo",
                "acme-app",
                "--branch",
                "main",
                "--paths",
                "src/shared.rs",
                "src/lead.rs",
            ],
            "",
        )
    };
    assert_eq!(sync_lead()["overlaps"], json!([]));
    let build_paths = json!({"repo":"acme-app", "branch":"feature", "paths":["src/shared.rs", "src/build.rs", "src/shared.rs"]});
    let overlap = build.memory_tool("postquay_sync_check", build_paths.clone());
    assert_eq!(overlap["registered"], 2);
    assert_eq!(
        overlap["overlaps"],
        json!([{"path":"src/shared.rs","roles":["lead"]}])
    );
    assert_eq!(overlap["peers"], json!({"lead":"main"}));
    assert_eq!(
        build.agent(&["sync-check", "--stdin"], &build_paths.to_string()),
        overlap
    );
    assert_eq!(
        docs.agent(
            &[
                "sync-check",
                "--repo",
                "acme-infra",
                "--branch",
                "main",
                "--paths",
                "src/shared.rs"
            ],
            ""
        )["overlaps"],
        json!([])
    );
    assert_eq!(
        sync_lead()["overlaps"],
        json!([{"path":"src/shared.rs","roles":["build"]}])
    );

    let (failed, wrong_repo) = docs.mcp_tool("postquay_sync_check", build_paths.clone());
    assert!(failed);
    assert_eq!(wrong_repo["code"], "invalid_payload");
    for path in [
        "../outside",
        "/absolute",
        "src//file",
        "C:/outside",
        "src\\file",
    ] {
        let (failed, error) = build.mcp_tool(
            "postquay_sync_check",
            json!({"repo":"acme-app","branch":"feature","paths":[path]}),
        );
        assert!(failed, "{path}");
        assert_eq!(error["code"], "invalid_payload");
    }
    let synthetic = format!("AKIA{}", "V".repeat(16));
    let (failed, error) = build.mcp_tool(
        "postquay_sync_check",
        json!({"repo":"acme-app","branch":"feature","paths":[format!("src/{synthetic}.rs")]}),
    );
    assert!(failed);
    assert_eq!(error["code"], "content_policy_rejected");
    assert!(!error.to_string().contains(&synthetic));

    assert!(
        Command::new("git")
            .args(["symbolic-ref", "HEAD", "refs/heads/next"])
            .current_dir(build.folder.path())
            .status()
            .unwrap()
            .success()
    );
    text(&build.run(&[
        "here",
        "--project",
        "sync-fixture",
        "--role",
        "build",
        "--harness",
        "codex",
        "--yes",
    ]));
    assert_eq!(sync_lead()["overlaps"], json!([]));

    let cleared = build.agent(
        &[
            "sync-check",
            "--repo",
            "acme-app",
            "--branch",
            "next",
            "--clear",
        ],
        "",
    );
    assert_eq!(cleared["registered"], 0);
    assert_eq!(sync_lead()["overlaps"], json!([]));

    fs::create_dir_all(build.folder.path().join("src")).unwrap();
    fs::write(build.folder.path().join("src/shared.rs"), "synthetic\n").unwrap();
    let local = build.agent(&["sync-check", "--from-git"], "");
    assert_eq!(local["branch"], "next");
    assert_eq!(local["registered"], 1);
    assert_eq!(local["overlaps"], overlap["overlaps"]);
    build.agent(&["job", "start", "--label", "fixture"], "");
    build.agent(&["job", "finish", "--label", "fixture"], "");
    assert_eq!(sync_lead()["overlaps"], json!([]));

    build.agent(&["sync-check", "--from-git"], "");
    let replacement = Computer::new();
    text(&replacement.run(&["connect", &invite_link(&origin, "maya"), "--yes"]));
    text(&replacement.run(&[
        "role",
        "claim",
        "build",
        "--project",
        "sync-fixture",
        "--force-handover",
        "--harness",
        "codex",
    ]));
    let (failed, error) = build.mcp_tool("postquay_sync_check", build_paths);
    assert!(failed);
    assert_eq!(error["code"], "lease_revoked");
    assert_eq!(sync_lead()["overlaps"], json!([]));
}

#[test]
fn human_action_approval_wakes_the_waiting_role_with_a_signed_decision() {
    if !inside_disposable_keyring(
        "human_action_approval_wakes_the_waiting_role_with_a_signed_decision",
    ) {
        return;
    }
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use ring::signature::{ED25519, UnparsedPublicKey};
    use serde_json::json;

    unlock_keyring();
    let (server, origin) = start_server();
    let config = server
        .directory
        .as_ref()
        .unwrap()
        .path()
        .join("server.toml");
    let password = "synthetic violet bridge password";
    let response = support::server::agent()
        .post(&format!("{origin}/web/api/join/password"))
        .set("origin", "https://comms.example.test")
        .send_json(json!({
            "code":support::server::invite(server.address, "sam", None),
            "password":password,
        }))
        .unwrap();
    assert_eq!(response.status(), 204);

    let origin = server.pin_origin(&config);
    let server = server.restart();
    let lead = Computer::new();
    text(&lead.run(&["connect", &invite_link(&origin, "sam"), "--yes"]));
    text(&lead.run(&["project", "create", "approval-fleet", "--agent", "lead"]));
    text(&lead.run(&[
        "here",
        "--project",
        "approval-fleet",
        "--role",
        "lead",
        "--harness",
        "codex",
        "--yes",
    ]));
    let input = json!({
        "operation_id":uuid::Uuid::new_v4().to_string(),"action_class":"deploy",
        "target":"synthetic infrastructure","scope":"fixture production","digest":"ab".repeat(32),
    });
    let request = lead.agent(&["approval", "request", "--stdin"], &input.to_string());
    let id = request["request"]["request_id"].as_str().unwrap();
    assert!(request["decision"].is_null());
    let cli = [
        "server",
        "approve",
        id,
        "--operator",
        "sam",
        "--config",
        config.to_str().unwrap(),
        "--password-stdin",
        "--json",
    ];
    let rejected_proof = lead.run_in(lead.folder.path(), &cli, "synthetic wrong password\n");
    assert_eq!(error_code(&rejected_proof), "wrong_password");
    let mut waiter = Command::new(env!("CARGO_BIN_EXE_postquay"))
        .args([
            "run",
            env!("CARGO_BIN_EXE_postquay"),
            "agent",
            "wait",
            "--timeout",
            "20",
            "--json",
        ])
        .current_dir(lead.folder.path())
        .env("POSTQUAY_HOME", lead.home.path())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(200));
    assert!(waiter.try_wait().unwrap().is_none());
    let decided: Value = serde_json::from_str(&text(&lead.run_in(
        lead.folder.path(),
        &cli,
        &format!("{password}\n"),
    )))
    .unwrap();
    let result = waiter.wait_with_output().unwrap();
    assert_eq!(result.status.code(), Some(11), "{result:?}");
    let event: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(event["data"]["reason"], "approval_decided");
    let signed = &event["data"]["item"];
    assert_eq!(signed, &decided["data"]);
    assert_eq!(signed["result"], "approved");
    let key = URL_SAFE_NO_PAD
        .decode(signed["public_key"].as_str().unwrap())
        .unwrap();
    let signature = URL_SAFE_NO_PAD
        .decode(signed["signature"].as_str().unwrap())
        .unwrap();
    let payload = signed["signed_payload"].as_str().unwrap();
    let verify = UnparsedPublicKey::new(&ED25519, key);
    verify.verify(payload.as_bytes(), &signature).unwrap();
    let changed = payload.replace("fixture production", "fixture staging");
    assert_ne!(changed, payload);
    assert!(verify.verify(changed.as_bytes(), &signature).is_err());
    assert_eq!(
        lead.agent(&["approval", "request", "--stdin"], &input.to_string())["decision"],
        *signed
    );

    let mut changed_request = input.clone();
    changed_request["scope"] = json!("fixture staging");
    let (failed, mismatch) = lead.mcp_tool("postquay_approval_request", changed_request.clone());
    assert!(failed);
    assert_eq!(mismatch["code"], "operation_conflict");
    changed_request["operation_id"] = json!(uuid::Uuid::new_v4().to_string());
    let pending = lead.memory_tool("postquay_approval_request", changed_request);
    let reject_id = pending["request"]["request_id"].as_str().unwrap();
    let stored: Value = serde_json::from_str(&text(&lead.run_in(
        lead.folder.path(),
        &[
            "server",
            "approve",
            reject_id,
            "--reject",
            "--operator",
            "sam",
            "--config",
            config.to_str().unwrap(),
            "--password-stdin",
            "--json",
        ],
        &format!("{password}\n"),
    )))
    .unwrap();
    assert_eq!(stored["data"]["result"], "rejected");
    assert_eq!(stored["data"]["public_key"], signed["public_key"]);
    let server = server.restart();
    let queued = lead.run(&[
        "run",
        env!("CARGO_BIN_EXE_postquay"),
        "agent",
        "wait",
        "--timeout",
        "8",
        "--json",
    ]);
    assert_eq!(queued.status.code(), Some(11), "{queued:?}");
    let queued: Value = serde_json::from_slice(&queued.stdout).unwrap();
    assert_eq!(queued["data"]["item"], stored["data"]);
    let event_count: i64 = server.open_db().query_row(
        "SELECT count(*) FROM events WHERE kind = 'human_decision' AND json_extract(payload, '$.thread_id') = ?1",
        [id], |row| row.get(0),
    ).unwrap();
    assert_eq!(event_count, 1);
}

#[test]
fn cockpit_delivery_wakes_the_waiting_role() {
    if !inside_disposable_keyring("cockpit_delivery_wakes_the_waiting_role") {
        return;
    }
    unlock_keyring();
    let (server, _) = start_server();
    let config = server
        .directory
        .as_ref()
        .unwrap()
        .path()
        .join("server.toml");
    let origin = server.pin_origin(&config);
    let server = server.restart();
    let agent = support::server::agent();
    let response = agent
        .post(&format!("{origin}/web/api/join/password"))
        .set("origin", &origin)
        .send_json(serde_json::json!({
            "code":support::server::invite(server.address, "sam", None),
            "password":"synthetic violet bridge password",
        }))
        .unwrap();
    assert_eq!(response.status(), 204);
    let cookies = response
        .all("set-cookie")
        .into_iter()
        .map(|line| line.split(';').next().unwrap())
        .collect::<Vec<_>>();
    let csrf = cookies
        .iter()
        .find_map(|cookie| cookie.strip_prefix("postquay-csrf="))
        .unwrap();

    let workstation = Computer::new();
    text(&workstation.run(&["connect", &invite_link(&origin, "sam"), "--yes"]));
    text(&workstation.run(&["project", "create", "cockpit-fleet", "--agent", "build"]));
    text(&workstation.run(&[
        "here",
        "--project",
        "cockpit-fleet",
        "--role",
        "build",
        "--harness",
        "codex",
        "--yes",
    ]));
    let mut waiter = Command::new(env!("CARGO_BIN_EXE_postquay"))
        .args([
            "run",
            env!("CARGO_BIN_EXE_postquay"),
            "agent",
            "wait",
            "--timeout",
            "20",
            "--json",
        ])
        .current_dir(workstation.folder.path())
        .env("POSTQUAY_HOME", workstation.home.path())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(200));
    assert!(waiter.try_wait().unwrap().is_none());
    let sent: Value = agent
        .post(&format!("{origin}/web/api/fleet/cockpit-fleet/send"))
        .set("origin", &origin)
        .set("cookie", &cookies.join("; "))
        .set("x-postquay-csrf", csrf)
        .send_json(serde_json::json!({
            "operation_id":uuid::Uuid::new_v4().to_string(),
            "destination":{"kind":"role","name":"build"},
            "subject":"Fixture checkpoint",
            "body":"Synthetic build checkpoint is open.",
        }))
        .unwrap()
        .into_json()
        .unwrap();
    assert_eq!(sent["sent"], 1, "{sent}");
    let wake = waiter.wait_with_output().unwrap();
    assert_eq!(wake.status.code(), Some(10), "{wake:?}");
    let notice: Value = serde_json::from_slice(&wake.stdout).unwrap();
    assert_eq!(
        notice["data"]["item"]["message_id"], sent["message_ids"][0],
        "{notice}"
    );
    let thread = workstation.agent(&["thread", sent["message_ids"][0].as_str().unwrap()], "");
    assert_eq!(
        thread["messages"][0]["body"],
        "Synthetic build checkpoint is open."
    );

    let post = |action: &str, data: Value| {
        agent
            .post(&format!("{origin}/web/api/fleet/cockpit-fleet/{action}"))
            .set("origin", &origin)
            .set("cookie", &cookies.join("; "))
            .set("x-postquay-csrf", csrf)
            .send_json(data)
            .map_err(Box::new)
    };
    let instruction = serde_json::json!({
        "operation_id":uuid::Uuid::new_v4().to_string(),
        "destination":{"kind":"roles","names":["build"]},
        "subject":"Fixture instruction","body":"Keep synthetic changes on hold.",
    });
    let count = || {
        server
            .open_db()
            .query_row("SELECT count(*) FROM messages", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap()
    };
    let original = count();
    let preview = || -> Value {
        post("instruction-preview", instruction.clone())
            .unwrap()
            .into_json()
            .unwrap()
    };
    let proof = preview();
    assert_eq!(proof["project"], "cockpit-fleet");
    assert_eq!(proof["audience"], serde_json::json!(["build"]));
    assert_eq!(proof["body"], instruction["body"]);
    assert_eq!(count(), original);
    let confirmation = |request: &Value, proof: &Value| serde_json::json!({"request":request,"confirmation":proof["confirmation"]});
    let mut modified = instruction.clone();
    modified["body"] = serde_json::json!("The audience did not approve this text.");
    assert!(post("instruction-confirm", confirmation(&modified, &proof)).is_err());
    let teammate = Computer::new();
    text(&teammate.run(&["connect", &invite_link(&origin, "maya"), "--yes"]));
    let new_account: String = server
        .open_db()
        .query_row(
            "SELECT account_id FROM accounts WHERE subject = 'maya'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    text(&workstation.run(&["project", "grant", "cockpit-fleet", &new_account]));
    assert!(post("instruction-confirm", confirmation(&instruction, &proof)).is_err());
    assert_eq!(count(), original);
    let proof = preview();
    server
        .open_db()
        .execute(
            "UPDATE role_leases SET lease_epoch = lease_epoch + 1 WHERE role_name = 'build'",
            [],
        )
        .unwrap();
    assert!(post("instruction-confirm", confirmation(&instruction, &proof)).is_err());
    assert_eq!(count(), original);
    let input = confirmation(&instruction, &preview());
    let receipt: Value = post("instruction-confirm", input.clone())
        .unwrap()
        .into_json()
        .unwrap();
    assert_eq!(receipt["audience"], serde_json::json!(["build"]));
    assert_eq!(count(), original + 1);
    let repeated: Value = post("instruction-confirm", input)
        .unwrap()
        .into_json()
        .unwrap();
    assert_eq!(repeated["message_ids"], receipt["message_ids"]);
    assert_eq!(repeated["replayed"], true);
    assert_eq!(count(), original + 1);
}

fn wait_for_fixture(mut condition: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(25);
    while !condition() {
        assert!(
            std::time::Instant::now() < deadline,
            "fixture did not settle"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

fn configure_fixture_bridge(
    config: &Path,
    stub: &github_stub::Stub,
    project: &str,
    sender: &str,
    reviewer: &str,
    webhook: bool,
) {
    let directory = config.parent().unwrap();
    let token_file = directory.join("fixture-github-token");
    let secret_file = directory.join("fixture-github-webhook");
    for (path, secret) in [
        (&token_file, github_stub::TOKEN),
        (&secret_file, github_stub::SECRET),
    ] {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .unwrap();
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .unwrap();
        writeln!(file, "{secret}").unwrap();
    }
    let mut config = fs::OpenOptions::new().append(true).open(config).unwrap();
    writeln!(
        config,
        r#"
[[github_bridge]]
name = "fixture-provider"
organisation = "{ORG}"
project = "{project}"
repository = "fixture-owner/fixture-repo"
sender = "{sender}"
reviewer_role = "{reviewer}"
api_origin = "http://{}"
poll_seconds = 1
token_file = {token_file:?}"#,
        stub.address
    )
    .unwrap();
    if webhook {
        writeln!(config, "webhook_secret_file = {secret_file:?}").unwrap();
    }
}

#[test]
fn github_bridge_resumes_conditional_polling_and_wakes_the_reviewer() {
    if !inside_disposable_keyring(
        "github_bridge_resumes_conditional_polling_and_wakes_the_reviewer",
    ) {
        return;
    }
    use serde_json::json;
    use std::time::Duration;

    unlock_keyring();
    let stub = github_stub::Stub::start();
    let (server, origin) = start_server();
    let reviewer = Computer::new();
    text(&reviewer.run(&["connect", &invite_link(&origin, "sam"), "--yes"]));
    text(&reviewer.run(&["project", "create", "bridge-fleet", "--agent", "review"]));
    text(&reviewer.run(&[
        "here",
        "--project",
        "bridge-fleet",
        "--role",
        "review",
        "--harness",
        "codex",
        "--yes",
    ]));
    let config = server
        .directory
        .as_ref()
        .unwrap()
        .path()
        .join("server.toml");
    server.pin_origin_as(&config, "https://comms.example.test");
    configure_fixture_bridge(&config, &stub, "bridge-fleet", "review", "review", true);
    let server = server.restart();
    let origin = format!("http://{}", server.address);
    wait_for_fixture(|| {
        stub.requests.lock().unwrap().iter().any(|request| {
            request.path.contains("/pulls?")
                && request.status == 304
                && request.etag.as_deref() == Some("\"00aa\"")
        })
    });
    let mut waiter = Command::new(env!("CARGO_BIN_EXE_postquay"))
        .args([
            "run",
            env!("CARGO_BIN_EXE_postquay"),
            "agent",
            "wait",
            "--timeout",
            "20",
            "--json",
        ])
        .current_dir(reviewer.folder.path())
        .env("POSTQUAY_HOME", reviewer.home.path())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(200));
    assert!(waiter.try_wait().unwrap().is_none());
    stub.phase(1);
    let wake = waiter.wait_with_output().unwrap();
    assert_eq!(wake.status.code(), Some(10), "{wake:?}");
    let envelope: Value = serde_json::from_slice(&wake.stdout).unwrap();
    let message = envelope["data"]["item"]["message_id"].as_str().unwrap();
    let thread = reviewer.agent(&["thread", message], "");
    assert_eq!(thread["messages"][0]["subject"], "GitHub PR opened");
    let count = |server: &TestServer| -> i64 {
        server
            .open_db()
            .query_row("SELECT count(*) FROM github_bridge_deliveries", [], |row| {
                row.get(0)
            })
            .unwrap()
    };
    wait_for_fixture(|| count(&server) == 3);
    wait_for_fixture(|| {
        stub.requests
            .lock()
            .unwrap()
            .iter()
            .any(|request| request.path.contains("check-runs") && request.status == 304)
    });

    let history_before_restart = stub.requests.lock().unwrap().len();
    let (status, first_logs, directory) = server.stop_keep_directory();
    assert!(status.unwrap().success());
    let server = TestServer::start(&config, directory);
    wait_until_ready(server.address);
    wait_for_fixture(|| {
        stub.requests
            .lock()
            .unwrap()
            .iter()
            .skip(history_before_restart)
            .any(|request| {
                request.path.contains("/pulls?")
                    && request.status == 304
                    && request.etag.as_deref() == Some("\"11aa\"")
            })
    });
    assert_eq!(count(&server), 3);

    stub.phase(2);
    wait_for_fixture(|| {
        stub.requests
            .lock()
            .unwrap()
            .iter()
            .any(|request| request.status == 429)
    });
    wait_for_fixture(|| {
        server
            .open_db()
            .query_row("SELECT failures FROM github_bridge_poll", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap_or_default()
            > 0
    });
    let (status, limited_logs, directory) = server.stop_keep_directory();
    assert!(status.unwrap().success());
    let server = TestServer::start(&config, directory);
    wait_until_ready(server.address);
    stub.phase(3);
    wait_for_fixture(|| count(&server) == 6);
    {
        let history = stub.requests.lock().unwrap();
        let limited = history
            .iter()
            .position(|request| request.status == 429)
            .unwrap();
        assert!(
            history[limited + 1].at.duration_since(history[limited].at) >= Duration::from_secs(3)
        );
        assert!(history.iter().all(|request| request.authorised));
    }

    let hook = |repository: &str, number: u64| {
        json!({
        "repository":{"full_name":repository},"action":"opened",
        "pull_request":{"number":number,"state":"open","head":{"sha":github_stub::SHA},"title":github_stub::TOKEN},
    }).to_string()
    };
    let client = support::server::agent();
    let deliver = |body: &str, signature: &str| {
        let path = format!("{origin}/v1/integrations/github/fixture-provider");
        let response = client
            .post(&path)
            .set("content-type", "application/json")
            .set("x-github-event", "pull_request")
            .set("x-hub-signature-256", signature)
            .send_string(body);
        match response {
            Ok(response) | Err(ureq::Error::Status(_, response)) => {
                let status = response.status();
                let text = response.into_string().unwrap();
                assert!(!text.contains(github_stub::TOKEN));
                assert!(!text.contains(github_stub::SECRET));
                status
            }
            Err(error) => panic!("loopback webhook: {error}"),
        }
    };
    let body = hook("fixture-owner/fixture-repo", 33);
    assert_eq!(deliver(&body, &github_stub::signed("{}")), 403);
    let wrong = hook("other-fixture/other-repo", 33);
    assert_eq!(deliver(&wrong, &github_stub::signed(&wrong)), 404);
    let replay = hook("fixture-owner/fixture-repo", 32);
    assert_eq!(deliver(&replay, &github_stub::signed(&replay)), 204);
    assert_eq!(count(&server), 6);
    assert_eq!(deliver(&body, &github_stub::signed(&body)), 204);
    assert_eq!(deliver(&body, &github_stub::signed(&body)), 204);
    assert_eq!(count(&server), 7);

    stub.phase(4);
    wait_for_fixture(|| count(&server) == 8);
    assert!(
        stub.requests
            .lock()
            .unwrap()
            .iter()
            .any(|request| { request.path.contains("check-runs") && request.status == 429 })
    );
    let durable = support::leak::stored(&server.database());
    let (status, final_logs) = server.stop_gracefully();
    assert!(status.unwrap().success());
    for observed in [&first_logs, &limited_logs, &final_logs, &durable] {
        assert!(!observed.contains(github_stub::TOKEN));
        assert!(!observed.contains(github_stub::SECRET));
    }
}
