//! S10 exit demonstration (F-056): replay a synthetic legacy channel twice,
//! freeze, import the delta, check parity and roll back to a separate bundle
//! without ever modifying the source share.
//!
//! It has no skip path, uses no
//! Secret Service, or server and must finish well under 120 s
//! (S9-R7). Every share, journal and bundle here is synthetic and disposable
//! (S10-O1); no real Desktop/comms share is read or written.

#![cfg(unix)]

mod support;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use support::agent::{self, ServiceGuard};

const CHANNEL: &str = "11111111-1111-4111-8111-111111111111";
const ROOT: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
const ANSWER: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
const DELTA: &str = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";
const BODY_MARKER: &str = "SYNTHETIC_EXIT_S10_BODY";
const SUBJECT_MARKER: &str = "SYNTHETIC_EXIT_S10_SUBJECT";
const ATTACHMENT: &[u8] = b"synthetic-exit-s10-attachment";

fn hex_sha(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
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

fn make_share(root: &Path) {
    fs::create_dir_all(root.join("OWNER")).expect("owner role");
    fs::create_dir_all(root.join("INFRA")).expect("infra role");
    fs::write(
        root.join("channel.json"),
        json!({
            "protocol_version": 1,
            "channel_id": CHANNEL,
            "roles": ["OWNER", "INFRA"],
            "poll_interval_ms": 250,
            "created_at": "2026-01-02T03:04:05.678Z",
        })
        .to_string(),
    )
    .expect("channel");
    fs::write(root.join("PROTOCOL.md"), b"synthetic protocol description").expect("doc");
}

#[allow(clippy::too_many_arguments)]
fn write_peer_message(
    share: &Path,
    role: &str,
    id: &str,
    thread_id: &str,
    parent_id: Option<&str>,
    kind: &str,
    created_at: &str,
    subject: &str,
    body: &[u8],
    attachments: &[(&str, &[u8])],
) {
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
        "requires_response": kind == "question",
        "subject": subject,
        "created_at": created_at,
        "body_file": "body.txt",
    })
    .to_string();
    fs::write(dir.join("message.json"), &message).expect("message");
    let mut files = vec![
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
}

fn write_state(share: &Path, role: &str, processed: &[&str]) {
    fs::write(
        share.join(role).join("state.json"),
        json!({
            "processed": processed,
            "updated_at": "2026-01-02T03:10:00.000Z",
        })
        .to_string(),
    )
    .expect("state");
}

fn base_share(share: &Path) {
    make_share(share);
    write_peer_message(
        share,
        "OWNER",
        ROOT,
        ROOT,
        None,
        "question",
        "2026-01-02T03:00:00.000Z",
        SUBJECT_MARKER,
        format!("{BODY_MARKER}-{ROOT}").as_bytes(),
        &[],
    );
    write_peer_message(
        share,
        "INFRA",
        ANSWER,
        ROOT,
        Some(ROOT),
        "answer",
        "2026-01-02T03:01:00.000Z",
        SUBJECT_MARKER,
        format!("{BODY_MARKER}-{ANSWER}").as_bytes(),
        &[("evidence.bin", ATTACHMENT)],
    );
    write_state(share, "OWNER", &[ROOT]);
    write_state(share, "INFRA", &[ANSWER]);
}

struct Node {
    home: PathBuf,
    guard: Option<ServiceGuard>,
}

impl Node {
    fn new() -> Self {
        let home = agent::home();
        fs::create_dir_all(&home).expect("state dir");
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).expect("chmod");
        }
        let guard = agent::start(&home);
        agent::wait_ready(&home);
        Self {
            home,
            guard: Some(guard),
        }
    }

    fn restart(&mut self) {
        self.guard.take();
        let guard = agent::start(&self.home);
        agent::wait_ready(&self.home);
        self.guard = Some(guard);
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        self.guard.take();
        agent::cleanup(&self.home);
    }
}

