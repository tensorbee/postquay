//! The versioned agent command contract (F-049).
//!
//! One table drives the `context` capability block, the CLI stdin allowlists,
//! the daemon payload allowlists and the contract fixture suite, so the
//! documented surface cannot drift. Nothing here carries content: the values
//! are command names, limits, booleans and protocol numbers.

use crate::bindings::Context;
use crate::domain::{PROTOCOL_MINOR, PROTOCOL_VERSION};
use crate::session::Grant;
use serde_json::{Map, Value, json};

/// The bounded stdin payload (`MAX_STDIN`).
pub const STDIN_BYTES: usize = 128 * 1024;
/// A message body's byte limit.
pub const BODY_BYTES: usize = 65_536;
/// A message subject's byte limit.
pub const SUBJECT_BYTES: usize = 512;
/// The inbox response bound and the maximum `--limit`.
pub const INBOX_MAX: usize = 100;
/// The opaque inbox cursor's maximum encoded length.
pub const CURSOR_BYTES: usize = 256;
/// The thread response bound.
pub const THREAD_MAX: usize = 200;
/// The attachment count per message.
pub const ATTACHMENTS_MAX: usize = 16;
/// The largest single attachment in bytes (256 MiB).
pub const ATTACHMENT_BYTES: u64 = 256 * 1024 * 1024;
/// The largest message bundle in bytes (512 MiB).
pub const MESSAGE_BYTES: u64 = 512 * 1024 * 1024;
/// The smallest and largest `wait --timeout SECS`.
pub const WAIT_MIN_SECONDS: u64 = 1;
pub const WAIT_MAX_SECONDS: u64 = 300;
/// The default `wait --timeout`.
pub const WAIT_DEFAULT_SECONDS: u64 = 30;
/// The extra client budget a bounded wait adds on top of its own timeout.
pub const WAIT_BUDGET_SLACK_SECONDS: u64 = 5;
/// The maximum number of concurrently pending waits one daemon admits.
pub const MAX_PENDING_WAITS: usize = 8;

/// The envelope keys every request may carry.
pub const ENVELOPE_FIELDS: &[&str] = &["version", "request_id", "command", "session"];

/// One documented agent verb: its session action(s) and whether it exists only
/// on a remote profile channel.
pub struct CommandSpec {
    pub name: &'static str,
    pub actions: &'static [&'static str],
    pub remote_only: bool,
}

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "context",
        actions: &["context"],
        remote_only: false,
    },
    CommandSpec {
        name: "inbox",
        actions: &["inbox"],
        remote_only: false,
    },
    CommandSpec {
        name: "thread",
        actions: &["thread"],
        remote_only: false,
    },
    CommandSpec {
        name: "send",
        actions: &["send"],
        remote_only: false,
    },
    CommandSpec {
        name: "reply",
        actions: &["reply"],
        remote_only: false,
    },
    CommandSpec {
        name: "resolve",
        actions: &["resolve"],
        remote_only: false,
    },
    CommandSpec {
        name: "receipt",
        actions: &["receipt"],
        remote_only: false,
    },
    CommandSpec {
        name: "wait",
        actions: &["wait"],
        remote_only: false,
    },
    CommandSpec {
        name: "attachment",
        actions: &["attachment"],
        remote_only: false,
    },
    CommandSpec {
        name: "claim",
        actions: &["claim"],
        remote_only: true,
    },
    CommandSpec {
        name: "renew",
        actions: &["renew"],
        remote_only: true,
    },
    CommandSpec {
        name: "release",
        actions: &["release"],
        remote_only: true,
    },
    CommandSpec {
        name: "effect",
        actions: &["effect_record", "effect_resolve"],
        remote_only: true,
    },
    CommandSpec {
        name: "coordination",
        actions: &["coordination"],
        remote_only: true,
    },
    CommandSpec {
        name: "transition",
        actions: &["transition"],
        remote_only: true,
    },
    CommandSpec {
        name: "transition-preview",
        actions: &["transition"],
        remote_only: true,
    },
    CommandSpec {
        name: "review",
        actions: &["review_read", "review_write"],
        remote_only: false,
    },
    CommandSpec {
        name: "memory",
        actions: &["memory_read", "memory_write"],
        remote_only: false,
    },
];

