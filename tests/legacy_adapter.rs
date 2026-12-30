//! F-054 legacy share adapter acceptance.
//!
//! Every share here is synthetic and lives under a disposable temp directory
//! (S10-O1). No real Desktop/comms share, credential or channel is used. The
//! attach/detach/status half runs on every platform; the two-daemon
//! interoperability half runs on Unix, where an approved agent session exists.

mod support;
use support::agent::scratch;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::thread::sleep;
use std::time::{Duration, Instant};
use support::agent::{self, ServiceGuard};
use uuid::Uuid;

const CHANNEL: &str = "11111111-1111-4111-8111-111111111111";
const OTHER_CHANNEL: &str = "22222222-2222-4222-8222-222222222222";
const BODY_MARKER: &str = "SYNTHETIC_LEGACY_BODY_5f054";
const SUBJECT_MARKER: &str = "SYNTHETIC_LEGACY_SUBJECT_5f054";
#[cfg(unix)]
const ATTACHMENT_BYTES: &[u8] = b"synthetic legacy attachment bytes";

fn hex_sha(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn channel_json(channel_id: &str) -> String {
    json!({
        "protocol_version": 1,
        "channel_id": channel_id,
        "roles": ["OWNER", "INFRA"],
        "poll_interval_ms": 250,
        "created_at": "2026-01-02T03:04:05.678Z",
    })
    .to_string()
}

fn make_share(root: &Path, channel_id: &str) {
    fs::create_dir_all(root.join("OWNER")).expect("owner role");
    fs::create_dir_all(root.join("INFRA")).expect("infra role");
    fs::write(root.join("channel.json"), channel_json(channel_id)).expect("channel");
    fs::write(root.join("PROTOCOL.md"), b"synthetic protocol description").expect("doc");
}

fn manifest_digest(files: &[(String, u64, String)]) -> String {
    let mut hasher = Sha256::new();
    let mut first = true;
    for (offset, (name, size, sha)) in files.iter().enumerate() {
        for field in [
            (offset + 1).to_string(),
            name.clone(),
            size.to_string(),
            sha.clone(),
        ] {
            if !first {
                hasher.update([0]);
            }
            hasher.update(field.as_bytes());
            first = false;
        }
    }
    format!("{:x}", hasher.finalize())
}

/// Write one complete peer message directory with the F-028 manifest rule.
#[allow(clippy::too_many_arguments)]
fn write_peer_message(
    share: &Path,
    role: &str,
    id: &str,
    thread_id: &str,
    parent_id: Option<&str>,
    kind: &str,
    created_at: &str,
    body: &[u8],
    attachments: &[(&str, &[u8])],
) -> String {
    let dir = share.join(role).join(id);
    fs::create_dir_all(&dir).expect("message dir");
    fs::write(dir.join("body.txt"), body).expect("body");
    let message = json!({
        "message_id": id,
        "thread_id": thread_id,
        "parent_id": parent_id,
        "sender_role": role,
        "recipient_role": if role == "OWNER" { "INFRA" } else { "OWNER" },
        "kind": kind,
        "subject": SUBJECT_MARKER,
        "requires_response": kind == "question",
        "created_at": created_at,
        "body_file": "body.txt",
    })
    .to_string();
    fs::write(dir.join("message.json"), &message).expect("message");
    let mut files: Vec<(String, u64, String)> = vec![
        (
            "message.json".to_owned(),
            message.len() as u64,
            hex_sha(message.as_bytes()),
        ),
        ("body.txt".to_owned(), body.len() as u64, hex_sha(body)),
    ];
    for (name, bytes) in attachments {
        fs::write(dir.join(name), bytes).expect("attachment");
        files.push(((*name).to_owned(), bytes.len() as u64, hex_sha(bytes)));
    }
    let digest = manifest_digest(&files);
    let manifest = json!({
        "files": files
            .iter()
            .map(|(name, size, sha)| json!({
                "name": name,
                "size_bytes": size,
                "sha256": sha,
            }))
            .collect::<Vec<_>>(),
        "manifest_digest": digest,
    })
    .to_string();
    fs::write(dir.join("manifest.json"), manifest).expect("manifest");
    digest
}

/// Count the regular files in the private spool root (never the `tmp` subdir).
fn spool_files(home: &Path) -> usize {
    fs::read_dir(home.join("spool"))
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok())
                .filter(|entry| entry.path().is_file())
                .count()
        })
        .unwrap_or(0)
}

struct Node {
    home: PathBuf,
    guard: Option<ServiceGuard>,
}

impl Drop for Node {
    fn drop(&mut self) {
        self.guard.take();
        agent::cleanup(&self.home);
    }
}

fn node() -> Node {
    let home = agent::home();
    fs::create_dir_all(&home).expect("state dir");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).expect("chmod");
    }
    let guard = agent::start(&home);
    agent::wait_ready(&home);
    Node {
        home,
        guard: Some(guard),
    }
}

fn run_json(home: &Path, args: &[&str]) -> (Value, Option<i32>) {
    let output = agent::run(home, args);
    let value = agent::envelope(&output);
    (value, output.status.code())
}

fn create_channel(node: &Node, name: &str, agent_name: &str) {
    let output = agent::run(
        &node.home,
        &["channel", "create", name, "--agent", agent_name],
    );
    assert!(
        output.status.success(),
        "channel create: {}",
        String::from_utf8_lossy(&output.stdout)
    );
}

fn attach(node: &Node, share: &Path, role: &str, channel: &str, map: &str) -> (Value, Option<i32>) {
    run_json(
        &node.home,
        &[
            "legacy",
            "attach",
            "--share",
            share.to_str().expect("share path"),
            "--role",
            role,
            "--channel",
            channel,
            "--map",
            map,
            "--json",
        ],
    )
}

fn start_channel(node: &Node, channel: &str) -> (Value, Option<i32>) {
    run_json(&node.home, &["channel", "start", channel])
}

fn stop_channel(node: &Node, channel: &str) -> (Value, Option<i32>) {
    run_json(&node.home, &["channel", "stop", channel])
}

fn status(node: &Node, channel: Option<&str>) -> Value {
    let mut args = vec!["legacy", "status"];
    if let Some(channel) = channel {
        args.push("--channel");
        args.push(channel);
    }
    args.push("--json");
    let (value, _) = run_json(&node.home, &args);
    value
}

fn wait_for(what: &str, mut predicate: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if predicate() {
            return;
        }
        if Instant::now() >= deadline {
            panic!("timed out waiting for {what}");
        }
        sleep(Duration::from_millis(50));
    }
}

fn journal(home: &Path) -> rusqlite::Connection {
    support::server::open_db(home.join("journal.sqlite"))
}

