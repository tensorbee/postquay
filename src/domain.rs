//! Versioned command envelope shared by the CLI and the local service.
//!
//! The documented shape is one object with `version`, `ok`, `request_id`,
//! `context` and either `data` or a structured `error`. Request IDs are UUIDs
//! generated once per invocation. The foreground service implements local
//! context, send, reply, inbox, thread and receipt; other agent operations
//! fail closed through this module.

use serde_json::{Value, json};
use uuid::Uuid;

pub const PROTOCOL_VERSION: u64 = 1;

/// The additive protocol minor (F-049). The envelope `version` field stays 1;
/// `context.protocol` publishes the major and minor so a host can discover the
/// capability block without a second read.
pub const PROTOCOL_MINOR: u64 = 1;

/// Diagnostic codes for the read-only `serve --config PATH --check-config`
/// command (F-031). Configuration and database codes match the codes the
/// startup path reports for the same conditions. `data_dir_missing` and
/// `database_unreadable` are diagnostic-only: a normal start creates the data
/// directory and database, while the check must never create anything.
pub mod diagnostics {
    pub const DATA_DIR_MISSING: &str = "data_dir_missing";
    pub const DATABASE_UNREADABLE: &str = "database_unreadable";
}

/// Agent operations named by the portable command surface. Routing recognises
/// them so an unavailable service is distinct from an unsupported operation.
pub const AGENT_OPERATIONS: &[&str] = &[
    "context",
    "inbox",
    "thread",
    "attachment",
    "claim",
    "renew",
    "release",
    "effect",
    "coordination",
    "transition",
    "transition-preview",
    "send",
    "reply",
    "resolve",
    "receipt",
    "wait",
    "ack",
    "job",
    "topic",
    "lock",
    "sequence",
    "memory",
    "review",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorBody {
    pub code: &'static str,
    pub retryable: bool,
    pub description: String,
    /// The operation whose commit could not be confirmed. An uncertain
    /// transition, leave or coordinator mutation carries it so the caller can
    /// settle the result with `agent receipt OPERATION_ID` (S4-R1).
    pub operation_id: Option<String>,
    /// Content-free counts attached to a refusal, such as `pending_work`'s
    /// `{queued, uncertain, held}` (F-039). Never a body, subject or path.
    pub details: Option<Value>,
}

/// What the server refuses with: the code, whether the same request may work a
/// moment later, and what to tell the person.
pub(crate) const REVIEW_PASS_FULL_DESCRIPTION: &str = "This pass already has sixteen findings. Review the carried findings before asking the requester to open another pass.";

const SERVER_ERRORS: &[(&str, bool, &str)] = &[
    (
        "content_policy_invalid",
        false,
        "The content policy contains an invalid rule or exceeds its limits.",
    ),
    (
        "content_policy_rejected",
        false,
        "This content was refused by the pre-send policy.",
    ),
    ("review_pass_full", false, REVIEW_PASS_FULL_DESCRIPTION),
    ("invite_expired", false, "The invitation expired."),
    (
        "invite_consumed",
        false,
        "This invitation was already used. Ask for a new one.",
    ),
    (
        "channel_not_open",
        false,
        "The channel does not accept this join.",
    ),
    (
        "agent_name_taken",
        false,
        "That agent name is already used in the channel.",
    ),
    (
        "invite_exists",
        false,
        "Another pending invitation already reserves that name.",
    ),
    (
        "channel_exists",
        false,
        "A channel with that name already exists.",
    ),
    (
        "invalid_name",
        false,
        "The channel or agent name is invalid.",
    ),
    (
        "invite_wrong_account",
        false,
        "The invitation is bound to a different account.",
    ),
    (
        "org_membership_required",
        false,
        "The account has no active organisation membership.",
    ),
    ("invite_not_found", false, "The invitation was not found."),
    ("not_found", false, "The requested resource was not found."),
    (
        "project_exists",
        false,
        "A fleet project already uses that name.",
    ),
    (
        "role_held",
        false,
        "The role lease belongs to another device.",
    ),
    (
        "lease_revoked",
        false,
        "The role lease is no longer valid on this device.",
    ),
    (
        "coordinator_required",
        false,
        "Fleet agents send through the project coordinator. Use postquay agent broker or the postquay_broker MCP tool.",
    ),
    (
        "coordinator_superseded",
        false,
        "The coordinator revision or lease has changed.",
    ),
    (
        "sequence_exhausted",
        false,
        "The requested range exceeds the sequence pool limit.",
    ),
    (
        "lock_held",
        false,
        "An existing project lock still excludes this key.",
    ),
    (
        "invalid_token",
        false,
        "This computer is no longer signed in. Ask for a new link, then run postquay connect LINK.",
    ),
    (
        "token_expired",
        false,
        "This computer is no longer signed in. Ask for a new link, then run postquay connect LINK.",
    ),
    (
        "device_revoked",
        false,
        "This computer is no longer signed in. Ask for a new link, then run postquay connect LINK.",
    ),
    (
        "grant_revoked",
        false,
        "This computer is no longer signed in. Ask for a new link, then run postquay connect LINK.",
    ),
    (
        "account_disabled",
        false,
        "The account is not permitted to perform this operation.",
    ),
    (
        "forbidden",
        false,
        "The account is not permitted to perform this operation.",
    ),
    (
        "operation_conflict",
        false,
        "The operation ID was reused with a different request.",
    ),
    (
        "session_closed",
        false,
        "The agent session is closed; register a new session.",
    ),
    (
        "agent_name_conflict",
        false,
        "That agent name is already active in this channel.",
    ),
    (
        "name_retired",
        false,
        "That agent name was retired and stays reserved in this channel.",
    ),
    (
        "no_eligible_device",
        false,
        "The target account has no unrevoked device with an active grant in this organisation.",
    ),
    (
        "membership_revoked",
        false,
        "The channel membership is not active; reassignment requires an active membership.",
    ),
    (
        "upload_expired",
        true,
        "The upload reservation expired; reserve and send the file again.",
    ),
    (
        "upload_offset_mismatch",
        false,
        "The upload offset does not match the durable server offset.",
    ),
    (
        "upload_size_mismatch",
        false,
        "The uploaded bytes do not match the reserved size or digest.",
    ),
    (
        "upload_digest_mismatch",
        false,
        "The uploaded bytes do not match the reserved size or digest.",
    ),
    (
        "upload_not_complete",
        false,
        "The upload must complete before it can be published.",
    ),
    (
        "upload_not_cancellable",
        false,
        "A committed upload cannot be cancelled.",
    ),
    (
        "invalid_attachment_name",
        false,
        "An attachment path or portable name is invalid.",
    ),
    (
        "attachment_quota_exceeded",
        false,
        "The attachment quota would be exceeded.",
    ),
    (
        "evidence_unverified",
        false,
        "Every referenced attachment must be verified in this client's journal before a resolution can cite it.",
    ),
    (
        "invalid_evidence",
        false,
        "Every evidence reference must name a committed attachment in this channel and thread.",
    ),
    (
        "attachment_not_verified",
        false,
        "The attachment is corrupt or not hydrated; retry `agent attachment MESSAGE_ID FILE_ID`.",
    ),
    (
        "attachment_not_found",
        false,
        "The message or attachment is unknown in this channel.",
    ),
    (
        "download_failed",
        true,
        "The attachment download failed; retry `agent attachment MESSAGE_ID FILE_ID`.",
    ),
    (
        "claim_held",
        false,
        "Another agent holds an active claim on this message or its thread.",
    ),
    (
        "lease_superseded",
        false,
        "The lease is no longer the current claim; a newer fencing number superseded it.",
    ),
    (
        "lease_expired",
        false,
        "The lease expired; acquire a fresh claim before acting.",
    ),
    (
        "effect_uncertain",
        false,
        "An unresolved external effect holds this work for review.",
    ),
    (
        "invalid_effect_state",
        false,
        "The effect phase or resolution transition is not allowed.",
    ),
    (
        "grant_required",
        false,
        "The channel requires an admin grant before a coordinator can be requested.",
    ),
    (
        "coordinator_held",
        false,
        "Another agent already holds the channel coordinator role.",
    ),
    (
        "stale_revision",
        false,
        "The coordinator revision is stale; refresh the channel and retry.",
    ),
    (
        "coordinator_lease_conflict",
        false,
        "The role lease belongs to another session or device of this agent.",
    ),
    (
        "not_coordinator",
        false,
        "The caller is not the channel coordinator.",
    ),
    (
        "approval_required",
        false,
        "Approve this in the web app, then run the same command again.",
    ),
    (
        "too_many_attempts",
        true,
        "Too many attempts. Wait a minute and try again.",
    ),
    (
        "stale_preview",
        false,
        "The transfer preview is unknown, expired, consumed or bound to stale revisions.",
    ),
    (
        "proposal_closed",
        false,
        "The transfer proposal is expired or already resolved.",
    ),
    (
        "handover_required",
        false,
        "A work or duty transfer needs a committed status handover reference.",
    ),
    (
        "consent_required",
        false,
        "The selected successor has not consented to a fully approved transfer of these responsibilities.",
    ),
    (
        "confirmation_required",
        false,
        "This needs the exact confirmation phrase. The help of the command shows it, or its preview returns it.",
    ),
    (
        "operator_forbidden",
        false,
        "This operator-only route is not available inside an approved agent session.",
    ),
    (
        "duty_exists",
        false,
        "An active duty with the same folded name already exists in this channel.",
    ),
    (
        "successor_revoked",
        false,
        "The selected successor is not an active member of this channel.",
    ),
    (
        "successor_cannot_answer",
        false,
        "The successor cannot answer this work: it asked the question and nobody has answered yet, or it joined after the question was asked. Send the successor a new question instead.",
    ),
    (
        "coordinator_vacant",
        false,
        "The coordinator role is vacant; request it or use an admin grant.",
    ),
    (
        "last_admin",
        false,
        "The change would leave the channel without an active administrator; name a successor.",
    ),
    (
        "lifecycle_conflict",
        false,
        "The channel lifecycle phase does not allow this action.",
    ),
    (
        "server_regression",
        false,
        "The server no longer has the history needed to settle this operation.",
    ),
    (
        "purge_blocked",
        false,
        "The purge is blocked by policy, retention or a missing second approval.",
    ),
    (
        "retention_blocked",
        false,
        "The trim preview is blocked by a legal hold or retention policy.",
    ),
    (
        "trim_in_progress",
        false,
        "A trim job is already running on this channel.",
    ),
    (
        "thread_retired",
        false,
        "The thread was retired by a trim; start a new topic instead.",
    ),
    (
        "content_unavailable",
        false,
        "The requested content was retired and is no longer available.",
    ),
    (
        "job_not_cancellable",
        false,
        "The job cannot be cancelled in its current phase.",
    ),
    (
        "preview_too_large",
        false,
        "The local preview exceeds its bounded size; narrow the cutoff and retry.",
    ),
    (
        "response_too_large",
        false,
        "The result exceeds the local response limit.",
    ),
    (
        "service_busy",
        true,
        "It took too long. Nothing was changed. Try again.",
    ),
    (
        "insufficient_storage",
        true,
        "The server does not have enough free space for this upload.",
    ),
    (
        "request_too_large",
        false,
        "The request body exceeds the route limit.",
    ),
    (
        "invalid_payload",
        false,
        "The remote service rejected the request payload.",
    ),
    (
        "invalid_request",
        false,
        "The remote service rejected the request payload.",
    ),
    (
        "unavailable",
        true,
        "The remote service is temporarily unavailable; retry.",
    ),
    (
        "internal_error",
        true,
        "The remote service is temporarily unavailable; retry.",
    ),
    (
        "stale_generation",
        false,
        "The channel changed on the server since this was written. Launch a new session, look at the channel, then send it again.",
    ),
    (
        "invalid_recipient",
        false,
        "The recipient is not an active agent of this channel.",
    ),
    (
        "invalid_parent",
        false,
        "The message this replies to cannot be answered: it must be a question in this channel.",
    ),
    (
        "invalid_kind",
        false,
        "The message kind is not one of the six documented kinds.",
    ),
    (
        "not_requester",
        false,
        "The caller may not acknowledge, answer, clarify or resolve this thread.",
    ),
    (
        "thread_resolved",
        false,
        "The thread is resolved and accepts no further replies.",
    ),
    (
        "thread_not_answered",
        false,
        "The thread has no substantive answer yet, so it cannot be resolved.",
    ),
    (
        "message_too_large",
        false,
        "The message body or subject exceeds the server's limit.",
    ),
    (
        "uncertain_outcome",
        false,
        "The operation may have been committed. Check its receipt before you repeat it.",
    ),
    (
        "reauth_required",
        false,
        "This computer must connect again before remote work continues: ask for a new link, then run postquay connect LINK.",
    ),
    (
        "refresh_reuse",
        false,
        "This computer is no longer signed in. Ask for a new link, then run postquay connect LINK.",
    ),
    ("account_not_found", false, "The account was not found."),
    (
        "member_exists",
        false,
        "That person is already in the organisation.",
    ),
    (
        "member_removed",
        false,
        "That person was removed from the organisation.",
    ),
    (
        "member_ambiguous",
        false,
        "Several people have that name. Use the account ID.",
    ),
    (
        "not_org_member",
        false,
        "That person is not an active member of the organisation.",
    ),
    (
        "org_limit",
        false,
        "The organisation has as many members or channels as the server allows.",
    ),
    (
        "channel_full",
        false,
        "The channel has as many agents as the server allows.",
    ),
    (
        "cursor_expired",
        true,
        "The server no longer keeps the events from that point. Try again.",
    ),
];

impl ErrorBody {
    pub fn to_json(&self) -> Value {
        let mut body = json!({
            "code": self.code,
            "retryable": self.retryable,
            "description": self.description,
        });
        if let Some(operation_id) = &self.operation_id {
            body["operation_id"] = json!(operation_id);
        }
        if let Some(details) = &self.details {
            body["details"] = details.clone();
        }
        body
    }

    pub fn new(code: &'static str, retryable: bool, description: impl Into<String>) -> Self {
        Self {
            code,
            retryable,
            description: description.into(),
            operation_id: None,
            details: None,
        }
    }

    /// Attach content-free details to a refusal (F-039).
    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    /// Attach the persisted operation ID to an uncertain outcome.
    pub fn with_operation_id(mut self, operation_id: impl Into<String>) -> Self {
        self.operation_id = Some(operation_id.into());
        self
    }

    pub fn missing_command() -> Self {
        Self::new(
            "missing_command",
            false,
            "No command was given. Run postquay --help for supported commands.",
        )
    }

    pub fn missing_config() -> Self {
        Self::new(
            "missing_config",
            false,
            "serve requires --config PATH pointing at a server configuration file.",
        )
    }

    pub fn unsupported() -> Self {
        Self::new(
            "unsupported_command",
            false,
            "Unsupported command. Run postquay --help for supported commands.",
        )
    }

    /// A known agent verb with an argument shape the shipped surface does not
    /// accept (F-049). It is a usage refusal, never a retryable service error.
    pub fn unsupported_argument() -> Self {
        Self::new(
            "unsupported_command",
            false,
            "The agent command or argument shape is not supported. Run `postquay agent context --json` for the shipped surface.",
        )
    }

    /// A raw IPC request with a protocol version the daemon does not speak.
    pub fn unsupported_protocol() -> Self {
        Self::new(
            "unsupported_protocol",
            false,
            "Only protocol version 1 is supported.",
        )
    }

    pub fn json_required() -> Self {
        Self::new("json_required", false, "This command requires --json.")
    }

    pub fn stdin_required() -> Self {
        Self::new(
            "stdin_required",
            false,
            "This command reads JSON from its standard input. Add --stdin.",
        )
    }

    pub fn invalid_payload() -> Self {
        Self::new(
            "invalid_payload",
            false,
            "The message payload is invalid or contains unsupported fields.",
        )
    }

    /// A request that combines mutually exclusive switches or otherwise cannot
    /// be interpreted (F-039 detach gate).
    pub fn invalid_request() -> Self {
        Self::new("invalid_request", false, "The request is invalid.")
    }

    /// A missing path or an unmounted legacy share is retryable (F-053).
    pub fn legacy_share_unavailable() -> Self {
        Self::new(
            "legacy_share_unavailable",
            true,
            "The legacy share is missing or not mounted; retry once it is available.",
        )
    }

    /// A missing, unreadable or malformed channel.json, an unknown protocol
    /// version or an unexpected role set (F-053).
    pub fn legacy_channel_invalid() -> Self {
        Self::new(
            "legacy_channel_invalid",
            false,
            "The legacy channel descriptor is missing, unreadable or unsupported.",
        )
    }

    /// The requested channel ID differs from the share's channel.json (F-053).
    pub fn legacy_channel_mismatch() -> Self {
        Self::new(
            "legacy_channel_mismatch",
            false,
            "The requested channel ID does not match the legacy share.",
        )
    }

    /// A local channel is already bound to a legacy share role (F-054).
    pub fn legacy_conflict(reason: &str) -> Self {
        let description = match reason {
            "import_running" => "An import or a cutover step of this channel is still running.",
            _ => "The legacy attachment cannot perform this operation in its current state.",
        };
        Self::new("legacy_conflict", false, description).with_details(json!({"reason": reason}))
    }

    /// Another writer holds the role's advisory lock (F-054).
    pub fn legacy_writer_conflict() -> Self {
        Self::new(
            "legacy_writer_conflict",
            false,
            "Another writer holds this legacy role's lock; stop the other poller first.",
        )
    }

    /// A channel cannot become a legacy attachment because it already has a
    /// remote transport or pending work (F-054).
    pub fn legacy_not_isolated(reason: &str, counts: Option<Value>) -> Self {
        Self::new(
            "legacy_not_isolated",
            false,
            "Only a stopped local channel without another transport or pending work can be attached.",
        )
        .with_details(match counts {
            Some(counts) => json!({"reason": reason, "counts": counts}),
            None => json!({"reason": reason}),
        })
    }

    /// The role map must name exactly OWNER and INFRA with two distinct agents
    /// (F-054).
    pub fn legacy_role_map_conflict() -> Self {
        Self::new(
            "legacy_role_map_conflict",
            false,
            "The role map must name two distinct agents for OWNER and INFRA.",
        )
    }

    /// A legacy message or manifest failed verification (F-055). The import
    /// refuses the whole run before any write; a damaged share is never
    /// imported partially.
    pub fn legacy_manifest_mismatch() -> Self {
        Self::new(
            "legacy_manifest_mismatch",
            false,
            "A legacy message, manifest or file digest does not match; nothing was imported.",
        )
    }

    /// A legacy channel does not support this operation (F-054).
    pub fn unsupported_legacy(capability: &str, capabilities: &[&str]) -> Self {
        Self::new(
            "unsupported_legacy",
            false,
            "This operation is not available on a legacy share channel.",
        )
        .with_details(json!({
            "capability": capability,
            "capabilities": capabilities,
        }))
    }

    /// A cutover parity comparison found a mismatch (F-056). The details carry
    /// the mismatched field names and content-free counts only.
    pub fn legacy_parity_failed(fields: Vec<&str>, counts: Value) -> Self {
        Self::new(
            "legacy_parity_failed",
            false,
            "The legacy share and the imported channel differ; the cutover is not ready to activate.",
        )
        .with_details(json!({"fields": fields, "counts": counts}))
    }

    /// A rollback bundle could not be written (F-056). The state and the
    /// attachment are unchanged and the operator retries into a fresh target.
    pub fn legacy_export_failed(reason: &str) -> Self {
        Self::new(
            "legacy_export_failed",
            false,
            "The rollback bundle could not be written; nothing was changed.",
        )
        .with_details(json!({"reason": reason}))
    }

    /// A rollback bundle could not be written after the target was validated
    /// and the channel was stopped (F-056). `next` says what works now.
    pub fn legacy_export_failed_after_stop(reason: &str, next: &str) -> Self {
        Self::new(
            "legacy_export_failed",
            false,
            format!(
                "The rollback bundle could not be written after the channel was stopped. {next}"
            ),
        )
        .with_details(json!({"reason": reason, "channel_stopped": true}))
    }

    pub fn input_too_large() -> Self {
        Self::new(
            "input_too_large",
            false,
            "The stdin payload exceeds the local input limit.",
        )
    }

    pub fn reserved_field() -> Self {
        Self::new(
            "reserved_field",
            false,
            "The stdin payload contains a reserved protocol field.",
        )
    }

    pub fn session_required() -> Self {
        Self::new(
            "session_required",
            false,
            "An operator-approved local session is required. Launch the tool with postquay session launch.",
        )
    }

    pub fn session_invalid() -> Self {
        Self::new(
            "session_invalid",
            false,
            "The local session is invalid. Launch a new approved session.",
        )
    }

    pub fn session_expired() -> Self {
        Self::new(
            "session_expired",
            false,
            "The local session expired. Launch a new approved session.",
        )
    }

    pub fn session_revoked() -> Self {
        Self::new(
            "session_revoked",
            false,
            "The local session was revoked. Launch a new approved session.",
        )
    }

    pub fn unknown_session() -> Self {
        Self::new(
            "unknown_session",
            false,
            "The local session does not exist or has expired.",
        )
    }

    pub fn unknown_binding() -> Self {
        Self::new("unknown_binding", false, "The binding does not exist.")
    }

    pub fn membership_revoked() -> Self {
        Self::new(
            "membership_revoked",
            false,
            "The agent membership is no longer active.",
        )
    }

    pub fn action_not_allowed() -> Self {
        Self::new(
            "action_not_allowed",
            false,
            "The session does not allow this action.",
        )
    }

    pub fn operator_forbidden() -> Self {
        Self::new(
            "operator_forbidden",
            false,
            "Operator commands are not available inside an approved session.",
        )
    }

    pub fn invalid_binding() -> Self {
        Self::new("invalid_binding", false, "The binding must be a UUID.")
    }

    pub fn invalid_ttl() -> Self {
        Self::new(
            "invalid_ttl",
            false,
            "The session lifetime must be between 1 and 86400 seconds.",
        )
    }

    pub fn invalid_session_launch() -> Self {
        Self::new(
            "invalid_session_launch",
            false,
            "session launch requires --binding BINDING_UUID -- PROGRAM ARGS.",
        )
    }

    pub fn session_launch_failed() -> Self {
        Self::new(
            "session_launch_failed",
            false,
            "The approved session could not be launched.",
        )
    }

    pub fn session_limit() -> Self {
        Self::new(
            "session_limit",
            true,
            "Too many local sessions are active. Retry after existing sessions expire.",
        )
    }

    pub fn unsupported_platform() -> Self {
        Self::new(
            "unsupported_platform",
            false,
            "This platform is not supported yet.",
        )
    }

    pub fn unknown_profile() -> Self {
        Self::new("unknown_profile", false, "The profile does not exist.")
    }

    pub fn ambiguous_channel() -> Self {
        Self::new(
            "ambiguous_channel",
            false,
            "More than one channel has this name. Pass --profile NAME. For the one that is only on this computer, channel start and channel stop take --local.",
        )
    }

    pub fn ambiguous_profile() -> Self {
        Self::new(
            "ambiguous_profile",
            false,
            "More than one signed-in profile exists. Pass --profile.",
        )
    }

    pub fn ambiguous_remote_channel() -> Self {
        Self::new(
            "ambiguous_remote_channel",
            false,
            "Several remote channels match this local provisioning row; an operator must resolve it.",
        )
    }

    pub fn unknown_agent() -> Self {
        Self::new(
            "unknown_agent",
            false,
            "That agent is not a member of the remote channel.",
        )
    }

    pub fn reauth_required() -> Self {
        Self::new(
            "reauth_required",
            false,
            "This computer must connect again before remote work continues: ask for a new link, then run postquay connect LINK.",
        )
    }

    pub fn remote_unavailable() -> Self {
        Self::new(
            "remote_unavailable",
            true,
            "The remote service is unreachable; retry when it is available.",
        )
    }

    /// The local service took a command and gave no answer: the client stopped
    /// waiting, or the service ended. A write may still finish, so the
    /// description names the command that shows the settled state; a read is
    /// simply retried.
    pub fn remote_pending(command: &str, operation_id: Option<&str>) -> Self {
        let mut read = false;
        let description = match command {
            "profile_logout" => {
                "The local service did not answer. The logout may still complete in the background; check with `postquay profile list --all` before retrying."
            }
            "channel_create_remote" | "channel_join" => {
                "The local service did not answer. The remote operation may still complete in the background; check with `postquay channel list --all` before retrying."
            }
            "agent_coordination"
            | "agent_transition_preview"
            | "channel_join_preview"
            | "channel_leave_preview"
            | "channel_lifecycle_preview"
            | "channel_list"
            | "channel_status"
            | "context"
            | "coordination"
            | "coordination_override_preview"
            | "folder_binding"
            | "history_policy_status"
            | "history_preview"
            | "history_retrieve"
            | "inbox"
            | "job_status"
            | "legacy_cutover_parity"
            | "legacy_cutover_status"
            | "legacy_status"
            | "profile_list"
            | "queue_list"
            | "receipt"
            | "memory_capture_status"
            | "memory_list"
            | "memory_resume"
            | "memory_shared"
            | "review_list"
            | "review_operator_list"
            | "review_operator_show"
            | "review_show"
            | "roster"
            | "roster_remote"
            | "personal_preferences_list"
            | "task_operator_list"
            | "task_operator_open"
            | "task_operator_remove_preview"
            | "task_operator_share_destinations"
            | "task_operator_share_preview"
            | "task_operator_shared_status"
            | "snapshot"
            | "state"
            | "status"
            | "sync_status"
            | "thread"
            | "transition_preview"
            | "wait"
            | "wake_status"
            | "web_link" => {
                read = true;
                "The local service did not answer in time. Nothing was changed; retry in a moment."
            }
            // Asking again starts no second download.
            "attachment" => {
                read = true;
                "The download is not finished and goes on. Run the same command again to see how far it is."
            }
            "send" | "reply" | "resolve" | "claim" | "renew" | "release" | "effect_record"
            | "effect_resolve" => {
                "The local service did not answer in time. The change may still happen. Before you repeat it, ask with `postquay agent receipt OPERATION_ID`."
            }
            "review_request"
            | "review_mutate"
            | "memory_create"
            | "memory_append"
            | "memory_edit_brief"
            | "memory_shared_append"
            | "memory_stage"
            | "task_operator_share_confirm" => {
                "The local service did not answer. Resend the same request with its original operation ID to check whether it was saved."
            }
            // Also for a command that is new and not in the list of reads.
            _ => {
                "The local service did not answer in time. The change may still happen; check before you repeat it."
            }
        };
        let error = Self::new("remote_unavailable", true, description);
        if read {
            return error;
        }
        let error = error.with_details(json!({"may_have_happened": true}));
        match operation_id {
            Some(operation_id) => error.with_operation_id(operation_id),
            None => error,
        }
    }

    pub fn profile_offline() -> Self {
        Self::new(
            "profile_offline",
            true,
            "The profile is offline; retry when it reconnects.",
        )
    }

    pub fn invitation_origin_mismatch() -> Self {
        Self::new(
            "invitation_origin_mismatch",
            false,
            "The invitation belongs to a different service origin than the selected profile.",
        )
    }

    pub fn profile_org_mismatch() -> Self {
        Self::new(
            "profile_org_mismatch",
            false,
            "The invitation belongs to a different organisation than the selected profile.",
        )
    }

    pub fn local_record_failed() -> Self {
        Self::new(
            "local_record_failed",
            false,
            "The server has added you, but this computer could not record it. Run `postquay channel list --all` to try again. If a channel you are creating has the same name, finish or rename that first.",
        )
    }

    pub fn invalid_attachment_name() -> Self {
        Self::new(
            "invalid_attachment_name",
            false,
            "An attachment path or portable name is invalid.",
        )
    }

    pub fn channel_create_conflict() -> Self {
        Self::new(
            "channel_create_conflict",
            false,
            "The remote channel already exists without a matching membership for this profile.",
        )
    }

    pub fn unsupported_remote() -> Self {
        Self::new(
            "unsupported",
            false,
            "Remote message operations are not available until F-023.",
        )
    }

    /// Execution leases exist only on remote profile channels. A local channel
    /// fails closed rather than simulating a server lease.
    pub fn unsupported_claims() -> Self {
        Self::new(
            "unsupported",
            false,
            "Execution claims are available only on remote profile channels.",
        )
    }

    /// Coordination exists only on remote profile channels. A local channel
    /// fails closed rather than simulating a server role.
    pub fn unsupported_coordination() -> Self {
        Self::new(
            "unsupported",
            false,
            "Coordination is available only on remote profile channels.",
        )
    }

    /// Transfer previews and proposals exist only on remote profile channels.
    pub fn unsupported_transitions() -> Self {
        Self::new(
            "unsupported",
            false,
            "Transfer previews and proposals are available only on remote profile channels.",
        )
    }

    /// Leaving a channel is a remote membership operation (F-037).
    pub fn unsupported_leave() -> Self {
        Self::new(
            "unsupported",
            false,
            "Leaving a channel is available only on remote profile channels.",
        )
    }

    /// Archive, restore and lifecycle status exist only for a remote profile
    /// channel (F-040); a local channel never has server lifecycle state.
    pub fn unsupported_lifecycle() -> Self {
        Self::new(
            "unsupported",
            false,
            "Archive, restore and lifecycle status are available only on remote profile channels.",
        )
    }

    /// A detach or reattach is available only for a remote profile channel
    /// (F-039).
    pub fn unsupported_detach() -> Self {
        Self::new(
            "unsupported",
            false,
            "Detaching or reattaching a channel is available only on remote profile channels.",
        )
    }

    /// A local retention preview needs a remote profile channel: a local-only
    /// journal is the only copy, so trimming it would be unrecoverable (F-044).
    pub fn unsupported_history() -> Self {
        Self::new(
            "unsupported",
            false,
            "A local retention preview is available only on remote profile channels.",
        )
    }

    /// Pending queued, uncertain or held work needs an explicit settle flag
    /// before a detach (F-039).
    pub fn pending_work(details: Value) -> Self {
        Self::new(
            "pending_work",
            false,
            "Queued, uncertain or held work must be kept or discarded before detaching.",
        )
        .with_details(details)
    }

    /// The channel is already detached (F-039).
    pub fn channel_detached() -> Self {
        Self::new(
            "channel_detached",
            false,
            "The channel is detached; reattach it before starting it.",
        )
    }

    /// The channel is not detached, so reattach has nothing to restore (F-039).
    pub fn channel_not_detached() -> Self {
        Self::new(
            "channel_not_detached",
            false,
            "The channel is not detached.",
        )
    }

    /// A confirmed purge is irreversible on this device (F-042).
    pub fn channel_purged() -> Self {
        Self::new(
            "channel_purged",
            false,
            "The channel was purged; it can never be restarted or reattached on this device.",
        )
    }

    /// The restored server is behind this device's cursor or generation (F-042).
    pub fn server_regression() -> Self {
        Self::new(
            "server_regression",
            false,
            "The server is behind this device after a restore; pending work is quarantined and the channel rebuilds from a snapshot.",
        )
    }

    /// The start of the conversation is not readable for this person, so none of
    /// it can be kept here.
    pub fn content_unavailable() -> Self {
        Self::new(
            "content_unavailable",
            false,
            "This conversation began before you may read the channel, so it cannot be kept here.",
        )
    }

    /// A reply to a thread the server retired is held, never sent (F-047).
    pub fn thread_retired() -> Self {
        Self::new(
            "thread_retired",
            false,
            "The thread was retired by a trim; start a new topic instead.",
        )
    }

    /// A target skill file differs from the bundled copy or is not owned by the
    /// manifest, so it is never overwritten without `--force` (F-050).
    pub fn skill_conflict(paths: Vec<String>) -> Self {
        Self::new(
            "skill_conflict",
            false,
            "A target skill file is unmanaged or was edited; pass --force to overwrite and adopt it.",
        )
        .with_details(json!({"paths": paths}))
    }

    /// No readable manifest entry proves that Postquay owns the target files, so
    /// update and uninstall refuse rather than guess (F-050).
    pub fn skill_unmanaged() -> Self {
        Self::new(
            "skill_unmanaged",
            false,
            "No readable skills manifest entry proves ownership; run `postquay skills install --force` to adopt these files.",
        )
    }

    /// An unknown `--host` value (F-050).
    pub fn unsupported_host() -> Self {
        Self::new(
            "unsupported_host",
            false,
            "Unknown host. Use codex, antigravity, opencode, claude-code, grok, omp, pi or all.",
        )
    }

    /// No host root exists in the project and no `--host` was given (F-050).
    pub fn host_required() -> Self {
        Self::new(
            "host_required",
            false,
            "No host skill root exists in this project; pass --host codex, antigravity, opencode, claude-code, grok, omp, pi or all.",
        )
    }

    /// The project directory is missing, not a directory, contains a parent
    /// traversal or a symlinked target (F-050).
    pub fn invalid_project() -> Self {
        Self::new(
            "invalid_project",
            false,
            "The project directory is missing, not a directory, contains a parent traversal or a symlinked target.",
        )
    }

    /// A skill file or manifest write failed; the previous file is intact (F-050).
    pub fn write_failed() -> Self {
        Self::new(
            "write_failed",
            false,
            "A skills file or manifest could not be written; the previous file is intact.",
        )
    }

    /// The export destination could not be written (F-039).
    pub fn export_failed() -> Self {
        Self::new(
            "export_failed",
            false,
            "The pending-work export could not be written to the requested directory.",
        )
    }

    /// An operator confirmation phrase is required (F-035/F-057).
    pub fn confirmation_required() -> Self {
        Self::new(
            "confirmation_required",
            false,
            "An explicit confirmation phrase is required before this change.",
        )
    }

    /// A release signature, archive size or SHA-256 did not verify (F-057).
    pub fn release_unverified() -> Self {
        Self::new(
            "release_unverified",
            false,
            "The release signature, archive size or SHA-256 did not verify.",
        )
    }

    /// Release metadata or its signing key has expired (F-057).
    pub fn release_expired() -> Self {
        Self::new(
            "release_expired",
            false,
            "The release metadata or its signing key has expired.",
        )
    }

    /// A release or key-rotation sequence is not newer than recorded state (F-057).
    pub fn release_replay() -> Self {
        Self::new(
            "release_replay",
            false,
            "The release sequence or key rotation is not newer than the recorded state.",
        )
    }

    /// A release targets another platform, version, schema or protocol (F-057).
    pub fn release_incompatible() -> Self {
        Self::new(
            "release_incompatible",
            false,
            "The release targets another platform, version or schema.",
        )
    }

    /// A requested release version is not available (F-057/F-062).
    #[allow(dead_code)] // Documented for F-062's update check.
    pub fn version_unavailable() -> Self {
        Self::new(
            "version_unavailable",
            false,
            "The requested release version is not available.",
        )
    }

    /// An older release needs explicit downgrade approval (F-057/F-062).
    #[allow(dead_code)] // Documented for F-062's pinned update.
    pub fn downgrade_refused() -> Self {
        Self::new(
            "downgrade_refused",
            false,
            "An older release requires an explicit downgrade approval.",
        )
    }

    /// An install destination conflicts with an existing managed install (F-057).
    #[allow(dead_code)] // Documented for F-061's installer.
    pub fn install_conflict() -> Self {
        Self::new(
            "install_conflict",
            false,
            "The install destination conflicts with an existing managed install.",
        )
    }

    /// An unmanaged install or a digest mismatch refuses uninstall (F-057).
    pub fn uninstall_conflict() -> Self {
        Self::new(
            "uninstall_conflict",
            false,
            "The managed install is unmanaged or has drifted from its recorded ownership.",
        )
    }

    /// Another updater already holds the update lock (F-062).
    pub fn update_in_progress() -> Self {
        Self::new(
            "update_in_progress",
            true,
            "Another updater holds the update lock; retry after it finishes.",
        )
    }

    /// A package-managed install must be upgraded by its package manager (F-062).
    pub fn package_managed() -> Self {
        Self::new(
            "package_managed",
            false,
            "This install is package-managed; use the package manager's upgrade command.",
        )
    }

    /// The update destination lacks the free space the plan requires (F-062).
    pub fn insufficient_storage() -> Self {
        Self::new(
            "insufficient_storage",
            true,
            "The update destination does not have enough free space.",
        )
    }

    /// No verified previous release or compatible snapshot can be restored (F-062).
    pub fn rollback_unavailable() -> Self {
        Self::new(
            "rollback_unavailable",
            false,
            "No verified previous release or compatible snapshot is available.",
        )
    }

    /// The journal changed since the update; a rollback would lose newer writes (F-062).
    pub fn rollback_would_lose_writes() -> Self {
        Self::new(
            "rollback_would_lose_writes",
            false,
            "The journal contains newer writes; restoring the previous release would lose them.",
        )
    }

    /// The previous release or snapshot could not be restored (F-062).
    pub fn rollback_failed() -> Self {
        Self::new(
            "rollback_failed",
            false,
            "The previous release or its compatible snapshot could not be restored.",
        )
    }

    /// The replacement failed its post-update health check (F-062).
    pub fn update_health_failed() -> Self {
        Self::new(
            "update_health_failed",
            false,
            "The new release failed its version, protocol, schema or doctor health check.",
        )
    }

    /// The local journal schema is newer than this build supports (F-057).
    pub fn schema_newer() -> Self {
        Self::new(
            "schema_newer",
            false,
            "The local journal schema is newer than this build supports.",
        )
    }

    #[allow(dead_code)] // Used by the exit-code unit test and future callers.
    pub fn cursor_expired() -> Self {
        Self::new(
            "cursor_expired",
            true,
            "The catch-up cursor is below the retained floor; the service rebuilds the channel from a snapshot.",
        )
    }

    pub fn uncertain_outcome() -> Self {
        Self::new(
            "uncertain_outcome",
            false,
            "The remote send may have committed; run agent receipt before retrying.",
        )
    }

    /// A consented queued send passed its 24-hour expiry. It is never published
    /// late; the agent has to send it again as a new message.
    pub fn queue_expired() -> Self {
        Self::new(
            "queue_expired",
            false,
            "The message was not sent within 24 hours and will not be sent any more. The agent has to send it again as a new message.",
        )
    }

    /// The profile was signed out, so a queued write is held rather than sent.
    pub fn profile_logged_out() -> Self {
        Self::new(
            "profile_logged_out",
            false,
            "The profile is signed out; connect again before replaying queued work.",
        )
    }

    /// The server observed a revoked device grant; the queued write is held.
    pub fn grant_revoked() -> Self {
        Self::new(
            "grant_revoked",
            false,
            "The device grant was revoked; the queued write is held for review.",
        )
    }

    /// The channel generation moved, so a queued write is held rather than
    /// rebased automatically.
    pub fn stale_generation() -> Self {
        Self::new(
            "stale_generation",
            false,
            "The channel generation changed; the queued write is held for review.",
        )
    }

    /// The channel is archived or otherwise not open for this write (F-040).
    pub fn channel_not_open() -> Self {
        Self::new(
            "channel_not_open",
            false,
            "The channel is archived or not open; restore it before sending.",
        )
    }

    pub fn invitation_required() -> Self {
        Self::new(
            "invitation_required",
            false,
            "channel join reads a masked invitation on a terminal or one bounded line from --stdin.",
        )
    }

    /// The error of the server under its own code.
    pub fn invite_error(code: &str) -> Self {
        // The server had no room to begin.
        if matches!(code, "queue_full" | "shutdown_timeout") {
            return Self::new(
                "service_busy",
                true,
                "The server is busy. Try again in a moment.",
            );
        }
        match SERVER_ERRORS.iter().find(|(known, ..)| *known == code) {
            Some((code, retryable, description)) => Self::new(code, *retryable, *description),
            None => Self::new(
                "remote_error",
                false,
                "The remote service returned an unexpected error.",
            ),
        }
    }

    /// Suggested process status from the documented exit codes.
    pub fn exit_code(&self) -> u8 {
        exit_code_for(self.code)
    }
}

/// The documented exit code for one error code, whichever side reports it.
pub fn exit_code_for(code: &str) -> u8 {
    match code {
        "service_unavailable"
        | "server_unreachable"
        | "content_policy_unavailable"
        | "service_busy"
        | "channel_stopped"
        | "binding_disabled"
        | "service_paused"
        | "session_limit"
        | "unavailable"
        | "internal_error"
        | "too_many_attempts"
        | "remote_unavailable"
        | "profile_offline"
        | "queue_expired"
        | "cursor_expired"
        | "upload_expired"
        | "download_failed"
        | "insufficient_storage"
        | "backup_in_progress"
        | "backup_source_unavailable"
        | "encryptor_unavailable"
        | "legacy_share_unavailable"
        | "being_sent"
        | "service_still_running"
        | "restart_required" => 4,
        "missing_context"
        | "ambiguous_binding"
        | "unknown_binding"
        | "unknown_profile"
        | "ambiguous_channel"
        | "ambiguous_profile"
        | "ambiguous_remote_channel"
        | "unknown_agent"
        | "unknown_channel"
        | "invite_not_found"
        | "attachment_not_found"
        | "channel_purged"
        | "content_unavailable"
        | "task_removed"
        | "task_operation_removed"
        | "account_not_found"
        | "member_ambiguous"
        | "not_found" => 3,
        "session_required"
        | "session_invalid"
        | "session_expired"
        | "session_revoked"
        | "membership_revoked"
        | "action_not_allowed"
        | "operator_forbidden"
        | "reauth_required"
        | "invalid_token"
        | "token_expired"
        | "refresh_reuse"
        | "invitation_origin_mismatch"
        | "invite_wrong_account"
        | "org_membership_required"
        | "account_disabled"
        | "credential_store_unavailable"
        | "device_revoked"
        | "grant_revoked"
        | "session_closed"
        | "profile_logged_out"
        | "forbidden"
        | "not_requester"
        | "grant_required"
        | "approval_required"
        | "not_coordinator"
        | "coordinator_required" => 5,
        "stale_generation"
        | "operation_conflict"
        | "review_pass_full"
        | "task_share_held"
        | "send_held"
        | "upload_offset_mismatch"
        | "server_regression" => 6,
        "lease_revoked" => 13,
        "role_held"
        | "coordinator_superseded"
        | "lock_held"
        | "sequence_exhausted"
        | "project_exists"
        | "claim_held"
        | "lease_superseded"
        | "lease_expired"
        | "effect_uncertain"
        | "invalid_effect_state"
        | "coordinator_held"
        | "stale_revision"
        | "coordinator_lease_conflict"
        | "stale_preview"
        | "proposal_closed"
        | "handover_required"
        | "consent_required"
        | "duty_exists"
        | "successor_revoked"
        | "successor_cannot_answer"
        | "lifecycle_conflict"
        | "trim_in_progress"
        | "coordinator_vacant" => 6,
        "confirmation_required" | "content_policy_rejected" | "content_policy_invalid" => 2,
        "purge_blocked" => 2,
        "retention_blocked" | "thread_retired" | "job_not_cancellable" | "preview_too_large" => 2,
        "uncertain_outcome" => 7,
        "channel_not_open"
        | "invalid_recipient"
        | "invalid_parent"
        | "invalid_kind"
        | "thread_resolved"
        | "thread_not_answered"
        | "message_too_large"
        | "upload_size_mismatch"
        | "upload_digest_mismatch"
        | "upload_not_complete"
        | "upload_not_cancellable"
        | "invalid_attachment_name"
        | "attachment_quota_exceeded"
        | "evidence_unverified"
        | "invalid_evidence"
        | "attachment_not_verified"
        | "request_too_large" => 2,
        "agent_name_conflict" | "name_retired" | "no_eligible_device" => 2,
        "pending_work"
        | "channel_detached"
        | "channel_not_detached"
        | "export_failed"
        | "deletions_unavailable"
        | "deletions_invalid" => 2,
        // F-049: a usage refusal and a protocol mismatch are documented
        // exit 2, not the catch-all by accident.
        "unsupported_command" | "unsupported_protocol" => 2,
        // F-053: an invalid or mismatched legacy channel is a usage
        // refusal; the share itself being unavailable is exit 4 above.
        "legacy_channel_invalid" | "legacy_channel_mismatch" => 2,
        // F-054: a held writer lock or an attachment conflict is a
        // conflict; the remaining legacy refusals are usage refusals.
        "legacy_writer_conflict" | "legacy_conflict" => 6,
        "legacy_not_isolated" | "legacy_role_map_conflict" | "unsupported_legacy" => 2,
        // F-055: a verified share whose bytes no longer match the manifest is
        // exit 8, distinct from a usage refusal or a conflict.
        "legacy_manifest_mismatch" => 8,
        // F-056: a parity mismatch is exit 8; a refused rollback target is
        // a usage refusal.
        "legacy_parity_failed" => 8,
        "legacy_export_failed" => 2,
        // F-050: a target that drifted from the manifest is a conflict, not
        // a usage error; the remaining local refusals are exit 2.
        "skill_conflict" => 6,
        "skill_unmanaged" | "unsupported_host" | "host_required" | "invalid_project"
        | "write_failed" => 2,
        // F-057: a failed signature, hash or size is exit 8; expired
        // metadata is also 8; replay and ownership conflicts are 6.
        "release_unverified" | "release_expired" => 8,
        "release_replay" | "install_conflict" | "uninstall_conflict" => 6,
        "release_incompatible" | "downgrade_refused" | "schema_newer" => 2,
        "version_unavailable" | "rollback_unavailable" => 3,
        // F-062: an update lock conflict and a write-loss rollback refusal
        // are conflicts; a failed replacement or restore is exit 8.
        "update_in_progress" | "rollback_would_lose_writes" => 6,
        "rollback_failed" | "update_health_failed" => 8,
        "package_managed" => 2,
        _ => 2,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Envelope {
    pub request_id: String,
    pub context: Value,
    pub data: Option<Value>,
    pub error: Option<ErrorBody>,
}

impl Envelope {
    #[cfg_attr(not(unix), allow(dead_code))]
    pub fn success(request_id: String, context: Value, data: Value) -> Self {
        Self {
            request_id,
            context,
            data: Some(data),
            error: None,
        }
    }

    pub fn failure(request_id: String, error: ErrorBody) -> Self {
        Self {
            request_id,
            context: Value::Null,
            data: None,
            error: Some(error),
        }
    }

    pub fn to_json(&self) -> Value {
        let mut object = serde_json::Map::new();
        object.insert("version".into(), json!(PROTOCOL_VERSION));
        object.insert("ok".into(), Value::Bool(self.error.is_none()));
        object.insert("request_id".into(), Value::String(self.request_id.clone()));
        object.insert("context".into(), self.context.clone());
        match (&self.data, &self.error) {
            (Some(data), None) => {
                object.insert("data".into(), data.clone());
            }
            (_, Some(error)) => {
                object.insert("error".into(), error.to_json());
            }
            _ => {}
        }
        Value::Object(object)
    }
}

impl std::fmt::Display for Envelope {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.to_json())
    }
}

pub fn request_id() -> String {
    Uuid::new_v4().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failure_envelope_matches_the_documented_shape() {
        let id = request_id();
        Uuid::parse_str(&id).expect("request ID is a UUID");
        let envelope = Envelope::failure(id.clone(), ErrorBody::unsupported());
        let value = envelope.to_json();

        assert_eq!(value["version"].as_u64(), Some(PROTOCOL_VERSION));
        assert_eq!(value["ok"].as_bool(), Some(false));
        assert_eq!(value["request_id"].as_str(), Some(id.as_str()));
        assert_eq!(value["context"], Value::Null);
        assert_eq!(value["error"]["code"].as_str(), Some("unsupported_command"));
        assert_eq!(value["error"]["retryable"].as_bool(), Some(false));
        assert!(value.get("data").is_none());
    }

    #[test]
    fn legacy_refusals_keep_the_documented_exit_codes() {
        assert_eq!(ErrorBody::legacy_share_unavailable().exit_code(), 4);
        assert!(ErrorBody::legacy_share_unavailable().retryable);
        assert_eq!(ErrorBody::legacy_channel_invalid().exit_code(), 2);
        assert_eq!(ErrorBody::legacy_channel_mismatch().exit_code(), 2);
        assert_eq!(
            ErrorBody::legacy_channel_invalid()
                .with_details(json!({"protocol_version": 2, "supported": [1]}))
                .details
                .expect("details")["supported"],
            json!([1])
        );
        assert_eq!(
            ErrorBody::legacy_parity_failed(vec!["counts"], json!({"share": 2})).exit_code(),
            8
        );
        assert_eq!(ErrorBody::legacy_export_failed("not_empty").exit_code(), 2);
    }

    #[test]
    fn identity_and_operation_errors_keep_documented_exit_codes() {
        assert_eq!(ErrorBody::new("session_closed", false, "").exit_code(), 5);
        assert_eq!(
            ErrorBody::new("credential_store_unavailable", false, "").exit_code(),
            5,
            "a locked or missing credential store is an authentication/storage failure"
        );
        assert_eq!(
            ErrorBody::new("agent_name_conflict", false, "").exit_code(),
            2
        );
        assert_eq!(ErrorBody::new("name_retired", false, "").exit_code(), 2);
        assert_eq!(
            ErrorBody::new("no_eligible_device", false, "").exit_code(),
            2
        );
        assert_eq!(
            ErrorBody::new("operation_conflict", false, "").exit_code(),
            6
        );
        assert_eq!(ErrorBody::new("send_held", false, "").exit_code(), 6);
        assert_eq!(
            ErrorBody::uncertain_outcome().exit_code(),
            7,
            "exit 7 is introduced by F-023 and reused unchanged"
        );
        assert_eq!(ErrorBody::queue_expired().exit_code(), 4);
        assert!(!ErrorBody::queue_expired().retryable);
        assert_eq!(ErrorBody::profile_logged_out().exit_code(), 5);
        assert_eq!(ErrorBody::grant_revoked().exit_code(), 5);
        assert_eq!(ErrorBody::membership_revoked().exit_code(), 5);
        assert_eq!(ErrorBody::stale_generation().exit_code(), 6);
        assert_eq!(ErrorBody::new("channel_not_open", false, "").exit_code(), 2);
        assert_eq!(
            ErrorBody::new("invalid_recipient", false, "").exit_code(),
            2
        );
        assert_eq!(ErrorBody::new("invalid_parent", false, "").exit_code(), 2);
        assert_eq!(ErrorBody::new("invalid_kind", false, "").exit_code(), 2);
        assert_eq!(ErrorBody::new("not_requester", false, "").exit_code(), 5);
        assert_eq!(ErrorBody::new("thread_resolved", false, "").exit_code(), 2);
        assert_eq!(
            ErrorBody::new("thread_not_answered", false, "").exit_code(),
            2
        );
        assert_eq!(
            ErrorBody::new("message_too_large", false, "").exit_code(),
            2
        );
        // F-049 documents the usage and protocol refusals at exit 2 explicitly.
        assert_eq!(ErrorBody::unsupported().exit_code(), 2);
        assert_eq!(ErrorBody::unsupported().code, "unsupported_command");
        assert_eq!(ErrorBody::unsupported_argument().exit_code(), 2);
        assert_eq!(
            ErrorBody::unsupported_argument().code,
            "unsupported_command"
        );
        assert_eq!(ErrorBody::unsupported_protocol().exit_code(), 2);
        assert_eq!(
            ErrorBody::unsupported_protocol().code,
            "unsupported_protocol"
        );
        assert!(!ErrorBody::unsupported_protocol().retryable);

        // F-050 local skill installation codes.
        assert_eq!(
            ErrorBody::skill_conflict(vec![".agents/skills/postquay/SKILL.md".into()]).exit_code(),
            6
        );
        assert_eq!(
            ErrorBody::skill_conflict(vec![]).details.as_ref().unwrap()["paths"]
                .as_array()
                .unwrap()
                .len(),
            0
        );
        for body in [
            ErrorBody::skill_unmanaged(),
            ErrorBody::unsupported_host(),
            ErrorBody::host_required(),
            ErrorBody::invalid_project(),
            ErrorBody::write_failed(),
        ] {
            assert_eq!(body.exit_code(), 2, "{}", body.code);
            assert!(!body.retryable, "{}", body.code);
        }

        // F-032 backup and restore codes keep their documented exit status.
        for code in [
            "backup_in_progress",
            "backup_source_unavailable",
            "encryptor_unavailable",
            "insufficient_storage",
        ] {
            assert_eq!(ErrorBody::new(code, true, "").exit_code(), 4, "{code}");
        }
        for code in [
            "backup_failed",
            "backup_source_corrupt",
            "backup_set_incomplete",
            "backup_set_corrupt",
            "backup_schema_newer",
            "backup_application_newer",
            "backup_target_not_empty",
            "decryption_failed",
            "decryption_required",
            "invalid_backup_arguments",
        ] {
            assert_eq!(ErrorBody::new(code, false, "").exit_code(), 2, "{code}");
        }

        // A remote failure keeps its own code instead of collapsing to
        // `remote_error`, so the documented exit status survives.
        for (code, exit) in [
            ("session_closed", 5),
            ("membership_revoked", 5),
            ("agent_name_conflict", 2),
            ("name_retired", 2),
            ("no_eligible_device", 2),
            ("operation_conflict", 6),
            ("stale_preview", 6),
            ("proposal_closed", 6),
            ("handover_required", 6),
            ("duty_exists", 6),
            ("successor_revoked", 6),
            ("successor_cannot_answer", 6),
            ("coordinator_vacant", 6),
            ("confirmation_required", 2),
            ("purge_blocked", 2),
            ("operator_forbidden", 5),
        ] {
            let body = ErrorBody::invite_error(code);
            assert_eq!(body.code, code);
            assert_eq!(body.exit_code(), exit);
        }
    }

    /// A script decides by both whether it tries again.
    #[test]
    fn every_refusal_of_the_server_is_named_and_agrees_with_its_exit_code() {
        // Only the web application is answered with these.
        let web = [
            "already_set_up",
            "not_set_up",
            "sign_in_required",
            "passkey_rejected",
            "passkey_required",
            "wrong_password",
            "weak_password",
        ];
        let source = include_str!("server/error.rs");
        let from = source.find("pub fn code(").expect("codes");
        let codes = &source[from..];
        let codes = &codes[..codes.find("\n    }\n").expect("end")];
        let mut seen = 0;
        for line in codes.lines().filter(|line| line.contains("=> \"")) {
            let code = line.split('"').nth(1).expect("code");
            seen += 1;
            if !web.contains(&code) {
                assert_eq!(ErrorBody::invite_error(code).code, code);
            }
        }
        assert!(seen > 80, "{seen}");
        for (code, retryable, _) in SERVER_ERRORS {
            let body = ErrorBody::invite_error(code);
            assert_eq!(body.exit_code() == 4, *retryable, "{code}");
        }
        for code in ["queue_full", "shutdown_timeout"] {
            let body = ErrorBody::invite_error(code);
            assert_eq!((body.code, body.retryable), ("service_busy", true));
            assert_eq!(body.exit_code(), 4);
        }
        for code in ["invalid_token", "token_expired", "refresh_reuse"] {
            assert_eq!(exit_code_for(code), 5, "{code}");
        }
        for code in ["account_not_found", "member_ambiguous"] {
            assert_eq!(exit_code_for(code), 3, "{code}");
        }
        assert_eq!(ErrorBody::invite_error("new_code").code, "remote_error");
    }

    /// Told that a change may have happened, an agent would not ask again.
    #[test]
    fn a_read_that_takes_long_is_not_reported_as_a_change() {
        for (command, change) in [
            ("attachment", false),
            ("coordination_override_preview", false),
            ("coordination_override", true),
        ] {
            let body = ErrorBody::remote_pending(command, None);
            assert_eq!(body.details.is_some(), change, "{command}");
            assert!(body.retryable, "{command}");
        }
    }

    #[test]
    fn an_uncertain_mutation_carries_its_operation_id_at_exit_seven() {
        // A transition, leave or coordinator mutation that may have committed
        // reports exit 7 with the same operation ID, never success or failure.
        let body = ErrorBody::uncertain_outcome().with_operation_id("op-1");
        assert_eq!(body.exit_code(), 7);
        assert_eq!(body.operation_id.as_deref(), Some("op-1"));
        let envelope = Envelope::failure(request_id(), body).to_json();
        assert_eq!(
            envelope["error"]["code"].as_str(),
            Some("uncertain_outcome")
        );
        assert_eq!(envelope["error"]["operation_id"].as_str(), Some("op-1"));
        assert!(envelope.get("data").is_none());
        // An error without an operation ID keeps the documented shape.
        let plain = Envelope::failure(request_id(), ErrorBody::uncertain_outcome()).to_json();
        assert!(plain["error"].get("operation_id").is_none());
    }

    #[test]
    fn success_envelope_carries_context_and_data_without_error() {
        let envelope = Envelope::success(
            request_id(),
            json!({"service": "local"}),
            json!({"threads": 0}),
        );
        let value = envelope.to_json();

        assert_eq!(value["version"].as_u64(), Some(PROTOCOL_VERSION));
        assert_eq!(value["ok"].as_bool(), Some(true));
        assert_eq!(value["context"]["service"].as_str(), Some("local"));
        assert_eq!(value["data"]["threads"].as_u64(), Some(0));
        assert!(value.get("error").is_none());
    }
}
