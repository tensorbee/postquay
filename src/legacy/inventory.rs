//! The read-only legacy inventory report (F-053).
//!
//! The report carries IDs, counts, sizes, digests, role names and share-relative
//! paths only (S10-R7). It never carries a body, subject, attachment name or
//! absolute path. A damaged share is a successful inspection that reports its
//! problems; only a missing share, an invalid channel descriptor or a channel
//! mismatch is a refusal.

use crate::attachments;
use crate::contract::BODY_BYTES;
use crate::domain::ErrorBody;
use crate::legacy::protocol::{self, Manifest};
use crate::legacy::share::{
    self, ActualFile, MAX_CHANNEL_BYTES, MAX_MANIFEST_BYTES, MAX_STATE_BYTES, ManifestIssue,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::Path;

const PROTOCOL_DOC: &str = "PROTOCOL.md";

/// One content-free problem finding.
struct Problem {
    code: &'static str,
    role: Option<&'static str>,
    relative_path: Option<String>,
    /// A count for a problem that aggregates entries (a non-UTF-8 name count).
    count: Option<usize>,
}

#[derive(Default)]
struct Problems(Vec<Problem>);

impl Problems {
    fn push(
        &mut self,
        code: &'static str,
        role: Option<&'static str>,
        relative_path: Option<String>,
    ) {
        self.push_count(code, role, relative_path, None);
    }

    fn push_count(
        &mut self,
        code: &'static str,
        role: Option<&'static str>,
        relative_path: Option<String>,
        count: Option<usize>,
    ) {
        self.0.push(Problem {
            code,
            role,
            relative_path,
            count,
        });
    }

    fn to_json(&self) -> Vec<Value> {
        let mut rows: Vec<Value> = self
            .0
            .iter()
            .map(|problem| {
                let mut row = json!({
                    "code": problem.code,
                    "role": problem.role,
                    "relative_path": problem.relative_path,
                });
                if let Some(count) = problem.count {
                    row["count"] = json!(count);
                }
                row
            })
            .collect();
        rows.sort_by_key(|row| {
            (
                row["code"].as_str().unwrap_or("").to_owned(),
                row["role"].as_str().unwrap_or("").to_owned(),
                row["relative_path"].as_str().unwrap_or("").to_owned(),
            )
        });
        rows
    }
}

/// One verified message.
struct ScannedMessage {
    message_id: String,
    thread_id: String,
    parent_id: Option<String>,
    created_at: String,
    manifest_digest: String,
    bytes: u64,
}

/// One manifest finding tied to its message directory.
struct ManifestReport {
    role: &'static str,
    relative_dir: String,
    issue: ManifestIssue,
}

#[derive(Default)]
struct RoleState {
    present: bool,
    processed: usize,
    processed_ids: Vec<String>,
    unknown: usize,
    missing: bool,
}

#[derive(Default)]
struct RoleScan {
    role: &'static str,
    messages: Vec<ScannedMessage>,
    temporaries: Vec<String>,
    state: RoleState,
    lock_present: bool,
    manifests: Vec<ManifestReport>,
}

/// Inspect a legacy share without writing anything. `expected_channel` is the
/// optional `--channel-id` filter.
pub fn inventory(share_root: &Path, expected_channel: Option<&str>) -> Result<Value, ErrorBody> {
    if share::is_reparse(share_root) {
        return Err(ErrorBody::invalid_request());
    }
    let metadata = match fs::symlink_metadata(share_root) {
        Ok(metadata) => metadata,
        Err(_) => return Err(ErrorBody::legacy_share_unavailable()),
    };
    if !metadata.is_dir() {
        return Err(ErrorBody::invalid_request());
    }

    let channel_path = share_root.join("channel.json");
    if share::is_reparse(&channel_path) {
        return Err(ErrorBody::legacy_channel_invalid());
    }
    let channel_bytes = share::read_file(&channel_path, MAX_CHANNEL_BYTES)
        .map_err(|_| ErrorBody::legacy_channel_invalid())?;
    let channel = protocol::parse_channel(&channel_bytes)?;
    if let Some(expected) = expected_channel
        && expected != channel.channel_id
    {
        return Err(ErrorBody::legacy_channel_mismatch());
    }

    let mut problems = Problems::default();
    check_protocol_doc(share_root, &mut problems);

    let mut scans = Vec::with_capacity(protocol::SUPPORTED_ROLES.len());
    for role in protocol::SUPPORTED_ROLES {
        scans.push(scan_role(share_root, role, &mut problems));
    }

    let mut ids: BTreeMap<String, BTreeSet<&'static str>> = BTreeMap::new();
    for scan in &scans {
        for message in &scan.messages {
            ids.entry(message.message_id.clone())
                .or_default()
                .insert(scan.role);
        }
    }
    let known: HashSet<&str> = ids.keys().map(String::as_str).collect();

    let mut duplicates = Vec::new();
    for (message_id, roles) in &ids {
        if roles.len() > 1 {
            let ordered: Vec<&str> = protocol::SUPPORTED_ROLES
                .iter()
                .copied()
                .filter(|role| roles.contains(role))
                .collect();
            duplicates.push(json!({
                "message_id": message_id,
                "roles": ordered,
            }));
        }
    }

    let mut broken_chains = Vec::new();
    let mut roots = 0usize;
    let mut replies = 0usize;
    let mut role_broken: BTreeMap<&'static str, usize> = BTreeMap::new();
    for scan in &scans {
        for message in &scan.messages {
            if message.thread_id == message.message_id {
                roots += 1;
                continue;
            }
            replies += 1;
            let reason = if message
                .parent_id
                .as_deref()
                .map(|parent| !known.contains(parent))
                .unwrap_or(true)
            {
                Some("missing_parent")
            } else if !known.contains(message.thread_id.as_str()) {
                Some("missing_thread")
            } else {
                None
            };
            if let Some(reason) = reason {
                *role_broken.entry(scan.role).or_insert(0) += 1;
                broken_chains.push(json!({
                    "message_id": message.message_id,
                    "thread_id": message.thread_id,
                    "parent_id": message.parent_id,
                    "reason": reason,
                }));
            }
        }
    }
    broken_chains.sort_by_key(|row| {
        (
            row["message_id"].as_str().unwrap_or("").to_owned(),
            row["reason"].as_str().unwrap_or("").to_owned(),
        )
    });

    let mut records: Vec<(String, String, String)> = Vec::new();
    let mut message_bytes = 0u64;
    for scan in &scans {
        for message in &scan.messages {
            message_bytes += message.bytes;
            records.push((
                message.created_at.clone(),
                message.message_id.clone(),
                message.manifest_digest.clone(),
            ));
        }
    }
    records.sort();
    let ordered_digest = share::ordered_digest(&records);

    let mut role_rows = Vec::new();
    for scan in &scans {
        let duplicate_ids = scan
            .messages
            .iter()
            .filter(|message| {
                ids.get(&message.message_id)
                    .map(|roles| roles.len() > 1)
                    .unwrap_or(false)
            })
            .count();
        let broken = role_broken.get(scan.role).copied().unwrap_or(0);
        role_rows.push(json!({
            "role": scan.role,
            "messages": scan.messages.len(),
            "bytes": scan.messages.iter().map(|message| message.bytes).sum::<u64>(),
            "manifest_mismatches": scan.manifests.len(),
            "duplicate_ids": duplicate_ids,
            "broken_chains": broken,
            "temporaries": scan.temporaries.len(),
            "lock_present": scan.lock_present,
            "state": {
                "present": scan.state.present,
                "processed": scan.state.processed,
                "unknown": scan.state.unknown,
                "missing": scan.state.missing,
            },
        }));
    }

    let mut manifest_rows = Vec::new();
    for scan in &scans {
        for report in &scan.manifests {
            let mut row = json!({
                "role": report.role,
                "relative_dir": report.relative_dir,
                "reason": report.issue.reason,
            });
            if let Some(index) = report.issue.file_index {
                row["file_index"] = json!(index);
            }
            if let Some(digest) = &report.issue.expected_digest {
                row["expected_digest"] = json!(digest);
            }
            if let Some(digest) = &report.issue.actual_digest {
                row["actual_digest"] = json!(digest);
            }
            manifest_rows.push(row);
        }
    }
    manifest_rows.sort_by_key(|row| {
        (
            row["role"].as_str().unwrap_or("").to_owned(),
            row["relative_dir"].as_str().unwrap_or("").to_owned(),
            row["file_index"].as_u64().unwrap_or(0),
            row["reason"].as_str().unwrap_or("").to_owned(),
        )
    });

    let mut temporary_rows = Vec::new();
    for scan in &scans {
        for relative_dir in &scan.temporaries {
            temporary_rows.push(json!({
                "role": scan.role,
                "relative_dir": relative_dir,
            }));
        }
    }
    temporary_rows.sort_by_key(|row| {
        (
            row["role"].as_str().unwrap_or("").to_owned(),
            row["relative_dir"].as_str().unwrap_or("").to_owned(),
        )
    });

    let message_count = scans.iter().map(|scan| scan.messages.len()).sum::<usize>();
    Ok(json!({
        "share": {
            "protocol_version": channel.protocol_version,
            "channel_id": channel.channel_id,
            "roles": channel.roles,
            "poll_interval_ms": channel.poll_interval_ms,
        },
        "roles": role_rows,
        "messages": {
            "count": message_count,
            "bytes": message_bytes,
            "ordered_digest": ordered_digest,
            "roots": roots,
            "replies": replies,
            "broken_chains": broken_chains,
        },
        "duplicates": duplicates,
        "manifests": manifest_rows,
        "temporaries": temporary_rows,
        "problems": problems.to_json(),
        "complete": true,
    }))
}

fn check_protocol_doc(root: &Path, problems: &mut Problems) {
    let path = root.join(PROTOCOL_DOC);
    match fs::symlink_metadata(&path) {
        Ok(_) if share::is_reparse(&path) => {
            problems.push("symlink_refused", None, Some(PROTOCOL_DOC.to_owned()));
        }
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => problems.push("invalid_protocol_doc", None, Some(PROTOCOL_DOC.to_owned())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            problems.push("missing_protocol_doc", None, Some(PROTOCOL_DOC.to_owned()));
        }
        Err(_) => problems.push(
            "unreadable_protocol_doc",
            None,
            Some(PROTOCOL_DOC.to_owned()),
        ),
    }
}

fn scan_role(root: &Path, role: &'static str, problems: &mut Problems) -> RoleScan {
    let mut scan = RoleScan {
        role,
        ..RoleScan::default()
    };
    let role_path = root.join(role);
    let metadata = match fs::symlink_metadata(&role_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            scan.state.missing = true;
            problems.push("missing_role_dir", Some(role), Some(role.to_owned()));
            return scan;
        }
        Err(_) => {
            scan.state.missing = true;
            problems.push("unreadable_role_dir", Some(role), Some(role.to_owned()));
            return scan;
        }
    };
    if share::is_reparse(&role_path) {
        scan.state.missing = true;
        problems.push("symlink_refused", Some(role), Some(role.to_owned()));
        return scan;
    }
    if !metadata.is_dir() {
        scan.state.missing = true;
        problems.push("invalid_role_dir", Some(role), Some(role.to_owned()));
        return scan;
    }
    let listing = match share::list_dir(&role_path) {
        Ok(listing) => listing,
        Err(_) => {
            scan.state.missing = true;
            problems.push("unreadable_role_dir", Some(role), Some(role.to_owned()));
            return scan;
        }
    };
    if listing.invalid > 0 {
        // A non-UTF-8 entry cannot be represented in v1 and is never read. The
        // problem carries the count and the parent role only, never name bytes.
        problems.push_count("invalid_name", Some(role), None, Some(listing.invalid));
    }
    let mut state_seen = false;
    for name in listing.names {
        if name == ".lock" {
            scan.lock_present = true;
            continue;
        }
        if name == "state.json" {
            state_seen = true;
            scan.state = read_state(&role_path, role, problems);
            continue;
        }
        if share::is_temporary(&name) {
            let relative_dir = format!("{role}/{name}");
            if !share::temporary_suffix_is_uuid(&name) {
                problems.push("invalid_temporary", Some(role), Some(relative_dir.clone()));
            }
            scan.temporaries.push(relative_dir);
            continue;
        }
        if let Some(message) = scan_message(&role_path, role, &name, problems, &mut scan.manifests)
        {
            scan.messages.push(message);
        }
    }
    if !state_seen {
        scan.state = RoleState {
            missing: true,
            ..RoleState::default()
        };
    }
    let role_ids: HashSet<&str> = scan
        .messages
        .iter()
        .map(|message| message.message_id.as_str())
        .collect();
    if scan.state.present {
        scan.state.unknown = scan
            .state
            .processed_ids
            .iter()
            .filter(|id| !role_ids.contains(id.as_str()))
            .count();
    }
    scan
}