/// A shared channel with the name of a local one, as when a team moves over.
fn add_shared_namesake(connection: &rusqlite::Connection, name: &str) {
    connection
        .execute(
            "INSERT INTO profiles
             (profile_id, name, origin, organisation_id, organisation_name, subject,
              account_id, device_id, credential_ref, desired_state, observed_state,
              last_error, created_at, updated_at)
             VALUES ('00000000-0000-4000-8000-0000000000f1', 'ops',
                     'https://comms.example.test',
                     '00000000-0000-4000-8000-000000000001', 'Synthetic', 'subject',
                     '00000000-0000-4000-8000-0000000000a1',
                     '00000000-0000-4000-8000-0000000000d1', NULL, 'signed_out',
                     'signed_out', NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            [],
        )
        .expect("profile");
    connection
        .execute(
            "INSERT INTO channels
             (channel_id, generation, name, desired_state, observed_state,
              policy_revision, profile_id, remote_channel_id, created_at, updated_at)
             VALUES ('00000000-0000-4000-8000-0000000000c2', 1, ?1, 'stopped', 'stopped', 0,
                     '00000000-0000-4000-8000-0000000000f1',
                     '00000000-0000-4000-8000-0000000000c1',
                     '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            [name],
        )
        .expect("shared channel");
}

fn count(connection: &rusqlite::Connection, table: &str, channel_id: &str) -> i64 {
    connection
        .query_row(
            &format!("SELECT count(*) FROM {table} WHERE channel_id = ?1"),
            rusqlite::params![channel_id],
            |row| row.get(0),
        )
        .expect("count")
}

fn channel_id(node: &Node, channel: &str) -> String {
    let connection = journal(&node.home);
    connection
        .query_row(
            "SELECT channel_id FROM channels WHERE name = ?1",
            rusqlite::params![channel],
            |row| row.get(0),
        )
        .expect("channel id")
}

#[test]
fn attach_status_start_detach_keeps_history_and_never_writes_a_peer_role() {
    let root = scratch::dir(format!("pq-f054-{}", Uuid::new_v4()));
    let share = root.join("share");
    make_share(&share, CHANNEL);
    let node = node();
    create_channel(&node, "cleanroom", "owner");
    create_channel(&node, "other", "owner");
    let not_ours = || {
        let mut entries = entry_set(&share);
        entries.retain(|(path, _)| !path.starts_with("OWNER"));
        entries
    };
    let before = not_ours();

    let (attached, code) = attach(
        &node,
        &share,
        "OWNER",
        "cleanroom",
        "OWNER=owner,INFRA=infra",
    );
    assert_eq!(code, Some(0), "{attached}");
    assert_eq!(attached["data"]["role"], "OWNER");
    assert_eq!(attached["data"]["state"], "idle");

    let value = status(&node, Some("cleanroom"));
    assert_eq!(value["data"]["attachments"][0]["state"], "idle");
    assert_eq!(value["data"]["attachments"][0]["role"], "OWNER");

    let (started, code) = start_channel(&node, "cleanroom");
    assert_eq!(code, Some(0), "{started}");
    wait_for("running adapter", || {
        status(&node, Some("cleanroom"))["data"]["attachments"][0]["state"] == "running"
    });

    // Starting it again changes nothing: it holds the lock of its role itself.
    let (again, code) = start_channel(&node, "cleanroom");
    assert_eq!(code, Some(0), "{again}");
    let now = status(&node, Some("cleanroom"));
    assert_eq!(now["data"]["attachments"][0]["state"], "running", "{now}");

    // The same channel cannot be attached twice in one home.
    let (already, code) = attach(
        &node,
        &share,
        "OWNER",
        "cleanroom",
        "OWNER=owner,INFRA=infra",
    );
    assert_eq!(code, Some(6), "{already}");
    assert_eq!(already["error"]["code"], "legacy_conflict");
    assert_eq!(already["error"]["details"]["reason"], "already_attached");

    // A bad map is refused before any share write.
    let (bad_map, code) = attach(&node, &share, "OWNER", "other", "OWNER=owner,INFRA=owner");
    assert_eq!(code, Some(2), "{bad_map}");
    assert_eq!(bad_map["error"]["code"], "legacy_role_map_conflict");

    let channel = channel_id(&node, "cleanroom");
    let connection = journal(&node.home);
    connection
        .execute(
            "INSERT INTO messages
             (channel_id, message_id, thread_id, sender_agent_id, kind,
              requires_response, subject, body, created_at)
             VALUES (?1, ?2, ?2, (SELECT agent_id FROM memberships
                                  WHERE channel_id = ?1 AND display_name = 'owner'),
                     'question', 1, ?3, ?4, '2026-01-02T03:04:05.678Z')",
            rusqlite::params![
                channel,
                Uuid::new_v4().to_string(),
                SUBJECT_MARKER,
                BODY_MARKER
            ],
        )
        .expect("local message");

    add_shared_namesake(&connection, "cleanroom");
    let shown = status(&node, Some("cleanroom"));
    assert_eq!(shown["ok"], true, "{shown}");
    let (detached, code) = run_json(
        &node.home,
        &["legacy", "detach", "--channel", "cleanroom", "--json"],
    );
    assert_eq!(code, Some(0), "{detached}");
    assert_eq!(detached["data"]["detached"], true);
    let connection = journal(&node.home);
    assert_eq!(count(&connection, "messages", &channel), 1, "history stays");
    assert_eq!(
        connection
            .query_row(
                "SELECT count(*) FROM legacy_attachments WHERE channel_id = ?1",
                rusqlite::params![channel],
                |row| row.get::<_, i64>(0)
            )
            .expect("attachments"),
        0
    );
    // Detach never deletes share content and never writes to the peer role.
    assert!(share.join("OWNER").is_dir());
    assert!(share.join("INFRA").is_dir());
    assert_eq!(not_ours(), before);

    let (stopped, code) = run_json(
        &node.home,
        &["legacy", "status", "--channel", "cleanroom", "--json"],
    );
    assert_eq!(code, Some(6), "{stopped}");
    assert_eq!(stopped["error"]["code"], "legacy_conflict");
    assert_eq!(stopped["error"]["details"]["reason"], "not_attached");
    fs::remove_dir_all(&root).ok();
}

/// Every entry name and size under a directory tree, in stable order. Reading a
/// directory never changes its mtime, so a stable set proves a command created
/// nothing.
fn entry_set(root: &Path) -> Vec<(String, u64)> {
    fn walk(root: &Path, path: &Path, out: &mut Vec<(String, u64)>) {
        let mut entries: Vec<_> = fs::read_dir(path)
            .expect("read dir")
            .map(|entry| entry.expect("entry"))
            .collect();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let metadata = fs::symlink_metadata(entry.path()).expect("metadata");
            let relative = entry
                .path()
                .strip_prefix(root)
                .expect("relative")
                .to_string_lossy()
                .into_owned();
            out.push((relative, metadata.len()));
            if metadata.is_dir() {
                walk(root, &entry.path(), out);
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out
}

/// Finding 3 (S10-R10): attach records only the local binding. It never takes
/// the role lock, removes a temporary or creates anything in the share; the
/// started adapter owns every write.
#[test]
fn attach_is_read_only_and_never_creates_a_lock() {
    let root = scratch::dir(format!("pq-f054-{}", Uuid::new_v4()));
    let share = root.join("share");
    make_share(&share, CHANNEL);
    let node = node();
    create_channel(&node, "cleanroom", "owner");
    let before = entry_set(&share);
    let (attached, code) = attach(
        &node,
        &share,
        "OWNER",
        "cleanroom",
        "OWNER=owner,INFRA=infra",
    );
    assert_eq!(code, Some(0), "{attached}");
    assert_eq!(attached["data"]["state"], "idle");
    assert_eq!(
        entry_set(&share),
        before,
        "attach must not create, lock or rename anything in the share"
    );
    assert!(!share.join("OWNER").join(".lock").exists());
    assert!(!share.join("INFRA").join(".lock").exists());
    fs::remove_dir_all(&root).ok();
}

#[test]
fn attach_refuses_remote_running_pending_and_invalid_shares() {
    let root = scratch::dir(format!("pq-f054-{}", Uuid::new_v4()));
    let share = root.join("share");
    make_share(&share, CHANNEL);
    let node = node();
    create_channel(&node, "cleanroom", "owner");
    create_channel(&node, "other", "owner");

    // A running channel is not isolated.
    let (started, code) = start_channel(&node, "cleanroom");
    assert_eq!(code, Some(0), "{started}");
    let (running, code) = attach(
        &node,
        &share,
        "OWNER",
        "cleanroom",
        "OWNER=owner,INFRA=infra",
    );
    assert_eq!(code, Some(2), "{running}");
    assert_eq!(running["error"]["code"], "legacy_not_isolated");
    assert_eq!(running["error"]["details"]["reason"], "running");
    stop_channel(&node, "cleanroom");

    // A missing share and an invalid descriptor reuse the F-053 refusals.
    let (missing, code) = attach(
        &node,
        &root.join("missing"),
        "OWNER",
        "cleanroom",
        "OWNER=owner,INFRA=infra",
    );
    assert_eq!(code, Some(4), "{missing}");
    assert_eq!(missing["error"]["code"], "legacy_share_unavailable");

    let broken = root.join("broken");
    fs::create_dir_all(broken.join("OWNER")).expect("owner");
    fs::create_dir_all(broken.join("INFRA")).expect("infra");
    fs::write(broken.join("channel.json"), b"{not json").expect("broken channel");
    let (invalid, code) = attach(
        &node,
        &broken,
        "OWNER",
        "cleanroom",
        "OWNER=owner,INFRA=infra",
    );
    assert_eq!(code, Some(2), "{invalid}");
    assert_eq!(invalid["error"]["code"], "legacy_channel_invalid");

    // A pending outbox row is not isolated either.
    let channel = channel_id(&node, "other");
    let connection = journal(&node.home);
    connection
        .execute(
            "INSERT INTO outbox
             (channel_id, sender_agent_id, operation_id, message_id, generation,
              digest, staged_files, state, result, created_at, updated_at)
             VALUES (?1, (SELECT agent_id FROM memberships
                          WHERE channel_id = ?1 AND display_name = 'owner'),
                     ?2, ?3, 1, 'digest', '', 'queued', '{}',
                     '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            rusqlite::params![
                channel,
                Uuid::new_v4().to_string(),
                Uuid::new_v4().to_string()
            ],
        )
        .expect("queued row");
    let (pending, code) = attach(&node, &share, "OWNER", "other", "OWNER=owner,INFRA=infra");
    assert_eq!(code, Some(2), "{pending}");
    assert_eq!(pending["error"]["code"], "legacy_not_isolated");
    assert_eq!(pending["error"]["details"]["reason"], "pending_work");
    fs::remove_dir_all(&root).ok();
}

#[test]
fn a_second_home_writer_is_refused_and_channel_mismatch_freezes() {
    let root = scratch::dir(format!("pq-f054-{}", Uuid::new_v4()));
    let share = root.join("share");
    make_share(&share, CHANNEL);
    let first = node();
    let second = node();
    create_channel(&first, "cleanroom", "owner");
    create_channel(&second, "cleanroom", "owner");

    let (attached, code) = attach(
        &first,
        &share,
        "OWNER",
        "cleanroom",
        "OWNER=owner,INFRA=infra",
    );
    assert_eq!(code, Some(0), "{attached}");
    let (started, code) = start_channel(&first, "cleanroom");
    assert_eq!(code, Some(0), "{started}");
    wait_for("first adapter running", || {
        status(&first, Some("cleanroom"))["data"]["attachments"][0]["state"] == "running"
    });

    // Attach is read-only (S10-R10): the second home can record the binding,
    // but starting it must refuse while the first adapter holds the role lock.
    let (attached_second, code) = attach(
        &second,
        &share,
        "OWNER",
        "cleanroom",
        "OWNER=owner,INFRA=infra",
    );
    assert_eq!(code, Some(0), "{attached_second}");
    let (locked, code) = start_channel(&second, "cleanroom");
    assert_eq!(code, Some(6), "{locked}");
    assert_eq!(locked["error"]["code"], "legacy_writer_conflict");
    let (detached, code) = run_json(
        &second.home,
        &["legacy", "detach", "--channel", "cleanroom", "--json"],
    );
    assert_eq!(code, Some(0), "{detached}");

    // The INFRA role is free.
    let (infra, code) = attach(
        &second,
        &share,
        "INFRA",
        "cleanroom",
        "OWNER=owner,INFRA=infra",
    );
    assert_eq!(code, Some(0), "{infra}");

    // A changed channel ID freezes writes and reports the mismatch.
    fs::write(share.join("channel.json"), channel_json(OTHER_CHANNEL)).expect("edit channel");
    wait_for("channel mismatch freeze", || {
        let value = status(&first, Some("cleanroom"));
        value["data"]["attachments"][0]["freeze_reason"] == "channel_mismatch"
    });
    let value = status(&first, Some("cleanroom"));
    assert_eq!(value["data"]["attachments"][0]["state"], "frozen");
    assert_eq!(
        value["data"]["attachments"][0]["last_error"],
        "legacy_channel_mismatch"
    );

    // A start that fails for it leaves the channel stopped, and gives the role
    // to whoever starts it next.
    let (refused, code) = start_channel(&first, "cleanroom");
    assert_ne!(code, Some(0), "{refused}");
    assert_eq!(refused["error"]["code"], "legacy_channel_mismatch");
    fs::write(share.join("channel.json"), channel_json(CHANNEL)).expect("restore channel");
    let (detached, code) = run_json(
        &second.home,
        &["legacy", "detach", "--channel", "cleanroom", "--json"],
    );
    assert_eq!(code, Some(0), "{detached}");
    let (attached, code) = attach(
        &second,
        &share,
        "OWNER",
        "cleanroom",
        "OWNER=owner,INFRA=infra",
    );
    assert_eq!(code, Some(0), "{attached}");
    let (started, code) = start_channel(&second, "cleanroom");
    assert_eq!(code, Some(0), "{started}");
    fs::remove_dir_all(&root).ok();
}

/// A drive that is mounted after the service began.
#[test]
fn a_share_that_was_missing_at_the_start_is_opened_when_it_comes() {
    let root = scratch::dir(format!("pq-f054-{}", Uuid::new_v4()));
    let share = root.join("share");
    make_share(&share, CHANNEL);
    let mut node = node();
    create_channel(&node, "cleanroom", "owner");
    let map = "OWNER=owner,INFRA=infra";
    let (attached, code) = attach(&node, &share, "OWNER", "cleanroom", map);
    assert_eq!(code, Some(0), "{attached}");
    let (started, code) = start_channel(&node, "cleanroom");
    assert_eq!(code, Some(0), "{started}");
    let (stopped, code) = run_json(&node.home, &["service", "stop"]);
    assert_eq!(code, Some(0), "{stopped}");
    let away = root.join("away");
    fs::rename(&share, &away).expect("unmount");
    node.guard = Some(agent::start(&node.home));
    agent::wait_ready(&node.home);
    let shown = || status(&node, Some("cleanroom"))["data"]["attachments"][0].clone();
    assert_eq!(shown()["state"], "frozen", "{}", shown());
    assert_eq!(shown()["freeze_reason"], "missing_mount");
    fs::rename(&away, &share).expect("mount");
    wait_for("the share opens", || shown()["state"] == "running");
    assert!(shown()["freeze_reason"].is_null(), "{}", shown());

    // A start that is refused stops the channel. Nothing opens the share for it
    // later, and no message is lost.
    let (stopped, code) = run_json(&node.home, &["service", "stop"]);
    assert_eq!(code, Some(0), "{stopped}");
    fs::rename(&share, &away).expect("unmount");
    node.guard = Some(agent::start(&node.home));
    agent::wait_ready(&node.home);
    let shown = || status(&node, Some("cleanroom"))["data"]["attachments"][0].clone();
    assert_eq!(shown()["state"], "frozen", "{}", shown());
    let (refused, code) = start_channel(&node, "cleanroom");
    assert_ne!(code, Some(0), "{refused}");
    assert_eq!(shown()["state"], "idle", "{}", shown());
    let id = Uuid::new_v4().to_string();
    let at = "2026-01-02T03:04:05.678Z";
    write_peer_message(
        &away,
        "INFRA",
        &id,
        &id,
        None,
        "question",
        at,
        b"synthetic",
        &[],
    );
    fs::rename(&away, &share).expect("mount");
    // Longer than it takes to look again.
    std::thread::sleep(Duration::from_secs(7));
    assert_eq!(shown()["state"], "idle", "{}", shown());
    let (started, code) = start_channel(&node, "cleanroom");
    assert_eq!(code, Some(0), "{started}");
    let channel = channel_id(&node, "cleanroom");
    wait_for("the message arrives", || {
        count(&journal(&node.home), "messages", &channel) == 1
    });
    fs::remove_dir_all(&root).ok();
}

#[test]
fn unsupported_operator_commands_answer_unsupported_legacy() {
    let root = scratch::dir(format!("pq-f054-{}", Uuid::new_v4()));
    let share = root.join("share");
    make_share(&share, CHANNEL);
    let node = node();
    create_channel(&node, "cleanroom", "owner");
    let (attached, code) = attach(
        &node,
        &share,
        "OWNER",
        "cleanroom",
        "OWNER=owner,INFRA=infra",
    );
    assert_eq!(code, Some(0), "{attached}");

    let ticket = Uuid::new_v4().to_string();
    let job = Uuid::new_v4().to_string();
    for args in [
        vec![
            "channel",
            "leave",
            "--profile",
            "eng",
            "--channel",
            "cleanroom",
            "--yes",
            "--json",
        ],
        vec![
            "channel",
            "account-leave",
            "--profile",
            "eng",
            "--channel",
            "cleanroom",
            "--yes",
            "--json",
        ],
        vec![
            "channel",
            "archive",
            "--profile",
            "eng",
            "--channel",
            "cleanroom",
            "--ticket",
            ticket.as_str(),
            "--confirm",
            "synthetic",
            "--json",
        ],
        vec![
            "channel",
            "restore",
            "--profile",
            "eng",
            "--channel",
            "cleanroom",
            "--ticket",
            ticket.as_str(),
            "--confirm",
            "synthetic",
            "--json",
        ],
        vec![
            "channel",
            "purge",
            "--profile",
            "eng",
            "--channel",
            "cleanroom",
            "--ticket",
            ticket.as_str(),
            "--confirm",
            "synthetic",
            "--json",
        ],
        vec![
            "channel",
            "purge-approve",
            "--profile",
            "eng",
            "--channel",
            "cleanroom",
            "--ticket",
            ticket.as_str(),
            "--json",
        ],
        vec![
            "coordination",
            "duty",
            "create",
            "--profile",
            "eng",
            "--channel",
            "cleanroom",
            "--name",
            "synthetic",
            "--json",
        ],
        vec![
            "agent",
            "rename",
            "--profile",
            "eng",
            "--channel",
            "cleanroom",
            "--agent-id",
            job.as_str(),
            "--name",
            "synthetic",
            "--operation-id",
            job.as_str(),
            "--json",
        ],
        vec![
            "agent",
            "assign",
            "--profile",
            "eng",
            "--channel",
            "cleanroom",
            "--agent-id",
            job.as_str(),
            "--account-id",
            job.as_str(),
            "--operation-id",
            job.as_str(),
            "--json",
        ],
        vec![
            "history",
            "preview",
            "--profile",
            "eng",
            "--channel",
            "cleanroom",
            "--scope",
            "server",
            "--older-than",
            "1h",
            "--json",
        ],
        vec![
            "history",
            "policy",
            "--profile",
            "eng",
            "--channel",
            "cleanroom",
            "--scope",
            "server",
            "--enable",
            "--json",
        ],
        vec![
            "history",
            "policy",
            "status",
            "--profile",
            "eng",
            "--channel",
            "cleanroom",
            "--json",
        ],
        vec!["history", "status", job.as_str(), "--json"],
        vec!["history", "cancel", job.as_str(), "--json"],
    ] {
        let (value, code) = run_json(&node.home, &args);
        assert_eq!(code, Some(2), "{args:?}: {value}");
        assert_eq!(value["error"]["code"], "unsupported_legacy", "{args:?}");
        assert!(
            value["error"]["details"]["capabilities"]
                .as_array()
                .expect("capabilities")
                .iter()
                .any(|capability| capability == "inbox"),
            "{args:?}"
        );
    }

    // A local-scope preview stays available on the attached channel.
    let (preview, code) = run_json(
        &node.home,
        &[
            "history",
            "preview",
            "--channel",
            "cleanroom",
            "--scope",
            "local",
            "--older-than",
            "1h",
            "--json",
        ],
    );
    assert_eq!(code, Some(0), "{preview}");
    assert_eq!(preview["data"]["scope"], "local");

    // The local policy status also stays available.
    let (policy, code) = run_json(
        &node.home,
        &[
            "history",
            "policy",
            "status",
            "--channel",
            "cleanroom",
            "--json",
        ],
    );
    assert_eq!(code, Some(0), "{policy}");
    assert_eq!(policy["data"]["scope"], "local");
    fs::remove_dir_all(&root).ok();
}

#[test]
fn a_peer_manifest_over_the_documented_file_count_is_reported_and_skipped() {
    let root = scratch::dir(format!("pq-f054-{}", Uuid::new_v4()));
    let share = root.join("share");
    make_share(&share, CHANNEL);
    let node = node();
    create_channel(&node, "cleanroom", "owner");
    let (attached, code) = attach(
        &node,
        &share,
        "INFRA",
        "cleanroom",
        "OWNER=owner,INFRA=infra",
    );
    assert_eq!(code, Some(0), "{attached}");

    // The documented v1 manifest carries message.json, body.txt and at most
    // sixteen attachments. A larger set is refused before any byte is copied.
    let message_id = Uuid::new_v4().to_string();
    let names: Vec<String> = (0..17).map(|index| format!("{index}.bin")).collect();
    let attachments: Vec<(&str, &[u8])> = names
        .iter()
        .map(|name| (name.as_str(), b"x" as &[u8]))
        .collect();
    write_peer_message(
        &share,
        "OWNER",
        &message_id,
        &message_id,
        None,
        "question",
        "2026-01-02T03:04:05.678Z",
        b"synthetic body",
        &attachments,
    );
    let (started, code) = start_channel(&node, "cleanroom");
    assert_eq!(code, Some(0), "{started}");
    let channel = channel_id(&node, "cleanroom");
    wait_for("file-count problem", || {
        status(&node, Some("cleanroom"))["data"]["attachments"][0]["last_error"].as_str()
            == Some("malformed_manifest")
    });
    let connection = journal(&node.home);
    assert_eq!(
        count(&connection, "messages", &channel),
        0,
        "nothing is ingested"
    );
    assert_eq!(count(&connection, "legacy_ingest", &channel), 0);
    assert_eq!(spool_files(&node.home), 0, "no byte is copied");
    fs::remove_dir_all(&root).ok();
}

#[test]
fn a_peer_manifest_over_the_per_file_bound_is_reported_and_copies_nothing() {
    let root = scratch::dir(format!("pq-f054-{}", Uuid::new_v4()));
    let share = root.join("share");
    make_share(&share, CHANNEL);
    let node = node();
    create_channel(&node, "cleanroom", "owner");
    let (attached, code) = attach(
        &node,
        &share,
        "INFRA",
        "cleanroom",
        "OWNER=owner,INFRA=infra",
    );
    assert_eq!(code, Some(0), "{attached}");

    // The manifest declares a 256 MiB + 1 attachment while the file itself is
    // tiny. The F-028 per-file bound is checked before the file is read.
    let message_id = Uuid::new_v4().to_string();
    let dir = share.join("OWNER").join(&message_id);
    fs::create_dir_all(&dir).expect("message dir");
    let body = b"synthetic body";
    fs::write(dir.join("body.txt"), body).expect("body");
    let message = json!({
        "message_id": message_id,
        "thread_id": message_id,
        "parent_id": null,
        "sender_role": "OWNER",
        "recipient_role": "INFRA",
        "kind": "question",
        "subject": SUBJECT_MARKER,
        "requires_response": true,
        "created_at": "2026-01-02T03:04:05.678Z",
        "body_file": "body.txt",
    })
    .to_string();
    fs::write(dir.join("message.json"), &message).expect("message");
    fs::write(dir.join("huge.bin"), b"x").expect("attachment");
    let declared_size = 256u64 * 1024 * 1024 + 1;
    let files = vec![
        (
            "message.json".to_owned(),
            message.len() as u64,
            hex_sha(message.as_bytes()),
        ),
        ("body.txt".to_owned(), body.len() as u64, hex_sha(body)),
        ("huge.bin".to_owned(), declared_size, "a".repeat(64)),
    ];
    let digest = manifest_digest(&files);
    let manifest = json!({
        "files": files
            .iter()
            .map(|(name, size, sha)| json!({
                "name": name,
                "size_bytes": size,
                "sha256": sha,
            }))
            .collect::<Vec<_>>(),
        "manifest_digest": digest,
    })
    .to_string();
    fs::write(dir.join("manifest.json"), manifest).expect("manifest");

    let (started, code) = start_channel(&node, "cleanroom");
    assert_eq!(code, Some(0), "{started}");
    let channel = channel_id(&node, "cleanroom");
    wait_for("per-file problem", || {
        status(&node, Some("cleanroom"))["data"]["attachments"][0]["last_error"].as_str()
            == Some("attachment_too_large")
    });
    let connection = journal(&node.home);
    assert_eq!(
        count(&connection, "messages", &channel),
        0,
        "nothing is ingested"
    );
    assert_eq!(count(&connection, "legacy_ingest", &channel), 0);
    assert_eq!(spool_files(&node.home), 0, "no byte is copied");
    fs::remove_dir_all(&root).ok();
}

#[test]
fn a_reply_waiting_for_its_parent_leaves_no_spool_copies_and_is_ingested_once() {
    let root = scratch::dir(format!("pq-f054-{}", Uuid::new_v4()));
    let share = root.join("share");
    make_share(&share, CHANNEL);
    let node = node();
    create_channel(&node, "cleanroom", "owner");
    let (attached, code) = attach(
        &node,
        &share,
        "INFRA",
        "cleanroom",
        "OWNER=owner,INFRA=infra",
    );
    assert_eq!(code, Some(0), "{attached}");
    let (started, code) = start_channel(&node, "cleanroom");
    assert_eq!(code, Some(0), "{started}");
    let channel = channel_id(&node, "cleanroom");

    let parent_id = Uuid::new_v4().to_string();
    let reply_id = Uuid::new_v4().to_string();
    write_peer_message(
        &share,
        "OWNER",
        &reply_id,
        &parent_id,
        Some(&parent_id),
        "answer",
        "2026-01-02T03:04:06.678Z",
        b"synthetic reply body",
        &[("reply.bin", b"reply attachment")],
    );

    // Several poll intervals pass while the parent is missing. The reply is
    // backed off and never copied, so the spool stays empty.
    sleep(Duration::from_millis(900));
    assert_eq!(spool_files(&node.home), 0, "a waiting reply copies nothing");

    // The parent arrives; progress re-checks the reply immediately and it is
    // ingested exactly once with one copied attachment.
    write_peer_message(
        &share,
        "OWNER",
        &parent_id,
        &parent_id,
        None,
        "question",
        "2026-01-02T03:04:05.678Z",
        b"synthetic parent body",
        &[],
    );
    wait_for("parent and reply ingested", || {
        count(&journal(&node.home), "legacy_ingest", &channel) == 2
    });
    assert_eq!(
        spool_files(&node.home),
        1,
        "only the reply attachment is copied, exactly once"
    );
    let connection = journal(&node.home);
    let reply_kind: String = connection
        .query_row(
            "SELECT kind FROM messages WHERE channel_id = ?1 AND message_id = ?2",
            rusqlite::params![channel, reply_id],
            |row| row.get(0),
        )
        .expect("reply row");
    assert_eq!(reply_kind, "answer");
    assert_eq!(count(&connection, "legacy_ingest", &channel), 2);
    fs::remove_dir_all(&root).ok();
}

#[test]
fn a_peer_message_id_colliding_with_a_local_message_is_reported_and_not_ingested() {
    let root = scratch::dir(format!("pq-f054-{}", Uuid::new_v4()));
    let share = root.join("share");
    make_share(&share, CHANNEL);
    let node = node();
    create_channel(&node, "cleanroom", "owner");
    let (attached, code) = attach(
        &node,
        &share,
        "INFRA",
        "cleanroom",
        "OWNER=owner,INFRA=infra",
    );
    assert_eq!(code, Some(0), "{attached}");
    let channel = channel_id(&node, "cleanroom");
    let collision_id = Uuid::new_v4().to_string();
    let connection = journal(&node.home);
    connection
        .execute(
            "INSERT INTO messages
             (channel_id, message_id, thread_id, sender_agent_id, kind,
              requires_response, subject, body, created_at)
             VALUES (?1, ?2, ?2, (SELECT agent_id FROM memberships
                                  WHERE channel_id = ?1 AND display_name = 'owner'),
                     'question', 1, 'local subject', 'local body',
                     '2026-01-02T03:04:05.678Z')",
            rusqlite::params![channel, collision_id],
        )
        .expect("local message");
    drop(connection);

    write_peer_message(
        &share,
        "OWNER",
        &collision_id,
        &collision_id,
        None,
        "question",
        "2026-01-02T03:04:05.678Z",
        b"peer body",
        &[],
    );
    let (started, code) = start_channel(&node, "cleanroom");
    assert_eq!(code, Some(0), "{started}");
    wait_for("id collision report", || {
        status(&node, Some("cleanroom"))["data"]["attachments"][0]["last_error"].as_str()
            == Some("legacy_conflict")
    });
    let connection = journal(&node.home);
    let body: String = connection
        .query_row(
            "SELECT body FROM messages WHERE channel_id = ?1 AND message_id = ?2",
            rusqlite::params![channel, collision_id],
            |row| row.get(0),
        )
        .expect("local body");
    assert_eq!(body, "local body", "the local message is never overwritten");
    assert_eq!(count(&connection, "messages", &channel), 1);
    assert_eq!(
        count(&connection, "legacy_ingest", &channel),
        0,
        "a collision writes no ingest row"
    );
    fs::remove_dir_all(&root).ok();
}

#[test]
fn a_peer_message_over_the_spool_scope_quota_is_reported_and_copies_nothing() {
    let root = scratch::dir(format!("pq-f054-{}", Uuid::new_v4()));
    let share = root.join("share");
    make_share(&share, CHANNEL);
    let node = node();
    create_channel(&node, "cleanroom", "owner");
    let (attached, code) = attach(
        &node,
        &share,
        "INFRA",
        "cleanroom",
        "OWNER=owner,INFRA=infra",
    );
    assert_eq!(code, Some(0), "{attached}");
    let channel = channel_id(&node, "cleanroom");
    // Occupy the scope quota through the same `spool_files` accounting the
    // local send path uses. The row is inserted after the startup sweep.
    let connection = journal(&node.home);
    connection
        .execute(
            "INSERT INTO spool_files
             (spool_id, channel_id, profile_id, name, size_bytes, sha256, state,
              created_at, staged_at)
             VALUES (?1, ?2, NULL, 'seeded.bin', ?3, ?4, 'staged',
                     '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            rusqlite::params![
                Uuid::new_v4().to_string(),
                channel,
                4i64 * 1024 * 1024 * 1024 - 1,
                "a".repeat(64)
            ],
        )
        .expect("seeded spool row");
    drop(connection);

    let message_id = Uuid::new_v4().to_string();
    write_peer_message(
        &share,
        "OWNER",
        &message_id,
        &message_id,
        None,
        "question",
        "2026-01-02T03:04:05.678Z",
        b"synthetic body",
        &[("tiny.bin", b"xx")],
    );
    let (started, code) = start_channel(&node, "cleanroom");
    assert_eq!(code, Some(0), "{started}");
    wait_for("quota problem", || {
        status(&node, Some("cleanroom"))["data"]["attachments"][0]["last_error"].as_str()
            == Some("attachment_quota_exceeded")
    });
    let connection = journal(&node.home);
    assert_eq!(
        count(&connection, "messages", &channel),
        0,
        "nothing is ingested"
    );
    assert_eq!(count(&connection, "legacy_ingest", &channel), 0);
    assert_eq!(spool_files(&node.home), 0, "no byte is copied");
    fs::remove_dir_all(&root).ok();
}

#[cfg(unix)]
mod two_daemons {
    use super::*;

    fn bind(node: &Node, workspace: &Path, channel: &str, agent_name: &str) -> String {
        fs::create_dir_all(workspace).expect("workspace");
        agent::bind(&node.home, workspace, channel, agent_name)
    }

    fn session_send(node: &Node, workspace: &Path, binding: &str, payload: &Value) -> Value {
        let output = agent::session_run_stdin(
            &node.home,
            workspace,
            binding,
            &["agent", "send", "--stdin", "--json"],
            payload.to_string().as_bytes(),
        );
        let value = agent::envelope(&output);
        assert!(output.status.success(), "send failed: {value}");
        value["data"].clone()
    }

    fn session_reply(node: &Node, workspace: &Path, binding: &str, payload: &Value) -> Value {
        let output = agent::session_run_stdin(
            &node.home,
            workspace,
            binding,
            &["agent", "reply", "--stdin", "--json"],
            payload.to_string().as_bytes(),
        );
        let value = agent::envelope(&output);
        assert!(output.status.success(), "reply failed: {value}");
        value["data"].clone()
    }

    fn session_resolve(node: &Node, workspace: &Path, binding: &str, payload: &Value) -> Value {
        let output = agent::session_run_stdin(
            &node.home,
            workspace,
            binding,
            &["agent", "resolve", "--stdin", "--json"],
            payload.to_string().as_bytes(),
        );
        let value = agent::envelope(&output);
        assert!(output.status.success(), "resolve failed: {value}");
        value["data"].clone()
    }

    fn session_inbox(node: &Node, workspace: &Path, binding: &str) -> Value {
        let output = agent::session_run_in(
            &node.home,
            workspace,
            binding,
            &["agent", "inbox", "--json"],
        );
        let value = agent::envelope(&output);
        assert!(output.status.success(), "inbox failed: {value}");
        value["data"].clone()
    }

    fn wait_ingest(home: &Path, channel_id: &str, expected: i64) {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let current = count(&journal(home), "legacy_ingest", channel_id);
            if current >= expected {
                return;
            }
            if Instant::now() >= deadline {
                let connection = journal(home);
                let messages: i64 = connection
                    .query_row(
                        "SELECT count(*) FROM messages WHERE channel_id = ?1",
                        rusqlite::params![channel_id],
                        |row| row.get(0),
                    )
                    .unwrap_or(-1);
                let attachment: Option<(String, Option<String>, Option<String>)> = connection
                    .query_row(
                        "SELECT state, freeze_reason, last_error FROM legacy_attachments
                         WHERE channel_id = ?1",
                        rusqlite::params![channel_id],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .ok();
                panic!(
                    "timed out waiting for {expected} ingest rows in {home:?} \
                     (channel {channel_id}): current={current}, messages={messages}, \
                     attachment={attachment:?}"
                );
            }
            sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn two_roles_interoperate_over_one_share_with_attachments() {
        let root = scratch::dir(format!("pq-f054-{}", Uuid::new_v4()));
        let share = root.join("share");
        make_share(&share, CHANNEL);
        let owner = node();
        let infra = node();
        create_channel(&owner, "cleanroom", "owner");
        create_channel(&infra, "cleanroom", "owner");

        let (attached, code) = attach(
            &owner,
            &share,
            "OWNER",
            "cleanroom",
            "OWNER=owner,INFRA=infra",
        );
        assert_eq!(code, Some(0), "{attached}");
        let (started, code) = start_channel(&owner, "cleanroom");
        assert_eq!(code, Some(0), "{started}");
        let (attached, code) = attach(
            &infra,
            &share,
            "INFRA",
            "cleanroom",
            "OWNER=owner,INFRA=infra",
        );
        assert_eq!(code, Some(0), "{attached}");
        let (started, code) = start_channel(&infra, "cleanroom");
        assert_eq!(code, Some(0), "{started}");
        wait_for("both adapters running", || {
            status(&owner, Some("cleanroom"))["data"]["attachments"][0]["state"] == "running"
                && status(&infra, Some("cleanroom"))["data"]["attachments"][0]["state"] == "running"
        });

        let owner_ws = root.join("owner-ws");
        let infra_ws = root.join("infra-ws");
        let owner_binding = bind(&owner, &owner_ws, "cleanroom", "owner");
        let infra_binding = bind(&infra, &infra_ws, "cleanroom", "infra");

        // An agent command the adapter cannot represent is refused with the
        // documented capability list before any payload is parsed.
        for output in [
            agent::session_run_stdin(
                &owner.home,
                &owner_ws,
                &owner_binding,
                &[
                    "agent",
                    "claim",
                    &Uuid::new_v4().to_string(),
                    "--stdin",
                    "--json",
                ],
                b"{}",
            ),
            agent::session_run_in(
                &owner.home,
                &owner_ws,
                &owner_binding,
                &["agent", "coordination", "--json"],
            ),
            agent::session_run_stdin(
                &owner.home,
                &owner_ws,
                &owner_binding,
                &["agent", "effect", "record", "--stdin", "--json"],
                b"{}",
            ),
            agent::session_run_stdin(
                &owner.home,
                &owner_ws,
                &owner_binding,
                &["agent", "transition", "--stdin", "--json"],
                b"{}",
            ),
        ] {
            let value = agent::envelope(&output);
            assert_eq!(output.status.code(), Some(2), "{value}");
            assert_eq!(value["error"]["code"], "unsupported_legacy", "{value}");
        }

        fs::write(owner_ws.join("note.bin"), ATTACHMENT_BYTES).expect("attachment");

        let question = session_send(
            &owner,
            &owner_ws,
            &owner_binding,
            &json!({
                "operation_id": Uuid::new_v4().to_string(),
                "to": "infra",
                "kind": "question",
                "subject": SUBJECT_MARKER,
                "body": BODY_MARKER,
                "attachments": ["note.bin"],
            }),
        );
        let question_id = question["message_id"]
            .as_str()
            .expect("question id")
            .to_owned();
        let owner_channel = channel_id(&owner, "cleanroom");
        let infra_channel = channel_id(&infra, "cleanroom");
        wait_ingest(&infra.home, &infra_channel, 1);
        wait_for("owner publication", || {
            count(&journal(&owner.home), "legacy_publish", &owner_channel) == 1
                && journal(&owner.home)
                    .query_row(
                        "SELECT state FROM legacy_publish WHERE channel_id = ?1",
                        rusqlite::params![owner_channel],
                        |row| row.get::<_, String>(0),
                    )
                    .map(|state| state == "published")
                    .unwrap_or(false)
        });

        // The peer inbox preserves the ID, timestamp, kind and both digests.
        let inbox = session_inbox(&infra, &infra_ws, &infra_binding);
        assert_eq!(inbox["count"], 1);
        let message = &inbox["messages"][0];
        assert_eq!(message["message_id"], question_id);
        assert_eq!(message["kind"], "question");
        assert_eq!(message["subject"], SUBJECT_MARKER);
        assert_eq!(message["attribution"]["agent"], "OWNER");
        assert_eq!(message["attribution"]["account_id"], "legacy");
        assert_eq!(message["attribution"]["device_id"], "legacy");
        assert_eq!(
            message["attachments"]
                .as_array()
                .expect("attachments")
                .len(),
            1
        );

        let infra_connection = journal(&infra.home);
        let (stored_id, manifest_digest, sender_role): (String, Option<String>, String) =
            infra_connection
                .query_row(
                    "SELECT m.message_id, m.manifest_digest, i.sender_role
                     FROM messages m JOIN legacy_ingest i
                       ON i.channel_id = m.channel_id AND i.message_id = m.message_id
                     WHERE m.channel_id = ?1",
                    rusqlite::params![infra_channel],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .expect("ingested message");
        assert_eq!(stored_id, question_id);
        assert_eq!(sender_role, "OWNER");
        assert!(
            manifest_digest.is_some(),
            "an attachment digest is preserved"
        );
        let owner_manifest_digest: Option<String> = journal(&owner.home)
            .query_row(
                "SELECT manifest_digest FROM messages
                 WHERE channel_id = ?1 AND message_id = ?2",
                rusqlite::params![owner_channel, question_id],
                |row| row.get(0),
            )
            .expect("owner manifest digest");
        assert_eq!(
            manifest_digest, owner_manifest_digest,
            "the receiver re-indexes the attachment subset to the sender's F-028 digest"
        );
        let attachment_sha: String = infra_connection
            .query_row(
                "SELECT sha256 FROM message_attachments WHERE channel_id = ?1",
                rusqlite::params![infra_channel],
                |row| row.get(0),
            )
            .expect("attachment sha");
        assert_eq!(attachment_sha, hex_sha(ATTACHMENT_BYTES));

        // The share carries one complete message directory and no temporary.
        let owner_dir = share.join("OWNER").join(&question_id);
        assert!(owner_dir.join("message.json").is_file());
        assert!(owner_dir.join("body.txt").is_file());
        assert!(owner_dir.join("manifest.json").is_file());
        assert!(owner_dir.join("note.bin").is_file());
        assert_eq!(
            fs::read(owner_dir.join("note.bin")).expect("share attachment"),
            ATTACHMENT_BYTES
        );
        assert!(
            !share
                .join("OWNER")
                .read_dir()
                .expect("owner")
                .any(|entry| entry
                    .map(|entry| entry.file_name().to_string_lossy().starts_with(".tmp-"))
                    .unwrap_or(false)),
            "no temporary directory survives a publication"
        );

        // INFRA replies and OWNER ingests the answer.
        let answer = session_reply(
            &infra,
            &infra_ws,
            &infra_binding,
            &json!({
                "operation_id": Uuid::new_v4().to_string(),
                "parent_id": question_id,
                "kind": "answer",
                "body": "synthetic answer 5f054",
            }),
        );
        let answer_id = answer["message_id"].as_str().expect("answer id").to_owned();
        wait_ingest(&owner.home, &owner_channel, 1);
        let owner_connection = journal(&owner.home);
        let answer_row: (String, String, String) = owner_connection
            .query_row(
                "SELECT message_id, kind, actor_agent_name FROM messages
                 WHERE channel_id = ?1 AND message_id = ?2",
                rusqlite::params![owner_channel, answer_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("answer ingested");
        assert_eq!(answer_row.0, answer_id);
        assert_eq!(answer_row.1, "answer");
        assert_eq!(answer_row.2, "INFRA");

        // OWNER resolves and INFRA ingests the resolution.
        let resolution = session_resolve(
            &owner,
            &owner_ws,
            &owner_binding,
            &json!({
                "operation_id": Uuid::new_v4().to_string(),
                "parent_id": question_id,
                "body": "synthetic resolution 5f054",
            }),
        );
        let resolution_id = resolution["message_id"]
            .as_str()
            .expect("resolution id")
            .to_owned();
        wait_ingest(&infra.home, &infra_channel, 2);
        let infra_connection = journal(&infra.home);
        let resolution_row: (String, String) = infra_connection
            .query_row(
                "SELECT message_id, kind FROM messages
                 WHERE channel_id = ?1 AND message_id = ?2",
                rusqlite::params![infra_channel, resolution_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("resolution ingested");
        assert_eq!(resolution_row.0, resolution_id);
        assert_eq!(resolution_row.1, "resolution");

        // Every peer message has exactly one ingest row in the receiving home.
        // Each remembers the share that has it.
        for table in ["legacy_ingest", "legacy_publish WHERE state = 'published'"] {
            let (known, all): (i64, i64) = journal(&owner.home)
                .query_row(
                    &format!(
                        "SELECT count(*) FILTER (WHERE share_channel_id IN
                             (SELECT legacy_channel_id FROM legacy_attachments)), count(*)
                         FROM {table}"
                    ),
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .expect("shares");
            assert!(known > 0 && known == all, "{table}: {known} of {all}");
        }
        assert_eq!(
            count(&journal(&owner.home), "legacy_ingest", &owner_channel),
            1
        );
        assert_eq!(
            count(&journal(&infra.home), "legacy_ingest", &infra_channel),
            2
        );

        // A live ingest records delivery for the recipient binding.
        let infra_connection = journal(&infra.home);
        let (received, notified): (Option<String>, Option<String>) = infra_connection
            .query_row(
                "SELECT received_at, notified_at FROM wake_records
                 WHERE channel_id = ?1 AND message_id = ?2 AND binding_id = ?3",
                rusqlite::params![infra_channel, question_id, infra_binding],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("wake record");
        assert!(received.is_some(), "delivery is recorded");
        assert!(notified.is_some(), "a running channel notifies");

        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_missing_mount_freezes_writes_and_resumes_publication() {
        let root = scratch::dir(format!("pq-f054-{}", Uuid::new_v4()));
        let share = root.join("share");
        let parked = root.join("parked");
        make_share(&share, CHANNEL);
        let node = node();
        create_channel(&node, "cleanroom", "owner");
        let (attached, code) = attach(
            &node,
            &share,
            "OWNER",
            "cleanroom",
            "OWNER=owner,INFRA=infra",
        );
        assert_eq!(code, Some(0), "{attached}");
        let (started, code) = start_channel(&node, "cleanroom");
        assert_eq!(code, Some(0), "{started}");
        wait_for("adapter running", || {
            status(&node, Some("cleanroom"))["data"]["attachments"][0]["state"] == "running"
        });

        let workspace = root.join("ws");
        let binding = bind(&node, &workspace, "cleanroom", "owner");

        // Rename the mount away. The adapter freezes and never creates a
        // substitute directory.
        fs::rename(&share, &parked).expect("rename share");
        wait_for("missing mount freeze", || {
            let value = status(&node, Some("cleanroom"));
            value["data"]["attachments"][0]["freeze_reason"] == "missing_mount"
        });
        let value = status(&node, Some("cleanroom"));
        assert_eq!(value["data"]["attachments"][0]["state"], "frozen");
        assert_eq!(
            value["data"]["attachments"][0]["last_error"],
            "legacy_share_unavailable"
        );
        assert!(!share.exists(), "no substitute share directory is created");

        // A local send still commits with a durable pending publication.
        let sent = session_send(
            &node,
            &workspace,
            &binding,
            &json!({
                "operation_id": Uuid::new_v4().to_string(),
                "to": "infra",
                "kind": "question",
                "subject": SUBJECT_MARKER,
                "body": BODY_MARKER,
            }),
        );
        let message_id = sent["message_id"].as_str().expect("message id").to_owned();
        let channel = channel_id(&node, "cleanroom");
        let connection = journal(&node.home);
        let (state, body): (String, String) = connection
            .query_row(
                "SELECT p.state, m.body FROM legacy_publish p
                 JOIN messages m ON m.channel_id = p.channel_id AND m.message_id = p.message_id
                 WHERE p.channel_id = ?1 AND p.message_id = ?2",
                rusqlite::params![channel, message_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("pending row");
        assert_eq!(state, "pending");
        assert_eq!(body, BODY_MARKER);

        // Restore the mount; the pending publication appears with no operator
        // command.
        fs::rename(&parked, &share).expect("restore share");
        wait_for("resume and publication", || {
            let connection = journal(&node.home);
            connection
                .query_row(
                    "SELECT state FROM legacy_publish WHERE channel_id = ?1 AND message_id = ?2",
                    rusqlite::params![channel, message_id],
                    |row| row.get::<_, String>(0),
                )
                .map(|state| state == "published")
                .unwrap_or(false)
        });
        assert!(
            share
                .join("OWNER")
                .join(&message_id)
                .join("body.txt")
                .is_file()
        );

        // The service ended before it could write that down. It finds its own
        // message there, not a collision.
        let publish_again = || {
            let (stopped, code) = stop_channel(&node, "cleanroom");
            assert_eq!(code, Some(0), "{stopped}");
            journal(&node.home)
                .execute(
                    "UPDATE legacy_publish SET state = 'pending', last_error = NULL",
                    [],
                )
                .expect("not written down");
            let (started, code) = start_channel(&node, "cleanroom");
            assert_eq!(code, Some(0), "{started}");
            let mut state = String::new();
            wait_for("second publication", || {
                state = journal(&node.home)
                    .query_row("SELECT state FROM legacy_publish", [], |row| row.get(0))
                    .expect("state");
                state != "pending"
            });
            state
        };
        assert_eq!(publish_again(), "published");
        let manifest = share.join("OWNER").join(&message_id).join("manifest.json");
        fs::write(manifest, "{}").expect("another message");
        assert_eq!(publish_again(), "failed");
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_manifest_mismatch_is_reported_and_skipped() {
        let root = scratch::dir(format!("pq-f054-{}", Uuid::new_v4()));
        let share = root.join("share");
        make_share(&share, CHANNEL);
        // A peer message with a deliberately wrong digest.
        let message_id = Uuid::new_v4().to_string();
        let dir = share.join("OWNER").join(&message_id);
        fs::create_dir_all(&dir).expect("message dir");
        fs::write(dir.join("body.txt"), BODY_MARKER.as_bytes()).expect("body");
        let message = json!({
            "message_id": message_id,
            "thread_id": message_id,
            "parent_id": null,
            "sender_role": "OWNER",
            "recipient_role": "INFRA",
            "kind": "question",
            "subject": SUBJECT_MARKER,
            "requires_response": true,
            "created_at": "2026-01-02T03:04:05.678Z",
            "body_file": "body.txt",
        })
        .to_string();
        fs::write(dir.join("message.json"), &message).expect("message");
        let manifest = json!({
            "files": [
                {"name": "body.txt", "size_bytes": BODY_MARKER.len(), "sha256": "0".repeat(64)},
                {"name": "message.json", "size_bytes": message.len(), "sha256": hex_sha(message.as_bytes())},
            ],
            "manifest_digest": "0".repeat(64),
        })
        .to_string();
        fs::write(dir.join("manifest.json"), manifest).expect("manifest");

        let node = node();
        create_channel(&node, "cleanroom", "owner");
        let (attached, code) = attach(
            &node,
            &share,
            "INFRA",
            "cleanroom",
            "OWNER=owner,INFRA=infra",
        );
        assert_eq!(code, Some(0), "{attached}");
        let (started, code) = start_channel(&node, "cleanroom");
        assert_eq!(code, Some(0), "{started}");
        let channel = channel_id(&node, "cleanroom");
        wait_for("manifest problem", || {
            let connection = journal(&node.home);
            connection
                .query_row(
                    "SELECT last_error FROM legacy_attachments WHERE channel_id = ?1",
                    rusqlite::params![channel],
                    |row| row.get::<_, Option<String>>(0),
                )
                .ok()
                .flatten()
                .is_some()
        });
        let connection = journal(&node.home);
        let last_error: Option<String> = connection
            .query_row(
                "SELECT last_error FROM legacy_attachments WHERE channel_id = ?1",
                rusqlite::params![channel],
                |row| row.get(0),
            )
            .expect("last error");
        assert_eq!(last_error.as_deref(), Some("manifest_digest_mismatch"));
        assert_eq!(count(&connection, "messages", &channel), 0, "it is skipped");
        assert_eq!(count(&connection, "legacy_ingest", &channel), 0);
        fs::remove_dir_all(&root).ok();
    }
}
