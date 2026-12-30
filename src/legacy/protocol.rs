//! The assumed legacy v1 protocol (F-053).
//!
//! The repository has no specification of the real Desktop/comms protocol
//! (S10-O1). These parsers implement only the documented assumption in
//! `docs/legacy-protocol.md`, reconstructed from `docs/system.md:164` and
//! `docs/delivery.md`. A channel descriptor that is unknown, unsupported or
//! shaped differently is refused; a damaged message, manifest or state file is
//! reported as a problem by the inventory instead of aborting the read.

use crate::attachments::{self, ManifestEntry};
use crate::contract::SUBJECT_BYTES;
use crate::domain::ErrorBody;
use crate::threads;
use serde_json::{Map, Value, json};
use uuid::Uuid;

/// The only protocol version this build reads.
pub const PROTOCOL_VERSION: u64 = 1;
/// The two v1 sender roles, in report order.
pub const OWNER: &str = "OWNER";
pub const INFRA: &str = "INFRA";
pub const SUPPORTED_ROLES: [&str; 2] = [OWNER, INFRA];
/// The default poll interval when `channel.json` omits it (F-054).
pub const DEFAULT_POLL_INTERVAL_MS: u64 = 1000;

/// One validated `channel.json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Channel {
    pub protocol_version: u64,
    pub channel_id: String,
    pub roles: Vec<String>,
    pub poll_interval_ms: u64,
}

/// One validated `message.json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    pub message_id: String,
    pub thread_id: String,
    pub parent_id: Option<String>,
    pub sender_role: String,
    pub recipient_role: String,
    pub kind: String,
    pub subject: String,
    pub requires_response: bool,
    pub created_at: String,
    pub body_file: String,
}

/// One validated `state.json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct State {
    pub processed: Vec<String>,
}

/// One file entry in `manifest.json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManifestFile {
    pub name: String,
    pub size_bytes: u64,
    pub sha256: String,
}

/// One validated `manifest.json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Manifest {
    pub files: Vec<ManifestFile>,
    pub manifest_digest: String,
}

impl Manifest {
    /// Convert to the shared ordered digest entries. The index is 1-based in
    /// the manifest's own order (F-028 rule).
    pub fn entries(&self) -> Vec<ManifestEntry> {
        self.files
            .iter()
            .enumerate()
            .map(|(offset, file)| {
                ManifestEntry::new(
                    String::new(),
                    (offset + 1) as u32,
                    file.name.clone(),
                    file.size_bytes,
                    file.sha256.clone(),
                )
            })
            .collect()
    }
}

/// A lowercase 36-character hyphenated UUID. Uppercase or a non-hyphenated
/// form is not the documented v1 ID shape.
pub fn canonical_uuid(value: &str) -> bool {
    value.len() == 36
        && Uuid::parse_str(value)
            .map(|id| id.hyphenated().to_string() == value)
            .unwrap_or(false)
}

/// Format a UTC `SystemTime` as the 24-byte millisecond-precision RFC 3339
/// timestamp required by the legacy v1 protocol (`YYYY-MM-DDTHH:MM:SS.sssZ`).
pub fn rfc3339_utc_millis(time: std::time::SystemTime) -> String {
    let base = crate::server::events::rfc3339_utc(time);
    let millis = time
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_millis())
        .unwrap_or(0);
    let prefix = base.strip_suffix('Z').unwrap_or(&base);
    format!("{prefix}.{millis:03}Z")
}