fn read_state(role_path: &Path, role: &'static str, problems: &mut Problems) -> RoleState {
    let path = role_path.join("state.json");
    if share::is_reparse(&path) {
        problems.push(
            "symlink_refused",
            Some(role),
            Some(format!("{role}/state.json")),
        );
        return RoleState {
            missing: true,
            ..RoleState::default()
        };
    }
    match share::read_regular(&path, MAX_STATE_BYTES) {
        Ok(bytes) => match protocol::parse_state(&bytes) {
            Ok(state) => RoleState {
                present: true,
                processed: state.processed.len(),
                processed_ids: state.processed,
                unknown: 0,
                missing: false,
            },
            Err(_) => {
                problems.push(
                    "malformed_state",
                    Some(role),
                    Some(format!("{role}/state.json")),
                );
                RoleState {
                    present: true,
                    ..RoleState::default()
                }
            }
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => RoleState {
            missing: true,
            ..RoleState::default()
        },
        Err(_) => {
            problems.push(
                "unreadable_state",
                Some(role),
                Some(format!("{role}/state.json")),
            );
            RoleState {
                present: true,
                ..RoleState::default()
            }
        }
    }
}

fn scan_message(
    role_path: &Path,
    role: &'static str,
    name: &str,
    problems: &mut Problems,
    manifests: &mut Vec<ManifestReport>,
) -> Option<ScannedMessage> {
    let relative_dir = format!("{role}/{name}");
    let dir = role_path.join(name);
    if share::is_reparse(&dir) {
        problems.push("symlink_refused", Some(role), Some(relative_dir));
        return None;
    }
    let metadata = match fs::symlink_metadata(&dir) {
        Ok(metadata) => metadata,
        Err(_) => {
            problems.push("unreadable_message_dir", Some(role), Some(relative_dir));
            return None;
        }
    };
    if !metadata.is_dir() {
        problems.push("unexpected_entry", Some(role), Some(role.to_owned()));
        return None;
    }

    let message_path = dir.join("message.json");
    if share::is_reparse(&message_path) {
        problems.push("symlink_refused", Some(role), Some(relative_dir));
        return None;
    }
    let message_bytes = match share::read_regular(&message_path, MAX_CHANNEL_BYTES) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            problems.push("missing_message_json", Some(role), Some(relative_dir));
            return None;
        }
        Err(_) => {
            problems.push("unreadable_message_json", Some(role), Some(relative_dir));
            return None;
        }
    };
    let message = match protocol::parse_message(&message_bytes) {
        Ok(message) => message,
        Err(code) => {
            problems.push(code, Some(role), Some(relative_dir));
            return None;
        }
    };
    if message.message_id != name {
        problems.push("id_mismatch", Some(role), Some(relative_dir));
        return None;
    }

    check_body(&dir, role, &relative_dir, &message.body_file, problems);
    let files = collect_files(&dir, role, &relative_dir, problems);
    let bytes = files.iter().map(|file| file.size_bytes).sum::<u64>();

    let manifest = read_manifest(&dir, role, &relative_dir, problems);
    let mut manifest_digest = String::new();
    if let Some(manifest) = manifest {
        manifest_digest = manifest.manifest_digest.clone();
        for issue in share::verify_manifest(&manifest, &files) {
            manifests.push(ManifestReport {
                role,
                relative_dir: relative_dir.clone(),
                issue,
            });
        }
    }

    Some(ScannedMessage {
        message_id: message.message_id,
        thread_id: message.thread_id,
        parent_id: message.parent_id,
        created_at: message.created_at,
        manifest_digest,
        bytes,
    })
}