fn run_json(node: &Node, args: &[&str]) -> (Value, Option<i32>) {
    let output = agent::run(&node.home, args);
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

fn attach(node: &Node, share: &Path, channel: &str) {
    let (value, code) = run_json(
        node,
        &[
            "legacy",
            "attach",
            "--share",
            share.to_str().expect("share path"),
            "--role",
            "OWNER",
            "--channel",
            channel,
            "--map",
            "OWNER=owner,INFRA=infra",
            "--json",
        ],
    );
    assert_eq!(code, Some(0), "attach: {value}");
}

fn import(node: &Node, share: &Path, channel: &str) -> (Value, Option<i32>) {
    run_json(
        node,
        &[
            "legacy",
            "import",
            "--share",
            share.to_str().expect("share path"),
            "--channel",
            channel,
            "--map",
            "OWNER=owner,INFRA=infra",
            "--json",
        ],
    )
}

fn cutover(node: &Node, action: &str, channel: &str) -> (Value, Option<i32>) {
    run_json(
        node,
        &["legacy", "cutover", action, "--channel", channel, "--json"],
    )
}

fn cutover_export(node: &Node, channel: &str, out: &Path) -> (Value, Option<i32>) {
    run_json(
        node,
        &[
            "legacy",
            "cutover",
            "rollback-export",
            "--channel",
            channel,
            "--out",
            out.to_str().expect("out path"),
            "--json",
        ],
    )
}

fn journal(home: &Path) -> rusqlite::Connection {
    support::server::open_db(home.join("journal.sqlite"))
}

fn channel_id(node: &Node, channel: &str) -> String {
    journal(&node.home)
        .query_row(
            "SELECT channel_id FROM channels WHERE name = ?1",
            rusqlite::params![channel],
            |row| row.get(0),
        )
        .expect("channel id")
}

fn message_count(home: &Path, channel_id: &str) -> i64 {
    journal(home)
        .query_row(
            "SELECT count(*) FROM messages WHERE channel_id = ?1",
            rusqlite::params![channel_id],
            |row| row.get(0),
        )
        .expect("count")
}

/// Every entry, size, mode and modification time under the share root. Reading
/// a directory never changes its mtime, so a stable snapshot proves every
/// Postquay step left the source share untouched (S10-R3).
fn snapshot(root: &Path) -> Vec<(String, u64, u32, i64, i64)> {
    use std::os::unix::fs::MetadataExt;
    fn walk(root: &Path, path: &Path, out: &mut Vec<(String, u64, u32, i64, i64)>) {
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
            out.push((
                relative,
                metadata.len(),
                metadata.mode(),
                metadata.mtime(),
                metadata.mtime_nsec(),
            ));
            if metadata.is_dir() {
                walk(root, &entry.path(), out);
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out
}

fn verify_bundle(bundle: &Path, expected_messages: usize, expected_attachments: usize) {
    let channel: Value =
        serde_json::from_slice(&fs::read(bundle.join("channel.json")).expect("channel.json"))
            .expect("parse channel.json");
    let created_at = channel["created_at"].as_str().expect("channel created_at");
    assert_eq!(
        created_at.len(),
        24,
        "channel.json created_at must be millisecond RFC3339: {created_at}"
    );
    assert!(bundle.join("quarantine.json").is_file());
    let mut message_count = 0usize;
    let mut attachment_count = 0usize;
    for role in ["OWNER", "INFRA"] {
        let role_dir = bundle.join(role);
        let state: Value =
            serde_json::from_slice(&fs::read(role_dir.join("state.json")).expect("state"))
                .expect("parse state");
        let updated_at = state["updated_at"].as_str().expect("state updated_at");
        assert_eq!(
            updated_at.len(),
            24,
            "{role} state.json updated_at must be millisecond RFC3339: {updated_at}"
        );
        let mut dir_ids: Vec<String> = Vec::new();
        for entry in fs::read_dir(&role_dir).expect("role dir") {
            let entry = entry.expect("entry");
            if !entry.path().is_dir() {
                continue;
            }
            message_count += 1;
            dir_ids.push(entry.file_name().to_string_lossy().into_owned());
            let dir = entry.path();
            let manifest: Value =
                serde_json::from_slice(&fs::read(dir.join("manifest.json")).expect("manifest"))
                    .expect("parse manifest");
            let mut records: Vec<(String, u64, String)> = Vec::new();
            for file in manifest["files"].as_array().expect("files") {
                let name = file["name"].as_str().expect("name");
                let bytes = fs::read(dir.join(name)).expect("file");
                assert_eq!(
                    bytes.len() as u64,
                    file["size_bytes"].as_u64().expect("size")
                );
                assert_eq!(hex_sha(&bytes), file["sha256"].as_str().expect("sha"));
                records.push((name.to_owned(), bytes.len() as u64, hex_sha(&bytes)));
                if name != "message.json" {
                    attachment_count += 1;
                }
            }
            assert_eq!(
                manifest_digest(&records),
                manifest["manifest_digest"].as_str().expect("digest")
            );
        }
        dir_ids.sort();
        let mut processed: Vec<String> = state["processed"]
            .as_array()
            .expect("processed")
            .iter()
            .map(|value| value.as_str().expect("id").to_owned())
            .collect();
        processed.sort();
        assert_eq!(dir_ids, processed, "{role} processed list must match dirs");
    }
    assert_eq!(
        message_count, expected_messages,
        "rollback export must contain all expected messages"
    );
    assert_eq!(
        attachment_count, expected_attachments,
        "rollback export must contain all expected attachments"
    );
}

#[test]
fn exit_s10_cutover_and_rollback_rehearsal() {
    let started = Instant::now();
    let root_dir = tempfile::TempDir::new().expect("temp root");
    let root = root_dir.path();
    let share = root.join("share");
    base_share(&share);
    // The ruling's baseline is the untouched source share, before the first
    // inventory and before any attach (S10-R3, S10-R10).
    let baseline = snapshot(&share);
    let mut node = Node::new();
    create_channel(&node, "exit", "owner");
    // Attach only records the local binding. The adapter is never started on the
    // source share, so no role lock or writer exists there.
    attach(&node, &share, "exit");
    let channel = channel_id(&node, "exit");
    assert_eq!(
        snapshot(&share),
        baseline,
        "attach must not touch the share"
    );

    // Replay the synthetic legacy channel twice: the second import adds
    // nothing and keeps the same message set.
    let (inventory, inventory_code) = run_json(
        &node,
        &[
            "legacy",
            "inventory",
            "--share",
            share.to_str().expect("share path"),
            "--json",
        ],
    );
    assert_eq!(inventory_code, Some(0), "inventory: {inventory}");
    assert_eq!(
        snapshot(&share),
        baseline,
        "inventory must not touch the share"
    );
    let (first, code) = import(&node, &share, "exit");
    assert_eq!(code, Some(0), "{first}");
    assert_eq!(first["data"]["inserted"].as_i64(), Some(2));
    assert_eq!(first["data"]["complete"].as_bool(), Some(true));
    let first_count = message_count(&node.home, &channel);
    assert_eq!(first_count, 2);
    assert_eq!(
        snapshot(&share),
        baseline,
        "the first import must not touch the share"
    );
    let (second, code) = import(&node, &share, "exit");
    assert_eq!(code, Some(0), "{second}");
    assert_eq!(second["data"]["inserted"].as_i64(), Some(0));
    assert_eq!(message_count(&node.home, &channel), first_count);
    assert_eq!(
        snapshot(&share),
        baseline,
        "the second import must not touch the share"
    );

    // Plan and freeze, then simulate a crash between freeze and activation.
    let (planned, code) = cutover(&node, "plan", "exit");
    assert_eq!(code, Some(0), "{planned}");
    assert_eq!(planned["data"]["state"].as_str(), Some("planned"));
    assert_eq!(snapshot(&share), baseline, "plan must not touch the share");
    let (frozen, code) = cutover(&node, "freeze", "exit");
    assert_eq!(code, Some(0), "{frozen}");
    assert_eq!(frozen["data"]["state"].as_str(), Some("frozen"));
    assert_eq!(
        snapshot(&share),
        baseline,
        "freeze must not touch the share"
    );
    node.restart();
    let (status, code) = cutover(&node, "status", "exit");
    assert_eq!(code, Some(0), "{status}");
    assert_eq!(status["data"]["cutover"]["state"].as_str(), Some("frozen"));

    // A legacy-side delta lands before the next command; import-delta and
    // parity continue from the persisted state.
    write_peer_message(
        &share,
        "INFRA",
        DELTA,
        ROOT,
        Some(ANSWER),
        "clarification",
        "2026-01-02T03:05:00.000Z",
        SUBJECT_MARKER,
        format!("{BODY_MARKER}-{DELTA}").as_bytes(),
        &[],
    );
    write_state(&share, "INFRA", &[ANSWER, DELTA]);
    let before_delta = snapshot(&share);
    let (imported, code) = cutover(&node, "import-delta", "exit");
    assert_eq!(code, Some(0), "{imported}");
    assert_eq!(imported["data"]["inserted"].as_i64(), Some(1));
    assert_eq!(imported["data"]["complete"].as_bool(), Some(true));
    assert_eq!(
        snapshot(&share),
        before_delta,
        "import-delta must not touch the share"
    );
    let (parity, code) = cutover(&node, "parity", "exit");
    assert_eq!(code, Some(0), "{parity}");
    assert_eq!(parity["data"]["equal"].as_bool(), Some(true));
    let parity_text = serde_json::to_string(&parity).expect("json");
    assert!(!parity_text.contains(BODY_MARKER), "{parity_text}");
    assert!(!parity_text.contains(SUBJECT_MARKER), "{parity_text}");
    assert!(!parity_text.contains("evidence.bin"), "{parity_text}");
    assert_eq!(
        snapshot(&share),
        before_delta,
        "parity must not touch the share"
    );

    // Roll back to a separate bundle. The source share tree is unchanged.
    let bundle = root.join("rollback-bundle");
    let (rolled, code) = cutover_export(&node, "exit", &bundle);
    assert_eq!(code, Some(0), "{rolled}");
    assert_eq!(rolled["data"]["state"].as_str(), Some("rolled_back"));
    assert_eq!(
        snapshot(&share),
        before_delta,
        "rollback-export must not touch the share"
    );
    // Pre-activation rollback exports zero post-cutover messages (all three
    // imported messages already live on the untouched legacy share) while still
    // writing valid millisecond-timestamped channel.json and role state.json.
    verify_bundle(&bundle, 0, 0);
    let quarantine: Value =
        serde_json::from_slice(&fs::read(bundle.join("quarantine.json")).expect("quarantine"))
            .expect("parse");
    assert_eq!(quarantine["items"].as_array().map(Vec::len), Some(0));
    let bundle_text = quarantine.to_string();
    assert!(!bundle_text.contains(BODY_MARKER), "{bundle_text}");

    // The attachment is back to idle and the channel stays stopped, ready for
    // the operator to compare IDs before re-enabling the legacy workers.
    let (status, code) = cutover(&node, "status", "exit");
    assert_eq!(code, Some(0), "{status}");
    assert_eq!(
        status["data"]["cutover"]["state"].as_str(),
        Some("rolled_back")
    );
    assert_eq!(status["data"]["attachment"]["state"].as_str(), Some("idle"));

    assert!(
        started.elapsed() < Duration::from_secs(120),
        "the exit demonstration must finish under 120 s, took {:?}",
        started.elapsed()
    );
    println!(
        "exit_s10 completed in {:?} (never skipped)",
        started.elapsed()
    );
}
