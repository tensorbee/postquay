//! F-053 read-only legacy inventory acceptance.
//!
//! Every share here is synthetic and lives under a disposable temp directory
//! (S10-O1). The test builds the assumed v1 layout with two roles, a root, a
//! reply, a resolution, a status, a broken chain, a duplicate ID, a digest
//! mismatch, a missing manifest entry, an incomplete temporary directory, an
//! unknown processed ID and a missing PROTOCOL.md. It hashes every entry before
//! and after the read, proves no entry was added, repeats the read with the
//! share at read-only mode on Unix, and checks the report never contains a
//! body, subject, attachment name or absolute path.

#[path = "support/scratch.rs"]
mod scratch;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use uuid::Uuid;

const CHANNEL: &str = "11111111-1111-4111-8111-111111111111";
const OWNER_ROOT: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
const INFRA_ANSWER: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
const OWNER_RESOLUTION: &str = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";
const OWNER_STATUS: &str = "dddddddd-dddd-4ddd-8ddd-dddddddddddd";
const INFRA_BROKEN: &str = "eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee";
const DUPLICATE: &str = "ffffffff-ffff-4fff-8fff-ffffffffffff";
const MISSING_PARENT: &str = "99999999-9999-4999-8999-999999999999";
const UNKNOWN_PROCESSED: &str = "88888888-8888-4888-8888-888888888888";
const TEMPORARY: &str = "77777777-7777-4777-8777-777777777777";
const BODY_MARKER: &str = "SYNTHETIC_BODY_MARKER_5f053";
const SUBJECT_MARKER: &str = "SYNTHETIC_SUBJECT_MARKER_5f053";
const ATTACHMENT_NAME: &str = "synthetic-attachment-5f053.bin";