fn check_body(
    dir: &Path,
    role: &'static str,
    relative_dir: &str,
    body_file: &str,
    problems: &mut Problems,
) {
    let path = share::join(dir, body_file);
    if share::is_reparse(&path) {
        problems.push("symlink_refused", Some(role), Some(relative_dir.to_owned()));
        return;
    }
    match fs::metadata(&path) {
        Ok(metadata) if metadata.is_file() => {
            if metadata.len() > BODY_BYTES as u64 {
                problems.push("body_too_large", Some(role), Some(relative_dir.to_owned()));
            }
        }
        Ok(_) => problems.push("invalid_body", Some(role), Some(relative_dir.to_owned())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            problems.push("missing_body", Some(role), Some(relative_dir.to_owned()));
        }
        Err(_) => problems.push("unreadable_body", Some(role), Some(relative_dir.to_owned())),
    }
}

fn collect_files(
    dir: &Path,
    role: &'static str,
    relative_dir: &str,
    problems: &mut Problems,
) -> Vec<ActualFile> {
    let mut files = Vec::new();
    let listing = match share::list_dir(dir) {
        Ok(listing) => listing,
        Err(_) => {
            problems.push(
                "unreadable_message_dir",
                Some(role),
                Some(relative_dir.to_owned()),
            );
            return files;
        }
    };
    if listing.invalid > 0 {
        problems.push_count(
            "invalid_name",
            Some(role),
            Some(relative_dir.to_owned()),
            Some(listing.invalid),
        );
    }
    for name in listing.names {
        if name == "manifest.json" {
            continue;
        }
        let path = dir.join(&name);
        if share::is_reparse(&path) {
            problems.push("symlink_refused", Some(role), Some(relative_dir.to_owned()));
            continue;
        }
        let metadata = match fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(_) => {
                problems.push("unreadable_file", Some(role), Some(relative_dir.to_owned()));
                continue;
            }
        };
        if !metadata.is_file() {
            problems.push(
                "unexpected_entry",
                Some(role),
                Some(relative_dir.to_owned()),
            );
            continue;
        }
        let sha256 = match share::sha256_file(&path) {
            Ok(sha256) => sha256,
            Err(_) => {
                problems.push("unreadable_file", Some(role), Some(relative_dir.to_owned()));
                continue;
            }
        };
        files.push(ActualFile {
            name,
            size_bytes: metadata.len(),
            sha256,
        });
    }
    files.sort_by(|left, right| {
        attachments::folded(&left.name)
            .cmp(&attachments::folded(&right.name))
            .then_with(|| left.name.cmp(&right.name))
    });
    files
}

