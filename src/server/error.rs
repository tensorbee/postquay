//! Structured server errors for authentication, tenancy and credential
//! handling.
//!
//! Descriptions are fixed strings. They never echo a token, secret, code,
//! verifier, state, nonce, header, body or query string. The two organisation
//! resolution errors additionally carry non-secret identity data: the caller's
//! verified issuer and subject, or the eligible organisation IDs and names.

use crate::server::approvals::ApprovalRequest;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::json;

/// So many items a refusal names at most.
const MAX_NAMED_ITEMS: usize = 500;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthError {
    InvalidRequest,
    InvalidPayload,
    InvalidContentPolicy,
    ContentPolicyRejected(crate::content_guard::Violation),
    InvalidToken,
    TokenExpired,
    RefreshReuse,
    GrantRevoked,
    /// The server already has an organisation; setup runs once.
    AlreadySetUp,
    /// No one has set the server up yet.
    NotSetUp,
    /// Too many wrong codes or keys arrived recently.
    TooManyAttempts,
    /// A browser request came without a matching session or change token.
    SignInRequired,
    /// The passkey response did not verify.
    PasskeyRejected,
    /// The name and password do not match. It never says which was wrong.
    WrongPassword,
    /// A new password is too short or too easy to guess.
    WeakPassword,
    /// This browser session was opened from the command line, or too long ago;
    /// the action needs one that just used a passkey or password.
    PasskeyRequired,
    /// The device organisation grant was revoked; effective on the next request.
    DeviceRevoked,
    /// The account's organisation membership is disabled or removed.
    AccountDisabled,
    /// An authenticated in-organisation caller lacks the admin role.
    Forbidden,
    /// Uniform cross-organisation or missing-resource response.
    NotFound,
    /// An account ID supplied to an admin operation does not exist.
    AccountNotFound,
    /// The account already has a membership in this organisation.
    MemberExists,
    /// Someone with this name was removed. The caller must say whether this is
    /// the same person coming back.
    MemberRemoved,
    /// Several removed people had this name.
    MemberAmbiguous,
    /// The change would leave the organisation without an active human admin.
    LastAdmin,
    /// The change would leave the channel without an active channel admin
    /// (F-039). Same code as the organisation guard, channel-scoped.
    LastChannelAdmin,
    /// A channel or agent short name is not a valid short name.
    InvalidName,
    /// A channel with that name already exists in the organisation.
    ChannelExists,
    ProjectExists,
    RoleHeld,
    LeaseRevoked,
    CoordinatorSuperseded,
    CoordinatorRequired,
    FleetLockHeld {
        holder_role: String,
        lease_epoch: i64,
        offline: bool,
    },
    SequenceExhausted,
    ResponseTooLarge,
    /// The agent name is already used in the channel, including retired names.
    AgentNameTaken,
    /// Another pending invitation already reserves that name.
    InviteExists,
    /// The channel is private (or archived) and does not accept this join.
    ChannelNotOpen,
    /// The intended account is not an active member of the invite's organisation.
    NotOrgMember,
    /// The organisation reached its simple channel bound.
    OrgLimit,
    /// The channel reached its simple agent bound.
    ChannelFull,
    /// An invitation ID is unknown or its secret does not match.
    InviteNotFound,
    /// The invitation expired.
    InviteExpired,
    /// The invitation was consumed by another account or membership.
    InviteConsumed,
    /// The invitation is bound to a different account.
    InviteWrongAccount,
    /// The operation ID was reused with a different body.
    OperationConflict,
    ReviewPassFull,
    /// The channel generation in the request is not the current generation.
    StaleGeneration,
    /// The task feed lost the last record this device confirmed.
    ServerRegression,
    /// The addressed recipient name is unknown, retired, inactive or the sender.
    InvalidRecipient,
    /// The reply target is unknown, not a question addressed to the sender, or
    /// belongs to another thread.
    InvalidParent,
    /// The same for a reply target that the caller can read. A client that kept
    /// the reply in its queue then knows that it can never be sent.
    NotAnswerable,
    /// The message kind is not one of the six documented kinds.
    InvalidKind,
    /// The caller may not acknowledge, answer, clarify or resolve this thread:
    /// a requester cannot acknowledge or answer, and only the root question's
    /// sender agent with its attribution-snapshot account may resolve.
    NotRequester,
    /// The thread already committed a resolution; it is terminal.
    ThreadResolved,
    /// A resolution needs at least one substantive answer first.
    ThreadNotAnswered,
    /// A message subject or body exceeds its plaintext bound.
    MessageTooLarge,
    /// The agent session is ended, revoked, expired or otherwise closed.
    SessionClosed,
    /// The requested agent name is already active in the channel.
    AgentNameConflict,
    /// The requested agent name was retired and stays reserved.
    NameRetired,
    /// Reassignment found no unrevoked device with an active organisation grant
    /// for the target account.
    NoEligibleDevice,
    /// Reassignment was asked to move a channel membership that is not active.
    MembershipRevoked,
    /// The caller's cursor is below the retained floor; rebuild from a
    /// snapshot. Dormant until S08 retention exists.
    CursorExpired {
        retained_from_seq: i64,
        head_seq: i64,
    },
    /// A required server capability (for example `public_origin`) is unset.
    Unavailable,
    /// A request body exceeds a route's own limit (413). The JSON routes keep
    /// the 128 KiB cap; `PATCH /v1/uploads/{id}` has its own 1 MiB cap (S5-R1).
    RequestTooLarge,
    /// A chunk was appended at a different offset than the durable one.
    UploadOffsetMismatch {
        offset: u64,
    },
    /// The staged length no longer matches the reserved size.
    UploadSizeMismatch,
    /// The staged bytes do not match the reserved SHA-256.
    UploadDigestMismatch,
    /// A publish referenced an upload that has not completed.
    UploadNotComplete,
    /// A complete upload cannot be withdrawn; S07 owns purge.
    UploadNotCancellable,
    /// The upload reservation expired; reserve it again.
    UploadExpired,
    /// An attachment path, name or manifest entry is invalid.
    InvalidAttachmentName,
    /// A resolution evidence reference is unknown, cross-channel, cross-thread
    /// or not a committed attachment (F-030, S5-R5).
    InvalidEvidence,
    /// The per-file, per-message or channel in-flight bound was exceeded.
    AttachmentQuotaExceeded,
    /// The pilot disk headroom threshold refuses a new reservation.
    InsufficientStorage,
    /// Another agent holds an active claim on the message or its thread root.
    ClaimHeld {
        holder_agent_id: String,
        expires_at: String,
    },
    /// The named lease is not the current active lease, or its fencing is stale.
    LeaseSuperseded,
    /// The named lease has expired; it is never revived.
    LeaseExpired,
    /// An unresolved uncertain external effect holds the work for review.
    EffectUncertain {
        effect_id: String,
        effect_ref: String,
    },
    /// An effect phase or resolution transition is not allowed.
    InvalidEffectState,
    /// A vacant coordinator role requires an admin grant (S6-R6).
    GrantRequired,
    /// Another agent holds the channel coordinator role.
    CoordinatorHeld {
        holder_agent_id: String,
        revision: i64,
    },
    /// The coordinator revision in the request is not the current revision.
    StaleRevision,
    /// A selected work, duty or coordinator item changed after the proposal was
    /// created, so the transfer commit refuses the whole bundle (F-036).
    StaleRevisionItems {
        items: Vec<String>,
    },
    /// The presented role lease or fencing is not the acting device's lease.
    CoordinatorLeaseConflict,
    /// The caller is not the channel coordinator for this action.
    NotCoordinator,
    /// A preview is unknown, expired, consumed or bound to stale revisions.
    StalePreview {
        reason: &'static str,
    },
    /// A proposal is past expiry or already resolved.
    ProposalClosed {
        reason: &'static str,
    },
    /// A work or duty transfer needs a committed status handover reference.
    HandoverRequired,
    /// A leave names a successor without a fully consenting transfer proposal
    /// (F-037).
    ConsentRequired,
    /// An operator override phrase is missing or wrong.
    ConfirmationRequired,
    /// An operator-only route was called inside an approved agent session.
    OperatorForbidden,
    /// An active duty with the same folded name already exists.
    DutyExists,
    /// The target membership is not active.
    SuccessorRevoked,
    /// The successor cannot read the question, or asked it itself.
    SuccessorCannotAnswer,
    /// The coordinator role is vacant; use a request or an admin grant.
    CoordinatorVacant,
    /// A deletion waits for a passkey (F-069). The writer stores the request.
    ApprovalRequired(Box<ApprovalRequest>),
    /// A lifecycle action does not fit the channel's current phase (F-040).
    LifecycleConflict {
        phase: String,
    },
    /// A purge is refused by policy, retention or a missing second approval
    /// (F-041). `earliest_purge_at` is present for a retention refusal.
    PurgeBlocked {
        reason: &'static str,
        earliest_purge_at: Option<String>,
    },
    /// A trim preview is refused by a legal hold (F-044).
    RetentionBlocked {
        reason: &'static str,
    },
    /// A trim job is already running on this channel (F-044/F-046).
    TrimInProgress {
        job_id: String,
    },
    /// A reply targets a thread that was retired by a trim (F-044/F-046).
    ThreadRetired,
    /// The requested content was retired and is no longer available (F-044).
    #[allow(dead_code)] // Produced by the F-046 retrieval path.
    ContentUnavailable,
    /// The named job cannot be cancelled in its current phase (F-044/F-046).
    JobNotCancellable,
    /// A duty name is empty, over 64 characters or contains control characters.
    InvalidDutyName,
    Internal,
}