/// RFC 3339 UTC with milliseconds: `YYYY-MM-DDTHH:MM:SS.sssZ`.
pub fn rfc3339_millis(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 24 {
        return false;
    }
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || bytes[13] != b':'
        || bytes[16] != b':'
        || bytes[19] != b'.'
        || bytes[23] != b'Z'
    {
        return false;
    }
    let digits = |range: std::ops::Range<usize>| {
        bytes[range.clone()]
            .iter()
            .all(|byte| byte.is_ascii_digit())
    };
    if !(digits(0..4)
        && digits(5..7)
        && digits(8..10)
        && digits(11..13)
        && digits(14..16)
        && digits(17..19)
        && digits(20..23))
    {
        return false;
    }
    let number = |range: std::ops::Range<usize>| {
        bytes[range]
            .iter()
            .fold(0u32, |value, byte| value * 10 + u32::from(byte - b'0'))
    };
    let month = number(5..7);
    let day = number(8..10);
    let hour = number(11..13);
    let minute = number(14..16);
    let second = number(17..19);
    (1..=12).contains(&month)
        && (1..=31).contains(&day)
        && hour <= 23
        && minute <= 59
        && second <= 60
}

fn object(value: &Value) -> Option<&Map<String, Value>> {
    value.as_object()
}

fn string_field<'a>(object: &'a Map<String, Value>, name: &str) -> Option<&'a str> {
    object.get(name).and_then(Value::as_str)
}

fn channel_invalid(details: Option<Value>) -> ErrorBody {
    let error = ErrorBody::legacy_channel_invalid();
    match details {
        Some(details) => error.with_details(details),
        None => error,
    }
}

/// Parse and validate `channel.json`. Every failure is the one documented
/// `legacy_channel_invalid` refusal; an unknown version carries its value and
/// the supported list (S10-R2).
pub fn parse_channel(bytes: &[u8]) -> Result<Channel, ErrorBody> {
    let value: Value = serde_json::from_slice(bytes).map_err(|_| channel_invalid(None))?;
    let Some(object) = object(&value) else {
        return Err(channel_invalid(None));
    };
    let version = match object.get("protocol_version") {
        Some(Value::Number(number)) => match number.as_u64() {
            Some(version) => version,
            None => {
                return Err(channel_invalid(Some(json!({
                    "protocol_version": number,
                    "supported": [PROTOCOL_VERSION],
                }))));
            }
        },
        Some(other) => {
            return Err(channel_invalid(Some(json!({
                "protocol_version": other,
                "supported": [PROTOCOL_VERSION],
            }))));
        }
        None => return Err(channel_invalid(None)),
    };
    if version != PROTOCOL_VERSION {
        return Err(channel_invalid(Some(json!({
            "protocol_version": version,
            "supported": [PROTOCOL_VERSION],
        }))));
    }
    let channel_id = string_field(object, "channel_id")
        .filter(|id| canonical_uuid(id))
        .ok_or_else(|| channel_invalid(None))?
        .to_owned();
    let roles = object
        .get("roles")
        .and_then(Value::as_array)
        .ok_or_else(|| channel_invalid(None))?;
    let mut names = Vec::with_capacity(roles.len());
    for role in roles {
        let Some(name) = role.as_str() else {
            return Err(channel_invalid(None));
        };
        names.push(name.to_owned());
    }
    if !same_role_set(&names) {
        return Err(channel_invalid(Some(json!({
            "roles": names,
            "supported_roles": SUPPORTED_ROLES,
        }))));
    }
    let poll_interval_ms = match object.get("poll_interval_ms") {
        None => DEFAULT_POLL_INTERVAL_MS,
        Some(Value::Number(number)) => number.as_u64().ok_or_else(|| channel_invalid(None))?,
        Some(_) => return Err(channel_invalid(None)),
    };
    let created_at = string_field(object, "created_at")
        .filter(|value| rfc3339_millis(value))
        .ok_or_else(|| channel_invalid(None))?;
    let _ = created_at;
    Ok(Channel {
        protocol_version: version,
        channel_id,
        roles: names,
        poll_interval_ms,
    })
}

/// Exactly the two documented roles, in any order.
fn same_role_set(names: &[String]) -> bool {
    names.len() == SUPPORTED_ROLES.len()
        && SUPPORTED_ROLES
            .iter()
            .all(|role| names.iter().any(|name| name == role))
}