fn read_manifest(
    dir: &Path,
    role: &'static str,
    relative_dir: &str,
    problems: &mut Problems,
) -> Option<Manifest> {
    let path = dir.join("manifest.json");
    if share::is_reparse(&path) {
        problems.push("symlink_refused", Some(role), Some(relative_dir.to_owned()));
        return None;
    }
    match share::read_regular(&path, MAX_MANIFEST_BYTES) {
        Ok(bytes) => match protocol::parse_manifest(&bytes) {
            Ok(manifest) => Some(manifest),
            Err(_) => {
                problems.push(
                    "malformed_manifest",
                    Some(role),
                    Some(relative_dir.to_owned()),
                );
                None
            }
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            problems.push(
                "missing_manifest",
                Some(role),
                Some(relative_dir.to_owned()),
            );
            None
        }
        Err(_) => {
            problems.push(
                "unreadable_manifest",
                Some(role),
                Some(relative_dir.to_owned()),
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    use std::io::Write;
    use tempfile::TempDir;

    const CHANNEL: &str = "11111111-1111-4111-8111-111111111111";
    const MESSAGE: &str = "22222222-2222-4222-8222-222222222222";

    fn write_channel(root: &Path) {
        fs::write(
            root.join("channel.json"),
            json!({
                "protocol_version": 1,
                "channel_id": CHANNEL,
                "roles": ["OWNER", "INFRA"],
                "poll_interval_ms": 1000,
                "created_at": "2026-01-02T03:04:05.678Z",
            })
            .to_string(),
        )
        .expect("write channel");
    }

    fn write_message(root: &Path, role: &str, id: &str) {
        let dir = root.join(role).join(id);
        fs::create_dir_all(&dir).expect("create message dir");
        let body = b"synthetic-body";
        fs::write(dir.join("body.txt"), body).expect("write body");
        let body_sha = hex_sha(body);
        let message = json!({
            "message_id": id,
            "thread_id": id,
            "parent_id": null,
            "sender_role": role,
            "recipient_role": if role == "OWNER" { "INFRA" } else { "OWNER" },
            "kind": "question",
            "subject": "synthetic",
            "requires_response": true,
            "created_at": "2026-01-02T03:04:05.678Z",
            "body_file": "body.txt",
        })
        .to_string();
        fs::write(dir.join("message.json"), &message).expect("write message");
        let message_sha = hex_sha(message.as_bytes());
        let entries = vec![
            crate::attachments::ManifestEntry::new(
                String::new(),
                1,
                "body.txt".to_owned(),
                body.len() as u64,
                body_sha.clone(),
            ),
            crate::attachments::ManifestEntry::new(
                String::new(),
                2,
                "message.json".to_owned(),
                message.len() as u64,
                message_sha.clone(),
            ),
        ];
        let digest = attachments::manifest_digest(&entries);
        fs::write(
            dir.join("manifest.json"),
            json!({
                "files": [
                    {"name": "body.txt", "size_bytes": body.len() as u64, "sha256": body_sha},
                    {"name": "message.json", "size_bytes": message.len() as u64, "sha256": message_sha}
                ],
                "manifest_digest": digest,
            })
            .to_string(),
        )
        .expect("write manifest");
    }

    fn hex_sha(bytes: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        format!("{:x}", Sha256::digest(bytes))
    }

    #[test]
    fn reports_a_valid_share_without_content() {
        let temp = TempDir::new().expect("temp");
        write_channel(temp.path());
        write_message(temp.path(), "OWNER", MESSAGE);
        fs::create_dir_all(temp.path().join("INFRA")).expect("infra");
        fs::write(temp.path().join("PROTOCOL.md"), b"human description").expect("doc");
        let report = inventory(temp.path(), None).expect("inventory");
        assert_eq!(report["share"]["channel_id"], CHANNEL);
        assert_eq!(report["messages"]["count"], 1);
        assert_eq!(report["complete"], true);
        let text = report.to_string();
        assert!(!text.contains("synthetic-body"));
        assert!(!text.contains("synthetic"));
    }

    #[test]
    fn reports_a_missing_protocol_doc_as_a_problem() {
        let temp = TempDir::new().expect("temp");
        write_channel(temp.path());
        fs::create_dir_all(temp.path().join("OWNER")).expect("owner");
        fs::create_dir_all(temp.path().join("INFRA")).expect("infra");
        let report = inventory(temp.path(), None).expect("inventory");
        assert!(
            report["problems"]
                .as_array()
                .expect("problems")
                .iter()
                .any(|problem| problem["code"] == "missing_protocol_doc")
        );
    }

    #[test]
    fn refuses_a_mismatched_channel_filter() {
        let temp = TempDir::new().expect("temp");
        write_channel(temp.path());
        let error = inventory(temp.path(), Some("33333333-3333-4333-8333-333333333333"))
            .expect_err("refused");
        assert_eq!(error.code, "legacy_channel_mismatch");
    }

    #[test]
    fn refuses_a_missing_share_and_a_file_share() {
        let temp = TempDir::new().expect("temp");
        let missing = temp.path().join("absent");
        assert_eq!(
            inventory(&missing, None).expect_err("refused").code,
            "legacy_share_unavailable"
        );
        let file = temp.path().join("file");
        fs::File::create(&file).expect("create");
        assert_eq!(
            inventory(&file, None).expect_err("refused").code,
            "invalid_request"
        );
    }

    #[cfg(unix)]
    #[test]
    fn reports_a_symlinked_role_directory_and_skips_it() {
        use std::os::unix::fs::symlink;
        let temp = TempDir::new().expect("temp");
        write_channel(temp.path());
        let real = temp.path().join("real-owner");
        fs::create_dir_all(&real).expect("real");
        symlink(&real, temp.path().join("OWNER")).expect("symlink");
        fs::create_dir_all(temp.path().join("INFRA")).expect("infra");
        let report = inventory(temp.path(), None).expect("inventory");
        assert!(
            report["problems"]
                .as_array()
                .expect("problems")
                .iter()
                .any(|problem| problem["code"] == "symlink_refused")
        );
        assert_eq!(report["roles"][0]["messages"], 0);
    }

    // APFS refuses to create a name that is not valid UTF-8.
    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn reports_a_non_utf8_role_entry_without_name_bytes() {
        use std::os::unix::ffi::OsStringExt;
        let temp = TempDir::new().expect("temp");
        write_channel(temp.path());
        write_message(temp.path(), "OWNER", MESSAGE);
        fs::create_dir_all(temp.path().join("INFRA")).expect("infra");
        let invalid = std::ffi::OsString::from_vec(vec![b'n', 0x80, b'x']);
        fs::create_dir(temp.path().join("INFRA").join(&invalid)).expect("invalid entry");
        let report = inventory(temp.path(), None).expect("inventory");
        let problem = report["problems"]
            .as_array()
            .expect("problems")
            .iter()
            .find(|problem| problem["code"].as_str() == Some("invalid_name"))
            .expect("invalid_name problem");
        assert_eq!(problem["role"].as_str(), Some("INFRA"));
        assert_eq!(problem["count"].as_u64(), Some(1));
        assert!(
            problem["relative_path"].is_null(),
            "the report never carries the invalid name bytes"
        );
        assert_eq!(report["roles"][1]["messages"], 0);
    }

    #[test]
    fn a_written_file_is_never_created_by_inventory() {
        let temp = TempDir::new().expect("temp");
        write_channel(temp.path());
        fs::create_dir_all(temp.path().join("OWNER")).expect("owner");
        fs::create_dir_all(temp.path().join("INFRA")).expect("infra");
        let before: Vec<_> = fs::read_dir(temp.path())
            .expect("read")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        inventory(temp.path(), None).expect("inventory");
        let after: Vec<_> = fs::read_dir(temp.path())
            .expect("read")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        assert_eq!(before, after);
        assert!(!temp.path().join("OWNER/.lock").exists());
    }

    #[test]
    fn writes_a_synthetic_file_only_for_the_fixture() {
        let temp = TempDir::new().expect("temp");
        let path = temp.path().join("fixture.txt");
        let mut file = fs::File::create(&path).expect("create");
        file.write_all(b"fixture").expect("write");
        assert!(path.is_file());
    }
}