impl AuthError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidRequest => "invalid_request",
            Self::InvalidPayload => "invalid_payload",
            Self::InvalidContentPolicy => "content_policy_invalid",
            Self::ContentPolicyRejected(_) => "content_policy_rejected",
            Self::InvalidToken => "invalid_token",
            Self::TokenExpired => "token_expired",
            Self::RefreshReuse => "refresh_reuse",
            Self::GrantRevoked => "grant_revoked",
            Self::DeviceRevoked => "device_revoked",
            Self::AccountDisabled => "account_disabled",
            Self::Forbidden => "forbidden",
            Self::NotFound => "not_found",
            Self::AccountNotFound => "account_not_found",
            Self::MemberExists => "member_exists",
            Self::MemberRemoved => "member_removed",
            Self::MemberAmbiguous => "member_ambiguous",
            Self::LastAdmin | Self::LastChannelAdmin => "last_admin",
            Self::InvalidName => "invalid_name",
            Self::ChannelExists => "channel_exists",
            Self::ProjectExists => "project_exists",
            Self::RoleHeld => "role_held",
            Self::LeaseRevoked => "lease_revoked",
            Self::CoordinatorSuperseded => "coordinator_superseded",
            Self::CoordinatorRequired => "coordinator_required",
            Self::FleetLockHeld { .. } => "lock_held",
            Self::SequenceExhausted => "sequence_exhausted",
            Self::ResponseTooLarge => "response_too_large",
            Self::AgentNameTaken => "agent_name_taken",
            Self::InviteExists => "invite_exists",
            Self::ChannelNotOpen => "channel_not_open",
            Self::NotOrgMember => "not_org_member",
            Self::OrgLimit => "org_limit",
            Self::ChannelFull => "channel_full",
            Self::InviteNotFound => "invite_not_found",
            Self::InviteExpired => "invite_expired",
            Self::InviteConsumed => "invite_consumed",
            Self::InviteWrongAccount => "invite_wrong_account",
            Self::OperationConflict => "operation_conflict",
            Self::ReviewPassFull => "review_pass_full",
            Self::StaleGeneration => "stale_generation",
            Self::ServerRegression => "server_regression",
            Self::InvalidRecipient => "invalid_recipient",
            Self::InvalidParent | Self::NotAnswerable => "invalid_parent",
            Self::InvalidKind => "invalid_kind",
            Self::NotRequester => "not_requester",
            Self::ThreadResolved => "thread_resolved",
            Self::ThreadNotAnswered => "thread_not_answered",
            Self::MessageTooLarge => "message_too_large",
            Self::SessionClosed => "session_closed",
            Self::AgentNameConflict => "agent_name_conflict",
            Self::NameRetired => "name_retired",
            Self::NoEligibleDevice => "no_eligible_device",
            Self::MembershipRevoked => "membership_revoked",
            Self::CursorExpired { .. } => "cursor_expired",
            Self::Unavailable => "unavailable",
            Self::RequestTooLarge => "request_too_large",
            Self::UploadOffsetMismatch { .. } => "upload_offset_mismatch",
            Self::UploadSizeMismatch => "upload_size_mismatch",
            Self::UploadDigestMismatch => "upload_digest_mismatch",
            Self::UploadNotComplete => "upload_not_complete",
            Self::UploadNotCancellable => "upload_not_cancellable",
            Self::UploadExpired => "upload_expired",
            Self::InvalidAttachmentName => "invalid_attachment_name",
            Self::InvalidEvidence => "invalid_evidence",
            Self::AttachmentQuotaExceeded => "attachment_quota_exceeded",
            Self::InsufficientStorage => "insufficient_storage",
            Self::ClaimHeld { .. } => "claim_held",
            Self::LeaseSuperseded => "lease_superseded",
            Self::LeaseExpired => "lease_expired",
            Self::EffectUncertain { .. } => "effect_uncertain",
            Self::InvalidEffectState => "invalid_effect_state",
            Self::GrantRequired => "grant_required",
            Self::CoordinatorHeld { .. } => "coordinator_held",
            Self::StaleRevision | Self::StaleRevisionItems { .. } => "stale_revision",
            Self::CoordinatorLeaseConflict => "coordinator_lease_conflict",
            Self::NotCoordinator => "not_coordinator",
            Self::StalePreview { .. } => "stale_preview",
            Self::ProposalClosed { .. } => "proposal_closed",
            Self::HandoverRequired => "handover_required",
            Self::ConsentRequired => "consent_required",
            Self::ConfirmationRequired => "confirmation_required",
            Self::OperatorForbidden => "operator_forbidden",
            Self::DutyExists => "duty_exists",
            Self::SuccessorRevoked => "successor_revoked",
            Self::SuccessorCannotAnswer => "successor_cannot_answer",
            Self::CoordinatorVacant => "coordinator_vacant",
            Self::InvalidDutyName => "invalid_name",
            Self::ApprovalRequired(_) => "approval_required",
            Self::AlreadySetUp => "already_set_up",
            Self::NotSetUp => "not_set_up",
            Self::TooManyAttempts => "too_many_attempts",
            Self::SignInRequired => "sign_in_required",
            Self::PasskeyRejected => "passkey_rejected",
            Self::PasskeyRequired => "passkey_required",
            Self::WrongPassword => "wrong_password",
            Self::WeakPassword => "weak_password",
            Self::LifecycleConflict { .. } => "lifecycle_conflict",
            Self::PurgeBlocked { .. } => "purge_blocked",
            Self::RetentionBlocked { .. } => "retention_blocked",
            Self::TrimInProgress { .. } => "trim_in_progress",
            Self::ThreadRetired => "thread_retired",
            Self::ContentUnavailable => "content_unavailable",
            Self::JobNotCancellable => "job_not_cancellable",
            Self::Internal => "internal_error",
        }
    }

    pub fn status(&self) -> StatusCode {
        match self {
            Self::ContentPolicyRejected(_) => StatusCode::UNPROCESSABLE_ENTITY,
            Self::ResponseTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            Self::InvalidContentPolicy => StatusCode::BAD_REQUEST,
            Self::InvalidRequest
            | Self::InvalidPayload
            | Self::InvalidName
            | Self::InvalidRecipient
            | Self::InvalidParent
            | Self::NotAnswerable
            | Self::InvalidKind
            | Self::WeakPassword
            | Self::MessageTooLarge => StatusCode::BAD_REQUEST,
            Self::InvalidToken
            | Self::TokenExpired
            | Self::RefreshReuse
            | Self::GrantRevoked
            | Self::SignInRequired
            | Self::PasskeyRejected
            | Self::WrongPassword
            | Self::DeviceRevoked => StatusCode::UNAUTHORIZED,
            Self::TooManyAttempts => StatusCode::TOO_MANY_REQUESTS,
            Self::ApprovalRequired(_)
            | Self::PasskeyRequired
            | Self::AccountDisabled
            | Self::Forbidden
            | Self::InviteWrongAccount
            | Self::NotRequester
            | Self::GrantRequired
            | Self::NotCoordinator
            | Self::OperatorForbidden => StatusCode::FORBIDDEN,
            Self::NotFound | Self::AccountNotFound | Self::InviteNotFound => StatusCode::NOT_FOUND,
            Self::MemberExists
            | Self::MemberRemoved
            | Self::MemberAmbiguous
            | Self::AlreadySetUp
            | Self::NotSetUp
            | Self::LastAdmin
            | Self::LastChannelAdmin
            | Self::ChannelExists
            | Self::AgentNameTaken
            | Self::InviteExists
            | Self::ChannelNotOpen
            | Self::NotOrgMember
            | Self::OrgLimit
            | Self::ChannelFull
            | Self::ProjectExists
            | Self::RoleHeld
            | Self::LeaseRevoked
            | Self::CoordinatorSuperseded
            | Self::CoordinatorRequired
            | Self::FleetLockHeld { .. }
            | Self::SequenceExhausted
            | Self::OperationConflict
            | Self::ReviewPassFull
            | Self::StaleGeneration
            | Self::ServerRegression
            | Self::SessionClosed
            | Self::AgentNameConflict
            | Self::NameRetired
            | Self::NoEligibleDevice
            | Self::MembershipRevoked
            | Self::ThreadResolved
            | Self::ThreadNotAnswered
            | Self::ClaimHeld { .. }
            | Self::LeaseSuperseded
            | Self::LeaseExpired
            | Self::EffectUncertain { .. }
            | Self::InvalidEffectState
            | Self::CoordinatorHeld { .. }
            | Self::StaleRevision
            | Self::StaleRevisionItems { .. }
            | Self::CoordinatorLeaseConflict
            | Self::StalePreview { .. }
            | Self::ProposalClosed { .. }
            | Self::HandoverRequired
            | Self::ConsentRequired
            | Self::DutyExists
            | Self::SuccessorRevoked
            | Self::SuccessorCannotAnswer
            | Self::LifecycleConflict { .. }
            | Self::PurgeBlocked { .. }
            | Self::RetentionBlocked { .. }
            | Self::TrimInProgress { .. }
            | Self::ThreadRetired
            | Self::JobNotCancellable
            | Self::CoordinatorVacant => StatusCode::CONFLICT,
            Self::UploadSizeMismatch | Self::UploadDigestMismatch | Self::InvalidAttachmentName => {
                StatusCode::BAD_REQUEST
            }
            Self::InvalidEvidence => StatusCode::BAD_REQUEST,
            Self::UploadOffsetMismatch { .. }
            | Self::UploadNotComplete
            | Self::UploadNotCancellable
            | Self::AttachmentQuotaExceeded => StatusCode::CONFLICT,
            Self::UploadExpired
            | Self::InviteExpired
            | Self::InviteConsumed
            | Self::ContentUnavailable
            | Self::CursorExpired { .. } => StatusCode::GONE,
            Self::RequestTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            Self::ConfirmationRequired | Self::InvalidDutyName => StatusCode::BAD_REQUEST,
            Self::Unavailable | Self::InsufficientStorage => StatusCode::SERVICE_UNAVAILABLE,
            Self::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    pub fn retryable(&self) -> bool {
        matches!(self, Self::CursorExpired { .. } | Self::InsufficientStorage)
    }

    pub fn description(&self) -> &'static str {
        match self {
            Self::ContentPolicyRejected(_) => "This content was refused by the pre-send policy.",
            Self::InvalidContentPolicy => {
                "The content policy contains an invalid rule or exceeds its limits."
            }
            Self::InvalidRequest => "The request is invalid.",
            Self::InvalidPayload => {
                "The request payload is invalid or contains unsupported fields."
            }
            Self::InvalidToken => "The credential is invalid or unknown.",
            Self::TokenExpired => "The credential has expired.",
            Self::RefreshReuse => {
                "A consumed refresh secret was presented; device credentials were revoked."
            }
            Self::GrantRevoked => "The device credential has been revoked.",
            Self::AlreadySetUp => "This server is already set up.",
            Self::NotSetUp => "This server is not set up yet. Run: postquay server setup",
            Self::TooManyAttempts => "Too many attempts. Wait a minute and try again.",
            Self::SignInRequired => "Sign in to continue.",
            Self::PasskeyRejected => "The passkey could not be verified. Try again.",
            Self::PasskeyRequired => "Sign in again to do this.",
            Self::WrongPassword => {
                "The name or password is not right. After several wrong ones, wait 15 minutes."
            }
            Self::WeakPassword => {
                "Use at least 12 characters, and not your name or a common password."
            }
            Self::DeviceRevoked => "The device's organisation grant has been revoked.",
            Self::AccountDisabled => {
                "The account's organisation membership is disabled or removed."
            }
            Self::Forbidden => "The caller does not have permission for this operation.",
            Self::NotFound => "The requested resource was not found.",
            Self::AccountNotFound => "The requested account was not found.",
            Self::MemberExists => "The account already belongs to this organisation.",
            Self::MemberRemoved => {
                "Someone with that name was removed. Say whether to restore them or add a new person."
            }
            Self::MemberAmbiguous => {
                "Several people with that name were removed. Use the exact name from the first column of: postquay server people"
            }
            Self::LastAdmin => {
                "The change would leave the organisation without an active human administrator."
            }
            Self::LastChannelAdmin => {
                "The change would leave the channel without an active administrator; name a successor with transfer_admin_to_agent_id."
            }
            Self::InvalidName => {
                "Channel and agent names must be lowercase names up to 32 characters, starting with a letter."
            }
            Self::ProjectExists => "A fleet project already uses that name.",
            Self::LeaseRevoked => "The role lease is no longer valid on this device.",
            Self::CoordinatorRequired => {
                "Fleet agents send through the project coordinator. Use postquay agent broker or the postquay_broker MCP tool."
            }
            Self::CoordinatorSuperseded => "The coordinator revision or lease has changed.",
            Self::FleetLockHeld { .. } => "An existing project lock still excludes this key.",
            Self::SequenceExhausted => "The requested range exceeds the sequence pool limit.",
            Self::ResponseTooLarge => "The result exceeds the local response limit.",
            Self::RoleHeld => "The role lease belongs to another device.",
            Self::ChannelExists => "A channel with that name already exists in this organisation.",
            Self::AgentNameTaken => "That agent name is already used in this channel.",
            Self::InviteExists => "Another pending invitation already reserves that agent name.",
            Self::ChannelNotOpen => {
                "The channel does not accept this join: it is private or not open."
            }
            Self::NotOrgMember => {
                "The intended account is not an active member of this organisation."
            }
            Self::OrgLimit => "The organisation reached the maximum number of channels.",
            Self::ChannelFull => "The channel reached the maximum number of agents.",
            Self::InviteNotFound => "The invitation was not found.",
            Self::InviteExpired => "The invitation has expired.",
            Self::InviteConsumed => "The invitation has already been used.",
            Self::InviteWrongAccount => "The invitation is bound to a different account.",
            Self::ReviewPassFull => crate::domain::REVIEW_PASS_FULL_DESCRIPTION,
            Self::OperationConflict => {
                "The operation ID or message ID conflicts with an earlier committed request."
            }
            Self::StaleGeneration => {
                "The channel generation is stale; refresh the channel and retry."
            }
            Self::ServerRegression => {
                "The shared task history changed on the server. Reconcile it before replaying updates."
            }
            Self::InvalidRecipient => {
                "The addressed agent is unknown, retired, inactive or the sender."
            }
            Self::InvalidParent | Self::NotAnswerable => {
                "The reply target is unknown, not a question addressed to the sender, or in another thread."
            }
            Self::InvalidKind => "The message kind is not one of the six documented kinds.",
            Self::NotRequester => {
                "The caller may not acknowledge, answer, clarify or resolve this thread."
            }
            Self::ThreadResolved => {
                "The thread is resolved: it takes no more replies, and its work is done."
            }
            Self::ThreadNotAnswered => {
                "The thread has no substantive answer yet, so it cannot be resolved."
            }
            Self::MessageTooLarge => "The message subject or body exceeds its accepted size.",
            Self::SessionClosed => "The agent session is closed; register a new session.",
            Self::AgentNameConflict => "That agent name is already active in this channel.",
            Self::NameRetired => "That agent name was retired and stays reserved in this channel.",
            Self::NoEligibleDevice => {
                "The target account has no unrevoked device with an active grant in this organisation."
            }
            Self::MembershipRevoked => {
                "The channel membership is not active; reassignment requires an active membership."
            }
            Self::CursorExpired { .. } => {
                "The cursor is below the retained floor; rebuild the channel from a snapshot."
            }
            Self::Unavailable => "A required server capability is not configured.",
            Self::RequestTooLarge => "The request body exceeds this route's size limit.",
            Self::UploadOffsetMismatch { .. } => {
                "The chunk offset does not match the upload's durable offset; resume from the reported offset."
            }
            Self::UploadSizeMismatch => {
                "The staged length does not match the reserved size; reserve the upload again."
            }
            Self::UploadDigestMismatch => {
                "The staged bytes do not match the reserved digest; reserve the upload again."
            }
            Self::UploadNotComplete => "An attachment upload has not completed.",
            Self::UploadNotCancellable => {
                "A complete upload cannot be cancelled; its blob is committed."
            }
            Self::UploadExpired => "The upload reservation expired; reserve it again.",
            Self::InvalidAttachmentName => {
                "An attachment path, portable name or manifest entry is invalid."
            }
            Self::InvalidEvidence => {
                "Every evidence reference must name a committed attachment in this channel and thread."
            }
            Self::AttachmentQuotaExceeded => {
                "The per-file, per-message or channel in-flight attachment bound was exceeded."
            }
            Self::InsufficientStorage => {
                "The server data directory is below the pilot disk headroom threshold."
            }
            Self::ClaimHeld { .. } => {
                "Another agent holds an active claim on this message or its thread."
            }
            Self::LeaseSuperseded => {
                "The lease is no longer the current claim; a newer fencing number superseded it."
            }
            Self::LeaseExpired => "The lease expired; acquire a fresh claim before acting.",
            Self::EffectUncertain { .. } => {
                "An unresolved external effect holds this work for review."
            }
            Self::InvalidEffectState => "The effect phase or resolution transition is not allowed.",
            Self::GrantRequired => {
                "The channel requires an admin grant before a coordinator can be requested."
            }
            Self::CoordinatorHeld { .. } => {
                "Another agent already holds the channel coordinator role."
            }
            Self::StaleRevision => {
                "The coordinator revision is stale; refresh the channel and retry."
            }
            Self::StaleRevisionItems { .. } => {
                "One or more selected items changed after the proposal was created; refresh and retry."
            }
            Self::CoordinatorLeaseConflict => {
                "The role lease belongs to another session or device of this agent."
            }
            Self::NotCoordinator => "The caller is not the channel coordinator.",
            Self::StalePreview { .. } => {
                "The transfer preview is unknown, expired, consumed or bound to stale revisions."
            }
            Self::ProposalClosed { .. } => "The transfer proposal is expired or already resolved.",
            Self::HandoverRequired => {
                "A work or duty transfer needs a committed status handover reference."
            }
            Self::ConsentRequired => {
                "The selected successor has not consented to a fully approved transfer of these responsibilities."
            }
            Self::ConfirmationRequired => {
                "This needs the exact confirmation phrase. The help of the command shows it, or its preview returns it."
            }
            Self::OperatorForbidden => {
                "This operator-only route is not available inside an approved agent session."
            }
            Self::DutyExists => {
                "An active duty with the same folded name already exists in this channel."
            }
            Self::SuccessorRevoked => {
                "The selected successor is not an active member of this channel."
            }
            Self::SuccessorCannotAnswer => {
                "The successor cannot answer this work: it asked the question and nobody has answered yet, or it joined after the question was asked. Send the successor a new question instead."
            }
            Self::CoordinatorVacant => {
                "The coordinator role is vacant; request it or use an admin grant."
            }
            Self::InvalidDutyName => {
                "Duty names must be 1 to 64 characters without control characters."
            }
            Self::ApprovalRequired(_) => "This action needs your approval in the web app.",
            Self::LifecycleConflict { .. } => {
                "The channel lifecycle phase does not allow this action."
            }
            Self::PurgeBlocked { .. } => {
                "The purge is blocked by policy, retention or a missing second approval."
            }
            Self::RetentionBlocked { .. } => {
                "The trim preview is blocked by a legal hold or retention policy."
            }
            Self::TrimInProgress { .. } => "A trim job is already running on this channel.",
            Self::ThreadRetired => "The thread was retired by a trim; start a new topic instead.",
            Self::ContentUnavailable => {
                "The requested content was retired and is no longer available."
            }
            Self::JobNotCancellable => "The job cannot be cancelled in its current phase.",
            Self::Internal => "The server could not complete the request.",
        }
    }
}