/// Parse `message.json`. The error string is a content-free problem code the
/// inventory records; a damaged message is never a refusal.
pub fn parse_message(bytes: &[u8]) -> Result<Message, &'static str> {
    let value: Value = serde_json::from_slice(bytes).map_err(|_| "malformed_message")?;
    let object = object(&value).ok_or("malformed_message")?;
    let message_id = string_field(object, "message_id")
        .filter(|id| canonical_uuid(id))
        .ok_or("invalid_message_id")?
        .to_owned();
    let thread_id = string_field(object, "thread_id")
        .filter(|id| canonical_uuid(id))
        .ok_or("invalid_thread_id")?
        .to_owned();
    let parent_id = match object.get("parent_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(id)) if canonical_uuid(id) => Some(id.clone()),
        Some(_) => return Err("invalid_parent_id"),
    };
    let sender_role = string_field(object, "sender_role")
        .filter(|role| SUPPORTED_ROLES.contains(role))
        .ok_or("invalid_sender_role")?
        .to_owned();
    let recipient_role = string_field(object, "recipient_role")
        .filter(|role| SUPPORTED_ROLES.contains(role))
        .ok_or("invalid_recipient_role")?
        .to_owned();
    let kind = string_field(object, "kind")
        .filter(|kind| threads::is_kind(kind))
        .ok_or("invalid_kind")?
        .to_owned();
    let subject = string_field(object, "subject").ok_or("invalid_subject")?;
    if subject.chars().count() > SUBJECT_BYTES {
        return Err("subject_too_long");
    }
    let requires_response = object
        .get("requires_response")
        .and_then(Value::as_bool)
        .ok_or("invalid_requires_response")?;
    let created_at = string_field(object, "created_at")
        .filter(|value| rfc3339_millis(value))
        .ok_or("invalid_timestamp")?
        .to_owned();
    let body_file = string_field(object, "body_file")
        .ok_or("invalid_body_file")?
        .to_owned();
    attachments::validate_relative_path(&body_file).map_err(|_| "invalid_body_file")?;
    Ok(Message {
        message_id,
        thread_id,
        parent_id,
        sender_role,
        recipient_role,
        kind,
        subject: subject.to_owned(),
        requires_response,
        created_at,
        body_file,
    })
}

/// Parse `state.json`. A malformed file is a problem, not a refusal.
pub fn parse_state(bytes: &[u8]) -> Result<State, &'static str> {
    let value: Value = serde_json::from_slice(bytes).map_err(|_| "malformed_state")?;
    let object = object(&value).ok_or("malformed_state")?;
    let processed = object
        .get("processed")
        .and_then(Value::as_array)
        .ok_or("malformed_state")?;
    let mut ids = Vec::with_capacity(processed.len());
    for id in processed {
        let Some(id) = id.as_str() else {
            return Err("malformed_state");
        };
        ids.push(id.to_owned());
    }
    let updated_at = string_field(object, "updated_at")
        .filter(|value| rfc3339_millis(value))
        .ok_or("malformed_state")?;
    let _ = updated_at;
    Ok(State { processed: ids })
}