const FLEET_COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "approval",
        actions: &["send"],
        remote_only: true,
    },
    CommandSpec {
        name: "sync-check",
        actions: &["send"],
        remote_only: true,
    },
    CommandSpec {
        name: "ack",
        actions: &["wait"],
        remote_only: true,
    },
    CommandSpec {
        name: "job",
        actions: &["wait"],
        remote_only: true,
    },
    CommandSpec {
        name: "topic",
        actions: &["wait"],
        remote_only: true,
    },
];

/// A channel is remote when the binding resolves a profile and a server
/// channel. A local channel has neither, so it never advertises a claim, an
/// effect, coordination or a handover.
pub fn is_remote(context: &Context) -> bool {
    context.profile_id.is_some() && context.remote_channel_id.is_some()
}

/// The documented verbs this binding and grant really support.
pub fn commands(context: &Context, grant: &Grant) -> Vec<&'static str> {
    let remote = is_remote(context);
    COMMANDS
        .iter()
        .chain(grant.fleet.iter().flat_map(|_| FLEET_COMMANDS))
        .filter(|spec| !spec.remote_only || remote)
        .filter(|spec| spec.actions.iter().all(|action| grant.allows(action)))
        .map(|spec| spec.name)
        .collect()
}

/// What works on this binding, so a host does not call a remote-only verb on a
/// local channel.
pub fn features(context: &Context, grant: &Grant) -> Value {
    let remote = is_remote(context);
    let mut features = json!({
        "attachments": grant.allows("attachment"),
        "claims": remote
            && grant.allows("claim")
            && grant.allows("renew")
            && grant.allows("release"),
        "coordination": remote && grant.allows("coordination"),
        "handovers": remote && grant.allows("transition"),
        "task_capture": grant.allows("memory_read") && grant.allows("memory_write"),
        "task_memory_mcp": grant.allows("memory_read") || grant.allows("memory_write"),
        // F-051: the real per-binding wake state is filled in by the service;
        // the static default is the local-notification mode.
        "wake": {"enabled": false, "verified": false, "host": Value::Null, "mode": "local"},
        // F-054: the real attachment block is filled in by the service; every
        // other channel keeps the disabled default.
        "legacy": {"enabled": false},
    });
    if let Some(fleet) = &grant.fleet {
        features["fleet"] = json!({
            "project": fleet.project, "role": fleet.role, "lease_epoch": fleet.epoch,
            "heartbeat_default_seconds": DEFAULT_FLEET_HEARTBEAT_SECONDS,
            "heartbeat_max_seconds": MAX_FLEET_HEARTBEAT_SECONDS,
            "sync_paths_max": crate::sync_paths::MAX_PATHS,
        });
    }
    features
}

/// The limits a host must respect before calling a mutating verb.
pub fn limits() -> Value {
    json!({
        "stdin_bytes": STDIN_BYTES,
        "body_bytes": BODY_BYTES,
        "subject_bytes": SUBJECT_BYTES,
        "inbox_max": INBOX_MAX,
        "thread_max": THREAD_MAX,
        "attachments_max": ATTACHMENTS_MAX,
        "attachment_bytes": ATTACHMENT_BYTES,
        "message_bytes": MESSAGE_BYTES,
        "wait_max_seconds": WAIT_MAX_SECONDS,
        "memory_record_bytes": crate::task_memory::MAX_BYTES,
        "memory_page_size": crate::task_memory::PAGE_SIZE,
    })
}

/// The additive `context` block (protocol, commands, limits, features).
pub fn capability_block(context: &Context, grant: &Grant) -> Value {
    json!({
        "protocol": {"major": PROTOCOL_VERSION, "minor": PROTOCOL_MINOR},
        "commands": commands(context, grant),
        "limits": limits(),
        "features": features(context, grant),
    })
}

/// `send` accepts a top-level question or standalone status.
pub const SEND_FIELDS: &[&str] = &[
    "operation_id",
    "to",
    "kind",
    "subject",
    "body",
    "requires_response",
    "allow_queue",
    "attachments",
];

/// `reply` accepts an optional lease and its fencing number (F-033).
pub const REPLY_FIELDS: &[&str] = &[
    "operation_id",
    "parent_id",
    "lease_id",
    "fencing",
    "kind",
    "subject",
    "body",
    "requires_response",
    "allow_queue",
    "attachments",
];

/// `resolve` accepts an optional note and explicit verified evidence.
pub const RESOLVE_FIELDS: &[&str] = &[
    "operation_id",
    "parent_id",
    "body",
    "requires_response",
    "allow_queue",
    "evidence",
];

/// `claim` carries an optional persisted operation ID and generation.
pub const CLAIM_FIELDS: &[&str] = &["operation_id", "generation"];