impl IntoResponse for AuthError {
    fn into_response(self) -> Response {
        let mut body = json!({
            "error": {
                "code": self.code(),
                "retryable": self.retryable(),
                "description": self.description(),
            }
        });
        match &self {
            Self::FleetLockHeld {
                holder_role,
                lease_epoch,
                offline,
            } => {
                body["error"]["details"] = json!({
                    "holder_role": holder_role,
                    "lease_epoch": lease_epoch,
                    "status": if *offline { "holder_offline" } else { "held" },
                });
            }
            Self::ContentPolicyRejected(violation) => {
                body["error"]["details"] = violation.details();
            }
            Self::ApprovalRequired(request) => {
                body["approval_id"] = json!(request.approval_id);
            }
            Self::CursorExpired {
                retained_from_seq,
                head_seq,
            } => {
                body["retained_from_seq"] = json!(retained_from_seq);
                body["head_seq"] = json!(head_seq);
            }
            Self::UploadOffsetMismatch { offset } => {
                body["offset"] = json!(offset);
            }
            Self::ClaimHeld {
                holder_agent_id,
                expires_at,
            } => {
                body["holder_agent_id"] = json!(holder_agent_id);
                body["expires_at"] = json!(expires_at);
            }
            Self::EffectUncertain {
                effect_id,
                effect_ref,
            } => {
                body["effect_id"] = json!(effect_id);
                body["effect_ref"] = json!(effect_ref);
            }
            Self::CoordinatorHeld {
                holder_agent_id,
                revision,
            } => {
                body["holder_agent_id"] = json!(holder_agent_id);
                body["revision"] = json!(revision);
            }
            Self::NotAnswerable => {
                body["reason"] = json!(crate::threads::NOT_ANSWERABLE);
            }
            Self::StalePreview { reason } | Self::ProposalClosed { reason } => {
                body["reason"] = json!(reason);
            }
            Self::StaleRevisionItems { items } => {
                // A client reads 64 KiB, and one stale item is reason enough.
                body["items"] = json!(&items[..items.len().min(MAX_NAMED_ITEMS)]);
            }
            Self::LifecycleConflict { phase } => {
                body["phase"] = json!(phase);
            }
            Self::PurgeBlocked {
                reason,
                earliest_purge_at,
            } => {
                body["reason"] = json!(reason);
                body["earliest_purge_at"] = json!(earliest_purge_at);
            }
            Self::RetentionBlocked { reason } => {
                body["reason"] = json!(reason);
            }
            Self::TrimInProgress { job_id } => {
                body["job_id"] = json!(job_id);
            }
            _ => {}
        }
        (self.status(), axum::Json(body)).into_response()
    }
}