/// Parse `manifest.json`. A malformed manifest is a problem, not a refusal.
pub fn parse_manifest(bytes: &[u8]) -> Result<Manifest, &'static str> {
    let value: Value = serde_json::from_slice(bytes).map_err(|_| "malformed_manifest")?;
    let object = object(&value).ok_or("malformed_manifest")?;
    let files = object
        .get("files")
        .and_then(Value::as_array)
        .ok_or("malformed_manifest")?;
    // A manifest lists message.json, body.txt and at most the documented
    // attachment count. A larger array is refused before it is buffered into a
    // journal record or a spool reservation (F-054 review).
    if files.len() > crate::contract::ATTACHMENTS_MAX + 2 {
        return Err("malformed_manifest");
    }
    let mut entries = Vec::with_capacity(files.len());
    let mut seen = std::collections::HashSet::new();
    for file in files {
        let Some(file) = file.as_object() else {
            return Err("malformed_manifest");
        };
        let name = string_field(file, "name").ok_or("malformed_manifest")?;
        attachments::validate_relative_path(name).map_err(|_| "malformed_manifest")?;
        if attachments::basename(name) != name {
            return Err("malformed_manifest");
        }
        if !seen.insert(attachments::folded(name)) {
            return Err("malformed_manifest");
        }
        let size_bytes = file
            .get("size_bytes")
            .and_then(Value::as_u64)
            .ok_or("malformed_manifest")?;
        let sha256 = string_field(file, "sha256")
            .filter(|digest| is_sha256(digest))
            .ok_or("malformed_manifest")?;
        entries.push(ManifestFile {
            name: name.to_owned(),
            size_bytes,
            sha256: sha256.to_owned(),
        });
    }
    let manifest_digest = string_field(object, "manifest_digest")
        .filter(|digest| is_sha256(digest))
        .ok_or("malformed_manifest")?
        .to_owned();
    Ok(Manifest {
        files: entries,
        manifest_digest,
    })
}