/// `renew` and `release` carry an optional persisted operation ID.
pub const LEASE_FIELDS: &[&str] = &["operation_id"];

pub const EFFECT_RECORD_FIELDS: &[&str] = &[
    "operation_id",
    "lease_id",
    "effect_id",
    "effect_ref",
    "phase",
];

pub const EFFECT_RESOLVE_FIELDS: &[&str] = &["operation_id", "effect_id", "resolution"];

pub const TRANSITION_PREVIEW_FIELDS: &[&str] = &[
    "action",
    "target_agent_id",
    "successor_agent_id",
    "work_ids",
    "duty_ids",
    "include_coordinator",
    "handover_ref",
    "reconcile_required",
    "proposal_id",
];

pub const TRANSITION_APPLY_FIELDS: &[&str] = &[
    "preview_id",
    "action",
    "proposal_id",
    "successor_agent_id",
    "work_ids",
    "duty_ids",
];

pub const INBOX_FIELDS: &[&str] = &["open", "limit", "cursor"];
pub const WAIT_FIELDS: &[&str] = &["timeout_seconds", "after_seq", "heartbeat_seconds"];
pub const DEFAULT_FLEET_HEARTBEAT_SECONDS: u64 = 30;
pub const MAX_FLEET_HEARTBEAT_SECONDS: u64 = 120;

/// The documented stdin fields for one CLI verb, or `None` when the verb takes
/// no body.
pub fn stdin_fields(command: &str) -> Option<&'static [&'static str]> {
    match command {
        "send" => Some(SEND_FIELDS),
        "reply" => Some(REPLY_FIELDS),
        "resolve" => Some(RESOLVE_FIELDS),
        "claim" => Some(CLAIM_FIELDS),
        "renew" | "release" => Some(LEASE_FIELDS),
        "effect_record" => Some(EFFECT_RECORD_FIELDS),
        "effect_resolve" => Some(EFFECT_RESOLVE_FIELDS),
        "transition-preview" => Some(TRANSITION_PREVIEW_FIELDS),
        "transition" => Some(TRANSITION_APPLY_FIELDS),
        _ => None,
    }
}

/// The CLI refuses an unknown field before dispatch so the description can name
/// it. The name is echoed only when it is a safe identifier; arbitrary text is
/// never copied into an error (S9-R8).
pub fn unknown_field(field: &str) -> crate::domain::ErrorBody {
    let safe = !field.is_empty()
        && field.len() <= 64
        && field
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-');
    let description = if safe {
        format!("The payload field `{field}` is not accepted by this command.")
    } else {
        "The payload contains an unsupported field.".to_owned()
    };
    crate::domain::ErrorBody::new("invalid_request", false, description)
}

/// Refuse the first field outside the documented allowlist for `command`.
pub fn is_topic_send(fields: &serde_json::Map<String, serde_json::Value>) -> bool {
    fields.contains_key("topic")
        || fields
            .get("to")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|name| name.starts_with('#'))
}

pub fn topic_send(
    mut fields: serde_json::Map<String, serde_json::Value>,
) -> Result<serde_json::Value, crate::domain::ErrorBody> {
    use crate::domain::ErrorBody;
    if fields.contains_key("attachments") {
        return Err(ErrorBody::invalid_payload());
    }
    if let Some(to) = fields.remove("to") {
        if fields.contains_key("topic") || !to.as_str().is_some_and(|name| name.starts_with('#')) {
            return Err(ErrorBody::invalid_payload());
        }
        fields.insert("topic".into(), to);
    }
    Ok(serde_json::json!({"kind":"topic_send","post":fields}))
}