impl std::fmt::Display for AuthError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.description())
    }
}

impl std::error::Error for AuthError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_documented_statuses_and_codes() {
        assert_eq!(AuthError::InvalidRequest.status(), StatusCode::BAD_REQUEST);
        assert_eq!(AuthError::InvalidPayload.status(), StatusCode::BAD_REQUEST);
        assert_eq!(AuthError::InvalidToken.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(AuthError::TokenExpired.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(AuthError::RefreshReuse.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(AuthError::GrantRevoked.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(AuthError::DeviceRevoked.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(AuthError::AccountDisabled.status(), StatusCode::FORBIDDEN);
        assert_eq!(AuthError::Forbidden.status(), StatusCode::FORBIDDEN);
        assert_eq!(AuthError::NotFound.status(), StatusCode::NOT_FOUND);
        assert_eq!(AuthError::AccountNotFound.status(), StatusCode::NOT_FOUND);
        assert_eq!(AuthError::MemberExists.status(), StatusCode::CONFLICT);
        assert_eq!(AuthError::LastAdmin.status(), StatusCode::CONFLICT);
        assert_eq!(AuthError::LastChannelAdmin.status(), StatusCode::CONFLICT);
        assert_eq!(AuthError::LastChannelAdmin.code(), "last_admin");
        assert_eq!(AuthError::InvalidName.status(), StatusCode::BAD_REQUEST);
        assert_eq!(AuthError::ChannelExists.status(), StatusCode::CONFLICT);
        assert_eq!(AuthError::AgentNameTaken.status(), StatusCode::CONFLICT);
        assert_eq!(AuthError::InviteExists.status(), StatusCode::CONFLICT);
        assert_eq!(AuthError::ChannelNotOpen.status(), StatusCode::CONFLICT);
        assert_eq!(AuthError::NotOrgMember.status(), StatusCode::CONFLICT);
        assert_eq!(AuthError::OrgLimit.status(), StatusCode::CONFLICT);
        assert_eq!(AuthError::ChannelFull.status(), StatusCode::CONFLICT);
        assert_eq!(AuthError::InviteNotFound.status(), StatusCode::NOT_FOUND);
        assert_eq!(AuthError::InviteExpired.status(), StatusCode::GONE);
        assert_eq!(AuthError::InviteConsumed.status(), StatusCode::GONE);
        assert_eq!(
            AuthError::InviteWrongAccount.status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(AuthError::OperationConflict.status(), StatusCode::CONFLICT);
        assert_eq!(AuthError::StaleGeneration.status(), StatusCode::CONFLICT);
        assert_eq!(
            AuthError::InvalidRecipient.status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(AuthError::InvalidParent.status(), StatusCode::BAD_REQUEST);
        assert_eq!(AuthError::InvalidKind.status(), StatusCode::BAD_REQUEST);
        assert_eq!(AuthError::NotRequester.status(), StatusCode::FORBIDDEN);
        assert_eq!(AuthError::ThreadResolved.status(), StatusCode::CONFLICT);
        assert_eq!(AuthError::ThreadNotAnswered.status(), StatusCode::CONFLICT);
        assert_eq!(AuthError::MessageTooLarge.status(), StatusCode::BAD_REQUEST);
        assert_eq!(AuthError::SessionClosed.status(), StatusCode::CONFLICT);
        assert_eq!(AuthError::AgentNameConflict.status(), StatusCode::CONFLICT);
        assert_eq!(AuthError::NameRetired.status(), StatusCode::CONFLICT);
        assert_eq!(AuthError::NoEligibleDevice.status(), StatusCode::CONFLICT);
        assert_eq!(AuthError::MembershipRevoked.status(), StatusCode::CONFLICT);
        assert_eq!(
            AuthError::Unavailable.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            AuthError::RequestTooLarge.status(),
            StatusCode::PAYLOAD_TOO_LARGE
        );
        assert_eq!(
            AuthError::Internal.status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(
            AuthError::RequestTooLarge.status(),
            StatusCode::PAYLOAD_TOO_LARGE
        );
        assert_eq!(
            AuthError::UploadOffsetMismatch { offset: 70 }.status(),
            StatusCode::CONFLICT
        );
        assert_eq!(
            AuthError::UploadSizeMismatch.status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            AuthError::UploadDigestMismatch.status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(AuthError::UploadNotComplete.status(), StatusCode::CONFLICT);
        assert_eq!(
            AuthError::UploadNotCancellable.status(),
            StatusCode::CONFLICT
        );
        assert_eq!(AuthError::UploadExpired.status(), StatusCode::GONE);
        assert_eq!(
            AuthError::InvalidAttachmentName.status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            AuthError::AttachmentQuotaExceeded.status(),
            StatusCode::CONFLICT
        );
        assert_eq!(
            AuthError::InsufficientStorage.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            AuthError::ClaimHeld {
                holder_agent_id: "agent".to_owned(),
                expires_at: "2026-01-01T00:02:00Z".to_owned(),
            }
            .status(),
            StatusCode::CONFLICT
        );
        assert_eq!(AuthError::LeaseSuperseded.status(), StatusCode::CONFLICT);
        assert_eq!(AuthError::LeaseExpired.status(), StatusCode::CONFLICT);
        assert_eq!(
            AuthError::EffectUncertain {
                effect_id: "effect".to_owned(),
                effect_ref: "job-1".to_owned(),
            }
            .status(),
            StatusCode::CONFLICT
        );
        assert_eq!(AuthError::InvalidEffectState.status(), StatusCode::CONFLICT);
        assert_eq!(
            AuthError::StalePreview {
                reason: "revision_changed"
            }
            .status(),
            StatusCode::CONFLICT
        );
        assert_eq!(
            AuthError::ProposalClosed { reason: "expired" }.status(),
            StatusCode::CONFLICT
        );
        assert_eq!(AuthError::HandoverRequired.status(), StatusCode::CONFLICT);
        assert_eq!(
            AuthError::StaleRevisionItems {
                items: vec!["work-1".to_owned()],
            }
            .status(),
            StatusCode::CONFLICT
        );
        assert_eq!(
            AuthError::ConfirmationRequired.status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(AuthError::OperatorForbidden.status(), StatusCode::FORBIDDEN);
        assert_eq!(AuthError::DutyExists.status(), StatusCode::CONFLICT);
        assert_eq!(AuthError::SuccessorRevoked.status(), StatusCode::CONFLICT);
        assert_eq!(AuthError::CoordinatorVacant.status(), StatusCode::CONFLICT);
        assert_eq!(AuthError::InvalidDutyName.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            AuthError::LifecycleConflict {
                phase: "archived".to_owned(),
            }
            .status(),
            StatusCode::CONFLICT
        );
        assert_eq!(
            AuthError::StalePreview { reason: "consumed" }.code(),
            "stale_preview"
        );
        assert_eq!(
            AuthError::ProposalClosed { reason: "expired" }.code(),
            "proposal_closed"
        );
        assert_eq!(AuthError::HandoverRequired.code(), "handover_required");
        assert_eq!(
            AuthError::StaleRevisionItems {
                items: vec!["work-1".to_owned()],
            }
            .code(),
            "stale_revision"
        );
        assert_eq!(
            AuthError::ConfirmationRequired.code(),
            "confirmation_required"
        );
        assert_eq!(AuthError::OperatorForbidden.code(), "operator_forbidden");
        assert_eq!(AuthError::DutyExists.code(), "duty_exists");
        assert_eq!(AuthError::SuccessorRevoked.code(), "successor_revoked");
        assert_eq!(AuthError::CoordinatorVacant.code(), "coordinator_vacant");
        assert_eq!(AuthError::InvalidDutyName.code(), "invalid_name");
        assert_eq!(
            AuthError::LifecycleConflict {
                phase: "archived".to_owned(),
            }
            .code(),
            "lifecycle_conflict"
        );
        assert!(AuthError::InsufficientStorage.retryable());
        assert!(!AuthError::InvalidToken.retryable());
    }

    #[test]
    fn descriptions_never_contain_secret_material() {
        for error in [
            AuthError::InvalidRequest,
            AuthError::InvalidPayload,
            AuthError::InvalidToken,
            AuthError::TokenExpired,
            AuthError::RefreshReuse,
            AuthError::GrantRevoked,
            AuthError::RequestTooLarge,
            AuthError::DeviceRevoked,
            AuthError::AccountDisabled,
            AuthError::Forbidden,
            AuthError::NotFound,
            AuthError::AccountNotFound,
            AuthError::MemberExists,
            AuthError::MemberRemoved,
            AuthError::MemberAmbiguous,
            AuthError::LastAdmin,
            AuthError::LastChannelAdmin,
            AuthError::InvalidName,
            AuthError::ChannelExists,
            AuthError::AgentNameTaken,
            AuthError::InviteExists,
            AuthError::ChannelNotOpen,
            AuthError::NotOrgMember,
            AuthError::OrgLimit,
            AuthError::ChannelFull,
            AuthError::InviteNotFound,
            AuthError::InviteExpired,
            AuthError::InviteConsumed,
            AuthError::InviteWrongAccount,
            AuthError::OperationConflict,
            AuthError::StaleGeneration,
            AuthError::InvalidRecipient,
            AuthError::InvalidParent,
            AuthError::NotAnswerable,
            AuthError::InvalidKind,
            AuthError::NotRequester,
            AuthError::ThreadResolved,
            AuthError::ThreadNotAnswered,
            AuthError::MessageTooLarge,
            AuthError::SessionClosed,
            AuthError::AgentNameConflict,
            AuthError::NameRetired,
            AuthError::NoEligibleDevice,
            AuthError::MembershipRevoked,
            AuthError::Unavailable,
            AuthError::RequestTooLarge,
            AuthError::UploadOffsetMismatch { offset: 70 },
            AuthError::UploadSizeMismatch,
            AuthError::UploadDigestMismatch,
            AuthError::UploadNotComplete,
            AuthError::UploadNotCancellable,
            AuthError::UploadExpired,
            AuthError::InvalidAttachmentName,
            AuthError::AttachmentQuotaExceeded,
            AuthError::InsufficientStorage,
            AuthError::ClaimHeld {
                holder_agent_id: "agent".to_owned(),
                expires_at: "2026-01-01T00:02:00Z".to_owned(),
            },
            AuthError::LeaseSuperseded,
            AuthError::LeaseExpired,
            AuthError::EffectUncertain {
                effect_id: "effect".to_owned(),
                effect_ref: "job-1".to_owned(),
            },
            AuthError::InvalidEffectState,
            AuthError::StalePreview {
                reason: "revision_changed",
            },
            AuthError::ProposalClosed { reason: "expired" },
            AuthError::HandoverRequired,
            AuthError::ConsentRequired,
            AuthError::StaleRevisionItems {
                items: vec!["work-1".to_owned()],
            },
            AuthError::ConfirmationRequired,
            AuthError::OperatorForbidden,
            AuthError::DutyExists,
            AuthError::SuccessorRevoked,
            AuthError::SuccessorCannotAnswer,
            AuthError::CoordinatorVacant,
            AuthError::InvalidDutyName,
            AuthError::AlreadySetUp,
            AuthError::NotSetUp,
            AuthError::TooManyAttempts,
            AuthError::SignInRequired,
            AuthError::PasskeyRejected,
            AuthError::PasskeyRequired,
            AuthError::WrongPassword,
            AuthError::WeakPassword,
            AuthError::LifecycleConflict {
                phase: "archived".to_owned(),
            },
            AuthError::Internal,
        ] {
            let description = error.description();
            for marker in ["pqa_", "pqr_", "Bearer", "code=", "nonce="] {
                assert!(!description.contains(marker), "{marker}");
            }
        }
    }
}
