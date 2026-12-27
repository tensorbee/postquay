//! The commands a new person types: `connect`, `here`, `run` and `web`.
//!
//! The test runs the real client and server inside a disposable Secret Service
//! and home, so it is Linux-only; no real keyring, browser or agent is used.

#![cfg(target_os = "linux")]

mod support;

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

const TEST_NAME: &str = "a_new_person_needs_one_link_and_two_commands";
const MARKER: &str = "POSTQUAY_ONBOARD_INNER";
const ORG: &str = "00000000-0000-4000-8000-0000000000a1";

/// Run this test again inside a private keyring. True means we are inside.
fn inside_disposable_keyring() -> bool {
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
        eprintln!("SKIPPED: no disposable Secret Service");
        return false;
    }
    let temp = private_tempdir();
    let folder = |name: &str| {
        let path = temp.path().join(name);
        fs::create_dir(&path).expect("folder");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).expect("chmod");
        path
    };
    let status = Command::new("dbus-run-session")
        .arg("--")
        .arg(std::env::current_exe().expect("test binary"))
        .args([TEST_NAME, "--exact", "--nocapture"])
        .env(MARKER, "1")
        .env("HOME", temp.path())
        .env("XDG_RUNTIME_DIR", folder("run"))
        .env("XDG_DATA_HOME", folder("data"))
        .env("XDG_CONFIG_HOME", folder("config"))
        .env("XDG_CACHE_HOME", folder("cache"))
        .env_remove("POSTQUAY_HOME")
        .status()
        .expect("run dbus-run-session");
    assert!(status.success(), "the inner test failed");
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

impl Drop for Computer {
    fn drop(&mut self) {
        let _ = Command::new(env!("CARGO_BIN_EXE_postquay"))
            .args(["service", "stop"])
            .env("POSTQUAY_HOME", self.home.path())
            .output();
    }
}

fn text(output: &Output) -> String {
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        output.status.success(),
        "{text}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    text
}

fn error_code(output: &Output) -> String {
    let value: Value = serde_json::from_slice(&output.stdout).expect("an error envelope");
    value["error"]["code"].as_str().expect("code").to_owned()
}

#[test]
fn a_new_person_needs_one_link_and_two_commands() {
    if !inside_disposable_keyring() {
        return;
    }
    unlock_keyring();
    let directory = private_tempdir();
    let config = directory.path().join("server.toml");
    let seeds = [OrganisationSeed {
        id: ORG,
        name: "Acme Tools",
        admin: "sam",
    }];
    fs::write(
        &config,
        config_text(directory.path(), "127.0.0.1:0", &seeds),
    )
    .expect("config");
    let server = TestServer::start(&config, directory);
    wait_until_ready(server.address);
    let origin = format!("http://{}", server.address);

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

    // A computer the server disconnected says so, and a new link brings the
    // same profile and folders back.
    let profiles = |computer: &Computer| -> Vec<serde_json::Value> {
        let listed = text(&computer.run(&["profile", "list", "--all", "--json"]));
        let listed: serde_json::Value = serde_json::from_str(&listed).expect("profiles");
        listed["data"]["profiles"]
            .as_array()
            .expect("profiles")
            .clone()
    };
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
    let refused = maya.run_in(other.path(), &["here", "--yes"], "");
    assert_eq!(error_code(&refused), "reauth_required");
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

    // A folder nobody set up says what to do.
    let empty = private_tempdir();
    let refused = sam.run_in(empty.path(), &["run", "true"], "");
    assert!(!refused.status.success());
    let shown = String::from_utf8_lossy(&refused.stdout).into_owned()
        + &String::from_utf8_lossy(&refused.stderr);
    assert!(shown.contains("postquay here"), "{shown}");
}