pub fn reject_payload_fields(
    command: &str,
    object: &Map<String, Value>,
) -> Result<(), crate::domain::ErrorBody> {
    let Some(allowed) = stdin_fields(command) else {
        return Ok(());
    };
    match object.keys().find(|key| !allowed.contains(&key.as_str())) {
        Some(field) => Err(unknown_field(field)),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{Identity, Sessions};
    use uuid::Uuid;

    fn context(remote: bool) -> Context {
        Context {
            channel_id: Uuid::new_v4().to_string(),
            channel: "cleanroom".into(),
            generation: 1,
            agent_id: Uuid::new_v4().to_string(),
            agent: "infra".into(),
            binding: Uuid::new_v4().to_string(),
            desired: "running".into(),
            root: "/synthetic".into(),
            profile: remote.then(|| "engineering".to_owned()),
            profile_id: remote.then(|| Uuid::new_v4().to_string()),
            remote_channel_id: remote.then(|| Uuid::new_v4().to_string()),
            organisation_id: remote.then(|| Uuid::new_v4().to_string()),
            connection: remote.then(|| "online".to_owned()),
        }
    }

    fn grant(context: &Context) -> Grant {
        let mut sessions = Sessions::default();
        let (grant, _) = sessions
            .create(
                context,
                &Identity {
                    account_id: "local".into(),
                    username: "local".into(),
                    hostname: "unknown".into(),
                    device_id: Uuid::new_v4().to_string(),
                },
                60,
            )
            .expect("session");
        grant
    }

    #[test]
    fn a_local_channel_advertises_only_the_local_verbs() {
        let context = context(false);
        let grant = grant(&context);
        assert_eq!(
            commands(&context, &grant),
            vec![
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
            ]
        );
        let features = features(&context, &grant);
        assert_eq!(features["attachments"].as_bool(), Some(true));
        assert_eq!(features["claims"].as_bool(), Some(false));
        assert_eq!(features["coordination"].as_bool(), Some(false));
        assert_eq!(features["handovers"].as_bool(), Some(false));
        assert_eq!(features["legacy"], json!({"enabled": false}));
    }

    #[test]
    fn a_remote_profile_channel_advertises_the_remote_verbs() {
        let context = context(true);
        let grant = grant(&context);
        let names = commands(&context, &grant);
        for expected in [
            "claim",
            "renew",
            "release",
            "effect",
            "coordination",
            "transition",
            "transition-preview",
            "review",
        ] {
            assert!(
                names.contains(&expected),
                "{expected} missing from {names:?}"
            );
        }
        let features = features(&context, &grant);
        assert_eq!(features["claims"].as_bool(), Some(true));
        assert_eq!(features["coordination"].as_bool(), Some(true));
        assert_eq!(features["handovers"].as_bool(), Some(true));
    }

    #[test]
    fn a_narrowed_grant_drops_the_verbs_it_cannot_use() {
        let context = context(true);
        let mut grant = grant(&context);
        grant.actions.retain(|action| action != "claim");
        let names = commands(&context, &grant);
        assert!(!names.contains(&"claim"));
        assert!(names.contains(&"renew"));
        assert_eq!(features(&context, &grant)["claims"].as_bool(), Some(false));
    }

    #[test]
    fn the_capability_block_carries_the_documented_limits() {
        let context = context(false);
        let grant = grant(&context);
        let block = capability_block(&context, &grant);
        assert_eq!(block["protocol"]["major"].as_u64(), Some(PROTOCOL_VERSION));
        assert_eq!(block["protocol"]["minor"].as_u64(), Some(PROTOCOL_MINOR));
        assert_eq!(block["limits"]["stdin_bytes"].as_u64(), Some(131_072));
        assert_eq!(block["limits"]["body_bytes"].as_u64(), Some(65_536));
        assert_eq!(block["limits"]["subject_bytes"].as_u64(), Some(512));
        assert_eq!(block["limits"]["inbox_max"].as_u64(), Some(100));
        assert_eq!(block["limits"]["thread_max"].as_u64(), Some(200));
        assert_eq!(block["limits"]["attachments_max"].as_u64(), Some(16));
        assert_eq!(
            block["limits"]["attachment_bytes"].as_u64(),
            Some(268_435_456)
        );
        assert_eq!(block["limits"]["message_bytes"].as_u64(), Some(536_870_912));
        assert_eq!(block["limits"]["wait_max_seconds"].as_u64(), Some(300));
    }

    #[test]
    fn stdin_allowlists_refuse_unknown_fields_without_echoing_content() {
        let mut object = Map::new();
        object.insert("fence".into(), json!("1"));
        let error = reject_payload_fields("reply", &object).expect_err("fence is not accepted");
        assert_eq!(error.code, "invalid_request");
        assert!(error.description.contains("fence"));

        let mut object = Map::new();
        object.insert("body".into(), json!("ok"));
        assert!(reject_payload_fields("send", &object).is_ok());

        let mut object = Map::new();
        let hostile = format!("secret-{}", "x".repeat(200));
        object.insert(hostile.clone(), json!("y"));
        let error = reject_payload_fields("send", &object).expect_err("unknown field");
        assert!(!error.description.contains(&hostile));
        assert_eq!(
            error.description,
            "The payload contains an unsupported field."
        );
    }
}