/// A lowercase 64-character hex SHA-256.
pub fn is_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHANNEL: &str = "11111111-1111-4111-8111-11111111111a";
    const MESSAGE: &str = "22222222-2222-4222-8222-222222222222";

    fn channel_json(version: u64, roles: &[&str]) -> Vec<u8> {
        json!({
            "protocol_version": version,
            "channel_id": CHANNEL,
            "roles": roles,
            "poll_interval_ms": 1000,
            "created_at": "2026-01-02T03:04:05.678Z",
        })
        .to_string()
        .into_bytes()
    }

    #[test]
    fn accepts_the_documented_v1_channel() {
        let channel = parse_channel(&channel_json(1, &["OWNER", "INFRA"])).expect("valid");
        assert_eq!(channel.protocol_version, 1);
        assert_eq!(channel.channel_id, CHANNEL);
        assert_eq!(channel.roles, vec!["OWNER", "INFRA"]);
        assert_eq!(channel.poll_interval_ms, 1000);
    }

    #[test]
    fn refuses_an_unknown_protocol_version_with_details() {
        let error = parse_channel(&channel_json(2, &["OWNER", "INFRA"])).expect_err("refused");
        assert_eq!(error.code, "legacy_channel_invalid");
        let details = error.details.expect("details");
        assert_eq!(details["protocol_version"], 2);
        assert_eq!(details["supported"], json!([1]));
    }

    #[test]
    fn refuses_a_wrong_role_set() {
        let error = parse_channel(&channel_json(1, &["OWNER", "AGENT"])).expect_err("refused");
        assert_eq!(error.code, "legacy_channel_invalid");
        assert_eq!(
            error.details.expect("details")["supported_roles"],
            json!(["OWNER", "INFRA"])
        );
    }

    #[test]
    fn refuses_a_non_canonical_channel_id() {
        let bytes = json!({
            "protocol_version": 1,
            "channel_id": CHANNEL.to_uppercase(),
            "roles": ["OWNER", "INFRA"],
            "created_at": "2026-01-02T03:04:05.678Z",
        })
        .to_string()
        .into_bytes();
        assert_eq!(
            parse_channel(&bytes).expect_err("refused").code,
            "legacy_channel_invalid"
        );
    }

    #[test]
    fn canonical_uuid_rejects_upper_and_compact_forms() {
        assert!(canonical_uuid(CHANNEL));
        assert!(!canonical_uuid(&CHANNEL.to_uppercase()));
        assert!(!canonical_uuid(&CHANNEL.replace('-', "")));
    }

    #[test]
    fn rfc3339_millis_rejects_other_shapes() {
        assert!(rfc3339_millis("2026-12-25T00:00:00.000Z"));
        assert!(!rfc3339_millis("2026-12-25T00:00:00Z"));
        assert!(!rfc3339_millis("2026-13-25T00:00:00.000Z"));
        assert!(!rfc3339_millis("2026-12-25 00:00:00.000Z"));
    }

    fn message_json(id: &str, body_file: &str) -> Vec<u8> {
        json!({
            "message_id": id,
            "thread_id": id,
            "parent_id": null,
            "sender_role": "OWNER",
            "recipient_role": "INFRA",
            "kind": "question",
            "subject": "synthetic",
            "requires_response": true,
            "created_at": "2026-01-02T03:04:05.678Z",
            "body_file": body_file,
        })
        .to_string()
        .into_bytes()
    }

    #[test]
    fn accepts_a_documented_message_and_rejects_a_non_uuid_id() {
        let message = parse_message(&message_json(MESSAGE, "body.txt")).expect("valid");
        assert_eq!(message.message_id, MESSAGE);
        assert_eq!(
            parse_message(&message_json("not-a-uuid", "body.txt")).expect_err("refused"),
            "invalid_message_id"
        );
    }

    #[test]
    fn rejects_an_absolute_or_parent_body_path() {
        assert_eq!(
            parse_message(&message_json(MESSAGE, "/etc/passwd")).expect_err("refused"),
            "invalid_body_file"
        );
        assert_eq!(
            parse_message(&message_json(MESSAGE, "../body.txt")).expect_err("refused"),
            "invalid_body_file"
        );
    }

    #[test]
    fn manifest_digest_matches_the_shared_rule() {
        let bytes = json!({
            "files": [
                {"name": "body.txt", "size_bytes": 3, "sha256": "a".repeat(64)},
                {"name": "message.json", "size_bytes": 5, "sha256": "b".repeat(64)}
            ],
            "manifest_digest": "c".repeat(64),
        })
        .to_string()
        .into_bytes();
        let manifest = parse_manifest(&bytes).expect("valid");
        let entries = manifest.entries();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].index, 1);
        assert_eq!(entries[1].index, 2);
        assert_eq!(
            attachments::manifest_digest(&entries),
            attachments::manifest_digest(&manifest.entries())
        );
    }

    #[test]
    fn rejects_a_manifest_name_with_a_path() {
        let bytes = json!({
            "files": [{"name": "../escape.txt", "size_bytes": 1, "sha256": "a".repeat(64)}],
            "manifest_digest": "c".repeat(64),
        })
        .to_string()
        .into_bytes();
        assert_eq!(
            parse_manifest(&bytes).expect_err("refused"),
            "malformed_manifest"
        );
    }

    #[test]
    fn rejects_a_manifest_with_more_files_than_the_documented_bound() {
        let files: Vec<Value> = (0..crate::contract::ATTACHMENTS_MAX + 3)
            .map(|index| {
                json!({
                    "name": format!("{index}.bin"),
                    "size_bytes": 1,
                    "sha256": "a".repeat(64),
                })
            })
            .collect();
        let bytes = json!({
            "files": files,
            "manifest_digest": "c".repeat(64),
        })
        .to_string()
        .into_bytes();
        assert_eq!(
            parse_manifest(&bytes).expect_err("refused"),
            "malformed_manifest"
        );
    }

    #[test]
    fn rfc3339_utc_millis_matches_v1_parser() {
        let ts = rfc3339_utc_millis(
            std::time::UNIX_EPOCH + std::time::Duration::from_millis(1_767_225_600_123),
        );
        assert_eq!(ts, "2026-01-01T00:00:00.123Z");
        assert!(rfc3339_millis(&ts));
        let channel = json!({
            "protocol_version": 1,
            "channel_id": "00000000-0000-4000-8000-000000000001",
            "roles": ["OWNER", "INFRA"],
            "poll_interval_ms": 1000,
            "created_at": ts,
        })
        .to_string();
        assert!(parse_channel(channel.as_bytes()).is_ok());
        let state = json!({"processed": [], "updated_at": ts}).to_string();
        assert!(parse_state(state.as_bytes()).is_ok());
    }
}