fn run(share: &Path, extra: &[&str]) -> Output {
    let home = scratch::dir(format!("pq-legacy-home-{}", Uuid::new_v4()));
    Command::new(env!("CARGO_BIN_EXE_postquay"))
        .arg("legacy")
        .arg("inventory")
        .arg("--share")
        .arg(share)
        .args(extra)
        .arg("--json")
        .env("POSTQUAY_HOME", home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run postquay")
}

fn envelope(output: &Output) -> Value {
    let stdout = String::from_utf8(output.stdout.clone()).expect("stdout is UTF-8");
    serde_json::from_str(stdout.trim())
        .unwrap_or_else(|error| panic!("invalid envelope {stdout:?}: {error}"))
}

fn hex_sha(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn channel_json(version: u64, roles: &[&str]) -> String {
    json!({
        "protocol_version": version,
        "channel_id": CHANNEL,
        "roles": roles,
        "poll_interval_ms": 1000,
        "created_at": "2026-01-02T03:04:05.678Z",
    })
    .to_string()
}

fn minimal_share(root: &Path) {
    fs::write(
        root.join("channel.json"),
        channel_json(1, &["OWNER", "INFRA"]),
    )
    .expect("channel");
    fs::create_dir_all(root.join("OWNER")).expect("owner");
    fs::create_dir_all(root.join("INFRA")).expect("infra");
    fs::write(root.join("PROTOCOL.md"), b"synthetic protocol description").expect("doc");
}

struct MessageSpec<'a> {
    role: &'a str,
    id: &'a str,
    thread_id: &'a str,
    parent_id: Option<&'a str>,
    kind: &'a str,
    created_at: &'a str,
    /// Extra files to write, with their manifest digest and size. When the
    /// digest is `None`, the actual file digest is used.
    extras: Vec<(&'a str, &'a [u8], Option<String>)>,
    /// Extra files written but deliberately absent from the manifest.
    unlisted: Vec<(&'a str, &'a [u8])>,
}

fn write_message(root: &Path, spec: &MessageSpec<'_>) {
    let dir = root.join(spec.role).join(spec.id);
    fs::create_dir_all(&dir).expect("message dir");
    fs::write(dir.join("body.txt"), BODY_MARKER.as_bytes()).expect("body");
    let message = json!({
        "message_id": spec.id,
        "thread_id": spec.thread_id,
        "parent_id": spec.parent_id,
        "sender_role": spec.role,
        "recipient_role": if spec.role == "OWNER" { "INFRA" } else { "OWNER" },
        "kind": spec.kind,
        "subject": SUBJECT_MARKER,
        "requires_response": true,
        "created_at": spec.created_at,
        "body_file": "body.txt",
    })
    .to_string();
    fs::write(dir.join("message.json"), &message).expect("message.json");

    let mut files: Vec<(String, u64, String)> = vec![
        (
            "body.txt".to_owned(),
            BODY_MARKER.len() as u64,
            hex_sha(BODY_MARKER.as_bytes()),
        ),
        (
            "message.json".to_owned(),
            message.len() as u64,
            hex_sha(message.as_bytes()),
        ),
    ];
    for (name, bytes, declared) in &spec.extras {
        fs::write(dir.join(name), bytes).expect("extra file");
        files.push((
            (*name).to_owned(),
            bytes.len() as u64,
            declared.clone().unwrap_or_else(|| hex_sha(bytes)),
        ));
    }
    for (name, bytes) in &spec.unlisted {
        fs::write(dir.join(name), bytes).expect("unlisted file");
    }

    let entries: Vec<digest::ManifestEntry> = files
        .iter()
        .enumerate()
        .map(|(offset, (name, size, sha))| {
            digest::ManifestEntry::new(
                String::new(),
                (offset + 1) as u64,
                name.clone(),
                *size,
                sha.clone(),
            )
        })
        .collect();
    let digest = digest::manifest_digest(&entries);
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

// The acceptance test cannot import the binary crate, so it reuses the same
// F-028 rule through a local copy. It is compared against the reported digest.
mod digest {
    use sha2::{Digest, Sha256};
    use unicode_normalization::UnicodeNormalization;

    #[derive(Clone, Debug)]
    pub struct ManifestEntry {
        pub index: u64,
        pub name: String,
        pub size_bytes: u64,
        pub sha256: String,
    }

    impl ManifestEntry {
        pub fn new(
            _spool_id: String,
            index: u64,
            name: String,
            size_bytes: u64,
            sha256: String,
        ) -> Self {
            Self {
                index,
                name,
                size_bytes,
                sha256,
            }
        }
    }

    pub fn manifest_digest(entries: &[ManifestEntry]) -> String {
        let mut hasher = Sha256::new();
        let mut first = true;
        for entry in entries {
            let name: String = entry.name.nfc().collect();
            for field in [
                entry.index.to_string(),
                name,
                entry.size_bytes.to_string(),
                entry.sha256.clone(),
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
}

fn build_share(root: &Path) {
    minimal_share(root);
    // A missing PROTOCOL.md is part of the fixture.
    fs::remove_file(root.join("PROTOCOL.md")).expect("remove doc");
    fs::write(root.join("OWNER/.lock"), b"").expect("lock");
    fs::write(
        root.join("OWNER/state.json"),
        json!({
            "processed": [OWNER_ROOT, UNKNOWN_PROCESSED],
            "updated_at": "2026-01-02T03:04:05.678Z",
        })
        .to_string(),
    )
    .expect("state");
    let temporary = root.join(format!("OWNER/.tmp-{TEMPORARY}"));
    fs::create_dir_all(&temporary).expect("temporary");
    fs::write(temporary.join("partial.json"), b"{\"partial\":true}").expect("partial");

    write_message(
        root,
        &MessageSpec {
            role: "OWNER",
            id: OWNER_ROOT,
            thread_id: OWNER_ROOT,
            parent_id: None,
            kind: "question",
            created_at: "2026-01-02T03:04:05.678Z",
            extras: vec![(
                ATTACHMENT_NAME,
                b"attachment-bytes-5f053",
                Some("0".repeat(64)),
            )],
            unlisted: vec![],
        },
    );
    write_message(
        root,
        &MessageSpec {
            role: "INFRA",
            id: INFRA_ANSWER,
            thread_id: OWNER_ROOT,
            parent_id: Some(OWNER_ROOT),
            kind: "answer",
            created_at: "2026-01-02T03:05:06.789Z",
            extras: vec![],
            unlisted: vec![("unlisted-extra-5f053.bin", b"unlisted-bytes")],
        },
    );
    write_message(
        root,
        &MessageSpec {
            role: "OWNER",
            id: OWNER_RESOLUTION,
            thread_id: OWNER_ROOT,
            parent_id: Some(INFRA_ANSWER),
            kind: "resolution",
            created_at: "2026-01-02T03:06:07.890Z",
            extras: vec![],
            unlisted: vec![],
        },
    );
    write_message(
        root,
        &MessageSpec {
            role: "OWNER",
            id: OWNER_STATUS,
            thread_id: OWNER_ROOT,
            parent_id: Some(INFRA_ANSWER),
            kind: "status",
            created_at: "2026-01-02T03:07:08.901Z",
            extras: vec![],
            unlisted: vec![],
        },
    );
    write_message(
        root,
        &MessageSpec {
            role: "INFRA",
            id: INFRA_BROKEN,
            thread_id: OWNER_ROOT,
            parent_id: Some(MISSING_PARENT),
            kind: "clarification",
            created_at: "2026-01-02T03:08:09.012Z",
            extras: vec![],
            unlisted: vec![],
        },
    );
    write_message(
        root,
        &MessageSpec {
            role: "OWNER",
            id: DUPLICATE,
            thread_id: DUPLICATE,
            parent_id: None,
            kind: "question",
            created_at: "2026-01-02T03:09:10.123Z",
            extras: vec![],
            unlisted: vec![],
        },
    );
    write_message(
        root,
        &MessageSpec {
            role: "INFRA",
            id: DUPLICATE,
            thread_id: DUPLICATE,
            parent_id: None,
            kind: "question",
            created_at: "2026-01-02T03:09:10.123Z",
            extras: vec![],
            unlisted: vec![],
        },
    );
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Entry {
    relative: String,
    kind: &'static str,
    size: u64,
    mtime_nanos: Option<u128>,
    #[cfg(unix)]
    mode: u32,
    digest: String,
}

fn snapshot(root: &Path) -> Vec<Entry> {
    fn walk(root: &Path, dir: &Path, entries: &mut Vec<Entry>) {
        let mut names: Vec<PathBuf> = fs::read_dir(dir)
            .expect("read dir")
            .map(|entry| entry.expect("entry").path())
            .collect();
        names.sort();
        for path in names {
            let relative = path
                .strip_prefix(root)
                .expect("relative")
                .components()
                .map(|component| component.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            let metadata = fs::symlink_metadata(&path).expect("metadata");
            let mtime_nanos = metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|duration| duration.as_nanos());
            if metadata.is_dir() {
                entries.push(Entry {
                    relative: relative.clone(),
                    kind: "dir",
                    size: 0,
                    mtime_nanos,
                    #[cfg(unix)]
                    mode: {
                        use std::os::unix::fs::PermissionsExt;
                        metadata.permissions().mode()
                    },
                    digest: String::new(),
                });
                walk(root, &path, entries);
            } else {
                let bytes = fs::read(&path).expect("read file");
                entries.push(Entry {
                    relative,
                    kind: "file",
                    size: metadata.len(),
                    mtime_nanos,
                    #[cfg(unix)]
                    mode: {
                        use std::os::unix::fs::PermissionsExt;
                        metadata.permissions().mode()
                    },
                    digest: hex_sha(&bytes),
                });
            }
        }
    }
    let mut entries = Vec::new();
    walk(root, root, &mut entries);
    entries.sort();
    entries
}

#[cfg(unix)]
fn set_modes(root: &Path, file_mode: u32, dir_mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    fn walk(path: &Path, file_mode: u32, dir_mode: u32) {
        let mut names: Vec<PathBuf> = fs::read_dir(path)
            .expect("read dir")
            .map(|entry| entry.expect("entry").path())
            .collect();
        names.sort();
        for child in names {
            let metadata = fs::symlink_metadata(&child).expect("metadata");
            if metadata.is_dir() {
                walk(&child, file_mode, dir_mode);
                fs::set_permissions(&child, fs::Permissions::from_mode(dir_mode))
                    .expect("chmod dir");
            } else {
                fs::set_permissions(&child, fs::Permissions::from_mode(file_mode))
                    .expect("chmod file");
            }
        }
    }
    walk(root, file_mode, dir_mode);
    fs::set_permissions(root, fs::Permissions::from_mode(dir_mode)).expect("chmod root");
}

fn expected_ordered_digest(share: &Path) -> String {
    let mut records = vec![
        (
            "2026-01-02T03:04:05.678Z".to_owned(),
            OWNER_ROOT.to_owned(),
            read_manifest_digest(share, "OWNER", OWNER_ROOT),
        ),
        (
            "2026-01-02T03:05:06.789Z".to_owned(),
            INFRA_ANSWER.to_owned(),
            read_manifest_digest(share, "INFRA", INFRA_ANSWER),
        ),
        (
            "2026-01-02T03:06:07.890Z".to_owned(),
            OWNER_RESOLUTION.to_owned(),
            read_manifest_digest(share, "OWNER", OWNER_RESOLUTION),
        ),
        (
            "2026-01-02T03:07:08.901Z".to_owned(),
            OWNER_STATUS.to_owned(),
            read_manifest_digest(share, "OWNER", OWNER_STATUS),
        ),
        (
            "2026-01-02T03:08:09.012Z".to_owned(),
            INFRA_BROKEN.to_owned(),
            read_manifest_digest(share, "INFRA", INFRA_BROKEN),
        ),
        (
            "2026-01-02T03:09:10.123Z".to_owned(),
            DUPLICATE.to_owned(),
            read_manifest_digest(share, "OWNER", DUPLICATE),
        ),
        (
            "2026-01-02T03:09:10.123Z".to_owned(),
            DUPLICATE.to_owned(),
            read_manifest_digest(share, "INFRA", DUPLICATE),
        ),
    ];
    records.sort();
    let mut hasher = Sha256::new();
    let mut first = true;
    for (created_at, message_id, manifest_digest) in records {
        for field in [
            created_at.as_str(),
            message_id.as_str(),
            manifest_digest.as_str(),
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

fn read_manifest_digest(share: &Path, role: &str, id: &str) -> String {
    let path = share.join(role).join(id).join("manifest.json");
    let value: Value = serde_json::from_slice(&fs::read(path).expect("manifest")).expect("json");
    value["manifest_digest"]
        .as_str()
        .expect("digest")
        .to_owned()
}

fn assert_redacted(value: &Value, share: &Path) {
    let text = value.to_string();
    let absolute = share.to_string_lossy().into_owned();
    assert!(!text.contains(BODY_MARKER), "body leaked");
    assert!(!text.contains(SUBJECT_MARKER), "subject leaked");
    assert!(!text.contains(ATTACHMENT_NAME), "attachment name leaked");
    assert!(
        !text.contains("unlisted-extra-5f053.bin"),
        "unlisted name leaked"
    );
    assert!(!text.contains(&absolute), "absolute share path leaked");
}

#[test]
fn reports_the_synthetic_share_without_writing_anything() {
    let temp = tempfile::TempDir::new().expect("temp");
    let share = temp.path().join("share");
    fs::create_dir_all(&share).expect("share");
    build_share(&share);

    let before = snapshot(&share);
    let output = run(&share, &[]);
    assert_eq!(output.status.code(), Some(0), "{:?}", output);
    let value = envelope(&output);
    let after = snapshot(&share);
    assert_eq!(before, after, "inventory changed the share");
    assert!(!share.join("OWNER/.lock.tmp").exists());
    assert!(!share.join("OWNER/.tmp-new").exists());

    let data = &value["data"];
    assert_eq!(data["share"]["protocol_version"], 1);
    assert_eq!(data["share"]["channel_id"], CHANNEL);
    assert_eq!(data["share"]["roles"], json!(["OWNER", "INFRA"]));
    assert_eq!(data["share"]["poll_interval_ms"], 1000);

    let roles = data["roles"].as_array().expect("roles");
    assert_eq!(roles.len(), 2);
    let owner = roles
        .iter()
        .find(|row| row["role"] == "OWNER")
        .expect("owner");
    let infra = roles
        .iter()
        .find(|row| row["role"] == "INFRA")
        .expect("infra");
    assert_eq!(owner["messages"], 4);
    assert_eq!(infra["messages"], 3);
    assert_eq!(owner["lock_present"], true);
    assert_eq!(infra["lock_present"], false);
    assert_eq!(owner["temporaries"], 1);
    assert_eq!(infra["temporaries"], 0);
    assert_eq!(owner["duplicate_ids"], 1);
    assert_eq!(infra["duplicate_ids"], 1);
    assert_eq!(owner["broken_chains"], 0);
    assert_eq!(infra["broken_chains"], 1);
    assert_eq!(owner["state"]["present"], true);
    assert_eq!(owner["state"]["processed"], 2);
    assert_eq!(owner["state"]["unknown"], 1);
    assert_eq!(owner["state"]["missing"], false);
    assert_eq!(infra["state"]["present"], false);
    assert_eq!(infra["state"]["missing"], true);

    assert_eq!(data["messages"]["count"], 7);
    assert_eq!(data["messages"]["roots"], 3);
    assert_eq!(data["messages"]["replies"], 4);
    assert_eq!(
        data["messages"]["ordered_digest"],
        expected_ordered_digest(&share)
    );
    assert_eq!(
        data["messages"]["broken_chains"]
            .as_array()
            .expect("broken")
            .len(),
        1
    );
    let broken = &data["messages"]["broken_chains"][0];
    assert_eq!(broken["message_id"], INFRA_BROKEN);
    assert_eq!(broken["thread_id"], OWNER_ROOT);
    assert_eq!(broken["parent_id"], MISSING_PARENT);
    assert_eq!(broken["reason"], "missing_parent");

    let duplicates = data["duplicates"].as_array().expect("duplicates");
    assert_eq!(duplicates.len(), 1);
    assert_eq!(duplicates[0]["message_id"], DUPLICATE);
    assert_eq!(duplicates[0]["roles"], json!(["OWNER", "INFRA"]));

    let manifests = data["manifests"].as_array().expect("manifests");
    assert!(manifests.iter().any(|row| {
        row["role"] == "OWNER"
            && row["relative_dir"] == format!("OWNER/{OWNER_ROOT}")
            && row["reason"] == "digest_mismatch"
    }));
    assert!(manifests.iter().any(|row| {
        row["role"] == "INFRA"
            && row["relative_dir"] == format!("INFRA/{INFRA_ANSWER}")
            && row["reason"] == "missing_entry"
    }));

    let temporaries = data["temporaries"].as_array().expect("temporaries");
    assert_eq!(temporaries.len(), 1);
    assert_eq!(temporaries[0]["role"], "OWNER");
    assert_eq!(
        temporaries[0]["relative_dir"],
        format!("OWNER/.tmp-{TEMPORARY}")
    );

    let problems = data["problems"].as_array().expect("problems");
    assert!(
        problems
            .iter()
            .any(|row| row["code"] == "missing_protocol_doc")
    );
    assert_eq!(data["complete"], true);

    assert_redacted(&value, &share);

    // A second read is byte-identical and changes nothing.
    let second = envelope(&run(&share, &[]));
    assert_eq!(value["data"], second["data"]);
    assert_eq!(snapshot(&share), before);
}

#[cfg(unix)]
#[test]
fn reads_a_read_only_share_without_changing_modes_or_mtimes() {
    struct RestoreModes(PathBuf);
    impl Drop for RestoreModes {
        fn drop(&mut self) {
            set_modes(&self.0, 0o644, 0o755);
        }
    }
    let temp = tempfile::TempDir::new().expect("temp");
    let share = temp.path().join("share");
    fs::create_dir_all(&share).expect("share");
    build_share(&share);
    let _restore = RestoreModes(share.clone());
    set_modes(&share, 0o444, 0o555);

    let before = snapshot(&share);
    let output = run(&share, &[]);
    assert_eq!(output.status.code(), Some(0), "{:?}", output);
    let value = envelope(&output);
    let after = snapshot(&share);
    assert_eq!(before, after, "read-only inventory changed the share");
    assert_eq!(value["data"]["messages"]["count"], 7);

    // Restore write permission so the temp directory can be removed.
    set_modes(&share, 0o644, 0o755);
}

#[test]
fn refuses_a_missing_share_with_exit_four() {
    let temp = tempfile::TempDir::new().expect("temp");
    let output = run(&temp.path().join("absent"), &[]);
    assert_eq!(output.status.code(), Some(4));
    let value = envelope(&output);
    assert_eq!(value["ok"], false);
    assert_eq!(value["error"]["code"], "legacy_share_unavailable");
    assert_eq!(value["error"]["retryable"], true);
}

#[test]
fn refuses_a_file_path_with_invalid_request() {
    let temp = tempfile::TempDir::new().expect("temp");
    let file = temp.path().join("share");
    fs::write(&file, b"not a directory").expect("file");
    let output = run(&file, &[]);
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(envelope(&output)["error"]["code"], "invalid_request");
}

#[test]
fn refuses_a_missing_or_malformed_channel_descriptor() {
    let temp = tempfile::TempDir::new().expect("temp");
    let share = temp.path().join("share");
    fs::create_dir_all(&share).expect("share");
    let output = run(&share, &[]);
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(envelope(&output)["error"]["code"], "legacy_channel_invalid");

    fs::write(share.join("channel.json"), b"{not json").expect("channel");
    let output = run(&share, &[]);
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(envelope(&output)["error"]["code"], "legacy_channel_invalid");
}

#[test]
fn refuses_an_unknown_protocol_version_with_details() {
    let temp = tempfile::TempDir::new().expect("temp");
    let share = temp.path().join("share");
    fs::create_dir_all(&share).expect("share");
    fs::write(
        share.join("channel.json"),
        channel_json(2, &["OWNER", "INFRA"]),
    )
    .expect("channel");
    let output = run(&share, &[]);
    assert_eq!(output.status.code(), Some(2));
    let value = envelope(&output);
    assert_eq!(value["error"]["code"], "legacy_channel_invalid");
    assert_eq!(value["error"]["details"]["protocol_version"], 2);
    assert_eq!(value["error"]["details"]["supported"], json!([1]));
}

#[test]
fn refuses_a_role_set_other_than_owner_and_infra() {
    let temp = tempfile::TempDir::new().expect("temp");
    let share = temp.path().join("share");
    fs::create_dir_all(&share).expect("share");
    fs::write(
        share.join("channel.json"),
        channel_json(1, &["OWNER", "AGENT"]),
    )
    .expect("channel");
    let output = run(&share, &[]);
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(envelope(&output)["error"]["code"], "legacy_channel_invalid");
}

#[test]
fn refuses_a_mismatched_channel_id() {
    let temp = tempfile::TempDir::new().expect("temp");
    let share = temp.path().join("share");
    fs::create_dir_all(&share).expect("share");
    minimal_share(&share);
    let output = run(
        &share,
        &["--channel-id", "22222222-2222-4222-8222-222222222222"],
    );
    assert_eq!(output.status.code(), Some(2));
    let value = envelope(&output);
    assert_eq!(value["error"]["code"], "legacy_channel_mismatch");
}

#[test]
fn requires_json_and_a_share_argument() {
    let temp = tempfile::TempDir::new().expect("temp");
    let share = temp.path().join("share");
    fs::create_dir_all(&share).expect("share");
    minimal_share(&share);
    let home = scratch::dir(format!("pq-legacy-home-{}", Uuid::new_v4()));
    let output = Command::new(env!("CARGO_BIN_EXE_postquay"))
        .args(["legacy", "inventory", "--share"])
        .arg(&share)
        .env("POSTQUAY_HOME", home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run postquay");
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(envelope(&output)["error"]["code"], "json_required");
}

#[cfg(target_os = "linux")]
#[test]
fn an_approved_session_is_refused_before_reading_the_share() {
    use std::io::Write;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::process::CommandExt;

    let fd = unsafe {
        libc::memfd_create(
            c"postquay-legacy-test".as_ptr(),
            libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
        )
    };
    assert!(fd >= 0, "memfd_create failed");
    let mut handle = unsafe { std::fs::File::from_raw_fd(fd) };
    writeln!(handle, "postquay-session-v1:{}", "a".repeat(64)).expect("write capability");
    let seals = libc::F_SEAL_WRITE | libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL;
    assert!(unsafe { libc::fcntl(fd, libc::F_ADD_SEALS, seals) } >= 0);
    let raw = handle.as_raw_fd();

    let home = scratch::dir(format!("pq-legacy-home-{}", Uuid::new_v4()));
    let mut command = Command::new(env!("CARGO_BIN_EXE_postquay"));
    command
        .args([
            "legacy",
            "inventory",
            "--share",
            "/nonexistent/synthetic-share",
            "--json",
        ])
        .env("POSTQUAY_HOME", home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    unsafe {
        command.pre_exec(move || {
            if libc::dup2(raw, 3) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::fcntl(3, libc::F_SETFD, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let output = command.output().expect("run postquay");
    assert_eq!(output.status.code(), Some(5));
    assert_eq!(envelope(&output)["error"]["code"], "operator_forbidden");
}
