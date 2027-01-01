//! One std worker thread per signed-in profile.
//!
//! A worker owns every remote network call for its profile: token refresh,
//! channel creation, join preview and redeem, reconciliation, roster reads and
//! logout. It never opens the journal and writes no file. Results travel back to
//! the service thread over a std `mpsc` channel; the service thread remains the
//! only journal writer and persists the observed profile state. A panic inside a
//! job is contained with `catch_unwind`, reported as `Panicked`, and pauses only
//! that profile. Other profiles and local channels keep running.
//!
//! The workers are rebuilt at every service start. Access tokens live only in
//! worker memory; refresh secrets stay in the injected `CredentialStore` and are
//! rotated in place. No token, invitation secret or response body is logged.

use crate::client::credential::{CredentialError, CredentialStore};
use crate::client::http::{AuthHttp, HttpResponse, RemoteApi};
use crate::client::ws::{self, StreamClient, StreamState, StreamTransport};
use crate::client::{self, ClientError};
use crate::profiles::{ProfileRow, RuntimeProfile};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime};
use zeroize::Zeroizing;

/// How long the daemon waits between heartbeat checks for running remote
/// channels. The worker renews a session before this window closes.
pub const SESSION_HEARTBEAT: Duration = Duration::from_secs(30);

/// Renew a cached server session once it is this old. The server marks a
/// session `active` for at most 60 s, so a renewal at 20 s leaves room for a
/// delayed daemon tick instead of slipping to the edge of the window.
pub const SESSION_RENEW_AFTER: Duration = Duration::from_secs(20);

/// How long the service waits between checks for worker results. The accept
/// loop also waits at most this long for a new local connection, so local
/// requests stay responsive while a remote call is in flight.
pub const WORKER_POLL: Duration = Duration::from_millis(10);

/// How long the service waits for a new local connection when no work is in
/// flight. A connection ends the wait at once; only a change hint can wait
/// this long.
pub const IDLE_POLL: Duration = Duration::from_millis(100);

/// Upper bound for one deferred remote command. A worker can spend one HTTP
/// timeout on the call plus one refresh round trip; a client that already gave
/// up is answered into a closed socket, which is harmless.
pub const WORKER_RESULT_TIMEOUT: Duration = Duration::from_secs(75);

/// How long one `history retrieve` starts new pages. With the last page it ends
/// before its caller gives up.
const RETRIEVE_TIME: Duration = Duration::from_secs(40);
/// The most text one `history retrieve` keeps in memory.
const MAX_RETRIEVE_BYTES: usize = 32 * 1024 * 1024;

/// How many times one hydration download resumes after a broken link before it
/// reports a retryable failure. Each attempt resumes from the bytes already
/// written to the cache temp file.
const MAX_DOWNLOAD_ATTEMPTS: u32 = 3;
const DOWNLOAD_RETRY_BACKOFF: Duration = Duration::from_millis(250);

/// The non-secret metadata a worker needs. It is copied from the journal row by
/// the service thread; a worker never reads the journal itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerIdentity {
    pub profile_id: String,
    pub name: String,
    pub origin: String,
    pub organisation_id: Option<String>,
    pub account_id: Option<String>,
    pub credential_ref: Option<String>,
}

impl WorkerIdentity {
    pub fn from_row(row: &ProfileRow) -> Self {
        Self {
            profile_id: row.profile_id.clone(),
            name: row.name.clone(),
            origin: row.origin.clone(),
            organisation_id: row.organisation_id.clone(),
            account_id: row.account_id.clone(),
            credential_ref: row.credential_ref.clone(),
        }
    }

    pub fn from_runtime(profile: &RuntimeProfile) -> Self {
        Self {
            profile_id: profile.profile_id.clone(),
            name: profile.name.clone(),
            origin: profile.origin.clone(),
            organisation_id: profile.organisation_id.clone(),
            account_id: profile.account_id.clone(),
            credential_ref: profile.credential_ref.clone(),
        }
    }
}

/// One provisioning row replayed from the journal by the service thread. The
/// operation ID and body are passed through unchanged so a crash between the
/// local insert and the server response stays idempotent.
#[derive(Debug, Clone)]
pub struct ReplayRequest {
    pub channel_id: String,
    pub body: Value,
}

/// Work handed to one profile worker.
#[derive(Debug)]
pub enum WorkerRequest {
    CreateChannel {
        body: Value,
    },
    JoinPreview {
        invite_id: String,
        secret: Zeroizing<String>,
    },
    Join {
        invite_id: String,
        secret: Zeroizing<String>,
        expected_organisation: Option<String>,
    },
    Reconcile {
        full: bool,
        replay: Vec<ReplayRequest>,
        known_remote_ids: Vec<String>,
    },
    FetchRoster {
        channel_id: String,
    },
    WebLink,
    Fleet(Value),
    ContentPolicy(Value),
    Decisions {
        channel_id: String,
        agent_id: String,
        body: Value,
    },
    RenameAgent {
        channel_id: String,
        agent_id: String,
        body: Value,
    },
    AssignAgent {
        channel_id: String,
        agent_id: String,
        body: Value,
    },
    PatchDevice {
        device_id: String,
        body: Value,
    },
    StartSession {
        channel_id: String,
        agent_id: String,
    },
    HeartbeatSession {
        channel_id: String,
        agent_id: String,
    },
    EndSession {
        channel_id: String,
    },
    PublishMessage {
        request: PublishRequest,
    },
    TaskMemory {
        channel_id: String,
        agent_id: String,
        action: TaskMemoryAction,
    },
    /// Reconcile queued and uncertain rows against the server receipt, replaying
    /// only consented rows that the server reports as never committed.
    QueueReconcile {
        entries: Vec<QueueReconcileEntry>,
    },
    FetchOperation {
        channel_id: String,
        agent_id: String,
        message_id: String,
        operation_id: String,
    },
    /// Read one account-keyed transfer or leave receipt for the operator
    /// terminal (F-038). Unlike `FetchOperation`, it accepts a mutation receipt
    /// that carries a kind and a result instead of a message ID.
    FetchReceipt {
        operation_id: String,
    },
    /// Grant one execution lease (F-033).
    Claim {
        channel_id: String,
        agent_id: String,
        message_id: String,
        operation_id: String,
        generation: i64,
    },
    /// Renew one active execution lease (F-033).
    RenewLease {
        channel_id: String,
        lease_id: String,
        session_id: String,
        fencing: i64,
        operation_id: String,
    },
    /// Release one execution lease (F-033).
    ReleaseLease {
        channel_id: String,
        lease_id: String,
        session_id: String,
        fencing: i64,
        operation_id: String,
    },
    /// Record one external-effect checkpoint (F-033).
    RecordEffect {
        channel_id: String,
        lease_id: String,
        session_id: String,
        fencing: i64,
        operation_id: String,
        effect_id: String,
        effect_ref: String,
        phase: String,
    },
    /// Resolve one uncertain external effect (F-033).
    ResolveEffect {
        channel_id: String,
        effect_id: String,
        operation_id: String,
        resolution: String,
        /// The agent that asks, when it is not the one that recorded the effect.
        agent_id: Option<String>,
    },
    /// Read the bounded coordination view (F-034).
    CoordinationRead {
        channel_id: String,
    },
    /// Request the vacant coordinator role (F-034).
    CoordinationRequest {
        channel_id: String,
        agent_id: String,
        operation_id: String,
    },
    /// Release the caller's coordinator role (F-034).
    CoordinationRelease {
        channel_id: String,
        agent_id: String,
        operation_id: String,
    },
    /// Acknowledge one notice receipt (F-034).
    CoordinationAcknowledge {
        channel_id: String,
        agent_id: String,
        event_id: String,
        operation_id: String,
    },
    /// Fill a vacant coordinator role by an admin grant (F-034).
    CoordinationGrant {
        channel_id: String,
        agent_id: String,
        target_agent_id: String,
        operation_id: String,
    },
    /// Change the per-channel vacant-role policy (F-034).
    CoordinationPolicy {
        channel_id: String,
        operation_id: String,
        self_request: i64,
    },
    /// One expiring transfer preview (F-035).
    TransitionPreview {
        channel_id: String,
        agent_id: String,
        body: Value,
    },
    /// Apply one preview: offer, request, accept, decline or cancel (F-035).
    TransitionApply {
        channel_id: String,
        agent_id: String,
        body: Value,
        operation_id: String,
    },
    /// Leave the caller's whole account from one channel (F-039).
    AccountLeave {
        channel_id: String,
        body: Value,
        operation_id: String,
    },
    /// Mint one lifecycle preview ticket (F-040).
    LifecyclePreview {
        channel_id: String,
        action: String,
    },
    /// Mint one server retention preview ticket (F-044).
    HistoryPreview {
        channel_id: String,
        body: Value,
    },
    /// Request one authorised server history trim (F-046).
    HistoryTrim {
        channel_id: String,
        body: Value,
        operation_id: String,
    },
    /// Cancel one trim job (F-046).
    HistoryCancel {
        job_id: String,
        body: Value,
        operation_id: String,
    },
    /// Grant, update or revoke one standing server policy (F-048).
    HistoryPolicy {
        channel_id: String,
        body: Value,
        operation_id: String,
    },
    /// Read one standing server policy and its on-demand estimate (F-048).
    HistoryPolicyStatus {
        channel_id: String,
    },
    /// Fetch one evicted thread's events for explicit retrieval (F-045).
    HistoryRetrieve {
        channel_id: String,
        thread_id: String,
        after_seq: i64,
    },
    /// Archive or restore one channel (F-040).
    LifecycleAction {
        channel_id: String,
        action: String,
        body: Value,
        operation_id: String,
    },
    /// Approve one purge ticket as a second administrator (F-043).
    PurgeApprove {
        channel_id: String,
        body: Value,
        operation_id: String,
    },
    /// Read one channel's lifecycle status (F-040).
    LifecycleStatus {
        channel_id: String,
    },
    /// Read one purge job's durable status (F-041).
    JobStatus {
        job_id: String,
    },
    /// Create one named duty (F-035).
    DutyCreate {
        channel_id: String,
        /// Also in the body. A lost answer is looked up by it.
        operation_id: String,
        body: Value,
    },
    /// Apply an operator override (F-035).
    CoordinatorOverride {
        channel_id: String,
        /// Also in the body. A lost answer is looked up by it.
        operation_id: String,
        body: Value,
    },
    /// Reserve one manifest entry on the server (F-029).
    ReserveUpload {
        channel_id: String,
        agent_id: String,
        operation_id: String,
        message_id: String,
        generation: i64,
        manifest_index: i64,
        name: String,
        size_bytes: u64,
        sha256: String,
    },
    /// Append one 1 MiB chunk to a reserved upload.
    UploadChunk {
        channel_id: String,
        agent_id: String,
        upload_id: String,
        offset: u64,
        manifest_index: u32,
        name: String,
        size_bytes: u64,
        bytes: Vec<u8>,
    },
    /// Repair a lost chunk response by reading the durable server offset.
    UploadStatus {
        channel_id: String,
        agent_id: String,
        upload_id: String,
    },
    /// Verify and commit one staged upload.
    CompleteUpload {
        channel_id: String,
        agent_id: String,
        upload_id: String,
    },
    #[allow(dead_code)] // F-030 cancels an abandoned hydration upload.
    CancelUpload {
        channel_id: String,
        agent_id: String,
        upload_id: String,
    },
    /// Stream one committed attachment into the private cache. The worker reads
    /// the network in bounded chunks and submits each one to the file pool; it
    /// never buffers the whole attachment (F-030).
    #[allow(dead_code)] // F-030 schedules the hydration download.
    DownloadAttachment {
        channel_id: String,
        remote_channel_id: String,
        message_id: String,
        attachment_index: i64,
        temp: std::path::PathBuf,
        final_path: std::path::PathBuf,
        quarantine_path: std::path::PathBuf,
        expected_size: u64,
        expected_sha256: String,
        offset: u64,
    },
    FetchEvents {
        channel_id: String,
        after_seq: i64,
    },
    FetchSnapshot {
        channel_id: String,
        snapshot_head: Option<i64>,
        after_seq: i64,
        generation: Option<i64>,
    },
    /// Read one channel's purge tombstone before any queue replay (F-042).
    FetchTombstone {
        channel_id: String,
    },
    /// Read one bounded retirement feed page before any replay or ingest
    /// (F-047). `after_message_id` continues a revision group split across pages.
    FetchRetirements {
        channel_id: String,
        after_revision: i64,
        after_message_id: Option<String>,
    },
    /// Open (or retry) the profile's hint socket. The worker keeps reconnecting
    /// itself after the first request, so the service sends this once.
    OpenStream,
    Logout,
}

/// Process-local stream notifications sent from a profile worker to the
/// service thread. The service thread, not the worker, schedules the journal
/// fetch for a hint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerEvent {
    Hint {
        profile_id: String,
        hint: ws::Hint,
    },
    Ready {
        profile_id: String,
        channels: Vec<ws::ReadyChannel>,
    },
    Stream {
        profile_id: String,
        /// Which sign-in it is about, as in `StreamAuth`.
        sign_in: u64,
        state: StreamState,
        backoff_ms: u64,
    },
    /// The socket's credential, grant or membership lapsed. The service pauses
    /// only this profile; the worker does not reconnect until re-login.
    StreamAuth {
        profile_id: String,
        /// Which sign-in it is about. The profile may have a newer one by now.
        sign_in: u64,
        error: String,
    },
    /// One bounded hydration progress update. It carries only IDs and an offset;
    /// no name, path or content ever leaves the worker.
    DownloadProgress {
        channel_id: String,
        message_id: String,
        attachment_index: i64,
        offset: u64,
    },
}

/// How long the worker waits for a job before servicing the socket. It keeps
/// local commands responsive while the blocking socket is polled.
pub const WORKER_SOCKET_POLL: Duration = Duration::from_millis(100);

/// The most frames read before the worker looks at its jobs again.
const MAX_FRAMES_PER_VISIT: usize = 256;

/// One committed server upload referenced by a publish (F-029).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentRef {
    pub upload_id: String,
    pub manifest_index: i64,
    pub name: String,
    pub size_bytes: u64,
    pub sha256: String,
}

pub enum TaskMemoryAction {
    PreparePublish,
    Publish(Value),
    RequestReview(Value),
    MutateReview {
        generation: i64,
        mutation: Box<crate::review::mutations::Mutation>,
        root: String,
    },
    ShowReview(crate::review_local::Query),
    ListReviews(Option<String>),
    Update {
        task_id: String,
        body: Value,
    },
    Manage {
        task_id: String,
        body: Value,
    },
    Read {
        task_id: Option<String>,
        after: i64,
        anchor: Option<(i64, String)>,
    },
}

fn task_restore_epoch(capabilities: &Value) -> Result<Value, WorkerFailure> {
    let epoch = match &capabilities["task_publication_epoch"] {
        Value::Null => return Err(WorkerFailure::Remote("unsupported".into())),
        Value::String(value) => {
            uuid::Uuid::parse_str(value).map_err(|_| WorkerFailure::InvalidResponse)?
        }
        _ => return Err(WorkerFailure::InvalidResponse),
    };
    Ok(serde_json::json!({"restore_epoch": epoch.to_string()}))
}

impl std::fmt::Debug for TaskMemoryAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::PreparePublish => "PreparePublish",
            Self::Publish(_) => "Publish",
            Self::RequestReview(_) => "RequestReview",
            Self::MutateReview { .. } => "MutateReview",
            Self::ShowReview(_) => "ShowReview",
            Self::ListReviews(_) => "ListReviews",
            Self::Update { .. } => "Update",
            Self::Manage { .. } => "Manage",
            Self::Read { .. } => "Read",
        })
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct TaskMemoryResponse(pub Value);

impl std::fmt::Debug for TaskMemoryResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TaskMemoryResponse")
    }
}

/// The exact validated body of one remote send, staged by the service thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishRequest {
    pub channel_id: String,
    pub agent_id: String,
    pub message_id: String,
    pub operation_id: String,
    pub generation: i64,
    pub kind: String,
    pub recipient: Option<String>,
    pub reply_to: Option<String>,
    pub subject: String,
    pub body: String,
    pub attachments: Vec<AttachmentRef>,
    /// Explicit evidence references of a resolution (F-030). Empty otherwise.
    pub evidence: Vec<crate::attachments::EvidenceRef>,
    /// The named execution lease of a reply (F-033). Both fields are present or
    /// absent together.
    pub lease_id: Option<String>,
    pub fencing: Option<i64>,
}

/// One queued or uncertain row handed to the worker for receipt reconciliation
/// and, only when consent and a complete stored payload allow it, one identical
/// replay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueReconcileEntry {
    /// The server channel and operation to look up. A receipt lookup never
    /// publishes.
    pub channel_id: String,
    pub operation_id: String,
    /// The sender and message the receipt must name. An operation ID alone does
    /// not say which message was delivered.
    pub agent_id: String,
    pub message_id: String,
    /// The conversation. What is younger waits while this one is unsettled.
    pub thread_id: String,
    /// The consent recorded on the row. A missing receipt fails a row without
    /// it instead of replaying (S4-R4).
    pub allow_queue: bool,
    /// The validated request to replay. `None` keeps the row receipt-only, so a
    /// missing or damaged payload, or a recorded S4-R3 barrier, can never
    /// publish default content.
    pub replay: Option<PublishRequest>,
}

/// The per-row result of a queue reconciliation. The service applies these on
/// the journal thread; the worker never writes the journal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueueOutcome {
    Accepted {
        operation_id: String,
        message_id: String,
        seq: i64,
        replayed: bool,
    },
    /// The receipt lookup returned 404 for a row without consent. It is failed
    /// `not_committed` and never replayed (S4-R4).
    NotCommitted { operation_id: String },
    /// The server refusal or the recorded server-observed state holds the row
    /// as a draft (S4-R3).
    Held {
        operation_id: String,
        channel_id: String,
        reason: String,
        /// The server answered `channel_not_open`, so the channel is archived
        /// and its remaining queue must be held locally (F-040).
        archived: bool,
    },
    /// A documented rejection that is not one of the four barrier reasons.
    Failed { operation_id: String, code: String },
    /// The outcome could not be settled; the row keeps its state for a later
    /// pass.
    Retry { operation_id: String },
    /// A replay request may have committed without a receipt.
    Uncertain { operation_id: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteCreated {
    pub channel_id: String,
    pub agent_id: String,
    pub agent_name: String,
    pub generation: i64,
    pub visible_from_seq: i64,
    pub replayed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemotePreview {
    pub origin: String,
    pub org_id: String,
    pub org_name: String,
    pub channel_id: String,
    pub channel_name: String,
    pub display_name: Option<String>,
    pub inviter_account_id: Option<String>,
    pub offered_agent: Option<String>,
    pub history_policy: Option<String>,
    pub visible_from_seq: i64,
    /// Servers before this field was added do not send it.
    pub expires_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteMembership {
    pub channel_id: String,
    pub name: String,
    pub agent_id: String,
    pub agent_name: String,
    pub generation: i64,
    pub visible_from_seq: i64,
    pub history_policy: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplayOutcome {
    Created {
        channel_id: String,
        remote: RemoteCreated,
    },
    Conflict {
        channel_id: String,
    },
    Failed {
        channel_id: String,
        error: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteChannelSummary {
    pub remote_channel_id: String,
    pub name: String,
    pub generation: i64,
    pub visible_from_seq: i64,
    /// The profile already has a local row for this remote channel.
    pub known: bool,
    /// The person's own agents, when the channel is not known locally.
    pub agents: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconcileOutcome {
    pub replay: Vec<ReplayOutcome>,
    pub channels: Vec<RemoteChannelSummary>,
}

/// One raw page response. The body is kept as JSON text so the outcome stays
/// comparable in tests; the service parses it on the journal thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemotePage {
    pub status: u16,
    pub body: String,
    /// The server's `Retry-After` for a 429/503 poll response, in seconds.
    pub retry_after: Option<u64>,
}

/// The verified-or-quarantined result of one hydration download. The cache
/// writer runs on the file pool, so the worker only reports the outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DownloadOutcome {
    Verified {
        size_bytes: u64,
        sha256: String,
        path: std::path::PathBuf,
    },
    Corrupt {
        error: String,
        path: Option<std::path::PathBuf>,
    },
    /// A transport failure that survived the retries. The row is left corrupt
    /// with a recorded error, never verified.
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerOutcome {
    Created(RemoteCreated),
    Preview(RemotePreview),
    Joined(RemoteMembership),
    Reconciled(ReconcileOutcome),
    Roster(Value),
    WebLink(String),
    Fleet(Value),
    ContentPolicy(Value),
    Renamed(Value),
    Assigned(Value),
    DevicePatched(Value),
    SessionActive,
    SessionEnded,
    TaskMemory(TaskMemoryResponse),
    MessagePublished {
        message_id: String,
        seq: i64,
        replayed: bool,
    },
    QueueReconciled {
        outcomes: Vec<QueueOutcome>,
        /// When the rows that this pass left alone want the next one.
        again: Option<Duration>,
    },
    OperationFound {
        channel_id: String,
        message_id: String,
        seq: i64,
    },
    OperationMissing,
    ClaimGranted {
        lease_id: String,
        fencing: i64,
        expires_at: String,
        session_id: String,
        replayed: bool,
        existing: bool,
    },
    LeaseRenewed {
        expires_at: String,
    },
    LeaseReleased {
        state: String,
    },
    EffectRecorded {
        phase: String,
        recorded_at: String,
    },
    EffectResolved {
        resolution: String,
        resolved_at: String,
    },
    /// The bounded coordination view (F-034).
    Coordination(Value),
    /// One committed coordinator mutation (F-034).
    CoordinatorTransition(Value),
    /// One expiring transfer preview (F-035).
    TransitionPreview(Value),
    /// One applied transfer preview (F-035).
    TransitionApplied(Value),
    /// One committed account leave (F-039).
    AccountLeft(Value),
    /// One lifecycle preview ticket (F-040).
    LifecyclePreview(Value),
    /// One server retention preview (F-044).
    HistoryPreview(Value),
    /// One committed server history trim request (F-046).
    HistoryTrimmed(Value),
    /// One cancelled trim job (F-046).
    HistoryCancelled(Value),
    /// One committed server policy change (F-048).
    HistoryPolicy(Value),
    /// One server policy status read (F-048).
    HistoryPolicyStatus(Value),
    /// One explicit retrieval page set (F-045).
    HistoryRetrieved(Value),
    /// One committed archive, restore or purge request (F-040, F-043).
    LifecycleAction(Value),
    /// One approved purge ticket (F-043).
    PurgeApproved(Value),
    /// One lifecycle status read (F-040).
    LifecycleStatus(Value),
    /// One purge job status read (F-041).
    JobStatus(Value),
    /// One tombstone probe result (F-042). The page status distinguishes a
    /// confirmed tombstone (200), a uniform 404 and an inconclusive answer.
    Tombstone {
        channel_id: String,
        page: RemotePage,
    },
    /// One retirement feed page result (F-047).
    Retirements {
        channel_id: String,
        page: RemotePage,
    },
    /// One transfer or leave receipt read by the operator terminal (F-038).
    Receipt(Value),
    /// One created duty (F-035).
    DutyCreated(Value),
    /// One applied operator override (F-035).
    CoordinatorOverridden(Value),
    /// One committed server upload referenced by a publish (F-029).
    UploadReserved {
        upload_id: String,
        offset: u64,
        expires_at: Option<String>,
    },
    ChunkAccepted {
        upload_id: String,
        offset: u64,
    },
    UploadStatus {
        upload_id: String,
        offset: u64,
        state: String,
        size_bytes: u64,
        sha256: String,
        expires_at: Option<String>,
    },
    UploadCompleted {
        upload_id: String,
        blob_id: String,
        size_bytes: u64,
        sha256: String,
    },
    UploadCancelled,
    AttachmentDownloaded {
        channel_id: String,
        message_id: String,
        attachment_index: i64,
        outcome: DownloadOutcome,
    },
    EventsPage {
        channel_id: String,
        page: RemotePage,
    },
    SnapshotPage {
        channel_id: String,
        page: RemotePage,
    },
    LoggedOut,
    Failed(WorkerFailure),
    Panicked,
}

/// The content-free details a lifecycle refusal carries (F-043). The server
/// sends only a state word, an expiry timestamp or a phase; never a body,
/// subject, path or token.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ErrorDetails {
    pub violation: Option<crate::content_guard::Violation>,
    pub lock: Option<(String, i64, bool)>,
    pub reason: Option<String>,
    pub earliest_purge_at: Option<String>,
    pub phase: Option<String>,
    pub job_id: Option<String>,
    /// Where the person approves this deletion.
    pub approval_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerFailure {
    /// A transport failure; retryable.
    Unavailable,
    /// The server rejected the credential after a refresh attempt.
    ReauthRequired,
    /// The credential store is locked or unavailable.
    Locked,
    /// No refresh secret is stored for the profile.
    MissingSecret,
    /// The server refused, mapped by the service to the documented exit code.
    Remote(Refusal),
    /// The server response could not be parsed.
    InvalidResponse,
    /// The invitation belongs to another organisation than the profile.
    OrgMismatch,
    /// The send may have committed but no receipt or replay confirmed it.
    Uncertain,
    /// The server revoked the device grant. A queued write is held rather than
    /// retried (S4-R3).
    GrantRevoked,
}

/// An error code of the server, which reads like its text, with content-free
/// details if it sent any (F-043).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub code: String,
    pub details: Option<Box<ErrorDetails>>,
}

impl Refusal {
    pub fn as_str(&self) -> &str {
        &self.code
    }
}

impl std::ops::Deref for Refusal {
    type Target = str;

    fn deref(&self) -> &str {
        &self.code
    }
}

impl From<&str> for Refusal {
    fn from(code: &str) -> Self {
        Self {
            code: code.to_owned(),
            details: None,
        }
    }
}

impl PartialEq<str> for Refusal {
    fn eq(&self, code: &str) -> bool {
        self.code == code
    }
}

impl PartialEq<&str> for Refusal {
    fn eq(&self, code: &&str) -> bool {
        self.code == *code
    }
}

impl WorkerFailure {
    /// The server does not know the channel, or no longer for this person.
    pub fn is_not_found(&self) -> bool {
        matches!(self, Self::Remote(code) if code == "not_found")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerStatus {
    Connected,
    Offline {
        error: String,
    },
    ReauthRequired {
        error: String,
    },
    Locked,
    /// The worker job made no remote call (e.g. an empty incremental reconcile),
    /// so the profile's observed state and last_sync must not change.
    Unchanged,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerReport {
    pub outcome: WorkerOutcome,
    pub status: WorkerStatus,
    pub last_sync: Option<String>,
}

impl WorkerReport {
    fn failed(failure: WorkerFailure) -> Self {
        let status = status_for(&failure);
        Self {
            outcome: WorkerOutcome::Failed(failure),
            status,
            last_sync: None,
        }
    }

    fn panicked() -> Self {
        Self {
            outcome: WorkerOutcome::Panicked,
            status: WorkerStatus::ReauthRequired {
                error: "worker_panic".to_owned(),
            },
            last_sync: None,
        }
    }
}

fn status_for(failure: &WorkerFailure) -> WorkerStatus {
    match failure {
        WorkerFailure::Unavailable => WorkerStatus::Offline {
            error: "remote_unavailable".to_owned(),
        },
        WorkerFailure::ReauthRequired => WorkerStatus::ReauthRequired {
            error: "invalid_token".to_owned(),
        },
        WorkerFailure::MissingSecret => WorkerStatus::ReauthRequired {
            error: "credential_not_found".to_owned(),
        },
        WorkerFailure::GrantRevoked => WorkerStatus::ReauthRequired {
            error: "device_revoked".to_owned(),
        },
        WorkerFailure::Locked => WorkerStatus::Locked,
        WorkerFailure::Uncertain => WorkerStatus::Offline {
            error: "remote_unavailable".to_owned(),
        },
        WorkerFailure::Remote(_) | WorkerFailure::InvalidResponse | WorkerFailure::OrgMismatch => {
            WorkerStatus::Connected
        }
    }
}

/// Profile auth/connection status to attach when an ambiguous publish or
/// mutation recovery must still report `WorkerFailure::Uncertain` (S4-R1)
/// while propagating auth loss or device revocation for S4-R3 holding
/// (SC51-001).
fn uncertain_status(cause: &WorkerFailure) -> WorkerStatus {
    match cause {
        WorkerFailure::GrantRevoked
        | WorkerFailure::ReauthRequired
        | WorkerFailure::MissingSecret
        | WorkerFailure::Locked => status_for(cause),
        _ => WorkerStatus::Offline {
            error: "remote_unavailable".to_owned(),
        },
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ReportedFailure {
    failure: WorkerFailure,
    status: WorkerStatus,
}

impl ReportedFailure {
    fn from_failure(failure: WorkerFailure) -> Self {
        let status = status_for(&failure);
        Self { failure, status }
    }

    fn uncertain_from(cause: &WorkerFailure) -> Self {
        Self {
            failure: WorkerFailure::Uncertain,
            status: uncertain_status(cause),
        }
    }

    fn into_report(self) -> WorkerReport {
        WorkerReport {
            outcome: WorkerOutcome::Failed(self.failure),
            status: self.status,
            last_sync: None,
        }
    }
}

impl From<WorkerFailure> for ReportedFailure {
    fn from(failure: WorkerFailure) -> Self {
        Self::from_failure(failure)
    }
}

struct TokenCache {
    access_token: Option<Zeroizing<String>>,
    /// The token this thread last saw refused, so it is not taken again.
    refused: Option<Zeroizing<String>>,
    /// The token comes from a renewal by this thread. One that another thread
    /// renewed may have run out since.
    renewed: bool,
    shared: SharedToken,
}

/// The sign-in shared by the threads of one worker.
struct SignIn {
    /// Tells this sign-in from an earlier one of the same profile.
    number: u64,
    /// The newest access token. A renewal holds this lock from reading the
    /// stored secret to storing its successor: each secret works once, and
    /// using one twice signs the computer out.
    token: Mutex<Option<Zeroizing<String>>>,
    /// The worker was stopped. The stored secret may belong to a newer sign-in
    /// by now, so its threads must neither use nor replace it. Held only around
    /// one access to the credential store, never during a request.
    ended: Mutex<bool>,
}

type SharedToken = Arc<SignIn>;

impl SignIn {
    fn next_number() -> u64 {
        static LAST: AtomicU64 = AtomicU64::new(0);
        LAST.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn new(token: Option<Zeroizing<String>>) -> SharedToken {
        Arc::new(Self {
            number: Self::next_number(),
            token: Mutex::new(token),
            ended: Mutex::new(false),
        })
    }

    fn end(&self) {
        *self.ended.lock().unwrap_or_else(PoisonError::into_inner) = true;
    }

    /// Use the credential store, unless the worker was stopped.
    fn while_current<T>(&self, access: impl FnOnce() -> T) -> Result<T, WorkerFailure> {
        let ended = self.ended.lock().unwrap_or_else(PoisonError::into_inner);
        if *ended {
            return Err(WorkerFailure::Unavailable);
        }
        Ok(access())
    }
}

impl TokenCache {
    fn new(access_token: Option<Zeroizing<String>>, shared: SharedToken) -> Self {
        Self {
            access_token,
            refused: None,
            renewed: false,
            shared,
        }
    }

    /// The server refused this token or closed the stream over it.
    fn forget(&mut self) {
        if let Some(token) = self.access_token.take() {
            self.refused = Some(token);
        }
    }
}

/// One cached server agent session. Sessions live only in worker memory and are
/// recreated after a restart; the journal never stores them.
#[derive(Debug, Clone)]
struct CachedSession {
    session_id: String,
    /// By the wall clock: the other one stands still while a laptop sleeps.
    last_seen: SystemTime,
}

impl CachedSession {
    /// Whether the server heard this session lately. A clock that was set back
    /// cannot tell, so the session is renewed.
    fn is_fresh(&self, now: SystemTime) -> bool {
        now.duration_since(self.last_seen)
            .is_ok_and(|age| age < SESSION_RENEW_AFTER)
    }
}

/// Shared by the threads of a profile. The server keeps one session per agent
/// and computer, so a second record would end the session of the first.
#[derive(Default, Clone)]
struct SessionCache {
    /// Held while a session is checked or started, so that only one thread does.
    starting: Arc<Mutex<()>>,
    /// One cached session per (remote channel, agent). Two local agents of the
    /// same profile in one remote channel keep independent sessions, and a
    /// session for another agent is never silently replaced.
    sessions: Arc<Mutex<HashMap<(String, String), CachedSession>>>,
}

impl SessionCache {
    fn known(&self) -> std::sync::MutexGuard<'_, HashMap<(String, String), CachedSession>> {
        self.sessions.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn session_key(channel_id: &str, agent_id: &str) -> (String, String) {
    (channel_id.to_owned(), agent_id.to_owned())
}

/// A worker thread and the channel used to hand it work.
struct WorkerHandle {
    identity: WorkerIdentity,
    sender: Sender<WorkerJob>,
    /// Downloads have a thread of their own. One may take minutes, and new
    /// messages and other commands must not wait for it.
    downloads: Sender<WorkerJob>,
    /// So have uploads: the server may check a large file for minutes.
    uploads: Sender<WorkerJob>,
    /// Reading a long conversation back takes many requests.
    histories: Sender<WorkerJob>,
    sign_in: SharedToken,
}

impl Drop for WorkerHandle {
    /// The threads may still be busy with a request, and finish on their own.
    fn drop(&mut self) {
        self.sign_in.end();
    }
}

impl WorkerHandle {
    fn queue(&self, request: &WorkerRequest) -> &Sender<WorkerJob> {
        match request {
            WorkerRequest::DownloadAttachment { .. } => &self.downloads,
            WorkerRequest::ReserveUpload { .. }
            | WorkerRequest::UploadChunk { .. }
            | WorkerRequest::UploadStatus { .. }
            | WorkerRequest::CompleteUpload { .. }
            | WorkerRequest::CancelUpload { .. } => &self.uploads,
            WorkerRequest::HistoryRetrieve { .. } => &self.histories,
            _ => &self.sender,
        }
    }
}

struct WorkerJob {
    request: WorkerRequest,
    reply: Sender<WorkerReport>,
    since: Instant,
}

impl WorkerJob {
    fn new(request: WorkerRequest, reply: Sender<WorkerReport>) -> Self {
        Self {
            request,
            reply,
            since: Instant::now(),
        }
    }

    /// A read that the service asks for by itself, and by now asks for again.
    /// While a server hangs, these would pile up in front of everything else.
    fn is_overdue(&self) -> bool {
        self.since.elapsed() >= WORKER_RESULT_TIMEOUT
            && matches!(
                self.request,
                WorkerRequest::HeartbeatSession { .. }
                    | WorkerRequest::FetchEvents { .. }
                    | WorkerRequest::FetchSnapshot { .. }
                    | WorkerRequest::FetchTombstone { .. }
                    | WorkerRequest::FetchRetirements { .. }
            )
    }
}

/// One worker per signed-in profile. The registry lives on the service thread.
/// A profile, and whether its secret could be read.
pub type StoredSecret = (String, Result<(), CredentialError>);

/// A submitted worker request's reply handle tagged with the submitting
/// worker's sign-in generation so stale reports from a stopped or superseded
/// sign-in can never corrupt a newer sign-in or unlocked profile (LC41D-001 /
/// LC41-001 / SC41-002).
#[derive(Debug)]
pub struct WorkerReply {
    receiver: Receiver<WorkerReport>,
    sign_in: u64,
}

impl WorkerReply {
    pub fn try_recv(&self) -> Result<WorkerReport, mpsc::TryRecvError> {
        self.receiver.try_recv()
    }

    pub fn sign_in(&self) -> u64 {
        self.sign_in
    }

    #[cfg(test)]
    pub fn from_receiver(receiver: Receiver<WorkerReport>, sign_in: u64) -> Self {
        Self { receiver, sign_in }
    }
}

pub struct WorkerRegistry {
    store: Arc<dyn CredentialStore>,
    auth_http: Arc<dyn AuthHttp>,
    remote: Arc<dyn RemoteApi>,
    stream: Arc<dyn StreamClient>,
    events: Sender<WorkerEvent>,
    /// The shared F-028 file pool. The download cache writer runs here, never on
    /// the service thread and never on the profile worker (S5-R3).
    files: Arc<crate::file_io::FilePool>,
    workers: HashMap<String, WorkerHandle>,
    /// Monotonic latest sign-in generation per profile, advanced on `ensure`
    /// and on `stop`/`stop_all` so `has_newer` stays true even before a
    /// replacement worker is spawned (LC41D-001 / LC41-001 / SC41-002).
    latest_sign_in: HashMap<String, u64>,
}

impl WorkerRegistry {
    pub fn new(
        store: Arc<dyn CredentialStore>,
        auth_http: Arc<dyn AuthHttp>,
        remote: Arc<dyn RemoteApi>,
        stream: Arc<dyn StreamClient>,
        files: Arc<crate::file_io::FilePool>,
        events: Sender<WorkerEvent>,
    ) -> Self {
        Self {
            store,
            auth_http,
            remote,
            stream,
            events,
            files,
            workers: HashMap::new(),
            latest_sign_in: HashMap::new(),
        }
    }

    /// Read the secrets of these profiles, given with their credential
    /// references, and tell only which could be read. A credential store may
    /// wait for a person, so this has its own thread.
    pub fn read_secrets(
        &self,
        wanted: Vec<(String, String)>,
    ) -> Option<Receiver<Vec<StoredSecret>>> {
        let (sender, receiver) = mpsc::channel();
        let store = Arc::clone(&self.store);
        thread::Builder::new()
            .name("credential-store".into())
            .spawn(move || {
                let found = wanted
                    .into_iter()
                    .map(|(profile_id, reference)| {
                        let state = store.load(&reference).map(|_| ());
                        (profile_id, state)
                    })
                    .collect();
                let _ = sender.send(found);
            })
            .ok()?;
        Some(receiver)
    }

    /// Start the profile's worker if it is not running. `initial_token` is the
    /// short-lived access token from a fresh login; restored profiles start
    /// without one and refresh on the first job. Returns false when the thread
    /// could not be started.
    pub fn ensure(&mut self, identity: WorkerIdentity, initial_token: Option<String>) -> bool {
        if self.workers.contains_key(&identity.profile_id) {
            return true;
        }
        let (sender, receiver) = mpsc::channel::<WorkerJob>();
        let store = Arc::clone(&self.store);
        let auth_http = Arc::clone(&self.auth_http);
        let remote = Arc::clone(&self.remote);
        let stream = Arc::clone(&self.stream);
        let files = Arc::clone(&self.files);
        let events = self.events.clone();
        let worker_identity = identity.clone();
        let name = identity.name.clone();
        let initial_token = initial_token.map(Zeroizing::new);
        let shared = SignIn::new(initial_token.clone());
        let sign_in = Arc::clone(&shared);
        let sessions = SessionCache::default();
        let transfers = |kind| self.start_transfers(kind, &identity, &shared, &sessions);
        let (Some(downloads), Some(uploads), Some(histories)) = (
            transfers("downloads"),
            transfers("uploads"),
            transfers("histories"),
        ) else {
            return false;
        };
        let spawned = thread::Builder::new()
            .name(format!("postquay-profile-{name}"))
            .spawn(move || {
                run_worker(
                    worker_identity,
                    store,
                    auth_http,
                    remote,
                    stream,
                    files,
                    events,
                    initial_token,
                    shared,
                    sessions,
                    receiver,
                );
            });
        if spawned.is_err() {
            return false;
        }
        let sign_in_number = sign_in.number;
        self.latest_sign_in
            .insert(identity.profile_id.clone(), sign_in_number);
        self.workers.insert(
            identity.profile_id.clone(),
            WorkerHandle {
                identity,
                sender,
                downloads,
                uploads,
                histories,
                sign_in,
            },
        );
        true
    }

    /// A thread for the profile's slow transfers. It ends when its queue is dropped.
    fn start_transfers(
        &self,
        kind: &str,
        identity: &WorkerIdentity,
        shared: &SharedToken,
        sessions: &SessionCache,
    ) -> Option<Sender<WorkerJob>> {
        let (sender, receiver) = mpsc::channel::<WorkerJob>();
        let store = Arc::clone(&self.store);
        let auth_http = Arc::clone(&self.auth_http);
        let remote = Arc::clone(&self.remote);
        let files = Arc::clone(&self.files);
        let events = self.events.clone();
        let identity = identity.clone();
        let shared = Arc::clone(shared);
        let mut sessions = sessions.clone();
        thread::Builder::new()
            .name(format!("postquay-{kind}-{}", identity.name))
            .spawn(move || {
                let mut cache = TokenCache::new(None, shared);
                for WorkerJob { request, reply, .. } in receiver {
                    let report = guard(|| {
                        run_job(
                            &mut cache,
                            &mut sessions,
                            &identity,
                            store.as_ref(),
                            auth_http.as_ref(),
                            remote.as_ref(),
                            files.as_ref(),
                            &events,
                            request,
                        )
                    });
                    let _ = reply.send(report.unwrap_or_else(WorkerReport::panicked));
                }
            })
            .ok()?;
        Some(sender)
    }

    /// Hand one request to the profile's worker and return the tagged reply
    /// handle. A worker that died outside the per-job panic guard is replaced
    /// once.
    pub fn submit(&mut self, profile_id: &str, request: WorkerRequest) -> Option<WorkerReply> {
        let (reply, receiver) = mpsc::channel();
        let job = WorkerJob::new(request, reply);
        let (identity, sign_in) = {
            let handle = self.workers.get(profile_id)?;
            (handle.identity.clone(), handle.sign_in.number)
        };
        let handle = self.workers.get(profile_id)?;
        match handle.queue(&job.request).send(job) {
            Ok(()) => Some(WorkerReply { receiver, sign_in }),
            Err(mpsc::SendError(job)) => {
                // The thread exited outside the panic guard. Replace it and
                // retry once; the job keeps its persisted operation ID.
                self.workers.remove(profile_id);
                if !self.ensure(identity, None) {
                    return None;
                }
                let handle = self.workers.get(profile_id)?;
                let sign_in = handle.sign_in.number;
                handle.queue(&job.request).send(job).ok()?;
                Some(WorkerReply { receiver, sign_in })
            }
        }
    }

    /// Ask one profile's worker to open its hint socket. The worker owns every
    /// network call and reconnects itself with capped backoff; the service only
    /// schedules the first attempt.
    pub fn start_stream(&mut self, profile_id: &str) -> bool {
        let Some(handle) = self.workers.get(profile_id) else {
            return false;
        };
        let (reply, _receiver) = mpsc::channel();
        handle
            .sender
            .send(WorkerJob::new(WorkerRequest::OpenStream, reply))
            .is_ok()
    }

    /// Current worker sign-in generation for a profile, if any worker has been
    /// started or stopped for it.
    #[cfg(test)]
    pub fn current_sign_in(&self, profile_id: &str) -> Option<u64> {
        self.latest_sign_in.get(profile_id).copied()
    }

    /// Whether the profile has signed in again or stopped its worker since
    /// `sign_in` (LC41D-001 / LC41-001 / SC41-002).
    pub fn has_newer(&self, profile_id: &str, sign_in: u64) -> bool {
        self.latest_sign_in
            .get(profile_id)
            .is_some_and(|latest| *latest > sign_in)
    }

    /// Stop one profile's worker. The current network call, if any, finishes
    /// before the thread exits; the caller never blocks on it. Afterwards the
    /// Stop a profile's worker AND advance `latest_sign_in` so in-flight
    /// replies from the replaced sign-in can never overwrite the new sign-in,
    /// unlock, or logout state (LC41D-001).
    pub fn stop(&mut self, profile_id: &str) {
        self.workers.remove(profile_id);
        self.latest_sign_in
            .insert(profile_id.to_owned(), SignIn::next_number());
    }

    /// Stop the current worker without superseding its sign-in generation, so
    /// sibling HTTP/upload/hydration replies from the same sign-in (such as an
    /// authoritative `device_revoked` racing a non-revocation `StreamAuth`)
    /// remain eligible to escalate the profile to revoked (LC42-003 / LC42D-003).
    pub fn stop_current(&mut self, profile_id: &str) {
        self.workers.remove(profile_id);
    }

    pub fn stop_all(&mut self) {
        let keys: Vec<String> = self
            .workers
            .keys()
            .chain(self.latest_sign_in.keys())
            .cloned()
            .collect();
        self.workers.clear();
        for profile_id in keys {
            self.latest_sign_in
                .insert(profile_id, SignIn::next_number());
        }
    }

    pub fn running_sign_in(&self, profile_id: &str) -> Option<u64> {
        self.workers
            .get(profile_id)
            .map(|handle| handle.sign_in.number)
    }

    pub fn is_running_sign_in(&self, profile_id: &str, sign_in: u64) -> bool {
        self.running_sign_in(profile_id) == Some(sign_in)
    }

    #[cfg(test)]
    pub fn is_running(&self, profile_id: &str) -> bool {
        self.workers.contains_key(profile_id)
    }
}

#[allow(clippy::too_many_arguments)] // The worker state is explicit for testability.
fn run_worker(
    identity: WorkerIdentity,
    store: Arc<dyn CredentialStore>,
    auth_http: Arc<dyn AuthHttp>,
    remote: Arc<dyn RemoteApi>,
    stream_client: Arc<dyn StreamClient>,
    files: Arc<crate::file_io::FilePool>,
    events: Sender<WorkerEvent>,
    initial_token: Option<Zeroizing<String>>,
    shared: SharedToken,
    mut sessions: SessionCache,
    receiver: Receiver<WorkerJob>,
) {
    let mut cache = TokenCache::new(initial_token, shared);
    let mut stream: Option<Box<dyn StreamTransport>> = None;
    let mut backoff = ws::StreamBackoff::new(Instant::now());
    let mut last_ping = Instant::now();
    // Only the daemon can enable a stream for this sign-in. A lapsed
    // credential then pauses the stream until a replacement worker starts.
    let mut stream_requested = false;
    let mut paused = false;
    let mut serviced = Instant::now();

    loop {
        match receiver.recv_timeout(WORKER_SOCKET_POLL) {
            Ok(job) => {
                if !matches!(job.request, WorkerRequest::OpenStream) && job.is_overdue() {
                    // Without an answer the service would take the worker for
                    // broken, and the sign-in with it.
                    let _ = job
                        .reply
                        .send(WorkerReport::failed(WorkerFailure::Unavailable));
                    continue;
                }
                let WorkerJob { request, reply, .. } = job;
                if matches!(request, WorkerRequest::OpenStream) {
                    if !stream_requested {
                        stream_requested = true;
                        let now = Instant::now();
                        match try_open_stream(
                            &mut cache,
                            &identity,
                            store.as_ref(),
                            remote.as_ref(),
                            stream_client.as_ref(),
                            &events,
                            &mut backoff,
                            now,
                        ) {
                            StreamOpen::Open(transport) => {
                                stream = Some(transport);
                                last_ping = now;
                            }
                            StreamOpen::Paused => paused = true,
                            StreamOpen::Retry => {}
                        }
                    }
                    let _ = reply.send(WorkerReport {
                        outcome: WorkerOutcome::SessionActive,
                        status: WorkerStatus::Connected,
                        last_sync: None,
                    });
                    continue;
                }
                let report = match catch_unwind(AssertUnwindSafe(|| {
                    run_job(
                        &mut cache,
                        &mut sessions,
                        &identity,
                        store.as_ref(),
                        auth_http.as_ref(),
                        remote.as_ref(),
                        files.as_ref(),
                        &events,
                        request,
                    )
                })) {
                    Ok(report) => report,
                    Err(_) => WorkerReport::panicked(),
                };
                let _ = reply.send(report);
                // A long run of jobs, such as a large upload, must not keep
                // the socket waiting: change hints and pings stay on time.
                if serviced.elapsed() < WORKER_SOCKET_POLL {
                    continue;
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        let now = Instant::now();
        serviced = now;
        if stream_requested && stream.is_none() && !paused && backoff.ready(now) {
            match try_open_stream(
                &mut cache,
                &identity,
                store.as_ref(),
                remote.as_ref(),
                stream_client.as_ref(),
                &events,
                &mut backoff,
                now,
            ) {
                StreamOpen::Open(transport) => {
                    stream = Some(transport);
                    last_ping = now;
                }
                StreamOpen::Paused => paused = true,
                StreamOpen::Retry => {}
            }
        }

        // Take every waiting frame. One frame per visit would leave a burst of
        // hints to be fetched long after the messages they announce.
        for _ in 0..MAX_FRAMES_PER_VISIT {
            // A panic in frame handling is contained: drop the socket and
            // schedule a reconnect instead of killing the worker thread.
            let polled = match stream.as_mut() {
                Some(transport) => match guard(|| transport.poll()) {
                    Some(Ok(Some(ws::StreamFrame::Ready(channels)))) => {
                        PollOutcome::Ready(channels)
                    }
                    Some(Ok(Some(ws::StreamFrame::Hint(hint)))) => PollOutcome::Hint(hint),
                    Some(Ok(None)) => PollOutcome::Idle,
                    Some(Err(error)) => PollOutcome::Failed(error),
                    None => PollOutcome::Panicked,
                },
                None => PollOutcome::Idle,
            };
            match polled {
                PollOutcome::Ready(channels) => {
                    let _ = events.send(WorkerEvent::Ready {
                        profile_id: identity.profile_id.clone(),
                        channels,
                    });
                }
                PollOutcome::Hint(hint) => {
                    let _ = events.send(WorkerEvent::Hint {
                        profile_id: identity.profile_id.clone(),
                        hint,
                    });
                }
                PollOutcome::Idle => break,
                PollOutcome::Failed(error) => {
                    drop_stream(&mut stream);
                    match error.failure {
                        ws::StreamFailure::Auth { code } => {
                            paused = true;
                            note_stream_auth(&events, &identity, &cache, code);
                        }
                        ws::StreamFailure::TokenExpired => {
                            // The server closed because the access token
                            // reached its own expiry. This is not a lapse:
                            // clear the cached token so the next open
                            // refreshes it, retry at the first rung and keep
                            // the profile running. A failed refresh pauses
                            // through the Auth path on the next attempt.
                            cache.forget();
                            backoff.reconnect_now(now);
                            let _ = events.send(WorkerEvent::Stream {
                                profile_id: identity.profile_id.clone(),
                                sign_in: cache.shared.number,
                                state: StreamState::Reconnecting,
                                backoff_ms: 0,
                            });
                        }
                        ws::StreamFailure::Transport => {
                            note_stream_retry(
                                &events,
                                &identity,
                                &cache,
                                &mut backoff,
                                now,
                                error.retry_after,
                            );
                        }
                    }
                    break;
                }
                PollOutcome::Panicked => {
                    drop_stream(&mut stream);
                    note_stream_retry(&events, &identity, &cache, &mut backoff, now, None);
                    break;
                }
            }
        }

        let mut lost = false;
        if let Some(transport) = stream.as_mut() {
            if now.saturating_duration_since(last_ping) >= ws::PING_INTERVAL {
                let pong = guard(|| transport.ping());
                last_ping = now;
                if !matches!(pong, Some(Ok(()))) {
                    lost = true;
                }
            }
            if !lost && now.saturating_duration_since(transport.last_activity()) >= ws::DEAD_AFTER {
                lost = true;
            }
        }
        if lost {
            drop_stream(&mut stream);
            note_stream_retry(&events, &identity, &cache, &mut backoff, now, None);
        } else if stream.is_some() {
            backoff.note_healthy(now);
        }
    }
}

/// The outcome of one attempt to open the profile's hint socket.
enum StreamOpen {
    Open(Box<dyn StreamTransport>),
    /// The credential, grant or membership lapsed; stop reconnecting.
    Paused,
    /// A transient failure; the backoff already holds the next attempt.
    Retry,
}

/// The outcome of one non-blocking socket read.
enum PollOutcome {
    Ready(Vec<ws::ReadyChannel>),
    Hint(ws::Hint),
    Idle,
    Failed(ws::StreamError),
    Panicked,
}

/// Contain a panic in socket work so it cannot kill the worker thread.
fn guard<T>(action: impl FnOnce() -> T) -> Option<T> {
    catch_unwind(AssertUnwindSafe(action)).ok()
}

/// Drop a socket after a best-effort close, containing a panic in `close`.
fn drop_stream(stream: &mut Option<Box<dyn StreamTransport>>) {
    if let Some(mut transport) = stream.take() {
        let _ = guard(|| transport.close());
    }
}

/// One bounded connect attempt with its process-local stream event. A panic is
/// contained and treated as a transient failure.
#[allow(clippy::too_many_arguments)] // The worker state is explicit for testability.
fn try_open_stream(
    cache: &mut TokenCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    stream_client: &dyn StreamClient,
    events: &Sender<WorkerEvent>,
    backoff: &mut ws::StreamBackoff,
    now: Instant,
) -> StreamOpen {
    match guard(|| open_stream(cache, identity, store, remote, stream_client)) {
        Some(Ok(transport)) => {
            backoff.connected(now);
            let _ = events.send(WorkerEvent::Stream {
                profile_id: identity.profile_id.clone(),
                sign_in: cache.shared.number,
                state: StreamState::Connected,
                backoff_ms: 0,
            });
            StreamOpen::Open(transport)
        }
        Some(Err(error)) => match error.failure {
            ws::StreamFailure::Auth { code } => {
                note_stream_auth(events, identity, cache, code);
                StreamOpen::Paused
            }
            ws::StreamFailure::TokenExpired => {
                // A 4001 seen at the upgrade still means the cached token
                // expired: refresh on the next attempt at the first rung.
                cache.forget();
                backoff.reconnect_now(now);
                let _ = events.send(WorkerEvent::Stream {
                    profile_id: identity.profile_id.clone(),
                    sign_in: cache.shared.number,
                    state: StreamState::Reconnecting,
                    backoff_ms: 0,
                });
                StreamOpen::Retry
            }
            ws::StreamFailure::Transport => {
                note_stream_retry(events, identity, cache, backoff, now, error.retry_after);
                StreamOpen::Retry
            }
        },
        None => {
            note_stream_retry(events, identity, cache, backoff, now, None);
            StreamOpen::Retry
        }
    }
}

fn note_stream_auth(
    events: &Sender<WorkerEvent>,
    identity: &WorkerIdentity,
    cache: &TokenCache,
    code: &'static str,
) {
    let _ = events.send(WorkerEvent::StreamAuth {
        profile_id: identity.profile_id.clone(),
        sign_in: cache.shared.number,
        error: code.to_owned(),
    });
    // The socket is down; the polling fallback and the profile pause follow.
    let _ = events.send(WorkerEvent::Stream {
        profile_id: identity.profile_id.clone(),
        sign_in: cache.shared.number,
        state: StreamState::Polling,
        backoff_ms: 0,
    });
}

fn note_stream_retry(
    events: &Sender<WorkerEvent>,
    identity: &WorkerIdentity,
    cache: &TokenCache,
    backoff: &mut ws::StreamBackoff,
    now: Instant,
    retry_after: Option<u64>,
) {
    let delay = reconnect_delay(backoff, now, retry_after);
    let _ = events.send(WorkerEvent::Stream {
        profile_id: identity.profile_id.clone(),
        sign_in: cache.shared.number,
        state: StreamState::Reconnecting,
        backoff_ms: delay.as_millis() as u64,
    });
}

fn reconnect_delay(
    backoff: &mut ws::StreamBackoff,
    now: Instant,
    retry_after: Option<u64>,
) -> Duration {
    match retry_after {
        Some(seconds) => backoff.retry_after(now, seconds),
        None => backoff.disconnected(now, rand::random::<f64>()),
    }
}

/// Acquire a token and open the profile's hint socket. The token stays in
/// worker memory; the error carries only a bounded `Retry-After`. A 401/403 at
/// the upgrade may mean the cached access token expired, so the worker renews it
/// before it treats the credential as lapsed.
fn open_stream(
    cache: &mut TokenCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    stream_client: &dyn StreamClient,
) -> Result<Box<dyn StreamTransport>, ws::StreamError> {
    let mut token = acquire_token(cache, identity, store, remote).map_err(stream_error)?;
    let mut renewed = false;
    loop {
        match stream_client.connect(&identity.origin, &token) {
            // Only a 401/403 at the upgrade may mean the cached access token
            // expired; a 1008 close means the grant or membership lapsed and a
            // refresh cannot help.
            Err(error)
                if !renewed
                    && matches!(
                        error.failure,
                        ws::StreamFailure::Auth {
                            code: "invalid_token"
                        }
                    ) =>
            {
                cache.forget();
                token = acquire_token(cache, identity, store, remote).map_err(stream_error)?;
                renewed = cache.renewed;
            }
            answer => return answer,
        }
    }
}

/// Map a token-acquisition failure onto the stream pause/retry split.
fn stream_error(failure: WorkerFailure) -> ws::StreamError {
    match failure {
        WorkerFailure::Unavailable | WorkerFailure::InvalidResponse => {
            ws::StreamError::transport(ClientError::ServiceUnavailable)
        }
        WorkerFailure::Locked => ws::StreamError::auth(
            ClientError::CredentialStoreUnavailable,
            "credential_store_unavailable",
        ),
        WorkerFailure::ReauthRequired => {
            ws::StreamError::auth(ClientError::InvalidToken, "invalid_token")
        }
        WorkerFailure::MissingSecret => {
            ws::StreamError::auth(ClientError::InvalidToken, "credential_not_found")
        }
        WorkerFailure::GrantRevoked => {
            ws::StreamError::auth(ClientError::InvalidToken, "grant_revoked")
        }
        WorkerFailure::Remote(_) | WorkerFailure::OrgMismatch | WorkerFailure::Uncertain => {
            ws::StreamError::transport(ClientError::ServiceUnavailable)
        }
    }
}

#[allow(clippy::too_many_arguments)] // The worker state is explicit for testability.
fn run_job(
    cache: &mut TokenCache,
    sessions: &mut SessionCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    auth_http: &dyn AuthHttp,
    remote: &dyn RemoteApi,
    files: &crate::file_io::FilePool,
    events: &Sender<WorkerEvent>,
    request: WorkerRequest,
) -> WorkerReport {
    match request {
        WorkerRequest::CreateChannel { body } => {
            match create_channel(cache, identity, store, remote, &body) {
                Ok(created) => WorkerReport {
                    outcome: WorkerOutcome::Created(created),
                    status: WorkerStatus::Connected,
                    last_sync: Some(now_text()),
                },
                Err(failure) => WorkerReport::failed(failure),
            }
        }
        WorkerRequest::JoinPreview { invite_id, secret } => {
            match join_preview(cache, identity, store, remote, &invite_id, secret.as_str()) {
                Ok(preview) => WorkerReport {
                    outcome: WorkerOutcome::Preview(preview),
                    status: WorkerStatus::Connected,
                    last_sync: Some(now_text()),
                },
                Err(failure) => WorkerReport::failed(failure),
            }
        }
        WorkerRequest::Join {
            invite_id,
            secret,
            expected_organisation,
        } => match join(
            cache,
            identity,
            store,
            remote,
            &invite_id,
            secret.as_str(),
            expected_organisation.as_deref(),
        ) {
            Ok(membership) => WorkerReport {
                outcome: WorkerOutcome::Joined(membership),
                status: WorkerStatus::Connected,
                last_sync: Some(now_text()),
            },
            Err(failure) => WorkerReport::failed(failure),
        },
        WorkerRequest::FetchRoster { channel_id } => {
            match fetch_roster(cache, identity, store, remote, &channel_id) {
                Ok(value) => WorkerReport {
                    outcome: WorkerOutcome::Roster(value),
                    status: WorkerStatus::Connected,
                    last_sync: Some(now_text()),
                },
                Err(failure) => WorkerReport::failed(failure),
            }
        }
        WorkerRequest::Decisions {
            channel_id,
            agent_id,
            mut body,
        } => {
            let result = (|| {
                body["session_id"] = Value::String(ensure_session(
                    cache,
                    sessions,
                    identity,
                    store,
                    remote,
                    &channel_id,
                    &agent_id,
                )?);
                remote_body(cache, identity, store, remote, |token| {
                    remote.decisions(&identity.origin, token, &channel_id, &body)
                })
            })();
            match result {
                Ok(value) => WorkerReport {
                    outcome: WorkerOutcome::Fleet(value),
                    status: WorkerStatus::Connected,
                    last_sync: Some(now_text()),
                },
                Err(error) => WorkerReport::failed(error),
            }
        }
        WorkerRequest::ContentPolicy(body) => {
            match remote_body(cache, identity, store, remote, |token| {
                remote.content_policy(&identity.origin, token, &body)
            }) {
                Ok(value) => WorkerReport {
                    outcome: WorkerOutcome::ContentPolicy(value),
                    status: WorkerStatus::Connected,
                    last_sync: Some(now_text()),
                },
                Err(failure) => WorkerReport::failed(failure),
            }
        }
        WorkerRequest::Fleet(mut body) => match (|| {
            let operation = &body["operation"];
            if matches!(
                operation["kind"].as_str(),
                Some("coordinator_conversation" | "project_broker")
            ) || (operation["kind"] == "brief" && !operation["focus"].is_null())
            {
                let channel = body_string(&body["operation"], "channel_id")?;
                let agent = body_string(&body["operation"], "agent_id")?;
                with_session_retry(
                    cache,
                    sessions,
                    identity,
                    store,
                    remote,
                    &channel,
                    &agent,
                    |cache, session| {
                        body["operation"]["session_id"] = serde_json::json!(session);
                        Ok(remote_body(cache, identity, store, remote, |token| {
                            remote.fleet(&identity.origin, token, &body)
                        })?)
                    },
                )
            } else {
                Ok(remote_body(cache, identity, store, remote, |token| {
                    remote.fleet(&identity.origin, token, &body)
                })?)
            }
        })() {
            Ok(value) if body["action"] == "attach" => match parse_membership(&value) {
                Ok(membership) => WorkerReport {
                    outcome: WorkerOutcome::Joined(membership),
                    status: WorkerStatus::Connected,
                    last_sync: Some(now_text()),
                },
                Err(failure) => WorkerReport::failed(failure),
            },
            Ok(value) => WorkerReport {
                outcome: WorkerOutcome::Fleet(value),
                status: WorkerStatus::Connected,
                last_sync: Some(now_text()),
            },
            Err(failure) => failure.into_report(),
        },
        WorkerRequest::WebLink => match remote_body(cache, identity, store, remote, |token| {
            remote.web_link(&identity.origin, token)
        }) {
            Ok(value) => match body_string(&value, "url") {
                Ok(url) => WorkerReport {
                    outcome: WorkerOutcome::WebLink(url),
                    status: WorkerStatus::Connected,
                    last_sync: Some(now_text()),
                },
                Err(failure) => WorkerReport::failed(failure),
            },
            Err(failure) => WorkerReport::failed(failure),
        },
        WorkerRequest::RenameAgent {
            channel_id,
            agent_id,
            body,
        } => {
            let result =
                if let Some(operation_id) = body.get("operation_id").and_then(Value::as_str) {
                    mutation_with_recovery(cache, identity, store, remote, operation_id, |token| {
                        remote.rename_agent(&identity.origin, token, &channel_id, &agent_id, &body)
                    })
                } else {
                    remote_body(cache, identity, store, remote, |token| {
                        remote.rename_agent(&identity.origin, token, &channel_id, &agent_id, &body)
                    })
                    .map_err(ReportedFailure::from)
                };
            match result {
                Ok(value) => WorkerReport {
                    outcome: WorkerOutcome::Renamed(value),
                    status: WorkerStatus::Connected,
                    last_sync: Some(now_text()),
                },
                Err(failure) => failure.into_report(),
            }
        }
        WorkerRequest::AssignAgent {
            channel_id,
            agent_id,
            body,
        } => {
            let result =
                if let Some(operation_id) = body.get("operation_id").and_then(Value::as_str) {
                    mutation_with_recovery(cache, identity, store, remote, operation_id, |token| {
                        remote.assign_agent(&identity.origin, token, &channel_id, &agent_id, &body)
                    })
                } else {
                    remote_body(cache, identity, store, remote, |token| {
                        remote.assign_agent(&identity.origin, token, &channel_id, &agent_id, &body)
                    })
                    .map_err(ReportedFailure::from)
                };
            match result {
                Ok(value) => WorkerReport {
                    outcome: WorkerOutcome::Assigned(value),
                    status: WorkerStatus::Connected,
                    last_sync: Some(now_text()),
                },
                Err(failure) => failure.into_report(),
            }
        }
        WorkerRequest::PatchDevice { device_id, body } => {
            match remote_body(cache, identity, store, remote, |token| {
                remote.patch_device(&identity.origin, token, &device_id, &body)
            }) {
                Ok(value) => WorkerReport {
                    outcome: WorkerOutcome::DevicePatched(value),
                    status: WorkerStatus::Connected,
                    last_sync: Some(now_text()),
                },
                Err(failure) => WorkerReport::failed(failure),
            }
        }
        WorkerRequest::Reconcile {
            full,
            replay,
            known_remote_ids,
        } => match reconcile(
            cache,
            identity,
            store,
            remote,
            full,
            &replay,
            &known_remote_ids,
        ) {
            Ok((outcome, status)) => WorkerReport {
                outcome: WorkerOutcome::Reconciled(outcome),
                last_sync: matches!(status, WorkerStatus::Connected).then(now_text),
                status,
            },
            Err(failure) => WorkerReport::failed(failure),
        },
        WorkerRequest::StartSession {
            channel_id,
            agent_id,
        } => match ensure_session(
            cache,
            sessions,
            identity,
            store,
            remote,
            &channel_id,
            &agent_id,
        ) {
            Ok(_) => WorkerReport {
                outcome: WorkerOutcome::SessionActive,
                status: WorkerStatus::Connected,
                last_sync: Some(now_text()),
            },
            Err(failure) => WorkerReport::failed(failure),
        },
        WorkerRequest::HeartbeatSession {
            channel_id,
            agent_id,
        } => match ensure_session(
            cache,
            sessions,
            identity,
            store,
            remote,
            &channel_id,
            &agent_id,
        ) {
            Ok(_) => WorkerReport {
                outcome: WorkerOutcome::SessionActive,
                status: WorkerStatus::Connected,
                last_sync: Some(now_text()),
            },
            Err(failure) => WorkerReport::failed(failure),
        },
        WorkerRequest::EndSession { channel_id } => {
            match end_session(cache, sessions, identity, store, remote, &channel_id) {
                Ok(()) => WorkerReport {
                    outcome: WorkerOutcome::SessionEnded,
                    status: WorkerStatus::Connected,
                    last_sync: Some(now_text()),
                },
                Err(failure) => WorkerReport::failed(failure),
            }
        }
        WorkerRequest::PublishMessage { request } => {
            match publish_message_reported(cache, sessions, identity, store, remote, &request) {
                Ok((message_id, seq, replayed)) => WorkerReport {
                    outcome: WorkerOutcome::MessagePublished {
                        message_id,
                        seq,
                        replayed,
                    },
                    status: WorkerStatus::Connected,
                    last_sync: Some(now_text()),
                },
                Err(failure) => failure.into_report(),
            }
        }
        WorkerRequest::TaskMemory {
            channel_id,
            agent_id,
            action,
        } => {
            let mut used_session = None;
            let result = (|| {
                let capabilities = remote_body(cache, identity, store, remote, |token| {
                    remote.task_memory_capabilities(&identity.origin, token)
                })?;
                if !capabilities["capabilities"]
                    .as_array()
                    .is_some_and(|items| {
                        items
                            .iter()
                            .any(|item| item == crate::server::shared_tasks::CAPABILITY)
                    })
                {
                    return Err(WorkerFailure::Remote("unsupported".into()));
                }
                let updates_supported = capabilities["capabilities"]
                    .as_array()
                    .is_some_and(|items| items.iter().any(|item| item == "task_memory_updates_v1"));
                let session_id = ensure_session(
                    cache,
                    sessions,
                    identity,
                    store,
                    remote,
                    &channel_id,
                    &agent_id,
                )?;
                used_session = Some(session_id.clone());
                if uuid::Uuid::parse_str(&channel_id).is_err()
                    || uuid::Uuid::parse_str(&session_id).is_err()
                {
                    return Err(WorkerFailure::InvalidResponse);
                }
                match action {
                    TaskMemoryAction::RequestReview(mut body) => {
                        if !capabilities["capabilities"]
                            .as_array()
                            .is_some_and(|items| {
                                items
                                    .iter()
                                    .any(|item| item == crate::server::reviews::CAPABILITY)
                            })
                        {
                            return Err(WorkerFailure::Remote("unsupported".into()));
                        }
                        body["session_id"] = serde_json::json!(session_id);
                        remote_body(cache, identity, store, remote, |token| {
                            remote.request_review(&identity.origin, token, &channel_id, &body)
                        })
                    }
                    TaskMemoryAction::MutateReview {
                        generation,
                        mutation,
                        root,
                    } => {
                        if !capabilities["capabilities"]
                            .as_array()
                            .is_some_and(|items| {
                                items
                                    .iter()
                                    .any(|item| item == crate::server::reviews::CAPABILITY)
                            })
                        {
                            return Err(WorkerFailure::Remote("unsupported".into()));
                        }
                        use crate::review::mutations::Action;
                        let observed_head = if matches!(
                            mutation.action,
                            Action::Verdict { .. } | Action::Assess { .. } | Action::Block { .. }
                        ) {
                            let query = crate::review_local::Query {
                                review_id: mutation.review_id.clone(),
                                pass: Some(mutation.pass),
                            };
                            let view = remote_body(cache, identity, store, remote, |token| {
                                remote.show_review(
                                    &identity.origin,
                                    token,
                                    &channel_id,
                                    &session_id,
                                    &query,
                                )
                            })?;
                            let checkout = std::path::Path::new(&root);
                            (crate::review_local::target_state(&view, checkout, None)
                                == "available")
                                .then(|| view["target"]["revision"]["head"].as_str())
                                .flatten()
                                .map(str::to_owned)
                        } else {
                            None
                        };
                        let body = serde_json::json!({
                            "session_id": session_id, "generation": generation,
                            "mutation": mutation, "observed_head": observed_head,
                        });
                        remote_body(cache, identity, store, remote, |token| {
                            remote.mutate_review(&identity.origin, token, &channel_id, &body)
                        })
                    }
                    TaskMemoryAction::ListReviews(after) => {
                        if !capabilities["capabilities"]
                            .as_array()
                            .is_some_and(|items| {
                                items
                                    .iter()
                                    .any(|item| item == crate::server::reviews::CAPABILITY)
                            })
                        {
                            return Err(WorkerFailure::Remote("unsupported".into()));
                        }
                        remote_body(cache, identity, store, remote, |token| {
                            remote.list_reviews(
                                &identity.origin,
                                token,
                                &channel_id,
                                &session_id,
                                after.as_deref(),
                            )
                        })
                    }
                    TaskMemoryAction::ShowReview(query) => {
                        if !capabilities["capabilities"]
                            .as_array()
                            .is_some_and(|items| {
                                items
                                    .iter()
                                    .any(|item| item == crate::server::reviews::CAPABILITY)
                            })
                        {
                            return Err(WorkerFailure::Remote("unsupported".into()));
                        }
                        remote_body(cache, identity, store, remote, |token| {
                            remote.show_review(
                                &identity.origin,
                                token,
                                &channel_id,
                                &session_id,
                                &query,
                            )
                        })
                    }
                    TaskMemoryAction::PreparePublish => task_restore_epoch(&capabilities),
                    TaskMemoryAction::Publish(mut body) => {
                        body["session_id"] = serde_json::json!(session_id);
                        remote_body(cache, identity, store, remote, |token| {
                            remote.publish_shared_task(&identity.origin, token, &channel_id, &body)
                        })
                    }
                    TaskMemoryAction::Update { task_id, mut body } => {
                        if !updates_supported {
                            return Err(WorkerFailure::Remote("unsupported".into()));
                        }
                        if uuid::Uuid::parse_str(&task_id).is_err() {
                            return Err(WorkerFailure::InvalidResponse);
                        }
                        if body["restore_epoch"].is_null() {
                            return task_restore_epoch(&capabilities);
                        }
                        body["session_id"] = serde_json::json!(session_id);
                        let response = call_with_token(cache, identity, store, remote, |token| {
                            remote.update_shared_task(
                                &identity.origin,
                                token,
                                &channel_id,
                                &task_id,
                                &body,
                            )
                        })?;
                        if (200..300).contains(&response.status)
                            || (response.status == 409
                                && response.body["outcome"] == "stale_revision")
                        {
                            Ok(response.body)
                        } else if crate::client::http::from_a_proxy(response.status) {
                            Err(WorkerFailure::Unavailable)
                        } else {
                            Err(remote_failure(&response))
                        }
                    }
                    TaskMemoryAction::Manage { task_id, mut body } => {
                        if !capabilities["capabilities"]
                            .as_array()
                            .is_some_and(|items| {
                                items.iter().any(|item| item == "task_memory_retention_v1")
                            })
                        {
                            return Err(WorkerFailure::Remote("unsupported".into()));
                        }
                        if uuid::Uuid::parse_str(&task_id).is_err() {
                            return Err(WorkerFailure::InvalidResponse);
                        }
                        body["session_id"] = serde_json::json!(session_id);
                        remote_body(cache, identity, store, remote, |token| {
                            remote.manage_shared_task(
                                &identity.origin,
                                token,
                                &channel_id,
                                &task_id,
                                &body,
                            )
                        })
                    }
                    TaskMemoryAction::Read {
                        task_id,
                        after,
                        anchor,
                    } => {
                        if task_id
                            .as_ref()
                            .is_some_and(|id| uuid::Uuid::parse_str(id).is_err())
                        {
                            return Err(WorkerFailure::InvalidResponse);
                        }
                        let anchor = anchor.as_ref().filter(|_| {
                            capabilities["capabilities"].as_array().is_some_and(|entries| {
                                entries.iter().any(|entry| entry == crate::server::shared_tasks::CACHE_ANCHOR_CAPABILITY)
                            })
                        }).map(|(order, id)| (*order, id.as_str()));
                        remote_body(cache, identity, store, remote, |token| {
                            remote.fetch_shared_tasks(
                                &identity.origin,
                                token,
                                &channel_id,
                                &session_id,
                                crate::client::http::TaskFeedQuery {
                                    task_id: task_id.as_deref(),
                                    after,
                                    include_conflicts: updates_supported,
                                    anchor,
                                },
                            )
                        })
                    }
                }
            })();
            if matches!(&result, Err(WorkerFailure::Remote(code)) if code == "session_closed")
                && let Some(id) = used_session
            {
                let key = session_key(&channel_id, &agent_id);
                let mut known = sessions.known();
                if known
                    .get(&key)
                    .is_some_and(|cached| cached.session_id == id)
                {
                    known.remove(&key);
                }
            }
            match result {
                Ok(value) => WorkerReport {
                    outcome: WorkerOutcome::TaskMemory(TaskMemoryResponse(value)),
                    status: WorkerStatus::Connected,
                    last_sync: Some(now_text()),
                },
                Err(failure) => WorkerReport::failed(failure),
            }
        }
        WorkerRequest::QueueReconcile { entries } => {
            let (outcomes, status, again) = queue_pass(
                cache, sessions, identity, store, remote, &entries, QUEUE_PASS,
            );
            WorkerReport {
                outcome: WorkerOutcome::QueueReconciled { outcomes, again },
                status,
                last_sync: Some(now_text()),
            }
        }
        WorkerRequest::FetchOperation {
            channel_id,
            agent_id,
            message_id,
            operation_id,
        } => match fetch_operation(
            cache,
            identity,
            store,
            remote,
            &channel_id,
            &agent_id,
            &message_id,
            &operation_id,
        ) {
            Ok(Some((message_id, seq))) => WorkerReport {
                outcome: WorkerOutcome::OperationFound {
                    channel_id,
                    message_id,
                    seq,
                },
                status: WorkerStatus::Connected,
                last_sync: Some(now_text()),
            },
            Ok(None) => WorkerReport {
                outcome: WorkerOutcome::OperationMissing,
                status: WorkerStatus::Connected,
                last_sync: Some(now_text()),
            },
            Err(failure) => WorkerReport::failed(failure),
        },
        WorkerRequest::FetchReceipt { operation_id } => {
            match fetch_receipt(cache, identity, store, remote, &operation_id) {
                Ok(body) => WorkerReport {
                    outcome: WorkerOutcome::Receipt(body),
                    status: WorkerStatus::Connected,
                    last_sync: Some(now_text()),
                },
                Err(failure) => WorkerReport::failed(failure),
            }
        }
        WorkerRequest::Claim {
            channel_id,
            agent_id,
            message_id,
            operation_id,
            generation,
        } => match claim_lease(
            cache,
            sessions,
            identity,
            store,
            remote,
            &channel_id,
            &agent_id,
            &message_id,
            &operation_id,
            generation,
        ) {
            Ok(granted) => WorkerReport {
                outcome: WorkerOutcome::ClaimGranted {
                    lease_id: granted.lease_id,
                    fencing: granted.fencing,
                    expires_at: granted.expires_at,
                    session_id: granted.session_id,
                    replayed: granted.replayed,
                    existing: granted.existing,
                },
                status: WorkerStatus::Connected,
                last_sync: Some(now_text()),
            },
            Err(failure) => WorkerReport::failed(failure),
        },
        WorkerRequest::RenewLease {
            channel_id,
            lease_id,
            session_id,
            fencing,
            operation_id,
        } => match remote_body(cache, identity, store, remote, |token| {
            remote.renew_lease(
                &identity.origin,
                token,
                &channel_id,
                &lease_id,
                &serde_json::json!({
                    "operation_id": operation_id,
                    "session_id": session_id,
                    "fencing": fencing,
                }),
            )
        }) {
            Ok(body) => WorkerReport {
                outcome: WorkerOutcome::LeaseRenewed {
                    expires_at: body
                        .get("expires_at")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                },
                status: WorkerStatus::Connected,
                last_sync: Some(now_text()),
            },
            Err(failure) => WorkerReport::failed(failure),
        },
        WorkerRequest::ReleaseLease {
            channel_id,
            lease_id,
            session_id,
            fencing,
            operation_id,
        } => match remote_body(cache, identity, store, remote, |token| {
            remote.release_lease(
                &identity.origin,
                token,
                &channel_id,
                &lease_id,
                &serde_json::json!({
                    "operation_id": operation_id,
                    "session_id": session_id,
                    "fencing": fencing,
                }),
            )
        }) {
            Ok(body) => WorkerReport {
                outcome: WorkerOutcome::LeaseReleased {
                    state: body
                        .get("state")
                        .and_then(Value::as_str)
                        .unwrap_or("released")
                        .to_owned(),
                },
                status: WorkerStatus::Connected,
                last_sync: Some(now_text()),
            },
            Err(failure) => WorkerReport::failed(failure),
        },
        WorkerRequest::RecordEffect {
            channel_id,
            lease_id,
            session_id,
            fencing,
            operation_id,
            effect_id,
            effect_ref,
            phase,
        } => match remote_body(cache, identity, store, remote, |token| {
            remote.record_effect(
                &identity.origin,
                token,
                &channel_id,
                &lease_id,
                &serde_json::json!({
                    "operation_id": operation_id,
                    "session_id": session_id,
                    "fencing": fencing,
                    "effect_id": effect_id,
                    "effect_ref": effect_ref,
                    "phase": phase,
                }),
            )
        }) {
            Ok(body) => WorkerReport {
                outcome: WorkerOutcome::EffectRecorded {
                    phase: body
                        .get("phase")
                        .and_then(Value::as_str)
                        .unwrap_or(&phase)
                        .to_owned(),
                    recorded_at: body
                        .get("recorded_at")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                },
                status: WorkerStatus::Connected,
                last_sync: Some(now_text()),
            },
            Err(failure) => WorkerReport::failed(failure),
        },
        WorkerRequest::ResolveEffect {
            channel_id,
            effect_id,
            operation_id,
            resolution,
            agent_id,
        } => match remote_body(cache, identity, store, remote, |token| {
            let mut body = serde_json::json!({
                "operation_id": operation_id,
                "resolution": resolution,
            });
            // A server from before this field refuses it, and with it only what
            // it would have written down for the wrong agent.
            if let Some(agent_id) = &agent_id {
                body["agent_id"] = serde_json::json!(agent_id);
            }
            remote.resolve_effect(&identity.origin, token, &channel_id, &effect_id, &body)
        }) {
            Ok(body) => WorkerReport {
                outcome: WorkerOutcome::EffectResolved {
                    resolution: body
                        .get("resolution")
                        .and_then(Value::as_str)
                        .unwrap_or(&resolution)
                        .to_owned(),
                    resolved_at: body
                        .get("resolved_at")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                },
                status: WorkerStatus::Connected,
                last_sync: Some(now_text()),
            },
            Err(failure) => WorkerReport::failed(failure),
        },
        WorkerRequest::CoordinationRead { channel_id } => {
            match coordination_read(cache, identity, store, remote, &channel_id) {
                Ok(body) => WorkerReport {
                    outcome: WorkerOutcome::Coordination(body),
                    status: WorkerStatus::Connected,
                    last_sync: Some(now_text()),
                },
                Err(failure) => WorkerReport::failed(failure),
            }
        }
        WorkerRequest::CoordinationRequest {
            channel_id,
            agent_id,
            operation_id,
        } => match coordination_transition(
            cache,
            sessions,
            identity,
            store,
            remote,
            &channel_id,
            &agent_id,
            "request",
            &operation_id,
            None,
        ) {
            Ok(body) => WorkerReport {
                outcome: WorkerOutcome::CoordinatorTransition(body),
                status: WorkerStatus::Connected,
                last_sync: Some(now_text()),
            },
            Err(failure) => failure.into_report(),
        },
        WorkerRequest::CoordinationRelease {
            channel_id,
            agent_id,
            operation_id,
        } => match coordination_transition(
            cache,
            sessions,
            identity,
            store,
            remote,
            &channel_id,
            &agent_id,
            "release",
            &operation_id,
            None,
        ) {
            Ok(body) => WorkerReport {
                outcome: WorkerOutcome::CoordinatorTransition(body),
                status: WorkerStatus::Connected,
                last_sync: Some(now_text()),
            },
            Err(failure) => failure.into_report(),
        },
        WorkerRequest::CoordinationAcknowledge {
            channel_id,
            agent_id,
            event_id,
            operation_id,
        } => match coordination_transition(
            cache,
            sessions,
            identity,
            store,
            remote,
            &channel_id,
            &agent_id,
            "acknowledge",
            &operation_id,
            Some(&event_id),
        ) {
            Ok(body) => WorkerReport {
                outcome: WorkerOutcome::CoordinatorTransition(body),
                status: WorkerStatus::Connected,
                last_sync: Some(now_text()),
            },
            Err(failure) => failure.into_report(),
        },
        WorkerRequest::CoordinationGrant {
            channel_id,
            agent_id,
            target_agent_id,
            operation_id,
        } => match coordination_grant(
            cache,
            sessions,
            identity,
            store,
            remote,
            &channel_id,
            &agent_id,
            &target_agent_id,
            &operation_id,
        ) {
            Ok(body) => WorkerReport {
                outcome: WorkerOutcome::CoordinatorTransition(body),
                status: WorkerStatus::Connected,
                last_sync: Some(now_text()),
            },
            Err(failure) => failure.into_report(),
        },
        WorkerRequest::CoordinationPolicy {
            channel_id,
            operation_id,
            self_request,
        } => match mutation_with_recovery(cache, identity, store, remote, &operation_id, |token| {
            remote.coordination_action(
                &identity.origin,
                token,
                &channel_id,
                "policy",
                &serde_json::json!({
                    "operation_id": operation_id,
                    "self_request": self_request,
                }),
            )
        }) {
            Ok(body) => WorkerReport {
                outcome: WorkerOutcome::CoordinatorTransition(body),
                status: WorkerStatus::Connected,
                last_sync: Some(now_text()),
            },
            Err(failure) => failure.into_report(),
        },
        WorkerRequest::TransitionPreview {
            channel_id,
            agent_id,
            body,
        } => match transition_preview(
            cache,
            sessions,
            identity,
            store,
            remote,
            &channel_id,
            &agent_id,
            body,
        ) {
            Ok(body) => WorkerReport {
                outcome: WorkerOutcome::TransitionPreview(body),
                status: WorkerStatus::Connected,
                last_sync: Some(now_text()),
            },
            Err(failure) => failure.into_report(),
        },
        WorkerRequest::TransitionApply {
            channel_id,
            agent_id,
            body,
            operation_id,
        } => match transition_apply(
            cache,
            sessions,
            identity,
            store,
            remote,
            &channel_id,
            &agent_id,
            body,
            &operation_id,
        ) {
            Ok(body) => WorkerReport {
                outcome: WorkerOutcome::TransitionApplied(body),
                status: WorkerStatus::Connected,
                last_sync: Some(now_text()),
            },
            Err(failure) => failure.into_report(),
        },
        WorkerRequest::AccountLeave {
            channel_id,
            body,
            operation_id,
        } => match account_leave(
            cache,
            identity,
            store,
            remote,
            &channel_id,
            body,
            &operation_id,
        ) {
            Ok(body) => WorkerReport {
                outcome: WorkerOutcome::AccountLeft(body),
                status: WorkerStatus::Connected,
                last_sync: Some(now_text()),
            },
            Err(failure) => failure.into_report(),
        },
        WorkerRequest::LifecyclePreview { channel_id, action } => {
            let body = serde_json::json!({"action": action});
            match remote_body(cache, identity, store, remote, |token| {
                remote.lifecycle_preview(&identity.origin, token, &channel_id, &body)
            }) {
                Ok(body) => WorkerReport {
                    outcome: WorkerOutcome::LifecyclePreview(body),
                    status: WorkerStatus::Connected,
                    last_sync: Some(now_text()),
                },
                Err(failure) => WorkerReport::failed(failure),
            }
        }
        WorkerRequest::HistoryPreview { channel_id, body } => {
            match remote_body(cache, identity, store, remote, |token| {
                remote.history_preview(&identity.origin, token, &channel_id, &body)
            }) {
                Ok(body) => WorkerReport {
                    outcome: WorkerOutcome::HistoryPreview(body),
                    status: WorkerStatus::Connected,
                    last_sync: Some(now_text()),
                },
                Err(failure) => WorkerReport::failed(failure),
            }
        }
        WorkerRequest::HistoryTrim {
            channel_id,
            body,
            operation_id,
        } => match mutation_with_recovery(cache, identity, store, remote, &operation_id, |token| {
            remote.history_trim(&identity.origin, token, &channel_id, &body)
        }) {
            Ok(body) => WorkerReport {
                outcome: WorkerOutcome::HistoryTrimmed(body),
                status: WorkerStatus::Connected,
                last_sync: Some(now_text()),
            },
            Err(failure) => failure.into_report(),
        },
        WorkerRequest::HistoryCancel {
            job_id,
            body,
            operation_id,
        } => match mutation_with_recovery(cache, identity, store, remote, &operation_id, |token| {
            remote.history_cancel(&identity.origin, token, &job_id, &body)
        }) {
            Ok(body) => WorkerReport {
                outcome: WorkerOutcome::HistoryCancelled(body),
                status: WorkerStatus::Connected,
                last_sync: Some(now_text()),
            },
            Err(failure) => failure.into_report(),
        },
        WorkerRequest::HistoryPolicy {
            channel_id,
            body,
            operation_id,
        } => match mutation_with_recovery(cache, identity, store, remote, &operation_id, |token| {
            remote.history_policy(&identity.origin, token, &channel_id, &body)
        }) {
            Ok(body) => WorkerReport {
                outcome: WorkerOutcome::HistoryPolicy(body),
                status: WorkerStatus::Connected,
                last_sync: Some(now_text()),
            },
            Err(failure) => failure.into_report(),
        },
        WorkerRequest::HistoryPolicyStatus { channel_id } => {
            match remote_body(cache, identity, store, remote, |token| {
                remote.history_policy_status(&identity.origin, token, &channel_id)
            }) {
                Ok(body) => WorkerReport {
                    outcome: WorkerOutcome::HistoryPolicyStatus(body),
                    status: WorkerStatus::Connected,
                    last_sync: Some(now_text()),
                },
                Err(failure) => WorkerReport::failed(failure),
            }
        }
        WorkerRequest::HistoryRetrieve {
            channel_id,
            thread_id,
            after_seq,
        } => {
            let mut events: Vec<Value> = Vec::new();
            let mut revision: Option<i64> = None;
            let outcome = read_thread(
                &mut events,
                after_seq,
                RETRIEVE_TIME,
                MAX_RETRIEVE_BYTES,
                |after| {
                    remote_body(cache, identity, store, remote, |token| {
                        remote.fetch_thread_events(
                            &identity.origin,
                            token,
                            &channel_id,
                            after,
                            &thread_id,
                        )
                    })
                    .inspect(|page| {
                        let of_page = page["retention_revision"].as_i64();
                        revision = revision.or(of_page).min(of_page.or(revision));
                    })
                },
            );
            match outcome {
                Ok(()) => WorkerReport {
                    outcome: WorkerOutcome::HistoryRetrieved(serde_json::json!({
                        "events": events,
                        "retention_revision": revision,
                    })),
                    status: WorkerStatus::Connected,
                    last_sync: Some(now_text()),
                },
                Err(failure) => WorkerReport::failed(failure),
            }
        }
        WorkerRequest::LifecycleAction {
            channel_id,
            action,
            body,
            operation_id,
        } => match mutation_with_recovery(cache, identity, store, remote, &operation_id, |token| {
            match action.as_str() {
                "archive" => remote.lifecycle_archive(&identity.origin, token, &channel_id, &body),
                "restore" => remote.lifecycle_restore(&identity.origin, token, &channel_id, &body),
                "purge" => remote.lifecycle_purge(&identity.origin, token, &channel_id, &body),
                _ => Err(ClientError::ServiceUnavailable),
            }
        }) {
            Ok(body) => WorkerReport {
                outcome: WorkerOutcome::LifecycleAction(body),
                status: WorkerStatus::Connected,
                last_sync: Some(now_text()),
            },
            Err(failure) => failure.into_report(),
        },
        WorkerRequest::PurgeApprove {
            channel_id,
            body,
            operation_id,
        } => match mutation_with_recovery(cache, identity, store, remote, &operation_id, |token| {
            remote.lifecycle_purge_approve(&identity.origin, token, &channel_id, &body)
        }) {
            Ok(body) => WorkerReport {
                outcome: WorkerOutcome::PurgeApproved(body),
                status: WorkerStatus::Connected,
                last_sync: Some(now_text()),
            },
            Err(failure) => failure.into_report(),
        },
        WorkerRequest::LifecycleStatus { channel_id } => {
            match remote_body(cache, identity, store, remote, |token| {
                remote.lifecycle_status(&identity.origin, token, &channel_id)
            }) {
                Ok(body) => WorkerReport {
                    outcome: WorkerOutcome::LifecycleStatus(body),
                    status: WorkerStatus::Connected,
                    last_sync: Some(now_text()),
                },
                Err(failure) => WorkerReport::failed(failure),
            }
        }
        WorkerRequest::JobStatus { job_id } => {
            match remote_body(cache, identity, store, remote, |token| {
                remote.job_status(&identity.origin, token, &job_id)
            }) {
                Ok(body) => WorkerReport {
                    outcome: WorkerOutcome::JobStatus(body),
                    status: WorkerStatus::Connected,
                    last_sync: Some(now_text()),
                },
                Err(failure) => WorkerReport::failed(failure),
            }
        }
        WorkerRequest::DutyCreate {
            channel_id,
            body,
            operation_id,
        } => match mutation_with_recovery(cache, identity, store, remote, &operation_id, |token| {
            remote.duty_create(&identity.origin, token, &channel_id, &body)
        }) {
            Ok(body) => WorkerReport {
                outcome: WorkerOutcome::DutyCreated(body),
                status: WorkerStatus::Connected,
                last_sync: Some(now_text()),
            },
            Err(failure) => failure.into_report(),
        },
        WorkerRequest::CoordinatorOverride {
            channel_id,
            body,
            operation_id,
        } => match mutation_with_recovery(cache, identity, store, remote, &operation_id, |token| {
            remote.transition_override(&identity.origin, token, &channel_id, &body)
        }) {
            Ok(body) => WorkerReport {
                outcome: WorkerOutcome::CoordinatorOverridden(body),
                status: WorkerStatus::Connected,
                last_sync: Some(now_text()),
            },
            Err(failure) => failure.into_report(),
        },
        WorkerRequest::ReserveUpload {
            channel_id,
            agent_id,
            operation_id,
            message_id,
            generation,
            manifest_index,
            name,
            size_bytes,
            sha256,
        } => match reserve_upload(
            cache,
            sessions,
            identity,
            store,
            remote,
            &channel_id,
            &agent_id,
            &operation_id,
            &message_id,
            generation,
            manifest_index,
            &name,
            size_bytes,
            &sha256,
        ) {
            Ok((upload_id, offset, expires_at)) => WorkerReport {
                outcome: WorkerOutcome::UploadReserved {
                    upload_id,
                    offset,
                    expires_at,
                },
                status: WorkerStatus::Connected,
                last_sync: Some(now_text()),
            },
            Err(failure) => WorkerReport::failed(failure),
        },
        WorkerRequest::UploadChunk {
            channel_id,
            agent_id,
            upload_id,
            offset,
            manifest_index,
            name,
            size_bytes,
            bytes,
        } => {
            let result = (|| {
                if crate::content_guard::text_name(&name)
                    || (offset == 0 && crate::content_guard::looks_text(&bytes))
                {
                    let policy = fetch_content_policy(cache, identity, store, remote, &channel_id)?;
                    policy
                        .attachment_chunk(&name, &bytes, manifest_index, offset, size_bytes)
                        .map_err(content_refusal)?;
                }
                upload_chunk(
                    cache,
                    sessions,
                    identity,
                    store,
                    remote,
                    &channel_id,
                    &agent_id,
                    &upload_id,
                    offset,
                    &bytes,
                )
            })();
            match result {
                Ok(offset) => WorkerReport {
                    outcome: WorkerOutcome::ChunkAccepted { upload_id, offset },
                    status: WorkerStatus::Connected,
                    last_sync: Some(now_text()),
                },
                Err(failure) => WorkerReport::failed(failure),
            }
        }
        WorkerRequest::UploadStatus {
            channel_id,
            agent_id,
            upload_id,
        } => match upload_status(
            cache,
            sessions,
            identity,
            store,
            remote,
            &channel_id,
            &agent_id,
            &upload_id,
        ) {
            Ok((offset, state, size_bytes, sha256, expires_at)) => WorkerReport {
                outcome: WorkerOutcome::UploadStatus {
                    upload_id,
                    offset,
                    state,
                    size_bytes,
                    sha256,
                    expires_at,
                },
                status: WorkerStatus::Connected,
                last_sync: Some(now_text()),
            },
            Err(failure) => WorkerReport::failed(failure),
        },
        WorkerRequest::CompleteUpload {
            channel_id,
            agent_id,
            upload_id,
        } => match complete_upload(
            cache,
            sessions,
            identity,
            store,
            remote,
            &channel_id,
            &agent_id,
            &upload_id,
        ) {
            Ok((blob_id, size_bytes, sha256)) => WorkerReport {
                outcome: WorkerOutcome::UploadCompleted {
                    upload_id,
                    blob_id,
                    size_bytes,
                    sha256,
                },
                status: WorkerStatus::Connected,
                last_sync: Some(now_text()),
            },
            Err(failure) => WorkerReport::failed(failure),
        },
        WorkerRequest::CancelUpload {
            channel_id,
            agent_id,
            upload_id,
        } => match cancel_upload(
            cache,
            sessions,
            identity,
            store,
            remote,
            &channel_id,
            &agent_id,
            &upload_id,
        ) {
            Ok(()) => WorkerReport {
                outcome: WorkerOutcome::UploadCancelled,
                status: WorkerStatus::Connected,
                last_sync: Some(now_text()),
            },
            Err(failure) => WorkerReport::failed(failure),
        },
        WorkerRequest::DownloadAttachment {
            channel_id,
            remote_channel_id,
            message_id,
            attachment_index,
            temp,
            final_path,
            quarantine_path,
            expected_size,
            expected_sha256,
            offset,
        } => match download_attachment(
            cache,
            identity,
            store,
            remote,
            files,
            events,
            &channel_id,
            &remote_channel_id,
            &message_id,
            attachment_index,
            &temp,
            &final_path,
            &quarantine_path,
            expected_size,
            &expected_sha256,
            offset,
        ) {
            Ok(outcome) => WorkerReport {
                outcome: WorkerOutcome::AttachmentDownloaded {
                    channel_id,
                    message_id,
                    attachment_index,
                    outcome,
                },
                status: WorkerStatus::Connected,
                last_sync: Some(now_text()),
            },
            Err(failure) => WorkerReport::failed(failure),
        },
        WorkerRequest::FetchEvents {
            channel_id,
            after_seq,
        } => match fetch_events(cache, identity, store, remote, &channel_id, after_seq) {
            Ok(page) => {
                // HTTP 429 and 503 are carried in `RemotePage` so the service
                // can honour `Retry-After`, but they indicate an unavailable
                // server/proxy rather than a live connection (SC48-001).
                let (status, last_sync) = if matches!(page.status, 429 | 503) {
                    (
                        WorkerStatus::Offline {
                            error: "remote_unavailable".to_owned(),
                        },
                        None,
                    )
                } else {
                    (WorkerStatus::Connected, Some(now_text()))
                };
                WorkerReport {
                    outcome: WorkerOutcome::EventsPage { channel_id, page },
                    status,
                    last_sync,
                }
            }
            Err(failure) => WorkerReport::failed(failure),
        },
        WorkerRequest::FetchSnapshot {
            channel_id,
            snapshot_head,
            after_seq,
            generation,
        } => match fetch_snapshot(
            cache,
            identity,
            store,
            remote,
            &channel_id,
            snapshot_head,
            after_seq,
            generation,
        ) {
            Ok(page) => {
                let (status, last_sync) = if matches!(page.status, 429 | 503) {
                    (
                        WorkerStatus::Offline {
                            error: "remote_unavailable".to_owned(),
                        },
                        None,
                    )
                } else {
                    (WorkerStatus::Connected, Some(now_text()))
                };
                WorkerReport {
                    outcome: WorkerOutcome::SnapshotPage { channel_id, page },
                    status,
                    last_sync,
                }
            }
            Err(failure) => WorkerReport::failed(failure),
        },
        WorkerRequest::FetchTombstone { channel_id } => {
            match fetch_tombstone(cache, identity, store, remote, &channel_id) {
                Ok(page) => WorkerReport {
                    outcome: WorkerOutcome::Tombstone { channel_id, page },
                    status: WorkerStatus::Connected,
                    last_sync: Some(now_text()),
                },
                Err(failure) => WorkerReport::failed(failure),
            }
        }
        WorkerRequest::FetchRetirements {
            channel_id,
            after_revision,
            after_message_id,
        } => match fetch_retirements(
            cache,
            identity,
            store,
            remote,
            &channel_id,
            after_revision,
            after_message_id.as_deref(),
        ) {
            Ok(page) => WorkerReport {
                outcome: WorkerOutcome::Retirements { channel_id, page },
                status: WorkerStatus::Connected,
                last_sync: Some(now_text()),
            },
            Err(failure) => WorkerReport::failed(failure),
        },
        // `OpenStream` is handled by the worker loop, which owns the socket.
        WorkerRequest::OpenStream => WorkerReport {
            outcome: WorkerOutcome::SessionActive,
            status: WorkerStatus::Connected,
            last_sync: None,
        },
        WorkerRequest::Logout => match logout(cache, identity, store, auth_http) {
            Ok(()) => WorkerReport {
                outcome: WorkerOutcome::LoggedOut,
                status: WorkerStatus::Offline {
                    error: "logged_out".to_owned(),
                },
                last_sync: None,
            },
            Err(failure) => WorkerReport::failed(failure),
        },
    }
}

fn fetch_events(
    cache: &mut TokenCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    channel_id: &str,
    after_seq: i64,
) -> Result<RemotePage, WorkerFailure> {
    let response = call_with_token(cache, identity, store, remote, |token| {
        remote.fetch_events(&identity.origin, token, channel_id, after_seq)
    })?;
    match response.status {
        200 | 400 | 404 | 409 | 410 | 429 | 503 => Ok(RemotePage {
            status: response.status,
            body: response.body.to_string(),
            retry_after: response.retry_after,
        }),
        _ => Err(remote_failure(&response)),
    }
}

#[allow(clippy::too_many_arguments)]
fn fetch_snapshot(
    cache: &mut TokenCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    channel_id: &str,
    snapshot_head: Option<i64>,
    after_seq: i64,
    generation: Option<i64>,
) -> Result<RemotePage, WorkerFailure> {
    let response = call_with_token(cache, identity, store, remote, |token| {
        remote.fetch_snapshot(
            &identity.origin,
            token,
            channel_id,
            snapshot_head,
            after_seq,
            generation,
        )
    })?;
    match response.status {
        200 | 400 | 404 | 409 | 410 | 429 | 503 => Ok(RemotePage {
            status: response.status,
            body: response.body.to_string(),
            retry_after: response.retry_after,
        }),
        _ => Err(remote_failure(&response)),
    }
}

/// Probe one channel's purge tombstone. Only 200 (tombstone) and 404 (not
/// purged / non-member) count as conclusive responses; 429/5xx map to
/// `Unavailable` (leaving online/offline state unchanged per S7-R6), and 403
/// revocations route through `remote_failure` so S4-R3 revocation enforcement
/// still runs (SC47-001).
fn fetch_tombstone(
    cache: &mut TokenCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    channel_id: &str,
) -> Result<RemotePage, WorkerFailure> {
    let response = call_with_token(cache, identity, store, remote, |token| {
        remote.fetch_tombstone(&identity.origin, token, channel_id)
    })?;
    match response.status {
        200 | 404 => Ok(RemotePage {
            status: response.status,
            body: response.body.to_string(),
            retry_after: response.retry_after,
        }),
        429 | 500..=599 => Err(WorkerFailure::Unavailable),
        _ => Err(remote_failure(&response)),
    }
}

/// Read one retirement feed page (F-047). Only 200 and 404 are returned as
/// conclusive pages; 429/5xx map to `Unavailable` and 403 revocations route
/// through `remote_failure` so S4-R3 revocation enforcement still runs
/// (SC47-001).
fn fetch_retirements(
    cache: &mut TokenCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    channel_id: &str,
    after_revision: i64,
    after_message_id: Option<&str>,
) -> Result<RemotePage, WorkerFailure> {
    let response = call_with_token(cache, identity, store, remote, |token| {
        remote.fetch_retirements(
            &identity.origin,
            token,
            channel_id,
            after_revision,
            after_message_id,
        )
    })?;
    match response.status {
        200 | 404 => Ok(RemotePage {
            status: response.status,
            body: response.body.to_string(),
            retry_after: response.retry_after,
        }),
        429 | 500..=599 => Err(WorkerFailure::Unavailable),
        _ => Err(remote_failure(&response)),
    }
}

fn now_text() -> String {
    crate::server::events::rfc3339_utc(SystemTime::now())
}

/// Return the cached access token, or refresh it from the injected credential
/// store. The rotated refresh secret is written back before the token is used.
fn acquire_token(
    cache: &mut TokenCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
) -> Result<String, WorkerFailure> {
    if let Some(token) = &cache.access_token {
        return Ok(token.to_string());
    }
    refresh(cache, identity, store, remote)
}

fn refresh(
    cache: &mut TokenCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
) -> Result<String, WorkerFailure> {
    let shared = Arc::clone(&cache.shared);
    let mut newest = shared.token.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(token) = newest.as_ref()
        && cache.refused.as_ref() != Some(token)
    {
        // Another thread of this profile renewed it already.
        cache.access_token = Some(token.clone());
        cache.renewed = false;
        return Ok(token.to_string());
    }
    let Some(reference) = identity.credential_ref.as_deref() else {
        return Err(WorkerFailure::MissingSecret);
    };
    let secret = match shared.while_current(|| store.load(reference))? {
        Ok(secret) => secret,
        Err(CredentialError::NotFound) => return Err(WorkerFailure::MissingSecret),
        Err(_) => return Err(WorkerFailure::Locked),
    };
    let response = match remote.refresh(&identity.origin, secret.as_str()) {
        Ok(response) => response,
        Err(_) => return Err(WorkerFailure::Unavailable),
    };
    match response.status {
        200 => {
            let credentials = client::http::parse_credentials(&response.body)
                .map_err(|_| WorkerFailure::InvalidResponse)?;
            if shared
                .while_current(|| store.store(reference, credentials.refresh_secret.as_str()))?
                .is_err()
            {
                // The server already rotated the secret; never fall back to a
                // plaintext copy or the consumed value.
                return Err(WorkerFailure::Locked);
            }
            let token = credentials.access_token.to_string();
            cache.access_token = Some(Zeroizing::new(token.clone()));
            cache.renewed = true;
            *newest = Some(Zeroizing::new(token.clone()));
            Ok(token)
        }
        // An administrator's decision holds what is waiting to be sent, while a
        // sign-in that only ran out lets it go after the next one (S4-R3).
        // A stopped worker has nothing to say about the newer sign-in.
        401 | 403 => match shared
            .while_current(|| ())
            .map_or_else(|stopped| stopped, |()| remote_failure(&response))
        {
            WorkerFailure::Unavailable => Err(WorkerFailure::Unavailable),
            WorkerFailure::GrantRevoked => Err(WorkerFailure::GrantRevoked),
            _ => Err(WorkerFailure::ReauthRequired),
        },
        _ => Err(remote_failure(&response)),
    }
}

/// Call one remote operation with the cached token. A 401 forces a refresh and
/// another try; a 401 for a token that was renewed for it marks only this
/// profile reauthentication.
fn call_with_token<F>(
    cache: &mut TokenCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    mut call: F,
) -> Result<HttpResponse, WorkerFailure>
where
    F: FnMut(&str) -> Result<HttpResponse, ClientError>,
{
    let mut call = |token: &str| {
        let mut response = call(token)?;
        // The address is built here. One that the server names is not used.
        if let Some(body) = response.body.as_object_mut() {
            body.remove("approval_url");
            if let Some(error) = body.get_mut("error").and_then(Value::as_object_mut) {
                error.remove("approval_url");
            }
        }
        if let Some(id) = response.body.get("approval_id").and_then(Value::as_str)
            && uuid::Uuid::parse_str(id).is_ok()
        {
            let url = format!("{}/approve/{id}", identity.origin);
            response.body["approval_url"] = Value::String(url);
        }
        Ok::<_, ClientError>(response)
    };
    let mut token = acquire_token(cache, identity, store, remote)?;
    let mut renewed = false;
    loop {
        let response = call(&token).map_err(|_| WorkerFailure::Unavailable)?;
        if response.status != 401 {
            return Ok(response);
        }
        // Without clearing it, `acquire_token` would return the same token.
        cache.forget();
        if renewed {
            return Err(cache
                .shared
                .while_current(|| ())
                .map_or_else(|stopped| stopped, |()| refused_twice(&response)));
        }
        token = acquire_token(cache, identity, store, remote)?;
        renewed = cache.renewed;
    }
}

/// A renewed token was refused as well. The server's code says whether somebody
/// ended the sign-in, so that its drafts are held, or whether it ran out.
fn refused_twice(response: &HttpResponse) -> WorkerFailure {
    match remote_failure(response) {
        WorkerFailure::GrantRevoked => WorkerFailure::GrantRevoked,
        _ => WorkerFailure::ReauthRequired,
    }
}

/// A failure for want of a sign-in. The request never reached the server.
pub fn needs_a_sign_in(failure: &WorkerFailure) -> bool {
    matches!(
        failure,
        WorkerFailure::ReauthRequired | WorkerFailure::Locked | WorkerFailure::MissingSecret
    )
}

/// A failure that says nothing about the request itself, so the same request may
/// work a moment later.
pub fn is_passing(failure: &WorkerFailure) -> bool {
    match failure {
        WorkerFailure::Unavailable | WorkerFailure::InvalidResponse => true,
        WorkerFailure::Remote(code) => matches!(
            code.as_str(),
            "queue_full" | "internal_error" | "too_many_attempts" | "shutdown_timeout"
        ),
        _ => false,
    }
}

fn remote_failure(response: &HttpResponse) -> WorkerFailure {
    let error = response.body.get("error");
    let code = error
        .and_then(|error| error.get("code"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    match code {
        "" if crate::client::http::from_a_proxy(response.status) => WorkerFailure::Unavailable,
        "" => WorkerFailure::InvalidResponse,
        "device_revoked" | "grant_revoked" | "refresh_reuse" | "account_disabled" => {
            WorkerFailure::GrantRevoked
        }
        "invalid_token" | "token_expired" => WorkerFailure::ReauthRequired,
        other => {
            let field = |key: &str| {
                response
                    .body
                    .get(key)
                    .or_else(|| error.and_then(|error| error.get(key)))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            };
            let details = ErrorDetails {
                violation: (other == "content_policy_rejected")
                    .then(|| {
                        error?
                            .get("details")
                            .and_then(crate::content_guard::Violation::from_reply)
                    })
                    .flatten(),
                lock: (other == "lock_held")
                    .then(|| {
                        let details = error?.get("details")?;
                        let role = details["holder_role"].as_str()?;
                        let epoch = details["lease_epoch"].as_i64()?;
                        let status = details["status"].as_str()?;
                        (crate::names::is_valid_short_name(role)
                            && epoch > 0
                            && matches!(status, "held" | "holder_offline"))
                        .then(|| (role.to_owned(), epoch, status == "holder_offline"))
                    })
                    .flatten(),
                reason: field("reason"),
                earliest_purge_at: field("earliest_purge_at"),
                phase: field("phase"),
                job_id: field("job_id"),
                // Never fall back to `error.approval_url`: only the client-built
                // top-level `approval_url` from `call_with_token` is trusted.
                approval_url: response
                    .body
                    .get("approval_url")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            };
            WorkerFailure::Remote(Refusal {
                code: other.to_owned(),
                details: (details != ErrorDetails::default()).then(|| Box::new(details)),
            })
        }
    }
}

fn create_channel(
    cache: &mut TokenCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    body: &Value,
) -> Result<RemoteCreated, WorkerFailure> {
    let response = call_with_token(cache, identity, store, remote, |token| {
        remote.create_channel(&identity.origin, token, body)
    })?;
    match response.status {
        200 | 201 => {
            let created = parse_created(&response.body)?;
            Ok(created)
        }
        409 => Err(WorkerFailure::Remote(
            remote_code(&response).as_str().into(),
        )),
        _ => Err(remote_failure(&response)),
    }
}

fn parse_created(body: &Value) -> Result<RemoteCreated, WorkerFailure> {
    Ok(RemoteCreated {
        channel_id: body_string(body, "channel_id")?,
        agent_id: body_string(body, "agent_id")?,
        agent_name: body_string(body, "agent")?,
        generation: body_i64(body, "generation").unwrap_or(1),
        visible_from_seq: body_i64(body, "visible_from_seq").unwrap_or(1),
        replayed: body
            .get("replayed")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

fn join_preview(
    cache: &mut TokenCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    invite_id: &str,
    secret: &str,
) -> Result<RemotePreview, WorkerFailure> {
    let response = call_with_token(cache, identity, store, remote, |token| {
        remote.join_preview(&identity.origin, token, invite_id, secret)
    })?;
    if response.status != 200 {
        return Err(remote_failure(&response));
    }
    Ok(RemotePreview {
        origin: body_string(&response.body, "origin")?,
        org_id: body_string(&response.body, "org_id")?,
        org_name: body_string(&response.body, "org_name")?,
        channel_id: body_string(&response.body, "channel_id")?,
        channel_name: body_string(&response.body, "channel_name")?,
        display_name: optional_string(&response.body, "display_name"),
        inviter_account_id: optional_string(&response.body, "inviter_account_id"),
        offered_agent: optional_string(&response.body, "offered_agent"),
        history_policy: optional_string(&response.body, "history_policy"),
        visible_from_seq: body_i64(&response.body, "visible_from_seq").unwrap_or(1),
        expires_at: optional_string(&response.body, "expires_at"),
    })
}

fn join(
    cache: &mut TokenCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    invite_id: &str,
    secret: &str,
    expected_organisation: Option<&str>,
) -> Result<RemoteMembership, WorkerFailure> {
    // Preview first, without consuming the invitation, and refuse a different
    // organisation before the redeem request is sent.
    let preview = join_preview(cache, identity, store, remote, invite_id, secret)?;
    if Some(preview.org_id.as_str()) != expected_organisation {
        return Err(WorkerFailure::OrgMismatch);
    }
    let response = call_with_token(cache, identity, store, remote, |token| {
        remote.redeem(&identity.origin, token, invite_id, secret)
    })?;
    if response.status != 200 {
        return Err(remote_failure(&response));
    }
    parse_membership(&response.body)
}

fn parse_membership(body: &Value) -> Result<RemoteMembership, WorkerFailure> {
    Ok(RemoteMembership {
        channel_id: body_string(body, "channel_id")?,
        name: body_string(body, "name")?,
        agent_id: body_string(body, "agent_id")?,
        agent_name: body_string(body, "agent")?,
        generation: body_i64(body, "generation").unwrap_or(1),
        visible_from_seq: body_i64(body, "visible_from_seq").unwrap_or(1),
        history_policy: optional_string(body, "history_policy"),
    })
}

fn merge_reconcile_status(current: Option<WorkerStatus>, next: WorkerStatus) -> WorkerStatus {
    fn rank(status: &WorkerStatus) -> u8 {
        match status {
            WorkerStatus::Unchanged => 0,
            WorkerStatus::Connected => 1,
            WorkerStatus::Offline { .. } => 2,
            WorkerStatus::Locked => 3,
            WorkerStatus::ReauthRequired { error } if crate::profiles::is_revoked(Some(error)) => 5,
            WorkerStatus::ReauthRequired { .. } => 4,
        }
    }
    match current {
        Some(existing) if rank(&existing) >= rank(&next) => existing,
        _ => next,
    }
}

fn reconcile(
    cache: &mut TokenCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    full: bool,
    replay: &[ReplayRequest],
    known_remote_ids: &[String],
) -> Result<(ReconcileOutcome, WorkerStatus), WorkerFailure> {
    let mut replay_outcomes = Vec::new();
    let mut status: Option<WorkerStatus> = None;
    for item in replay {
        let response = match call_with_token(cache, identity, store, remote, |token| {
            remote.create_channel(&identity.origin, token, &item.body)
        }) {
            Ok(response) => response,
            Err(failure) => {
                let next_status = status_for(&failure);
                status = Some(merge_reconcile_status(status, next_status.clone()));
                // Keep the provisioning row for a later retry with the same
                // operation ID; never delete it on a transport failure.
                replay_outcomes.push(ReplayOutcome::Failed {
                    channel_id: item.channel_id.clone(),
                    error: failure_code(&failure),
                });
                if matches!(
                    next_status,
                    WorkerStatus::Locked | WorkerStatus::ReauthRequired { .. }
                ) {
                    break;
                }
                continue;
            }
        };
        match response.status {
            200 | 201 => {
                status = Some(merge_reconcile_status(status, WorkerStatus::Connected));
                match parse_created(&response.body) {
                    Ok(remote_created) => replay_outcomes.push(ReplayOutcome::Created {
                        channel_id: item.channel_id.clone(),
                        remote: remote_created,
                    }),
                    Err(failure) => replay_outcomes.push(ReplayOutcome::Failed {
                        channel_id: item.channel_id.clone(),
                        error: failure_code(&failure),
                    }),
                }
            }
            409 => {
                status = Some(merge_reconcile_status(status, WorkerStatus::Connected));
                replay_outcomes.push(ReplayOutcome::Conflict {
                    channel_id: item.channel_id.clone(),
                });
            }
            _ => {
                let failure = remote_failure(&response);
                let next_status = status_for(&failure);
                status = Some(merge_reconcile_status(status, next_status.clone()));
                replay_outcomes.push(ReplayOutcome::Failed {
                    channel_id: item.channel_id.clone(),
                    error: remote_code(&response),
                });
                if matches!(
                    next_status,
                    WorkerStatus::Locked | WorkerStatus::ReauthRequired { .. }
                ) {
                    break;
                }
            }
        }
    }

    // Stop immediately on auth loss or locked store even during a full list so
    // a subsequent `list_channels` error cannot discard revocation status or
    // completed replay outcomes (SC45-001).
    if let Some(existing) = status.as_ref()
        && matches!(
            existing,
            WorkerStatus::Locked | WorkerStatus::ReauthRequired { .. }
        )
    {
        return Ok((
            ReconcileOutcome {
                replay: replay_outcomes,
                channels: Vec::new(),
            },
            existing.clone(),
        ));
    }

    if !full {
        return Ok((
            ReconcileOutcome {
                replay: replay_outcomes,
                channels: Vec::new(),
            },
            status.unwrap_or(WorkerStatus::Unchanged),
        ));
    }

    let finish_failure = |failure: WorkerFailure,
                          status: Option<WorkerStatus>,
                          replay_outcomes: Vec<ReplayOutcome>|
     -> Result<(ReconcileOutcome, WorkerStatus), WorkerFailure> {
        let merged = merge_reconcile_status(status, status_for(&failure));
        if !replay_outcomes.is_empty() {
            Ok((
                ReconcileOutcome {
                    replay: replay_outcomes,
                    channels: Vec::new(),
                },
                merged,
            ))
        } else {
            Err(failure)
        }
    };

    let response = match call_with_token(cache, identity, store, remote, |token| {
        remote.list_channels(&identity.origin, token)
    }) {
        Ok(response) => response,
        Err(failure) => return finish_failure(failure, status, replay_outcomes),
    };
    if response.status != 200 {
        return finish_failure(remote_failure(&response), status, replay_outcomes);
    }
    status = Some(merge_reconcile_status(status, WorkerStatus::Connected));
    let channels = match response
        .body
        .get("channels")
        .and_then(Value::as_array)
        .cloned()
    {
        Some(channels) => channels,
        None => return finish_failure(WorkerFailure::InvalidResponse, status, replay_outcomes),
    };
    let mut summaries = Vec::with_capacity(channels.len());
    for channel in &channels {
        let remote_channel_id = match body_string(channel, "channel_id") {
            Ok(id) => id,
            Err(failure) => return finish_failure(failure, status, replay_outcomes),
        };
        let name = match body_string(channel, "name") {
            Ok(name) => name,
            Err(failure) => return finish_failure(failure, status, replay_outcomes),
        };
        let known = known_remote_ids.contains(&remote_channel_id);
        let agents = if known {
            Vec::new()
        } else {
            let found = match remote_agents(
                cache,
                identity,
                store,
                remote,
                &remote_channel_id,
                identity.account_id.as_deref(),
            ) {
                Ok(found) => found,
                Err(failure) => return finish_failure(failure, status, replay_outcomes),
            };
            // Stored without its agent it could not be used. The next list
            // finds it again.
            let Some(found) = found else { continue };
            found
        };
        summaries.push(RemoteChannelSummary {
            remote_channel_id,
            name,
            generation: body_i64(channel, "generation").unwrap_or(1),
            visible_from_seq: body_i64(channel, "visible_from_seq").unwrap_or(1),
            known,
            agents,
        });
    }
    Ok((
        ReconcileOutcome {
            replay: replay_outcomes,
            channels: summaries,
        },
        status.unwrap_or(WorkerStatus::Connected),
    ))
}

/// Fetch one channel roster as a bounded JSON body.
fn fetch_roster(
    cache: &mut TokenCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    channel_id: &str,
) -> Result<Value, WorkerFailure> {
    let response = call_with_token(cache, identity, store, remote, |token| {
        remote.channel_roster(&identity.origin, token, channel_id)
    })?;
    if response.status != 200 {
        return Err(remote_failure(&response));
    }
    Ok(response.body)
}

/// Run one authenticated JSON operation and return the server body.
fn remote_body<F>(
    cache: &mut TokenCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    mut call: F,
) -> Result<Value, WorkerFailure>
where
    F: FnMut(&str) -> Result<HttpResponse, ClientError>,
{
    let response = call_with_token(cache, identity, store, remote, &mut call)?;
    if !(200..300).contains(&response.status) {
        return Err(remote_failure(&response));
    }
    Ok(response.body)
}

/// Read the bounded coordination view (F-034).
fn coordination_read(
    cache: &mut TokenCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    channel_id: &str,
) -> Result<Value, WorkerFailure> {
    remote_body(cache, identity, store, remote, |token| {
        remote.coordination_read(&identity.origin, token, channel_id)
    })
}

/// Settle one mutation whose write call ended without an answer. The receipt
/// lookup reuses the same operation ID the mutation carried: a found
/// account-keyed mutation receipt is the committed result, and a missing or
/// unusable answer leaves the outcome uncertain (exit 7), never success or
/// failure (S4-R1, S6 sprint review finding 1).
fn settle_mutation(
    cache: &mut TokenCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    operation_id: &str,
) -> Result<Value, ReportedFailure> {
    let response = match call_with_token(cache, identity, store, remote, |token| {
        remote.fetch_operation(&identity.origin, token, operation_id)
    }) {
        Ok(response) => response,
        Err(failure) => return Err(ReportedFailure::uncertain_from(&failure)),
    };
    if response.status != 200 {
        let failure = remote_failure(&response);
        return Err(ReportedFailure::uncertain_from(&failure));
    }
    let Some(mut result) = response
        .body
        .get("result")
        .filter(|result| result.is_object())
        .cloned()
    else {
        // A message receipt cannot prove this mutation committed.
        return Err(ReportedFailure::from(WorkerFailure::Uncertain));
    };
    result["replayed"] = serde_json::json!(true);
    Ok(result)
}

/// Run one mutation and reconcile a lost response through the same operation
/// ID. A refusal with an answer keeps its own error; a transport failure may
/// have committed, so it is settled from the receipt or reported uncertain.
fn mutation_with_recovery<F>(
    cache: &mut TokenCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    operation_id: &str,
    call: F,
) -> Result<Value, ReportedFailure>
where
    F: FnMut(&str) -> Result<HttpResponse, ClientError>,
{
    match remote_body(cache, identity, store, remote, call) {
        Ok(body) => Ok(body),
        Err(WorkerFailure::Unavailable | WorkerFailure::Uncertain) => {
            settle_mutation(cache, identity, store, remote, operation_id)
        }
        Err(failure) => Err(ReportedFailure::from(failure)),
    }
}

/// Read the current revision (and lease or receipt) before one transition. The
/// server remains the authority; the read only supplies the revision the
/// caller must present.
/// Run one session-bound remote call, evicting and renewing a cached session
/// once if the server rejects it with `session_closed`.
#[allow(clippy::too_many_arguments)]
fn with_session_retry<T>(
    cache: &mut TokenCache,
    sessions: &mut SessionCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    channel_id: &str,
    agent_id: &str,
    mut run: impl FnMut(&mut TokenCache, &str) -> Result<T, ReportedFailure>,
) -> Result<T, ReportedFailure> {
    let session_id = ensure_session(
        cache, sessions, identity, store, remote, channel_id, agent_id,
    )?;
    match run(cache, &session_id) {
        Err(ReportedFailure {
            failure: WorkerFailure::Remote(refusal),
            ..
        }) if refusal == "session_closed" => {
            let fresh = renew_session(
                cache,
                sessions,
                identity,
                store,
                remote,
                channel_id,
                agent_id,
                &session_id,
            )?;
            run(cache, &fresh)
        }
        other => other,
    }
}

#[allow(clippy::too_many_arguments)]
fn coordination_transition(
    cache: &mut TokenCache,
    sessions: &mut SessionCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    channel_id: &str,
    agent_id: &str,
    action: &str,
    operation_id: &str,
    event_id: Option<&str>,
) -> Result<Value, ReportedFailure> {
    with_session_retry(
        cache,
        sessions,
        identity,
        store,
        remote,
        channel_id,
        agent_id,
        |cache, session_id| {
            let state = match (action, event_id) {
                ("acknowledge", Some(event_id)) => {
                    remote_body(cache, identity, store, remote, |token| {
                        remote.coordination_read_for_event(
                            &identity.origin,
                            token,
                            channel_id,
                            event_id,
                        )
                    })?
                }
                _ => coordination_read(cache, identity, store, remote, channel_id)?,
            };
            let revision = state
                .pointer("/coordinator/revision")
                .and_then(Value::as_i64)
                .ok_or(WorkerFailure::InvalidResponse)?;
            let body = match action {
                "request" => serde_json::json!({
                    "operation_id": operation_id,
                    "session_id": session_id,
                    "revision": revision,
                }),
                "release" => {
                    let holder = state
                        .pointer("/coordinator/holder_agent_id")
                        .and_then(Value::as_str)
                        .filter(|holder| *holder == agent_id)
                        .ok_or_else(|| WorkerFailure::Remote("not_coordinator".into()))?;
                    // A holder has no lease after a grant by an administrator, or once
                    // its computer slept. The server gives one to its present session.
                    let taken_up;
                    let lease = match state.get("lease").filter(|lease| !lease.is_null()) {
                        Some(lease) => lease,
                        None => {
                            let body = serde_json::json!({
                                "operation_id": uuid::Uuid::new_v4().to_string(),
                                "session_id": session_id,
                                "holder_agent_id": holder,
                                "revision": revision,
                            });
                            taken_up = remote_body(cache, identity, store, remote, |token| {
                                remote.coordination_action(
                                    &identity.origin,
                                    token,
                                    channel_id,
                                    "lease",
                                    &body,
                                )
                            })?;
                            &taken_up
                        }
                    };
                    let lease_id = lease
                        .get("lease_id")
                        .and_then(Value::as_str)
                        .ok_or(WorkerFailure::InvalidResponse)?;
                    let fencing = lease
                        .get("fencing")
                        .and_then(Value::as_i64)
                        .ok_or(WorkerFailure::InvalidResponse)?;
                    serde_json::json!({
                        "operation_id": operation_id,
                        "session_id": session_id,
                        "holder_agent_id": holder,
                        "revision": revision,
                        "lease_id": lease_id,
                        "fencing": fencing,
                    })
                }
                "acknowledge" => {
                    let event_id = event_id.ok_or(WorkerFailure::InvalidResponse)?;
                    let receipts = state
                        .get("receipts")
                        .and_then(Value::as_array)
                        .ok_or(WorkerFailure::InvalidResponse)?;
                    let receipt = receipts
                        .iter()
                        .find(|receipt| {
                            receipt.get("event_id").and_then(Value::as_str) == Some(event_id)
                                && receipt_is_for(receipt, Some(agent_id))
                        })
                        .ok_or_else(|| WorkerFailure::Remote("not_found".into()))?;
                    let revision = receipt
                        .get("revision")
                        .and_then(Value::as_i64)
                        .ok_or(WorkerFailure::InvalidResponse)?;
                    serde_json::json!({
                        "operation_id": operation_id,
                        "event_id": event_id,
                        "revision": revision,
                        "session_id": session_id,
                    })
                }
                _ => return Err(WorkerFailure::InvalidResponse.into()),
            };
            mutation_with_recovery(cache, identity, store, remote, operation_id, |token| {
                remote.coordination_action(&identity.origin, token, channel_id, action, &body)
            })
        },
    )
}

/// Whether a notice was sent to this agent. The server lists the notices of
/// every agent the account runs in the channel; an older one names none.
pub(crate) fn receipt_is_for(receipt: &Value, agent_id: Option<&str>) -> bool {
    match (
        receipt.get("recipient_agent_id").and_then(Value::as_str),
        agent_id,
    ) {
        (Some(recipient), Some(agent_id)) => recipient == agent_id,
        _ => true,
    }
}

/// Read the current revision before an admin grant; the server checks the
/// target and authority.
#[allow(clippy::too_many_arguments)]
fn coordination_grant(
    cache: &mut TokenCache,
    sessions: &mut SessionCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    channel_id: &str,
    agent_id: &str,
    target_agent_id: &str,
    operation_id: &str,
) -> Result<Value, ReportedFailure> {
    with_session_retry(
        cache,
        sessions,
        identity,
        store,
        remote,
        channel_id,
        agent_id,
        |cache, session_id| {
            let state = coordination_read(cache, identity, store, remote, channel_id)?;
            let revision = state
                .pointer("/coordinator/revision")
                .and_then(Value::as_i64)
                .ok_or(WorkerFailure::InvalidResponse)?;
            let body = serde_json::json!({
                "operation_id": operation_id,
                "session_id": session_id,
                "target_agent_id": target_agent_id,
                "revision": revision,
            });
            mutation_with_recovery(cache, identity, store, remote, operation_id, |token| {
                remote.coordination_action(&identity.origin, token, channel_id, "grant", &body)
            })
        },
    )
}

/// One expiring transfer preview. The worker injects the session ID it just
/// ensured; the service never supplies an identity the session does not bind.
#[allow(clippy::too_many_arguments)]
fn transition_preview(
    cache: &mut TokenCache,
    sessions: &mut SessionCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    channel_id: &str,
    agent_id: &str,
    body: Value,
) -> Result<Value, ReportedFailure> {
    // An override is the act of an administrator, not of an agent.
    if body["action"] == "override" {
        return remote_body(cache, identity, store, remote, |token| {
            remote.transition_preview(&identity.origin, token, channel_id, &body)
        })
        .map_err(ReportedFailure::from);
    }
    with_session_retry(
        cache,
        sessions,
        identity,
        store,
        remote,
        channel_id,
        agent_id,
        |cache, session_id| {
            let mut request_body = body.clone();
            request_body["session_id"] = serde_json::json!(session_id);
            remote_body(cache, identity, store, remote, |token| {
                remote.transition_preview(&identity.origin, token, channel_id, &request_body)
            })
            .map_err(ReportedFailure::from)
        },
    )
}

/// Apply one preview. The worker injects the session and the operation ID so a
/// lost response can be recovered through `GET /v1/operations/{operation_id}`.
#[allow(clippy::too_many_arguments)]
fn transition_apply(
    cache: &mut TokenCache,
    sessions: &mut SessionCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    channel_id: &str,
    agent_id: &str,
    body: Value,
    operation_id: &str,
) -> Result<Value, ReportedFailure> {
    with_session_retry(
        cache,
        sessions,
        identity,
        store,
        remote,
        channel_id,
        agent_id,
        |cache, session_id| {
            let mut request_body = body.clone();
            request_body["session_id"] = serde_json::json!(session_id);
            request_body["operation_id"] = serde_json::json!(operation_id);
            mutation_with_recovery(cache, identity, store, remote, operation_id, |token| {
                remote.transition_apply(&identity.origin, token, channel_id, &request_body)
            })
        },
    )
}

/// Leave the caller's whole account from one channel (F-039). The body carries
/// the operation ID and an optional admin transfer target; the server derives
/// the account and device from the access token. A lost response is settled
/// through the same operation ID.
fn account_leave(
    cache: &mut TokenCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    channel_id: &str,
    body: Value,
    operation_id: &str,
) -> Result<Value, ReportedFailure> {
    mutation_with_recovery(cache, identity, store, remote, operation_id, |token| {
        remote.account_leave(&identity.origin, token, channel_id, &body)
    })
}

/// One account-keyed transfer or leave receipt for the operator terminal
/// (F-038). It returns the server's bounded receipt body (IDs, kind, a state
/// word and timestamps) and never a body, reason or reference.
fn fetch_receipt(
    cache: &mut TokenCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    operation_id: &str,
) -> Result<Value, WorkerFailure> {
    let response = call_with_token(cache, identity, store, remote, |token| {
        remote.fetch_operation(&identity.origin, token, operation_id)
    })?;
    match response.status {
        200 => {
            let body = response.body;
            let object = body
                .as_object()
                .ok_or(WorkerFailure::InvalidResponse)?
                .clone();
            // Keep only the documented receipt fields; never echo an unknown
            // server field into the terminal.
            let mut receipt = serde_json::Map::new();
            for key in [
                "operation_id",
                "channel_id",
                "message_id",
                "seq",
                "kind",
                "result",
                "created_at",
            ] {
                if let Some(value) = object.get(key)
                    && !value.is_null()
                {
                    receipt.insert(key.to_owned(), value.clone());
                }
            }
            Ok(Value::Object(receipt))
        }
        404 => Err(WorkerFailure::Remote("not_found".into())),
        _ => Err(remote_failure(&response)),
    }
}

/// Find this person's agents in a remote channel roster. The account ID comes
/// from the verified profile row; caller-supplied identity is never used.
/// `None` means that the roster could not be read; an authentication failure is
/// propagated so only this profile pauses.
fn remote_agents(
    cache: &mut TokenCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    channel_id: &str,
    account_id: Option<&str>,
) -> Result<Option<Vec<(String, String)>>, WorkerFailure> {
    let Some(account_id) = account_id else {
        return Ok(Some(Vec::new()));
    };
    let response = match call_with_token(cache, identity, store, remote, |token| {
        remote.channel_roster(&identity.origin, token, channel_id)
    }) {
        Ok(response) => response,
        Err(
            WorkerFailure::Unavailable | WorkerFailure::Remote(_) | WorkerFailure::InvalidResponse,
        ) => {
            return Ok(None);
        }
        Err(failure) => return Err(failure),
    };
    if response.status != 200 {
        let failure = remote_failure(&response);
        return match failure {
            WorkerFailure::GrantRevoked
            | WorkerFailure::ReauthRequired
            | WorkerFailure::Locked
            | WorkerFailure::MissingSecret => Err(failure),
            _ => Ok(None),
        };
    }
    let agents = response
        .body
        .get("agents")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut own = Vec::new();
    for agent in agents {
        let active = agent["state"]
            .as_str()
            .is_none_or(|state| state == "active");
        if active && agent.get("account_id").and_then(Value::as_str) == Some(account_id) {
            own.push((
                body_string(&agent, "agent_id")?,
                body_string(&agent, "name")?,
            ));
        }
    }
    Ok(Some(own))
}

/// Ensure a cached, open server agent session for one remote channel and agent.
/// A session older than `SESSION_RENEW_AFTER` is renewed; a session the server
/// reports closed is replaced. The session ID lives only in worker memory.
fn ensure_session(
    cache: &mut TokenCache,
    sessions: &mut SessionCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    channel_id: &str,
    agent_id: &str,
) -> Result<String, WorkerFailure> {
    let starting = Arc::clone(&sessions.starting);
    let _starting = starting.lock().unwrap_or_else(PoisonError::into_inner);
    find_or_start_session(
        cache, sessions, identity, store, remote, channel_id, agent_id,
    )
}

/// The work of `ensure_session`. The caller holds `SessionCache::starting`.
fn find_or_start_session(
    cache: &mut TokenCache,
    sessions: &mut SessionCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    channel_id: &str,
    agent_id: &str,
) -> Result<String, WorkerFailure> {
    let key = session_key(channel_id, agent_id);
    let existing = sessions.known().get(&key).cloned();
    if let Some(existing) = existing {
        if existing.is_fresh(SystemTime::now()) {
            return Ok(existing.session_id);
        }
        let session_id = existing.session_id;
        let response = call_with_token(cache, identity, store, remote, |token| {
            remote.heartbeat_session(&identity.origin, token, &session_id)
        })?;
        match response.status {
            200 => {
                if let Some(entry) = sessions.known().get_mut(&key) {
                    entry.last_seen = SystemTime::now();
                }
                return Ok(session_id);
            }
            404 | 409 => {
                // The server already ended or does not know this session; there
                // is nothing left to end before a fresh one is created.
                sessions.known().remove(&key);
            }
            _ => return Err(remote_failure(&response)),
        }
    }

    let body = serde_json::json!({
        "channel_id": channel_id,
        "agent_id": agent_id,
        "tool_label": "postquay",
    });
    let response = call_with_token(cache, identity, store, remote, |token| {
        remote.create_session(&identity.origin, token, &body)
    })?;
    if !(200..300).contains(&response.status) {
        return Err(remote_failure(&response));
    }
    let session_id = body_string(&response.body, "session_id")?;
    sessions.known().insert(
        key,
        CachedSession {
            session_id: session_id.clone(),
            last_seen: SystemTime::now(),
        },
    );
    Ok(session_id)
}

/// Replace the session the server refused. Another thread of this profile may
/// have replaced it already, and then its session is used: starting one more
/// would end that one on the server.
#[allow(clippy::too_many_arguments)] // The worker state is passed explicitly for testability.
fn renew_session(
    cache: &mut TokenCache,
    sessions: &mut SessionCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    channel_id: &str,
    agent_id: &str,
    refused: &str,
) -> Result<String, WorkerFailure> {
    let starting = Arc::clone(&sessions.starting);
    let _starting = starting.lock().unwrap_or_else(PoisonError::into_inner);
    let key = session_key(channel_id, agent_id);
    sessions
        .known()
        .retain(|known, session| *known != key || session.session_id != refused);
    find_or_start_session(
        cache, sessions, identity, store, remote, channel_id, agent_id,
    )
}

/// End every cached session for one remote channel, one per agent. A replaced
/// session is ended before it is forgotten, so a stopped channel leaves no open
/// session behind.
fn end_session(
    cache: &mut TokenCache,
    sessions: &mut SessionCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    channel_id: &str,
) -> Result<(), WorkerFailure> {
    // Wait for a session that is being started, so it is ended as well.
    let starting = Arc::clone(&sessions.starting);
    let _starting = starting.lock().unwrap_or_else(PoisonError::into_inner);
    let keys: Vec<(String, String)> = sessions
        .known()
        .keys()
        .filter(|(channel, _)| channel == channel_id)
        .cloned()
        .collect();
    for key in keys {
        let entry = sessions.known().get(&key).cloned();
        let Some(entry) = entry else {
            continue;
        };
        let response = call_with_token(cache, identity, store, remote, |token| {
            remote.end_session(&identity.origin, token, &entry.session_id)
        })?;
        match response.status {
            200 | 204 | 404 | 409 => {
                sessions.known().remove(&key);
            }
            // Keep the entry on a transport or server error so a later stop or
            // heartbeat can end it instead of forgetting it.
            _ => return Err(remote_failure(&response)),
        }
    }
    Ok(())
}

fn publish_body(request: &PublishRequest, session_id: &str) -> Value {
    let attachments: Vec<Value> = request
        .attachments
        .iter()
        .map(|attachment| {
            serde_json::json!({
                "upload_id": attachment.upload_id,
                "manifest_index": attachment.manifest_index,
                "name": attachment.name,
                "size_bytes": attachment.size_bytes,
                "sha256": attachment.sha256,
            })
        })
        .collect();
    let mut body = serde_json::json!({
        "message_id": request.message_id,
        "operation_id": request.operation_id,
        "generation": request.generation,
        "session_id": session_id,
        "kind": request.kind,
        "recipient": request.recipient,
        "reply_to": request.reply_to,
        "subject": request.subject,
        "body": request.body,
        "attachments": attachments,
    });
    if !request.evidence.is_empty() {
        body["evidence"] = crate::attachments::evidence_json(&request.evidence);
    }
    if let (Some(lease_id), Some(fencing)) = (&request.lease_id, request.fencing) {
        body["lease_id"] = serde_json::json!(lease_id);
        body["fencing"] = serde_json::json!(fencing);
    }
    body
}

fn parse_published(response: &HttpResponse) -> Result<(String, i64, bool), WorkerFailure> {
    Ok((
        body_string(&response.body, "message_id")?,
        body_i64(&response.body, "seq").ok_or(WorkerFailure::InvalidResponse)?,
        response
            .body
            .get("replayed")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    ))
}

/// The server took the message, so an answer nobody can read — or one naming
/// another message (LC49C-001) — leaves it uncertain for receipt reconciliation.
fn read_published(
    response: &HttpResponse,
    expected_message_id: &str,
) -> Result<(String, i64, bool), WorkerFailure> {
    let (message_id, seq, replayed) =
        parse_published(response).map_err(|_| WorkerFailure::Uncertain)?;
    if message_id != expected_message_id {
        return Err(WorkerFailure::Uncertain);
    }
    Ok((message_id, seq, replayed))
}

/// One publish attempt. A response is definitive only when it is a 2xx or
/// carries a server `error.code`. A transport error, or a response without a
/// server code (for example a 502 or 504 from a proxy), may follow a commit and
/// is treated as ambiguous.
enum PublishAttempt {
    Published(HttpResponse),
    Refused(WorkerFailure),
    Ambiguous,
}

fn fetch_content_policy(
    cache: &mut TokenCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    channel_id: &str,
) -> Result<crate::content_guard::Policy, WorkerFailure> {
    remote_body(cache, identity, store, remote, |token| {
        remote.content_policy(
            &identity.origin,
            token,
            &serde_json::json!({
                "action": "get", "channel_id": channel_id,
            }),
        )
    })
    .and_then(|policy| {
        serde_json::from_value::<crate::content_guard::ScopedRules>(policy)
            .map_err(|_| WorkerFailure::InvalidResponse)?
            .compile()
            .map_err(|_| WorkerFailure::InvalidResponse)
    })
}

fn content_refusal(violation: crate::content_guard::Violation) -> WorkerFailure {
    WorkerFailure::Remote(Refusal {
        code: "content_policy_rejected".into(),
        details: Some(Box::new(ErrorDetails {
            violation: Some(violation),
            ..ErrorDetails::default()
        })),
    })
}

fn attempt_publish(
    cache: &mut TokenCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    channel_id: &str,
    body: &Value,
) -> PublishAttempt {
    let policy = match fetch_content_policy(cache, identity, store, remote, channel_id) {
        Ok(policy) => policy,
        Err(error) => return PublishAttempt::Refused(error),
    };
    for (name, field) in [
        ("subject", crate::content_guard::Field::Subject),
        ("body", crate::content_guard::Field::Body),
    ] {
        if let Some(text) = body[name].as_str()
            && let Err(violation) = policy.scan(field, text, None)
        {
            return PublishAttempt::Refused(content_refusal(violation));
        }
    }
    match call_with_token(cache, identity, store, remote, |token| {
        remote.publish_message(&identity.origin, token, channel_id, body)
    }) {
        Ok(response) if (200..300).contains(&response.status) => {
            PublishAttempt::Published(response)
        }
        Ok(response) => {
            // Only a 4xx refusal, or the documented 503 `queue_full` that
            // means the writer never took the request, is definitive. Any
            // other 5xx may follow a commit and enters the S4-R1 procedure.
            let code = crate::client::http::server_error_code(&response.body);
            let definitive = code.is_some()
                && ((400..500).contains(&response.status)
                    || (response.status == 503 && code == Some("queue_full")));
            if definitive {
                PublishAttempt::Refused(remote_failure(&response))
            } else {
                PublishAttempt::Ambiguous
            }
        }
        Err(WorkerFailure::Unavailable) => PublishAttempt::Ambiguous,
        // A second 401, a locked or missing credential store, or an
        // unparseable token response means this attempt did not commit.
        Err(failure) => PublishAttempt::Refused(failure),
    }
}

/// Publish one staged message. A transport failure after the request may have
/// been sent starts the bounded S4-R1 procedure: receipt lookup first, then at
/// most two identical re-posts with the same operation and message IDs. A
/// session the server reports closed is replaced once and the identical body is
/// re-posted with the same IDs.
#[cfg(test)]
fn publish_message(
    cache: &mut TokenCache,
    sessions: &mut SessionCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    request: &PublishRequest,
) -> Result<(String, i64, bool), WorkerFailure> {
    publish_message_reported(cache, sessions, identity, store, remote, request)
        .map_err(|reported| reported.failure)
}

fn publish_message_reported(
    cache: &mut TokenCache,
    sessions: &mut SessionCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    request: &PublishRequest,
) -> Result<(String, i64, bool), ReportedFailure> {
    let session_id = ensure_session(
        cache,
        sessions,
        identity,
        store,
        remote,
        &request.channel_id,
        &request.agent_id,
    )?;
    match attempt_publish(
        cache,
        identity,
        store,
        remote,
        &request.channel_id,
        &publish_body(request, &session_id),
    ) {
        PublishAttempt::Published(response) => {
            read_published(&response, &request.message_id).map_err(ReportedFailure::from)
        }
        PublishAttempt::Refused(WorkerFailure::Remote(code)) if code == "session_closed" => {
            let session_id = renew_session(
                cache,
                sessions,
                identity,
                store,
                remote,
                &request.channel_id,
                &request.agent_id,
                &session_id,
            )?;
            match attempt_publish(
                cache,
                identity,
                store,
                remote,
                &request.channel_id,
                &publish_body(request, &session_id),
            ) {
                PublishAttempt::Published(response) => {
                    read_published(&response, &request.message_id).map_err(ReportedFailure::from)
                }
                PublishAttempt::Refused(failure) => Err(ReportedFailure::from(failure)),
                PublishAttempt::Ambiguous => reconcile_publish(
                    cache,
                    sessions,
                    identity,
                    store,
                    remote,
                    request,
                    &session_id,
                    true,
                ),
            }
        }
        PublishAttempt::Refused(failure) => Err(ReportedFailure::from(failure)),
        PublishAttempt::Ambiguous => reconcile_publish(
            cache,
            sessions,
            identity,
            store,
            remote,
            request,
            &session_id,
            false,
        ),
    }
}

/// The in-command recovery for a publish that may have committed. Every
/// non-definitive answer leaves the send uncertain; it is never reported as a
/// clean failure once the request may have reached the server. Auth loss or
/// device revocation encountered while reconciling is still propagated on
/// `WorkerReport.status` so S4-R3 revocation holding triggers immediately
/// (SC51-001).
#[allow(clippy::too_many_arguments)] // The worker state is passed explicitly for testability.
fn reconcile_publish(
    cache: &mut TokenCache,
    sessions: &mut SessionCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    request: &PublishRequest,
    session_id: &str,
    session_refreshed: bool,
) -> Result<(String, i64, bool), ReportedFailure> {
    match fetch_operation(
        cache,
        identity,
        store,
        remote,
        &request.channel_id,
        &request.agent_id,
        &request.message_id,
        &request.operation_id,
    ) {
        Ok(Some((message_id, seq))) => return Ok((message_id, seq, true)),
        Ok(None) => {}
        // A 401 whose refresh failed, a locked store, a 5xx or an unparseable
        // response cannot settle whether the POST committed, but auth-loss
        // status is preserved for profile state and S4-R3 holding (SC51-001).
        Err(failure) => return Err(ReportedFailure::uncertain_from(&failure)),
    }

    let mut session_id = session_id.to_owned();
    let mut session_refreshed = session_refreshed;
    let mut reposts = 0;
    while reposts < 2 {
        reposts += 1;
        let jitter = rand::random::<u64>() % 100;
        thread::sleep(Duration::from_millis(50 + jitter));
        match attempt_publish(
            cache,
            identity,
            store,
            remote,
            &request.channel_id,
            &publish_body(request, &session_id),
        ) {
            PublishAttempt::Published(response) => {
                return read_published(&response, &request.message_id)
                    .map_err(ReportedFailure::from);
            }
            PublishAttempt::Refused(WorkerFailure::Remote(code))
                if code == "session_closed" && !session_refreshed =>
            {
                session_refreshed = true;
                session_id = match renew_session(
                    cache,
                    sessions,
                    identity,
                    store,
                    remote,
                    &request.channel_id,
                    &request.agent_id,
                    &session_id,
                ) {
                    Ok(session_id) => session_id,
                    // The first POST may still have committed; a failed session
                    // refresh cannot settle it.
                    Err(failure) => return Err(ReportedFailure::uncertain_from(&failure)),
                };
                // The closed session refused this attempt before it could
                // commit, so it does not use one of the two content re-posts.
                reposts -= 1;
            }
            // The server refuses some requests before it looks for a repeat, so
            // a refusal here does not prove that an earlier POST was lost. The
            // receipt does.
            PublishAttempt::Refused(WorkerFailure::Remote(code)) => {
                return match fetch_operation(
                    cache,
                    identity,
                    store,
                    remote,
                    &request.channel_id,
                    &request.agent_id,
                    &request.message_id,
                    &request.operation_id,
                ) {
                    Ok(Some((message_id, seq))) => Ok((message_id, seq, true)),
                    Ok(None) => Err(ReportedFailure::from(WorkerFailure::Remote(code))),
                    Err(failure) => Err(ReportedFailure::uncertain_from(&failure)),
                };
            }
            PublishAttempt::Refused(failure) => {
                return Err(ReportedFailure::uncertain_from(&failure));
            }
            PublishAttempt::Ambiguous => {}
        }
    }
    Err(ReportedFailure::from(WorkerFailure::Uncertain))
}

#[allow(clippy::too_many_arguments)] // One manifest entry is explicit; grouping hides the wire fields.
fn reserve_upload(
    cache: &mut TokenCache,
    sessions: &mut SessionCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    channel_id: &str,
    agent_id: &str,
    operation_id: &str,
    message_id: &str,
    generation: i64,
    manifest_index: i64,
    name: &str,
    size_bytes: u64,
    sha256: &str,
) -> Result<(String, u64, Option<String>), WorkerFailure> {
    let session_id = ensure_session(
        cache, sessions, identity, store, remote, channel_id, agent_id,
    )?;
    let mut body = serde_json::json!({
        "operation_id": operation_id,
        "message_id": message_id,
        "generation": generation,
        "session_id": session_id,
        "manifest_index": manifest_index,
        "name": name,
        "size_bytes": size_bytes,
        "sha256": sha256,
    });
    let mut response = call_with_token(cache, identity, store, remote, |token| {
        remote.reserve_upload(&identity.origin, token, channel_id, &body)
    })?;
    // As for a message without files: a new session, or why there is none.
    if matches!(remote_failure(&response), WorkerFailure::Remote(code) if code == "session_closed")
    {
        body["session_id"] = Value::String(renew_session(
            cache,
            sessions,
            identity,
            store,
            remote,
            channel_id,
            agent_id,
            &session_id,
        )?);
        response = call_with_token(cache, identity, store, remote, |token| {
            remote.reserve_upload(&identity.origin, token, channel_id, &body)
        })?;
    }
    match response.status {
        200 | 201 => {
            let upload_id = body_string(&response.body, "upload_id")?;
            let offset = response
                .body
                .get("offset")
                .and_then(Value::as_u64)
                .ok_or(WorkerFailure::InvalidResponse)?;
            Ok((
                upload_id,
                offset,
                optional_string(&response.body, "expires_at"),
            ))
        }
        _ => Err(remote_failure(&response)),
    }
}

#[allow(clippy::too_many_arguments)] // The worker state is passed explicitly.
fn upload_chunk(
    cache: &mut TokenCache,
    sessions: &mut SessionCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    channel_id: &str,
    agent_id: &str,
    upload_id: &str,
    offset: u64,
    bytes: &[u8],
) -> Result<u64, WorkerFailure> {
    // Every chunk rechecks the caller's session state before the request
    // (S5-R8); the server rechecks the token, grant and membership itself.
    ensure_session(
        cache, sessions, identity, store, remote, channel_id, agent_id,
    )?;
    let response = call_with_token(cache, identity, store, remote, |token| {
        remote.upload_chunk(&identity.origin, token, upload_id, offset, bytes)
    })?;
    match response.status {
        200 => response
            .body
            .get("offset")
            .and_then(Value::as_u64)
            .ok_or(WorkerFailure::InvalidResponse),
        413 => Err(WorkerFailure::Remote("request_too_large".into())),
        409 => Err(WorkerFailure::Remote(
            remote_code(&response).as_str().into(),
        )),
        // A route timeout or a proxy's own timeout/gateway error is retryable:
        // the server's durable offset is authoritative, so the service resumes
        // through the status route instead of failing the send and releasing
        // the spool copy.
        408 | 502 | 503 | 504 => Err(WorkerFailure::Unavailable),
        _ => Err(remote_failure(&response)),
    }
}

#[allow(clippy::too_many_arguments)] // The worker state is passed explicitly.
fn upload_status(
    cache: &mut TokenCache,
    sessions: &mut SessionCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    channel_id: &str,
    agent_id: &str,
    upload_id: &str,
) -> Result<(u64, String, u64, String, Option<String>), WorkerFailure> {
    ensure_session(
        cache, sessions, identity, store, remote, channel_id, agent_id,
    )?;
    let response = call_with_token(cache, identity, store, remote, |token| {
        remote.upload_status(&identity.origin, token, upload_id)
    })?;
    match response.status {
        200 => Ok((
            response
                .body
                .get("offset")
                .and_then(Value::as_u64)
                .ok_or(WorkerFailure::InvalidResponse)?,
            body_string(&response.body, "state")?,
            response
                .body
                .get("size_bytes")
                .and_then(Value::as_u64)
                .ok_or(WorkerFailure::InvalidResponse)?,
            body_string(&response.body, "sha256")?,
            optional_string(&response.body, "expires_at"),
        )),
        404 => Err(WorkerFailure::Remote("not_found".into())),
        410 => Err(WorkerFailure::Remote("upload_expired".into())),
        _ => Err(remote_failure(&response)),
    }
}

#[allow(clippy::too_many_arguments)] // The worker state is passed explicitly.
fn complete_upload(
    cache: &mut TokenCache,
    sessions: &mut SessionCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    channel_id: &str,
    agent_id: &str,
    upload_id: &str,
) -> Result<(String, u64, String), WorkerFailure> {
    ensure_session(
        cache, sessions, identity, store, remote, channel_id, agent_id,
    )?;
    let response = call_with_token(cache, identity, store, remote, |token| {
        remote.complete_upload(&identity.origin, token, upload_id)
    })?;
    match response.status {
        200 => Ok((
            body_string(&response.body, "blob_id")?,
            response
                .body
                .get("size_bytes")
                .and_then(Value::as_u64)
                .ok_or(WorkerFailure::InvalidResponse)?,
            body_string(&response.body, "sha256")?,
        )),
        400 => Err(WorkerFailure::Remote(
            remote_code(&response).as_str().into(),
        )),
        409 | 410 | 404 => Err(remote_failure(&response)),
        // Completion may be answered by the server's 600 s route or by a proxy
        // timeout. Treat it as a broken link so the service resumes from the
        // durable server state rather than failing the send.
        408 | 502 | 503 | 504 => Err(WorkerFailure::Unavailable),
        _ => Err(remote_failure(&response)),
    }
}

#[allow(clippy::too_many_arguments)] // The worker state is passed explicitly.
fn cancel_upload(
    cache: &mut TokenCache,
    sessions: &mut SessionCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    channel_id: &str,
    agent_id: &str,
    upload_id: &str,
) -> Result<(), WorkerFailure> {
    ensure_session(
        cache, sessions, identity, store, remote, channel_id, agent_id,
    )?;
    let response = call_with_token(cache, identity, store, remote, |token| {
        remote.cancel_upload(&identity.origin, token, upload_id)
    })?;
    match response.status {
        204 | 200 => Ok(()),
        _ => Err(remote_failure(&response)),
    }
}

/// Lets something through at once and then at most once a second.
#[derive(Default)]
struct OncePerSecond(Option<Instant>);

impl OncePerSecond {
    fn is_due(&mut self, now: Instant) -> bool {
        let due = self
            .0
            .is_none_or(|last| now.duration_since(last) >= Duration::from_secs(1));
        if due {
            self.0 = Some(now);
        }
        due
    }
}

/// Stream one attachment into the private cache. The worker reads the network
/// in bounded chunks and hands each one to the file pool, which writes the temp
/// file and verifies the size and SHA-256 before renaming it (S5-R3). A broken
/// link resumes with a Range request from the bytes already written; a digest or
/// size mismatch quarantines the temp file and reports `corrupt`.
#[allow(clippy::too_many_arguments)] // The worker state and cache paths are explicit.
fn download_attachment(
    cache: &mut TokenCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    files: &crate::file_io::FilePool,
    events: &Sender<WorkerEvent>,
    channel_id: &str,
    remote_channel_id: &str,
    message_id: &str,
    attachment_index: i64,
    temp: &std::path::Path,
    final_path: &std::path::Path,
    quarantine_path: &std::path::Path,
    expected_size: u64,
    expected_sha256: &str,
    offset: u64,
) -> Result<DownloadOutcome, WorkerFailure> {
    let mut token = acquire_token(cache, identity, store, remote)?;
    let mut token_renewed = false;
    let mut written = offset;
    let mut high_water = offset;
    let mut attempts = 0;
    let mut progress = OncePerSecond::default();
    loop {
        let range = (written > 0).then(|| format!("bytes={written}-"));
        let mut file_error = false;
        let mut next = written;
        let mut saw_chunk = false;
        let mut reset_done = false;
        let result = remote.download_attachment(
            &identity.origin,
            &token,
            remote_channel_id,
            message_id,
            attachment_index,
            range.as_deref(),
            &mut |status, chunk| {
                if chunk.len() > crate::file_io::CACHE_CHUNK_BYTES {
                    file_error = true;
                    return Err(ClientError::InvalidResponse);
                }
                // If the server or intermediary ignored Range and returned 200 OK,
                // truncate-and-write from byte 0 on the first chunk so the valid
                // 200 body is consumed directly without doubling temp disk usage
                // or emitting out-of-range progress offsets (SC40-004).
                if !saw_chunk {
                    saw_chunk = true;
                    if status == 200 && next > 0 {
                        next = 0;
                        reset_done = true;
                    }
                }
                let receiver = match files.append_cache_blocking(temp, next, chunk.to_vec()) {
                    Ok(receiver) => receiver,
                    Err(_) => {
                        file_error = true;
                        return Err(ClientError::ServiceUnavailable);
                    }
                };
                match receiver.recv() {
                    Ok(Ok(())) => {
                        next = next.saturating_add(chunk.len() as u64);
                        // Progress is best-effort and content-free. A dropped
                        // event never fails the download. The service writes
                        // each one to its journal, while others wait for it.
                        if progress.is_due(Instant::now()) {
                            let _ = events.send(WorkerEvent::DownloadProgress {
                                channel_id: channel_id.to_owned(),
                                message_id: message_id.to_owned(),
                                attachment_index,
                                offset: next,
                            });
                        }
                        Ok(())
                    }
                    _ => {
                        file_error = true;
                        Err(ClientError::ServiceUnavailable)
                    }
                }
            },
        );
        let result = match result {
            // A busy or restarting server is a broken link too.
            Ok(meta) if matches!(meta.status, 408 | 429 | 500..=599) => {
                Err(ClientError::ServiceUnavailable)
            }
            result => result,
        };
        if next > high_water {
            // It got strictly past the furthest byte written so far. A large
            // file may outlive several tokens and several breaks of a slow
            // link, while a Range-ignoring 200 OK that drops mid-body never
            // resets attempts forever (SC41-001).
            high_water = next;
            token_renewed = false;
            attempts = 0;
        }
        match result {
            Ok(meta) => {
                if file_error {
                    // A file-pool failure leaves no usable temp file; remove it
                    // so a retry starts clean and the cache/tmp root does not
                    // accumulate abandoned partial downloads.
                    files.remove(temp);
                    return Ok(DownloadOutcome::Corrupt {
                        error: "download_failed".to_owned(),
                        path: None,
                    });
                }
                match meta.status {
                    200 | 206 => {
                        if meta.status == 200 && written > 0 && !reset_done {
                            // Server ignored Range and returned an empty 200 body;
                            // truncate the stale partial temp file and check FileFailure::Io.
                            let receiver = match files.append_cache_blocking(temp, 0, Vec::new()) {
                                Ok(receiver) => receiver,
                                Err(_) => {
                                    files.remove(temp);
                                    return Err(WorkerFailure::Unavailable);
                                }
                            };
                            if !matches!(receiver.recv(), Ok(Ok(()))) {
                                files.remove(temp);
                                return Err(WorkerFailure::Unavailable);
                            }
                            next = 0;
                        }
                        written = next;
                        break;
                    }
                    401 if !token_renewed => {
                        // The short-lived token ran out. Renew it once, as every
                        // other request does; nothing was written to the file.
                        cache.forget();
                        token = match acquire_token(cache, identity, store, remote) {
                            Ok(token) => token,
                            Err(failure) => {
                                files.remove(temp);
                                return Err(failure);
                            }
                        };
                        token_renewed = cache.renewed;
                    }
                    401 => {
                        cache.forget();
                        files.remove(temp);
                        return Err(cache.shared.while_current(|| ()).map_or_else(
                            |stopped| stopped,
                            |()| {
                                refused_twice(&HttpResponse {
                                    status: 401,
                                    retry_after: None,
                                    body: meta.error,
                                })
                            },
                        ));
                    }
                    404 => {
                        files.remove(temp);
                        return Err(WorkerFailure::Remote("not_found".into()));
                    }
                    416 => {
                        files.remove(temp);
                        return Err(WorkerFailure::Remote("range_not_satisfiable".into()));
                    }
                    status => {
                        files.remove(temp);
                        let mut body = meta.error;
                        if let Some(object) = body.as_object_mut() {
                            object.remove("approval_url");
                        }
                        return Err(cache.shared.while_current(|| ()).map_or_else(
                            |stopped| stopped,
                            |()| {
                                remote_failure(&HttpResponse {
                                    status,
                                    retry_after: None,
                                    body,
                                })
                            },
                        ));
                    }
                }
            }
            Err(ClientError::ServiceUnavailable) if !file_error => {
                // A broken link: keep the bytes already written and resume with
                // a Range request from that offset.
                written = next;
                attempts += 1;
                if attempts >= MAX_DOWNLOAD_ATTEMPTS {
                    files.remove(temp);
                    return Ok(DownloadOutcome::Failed);
                }
                std::thread::sleep(DOWNLOAD_RETRY_BACKOFF);
            }
            Err(_) => {
                files.remove(temp);
                return Ok(DownloadOutcome::Corrupt {
                    error: "download_failed".to_owned(),
                    path: None,
                });
            }
        }
    }

    // Nothing arrives of an empty file, so nothing has made it yet.
    if written == 0 {
        let made = files
            .append_cache_blocking(temp, 0, Vec::new())
            .is_ok_and(|receiver| matches!(receiver.recv(), Ok(Ok(()))));
        if !made {
            files.remove(temp);
            return Err(WorkerFailure::Unavailable);
        }
    }
    let receiver = match files.finalize_cache_blocking(
        temp,
        final_path,
        quarantine_path,
        expected_size,
        expected_sha256,
    ) {
        Ok(receiver) => receiver,
        Err(_) => {
            files.remove(temp);
            return Err(WorkerFailure::Unavailable);
        }
    };
    let outcome = match receiver.recv() {
        Ok(outcome) => outcome,
        Err(_) => {
            files.remove(temp);
            return Err(WorkerFailure::Unavailable);
        }
    };
    Ok(match outcome {
        Ok(crate::file_io::CacheOutcome::Verified) => DownloadOutcome::Verified {
            size_bytes: written,
            sha256: expected_sha256.to_owned(),
            path: final_path.to_path_buf(),
        },
        Ok(crate::file_io::CacheOutcome::DigestMismatch) => DownloadOutcome::Corrupt {
            error: crate::attachments::DIGEST_MISMATCH.to_owned(),
            path: Some(quarantine_path.to_path_buf()),
        },
        Ok(crate::file_io::CacheOutcome::SizeMismatch) => DownloadOutcome::Corrupt {
            error: crate::attachments::SIZE_MISMATCH.to_owned(),
            path: Some(quarantine_path.to_path_buf()),
        },
        Err(_) => {
            files.remove(temp);
            DownloadOutcome::Corrupt {
                error: "download_failed".to_owned(),
                path: None,
            }
        }
    })
}

/// Look up whether one exact message was committed. A receipt for another
/// message settles nothing: the caller keeps its row and its payload.
#[allow(clippy::too_many_arguments)] // The IDs that identify one message are explicit.
fn fetch_operation(
    cache: &mut TokenCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    channel_id: &str,
    agent_id: &str,
    message_id: &str,
    operation_id: &str,
) -> Result<Option<(String, i64)>, WorkerFailure> {
    let response = call_with_token(cache, identity, store, remote, |token| {
        remote.fetch_message_receipt(&identity.origin, token, channel_id, agent_id, operation_id)
    })?;
    match response.status {
        200 => {
            let found = body_string(&response.body, "message_id")?;
            if found != message_id {
                return Err(WorkerFailure::InvalidResponse);
            }
            let seq = body_i64(&response.body, "seq").ok_or(WorkerFailure::InvalidResponse)?;
            Ok(Some((found, seq)))
        }
        404 => Ok(None),
        _ => Err(remote_failure(&response)),
    }
}

/// One granted lease as the worker reports it.
struct GrantedLease {
    lease_id: String,
    fencing: i64,
    expires_at: String,
    session_id: String,
    replayed: bool,
    existing: bool,
}

#[allow(clippy::too_many_arguments)] // The worker state is passed explicitly.
fn claim_lease(
    cache: &mut TokenCache,
    sessions: &mut SessionCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    channel_id: &str,
    agent_id: &str,
    message_id: &str,
    operation_id: &str,
    generation: i64,
) -> Result<GrantedLease, WorkerFailure> {
    with_session_retry(
        cache,
        sessions,
        identity,
        store,
        remote,
        channel_id,
        agent_id,
        |cache, session_id| {
            let body = serde_json::json!({
                "operation_id": operation_id,
                "session_id": session_id,
                "generation": generation,
            });
            let response = call_with_token(cache, identity, store, remote, |token| {
                remote.claim_message(&identity.origin, token, channel_id, message_id, &body)
            })?;
            match response.status {
                200 | 201 => Ok(GrantedLease {
                    lease_id: body_string(&response.body, "lease_id")?,
                    fencing: body_i64(&response.body, "fencing")
                        .ok_or(WorkerFailure::InvalidResponse)?,
                    expires_at: body_string(&response.body, "expires_at")?,
                    session_id: session_id.to_owned(),
                    replayed: response
                        .body
                        .get("replayed")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    existing: response
                        .body
                        .get("existing")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                }),
                _ => Err(remote_failure(&response).into()),
            }
        },
    )
    .map_err(|reported| reported.failure)
}

/// The server has the message, and refused the answer for what it is.
fn not_answerable(failure: &WorkerFailure) -> bool {
    matches!(failure, WorkerFailure::Remote(refusal)
        if refusal.details.as_ref().and_then(|details| details.reason.as_deref())
            == Some(crate::threads::NOT_ANSWERABLE))
}

/// The S4-R3 refusal mapping: which documented server answer holds a row and
/// whether the refusal applies to the whole profile or one channel. A
/// `channel_not_open` refusal is a channel-scoped hold with `stale_generation`
/// as the local reason, because archive always advances the generation and local
/// schema 11 has no archive reason (F-040).
pub(crate) fn held_reason(failure: &WorkerFailure) -> Option<(&'static str, bool)> {
    let code = match failure {
        WorkerFailure::GrantRevoked => return Some(("grant_revoked", true)),
        WorkerFailure::Remote(code) => code,
        _ => return None,
    };
    match code.as_str() {
        "account_disabled" => Some(("grant_revoked", true)),
        "membership_revoked" | "not_found" => Some(("membership_revoked", false)),
        "thread_retired" => Some(("thread_retired", false)),
        // What it answers was discarded, expired or refused before it was sent.
        // Or the server lost it and was restored. That is no reason to lose the
        // text of the answer, unless the server says that it has the message.
        "invalid_parent" if not_answerable(failure) => None,
        "invalid_parent" => Some(("invalid_parent", false)),
        "stale_generation" | "channel_not_open" => Some(("stale_generation", false)),
        _ => None,
    }
}

/// A `channel_not_open` refusal proves the channel is archived (F-040). The
/// caller records the observed phase so the rest of the queue is held locally.
pub(crate) fn archived_refusal(failure: &WorkerFailure) -> bool {
    matches!(failure, WorkerFailure::Remote(code) if code == "channel_not_open")
}

fn status_rank(status: &WorkerStatus) -> u8 {
    match status {
        WorkerStatus::Unchanged => 0,
        WorkerStatus::Connected => 1,
        WorkerStatus::Offline { .. } => 2,
        WorkerStatus::ReauthRequired { .. } => 3,
        WorkerStatus::Locked => 4,
    }
}

fn merge_status(current: &mut WorkerStatus, failure: &WorkerFailure) {
    let next = status_for(failure);
    if status_rank(&next) > status_rank(current) {
        *current = next;
    }
}

/// What a reconciliation pass has learned from refusals, so it does not ask the
/// server about the rest of a barred queue.
#[derive(Default)]
struct Blocked {
    /// The server or the sign-in cannot be reached. Each further attempt would
    /// wait as long as this one did, and everything else of the profile with it.
    unreachable: bool,
    all: Option<&'static str>,
    /// By channel and agent. Other agents of this person may still be members.
    agents: HashMap<(String, String), &'static str>,
    channels: HashMap<String, &'static str>,
    /// Channels the server answered `channel_not_open` for (F-040). The service
    /// records the archive phase so the rest of the queue is held locally.
    archived: HashSet<String>,
}

impl Blocked {
    /// Why a send in this channel is barred, and whether the channel is archived.
    fn reason(&self, channel_id: &str, agent_id: &str) -> Option<(&'static str, bool)> {
        let agent = (channel_id.to_owned(), agent_id.to_owned());
        if let Some(reason) = self.all.or_else(|| self.agents.get(&agent).copied()) {
            return Some((reason, false));
        }
        let reason = self.channels.get(channel_id)?;
        Some((reason, self.archived.contains(channel_id)))
    }

    /// Hold a send the server refused for a reason a person must decide about.
    /// Any other failure is tried again later.
    fn refuse(
        &mut self,
        operation_id: String,
        channel_id: String,
        agent_id: &str,
        failure: &WorkerFailure,
    ) -> QueueOutcome {
        let Some((reason, wide)) = held_reason(failure) else {
            self.unreachable |=
                matches!(failure, WorkerFailure::Unavailable) || needs_a_sign_in(failure);
            return QueueOutcome::Retry { operation_id };
        };
        let archived = archived_refusal(failure);
        if wide {
            self.all = Some(reason);
        } else if reason == "membership_revoked" {
            self.agents
                .insert((channel_id.clone(), agent_id.to_owned()), reason);
        } else if !matches!(reason, "thread_retired" | "invalid_parent") {
            // Another conversation of the channel is not affected by those two.
            self.channels.insert(channel_id.clone(), reason);
            if archived {
                self.archived.insert(channel_id.clone());
            }
        }
        QueueOutcome::Held {
            operation_id,
            channel_id,
            reason: reason.to_owned(),
            archived,
        }
    }
}

/// Read all pages of one thread. A 410 is a definite answer, never an empty page,
/// and part of a thread never passes for all of it.
fn read_thread(
    events: &mut Vec<Value>,
    mut after: i64,
    time: Duration,
    bytes: usize,
    mut fetch: impl FnMut(i64) -> Result<Value, WorkerFailure>,
) -> Result<(), WorkerFailure> {
    let started = Instant::now();
    let mut kept = 0;
    loop {
        let mut body = fetch(after)?;
        if let Some(Value::Array(items)) = body.get_mut("events").map(Value::take) {
            for item in &items {
                kept += item.to_string().len();
            }
            events.extend(items);
        }
        let next = body.get("next_after_seq").and_then(Value::as_i64);
        if kept > bytes {
            return Err(WorkerFailure::Remote("response_too_large".into()));
        }
        if body.get("has_more").and_then(Value::as_bool) != Some(true) {
            return Ok(());
        }
        let Some(next) = next else {
            return Err(WorkerFailure::InvalidResponse);
        };
        if next <= after {
            return Err(WorkerFailure::InvalidResponse);
        }
        if started.elapsed() >= time {
            return Err(WorkerFailure::Remote("service_busy".into()));
        }
        after = next;
    }
}

/// How long one queue pass may start new rows.
const QUEUE_PASS: Duration = Duration::from_secs(10);
/// How long the queue rests after a send that got no answer.
pub const QUEUE_BACKOFF: Duration = Duration::from_secs(30);
/// When to look at what stood behind a message that was set aside.
const QUEUE_AFTER_HELD: Duration = Duration::from_secs(1);

/// Reconcile queued and uncertain rows in one worker job. Each row first reads
/// `GET /v1/operations/{id}`; a found receipt wins. A missing receipt fails a
/// non-consented row, fails a consented row whose stored payload cannot be
/// replayed exactly, and replays only a consented, payload-complete row once
/// with the same IDs. A refusal holds the row instead of retrying it, and a
/// profile-wide grant refusal stops the rest of the pass (S4-R3/S4-R4).
///
/// A pass starts no further row after `limit` or after a send without an answer,
/// so everything else the profile wants does not wait for a long queue.
fn queue_pass(
    cache: &mut TokenCache,
    sessions: &mut SessionCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    entries: &[QueueReconcileEntry],
    limit: Duration,
) -> (Vec<QueueOutcome>, WorkerStatus, Option<Duration>) {
    let started = Instant::now();
    let mut again = None;
    // A lookup or a session failed only for the moment.
    let mut passing = false;
    let mut outcomes = Vec::with_capacity(entries.len());
    let mut status = WorkerStatus::Connected;
    let mut blocked = Blocked::default();
    let mut waiting: std::collections::HashSet<&str> = std::collections::HashSet::new();
    // Conversations that wait only until the held message left the queue.
    let mut behind_held: std::collections::HashSet<&str> = std::collections::HashSet::new();
    let mut free_soon = false;

    for (index, entry) in entries.iter().enumerate() {
        let channel_id = entry.channel_id.clone();
        let operation_id = entry.operation_id.clone();
        match outcomes.last() {
            Some(QueueOutcome::Retry { .. } | QueueOutcome::Uncertain { .. }) => {
                waiting.insert(&entries[index - 1].thread_id);
            }
            Some(QueueOutcome::Held { .. }) => {
                behind_held.insert(&entries[index - 1].thread_id);
            }
            _ => {}
        }
        if again.is_none() && !outcomes.is_empty() && started.elapsed() >= limit {
            again = Some(Duration::ZERO);
        }
        if blocked.unreachable || again.is_some() {
            outcomes.push(QueueOutcome::Retry { operation_id });
            continue;
        }
        if let Some((reason, archived)) = blocked.reason(&channel_id, &entry.agent_id)
            && (entry.allow_queue || matches!(reason, "grant_revoked" | "membership_revoked"))
        {
            outcomes.push(if entry.allow_queue {
                QueueOutcome::Held {
                    operation_id,
                    channel_id,
                    reason: reason.to_owned(),
                    archived,
                }
            } else {
                QueueOutcome::Retry { operation_id }
            });
            continue;
        }
        let held = behind_held.contains(entry.thread_id.as_str());
        if held || waiting.contains(entry.thread_id.as_str()) {
            free_soon |= held;
            outcomes.push(QueueOutcome::Retry { operation_id });
            continue;
        }

        match fetch_operation(
            cache,
            identity,
            store,
            remote,
            &channel_id,
            &entry.agent_id,
            &entry.message_id,
            &operation_id,
        ) {
            Ok(Some((message_id, seq))) => outcomes.push(QueueOutcome::Accepted {
                operation_id,
                message_id,
                seq,
                replayed: true,
            }),
            Ok(None) => {
                if !entry.allow_queue {
                    outcomes.push(QueueOutcome::NotCommitted { operation_id });
                    continue;
                }
                let Some(request) = entry.replay.as_ref() else {
                    // A consented row without a complete stored payload must
                    // never publish defaults; the receipt proved it did not
                    // commit, so it is failed with a local result instead.
                    outcomes.push(QueueOutcome::Failed {
                        operation_id,
                        code: "payload_unavailable".to_owned(),
                    });
                    continue;
                };
                let session_id = match ensure_session(
                    cache,
                    sessions,
                    identity,
                    store,
                    remote,
                    &request.channel_id,
                    &request.agent_id,
                ) {
                    Ok(session_id) => session_id,
                    Err(failure) => {
                        passing |= is_passing(&failure);
                        merge_status(&mut status, &failure);
                        outcomes.push(blocked.refuse(
                            operation_id,
                            channel_id,
                            &entry.agent_id,
                            &failure,
                        ));
                        continue;
                    }
                };
                let mut attempt = attempt_publish(
                    cache,
                    identity,
                    store,
                    remote,
                    &channel_id,
                    &publish_body(request, &session_id),
                );
                // The cached session may have ended since it was last used.
                // That says nothing about the message: open a new one, once.
                if matches!(&attempt, PublishAttempt::Refused(WorkerFailure::Remote(code))
                    if code == "session_closed")
                {
                    attempt = match renew_session(
                        cache,
                        sessions,
                        identity,
                        store,
                        remote,
                        &request.channel_id,
                        &request.agent_id,
                        &session_id,
                    ) {
                        Ok(session_id) => attempt_publish(
                            cache,
                            identity,
                            store,
                            remote,
                            &channel_id,
                            &publish_body(request, &session_id),
                        ),
                        Err(failure) => {
                            passing |= is_passing(&failure);
                            merge_status(&mut status, &failure);
                            outcomes.push(blocked.refuse(
                                operation_id,
                                channel_id,
                                &entry.agent_id,
                                &failure,
                            ));
                            continue;
                        }
                    };
                }
                match attempt {
                    PublishAttempt::Published(response) => {
                        match read_published(&response, &request.message_id) {
                            Ok((message_id, seq, replayed)) => {
                                outcomes.push(QueueOutcome::Accepted {
                                    operation_id,
                                    message_id,
                                    seq,
                                    replayed,
                                })
                            }
                            // The server took it, whatever its answer says.
                            Err(failure) => {
                                again = Some(QUEUE_BACKOFF);
                                merge_status(&mut status, &failure);
                                outcomes.push(QueueOutcome::Uncertain { operation_id });
                            }
                        }
                    }
                    // Not written, and the server has too much to do already.
                    PublishAttempt::Refused(failure) if is_passing(&failure) => {
                        again = Some(QUEUE_BACKOFF);
                        merge_status(&mut status, &failure);
                        outcomes.push(QueueOutcome::Retry { operation_id });
                    }
                    PublishAttempt::Refused(failure) => {
                        merge_status(&mut status, &failure);
                        match (&failure, held_reason(&failure)) {
                            (WorkerFailure::Remote(code), None) => {
                                outcomes.push(QueueOutcome::Failed {
                                    operation_id,
                                    code: code.to_string(),
                                })
                            }
                            _ => outcomes.push(blocked.refuse(
                                operation_id,
                                channel_id,
                                &entry.agent_id,
                                &failure,
                            )),
                        }
                    }
                    PublishAttempt::Ambiguous => {
                        again = Some(QUEUE_BACKOFF);
                        outcomes.push(QueueOutcome::Uncertain { operation_id })
                    }
                }
            }
            Err(failure) => {
                // Only the lookup was refused, so the message may have arrived.
                // Without consent nothing but its receipt can settle it.
                passing |= is_passing(&failure);
                merge_status(&mut status, &failure);
                let refused =
                    blocked.refuse(operation_id.clone(), channel_id, &entry.agent_id, &failure);
                outcomes.push(if entry.allow_queue {
                    refused
                } else {
                    QueueOutcome::Retry { operation_id }
                });
            }
        }
    }
    // A pass that also ran out of time still gives the server its rest.
    let again = if passing {
        again.max(Some(QUEUE_BACKOFF))
    } else {
        again.or(free_soon.then_some(QUEUE_AFTER_HELD))
    };
    (outcomes, status, again)
}

/// One pass without a time limit.
#[cfg(test)]
fn queue_reconcile(
    cache: &mut TokenCache,
    sessions: &mut SessionCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    remote: &dyn RemoteApi,
    entries: &[QueueReconcileEntry],
) -> (Vec<QueueOutcome>, WorkerStatus) {
    let limit = Duration::from_secs(3600);
    let (outcomes, status, _) =
        queue_pass(cache, sessions, identity, store, remote, entries, limit);
    (outcomes, status)
}

/// Revoke the sign-in this worker was started for. No other thread may exchange
/// its secret meanwhile, and a stopped worker must not touch a newer one.
fn logout(
    cache: &mut TokenCache,
    identity: &WorkerIdentity,
    store: &dyn CredentialStore,
    auth_http: &dyn AuthHttp,
) -> Result<(), WorkerFailure> {
    let Some(reference) = identity.credential_ref.as_deref() else {
        return Ok(());
    };
    let mut shared = cache
        .shared
        .token
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let result = match cache.shared.while_current(|| store.load(reference))? {
        Ok(secret) => match auth_http.logout(&identity.origin, secret.as_str()) {
            Ok(()) | Err(ClientError::InvalidToken) => Ok(()),
            Err(ClientError::ServiceUnavailable) => Err(WorkerFailure::Unavailable),
            Err(_) => Err(WorkerFailure::InvalidResponse),
        },
        Err(CredentialError::NotFound) => Ok(()),
        Err(_) => Err(WorkerFailure::Locked),
    };
    if result.is_ok() {
        *shared = None;
        drop(shared);
        cache.forget();
    }
    result
}

fn failure_code(failure: &WorkerFailure) -> String {
    match failure {
        WorkerFailure::Unavailable => "remote_unavailable".to_owned(),
        WorkerFailure::ReauthRequired => "invalid_token".to_owned(),
        WorkerFailure::Locked => "credential_store_unavailable".to_owned(),
        WorkerFailure::MissingSecret => "credential_not_found".to_owned(),
        WorkerFailure::Remote(code) => code.to_string(),
        WorkerFailure::InvalidResponse => "invalid_response".to_owned(),
        WorkerFailure::OrgMismatch => "profile_org_mismatch".to_owned(),
        WorkerFailure::Uncertain => "uncertain_outcome".to_owned(),
        WorkerFailure::GrantRevoked => "grant_revoked".to_owned(),
    }
}

fn remote_code(response: &HttpResponse) -> String {
    response
        .body
        .get("error")
        .and_then(|error| error.get("code"))
        .and_then(Value::as_str)
        .unwrap_or("remote_error")
        .to_owned()
}

fn body_string(body: &Value, key: &str) -> Result<String, WorkerFailure> {
    body.get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or(WorkerFailure::InvalidResponse)
}

fn optional_string(body: &Value, key: &str) -> Option<String> {
    body.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn body_i64(body: &Value, key: &str) -> Option<i64> {
    body.get(key).and_then(Value::as_i64)
}

/// A worker panic or auth failure must not stop the accept loop. The daemon
/// reports readiness before any reconciliation job is submitted.
#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;

    struct NeverRemote;

    impl RemoteApi for NeverRemote {
        fn refresh(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            panic!("remote must not be called")
        }
        fn create_channel(&self, _: &str, _: &str, _: &Value) -> Result<HttpResponse, ClientError> {
            panic!("remote must not be called")
        }
        fn list_channels(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            panic!("remote must not be called")
        }
        fn channel_roster(&self, _: &str, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            panic!("remote must not be called")
        }
        fn join_preview(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<HttpResponse, ClientError> {
            panic!("remote must not be called")
        }
        fn redeem(&self, _: &str, _: &str, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            panic!("remote must not be called")
        }
    }

    /// The address that a person is asked to open is never the server's choice.
    #[test]
    fn an_approval_address_is_built_here() {
        let id = "00000000-0000-4000-8000-0000000000a9";
        for (approval_id, expected) in [
            (id, Some(format!("https://comms.example.test/approve/{id}"))),
            ("\u{1b}[2J", None),
        ] {
            let mut cache =
                TokenCache::new(Some(Zeroizing::new("synthetic".into())), SignIn::new(None));
            let answer = call_with_token(
                &mut cache,
                &identity(),
                &crate::client::credential::MemoryStore::new(),
                &NeverRemote,
                |_| {
                    Ok(HttpResponse {
                        status: 403,
                        body: serde_json::json!({
                            "approval_id": approval_id,
                            "approval_url": "https://elsewhere.test",
                            "error": {
                                "code": "approval_required",
                                "approval_url": "https://evil.example/phish"
                            }
                        }),
                        retry_after: None,
                    })
                },
            )
            .expect("answer");
            let url = answer.body["approval_url"].as_str().map(str::to_owned);
            assert_eq!(url, expected);
            let WorkerFailure::Remote(refusal) = remote_failure(&answer) else {
                panic!("expected remote refusal");
            };
            let got = refusal
                .details
                .as_ref()
                .and_then(|d| d.approval_url.clone());
            assert_eq!(got, expected);
        }
        // Even calling `remote_failure` directly on a raw error object never
        // extracts `error.approval_url`.
        let WorkerFailure::Remote(refusal) = remote_failure(&HttpResponse {
            status: 403,
            body: serde_json::json!({
                "error": {
                    "code": "approval_required",
                    "approval_url": "https://evil.example/raw"
                }
            }),
            retry_after: None,
        }) else {
            panic!("expected remote refusal");
        };
        assert_eq!(
            refusal
                .details
                .as_ref()
                .and_then(|d| d.approval_url.as_deref()),
            None
        );
    }

    struct NoAuth;

    impl AuthHttp for NoAuth {
        fn logout(&self, _: &str, _: &str) -> Result<(), ClientError> {
            panic!("logout must not be called")
        }
    }

    fn identity() -> WorkerIdentity {
        WorkerIdentity {
            profile_id: "profile".to_owned(),
            name: "engineering".to_owned(),
            origin: "https://comms.example.test".to_owned(),
            organisation_id: Some("org".to_owned()),
            account_id: Some("account".to_owned()),
            credential_ref: Some("postquay/profile".to_owned()),
        }
    }

    fn identity_without_secret() -> WorkerIdentity {
        WorkerIdentity {
            credential_ref: None,
            ..identity()
        }
    }

    struct SlowThenFail {
        connects: AtomicUsize,
    }

    impl StreamClient for SlowThenFail {
        fn connect(
            &self,
            _origin: &str,
            _access_token: &str,
        ) -> Result<Box<dyn StreamTransport>, ws::StreamError> {
            self.connects.fetch_add(1, Ordering::SeqCst);
            thread::sleep(Duration::from_millis(200));
            Err(ws::StreamError::transport(ClientError::ServiceUnavailable))
        }
    }

    struct AuthFailingStream {
        connects: AtomicUsize,
    }

    impl StreamClient for AuthFailingStream {
        fn connect(
            &self,
            _origin: &str,
            _access_token: &str,
        ) -> Result<Box<dyn StreamTransport>, ws::StreamError> {
            self.connects.fetch_add(1, Ordering::SeqCst);
            Err(ws::StreamError::auth(
                ClientError::InvalidToken,
                "membership_lapsed",
            ))
        }
    }

    struct PanickingTransport;

    impl StreamTransport for PanickingTransport {
        fn poll(&mut self) -> Result<Option<ws::StreamFrame>, ws::StreamError> {
            panic!("frame handling panic")
        }
        fn ping(&mut self) -> Result<(), ws::StreamError> {
            Ok(())
        }
        fn close(&mut self) {}
        fn last_activity(&self) -> Instant {
            Instant::now()
        }
    }

    struct PanickingStream {
        connects: AtomicUsize,
    }

    impl StreamClient for PanickingStream {
        fn connect(
            &self,
            _origin: &str,
            _access_token: &str,
        ) -> Result<Box<dyn StreamTransport>, ws::StreamError> {
            self.connects.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(PanickingTransport))
        }
    }

    type ScriptedPoll = Result<Option<ws::StreamFrame>, ws::StreamError>;

    /// One scripted poll outcome per call. A connection with no script left
    /// reports Idle, so a test stops cleanly instead of spinning.
    struct ScriptedTransport {
        polls: Vec<ScriptedPoll>,
        next: usize,
    }

    impl ScriptedTransport {
        fn new(polls: Vec<ScriptedPoll>) -> Self {
            Self { polls, next: 0 }
        }
    }

    impl StreamTransport for ScriptedTransport {
        fn poll(&mut self) -> Result<Option<ws::StreamFrame>, ws::StreamError> {
            let outcome = self.polls.get(self.next).cloned().unwrap_or(Ok(None));
            self.next += 1;
            outcome
        }
        fn ping(&mut self) -> Result<(), ws::StreamError> {
            Ok(())
        }
        fn close(&mut self) {}
        fn last_activity(&self) -> Instant {
            Instant::now()
        }
    }

    /// A connector that hands out one scripted transport per connection, in
    /// order. It counts connects so a test can prove exactly how many attempts
    /// the worker made.
    struct SequencedStreamClient {
        connects: AtomicUsize,
        scripts: Mutex<VecDeque<Vec<ScriptedPoll>>>,
    }

    impl SequencedStreamClient {
        fn new(scripts: Vec<Vec<ScriptedPoll>>) -> Self {
            Self {
                connects: AtomicUsize::new(0),
                scripts: Mutex::new(scripts.into()),
            }
        }

        fn connects(&self) -> usize {
            self.connects.load(Ordering::SeqCst)
        }
    }

    impl StreamClient for SequencedStreamClient {
        fn connect(
            &self,
            _origin: &str,
            _access_token: &str,
        ) -> Result<Box<dyn StreamTransport>, ws::StreamError> {
            self.connects.fetch_add(1, Ordering::SeqCst);
            let polls = self
                .scripts
                .lock()
                .expect("scripts")
                .pop_front()
                .unwrap_or_default();
            Ok(Box::new(ScriptedTransport::new(polls)))
        }
    }

    fn collect_stream_events(
        events: &Receiver<WorkerEvent>,
        wanted: usize,
        timeout: Duration,
    ) -> Vec<WorkerEvent> {
        let deadline = Instant::now() + timeout;
        let mut seen = Vec::new();
        while seen.len() < wanted {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            match events.recv_timeout(remaining) {
                Ok(event) => seen.push(event),
                Err(_) => break,
            }
        }
        seen
    }

    fn spawn_stream_worker(
        client: Arc<dyn StreamClient>,
    ) -> (
        Sender<WorkerJob>,
        Receiver<WorkerEvent>,
        thread::JoinHandle<()>,
    ) {
        spawn_stream_worker_with(
            identity_without_secret(),
            Arc::new(crate::client::credential::MemoryStore::new()),
            Arc::new(NoAuth),
            Arc::new(NeverRemote),
            client,
            Some("pqa_SYNTHETIC".to_owned()),
        )
    }

    #[allow(clippy::too_many_arguments)] // Mirrors the worker's explicit state.
    fn spawn_stream_worker_with(
        identity: WorkerIdentity,
        store: Arc<dyn CredentialStore>,
        auth: Arc<dyn AuthHttp>,
        remote: Arc<dyn RemoteApi>,
        client: Arc<dyn StreamClient>,
        initial_token: Option<String>,
    ) -> (
        Sender<WorkerJob>,
        Receiver<WorkerEvent>,
        thread::JoinHandle<()>,
    ) {
        let (job_tx, job_rx) = mpsc::channel();
        let (events_tx, events_rx) = mpsc::channel();
        let files = Arc::new(
            crate::file_io::FilePool::start(
                crate::file_io::FILE_THREADS,
                crate::file_io::FILE_QUEUE,
                Arc::new(crate::file_io::RealFs),
            )
            .expect("file pool"),
        );
        let handle = thread::spawn(move || {
            run_worker(
                identity,
                store,
                auth,
                remote,
                client,
                files,
                events_tx,
                initial_token.map(Zeroizing::new),
                SignIn::new(None),
                SessionCache::default(),
                job_rx,
            );
        });
        (job_tx, events_rx, handle)
    }

    fn submit_stream_open(jobs: &Sender<WorkerJob>) {
        let (reply, reply_rx) = mpsc::channel();
        jobs.send(WorkerJob::new(WorkerRequest::OpenStream, reply))
            .expect("open stream job");
        assert!(
            reply_rx.recv_timeout(Duration::from_secs(2)).is_ok(),
            "the worker did not answer OpenStream"
        );
    }

    fn submit_logout(jobs: &Sender<WorkerJob>) {
        let (reply, reply_rx) = mpsc::channel();
        jobs.send(WorkerJob::new(WorkerRequest::Logout, reply))
            .expect("logout job");
        assert!(
            reply_rx.recv_timeout(Duration::from_secs(2)).is_ok(),
            "the worker stopped serving jobs"
        );
    }

    #[test]
    fn a_burst_of_change_hints_is_read_at_once() {
        let burst = 100;
        let frames = (1..=burst)
            .map(|head_seq| {
                Ok(Some(ws::StreamFrame::Hint(ws::Hint {
                    channel_id: "channel".to_owned(),
                    head_seq,
                    generation: 1,
                })))
            })
            .collect();
        let client = Arc::new(SequencedStreamClient::new(vec![frames]));
        let (jobs, events, handle) = spawn_stream_worker(client);
        submit_stream_open(&jobs);
        let started = Instant::now();
        let mut hints = 0;
        while hints < burst && started.elapsed() < Duration::from_secs(5) {
            if let Ok(WorkerEvent::Hint { .. }) = events.recv_timeout(Duration::from_millis(100)) {
                hints += 1;
            }
        }
        assert_eq!(hints, burst, "hints were left waiting");
        drop(jobs);
        handle.join().expect("worker exits");
    }

    #[test]
    fn a_long_run_of_jobs_does_not_delay_change_hints() {
        let hint = ws::Hint {
            channel_id: "channel".to_owned(),
            head_seq: 1,
            generation: 1,
        };
        let client = Arc::new(SequencedStreamClient::new(vec![vec![Ok(Some(
            ws::StreamFrame::Hint(hint),
        ))]]));
        let (jobs, events, handle) = spawn_stream_worker(client);
        submit_stream_open(&jobs);
        // Keep the queue full for longer than it takes to look at the socket.
        let (reply, _reply_rx) = mpsc::channel();
        let started = Instant::now();
        let mut hinted = false;
        while !hinted && started.elapsed() < Duration::from_secs(5) {
            for _ in 0..50 {
                jobs.send(WorkerJob::new(WorkerRequest::Logout, reply.clone()))
                    .expect("job");
            }
            thread::sleep(Duration::from_millis(1));
            hinted = events
                .try_iter()
                .any(|event| matches!(event, WorkerEvent::Hint { .. }));
        }
        assert!(hinted, "the hint waited for the jobs to end");
        drop(jobs);
        handle.join().expect("worker exits");
    }

    #[test]
    fn a_bounded_stream_connect_still_lets_the_worker_answer_jobs() {
        // The connect blocks for a bounded time; the worker must still answer
        // its job channel afterwards. Production bounds the connect and
        // handshake at 10 s each (see client::ws).
        let client = Arc::new(SlowThenFail {
            connects: AtomicUsize::new(0),
        });
        let (jobs, _events, handle) = spawn_stream_worker(client.clone());
        submit_stream_open(&jobs);
        submit_logout(&jobs);
        drop(jobs);
        handle.join().expect("worker exits");
        assert_eq!(client.connects.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn an_authorisation_failure_pauses_the_stream_without_reconnecting() {
        let client = Arc::new(AuthFailingStream {
            connects: AtomicUsize::new(0),
        });
        let (jobs, events, handle) = spawn_stream_worker(client.clone());
        assert!(
            matches!(
                events.recv_timeout(WORKER_SOCKET_POLL * 3),
                Err(RecvTimeoutError::Timeout)
            ),
            "hint socket must wait for the daemon's request"
        );
        assert_eq!(client.connects.load(Ordering::SeqCst), 0);
        submit_stream_open(&jobs);
        submit_stream_open(&jobs);
        let auth = events
            .recv_timeout(Duration::from_secs(2))
            .expect("a stream event");
        let mut auth = auth;
        for _ in 0..4 {
            if matches!(auth, WorkerEvent::StreamAuth { .. }) {
                break;
            }
            auth = events.recv_timeout(Duration::from_secs(2)).expect("event");
        }
        match auth {
            WorkerEvent::StreamAuth { error, .. } => assert_eq!(error, "membership_lapsed"),
            other => panic!("expected a lapsed stream, got {other:?}"),
        }
        // No reconnect on the ordinary backoff.
        thread::sleep(Duration::from_millis(400));
        assert_eq!(
            client.connects.load(Ordering::SeqCst),
            1,
            "a lapsed stream must not reconnect"
        );
        submit_logout(&jobs);
        drop(jobs);
        handle.join().expect("worker exits");
    }

    #[test]
    fn a_token_expiry_close_refreshes_and_reconnects_without_pausing() {
        let store: Arc<dyn CredentialStore> =
            Arc::new(crate::client::credential::MemoryStore::new());
        store
            .store("postquay/profile", "pqr_SYNTHETIC")
            .expect("store");
        let remote = Arc::new(ScriptedRemote {
            refresh: Some(|| Ok(refresh_response())),
            ..ScriptedRemote::default()
        });
        let client = Arc::new(SequencedStreamClient::new(vec![
            vec![Err(ws::StreamError::token_expired(
                ClientError::ServiceUnavailable,
            ))],
            vec![Err(ws::StreamError::transport(
                ClientError::ServiceUnavailable,
            ))],
        ]));
        let (jobs, events, handle) = spawn_stream_worker_with(
            identity(),
            Arc::clone(&store),
            Arc::new(NoAuth),
            remote.clone(),
            client.clone(),
            Some("pqa_OLD".to_owned()),
        );
        submit_stream_open(&jobs);
        let seen = collect_stream_events(&events, 4, Duration::from_secs(3));

        let mut connected = 0;
        let mut retries = Vec::new();
        for event in &seen {
            match event {
                WorkerEvent::StreamAuth { .. } => {
                    panic!("a token expiry must not emit StreamAuth: {event:?}")
                }
                WorkerEvent::Stream {
                    state: StreamState::Connected,
                    ..
                } => connected += 1,
                WorkerEvent::Stream {
                    state: StreamState::Reconnecting,
                    backoff_ms,
                    ..
                } => retries.push(*backoff_ms),
                _ => {}
            }
        }
        assert_eq!(connected, 2, "the worker reconnected once: {seen:?}");
        assert_eq!(
            retries.first(),
            Some(&0),
            "the expiry reconnect is immediate: {seen:?}"
        );
        assert!(
            retries.len() >= 2,
            "the second drop must report a delay: {seen:?}"
        );
        assert!(
            (800..=1200).contains(&retries[1]),
            "backoff did not stay at the first rung: {retries:?}"
        );
        assert_eq!(
            remote.refreshes.load(Ordering::SeqCst),
            1,
            "exactly one token refresh"
        );
        assert_eq!(client.connects(), 2);
        assert_eq!(
            store
                .load("postquay/profile")
                .expect("rotated secret")
                .as_str(),
            "pqr_ROTATED"
        );

        drop(jobs);
        handle.join().expect("worker exits");
    }

    #[test]
    fn a_token_expiry_that_cannot_refresh_pauses_the_profile() {
        let store: Arc<dyn CredentialStore> =
            Arc::new(crate::client::credential::MemoryStore::new());
        store
            .store("postquay/profile", "pqr_SYNTHETIC")
            .expect("store");
        let remote = Arc::new(ScriptedRemote {
            refresh: Some(refresh_unauthorized),
            ..ScriptedRemote::default()
        });
        let client = Arc::new(SequencedStreamClient::new(vec![vec![Err(
            ws::StreamError::token_expired(ClientError::ServiceUnavailable),
        )]]));
        let (jobs, events, handle) = spawn_stream_worker_with(
            identity(),
            Arc::clone(&store),
            Arc::new(NoAuth),
            remote.clone(),
            client.clone(),
            Some("pqa_OLD".to_owned()),
        );
        submit_stream_open(&jobs);
        let seen = collect_stream_events(&events, 4, Duration::from_secs(3));

        let auth = seen.iter().find_map(|event| match event {
            WorkerEvent::StreamAuth { error, .. } => Some(error.as_str()),
            _ => None,
        });
        assert_eq!(
            auth,
            Some("invalid_token"),
            "a refresh that fails auth pauses: {seen:?}"
        );
        assert_eq!(remote.refreshes.load(Ordering::SeqCst), 1);
        thread::sleep(Duration::from_millis(400));
        assert_eq!(client.connects(), 1, "a paused profile must not reconnect");

        drop(jobs);
        handle.join().expect("worker exits");
    }

    #[test]
    fn a_policy_close_still_pauses_the_profile() {
        let client = Arc::new(SequencedStreamClient::new(vec![vec![Err(
            ws::StreamError::auth(ClientError::InvalidToken, "membership_lapsed"),
        )]]));
        let (jobs, events, handle) = spawn_stream_worker(client.clone());
        submit_stream_open(&jobs);
        let seen = collect_stream_events(&events, 3, Duration::from_secs(2));
        assert!(
            seen.iter().any(|event| matches!(
                event,
                WorkerEvent::StreamAuth { error, .. } if error == "membership_lapsed"
            )),
            "a 1008 close pauses: {seen:?}"
        );
        thread::sleep(Duration::from_millis(400));
        assert_eq!(client.connects(), 1);

        drop(jobs);
        handle.join().expect("worker exits");
    }

    #[test]
    fn a_stream_panic_is_contained_and_the_worker_keeps_serving() {
        let client = Arc::new(PanickingStream {
            connects: AtomicUsize::new(0),
        });
        let (jobs, events, handle) = spawn_stream_worker(client);
        submit_stream_open(&jobs);
        let mut saw_retry = false;
        for _ in 0..4 {
            let event = events.recv_timeout(Duration::from_secs(2)).expect("event");
            if matches!(
                event,
                WorkerEvent::Stream {
                    state: StreamState::Reconnecting,
                    ..
                }
            ) {
                saw_retry = true;
                break;
            }
        }
        assert!(saw_retry, "a panicking frame handler schedules a reconnect");
        submit_logout(&jobs);
        drop(jobs);
        handle.join().expect("worker survives a stream panic");
    }

    #[test]
    fn two_threads_of_a_profile_renew_a_refused_token_once() {
        let store = crate::client::credential::MemoryStore::new();
        store
            .store("postquay/profile", "pqr_SYNTHETIC")
            .expect("store");
        let remote = RefreshOnce::default();
        let old = Some(Zeroizing::new("pqa_OLD".to_owned()));
        let shared: SharedToken = SignIn::new(old.clone());
        let mut worker = TokenCache::new(old, Arc::clone(&shared));
        let mut downloads = TokenCache::new(None, shared);
        let identity = identity();
        assert_eq!(
            acquire_token(&mut downloads, &identity, &store, &remote).ok(),
            Some("pqa_OLD".to_owned()),
            "the newest token needs no renewal"
        );
        for cache in [&mut worker, &mut downloads] {
            cache.forget();
            assert_eq!(
                acquire_token(cache, &identity, &store, &remote).ok(),
                Some("pqa_ROTATED".to_owned())
            );
        }
        assert_eq!(remote.refreshes(), 1, "each stored secret works once");
    }

    /// The computer slept: what the other thread renewed has run out as well.
    #[test]
    fn a_token_that_another_thread_renewed_may_have_run_out_too() {
        let store = crate::client::credential::MemoryStore::new();
        store
            .store("postquay/profile", "pqr_SYNTHETIC")
            .expect("store");
        let caches = || {
            let shared = SignIn::new(Some(Zeroizing::new("pqa_SECOND".to_owned())));
            TokenCache::new(Some(Zeroizing::new("pqa_FIRST".to_owned())), shared)
        };
        let remote = RefreshOnce::default();
        let mut seen = Vec::new();
        let answer = call_with_token(&mut caches(), &identity(), &store, &remote, |token| {
            seen.push(token.to_owned());
            Ok(if token == "pqa_ROTATED" {
                session_response()
            } else {
                refusal(401, "token_expired")
            })
        });
        assert_eq!(answer.expect("a valid sign-in").status, 201);
        assert_eq!(seen, ["pqa_FIRST", "pqa_SECOND", "pqa_ROTATED"]);

        // A token renewed for this request is the last one tried.
        store
            .store("postquay/profile", "pqr_SYNTHETIC")
            .expect("store");
        let mut tries = 0;
        let remote = RefreshOnce::default();
        let answer = call_with_token(&mut caches(), &identity(), &store, &remote, |_| {
            tries += 1;
            Ok(refusal(401, "token_expired"))
        });
        assert_eq!(answer.err(), Some(WorkerFailure::ReauthRequired));
        assert_eq!(tries, 3);
    }

    /// Answers a renewal, and may see its worker stopped in the meantime.
    struct RenewalAnswer {
        response: HttpResponse,
        stops: Option<SharedToken>,
    }

    impl RemoteApi for RenewalAnswer {
        fn refresh(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            if let Some(sign_in) = &self.stops {
                sign_in.end();
            }
            Ok(HttpResponse {
                retry_after: None,
                status: self.response.status,
                body: self.response.body.clone(),
            })
        }
        fn create_channel(&self, _: &str, _: &str, _: &Value) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
        fn list_channels(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
        fn channel_roster(&self, _: &str, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
        fn join_preview(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
        fn redeem(&self, _: &str, _: &str, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
    }

    fn refusal(status: u16, code: &str) -> HttpResponse {
        HttpResponse {
            retry_after: None,
            status,
            body: serde_json::json!({"error": {"code": code}}),
        }
    }

    #[test]
    fn a_stopped_worker_leaves_the_stored_secret_of_a_newer_sign_in_alone() {
        let store = crate::client::credential::MemoryStore::new();
        store.store("postquay/profile", "pqr_NEWER").expect("store");
        for response in [refresh_response(), refusal(401, "refresh_reuse")] {
            let shared = SignIn::new(None);
            let remote = RenewalAnswer {
                response,
                stops: Some(Arc::clone(&shared)),
            };
            let mut cache = TokenCache::new(None, Arc::clone(&shared));
            // Stopped during the renewal, and then before the next one.
            for _ in 0..2 {
                assert_eq!(
                    refresh(&mut cache, &identity(), &store, &remote),
                    Err(WorkerFailure::Unavailable)
                );
            }
            let kept = store.load("postquay/profile").expect("secret");
            assert_eq!(kept.as_str(), "pqr_NEWER");
        }
        // Dropping the handle is what stops a worker.
        let sign_in = SignIn::new(None);
        drop(WorkerHandle {
            identity: identity(),
            sender: mpsc::channel().0,
            downloads: mpsc::channel().0,
            uploads: mpsc::channel().0,
            histories: mpsc::channel().0,
            sign_in: Arc::clone(&sign_in),
        });
        assert!(sign_in.while_current(|| ()).is_err());
    }

    #[test]
    fn a_renewal_refused_by_an_administrator_is_not_an_expired_sign_in() {
        let store = crate::client::credential::MemoryStore::new();
        store.store("postquay/profile", "pqr_OLD").expect("store");
        for (status, code, expected) in [
            (401, "device_revoked", WorkerFailure::GrantRevoked),
            (401, "grant_revoked", WorkerFailure::GrantRevoked),
            (401, "refresh_reuse", WorkerFailure::GrantRevoked),
            (403, "account_disabled", WorkerFailure::GrantRevoked),
            (401, "token_expired", WorkerFailure::ReauthRequired),
            (401, "invalid_token", WorkerFailure::ReauthRequired),
            (403, "", WorkerFailure::ReauthRequired),
        ] {
            let remote = RenewalAnswer {
                response: refusal(status, code),
                stops: None,
            };
            let mut cache = TokenCache::new(None, SignIn::new(None));
            assert_eq!(
                refresh(&mut cache, &identity(), &store, &remote),
                Err(expected),
                "{code}"
            );
        }
    }

    #[test]
    fn a_long_thread_is_read_in_full_or_not_at_all() {
        let read = |pages: i64, time, bytes| {
            let mut events = Vec::new();
            let mut fetched = 0;
            let result = read_thread(&mut events, 0, time, bytes, |after| {
                fetched += 1;
                Ok(serde_json::json!({"events": [{"seq": after + 1}],
                                      "next_after_seq": after + 1,
                                      "has_more": after + 1 < pages}))
            });
            (result, events.len(), fetched)
        };
        let (long, large) = (Duration::from_secs(60), 1024 * 1024);
        assert_eq!(read(700, long, large), (Ok(()), 700, 700));
        let refused = |code: &str| Err(WorkerFailure::Remote(code.into()));
        let (result, _, fetched) = read(700, Duration::ZERO, large);
        assert_eq!((result, fetched), (refused("service_busy"), 1));
        let (result, _, fetched) = read(700, long, 20);
        assert_eq!((result, fetched), (refused("response_too_large"), 3));
    }

    #[test]
    fn transfers_do_not_queue_with_the_other_work_of_a_profile() {
        let (sender, work) = mpsc::channel();
        let (downloads, files) = mpsc::channel();
        let (uploads, sent) = mpsc::channel();
        let (histories, read) = mpsc::channel();
        let handle = WorkerHandle {
            identity: identity(),
            sender,
            downloads,
            uploads,
            histories,
            sign_in: SignIn::new(None),
        };
        for request in [
            WorkerRequest::Logout,
            WorkerRequest::DownloadAttachment {
                channel_id: String::new(),
                remote_channel_id: String::new(),
                message_id: String::new(),
                attachment_index: 1,
                temp: PathBuf::new(),
                final_path: PathBuf::new(),
                quarantine_path: PathBuf::new(),
                expected_size: 0,
                expected_sha256: String::new(),
                offset: 0,
            },
            WorkerRequest::CompleteUpload {
                channel_id: String::new(),
                agent_id: String::new(),
                upload_id: String::new(),
            },
            WorkerRequest::HistoryRetrieve {
                channel_id: String::new(),
                thread_id: String::new(),
                after_seq: 0,
            },
        ] {
            let (reply, _) = mpsc::channel();
            let queue = handle.queue(&request);
            queue.send(WorkerJob::new(request, reply)).expect("send");
        }
        assert!(matches!(
            work.try_recv().expect("work").request,
            WorkerRequest::Logout
        ));
        assert!(work.try_recv().is_err());
        assert!(files.try_recv().is_ok());
        assert!(sent.try_recv().is_ok());
        assert!(sent.try_recv().is_err());
        assert!(read.try_recv().is_ok());
    }

    #[test]
    fn only_a_background_read_becomes_overdue() {
        let heartbeat = || WorkerRequest::HeartbeatSession {
            channel_id: String::new(),
            agent_id: String::new(),
        };
        let (reply, _receiver) = mpsc::channel();
        for (request, age, overdue) in [
            (heartbeat(), 0, false),
            (heartbeat(), 76, true),
            (WorkerRequest::Logout, 76, false),
        ] {
            let mut job = WorkerJob::new(request, reply.clone());
            job.since -= Duration::from_secs(age);
            assert_eq!(job.is_overdue(), overdue);
        }
    }

    #[test]
    fn a_read_that_is_not_made_is_answered() {
        let (jobs, _events, handle) = spawn_stream_worker_with(
            identity_without_secret(),
            Arc::new(crate::client::credential::MemoryStore::new()),
            Arc::new(NoAuth),
            Arc::new(NeverRemote),
            Arc::new(crate::client::ws::TungsteniteStreamClient::new()),
            Some("pqa_SYNTHETIC".to_owned()),
        );
        let (reply, answer) = mpsc::channel();
        let request = WorkerRequest::HeartbeatSession {
            channel_id: String::new(),
            agent_id: String::new(),
        };
        let mut job = WorkerJob::new(request, reply);
        job.since -= Duration::from_secs(76);
        jobs.send(job).expect("job");
        let report = answer.recv_timeout(Duration::from_secs(5)).expect("answer");
        assert!(matches!(report.status, WorkerStatus::Offline { .. }));
        drop(jobs);
        handle.join().expect("worker");
    }

    #[test]
    fn a_missing_worker_never_pretends_to_submit() {
        let (events, _receiver) = mpsc::channel();
        let mut workers = WorkerRegistry::new(
            Arc::new(crate::client::credential::MemoryStore::new()),
            Arc::new(NoAuth),
            Arc::new(NeverRemote),
            Arc::new(crate::client::ws::TungsteniteStreamClient::new()),
            Arc::new(
                crate::file_io::FilePool::start(
                    crate::file_io::FILE_THREADS,
                    crate::file_io::FILE_QUEUE,
                    Arc::new(crate::file_io::RealFs),
                )
                .expect("file pool"),
            ),
            events,
        );
        assert!(workers.submit("profile", WorkerRequest::Logout).is_none());
        assert!(!workers.is_running("profile"));
        assert!(!workers.ensure(identity(), None) || workers.is_running("profile"));
        workers.stop_all();
        assert!(!workers.is_running("profile"));
    }

    fn refresh_response() -> HttpResponse {
        HttpResponse {
            retry_after: None,
            status: 200,
            body: serde_json::json!({
                "account": {
                    "account_id": "account",
                    "username": "synthetic",
                    "subject": "subject",
                    "issuer": "https://id.example.test",
                },
                "device": {"device_id": "device", "hostname_label": "host"},
                "access_token": "pqa_ROTATED",
                "access_expires_at": "2026-01-01T00:15:00Z",
                "refresh_secret": "pqr_ROTATED",
                "refresh_expires_at": "2026-02-01T00:00:00Z",
            }),
        }
    }

    #[derive(Default)]
    struct RefreshOnce {
        refreshes: AtomicUsize,
        creates: AtomicUsize,
    }

    impl RefreshOnce {
        fn refreshes(&self) -> usize {
            self.refreshes.load(Ordering::SeqCst)
        }
        fn creates(&self) -> usize {
            self.creates.load(Ordering::SeqCst)
        }
    }

    impl RemoteApi for RefreshOnce {
        fn refresh(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            self.refreshes.fetch_add(1, Ordering::SeqCst);
            Ok(refresh_response())
        }
        fn create_channel(&self, _: &str, _: &str, _: &Value) -> Result<HttpResponse, ClientError> {
            let call = self.creates.fetch_add(1, Ordering::SeqCst);
            if call == 0 {
                Ok(HttpResponse {
                    retry_after: None,
                    status: 401,
                    body: serde_json::json!({"error": {"code": "token_expired"}}),
                })
            } else {
                Ok(HttpResponse {
                    retry_after: None,
                    status: 201,
                    body: serde_json::json!({
                        "channel_id": "00000000-0000-4000-8000-0000000000c1",
                        "agent_id": "00000000-0000-4000-8000-0000000000a1",
                        "agent": "alpha",
                        "generation": 1,
                        "visible_from_seq": 1,
                    }),
                })
            }
        }
        fn list_channels(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
        fn channel_roster(&self, _: &str, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
        fn join_preview(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
        fn redeem(&self, _: &str, _: &str, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
    }

    struct AlwaysUnauthorized;

    impl RemoteApi for AlwaysUnauthorized {
        fn refresh(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            Ok(refresh_response())
        }
        fn create_channel(&self, _: &str, _: &str, _: &Value) -> Result<HttpResponse, ClientError> {
            Ok(HttpResponse {
                retry_after: None,
                status: 401,
                body: serde_json::json!({"error": {"code": "invalid_token"}}),
            })
        }
        fn list_channels(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
        fn channel_roster(&self, _: &str, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
        fn join_preview(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
        fn redeem(&self, _: &str, _: &str, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
    }

    #[test]
    fn a_401_forces_exactly_one_refresh_and_retry() {
        let store = crate::client::credential::MemoryStore::new();
        store
            .store("postquay/profile", "pqr_SYNTHETIC")
            .expect("store");
        let remote = RefreshOnce::default();
        let mut cache = TokenCache::new(
            Some(Zeroizing::new("pqa_OLD".to_owned())),
            SignIn::new(None),
        );
        let identity = identity();
        let response = call_with_token(&mut cache, &identity, &store, &remote, |token| {
            remote.create_channel("https://comms.example.test", token, &Value::Null)
        })
        .expect("retry succeeds");
        assert_eq!(response.status, 201);
        assert_eq!(remote.creates(), 2);
        assert_eq!(remote.refreshes(), 1);
        assert_eq!(
            cache.access_token.as_deref().map(String::as_str),
            Some("pqa_ROTATED")
        );
    }

    #[test]
    fn a_second_401_clears_the_token_and_requires_reauthentication() {
        let store = crate::client::credential::MemoryStore::new();
        store
            .store("postquay/profile", "pqr_SYNTHETIC")
            .expect("store");
        let remote = AlwaysUnauthorized;
        let mut cache = TokenCache::new(
            Some(Zeroizing::new("pqa_OLD".to_owned())),
            SignIn::new(None),
        );
        let identity = identity();
        let failure = match call_with_token(&mut cache, &identity, &store, &remote, |token| {
            remote.create_channel("https://comms.example.test", token, &Value::Null)
        }) {
            Ok(_) => panic!("the second 401 must fail"),
            Err(failure) => failure,
        };
        assert_eq!(failure, WorkerFailure::ReauthRequired);
        assert!(cache.access_token.is_none());
    }

    #[test]
    fn a_revoked_grant_is_distinct_from_a_plain_reauthentication() {
        let revoked = remote_failure(&HttpResponse {
            retry_after: None,
            status: 401,
            body: serde_json::json!({"error": {"code": "device_revoked"}}),
        });
        assert_eq!(revoked, WorkerFailure::GrantRevoked);
        assert_eq!(
            status_for(&revoked),
            WorkerStatus::ReauthRequired {
                error: "device_revoked".to_owned(),
            }
        );

        let plain = remote_failure(&HttpResponse {
            retry_after: None,
            status: 401,
            body: serde_json::json!({"error": {"code": "invalid_token"}}),
        });
        assert_eq!(plain, WorkerFailure::ReauthRequired);
        assert_eq!(
            status_for(&plain),
            WorkerStatus::ReauthRequired {
                error: "invalid_token".to_owned(),
            }
        );
    }

    fn publish_request() -> PublishRequest {
        PublishRequest {
            channel_id: "00000000-0000-4000-8000-0000000000c1".to_owned(),
            agent_id: "00000000-0000-4000-8000-0000000000a1".to_owned(),
            message_id: "00000000-0000-4000-8000-0000000000e1".to_owned(),
            operation_id: "00000000-0000-4000-8000-0000000000f1".to_owned(),
            generation: 1,
            kind: "question".to_owned(),
            recipient: None,
            reply_to: None,
            subject: "synthetic".to_owned(),
            body: "hello".to_owned(),
            attachments: Vec::new(),
            evidence: Vec::new(),
            lease_id: None,
            fencing: None,
        }
    }

    fn session_response() -> HttpResponse {
        HttpResponse {
            retry_after: None,
            status: 201,
            body: serde_json::json!({"session_id": "00000000-0000-4000-8000-0000000000b1"}),
        }
    }

    fn published_response() -> HttpResponse {
        HttpResponse {
            retry_after: None,
            status: 201,
            body: serde_json::json!({
                "message_id": "00000000-0000-4000-8000-0000000000e1",
                "seq": 7,
                "replayed": false,
            }),
        }
    }

    fn receipt_response() -> HttpResponse {
        HttpResponse {
            retry_after: None,
            status: 200,
            body: serde_json::json!({
                "operation_id": "00000000-0000-4000-8000-0000000000f1",
                "channel_id": "00000000-0000-4000-8000-0000000000c1",
                "message_id": "00000000-0000-4000-8000-0000000000e1",
                "seq": 7,
            }),
        }
    }

    fn not_found() -> HttpResponse {
        HttpResponse {
            retry_after: None,
            status: 404,
            body: serde_json::json!({"error": {"code": "not_found"}}),
        }
    }

    /// The committed result a transition or coordinator mutation stores in its
    /// account-keyed receipt. `GET /v1/operations/{id}` returns it under
    /// `result` with the receipt kind (S6-R2).
    fn mutation_receipt_response() -> HttpResponse {
        HttpResponse {
            retry_after: None,
            status: 200,
            body: serde_json::json!({
                "operation_id": "00000000-0000-4000-8000-0000000000f1",
                "channel_id": "00000000-0000-4000-8000-0000000000c1",
                "kind": "transfer",
                "result": {
                    "proposal_id": "proposal",
                    "state": "pending",
                    "preview_id": "preview",
                },
                "created_at": "2026-01-01T00:00:00Z",
            }),
        }
    }

    fn coordination_state_response() -> HttpResponse {
        HttpResponse {
            retry_after: None,
            status: 200,
            body: serde_json::json!({
                "coordinator": {"holder_agent_id": "agent", "revision": 2},
                "lease": {"lease_id": "lease", "fencing": 3, "expires_at": "2026-01-01T00:05:00Z"},
                "receipts": [],
            }),
        }
    }

    /// A remote whose mutation call loses its response. `fetch_operation`
    /// answers with the scripted receipt, so a test proves whether the worker
    /// settles from the same operation ID or reports an uncertain outcome.
    struct DroppedMutation {
        applies: AtomicUsize,
        fetches: AtomicUsize,
        last_operation: Mutex<Option<String>>,
        receipt: fn() -> HttpResponse,
        /// The holder has no lease, and the server answers.
        granted: bool,
        asked: Mutex<Vec<(String, Value)>>,
    }

    impl DroppedMutation {
        fn with_receipt(receipt: fn() -> HttpResponse) -> Self {
            Self {
                applies: AtomicUsize::new(0),
                fetches: AtomicUsize::new(0),
                last_operation: Mutex::new(None),
                receipt,
                granted: false,
                asked: Mutex::default(),
            }
        }
    }

    impl RemoteApi for DroppedMutation {
        fn refresh(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            panic!("the token is cached")
        }
        fn create_channel(&self, _: &str, _: &str, _: &Value) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
        fn list_channels(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
        fn channel_roster(&self, _: &str, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
        fn join_preview(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
        fn redeem(&self, _: &str, _: &str, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
        fn create_session(&self, _: &str, _: &str, _: &Value) -> Result<HttpResponse, ClientError> {
            Ok(session_response())
        }
        fn coordination_read(
            &self,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<HttpResponse, ClientError> {
            let mut state = coordination_state_response();
            if self.granted {
                state.body["lease"] = Value::Null;
            }
            Ok(state)
        }
        fn coordination_action(
            &self,
            _: &str,
            _: &str,
            _: &str,
            action: &str,
            body: &Value,
        ) -> Result<HttpResponse, ClientError> {
            self.applies.fetch_add(1, Ordering::SeqCst);
            if self.granted {
                let mut asked = self.asked.lock().unwrap();
                asked.push((action.to_owned(), body.clone()));
                return Ok(HttpResponse {
                    retry_after: None,
                    status: 200,
                    body: serde_json::json!({"lease_id": "new", "fencing": 4}),
                });
            }
            Err(ClientError::ServiceUnavailable)
        }
        fn transition_apply(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &Value,
        ) -> Result<HttpResponse, ClientError> {
            self.applies.fetch_add(1, Ordering::SeqCst);
            Err(ClientError::ServiceUnavailable)
        }
        fn fetch_operation(
            &self,
            _: &str,
            _: &str,
            operation_id: &str,
        ) -> Result<HttpResponse, ClientError> {
            self.fetches.fetch_add(1, Ordering::SeqCst);
            *self
                .last_operation
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()) = Some(operation_id.to_owned());
            Ok((self.receipt)())
        }
    }

    #[derive(Default)]
    struct DroppedThenReceipt {
        publishes: AtomicUsize,
        fetches: AtomicUsize,
    }

    impl RemoteApi for DroppedThenReceipt {
        fn refresh(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            panic!("the token is cached")
        }
        fn create_channel(&self, _: &str, _: &str, _: &Value) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
        fn list_channels(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
        fn channel_roster(&self, _: &str, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
        fn join_preview(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
        fn redeem(&self, _: &str, _: &str, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
        fn create_session(&self, _: &str, _: &str, _: &Value) -> Result<HttpResponse, ClientError> {
            Ok(session_response())
        }
        fn publish_message(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &Value,
        ) -> Result<HttpResponse, ClientError> {
            self.publishes.fetch_add(1, Ordering::SeqCst);
            Err(ClientError::ServiceUnavailable)
        }
        fn fetch_operation(&self, _: &str, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            self.fetches.fetch_add(1, Ordering::SeqCst);
            Ok(receipt_response())
        }
    }

    #[derive(Default)]
    struct DroppedThenReplay {
        publishes: AtomicUsize,
        fetches: AtomicUsize,
    }

    impl RemoteApi for DroppedThenReplay {
        fn refresh(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            panic!("the token is cached")
        }
        fn create_channel(&self, _: &str, _: &str, _: &Value) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
        fn list_channels(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
        fn channel_roster(&self, _: &str, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
        fn join_preview(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
        fn redeem(&self, _: &str, _: &str, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
        fn create_session(&self, _: &str, _: &str, _: &Value) -> Result<HttpResponse, ClientError> {
            Ok(session_response())
        }
        fn publish_message(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &Value,
        ) -> Result<HttpResponse, ClientError> {
            let call = self.publishes.fetch_add(1, Ordering::SeqCst);
            if call == 0 {
                Err(ClientError::ServiceUnavailable)
            } else {
                Ok(published_response())
            }
        }
        fn fetch_operation(&self, _: &str, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            self.fetches.fetch_add(1, Ordering::SeqCst);
            Ok(not_found())
        }
    }

    #[derive(Default)]
    struct AlwaysDropped {
        publishes: AtomicUsize,
        fetches: AtomicUsize,
    }

    impl RemoteApi for AlwaysDropped {
        fn refresh(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            panic!("the token is cached")
        }
        fn create_channel(&self, _: &str, _: &str, _: &Value) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
        fn list_channels(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
        fn channel_roster(&self, _: &str, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
        fn join_preview(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
        fn redeem(&self, _: &str, _: &str, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
        fn create_session(&self, _: &str, _: &str, _: &Value) -> Result<HttpResponse, ClientError> {
            Ok(session_response())
        }
        fn publish_message(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &Value,
        ) -> Result<HttpResponse, ClientError> {
            self.publishes.fetch_add(1, Ordering::SeqCst);
            Err(ClientError::ServiceUnavailable)
        }
        fn fetch_operation(&self, _: &str, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            self.fetches.fetch_add(1, Ordering::SeqCst);
            Ok(not_found())
        }
    }

    /// A scripted remote for the failure paths. Each callback receives the
    /// zero-based call count for the methods that need it. Unset callbacks
    /// panic, so a test proves exactly which calls the worker made.
    #[derive(Default)]
    struct ScriptedRemote {
        publishes: AtomicUsize,
        fetches: AtomicUsize,
        refreshes: AtomicUsize,
        sessions: AtomicUsize,
        ends: AtomicUsize,
        publish: Option<fn(usize) -> Result<HttpResponse, ClientError>>,
        fetch: Option<fn() -> Result<HttpResponse, ClientError>>,
        refresh: Option<fn() -> Result<HttpResponse, ClientError>>,
        session: Option<fn(usize) -> HttpResponse>,
        roster: Option<fn() -> Result<HttpResponse, ClientError>>,
        reserve: Option<fn(&Value) -> HttpResponse>,
    }

    fn unavailable() -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }

    fn publish_unavailable(_call: usize) -> Result<HttpResponse, ClientError> {
        Err(ClientError::ServiceUnavailable)
    }

    fn lookup_unauthorized() -> Result<HttpResponse, ClientError> {
        Ok(HttpResponse {
            retry_after: None,
            status: 401,
            body: serde_json::json!({"error": {"code": "invalid_token"}}),
        })
    }

    fn lookup_server_error() -> Result<HttpResponse, ClientError> {
        Ok(HttpResponse {
            retry_after: None,
            status: 500,
            body: serde_json::json!({"error": {"code": "internal_error"}}),
        })
    }

    fn lookup_missing() -> Result<HttpResponse, ClientError> {
        Ok(not_found())
    }

    fn publish_then_bad_gateway(call: usize) -> Result<HttpResponse, ClientError> {
        if call == 0 {
            Err(ClientError::ServiceUnavailable)
        } else {
            Ok(HttpResponse {
                retry_after: None,
                status: 502,
                body: serde_json::json!({}),
            })
        }
    }

    fn publish_then_internal_error(call: usize) -> Result<HttpResponse, ClientError> {
        if call == 0 {
            Err(ClientError::ServiceUnavailable)
        } else {
            Ok(HttpResponse {
                retry_after: None,
                status: 500,
                body: serde_json::json!({"error": {"code": "internal_error"}}),
            })
        }
    }

    fn publish_then_unauthorized(call: usize) -> Result<HttpResponse, ClientError> {
        if call == 0 {
            Err(ClientError::ServiceUnavailable)
        } else {
            Ok(HttpResponse {
                retry_after: None,
                status: 401,
                body: serde_json::json!({"error": {"code": "invalid_token"}}),
            })
        }
    }

    fn refresh_unauthorized() -> Result<HttpResponse, ClientError> {
        Ok(HttpResponse {
            retry_after: None,
            status: 401,
            body: serde_json::json!({"error": {"code": "invalid_token"}}),
        })
    }

    fn publish_session_closed_then_ok(call: usize) -> Result<HttpResponse, ClientError> {
        if call == 0 {
            Ok(HttpResponse {
                retry_after: None,
                status: 409,
                body: serde_json::json!({"error": {"code": "session_closed"}}),
            })
        } else {
            Ok(published_response())
        }
    }

    fn two_sessions(call: usize) -> HttpResponse {
        HttpResponse {
            retry_after: None,
            status: 201,
            body: serde_json::json!({
                "session_id": if call == 0 {
                    "00000000-0000-4000-8000-0000000000b1"
                } else {
                    "00000000-0000-4000-8000-0000000000b2"
                },
            }),
        }
    }

    impl RemoteApi for ScriptedRemote {
        fn refresh(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            self.refreshes.fetch_add(1, Ordering::SeqCst);
            match self.refresh {
                Some(callback) => callback(),
                None => panic!("unexpected refresh"),
            }
        }
        fn create_channel(&self, _: &str, _: &str, _: &Value) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
        fn list_channels(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            Ok(HttpResponse {
                retry_after: None,
                status: 200,
                body: serde_json::json!({"channels": [
                    {"channel_id": "channel-one", "name": "pilot", "generation": 1,
                     "visible_from_seq": 1},
                ]}),
            })
        }
        fn channel_roster(&self, _: &str, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            self.roster.expect("unexpected roster")()
        }
        fn join_preview(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
        fn redeem(&self, _: &str, _: &str, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
        fn create_session(&self, _: &str, _: &str, _: &Value) -> Result<HttpResponse, ClientError> {
            let call = self.sessions.fetch_add(1, Ordering::SeqCst);
            match self.session {
                Some(callback) => Ok(callback(call)),
                None => panic!("unexpected session creation"),
            }
        }
        fn publish_message(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &Value,
        ) -> Result<HttpResponse, ClientError> {
            let call = self.publishes.fetch_add(1, Ordering::SeqCst);
            match self.publish {
                Some(callback) => callback(call),
                None => panic!("unexpected publish"),
            }
        }
        fn reserve_upload(
            &self,
            _: &str,
            _: &str,
            _: &str,
            body: &Value,
        ) -> Result<HttpResponse, ClientError> {
            Ok(self.reserve.expect("unexpected reservation")(body))
        }
        fn end_session(&self, _: &str, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            self.ends.fetch_add(1, Ordering::SeqCst);
            Ok(HttpResponse {
                retry_after: None,
                status: 204,
                body: Value::Null,
            })
        }
        fn fetch_operation(&self, _: &str, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            self.fetches.fetch_add(1, Ordering::SeqCst);
            match self.fetch {
                Some(callback) => callback(),
                None => panic!("unexpected receipt lookup"),
            }
        }
    }

    fn scripted_session() -> Option<fn(usize) -> HttpResponse> {
        Some(session_response_at)
    }

    fn session_response_at(_call: usize) -> HttpResponse {
        session_response()
    }

    fn run_scripted(
        remote: &ScriptedRemote,
        request: &PublishRequest,
    ) -> Result<(String, i64, bool), WorkerFailure> {
        let (mut cache, mut sessions) = cached_state();
        let store = crate::client::credential::MemoryStore::new();
        store
            .store("postquay/profile", "pqr_SYNTHETIC")
            .expect("store");
        publish_message(
            &mut cache,
            &mut sessions,
            &identity(),
            &store,
            remote,
            request,
        )
    }

    #[test]
    fn a_receipt_lookup_that_cannot_be_settled_leaves_the_send_uncertain() {
        // A 401 whose refresh also fails, and a 500: neither can prove the
        // first POST did not commit.
        for (fetch, refresh, refreshes) in [
            (
                lookup_unauthorized as fn() -> Result<HttpResponse, ClientError>,
                Some(unavailable as fn() -> Result<HttpResponse, ClientError>),
                1,
            ),
            (
                lookup_server_error as fn() -> Result<HttpResponse, ClientError>,
                None,
                0,
            ),
        ] {
            let remote = ScriptedRemote {
                publish: Some(publish_unavailable),
                fetch: Some(fetch),
                refresh,
                session: scripted_session(),
                ..ScriptedRemote::default()
            };
            let request = publish_request();
            assert_eq!(
                run_scripted(&remote, &request),
                Err(WorkerFailure::Uncertain),
                "a lookup failure must not be reported as a clean failure"
            );
            assert_eq!(remote.publishes.load(Ordering::SeqCst), 1);
            assert_eq!(remote.fetches.load(Ordering::SeqCst), 1);
            assert_eq!(remote.refreshes.load(Ordering::SeqCst), refreshes);
        }
    }

    #[test]
    fn a_dropped_transition_commit_is_settled_from_the_same_operation_receipt() {
        // The server committed the transition but the response was lost. The
        // worker reads the account-keyed receipt with the same operation ID and
        // returns the stored result instead of reporting a failure.
        let remote = DroppedMutation::with_receipt(mutation_receipt_response);
        let (mut cache, mut sessions) = cached_state();
        let store = crate::client::credential::MemoryStore::new();
        store
            .store("postquay/profile", "pqr_SYNTHETIC")
            .expect("store");
        let body = serde_json::json!({"action": "offer", "preview_id": "preview"});
        let result = transition_apply(
            &mut cache,
            &mut sessions,
            &identity(),
            &store,
            &remote,
            "channel",
            "agent",
            body,
            "00000000-0000-4000-8000-0000000000f1",
        )
        .expect("the receipt settles the mutation");
        assert_eq!(result["state"].as_str(), Some("pending"));
        assert_eq!(result["proposal_id"].as_str(), Some("proposal"));
        assert_eq!(result["replayed"].as_bool(), Some(true));
        assert_eq!(remote.applies.load(Ordering::SeqCst), 1);
        assert_eq!(remote.fetches.load(Ordering::SeqCst), 1);
        assert_eq!(
            remote.last_operation.lock().unwrap().as_deref(),
            Some("00000000-0000-4000-8000-0000000000f1"),
            "the lookup reuses the mutation's operation ID"
        );
    }

    /// The operator would do it a second time after reading that it failed.
    #[test]
    fn a_dropped_override_or_duty_is_settled_from_its_receipt() {
        let operation_id = "00000000-0000-4000-8000-0000000000f1";
        let files = crate::file_io::FilePool::start(
            crate::file_io::FILE_THREADS,
            crate::file_io::FILE_QUEUE,
            Arc::new(crate::file_io::RealFs),
        )
        .expect("file pool");
        let (events, _receiver) = mpsc::channel();
        let store = crate::client::credential::MemoryStore::new();
        store
            .store("postquay/profile", "pqr_SYNTHETIC")
            .expect("store");
        for (receipt, settled) in [
            (mutation_receipt_response as fn() -> HttpResponse, true),
            (not_found, false),
        ] {
            for duty in [false, true] {
                let (channel_id, operation_id) = ("channel".to_owned(), operation_id.to_owned());
                let body = serde_json::json!({});
                let request = if duty {
                    WorkerRequest::DutyCreate {
                        channel_id,
                        operation_id,
                        body,
                    }
                } else {
                    WorkerRequest::CoordinatorOverride {
                        channel_id,
                        operation_id,
                        body,
                    }
                };
                let (mut cache, mut sessions) = cached_state();
                let report = run_job(
                    &mut cache,
                    &mut sessions,
                    &identity(),
                    &store,
                    &NoAuth,
                    &DroppedMutation::with_receipt(receipt),
                    &files,
                    &events,
                    request,
                );
                match report.outcome {
                    WorkerOutcome::DutyCreated(body)
                    | WorkerOutcome::CoordinatorOverridden(body) => {
                        assert!(settled);
                        assert_eq!(body["replayed"], true);
                    }
                    WorkerOutcome::Failed(WorkerFailure::Uncertain) => assert!(!settled),
                    other => panic!("{other:?}"),
                }
            }
        }
    }

    #[test]
    fn a_dropped_transition_without_a_receipt_is_uncertain_not_a_failure() {
        // Neither the write nor the lookup answered: the outcome is uncertain
        // and the worker never reports success or a clean failure.
        let remote = DroppedMutation::with_receipt(not_found);
        let (mut cache, mut sessions) = cached_state();
        let store = crate::client::credential::MemoryStore::new();
        store
            .store("postquay/profile", "pqr_SYNTHETIC")
            .expect("store");
        let body = serde_json::json!({"action": "leave", "preview_id": "preview"});
        let result = transition_apply(
            &mut cache,
            &mut sessions,
            &identity(),
            &store,
            &remote,
            "channel",
            "agent",
            body,
            "00000000-0000-4000-8000-0000000000f1",
        );
        assert_eq!(
            result.map_err(|reported| reported.failure),
            Err(WorkerFailure::Uncertain)
        );
        assert_eq!(remote.applies.load(Ordering::SeqCst), 1);
        assert_eq!(remote.fetches.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_dropped_coordinator_request_is_settled_from_its_receipt() {
        let remote = DroppedMutation::with_receipt(mutation_receipt_response);
        let (mut cache, mut sessions) = cached_state();
        let store = crate::client::credential::MemoryStore::new();
        store
            .store("postquay/profile", "pqr_SYNTHETIC")
            .expect("store");
        let result = coordination_transition(
            &mut cache,
            &mut sessions,
            &identity(),
            &store,
            &remote,
            "channel",
            "agent",
            "request",
            "00000000-0000-4000-8000-0000000000f1",
            None,
        )
        .expect("the receipt settles the request");
        assert_eq!(result["state"].as_str(), Some("pending"));
        assert_eq!(result["replayed"].as_bool(), Some(true));
        assert_eq!(remote.applies.load(Ordering::SeqCst), 1);
        assert_eq!(remote.fetches.load(Ordering::SeqCst), 1);
    }

    /// An administrator gave it the role, or its computer slept.
    #[test]
    fn a_holder_without_a_lease_can_release_the_role() {
        for (agent, expected) in [
            ("agent", Ok(vec!["lease", "release"])),
            (
                "other",
                Err(WorkerFailure::Remote("not_coordinator".into())),
            ),
        ] {
            let remote = DroppedMutation {
                granted: true,
                ..DroppedMutation::with_receipt(not_found)
            };
            let (mut cache, mut sessions) = cached_state();
            let store = crate::client::credential::MemoryStore::new();
            store
                .store("postquay/profile", "pqr_SYNTHETIC")
                .expect("store");
            let done = coordination_transition(
                &mut cache,
                &mut sessions,
                &identity(),
                &store,
                &remote,
                "channel",
                agent,
                "release",
                "00000000-0000-4000-8000-0000000000f1",
                None,
            );
            let asked = remote.asked.lock().unwrap();
            let actions: Vec<&str> = asked.iter().map(|(action, _)| action.as_str()).collect();
            assert_eq!(
                done.map(|_| actions).map_err(|reported| reported.failure),
                expected
            );
            if agent == "agent" {
                let (lease, release) = (&asked[0].1, &asked[1].1);
                assert_eq!(lease["revision"], 2);
                assert_eq!(lease["holder_agent_id"], "agent");
                assert_ne!(lease["operation_id"], release["operation_id"]);
                assert_eq!(
                    (&release["lease_id"], &release["fencing"]),
                    (&serde_json::json!("new"), &serde_json::json!(4))
                );
            }
        }
    }

    #[test]
    fn a_dropped_coordinator_request_without_a_receipt_is_uncertain() {
        let remote = DroppedMutation::with_receipt(not_found);
        let (mut cache, mut sessions) = cached_state();
        let store = crate::client::credential::MemoryStore::new();
        store
            .store("postquay/profile", "pqr_SYNTHETIC")
            .expect("store");
        let result = coordination_transition(
            &mut cache,
            &mut sessions,
            &identity(),
            &store,
            &remote,
            "channel",
            "agent",
            "release",
            "00000000-0000-4000-8000-0000000000f1",
            None,
        );
        assert_eq!(
            result.map_err(|reported| reported.failure),
            Err(WorkerFailure::Uncertain)
        );
        assert_eq!(remote.applies.load(Ordering::SeqCst), 1);
        assert_eq!(remote.fetches.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn an_operator_receipt_keeps_only_documented_fields() {
        fn full_receipt() -> Result<HttpResponse, ClientError> {
            Ok(HttpResponse {
                retry_after: None,
                status: 200,
                body: serde_json::json!({
                    "operation_id": "00000000-0000-4000-8000-0000000000f1",
                    "channel_id": "00000000-0000-4000-8000-0000000000c1",
                    "message_id": "00000000-0000-4000-8000-0000000000e1",
                    "seq": 7,
                    "kind": "transfer",
                    "result": "committed",
                    "created_at": "2026-01-01T00:00:00Z",
                    "body": "synthetic body",
                    "reason": "operator override",
                    "effect_ref": "opaque",
                    "access_token": "pqa_SYNTHETIC",
                }),
            })
        }

        let remote = ScriptedRemote {
            fetch: Some(full_receipt),
            ..ScriptedRemote::default()
        };
        let (mut cache, _sessions) = cached_state();
        let store = crate::client::credential::MemoryStore::new();
        store
            .store("postquay/profile", "pqr_SYNTHETIC")
            .expect("store");
        let receipt = fetch_receipt(
            &mut cache,
            &identity(),
            &store,
            &remote,
            "00000000-0000-4000-8000-0000000000f1",
        )
        .expect("receipt");
        assert_eq!(receipt["kind"], "transfer");
        assert_eq!(receipt["result"], "committed");
        for key in ["body", "reason", "effect_ref", "access_token"] {
            assert!(receipt.get(key).is_none(), "{key} leaked: {receipt}");
        }
    }

    #[test]
    fn an_unparseable_repost_response_leaves_the_send_uncertain() {
        let remote = ScriptedRemote {
            publish: Some(publish_then_bad_gateway),
            fetch: Some(lookup_missing),
            session: scripted_session(),
            ..ScriptedRemote::default()
        };
        let request = publish_request();
        assert_eq!(
            run_scripted(&remote, &request),
            Err(WorkerFailure::Uncertain)
        );
        assert_eq!(remote.publishes.load(Ordering::SeqCst), 3);
        assert_eq!(remote.fetches.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_repost_server_error_with_a_code_leaves_the_send_uncertain() {
        // A 500 `internal_error` may follow a commit; it is not a refusal.
        let remote = ScriptedRemote {
            publish: Some(publish_then_internal_error),
            fetch: Some(lookup_missing),
            session: scripted_session(),
            ..ScriptedRemote::default()
        };
        let request = publish_request();
        assert_eq!(
            run_scripted(&remote, &request),
            Err(WorkerFailure::Uncertain)
        );
        assert_eq!(remote.publishes.load(Ordering::SeqCst), 3);
        assert_eq!(remote.fetches.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_repost_that_cannot_refresh_leaves_the_send_uncertain() {
        // The re-post's 401 forces one refresh, which also fails. The first
        // POST may still have committed, so the send stays uncertain.
        let remote = ScriptedRemote {
            publish: Some(publish_then_unauthorized),
            fetch: Some(lookup_missing),
            refresh: Some(refresh_unauthorized),
            session: scripted_session(),
            ..ScriptedRemote::default()
        };
        let request = publish_request();
        assert_eq!(
            run_scripted(&remote, &request),
            Err(WorkerFailure::Uncertain)
        );
        assert_eq!(remote.publishes.load(Ordering::SeqCst), 2);
        assert_eq!(remote.fetches.load(Ordering::SeqCst), 1);
        assert_eq!(remote.refreshes.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_closed_cached_session_is_replaced_once_and_reposted_identically() {
        let remote = ScriptedRemote {
            publish: Some(publish_session_closed_then_ok),
            session: Some(two_sessions),
            ..ScriptedRemote::default()
        };
        let request = publish_request();
        let result = run_scripted(&remote, &request).expect("the fresh session publishes");
        assert_eq!(result, (request.message_id.clone(), 7, false));
        assert_eq!(remote.sessions.load(Ordering::SeqCst), 2);
        assert_eq!(remote.publishes.load(Ordering::SeqCst), 2);
        assert_eq!(remote.fetches.load(Ordering::SeqCst), 0);
    }

    /// An archive ends every session. A new one is what tells the reason.
    #[test]
    fn a_file_is_reserved_again_with_a_new_session() {
        let reserve = |session: fn(usize) -> HttpResponse| {
            let remote = ScriptedRemote {
                session: Some(session),
                reserve: Some(|body| {
                    if body["session_id"] == two_sessions(0).body["session_id"] {
                        return refused_response(409, "session_closed");
                    }
                    HttpResponse {
                        retry_after: None,
                        status: 201,
                        body: serde_json::json!({"upload_id": "upload", "offset": 0}),
                    }
                }),
                ..ScriptedRemote::default()
            };
            let (mut cache, mut sessions) = cached_state();
            let store = crate::client::credential::MemoryStore::new();
            reserve_upload(
                &mut cache,
                &mut sessions,
                &identity(),
                &store,
                &remote,
                "channel",
                "agent",
                "operation",
                "message",
                1,
                1,
                "a.txt",
                1,
                &"a".repeat(64),
            )
        };
        assert_eq!(reserve(two_sessions), Ok(("upload".into(), 0, None)));
        let archived = reserve(|call| match call {
            0 => two_sessions(0),
            _ => refused_response(409, "channel_not_open"),
        });
        assert!(archived_refusal(&archived.unwrap_err()));
    }

    /// Stored without its agent a channel could not be used, and nothing would
    /// look again.
    #[test]
    fn a_channel_is_found_later_when_its_roster_cannot_be_read() {
        let find = |roster: fn() -> Result<HttpResponse, ClientError>| {
            let remote = ScriptedRemote {
                roster: Some(roster),
                ..ScriptedRemote::default()
            };
            let (mut cache, _) = cached_state();
            let store = crate::client::credential::MemoryStore::new();
            reconcile(&mut cache, &identity(), &store, &remote, true, &[], &[])
                .expect("the list was read")
                .0
                .channels
        };
        assert!(find(unavailable).is_empty());
        assert!(find(lookup_server_error).is_empty());
        let found = find(|| {
            Ok(HttpResponse {
                retry_after: None,
                status: 200,
                body: serde_json::json!({"agents": [
                    {"agent_id": "a1", "name": "old", "account_id": "account", "state": "retired"},
                    {"agent_id": "a2", "name": "infra", "account_id": "account", "state": "active"},
                    {"agent_id": "a3", "name": "web", "account_id": "account", "state": "active"},
                    {"agent_id": "a4", "name": "ops", "account_id": "other", "state": "active"},
                ]}),
            })
        });
        let own = [("a2", "infra"), ("a3", "web")];
        assert_eq!(
            found[0].agents,
            own.map(|(id, name)| (id.to_owned(), name.to_owned()))
        );
    }

    #[test]
    fn a_waiting_message_outlives_a_session_the_server_closed() {
        let remote = ScriptedRemote {
            fetch: Some(lookup_missing),
            publish: Some(publish_session_closed_then_ok),
            session: Some(two_sessions),
            ..ScriptedRemote::default()
        };
        let (mut cache, mut sessions) = cached_state();
        let store = crate::client::credential::MemoryStore::new();
        let operation = "00000000-0000-4000-8000-0000000000f1";
        let (outcomes, _) = queue_reconcile(
            &mut cache,
            &mut sessions,
            &identity(),
            &store,
            &remote,
            &[queue_entry(
                operation,
                true,
                Some(replay_request(operation)),
            )],
        );
        assert!(
            matches!(outcomes.as_slice(), [QueueOutcome::Accepted { .. }]),
            "a closed session says nothing about the message"
        );
        assert_eq!(remote.publishes.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_refused_repeat_is_checked_against_the_receipt_before_it_counts() {
        // The first request arrived but its answer was lost. The channel was
        // archived meanwhile, so the repeat is refused.
        static LOOKUPS: AtomicUsize = AtomicUsize::new(0);
        fn missing_then_found() -> Result<HttpResponse, ClientError> {
            if LOOKUPS.fetch_add(1, Ordering::SeqCst) == 0 {
                return lookup_missing();
            }
            Ok(HttpResponse {
                retry_after: None,
                status: 200,
                body: published_response().body,
            })
        }
        let remote = ScriptedRemote {
            fetch: Some(missing_then_found),
            publish: Some(|call| {
                if call == 0 {
                    unavailable()
                } else {
                    Ok(refused_response(409, "channel_not_open"))
                }
            }),
            session: scripted_session(),
            ..ScriptedRemote::default()
        };
        let request = publish_request();
        let result = run_scripted(&remote, &request).expect("it was delivered");
        assert_eq!(result.0, request.message_id);
        assert!(result.2, "the receipt settled it");
    }

    /// The time a computer slept counts, and a clock that was set back does not
    /// make an old session look new.
    #[test]
    fn a_session_is_renewed_after_a_sleep_or_a_changed_clock() {
        let now = SystemTime::now();
        let session = CachedSession {
            session_id: "session".to_owned(),
            last_seen: now,
        };
        assert!(session.is_fresh(now + Duration::from_secs(19)));
        assert!(!session.is_fresh(now + SESSION_RENEW_AFTER));
        assert!(!session.is_fresh(now + Duration::from_secs(3600)));
        assert!(!session.is_fresh(now - Duration::from_secs(1)));
    }

    #[test]
    fn the_session_renewal_threshold_stays_inside_the_active_window() {
        assert_eq!(SESSION_RENEW_AFTER, Duration::from_secs(20));
        assert_eq!(SESSION_HEARTBEAT, Duration::from_secs(30));
        assert!(
            SESSION_RENEW_AFTER < SESSION_HEARTBEAT,
            "a session renewed at the threshold is younger than one daemon tick"
        );
    }

    #[test]
    fn two_threads_of_a_profile_start_one_session() {
        // The server keeps one: a second would end the session of the first.
        let remote = ScriptedRemote {
            session: Some(|_| {
                thread::sleep(Duration::from_millis(100));
                session_response()
            }),
            ..ScriptedRemote::default()
        };
        let sessions = SessionCache::default();
        thread::scope(|scope| {
            for _ in 0..2 {
                let mut sessions = sessions.clone();
                let remote = &remote;
                scope.spawn(move || {
                    let (mut cache, _) = cached_state();
                    let store = crate::client::credential::MemoryStore::new();
                    ensure_session(
                        &mut cache,
                        &mut sessions,
                        &identity(),
                        &store,
                        remote,
                        "chan",
                        "alpha",
                    )
                    .expect("session");
                });
            }
        });
        assert_eq!(remote.sessions.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn two_threads_replace_a_refused_session_once() {
        let remote = ScriptedRemote {
            session: Some(two_sessions),
            ..ScriptedRemote::default()
        };
        let (mut cache, mut sessions) = cached_state();
        let store = crate::client::credential::MemoryStore::new();
        let mut renew = |refused: &str| {
            renew_session(
                &mut cache,
                &mut sessions,
                &identity(),
                &store,
                &remote,
                "chan",
                "alpha",
                refused,
            )
            .expect("session")
        };
        let first = renew("the refused one");
        // The other thread was refused the same session.
        assert_eq!(renew("the refused one"), first);
        assert_eq!(remote.sessions.load(Ordering::SeqCst), 1);
        assert_ne!(renew(&first), first);
    }

    #[test]
    fn a_session_that_is_being_started_is_ended_with_its_channel() {
        static STARTING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        let remote = ScriptedRemote {
            session: Some(|_| {
                STARTING.store(true, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(100));
                session_response()
            }),
            ..ScriptedRemote::default()
        };
        let sessions = SessionCache::default();
        thread::scope(|scope| {
            let mut starting = sessions.clone();
            let remote = &remote;
            scope.spawn(move || {
                let (mut cache, _) = cached_state();
                let store = crate::client::credential::MemoryStore::new();
                ensure_session(
                    &mut cache,
                    &mut starting,
                    &identity(),
                    &store,
                    remote,
                    "chan",
                    "alpha",
                )
                .expect("session");
            });
            while !STARTING.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(1));
            }
            let (mut cache, _) = cached_state();
            end_session(
                &mut cache,
                &mut sessions.clone(),
                &identity(),
                &crate::client::credential::MemoryStore::new(),
                remote,
                "chan",
            )
            .expect("end");
        });
        assert_eq!(remote.ends.load(Ordering::SeqCst), 1);
        assert!(sessions.known().is_empty());
    }

    /// The message may have arrived, whatever the server says to the question.
    #[test]
    fn a_refused_receipt_lookup_settles_nothing_without_consent() {
        type Fetch = fn() -> Result<HttpResponse, ClientError>;
        let cases: [(Fetch, bool); 2] = [
            (|| Ok(refused_response(403, "membership_revoked")), true),
            (|| Ok(refused_response(400, "invalid_request")), false),
        ];
        for (fetch, holds) in cases {
            for consent in [false, true] {
                let remote = ScriptedRemote {
                    fetch: Some(fetch),
                    ..ScriptedRemote::default()
                };
                let (mut cache, mut sessions) = cached_state();
                let operation = "00000000-0000-4000-8000-0000000000f1";
                let entry = queue_entry(operation, consent, Some(replay_request(operation)));
                let (outcomes, _) = queue_reconcile(
                    &mut cache,
                    &mut sessions,
                    &identity(),
                    &crate::client::credential::MemoryStore::new(),
                    &remote,
                    &[entry],
                );
                let held = matches!(&outcomes[..], [QueueOutcome::Held { .. }]);
                let kept = matches!(&outcomes[..], [QueueOutcome::Retry { .. }]);
                assert_eq!((held, kept), (holds && consent, !(holds && consent)));
            }
        }
    }

    /// Each attempt may wait half a minute for a server that does not answer.
    #[test]
    fn a_queue_asks_an_unreachable_server_only_once() {
        let remote = ScriptedRemote {
            fetch: Some(|| Err(ClientError::ServiceUnavailable)),
            ..ScriptedRemote::default()
        };
        let (mut cache, mut sessions) = cached_state();
        let entries = [1, 2, 3].map(|index| {
            let operation = format!("00000000-0000-4000-8000-0000000000f{index}");
            queue_entry(&operation, true, Some(replay_request(&operation)))
        });
        let (outcomes, status) = queue_reconcile(
            &mut cache,
            &mut sessions,
            &identity(),
            &crate::client::credential::MemoryStore::new(),
            &remote,
            &entries,
        );
        assert_eq!(outcomes.len(), 3);
        for outcome in outcomes {
            assert!(matches!(outcome, QueueOutcome::Retry { .. }), "{outcome:?}");
        }
        assert!(matches!(status, WorkerStatus::Offline { .. }));
        assert_eq!(remote.fetches.load(Ordering::SeqCst), 1);
    }

    /// Other work of the profile waits for the pass, so it must end soon.
    #[test]
    fn a_queue_pass_ends_after_an_unanswered_send_or_its_time() {
        let entries = [1, 2, 3].map(|index| {
            let operation = format!("00000000-0000-4000-8000-0000000000f{index}");
            queue_entry(&operation, true, Some(replay_request(&operation)))
        });
        let store = crate::client::credential::MemoryStore::new();
        for (publish, limit, first, again) in [
            (
                (|_| Err(ClientError::ServiceUnavailable)) as fn(usize) -> _,
                QUEUE_PASS,
                "uncertain",
                QUEUE_BACKOFF,
            ),
            (
                |_| Ok(refused_response(422, "invalid_payload")),
                Duration::ZERO,
                "failed",
                Duration::ZERO,
            ),
        ] {
            let remote = ScriptedRemote {
                fetch: Some(lookup_missing),
                session: scripted_session(),
                publish: Some(publish),
                ..ScriptedRemote::default()
            };
            let (mut cache, mut sessions) = cached_state();
            let (outcomes, _, next) = queue_pass(
                &mut cache,
                &mut sessions,
                &identity(),
                &store,
                &remote,
                &entries,
                limit,
            );
            assert_eq!(next, Some(again));
            assert_eq!(remote.publishes.load(Ordering::SeqCst), 1);
            let kinds: Vec<_> = outcomes
                .iter()
                .map(|outcome| match outcome {
                    QueueOutcome::Uncertain { .. } => "uncertain",
                    QueueOutcome::Failed { .. } => "failed",
                    QueueOutcome::Retry { .. } => "retry",
                    _ => "other",
                })
                .collect();
            assert_eq!(kinds, [first, "retry", "retry"]);
        }
    }

    /// The lookup of the first one fails for the moment, and that of the others
    /// does not.
    #[test]
    fn a_queue_pass_sends_nothing_before_an_older_message_of_the_conversation() {
        let mut entries = [1, 2, 3].map(|index| {
            let operation = format!("00000000-0000-4000-8000-0000000000f{index}");
            queue_entry(&operation, true, Some(replay_request(&operation)))
        });
        entries[1].thread_id = entries[0].thread_id.clone();
        static LOOKUPS: AtomicUsize = AtomicUsize::new(0);
        let remote = ScriptedRemote {
            fetch: Some(|| match LOOKUPS.fetch_add(1, Ordering::SeqCst) {
                0 => Ok(refused_response(500, "internal_error")),
                _ => lookup_missing(),
            }),
            session: scripted_session(),
            publish: Some(|_| Ok(refused_response(422, "invalid_payload"))),
            ..ScriptedRemote::default()
        };
        let (mut cache, mut sessions) = cached_state();
        let (outcomes, _, _) = queue_pass(
            &mut cache,
            &mut sessions,
            &identity(),
            &crate::client::credential::MemoryStore::new(),
            &remote,
            &entries,
            QUEUE_PASS,
        );
        assert!(
            matches!(
                outcomes.as_slice(),
                [
                    QueueOutcome::Retry { .. },
                    QueueOutcome::Retry { .. },
                    QueueOutcome::Failed { .. }
                ]
            ),
            "{outcomes:?}"
        );
    }

    #[test]
    fn a_passing_failure_keeps_a_queued_message_for_the_next_pass() {
        let entries = [1, 2].map(|index| {
            let operation = format!("00000000-0000-4000-8000-0000000000f{index}");
            queue_entry(&operation, true, Some(replay_request(&operation)))
        });
        let store = crate::client::credential::MemoryStore::new();
        let empty = |status| HttpResponse {
            status,
            retry_after: None,
            body: Value::Null,
        };
        type Lookup = fn() -> Result<HttpResponse, ClientError>;
        for fetch in [lookup_missing as Lookup, || {
            Ok(refused_response(500, "internal_error"))
        }] {
            let remote = ScriptedRemote {
                fetch: Some(fetch),
                session: scripted_session(),
                publish: Some(|_| Ok(refused_response(503, "queue_full"))),
                ..ScriptedRemote::default()
            };
            let (mut cache, mut sessions) = cached_state();
            let (outcomes, status, next) = queue_pass(
                &mut cache,
                &mut sessions,
                &identity(),
                &store,
                &remote,
                &entries,
                QUEUE_PASS,
            );
            assert_eq!(next, Some(QUEUE_BACKOFF));
            assert_eq!(status, WorkerStatus::Connected);
            assert!(remote.publishes.load(Ordering::SeqCst) <= 1);
            let kept = |outcome: &QueueOutcome| matches!(outcome, QueueOutcome::Retry { .. });
            assert!(outcomes.iter().all(kept), "{outcomes:?}");
            // The same when the pass ran out of time after the first message.
            let (outcomes, _, next) = queue_pass(
                &mut cache,
                &mut sessions,
                &identity(),
                &store,
                &remote,
                &entries,
                Duration::ZERO,
            );
            assert_eq!(next, Some(QUEUE_BACKOFF));
            assert!(outcomes.iter().all(kept), "{outcomes:?}");
        }
        // A proxy speaks for a server that is away. Our own refusals are final.
        for status in [408, 429, 500, 502, 503, 504] {
            assert_eq!(remote_failure(&empty(status)), WorkerFailure::Unavailable);
        }
        assert_eq!(remote_failure(&empty(400)), WorkerFailure::InvalidResponse);
        for code in ["insufficient_storage", "unavailable", "not_found"] {
            assert!(!is_passing(&remote_failure(&refused_response(503, code))));
        }
    }

    #[test]
    fn a_send_that_was_taken_is_not_failed_for_an_unreadable_answer() {
        let remote = ScriptedRemote {
            session: scripted_session(),
            publish: Some(|_| {
                Ok(HttpResponse {
                    status: 200,
                    retry_after: None,
                    body: Value::Null,
                })
            }),
            ..ScriptedRemote::default()
        };
        let (mut cache, mut sessions) = cached_state();
        let store = crate::client::credential::MemoryStore::new();
        let sent = publish_message(
            &mut cache,
            &mut sessions,
            &identity(),
            &store,
            &remote,
            &replay_request("00000000-0000-4000-8000-0000000000f1"),
        );
        assert_eq!(sent, Err(WorkerFailure::Uncertain));
        // The same from the queue.
        let remote = ScriptedRemote {
            session: scripted_session(),
            fetch: Some(lookup_missing),
            ..remote
        };
        let operation = "00000000-0000-4000-8000-0000000000f2";
        let entry = queue_entry(operation, true, Some(replay_request(operation)));
        let (outcomes, _) = queue_reconcile(
            &mut cache,
            &mut sessions,
            &identity(),
            &store,
            &remote,
            &[entry],
        );
        assert!(
            matches!(&outcomes[..], [QueueOutcome::Uncertain { .. }]),
            "{outcomes:?}"
        );
    }

    #[test]
    fn a_refused_session_renewal_holds_the_rest_of_the_channel_queue() {
        let remote = ScriptedRemote {
            fetch: Some(lookup_missing),
            publish: Some(publish_session_closed_then_ok),
            session: Some(|call| {
                if call == 0 {
                    session_response()
                } else {
                    refused_response(409, "channel_not_open")
                }
            }),
            ..ScriptedRemote::default()
        };
        let (mut cache, mut sessions) = cached_state();
        let entries = [
            "00000000-0000-4000-8000-0000000000f1",
            "00000000-0000-4000-8000-0000000000f2",
        ]
        .map(|operation| queue_entry(operation, true, Some(replay_request(operation))));
        let (outcomes, _) = queue_reconcile(
            &mut cache,
            &mut sessions,
            &identity(),
            &crate::client::credential::MemoryStore::new(),
            &remote,
            &entries,
        );
        assert_eq!(outcomes.len(), 2);
        for outcome in outcomes {
            assert!(
                matches!(&outcome, QueueOutcome::Held { reason, archived: true, .. }
                    if reason == "stale_generation"),
                "{outcome:?}"
            );
        }
        assert_eq!(remote.fetches.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_stopped_worker_does_not_sign_out_a_newer_sign_in() {
        struct Revokes(AtomicUsize);
        impl AuthHttp for Revokes {
            fn logout(&self, _: &str, _: &str) -> Result<(), ClientError> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }
        let store = crate::client::credential::MemoryStore::new();
        store.store("postquay/profile", "pqr_NEWER").expect("store");
        let auth = Revokes(AtomicUsize::new(0));
        let (mut cache, _) = cached_state();
        assert_eq!(logout(&mut cache, &identity(), &store, &auth), Ok(()));
        assert_eq!(auth.0.load(Ordering::SeqCst), 1);
        assert!(
            cache.access_token.is_none() && cache.shared.token.lock().unwrap().is_none(),
            "logout must forget cached access tokens once server revocation succeeds"
        );
        cache.shared.end();
        assert_eq!(
            logout(&mut cache, &identity(), &store, &auth),
            Err(WorkerFailure::Unavailable)
        );
        assert_eq!(auth.0.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn cycle47_tombstone_and_retirements_enforce_403_revocation_and_5xx_unavailable() {
        struct ProbeRemote(u16, &'static str);
        impl RemoteApi for ProbeRemote {
            fn refresh(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
                Err(ClientError::ServiceUnavailable)
            }
            fn create_channel(
                &self,
                _: &str,
                _: &str,
                _: &Value,
            ) -> Result<HttpResponse, ClientError> {
                unreachable!()
            }
            fn list_channels(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
                unreachable!()
            }
            fn channel_roster(
                &self,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                unreachable!()
            }
            fn join_preview(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                unreachable!()
            }
            fn redeem(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                unreachable!()
            }
            fn fetch_tombstone(
                &self,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                Ok(refused_response(self.0, self.1))
            }
            fn fetch_retirements(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: i64,
                _: Option<&str>,
            ) -> Result<HttpResponse, ClientError> {
                Ok(refused_response(self.0, self.1))
            }
        }

        let store = crate::client::credential::MemoryStore::new();
        let (mut cache, _) = cached_state();
        cache.access_token = Some(Zeroizing::new("pqa_cached".to_owned()));

        // HTTP 403 account_disabled must map to GrantRevoked -> ReauthRequired, never Connected.
        let disabled = ProbeRemote(403, "account_disabled");
        let tomb_err =
            fetch_tombstone(&mut cache, &identity(), &store, &disabled, "ch-1").unwrap_err();
        assert_eq!(tomb_err, WorkerFailure::GrantRevoked);
        assert!(matches!(
            WorkerReport::failed(tomb_err).status,
            WorkerStatus::ReauthRequired { .. }
        ));
        let ret_err =
            fetch_retirements(&mut cache, &identity(), &store, &disabled, "ch-1", 0, None)
                .unwrap_err();
        assert_eq!(ret_err, WorkerFailure::GrantRevoked);
        assert!(matches!(
            WorkerReport::failed(ret_err).status,
            WorkerStatus::ReauthRequired { .. }
        ));

        // HTTP 502/503/429 must map to Unavailable -> Offline (never promoting OFFLINE to Connected).
        for status in [429, 500, 502, 503] {
            let overloaded = ProbeRemote(status, "rate_limited");
            assert_eq!(
                fetch_tombstone(&mut cache, &identity(), &store, &overloaded, "ch-1").unwrap_err(),
                WorkerFailure::Unavailable,
                "tombstone status {status}"
            );
            assert_eq!(
                fetch_retirements(
                    &mut cache,
                    &identity(),
                    &store,
                    &overloaded,
                    "ch-1",
                    0,
                    None
                )
                .unwrap_err(),
                WorkerFailure::Unavailable,
                "retirements status {status}"
            );
        }
    }

    #[test]
    fn a_disabled_account_ends_the_sign_in_whatever_was_asked() {
        let failure = remote_failure(&refused_response(403, "account_disabled"));
        assert_eq!(failure, WorkerFailure::GrantRevoked);
        assert!(matches!(
            status_for(&failure),
            WorkerStatus::ReauthRequired { .. }
        ));
    }

    #[test]
    fn ending_a_channel_ends_every_agent_session_and_leaves_other_channels() {
        let remote = ScriptedRemote::default();
        let mut sessions = SessionCache::default();
        let now = SystemTime::now();
        for (channel, agent, session) in [
            ("chan", "alpha", "00000000-0000-4000-8000-0000000000b1"),
            ("chan", "beta", "00000000-0000-4000-8000-0000000000b2"),
            ("other", "alpha", "00000000-0000-4000-8000-0000000000b3"),
        ] {
            sessions.known().insert(
                session_key(channel, agent),
                CachedSession {
                    session_id: session.to_owned(),
                    last_seen: now,
                },
            );
        }
        let mut cache = TokenCache::new(
            Some(Zeroizing::new("pqa_SYNTHETIC".to_owned())),
            SignIn::new(None),
        );
        end_session(
            &mut cache,
            &mut sessions,
            &identity(),
            &crate::client::credential::MemoryStore::new(),
            &remote,
            "chan",
        )
        .expect("end");
        assert_eq!(remote.ends.load(Ordering::SeqCst), 2);
        assert!(!sessions.known().contains_key(&session_key("chan", "alpha")));
        assert!(!sessions.known().contains_key(&session_key("chan", "beta")));
        assert!(
            sessions
                .known()
                .contains_key(&session_key("other", "alpha"))
        );
    }

    fn cached_state() -> (TokenCache, SessionCache) {
        (
            TokenCache::new(
                Some(Zeroizing::new("pqa_SYNTHETIC".to_owned())),
                SignIn::new(None),
            ),
            SessionCache::default(),
        )
    }

    /// A synthetic upload server that answers the next N chunk or completion
    /// requests with a status and then accepts the retry.
    struct StatusUploadRemote {
        chunk_status: Mutex<VecDeque<u16>>,
        complete_status: Mutex<VecDeque<u16>>,
        chunks: AtomicUsize,
        completes: AtomicUsize,
    }

    impl StatusUploadRemote {
        fn new(chunk: &[u16], complete: &[u16]) -> Self {
            Self {
                chunk_status: Mutex::new(chunk.iter().copied().collect()),
                complete_status: Mutex::new(complete.iter().copied().collect()),
                chunks: AtomicUsize::new(0),
                completes: AtomicUsize::new(0),
            }
        }
    }

    impl RemoteApi for StatusUploadRemote {
        fn refresh(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            panic!("the token is cached")
        }
        fn create_channel(&self, _: &str, _: &str, _: &Value) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
        fn list_channels(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
        fn channel_roster(&self, _: &str, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
        fn join_preview(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
        fn redeem(&self, _: &str, _: &str, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
        fn create_session(&self, _: &str, _: &str, _: &Value) -> Result<HttpResponse, ClientError> {
            Ok(session_response())
        }
        fn upload_chunk(
            &self,
            _: &str,
            _: &str,
            _: &str,
            offset: u64,
            bytes: &[u8],
        ) -> Result<HttpResponse, ClientError> {
            if let Some(status) = self.chunk_status.lock().unwrap().pop_front() {
                return Ok(HttpResponse {
                    retry_after: None,
                    status,
                    body: Value::Null,
                });
            }
            self.chunks.fetch_add(1, Ordering::SeqCst);
            Ok(HttpResponse {
                retry_after: None,
                status: 200,
                body: serde_json::json!({"offset": offset + bytes.len() as u64}),
            })
        }
        fn complete_upload(&self, _: &str, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            if let Some(status) = self.complete_status.lock().unwrap().pop_front() {
                return Ok(HttpResponse {
                    retry_after: None,
                    status,
                    body: Value::Null,
                });
            }
            self.completes.fetch_add(1, Ordering::SeqCst);
            Ok(HttpResponse {
                retry_after: None,
                status: 200,
                body: serde_json::json!({
                    "blob_id": "00000000-0000-4000-8000-0000000000b9",
                    "size_bytes": 4,
                    "sha256": "a".repeat(64),
                }),
            })
        }
    }

    #[test]
    fn a_chunk_or_completion_timeout_is_a_retryable_transport_failure() {
        for status in [408u16, 502, 503, 504] {
            let remote = StatusUploadRemote::new(&[status], &[status]);
            let store = crate::client::credential::MemoryStore::new();
            store
                .store("postquay/profile", "pqr_SYNTHETIC")
                .expect("store");
            let (mut cache, mut sessions) = cached_state();
            let identity = identity();
            let chunk = upload_chunk(
                &mut cache,
                &mut sessions,
                &identity,
                &store,
                &remote,
                "00000000-0000-4000-8000-0000000000c1",
                "00000000-0000-4000-8000-0000000000a1",
                "00000000-0000-4000-8000-0000000000e9",
                0,
                b"abcd",
            );
            assert_eq!(chunk, Err(WorkerFailure::Unavailable), "{status}");
            assert_eq!(
                upload_chunk(
                    &mut cache,
                    &mut sessions,
                    &identity,
                    &store,
                    &remote,
                    "00000000-0000-4000-8000-0000000000c1",
                    "00000000-0000-4000-8000-0000000000a1",
                    "00000000-0000-4000-8000-0000000000e9",
                    0,
                    b"abcd",
                )
                .expect("the chunk retry succeeds"),
                4
            );
            assert_eq!(remote.chunks.load(Ordering::SeqCst), 1);

            let completed = complete_upload(
                &mut cache,
                &mut sessions,
                &identity,
                &store,
                &remote,
                "00000000-0000-4000-8000-0000000000c1",
                "00000000-0000-4000-8000-0000000000a1",
                "00000000-0000-4000-8000-0000000000e9",
            );
            assert_eq!(completed, Err(WorkerFailure::Unavailable), "{status}");
            let (blob_id, size_bytes, sha256) = complete_upload(
                &mut cache,
                &mut sessions,
                &identity,
                &store,
                &remote,
                "00000000-0000-4000-8000-0000000000c1",
                "00000000-0000-4000-8000-0000000000a1",
                "00000000-0000-4000-8000-0000000000e9",
            )
            .expect("the completion retry succeeds");
            assert_eq!(blob_id, "00000000-0000-4000-8000-0000000000b9");
            assert_eq!(size_bytes, 4);
            assert_eq!(sha256, "a".repeat(64));
            assert_eq!(remote.completes.load(Ordering::SeqCst), 1);
        }
    }

    #[test]
    fn a_dropped_response_is_answered_by_the_receipt_without_a_repost() {
        let (mut cache, mut sessions) = cached_state();
        let remote = DroppedThenReceipt::default();
        let identity = identity();
        let request = publish_request();
        let result = publish_message(
            &mut cache,
            &mut sessions,
            &identity,
            &crate::client::credential::MemoryStore::new(),
            &remote,
            &request,
        )
        .expect("receipt reconciles");
        assert_eq!(result, (request.message_id.clone(), 7, true));
        assert_eq!(remote.publishes.load(Ordering::SeqCst), 1);
        assert_eq!(remote.fetches.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_missing_receipt_reposts_the_identical_request_once() {
        let (mut cache, mut sessions) = cached_state();
        let remote = DroppedThenReplay::default();
        let identity = identity();
        let request = publish_request();
        let result = publish_message(
            &mut cache,
            &mut sessions,
            &identity,
            &crate::client::credential::MemoryStore::new(),
            &remote,
            &request,
        )
        .expect("the identical replay succeeds");
        assert_eq!(result, (request.message_id.clone(), 7, false));
        assert_eq!(remote.publishes.load(Ordering::SeqCst), 2);
        assert_eq!(remote.fetches.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn two_exhausted_reposts_leave_the_send_uncertain_without_a_new_operation() {
        let (mut cache, mut sessions) = cached_state();
        let remote = AlwaysDropped::default();
        let identity = identity();
        let request = publish_request();
        let failure = match publish_message(
            &mut cache,
            &mut sessions,
            &identity,
            &crate::client::credential::MemoryStore::new(),
            &remote,
            &request,
        ) {
            Ok(_) => panic!("exhausted attempts must stay uncertain"),
            Err(failure) => failure,
        };
        assert_eq!(failure, WorkerFailure::Uncertain);
        assert_eq!(failure_code(&failure), "uncertain_outcome");
        assert_eq!(remote.publishes.load(Ordering::SeqCst), 3);
        assert_eq!(remote.fetches.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn identity_copies_only_non_secret_metadata() {
        let identity = identity();
        assert_eq!(identity.credential_ref.as_deref(), Some("postquay/profile"));
        assert!(
            !identity
                .credential_ref
                .as_deref()
                .unwrap()
                .starts_with("pqr_")
        );
        assert_eq!(status_for(&WorkerFailure::Locked), WorkerStatus::Locked);
        assert_eq!(
            status_for(&WorkerFailure::ReauthRequired),
            WorkerStatus::ReauthRequired {
                error: "invalid_token".to_owned()
            }
        );
        assert_eq!(
            failure_code(&WorkerFailure::Unavailable),
            "remote_unavailable"
        );
    }

    fn queue_entry(
        operation_id: &str,
        allow_queue: bool,
        replay: Option<PublishRequest>,
    ) -> QueueReconcileEntry {
        QueueReconcileEntry {
            channel_id: publish_request().channel_id,
            agent_id: publish_request().agent_id,
            message_id: publish_request().message_id,
            thread_id: operation_id.to_owned(),
            operation_id: operation_id.to_owned(),
            allow_queue,
            replay,
        }
    }

    fn replay_request(operation_id: &str) -> PublishRequest {
        PublishRequest {
            operation_id: operation_id.to_owned(),
            ..publish_request()
        }
    }

    fn refused_response(status: u16, code: &str) -> HttpResponse {
        HttpResponse {
            retry_after: None,
            status,
            body: serde_json::json!({"error": {"code": code}}),
        }
    }

    fn refresh_credentials() -> HttpResponse {
        HttpResponse {
            retry_after: None,
            status: 200,
            body: serde_json::json!({
                "account": {
                    "account_id": "account-synthetic",
                    "subject": "subject-synthetic",
                    "issuer": "https://issuer.example.test",
                },
                "device": {
                    "device_id": "00000000-0000-4000-8000-0000000000d1",
                    "hostname_label": "synthetic-host",
                },
                "access_token": "pqa_SYNTHETIC",
                "refresh_secret": "pqr_SYNTHETIC",
                "access_expires_at": "2026-01-01T00:05:00Z",
                "refresh_expires_at": "2026-02-01T00:00:00Z",
            }),
        }
    }

    fn refresh_ok() -> Result<HttpResponse, ClientError> {
        Ok(refresh_credentials())
    }

    fn publish_refused_device_revoked(_: usize) -> Result<HttpResponse, ClientError> {
        Ok(refused_response(401, "device_revoked"))
    }

    fn publish_refused_membership(_: usize) -> Result<HttpResponse, ClientError> {
        Ok(refused_response(404, "not_found"))
    }

    fn publish_refused_generation(_: usize) -> Result<HttpResponse, ClientError> {
        Ok(refused_response(409, "stale_generation"))
    }

    #[test]
    fn a_server_refusal_during_replay_holds_every_row_without_a_retry() {
        let channel = publish_request().channel_id;
        let other_channel = "00000000-0000-4000-8000-0000000000c2".to_owned();
        for (publish, refresh, reason, second_channel, publishes) in [
            (
                publish_refused_device_revoked as fn(usize) -> Result<HttpResponse, ClientError>,
                Some(refresh_ok as fn() -> Result<HttpResponse, ClientError>),
                "grant_revoked",
                other_channel.clone(),
                // The 401 forces exactly one token refresh and one identical
                // retry; the second 401 is the grant refusal.
                2,
            ),
            (
                publish_refused_membership as fn(usize) -> Result<HttpResponse, ClientError>,
                None,
                "membership_revoked",
                channel.clone(),
                1,
            ),
            (
                publish_refused_generation as fn(usize) -> Result<HttpResponse, ClientError>,
                None,
                "stale_generation",
                channel.clone(),
                1,
            ),
        ] {
            let expected_second_channel = second_channel.clone();
            let remote = ScriptedRemote {
                fetch: Some(lookup_missing),
                refresh,
                session: scripted_session(),
                publish: Some(publish),
                ..ScriptedRemote::default()
            };
            let (mut cache, mut sessions) = cached_state();
            let store = crate::client::credential::MemoryStore::new();
            store
                .store("postquay/profile", "pqr_SYNTHETIC")
                .expect("store synthetic secret");
            let first = "00000000-0000-4000-8000-0000000000f1";
            let second = "00000000-0000-4000-8000-0000000000f2";
            let entries = vec![
                QueueReconcileEntry {
                    channel_id: channel.clone(),
                    agent_id: publish_request().agent_id,
                    message_id: publish_request().message_id,
                    thread_id: first.to_owned(),
                    operation_id: first.to_owned(),
                    allow_queue: true,
                    replay: Some(replay_request(first)),
                },
                QueueReconcileEntry {
                    channel_id: second_channel,
                    agent_id: publish_request().agent_id,
                    message_id: publish_request().message_id,
                    thread_id: second.to_owned(),
                    operation_id: second.to_owned(),
                    allow_queue: true,
                    replay: Some(replay_request(second)),
                },
            ];
            let (outcomes, _status) = queue_reconcile(
                &mut cache,
                &mut sessions,
                &identity(),
                &store,
                &remote,
                &entries,
            );
            assert_eq!(
                outcomes,
                vec![
                    QueueOutcome::Held {
                        operation_id: first.to_owned(),
                        channel_id: channel.clone(),
                        reason: reason.to_owned(),
                        archived: false,
                    },
                    QueueOutcome::Held {
                        operation_id: second.to_owned(),
                        channel_id: expected_second_channel,
                        reason: reason.to_owned(),
                        archived: false,
                    },
                ],
                "{reason}"
            );
            assert_eq!(
                remote.publishes.load(Ordering::SeqCst),
                publishes,
                "a refused row is held and nothing further is retried ({reason})"
            );
            assert_eq!(remote.fetches.load(Ordering::SeqCst), 1);
        }
    }

    /// The server has no use for an answer to a message that is held here.
    #[test]
    fn what_stands_behind_a_held_message_is_not_sent() {
        let remote = ScriptedRemote {
            fetch: Some(lookup_missing),
            session: scripted_session(),
            publish: Some(|_| Ok(refused_response(400, "invalid_parent"))),
            ..ScriptedRemote::default()
        };
        let (mut cache, mut sessions) = cached_state();
        let store = crate::client::credential::MemoryStore::new();
        store
            .store("postquay/profile", "pqr_SYNTHETIC")
            .expect("store synthetic secret");
        let ids = [1, 2].map(|n| format!("00000000-0000-4000-8000-0000000000f{n}"));
        let entries = ids.each_ref().map(|operation_id| QueueReconcileEntry {
            channel_id: publish_request().channel_id,
            agent_id: publish_request().agent_id,
            message_id: publish_request().message_id,
            thread_id: "one".to_owned(),
            operation_id: operation_id.clone(),
            allow_queue: true,
            replay: Some(replay_request(operation_id)),
        });
        let (outcomes, _status, again) = queue_pass(
            &mut cache,
            &mut sessions,
            &identity(),
            &store,
            &remote,
            &entries,
            Duration::from_secs(3600),
        );
        assert!(matches!(
            &outcomes[..],
            [QueueOutcome::Held { reason, .. }, QueueOutcome::Retry { .. }]
                if reason == "invalid_parent"
        ));
        assert_eq!(remote.publishes.load(Ordering::SeqCst), 1);
        assert_eq!(again, Some(QUEUE_AFTER_HELD), "it may be free to go now");
        // An answer that is wrong in itself leaves the queue, and the next goes on.
        let remote = ScriptedRemote {
            fetch: Some(lookup_missing),
            session: scripted_session(),
            publish: Some(|_| {
                let mut answer = refused_response(400, "invalid_parent");
                answer.body["reason"] = crate::threads::NOT_ANSWERABLE.into();
                Ok(answer)
            }),
            ..ScriptedRemote::default()
        };
        let (outcomes, _status, again) = queue_pass(
            &mut cache,
            &mut sessions,
            &identity(),
            &store,
            &remote,
            &entries,
            Duration::from_secs(3600),
        );
        let failed = |outcome: &QueueOutcome| matches!(outcome, QueueOutcome::Failed { code, .. } if code == "invalid_parent");
        assert!(outcomes.iter().all(failed), "{outcomes:?}");
        assert_eq!(remote.publishes.load(Ordering::SeqCst), 2);
        assert_eq!(again, None);
    }

    /// It has the message, so the answer itself is wrong. Without that word the
    /// text of the answer is kept.
    #[test]
    fn an_answer_that_is_refused_for_its_kind_is_not_set_aside() {
        let mut answer = refused_response(400, "invalid_parent");
        assert!(held_reason(&remote_failure(&answer)).is_some());
        answer.body["reason"] = "another".into();
        assert!(held_reason(&remote_failure(&answer)).is_some());
        answer.body["reason"] = crate::threads::NOT_ANSWERABLE.into();
        assert!(held_reason(&remote_failure(&answer)).is_none());
    }

    /// One person may have two agents in a channel.
    #[test]
    fn a_refused_agent_does_not_bar_another_one() {
        let mut blocked = Blocked::default();
        let mut refuse = |agent: &str, code: &str| {
            let failure = WorkerFailure::Remote(code.into());
            blocked.refuse("operation".into(), "channel".into(), agent, &failure);
            ["one", "two"].map(|agent| blocked.reason("channel", agent))
        };
        assert_eq!(refuse("one", "thread_retired"), [None, None]);
        assert_eq!(refuse("one", "invalid_parent"), [None, None]);
        let gone = Some(("membership_revoked", false));
        assert_eq!(refuse("one", "not_found"), [gone, None]);
        let archived = Some(("stale_generation", true));
        assert_eq!(refuse("two", "channel_not_open"), [gone, archived]);
        assert_eq!(blocked.reason("other", "one"), None);
    }

    #[test]
    fn a_channel_not_open_refusal_holds_the_channel_queue_as_stale_generation() {
        // An offline device reconnects after the channel was archived. The
        // receipt lookup finds nothing and the server refuses the session and
        // the publish with `channel_not_open`. Both rows must end held, never
        // failed, and the second row must be held locally without another
        // request once the channel is known archived (F-040).
        assert_eq!(
            held_reason(&WorkerFailure::Remote("channel_not_open".into())),
            Some(("stale_generation", false))
        );
        assert!(archived_refusal(&WorkerFailure::Remote(
            "channel_not_open".into()
        )));
        assert!(!archived_refusal(&WorkerFailure::Remote(
            "stale_generation".into()
        )));

        let channel = publish_request().channel_id;
        let remote = ScriptedRemote {
            fetch: Some(lookup_missing),
            session: scripted_session(),
            publish: Some(|_| Ok(refused_response(409, "channel_not_open"))),
            ..ScriptedRemote::default()
        };
        let (mut cache, mut sessions) = cached_state();
        let store = crate::client::credential::MemoryStore::new();
        store
            .store("postquay/profile", "pqr_SYNTHETIC")
            .expect("store synthetic secret");
        let first = "00000000-0000-4000-8000-0000000000f1";
        let second = "00000000-0000-4000-8000-0000000000f2";
        let entries = vec![
            QueueReconcileEntry {
                channel_id: channel.clone(),
                agent_id: publish_request().agent_id,
                message_id: publish_request().message_id,
                thread_id: first.to_owned(),
                operation_id: first.to_owned(),
                allow_queue: true,
                replay: Some(replay_request(first)),
            },
            QueueReconcileEntry {
                channel_id: channel.clone(),
                agent_id: publish_request().agent_id,
                message_id: publish_request().message_id,
                thread_id: second.to_owned(),
                operation_id: second.to_owned(),
                allow_queue: true,
                replay: Some(replay_request(second)),
            },
        ];
        let (outcomes, status) = queue_reconcile(
            &mut cache,
            &mut sessions,
            &identity(),
            &store,
            &remote,
            &entries,
        );
        assert_eq!(
            outcomes,
            vec![
                QueueOutcome::Held {
                    operation_id: first.to_owned(),
                    channel_id: channel.clone(),
                    reason: "stale_generation".to_owned(),
                    archived: true,
                },
                QueueOutcome::Held {
                    operation_id: second.to_owned(),
                    channel_id: channel.clone(),
                    reason: "stale_generation".to_owned(),
                    archived: true,
                },
            ]
        );
        assert_eq!(
            remote.publishes.load(Ordering::SeqCst),
            1,
            "the refused row is never retried"
        );
        assert_eq!(
            remote.fetches.load(Ordering::SeqCst),
            1,
            "the second row is held by the channel block without another lookup"
        );
        assert_eq!(status, WorkerStatus::Connected);
    }

    #[test]
    fn a_receipt_only_row_never_publishes_default_content() {
        let remote = ScriptedRemote {
            fetch: Some(lookup_missing),
            ..ScriptedRemote::default()
        };
        let (mut cache, mut sessions) = cached_state();
        let store = crate::client::credential::MemoryStore::new();
        let entries = vec![
            queue_entry("operation-payload-missing", true, None),
            queue_entry("operation-without-consent", false, None),
        ];
        let (outcomes, status) = queue_reconcile(
            &mut cache,
            &mut sessions,
            &identity(),
            &store,
            &remote,
            &entries,
        );
        assert_eq!(
            outcomes,
            vec![
                QueueOutcome::Failed {
                    operation_id: "operation-payload-missing".to_owned(),
                    code: "payload_unavailable".to_owned(),
                },
                QueueOutcome::NotCommitted {
                    operation_id: "operation-without-consent".to_owned(),
                },
            ]
        );
        assert_eq!(
            remote.publishes.load(Ordering::SeqCst),
            0,
            "a row without a complete payload must never be published"
        );
        assert_eq!(remote.sessions.load(Ordering::SeqCst), 0);
        assert_eq!(
            remote.fetches.load(Ordering::SeqCst),
            2,
            "both rows are reconciled by receipt"
        );
        assert_eq!(status, WorkerStatus::Connected);
    }

    #[test]
    fn a_receipt_only_row_still_settles_from_a_found_receipt() {
        let remote = ScriptedRemote {
            fetch: Some(|| Ok(receipt_response())),
            ..ScriptedRemote::default()
        };
        let (mut cache, mut sessions) = cached_state();
        let store = crate::client::credential::MemoryStore::new();
        let entries = vec![queue_entry("operation-receipt-only", true, None)];
        let (outcomes, status) = queue_reconcile(
            &mut cache,
            &mut sessions,
            &identity(),
            &store,
            &remote,
            &entries,
        );
        assert_eq!(
            outcomes,
            vec![QueueOutcome::Accepted {
                operation_id: "operation-receipt-only".to_owned(),
                message_id: "00000000-0000-4000-8000-0000000000e1".to_owned(),
                seq: 7,
                replayed: true,
            }]
        );
        assert_eq!(remote.publishes.load(Ordering::SeqCst), 0);
        assert_eq!(status, WorkerStatus::Connected);
    }

    #[test]
    fn a_consented_complete_row_replays_the_same_ids_once() {
        let remote = ScriptedRemote {
            fetch: Some(lookup_missing),
            session: scripted_session(),
            publish: Some(|_| Ok(published_response())),
            ..ScriptedRemote::default()
        };
        let (mut cache, mut sessions) = cached_state();
        let store = crate::client::credential::MemoryStore::new();
        let entries = vec![queue_entry(
            "00000000-0000-4000-8000-0000000000f1",
            true,
            Some(replay_request("00000000-0000-4000-8000-0000000000f1")),
        )];
        let (outcomes, status) = queue_reconcile(
            &mut cache,
            &mut sessions,
            &identity(),
            &store,
            &remote,
            &entries,
        );
        assert_eq!(
            outcomes,
            vec![QueueOutcome::Accepted {
                operation_id: "00000000-0000-4000-8000-0000000000f1".to_owned(),
                message_id: "00000000-0000-4000-8000-0000000000e1".to_owned(),
                seq: 7,
                replayed: false,
            }]
        );
        assert_eq!(remote.publishes.load(Ordering::SeqCst), 1);
        assert_eq!(remote.fetches.load(Ordering::SeqCst), 1);
        assert_eq!(status, WorkerStatus::Connected);
    }

    use crate::client::http::DownloadMeta;
    use crate::file_io::CACHE_CHUNK_BYTES;
    use sha2::{Digest, Sha256};
    use std::path::PathBuf;

    struct DownloadRemote {
        calls: AtomicUsize,
        payload: Vec<u8>,
        partial_first: Option<usize>,
        fail_all: bool,
        ignore_range: bool,
        /// The access token ran out: the first request is refused.
        expired: bool,
        /// Each token is good for one byte, and then the link breaks.
        trickle: bool,
        /// The answer to the first request, instead of the file.
        refusal: Option<(u16, &'static str)>,
    }

    impl DownloadRemote {
        fn new(payload: Vec<u8>) -> Self {
            Self {
                calls: AtomicUsize::new(0),
                payload,
                partial_first: None,
                fail_all: false,
                ignore_range: false,
                expired: false,
                trickle: false,
                refusal: None,
            }
        }
    }

    impl RemoteApi for DownloadRemote {
        fn refresh(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            assert!(
                self.expired || self.trickle,
                "a cached token needs no refresh"
            );
            refresh_ok()
        }
        fn create_channel(&self, _: &str, _: &str, _: &Value) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
        fn list_channels(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
        fn channel_roster(&self, _: &str, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
        fn join_preview(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
        fn redeem(&self, _: &str, _: &str, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            panic!("unused")
        }
        fn download_attachment(
            &self,
            _origin: &str,
            _access_token: &str,
            _channel_id: &str,
            _message_id: &str,
            _attachment_index: i64,
            range: Option<&str>,
            sink: crate::client::http::DownloadSink<'_>,
        ) -> Result<DownloadMeta, ClientError> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            if self.fail_all {
                return Err(ClientError::ServiceUnavailable);
            }
            if (self.expired && call == 0) || (self.trickle && call.is_multiple_of(2)) {
                return Ok(DownloadMeta {
                    status: 401,
                    content_range: None,
                    bytes: 0,
                    error: Value::Null,
                });
            }
            if let Some((status, code)) = self.refusal
                && (call == 0 || status == 401)
            {
                return Ok(DownloadMeta {
                    status,
                    content_range: None,
                    bytes: 0,
                    error: serde_json::json!({"error": {"code": code}}),
                });
            }
            let mut start = 0usize;
            if let Some(range) = range
                && let Some(rest) = range.strip_prefix("bytes=")
            {
                start = rest.trim_end_matches('-').parse().unwrap_or(0);
            }
            if self.ignore_range {
                start = 0;
            }
            let status = if start > 0 { 206 } else { 200 };
            let end = if call == 0 {
                self.partial_first
                    .map(|partial| partial.min(self.payload.len()))
                    .unwrap_or(self.payload.len())
            } else {
                self.payload.len()
            };
            if self.trickle && start + 1 < end {
                sink(status, &self.payload[start..=start])?;
                return Err(ClientError::ServiceUnavailable);
            }
            for chunk in self.payload[start..end].chunks(crate::client::http::DOWNLOAD_CHUNK_BYTES)
            {
                sink(status, chunk)?;
            }
            if call == 0 && self.partial_first.is_some() {
                return Err(ClientError::ServiceUnavailable);
            }
            Ok(DownloadMeta {
                status,
                content_range: None,
                bytes: (end.saturating_sub(start)) as u64,
                error: Value::Null,
            })
        }
    }

    fn digest(bytes: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        format!("{:x}", hasher.finalize())
    }

    fn download_paths() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
        let directory = tempfile::tempdir().expect("cache");
        let temp = directory.path().join("tmp");
        let final_path = directory.path().join("final");
        let quarantine = directory.path().join("quarantine");
        (directory, temp, final_path, quarantine)
    }

    fn run_download_in(
        files: &crate::file_io::FilePool,
        remote: &DownloadRemote,
        temp: &std::path::Path,
        final_path: &std::path::Path,
        quarantine: &std::path::Path,
        expected_size: u64,
        expected_sha256: &str,
    ) -> DownloadOutcome {
        try_download_in(
            files,
            remote,
            temp,
            final_path,
            quarantine,
            expected_size,
            expected_sha256,
        )
        .expect("download")
    }

    fn try_download_in(
        files: &crate::file_io::FilePool,
        remote: &DownloadRemote,
        temp: &std::path::Path,
        final_path: &std::path::Path,
        quarantine: &std::path::Path,
        expected_size: u64,
        expected_sha256: &str,
    ) -> Result<DownloadOutcome, WorkerFailure> {
        let (events, receiver) = mpsc::channel();
        let identity = WorkerIdentity {
            profile_id: "profile".to_owned(),
            name: "synthetic".to_owned(),
            origin: "https://example.test".to_owned(),
            organisation_id: None,
            account_id: None,
            credential_ref: Some("postquay/profile".to_owned()),
        };
        let mut cache = TokenCache::new(
            Some(Zeroizing::new("synthetic-token".to_owned())),
            SignIn::new(None),
        );
        let store = crate::client::credential::MemoryStore::new();
        store
            .store("postquay/profile", "pqr_SYNTHETIC")
            .expect("store");
        let outcome = download_attachment(
            &mut cache,
            &identity,
            &store,
            remote,
            files,
            &events,
            "channel",
            "remote-channel",
            "message",
            1,
            temp,
            final_path,
            quarantine,
            expected_size,
            expected_sha256,
            0,
        );
        drop(receiver);
        outcome
    }

    fn run_download(
        remote: &DownloadRemote,
        temp: &std::path::Path,
        final_path: &std::path::Path,
        quarantine: &std::path::Path,
        expected_size: u64,
        expected_sha256: &str,
    ) -> DownloadOutcome {
        let files = crate::file_io::FilePool::start(
            crate::file_io::FILE_THREADS,
            crate::file_io::FILE_QUEUE,
            Arc::new(crate::file_io::RealFs),
        )
        .expect("file pool");
        run_download_in(
            &files,
            remote,
            temp,
            final_path,
            quarantine,
            expected_size,
            expected_sha256,
        )
    }

    #[test]
    fn an_empty_file_arrives_and_a_missing_one_does_not_pass_for_it() {
        for (size, arrives) in [(0, true), (9, false)] {
            let (_directory, temp, final_path, quarantine) = download_paths();
            let outcome = run_download(
                &DownloadRemote::new(Vec::new()),
                &temp,
                &final_path,
                &quarantine,
                size,
                &digest(b""),
            );
            match outcome {
                DownloadOutcome::Verified { size_bytes, .. } => assert_eq!(size_bytes, 0),
                DownloadOutcome::Corrupt { error, .. } => {
                    assert!(!arrives);
                    assert_eq!(error, crate::attachments::SIZE_MISMATCH);
                }
                DownloadOutcome::Failed => panic!("it ended"),
            }
            assert_eq!(final_path.exists(), arrives);
        }
    }

    #[test]
    fn a_download_streams_bounded_chunks_and_verifies_the_cache() {
        // 3 chunks plus a remainder exercises the streaming path without
        // buffering the whole attachment.
        let size = (crate::client::http::DOWNLOAD_CHUNK_BYTES * 3) + 17;
        let payload: Vec<u8> = (0..size).map(|index| (index % 251) as u8).collect();
        let expected = digest(&payload);
        let remote = DownloadRemote::new(payload.clone());
        let (_directory, temp, final_path, quarantine) = download_paths();
        let outcome = run_download(
            &remote,
            &temp,
            &final_path,
            &quarantine,
            size as u64,
            &expected,
        );
        assert_eq!(
            outcome,
            DownloadOutcome::Verified {
                size_bytes: size as u64,
                sha256: expected.clone(),
                path: final_path.clone(),
            }
        );
        assert_eq!(std::fs::read(&final_path).unwrap(), payload);
        assert!(!temp.exists());
        assert!(!quarantine.exists());
        const {
            assert!(crate::client::http::DOWNLOAD_CHUNK_BYTES <= CACHE_CHUNK_BYTES);
        }
        assert_eq!(remote.calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_download_renews_a_token_that_ran_out() {
        let payload = b"evidence".to_vec();
        let expected = digest(&payload);
        let remote = DownloadRemote {
            expired: true,
            ..DownloadRemote::new(payload.clone())
        };
        let (_directory, temp, final_path, quarantine) = download_paths();
        let outcome = run_download(&remote, &temp, &final_path, &quarantine, 8, &expected);
        assert!(matches!(outcome, DownloadOutcome::Verified { .. }));
        assert_eq!(std::fs::read(&final_path).unwrap(), payload);
    }

    /// A large file outlives several tokens and several breaks of a slow link.
    /// Each one is a write on the thread that answers every local command.
    #[test]
    fn progress_is_told_at_most_once_a_second() {
        let start = Instant::now();
        let mut progress = OncePerSecond::default();
        let told = (0..=2500)
            .filter(|step| progress.is_due(start + Duration::from_millis(*step)))
            .collect::<Vec<_>>();
        assert_eq!(told, [0, 1000, 2000]);
    }

    #[test]
    fn a_download_that_gets_further_goes_on() {
        let payload: Vec<u8> = (0..12u8).collect();
        let expected = digest(&payload);
        let remote = DownloadRemote {
            trickle: true,
            ..DownloadRemote::new(payload.clone())
        };
        let (_directory, temp, final_path, quarantine) = download_paths();
        let outcome = run_download(&remote, &temp, &final_path, &quarantine, 12, &expected);
        assert!(
            matches!(outcome, DownloadOutcome::Verified { .. }),
            "{outcome:?}"
        );
        assert_eq!(std::fs::read(&final_path).unwrap(), payload);
    }

    #[test]
    fn a_download_understands_why_it_was_refused() {
        let payload = vec![7u8; 100];
        for (status, code, expected) in [
            (403, "account_disabled", Some(WorkerFailure::GrantRevoked)),
            // Refused again with a new token.
            (401, "grant_revoked", Some(WorkerFailure::GrantRevoked)),
            (401, "invalid_token", Some(WorkerFailure::ReauthRequired)),
            (
                410,
                "content_unavailable",
                Some(WorkerFailure::Remote("content_unavailable".into())),
            ),
            // The server is only busy: the second request gets the file.
            (503, "", None),
            (429, "rate_limited", None),
        ] {
            let (_directory, temp, final_path, quarantine) = download_paths();
            let files = crate::file_io::FilePool::start(
                crate::file_io::FILE_THREADS,
                crate::file_io::FILE_QUEUE,
                Arc::new(crate::file_io::RealFs),
            )
            .expect("file pool");
            let mut remote = DownloadRemote::new(payload.clone());
            remote.refusal = Some((status, code));
            remote.expired = status == 401;
            let result = try_download_in(
                &files,
                &remote,
                &temp,
                &final_path,
                &quarantine,
                payload.len() as u64,
                &digest(&payload),
            );
            match expected {
                Some(failure) => assert_eq!(result.unwrap_err(), failure, "{status}"),
                None => assert!(
                    matches!(result, Ok(DownloadOutcome::Verified { .. })),
                    "{status}: {result:?}"
                ),
            }
        }
    }

    #[test]
    fn a_download_resumes_from_the_durable_offset_after_a_broken_link() {
        let size = (crate::client::http::DOWNLOAD_CHUNK_BYTES * 2) + 5;
        let payload: Vec<u8> = (0..size).map(|index| (index % 239) as u8).collect();
        let expected = digest(&payload);
        let mut remote = DownloadRemote::new(payload.clone());
        remote.partial_first = Some(crate::client::http::DOWNLOAD_CHUNK_BYTES);
        let (_directory, temp, final_path, quarantine) = download_paths();
        let outcome = run_download(
            &remote,
            &temp,
            &final_path,
            &quarantine,
            size as u64,
            &expected,
        );
        assert_eq!(
            outcome,
            DownloadOutcome::Verified {
                size_bytes: size as u64,
                sha256: expected,
                path: final_path.clone(),
            }
        );
        assert_eq!(std::fs::read(&final_path).unwrap(), payload);
        assert_eq!(remote.calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_server_that_ignores_a_range_restarts_from_zero() {
        let size = crate::client::http::DOWNLOAD_CHUNK_BYTES + 3;
        let payload: Vec<u8> = (0..size).map(|index| (index % 241) as u8).collect();
        let expected = digest(&payload);
        let mut remote = DownloadRemote::new(payload.clone());
        remote.partial_first = Some(crate::client::http::DOWNLOAD_CHUNK_BYTES);
        remote.ignore_range = true;
        let (_directory, temp, final_path, quarantine) = download_paths();
        let outcome = run_download(
            &remote,
            &temp,
            &final_path,
            &quarantine,
            size as u64,
            &expected,
        );
        assert_eq!(
            outcome,
            DownloadOutcome::Verified {
                size_bytes: size as u64,
                sha256: expected,
                path: final_path.clone(),
            }
        );
        assert_eq!(std::fs::read(&final_path).unwrap(), payload);
    }

    #[test]
    fn a_mismatched_download_is_quarantined_and_never_verified() {
        let payload = b"corrupt bytes".to_vec();
        let remote = DownloadRemote::new(payload.clone());
        let (_directory, temp, final_path, quarantine) = download_paths();
        let outcome = run_download(
            &remote,
            &temp,
            &final_path,
            &quarantine,
            payload.len() as u64,
            &"a".repeat(64),
        );
        assert_eq!(
            outcome,
            DownloadOutcome::Corrupt {
                error: crate::attachments::DIGEST_MISMATCH.to_owned(),
                path: Some(quarantine.clone()),
            }
        );
        assert!(!final_path.exists(), "a corrupt file is never exposed");
        assert!(quarantine.exists(), "the corrupt file is isolated");
        assert!(!temp.exists());
    }

    #[test]
    fn a_transport_failure_after_retries_is_failed_not_verified() {
        let mut remote = DownloadRemote::new(Vec::new());
        remote.fail_all = true;
        let (_directory, temp, final_path, quarantine) = download_paths();
        let outcome = run_download(&remote, &temp, &final_path, &quarantine, 1, &"a".repeat(64));
        assert_eq!(outcome, DownloadOutcome::Failed);
        assert!(!final_path.exists());
        assert!(!quarantine.exists());
        assert_eq!(
            remote.calls.load(Ordering::SeqCst),
            MAX_DOWNLOAD_ATTEMPTS as usize
        );
    }

    #[test]
    fn a_download_succeeds_while_the_file_queue_is_saturated() {
        struct GatedFs {
            started: Arc<std::sync::atomic::AtomicBool>,
            release: Arc<(Mutex<bool>, std::sync::Condvar)>,
        }
        impl crate::file_io::FileOps for GatedFs {
            fn inspect(
                &self,
                _root: &std::path::Path,
                _relative: &str,
            ) -> Result<crate::file_io::SourceInfo, crate::file_io::FileFailure> {
                self.started.store(true, Ordering::SeqCst);
                let (lock, condvar) = &*self.release;
                let mut released = lock.lock().unwrap();
                while !*released {
                    released = condvar.wait(released).unwrap();
                }
                Err(crate::file_io::FileFailure::Io)
            }
            fn copy(
                &self,
                _source: &std::path::Path,
                _temp: &std::path::Path,
                _final_path: &std::path::Path,
                _expected: &crate::file_io::SourceInfo,
            ) -> Result<crate::file_io::CopyResult, crate::file_io::FileFailure> {
                Err(crate::file_io::FileFailure::Io)
            }
            fn remove(&self, path: &std::path::Path) {
                crate::file_io::RealFs.remove(path)
            }
            fn list(
                &self,
                dir: &std::path::Path,
            ) -> Result<Vec<PathBuf>, crate::file_io::FileFailure> {
                crate::file_io::RealFs.list(dir)
            }
            fn append_cache(
                &self,
                path: &std::path::Path,
                offset: u64,
                bytes: &[u8],
            ) -> Result<(), crate::file_io::FileFailure> {
                crate::file_io::RealFs.append_cache(path, offset, bytes)
            }
            fn finalize_cache(
                &self,
                temp: &std::path::Path,
                final_path: &std::path::Path,
                quarantine_path: &std::path::Path,
                expected_size: u64,
                expected_sha256: &str,
            ) -> Result<crate::file_io::CacheOutcome, crate::file_io::FileFailure> {
                crate::file_io::RealFs.finalize_cache(
                    temp,
                    final_path,
                    quarantine_path,
                    expected_size,
                    expected_sha256,
                )
            }
            fn hash_file(
                &self,
                path: &std::path::Path,
            ) -> Result<(u64, String), crate::file_io::FileFailure> {
                crate::file_io::RealFs.hash_file(path)
            }
            fn quarantine(
                &self,
                path: &std::path::Path,
                destination: &std::path::Path,
            ) -> Result<(), crate::file_io::FileFailure> {
                crate::file_io::RealFs.quarantine(path, destination)
            }
        }

        let size = (crate::client::http::DOWNLOAD_CHUNK_BYTES * 2) + 9;
        let payload: Vec<u8> = (0..size).map(|index| (index % 233) as u8).collect();
        let expected = digest(&payload);
        let (_directory, temp, final_path, quarantine) = download_paths();
        let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let release = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let pool = crate::file_io::FilePool::start(
            1,
            1,
            Arc::new(GatedFs {
                started: started.clone(),
                release: release.clone(),
            }),
        )
        .expect("file pool");
        let running = pool
            .inspect(std::path::Path::new("/synthetic"), "a")
            .expect("running");
        let deadline = Instant::now() + Duration::from_secs(2);
        while !started.load(Ordering::SeqCst) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        assert!(
            started.load(Ordering::SeqCst),
            "the worker never started the blocking job"
        );
        let queued = pool
            .inspect(std::path::Path::new("/synthetic"), "b")
            .expect("queued");
        drop(running);
        drop(queued);

        // The one worker is busy and the one-slot queue is full, so the
        // hydration's cache append must wait for a slot instead of failing.
        let remote = DownloadRemote::new(payload.clone());
        let thread_temp = temp.clone();
        let thread_final = final_path.clone();
        let thread_quarantine = quarantine.clone();
        let thread_expected = expected.clone();
        let handle = thread::spawn(move || {
            run_download_in(
                &pool,
                &remote,
                &thread_temp,
                &thread_final,
                &thread_quarantine,
                size as u64,
                &thread_expected,
            )
        });
        thread::sleep(Duration::from_millis(100));
        assert!(
            !handle.is_finished(),
            "hydration must wait for the saturated queue, not abort"
        );
        let (lock, condvar) = &*release;
        *lock.lock().unwrap() = true;
        condvar.notify_all();
        let outcome = handle.join().expect("download thread");
        assert_eq!(
            outcome,
            DownloadOutcome::Verified {
                size_bytes: size as u64,
                sha256: expected,
                path: final_path.clone(),
            }
        );
        assert_eq!(std::fs::read(&final_path).unwrap(), payload);
        assert!(!temp.exists());
        assert!(!quarantine.exists());
    }

    #[test]
    fn empty_incremental_reconcile_leaves_status_unchanged_and_replay_failure_propagates() {
        struct FailingCreate;
        impl RemoteApi for FailingCreate {
            fn refresh(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
                Err(ClientError::ServiceUnavailable)
            }
            fn create_channel(
                &self,
                _origin: &str,
                _access_token: &str,
                _body: &Value,
            ) -> Result<HttpResponse, ClientError> {
                Err(ClientError::ServiceUnavailable)
            }
            fn list_channels(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
                Err(ClientError::ServiceUnavailable)
            }
            fn channel_roster(
                &self,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                Err(ClientError::ServiceUnavailable)
            }
            fn join_preview(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                Err(ClientError::ServiceUnavailable)
            }
            fn redeem(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                Err(ClientError::ServiceUnavailable)
            }
        }
        let identity = identity();
        let (mut cache, _) = cached_state();
        let store = crate::client::credential::MemoryStore::new();
        // Empty incremental reconcile makes no remote call and must not mark Connected.
        let (outcome, status) = reconcile(
            &mut cache,
            &identity,
            &store,
            &FailingCreate,
            false,
            &[],
            &[],
        )
        .unwrap();
        assert!(outcome.replay.is_empty());
        assert_eq!(status, WorkerStatus::Unchanged);
        // Failed replay must propagate Offline instead of falsely reporting Connected.
        let replay = vec![ReplayRequest {
            channel_id: "c1".into(),
            body: serde_json::json!({"name": "pilot"}),
        }];
        let (_, status) = reconcile(
            &mut cache,
            &identity,
            &store,
            &FailingCreate,
            false,
            &replay,
            &[],
        )
        .unwrap();
        assert!(matches!(status, WorkerStatus::Offline { .. }), "{status:?}");
    }

    #[test]
    fn claim_lease_renews_cached_session_on_session_closed() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct ClosedOnce {
            sessions: AtomicUsize,
            claims: AtomicUsize,
        }
        impl RemoteApi for ClosedOnce {
            fn refresh(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
                Err(ClientError::ServiceUnavailable)
            }
            fn create_channel(
                &self,
                _: &str,
                _: &str,
                _: &Value,
            ) -> Result<HttpResponse, ClientError> {
                Err(ClientError::ServiceUnavailable)
            }
            fn list_channels(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
                Err(ClientError::ServiceUnavailable)
            }
            fn channel_roster(
                &self,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                Err(ClientError::ServiceUnavailable)
            }
            fn join_preview(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                Err(ClientError::ServiceUnavailable)
            }
            fn redeem(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                Err(ClientError::ServiceUnavailable)
            }
            fn create_session(
                &self,
                _origin: &str,
                _access_token: &str,
                _body: &Value,
            ) -> Result<HttpResponse, ClientError> {
                let n = self.sessions.fetch_add(1, Ordering::SeqCst) + 1;
                Ok(HttpResponse {
                    status: 201,
                    body: serde_json::json!({"session_id": format!("sess-{n}")}),
                    retry_after: None,
                })
            }
            fn claim_message(
                &self,
                _origin: &str,
                _access_token: &str,
                _channel_id: &str,
                _message_id: &str,
                body: &Value,
            ) -> Result<HttpResponse, ClientError> {
                let n = self.claims.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    assert_eq!(body["session_id"], "sess-1");
                    Ok(HttpResponse {
                        status: 409,
                        body: serde_json::json!({"error": {"code": "session_closed"}}),
                        retry_after: None,
                    })
                } else {
                    assert_eq!(body["session_id"], "sess-2");
                    Ok(HttpResponse {
                        status: 200,
                        body: serde_json::json!({
                            "lease_id": "l1",
                            "fencing": 1,
                            "expires_at": "2099-01-01T00:00:00Z",
                            "replayed": false,
                            "existing": false,
                        }),
                        retry_after: None,
                    })
                }
            }
        }
        let identity = identity();
        let (mut cache, mut sessions) = cached_state();
        let store = crate::client::credential::MemoryStore::new();
        let remote = ClosedOnce {
            sessions: AtomicUsize::new(0),
            claims: AtomicUsize::new(0),
        };
        let lease = claim_lease(
            &mut cache,
            &mut sessions,
            &identity,
            &store,
            &remote,
            "ch-1",
            "ag-1",
            "msg-1",
            "op-1",
            1,
        )
        .expect("renewed session must allow claim_lease to succeed");
        assert_eq!(lease.session_id, "sess-2");
        assert_eq!(remote.sessions.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn queue_pass_checks_receipt_for_uncertain_row_after_stale_generation_block() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct StaleThenReceipt {
            fetches: AtomicUsize,
        }
        impl RemoteApi for StaleThenReceipt {
            fn refresh(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
                Err(ClientError::ServiceUnavailable)
            }
            fn create_channel(
                &self,
                _: &str,
                _: &str,
                _: &Value,
            ) -> Result<HttpResponse, ClientError> {
                Err(ClientError::ServiceUnavailable)
            }
            fn list_channels(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
                Err(ClientError::ServiceUnavailable)
            }
            fn channel_roster(
                &self,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                Err(ClientError::ServiceUnavailable)
            }
            fn join_preview(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                Err(ClientError::ServiceUnavailable)
            }
            fn redeem(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                Err(ClientError::ServiceUnavailable)
            }
            fn create_session(
                &self,
                _origin: &str,
                _access_token: &str,
                _body: &Value,
            ) -> Result<HttpResponse, ClientError> {
                Ok(HttpResponse {
                    status: 201,
                    body: serde_json::json!({"session_id": "s1"}),
                    retry_after: None,
                })
            }
            fn fetch_operation(
                &self,
                _origin: &str,
                _access_token: &str,
                operation_id: &str,
            ) -> Result<HttpResponse, ClientError> {
                self.fetches.fetch_add(1, Ordering::SeqCst);
                if operation_id == "op-queued" {
                    Ok(HttpResponse {
                        status: 404,
                        body: serde_json::json!({"error": {"code": "not_found"}}),
                        retry_after: None,
                    })
                } else {
                    Ok(HttpResponse {
                        status: 200,
                        body: serde_json::json!({
                            "operation_id": operation_id,
                            "message_id": "m-uncertain",
                            "seq": 42,
                        }),
                        retry_after: None,
                    })
                }
            }
            fn publish_message(
                &self,
                _origin: &str,
                _access_token: &str,
                _channel_id: &str,
                _body: &Value,
            ) -> Result<HttpResponse, ClientError> {
                Ok(HttpResponse {
                    status: 409,
                    body: serde_json::json!({"error": {"code": "stale_generation"}}),
                    retry_after: None,
                })
            }
        }
        let identity = identity();
        let (mut cache, mut sessions) = cached_state();
        let store = crate::client::credential::MemoryStore::new();
        let remote = StaleThenReceipt {
            fetches: AtomicUsize::new(0),
        };
        let entries = vec![
            QueueReconcileEntry {
                channel_id: "ch-1".into(),
                agent_id: "ag-1".into(),
                operation_id: "op-queued".into(),
                message_id: "m-queued".into(),
                thread_id: "t-1".into(),
                allow_queue: true,
                replay: Some(PublishRequest {
                    channel_id: "ch-1".into(),
                    agent_id: "ag-1".into(),
                    operation_id: "op-queued".into(),
                    message_id: "m-queued".into(),
                    generation: 1,
                    kind: "status".into(),
                    recipient: None,
                    reply_to: None,
                    subject: "working".into(),
                    body: "synthetic".into(),
                    attachments: Vec::new(),
                    lease_id: None,
                    fencing: None,
                    evidence: Vec::new(),
                }),
            },
            QueueReconcileEntry {
                channel_id: "ch-1".into(),
                agent_id: "ag-1".into(),
                operation_id: "op-uncertain".into(),
                message_id: "m-uncertain".into(),
                thread_id: "t-2".into(),
                allow_queue: false,
                replay: None,
            },
        ];
        let (outcomes, _) = queue_reconcile(
            &mut cache,
            &mut sessions,
            &identity,
            &store,
            &remote,
            &entries,
        );
        assert!(
            matches!(outcomes[0], QueueOutcome::Held { .. }),
            "{outcomes:?}"
        );
        assert!(
            matches!(outcomes[1], QueueOutcome::Accepted { seq: 42, .. }),
            "non-consented uncertain row must still settle via receipt lookup: {outcomes:?}"
        );
        assert_eq!(remote.fetches.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn rename_and_assign_recover_committed_receipt_on_transport_drop() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct DroppedMutationRemote {
            receipt: Value,
            fetches: AtomicUsize,
        }

        impl RemoteApi for DroppedMutationRemote {
            fn refresh(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
                Err(ClientError::ServiceUnavailable)
            }
            fn create_channel(
                &self,
                _: &str,
                _: &str,
                _: &Value,
            ) -> Result<HttpResponse, ClientError> {
                Err(ClientError::ServiceUnavailable)
            }
            fn list_channels(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
                Err(ClientError::ServiceUnavailable)
            }
            fn channel_roster(
                &self,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                Err(ClientError::ServiceUnavailable)
            }
            fn join_preview(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                Err(ClientError::ServiceUnavailable)
            }
            fn redeem(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                Err(ClientError::ServiceUnavailable)
            }
            fn rename_agent(
                &self,
                _origin: &str,
                _token: &str,
                _channel_id: &str,
                _agent_id: &str,
                _body: &Value,
            ) -> Result<HttpResponse, ClientError> {
                Err(ClientError::ServiceUnavailable)
            }
            fn assign_agent(
                &self,
                _origin: &str,
                _token: &str,
                _channel_id: &str,
                _agent_id: &str,
                _body: &Value,
            ) -> Result<HttpResponse, ClientError> {
                Err(ClientError::ServiceUnavailable)
            }
            fn fetch_operation(
                &self,
                _origin: &str,
                _token: &str,
                _operation_id: &str,
            ) -> Result<HttpResponse, ClientError> {
                self.fetches.fetch_add(1, Ordering::SeqCst);
                Ok(HttpResponse {
                    status: 200,
                    body: self.receipt.clone(),
                    retry_after: None,
                })
            }
        }

        let store = crate::client::credential::MemoryStore::new();
        let identity = identity();
        let (mut cache, mut sessions) = cached_state();
        let files = crate::file_io::FilePool::start(1, 4, Arc::new(crate::file_io::RealFs))
            .expect("file pool");
        let (event_tx, _event_rx) = mpsc::channel();
        let remote = DroppedMutationRemote {
            receipt: serde_json::json!({
                "operation_id": "00000000-0000-4000-8000-000000000077",
                "result": {"agent_id": "ag-1", "display_name": "renamed"}
            }),
            fetches: AtomicUsize::new(0),
        };
        let ren = run_job(
            &mut cache,
            &mut sessions,
            &identity,
            &store,
            &NoAuth,
            &remote,
            &files,
            &event_tx,
            WorkerRequest::RenameAgent {
                channel_id: "ch-1".into(),
                agent_id: "ag-1".into(),
                body: serde_json::json!({
                    "operation_id": "00000000-0000-4000-8000-000000000077",
                    "display_name": "renamed"
                }),
            },
        );
        assert!(
            matches!(ren.outcome, WorkerOutcome::Renamed(ref v) if v["display_name"] == "renamed"),
            "{ren:?}"
        );
        let asn = run_job(
            &mut cache,
            &mut sessions,
            &identity,
            &store,
            &NoAuth,
            &remote,
            &files,
            &event_tx,
            WorkerRequest::AssignAgent {
                channel_id: "ch-1".into(),
                agent_id: "ag-1".into(),
                body: serde_json::json!({
                    "operation_id": "00000000-0000-4000-8000-000000000077",
                    "target_account_id": "acc-2"
                }),
            },
        );
        assert!(
            matches!(asn.outcome, WorkerOutcome::Assigned(ref v) if v["agent_id"] == "ag-1"),
            "{asn:?}"
        );
        assert_eq!(remote.fetches.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn cycle40_range_fallback_200_and_empty_truncation_io_error() {
        // SC40-004 part 1: resuming from offset > 0 when server ignores Range
        // and returns 200 OK resets offset to 0 on the first chunk so the full
        // 200 body succeeds in a single HTTP round trip without doubling temp size.
        let dir = tempfile::tempdir().expect("dir");
        let temp = dir.path().join("part");
        let final_path = dir.path().join("final");
        let quarantine = dir.path().join("quarantine");
        let payload = vec![0x5au8; 2 * crate::client::http::DOWNLOAD_CHUNK_BYTES + 17];
        std::fs::write(&temp, &payload[..100]).expect("partial temp");
        let expected_sha = {
            use sha2::Digest;
            format!("{:x}", sha2::Sha256::digest(&payload))
        };
        let remote = DownloadRemote {
            payload: payload.clone(),
            partial_first: None,
            expired: false,
            ignore_range: true,
            trickle: false,
            refusal: None,
            fail_all: false,
            calls: AtomicUsize::new(0),
        };
        let store = crate::client::credential::MemoryStore::new();
        let identity = identity();
        let (mut cache, _sessions) = cached_state();
        let files = crate::file_io::FilePool::start(1, 4, Arc::new(crate::file_io::RealFs))
            .expect("file pool");
        let (tx, _rx) = mpsc::channel();
        let outcome = download_attachment(
            &mut cache,
            &identity,
            &store,
            &remote,
            &files,
            &tx,
            "ch-1",
            "ch-1",
            "msg-1",
            1,
            &temp,
            &final_path,
            &quarantine,
            payload.len() as u64,
            &expected_sha,
            100,
        )
        .expect("download");
        assert_eq!(
            outcome,
            DownloadOutcome::Verified {
                size_bytes: payload.len() as u64,
                sha256: expected_sha,
                path: final_path,
            }
        );
        assert_eq!(
            remote.calls.load(Ordering::SeqCst),
            1,
            "200 OK Range fallback must consume body directly in 1 round trip"
        );

        // SC40-004 part 2: empty 200 OK fallback that hits FileFailure::Io on
        // truncation must return Err(WorkerFailure::Unavailable) rather than
        // continuing into verify_cache with stale partial bytes.
        let empty_temp = dir.path().join("no-such-parent").join("missing-part");
        let empty_final = dir.path().join("empty-final");
        let empty_remote = DownloadRemote {
            payload: Vec::new(),
            partial_first: None,
            expired: false,
            ignore_range: true,
            trickle: false,
            refusal: None,
            fail_all: false,
            calls: AtomicUsize::new(0),
        };
        let err = download_attachment(
            &mut cache,
            &identity,
            &store,
            &empty_remote,
            &files,
            &tx,
            "ch-1",
            "ch-1",
            "msg-2",
            1,
            &empty_temp,
            &empty_final,
            &quarantine,
            0,
            &{
                use sha2::Digest;
                format!("{:x}", sha2::Sha256::digest([]))
            },
            10,
        )
        .expect_err("truncation IO error must fail as Unavailable");
        assert!(matches!(err, WorkerFailure::Unavailable), "{err:?}");
    }

    #[test]
    fn cycle41_download_range_ignoring_200_mid_body_drop_is_bounded() {
        // SC41-001: a server/proxy that ignores Range, returns 200 OK, streams
        // partial bytes, and drops mid-body must hit MAX_DOWNLOAD_ATTEMPTS and
        // fail cleanly rather than looping forever (including oscillating drop sizes).
        struct Dropping200Remote {
            sizes: Vec<usize>,
            calls: AtomicUsize,
        }
        impl RemoteApi for Dropping200Remote {
            fn refresh(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
                unimplemented!()
            }
            fn create_channel(
                &self,
                _: &str,
                _: &str,
                _: &Value,
            ) -> Result<HttpResponse, ClientError> {
                unimplemented!()
            }
            fn list_channels(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
                unimplemented!()
            }
            fn channel_roster(
                &self,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                unimplemented!()
            }
            fn join_preview(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                unimplemented!()
            }
            fn redeem(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                unimplemented!()
            }
            fn download_attachment(
                &self,
                _origin: &str,
                _token: &str,
                _channel_id: &str,
                _message_id: &str,
                _attachment_index: i64,
                _range: Option<&str>,
                on_chunk: crate::client::http::DownloadSink<'_>,
            ) -> Result<crate::client::http::DownloadMeta, ClientError> {
                let idx = self.calls.fetch_add(1, Ordering::SeqCst);
                assert!(idx < 10, "download_attachment looped past bounded attempts");
                let size = self.sizes[idx % self.sizes.len()];
                let chunk = vec![0x42u8; size];
                on_chunk(200, &chunk)?;
                Err(ClientError::ServiceUnavailable)
            }
        }

        let dir = tempfile::tempdir().expect("dir");
        let store = crate::client::credential::MemoryStore::new();
        let identity = identity();
        let (mut cache, _sessions) = cached_state();
        let files = crate::file_io::FilePool::start(1, 4, Arc::new(crate::file_io::RealFs))
            .expect("file pool");
        let (tx, _rx) = mpsc::channel();
        let sha = "0".repeat(64);

        for (label, sizes) in [
            ("constant_16k", vec![16 * 1024]),
            ("oscillating_16k_8k", vec![16 * 1024, 8 * 1024]),
        ] {
            let temp = dir.path().join(format!("part-{label}"));
            let final_path = dir.path().join(format!("final-{label}"));
            let quarantine = dir.path().join(format!("quarantine-{label}"));
            let remote = Dropping200Remote {
                sizes,
                calls: AtomicUsize::new(0),
            };
            let outcome = download_attachment(
                &mut cache,
                &identity,
                &store,
                &remote,
                &files,
                &tx,
                "ch-1",
                "ch-1",
                "msg-1",
                1,
                &temp,
                &final_path,
                &quarantine,
                128 * 1024,
                &sha,
                0,
            )
            .expect("bounded failure");
            assert_eq!(outcome, DownloadOutcome::Failed, "{label}");
            assert!(
                remote.calls.load(Ordering::SeqCst) <= (MAX_DOWNLOAD_ATTEMPTS as usize) + 1,
                "{label}: calls={}",
                remote.calls.load(Ordering::SeqCst)
            );
        }
    }

    #[test]
    fn cycle44_reconcile_status_priority_and_revocation_propagation() {
        // 1. SC44-004: merge_reconcile_status must strictly prioritize a
        //    revoked ReauthRequired over a non-revocation ReauthRequired in
        //    both merge orders.
        let expired = WorkerStatus::ReauthRequired {
            error: "invalid_token".to_owned(),
        };
        let revoked = WorkerStatus::ReauthRequired {
            error: "device_revoked".to_owned(),
        };
        assert_eq!(
            merge_reconcile_status(Some(expired.clone()), revoked.clone()),
            revoked
        );
        assert_eq!(
            merge_reconcile_status(Some(revoked.clone()), expired.clone()),
            revoked
        );

        // 2. SC44-004: reconcile(full = false) must propagate HTTP 403
        //    device_revoked from create_channel as ReauthRequired (not
        //    Connected) and stop iterating remaining replay items.
        struct RevokedCreateRemote {
            calls: AtomicUsize,
        }
        impl RemoteApi for RevokedCreateRemote {
            fn refresh(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
                unimplemented!()
            }
            fn create_channel(
                &self,
                _origin: &str,
                _token: &str,
                _body: &Value,
            ) -> Result<HttpResponse, ClientError> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(HttpResponse {
                    status: 403,
                    body: serde_json::json!({
                        "error": {
                            "code": "device_revoked",
                            "message": "revoked"
                        }
                    }),
                    retry_after: None,
                })
            }
            fn list_channels(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
                unimplemented!()
            }
            fn channel_roster(
                &self,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                unimplemented!()
            }
            fn join_preview(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                unimplemented!()
            }
            fn redeem(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                unimplemented!()
            }
        }

        let store = crate::client::credential::MemoryStore::new();
        let identity = identity();
        let (mut cache, _sessions) = cached_state();
        let remote = RevokedCreateRemote {
            calls: AtomicUsize::new(0),
        };
        let replay = vec![
            ReplayRequest {
                channel_id: "ch-1".to_owned(),
                body: serde_json::json!({"name": "one"}),
            },
            ReplayRequest {
                channel_id: "ch-2".to_owned(),
                body: serde_json::json!({"name": "two"}),
            },
        ];
        let (outcome, status) =
            reconcile(&mut cache, &identity, &store, &remote, false, &replay, &[])
                .expect("reconcile returns status instead of error");
        assert_eq!(
            status,
            WorkerStatus::ReauthRequired {
                error: "device_revoked".to_owned()
            }
        );
        assert_eq!(remote.calls.load(Ordering::SeqCst), 1);
        assert_eq!(outcome.replay.len(), 1);
    }

    #[test]
    fn cycle45_reconcile_full_and_remote_agents_preserve_revocation_and_replay() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        // 1. SC45-001a: reconcile(full=true) must return immediately after
        //    replay hits device_revoked without calling list_channels.
        struct RevokedReplayFullRemote {
            list_calls: AtomicUsize,
        }
        impl RemoteApi for RevokedReplayFullRemote {
            fn refresh(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
                unimplemented!()
            }
            fn create_channel(
                &self,
                _: &str,
                _: &str,
                _: &Value,
            ) -> Result<HttpResponse, ClientError> {
                Ok(HttpResponse {
                    status: 403,
                    body: serde_json::json!({
                        "error": { "code": "device_revoked", "message": "revoked" }
                    }),
                    retry_after: None,
                })
            }
            fn list_channels(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
                self.list_calls.fetch_add(1, Ordering::SeqCst);
                Err(ClientError::ServiceUnavailable)
            }
            fn channel_roster(
                &self,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                unimplemented!()
            }
            fn join_preview(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                unimplemented!()
            }
            fn redeem(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                unimplemented!()
            }
        }
        {
            let store = crate::client::credential::MemoryStore::new();
            let identity = identity();
            let (mut cache, _sessions) = cached_state();
            let remote = RevokedReplayFullRemote {
                list_calls: AtomicUsize::new(0),
            };
            let replay = vec![ReplayRequest {
                channel_id: "ch-1".to_owned(),
                body: serde_json::json!({"name": "one"}),
            }];
            let (outcome, status) =
                reconcile(&mut cache, &identity, &store, &remote, true, &replay, &[])
                    .expect("reconcile(full=true) must return revocation status, not Err");
            assert_eq!(
                status,
                WorkerStatus::ReauthRequired {
                    error: "device_revoked".to_owned()
                }
            );
            assert_eq!(
                remote.list_calls.load(Ordering::SeqCst),
                0,
                "list_channels must not run after replay hit device_revoked"
            );
            assert_eq!(outcome.replay.len(), 1);
        }

        // 2. SC45-001b: reconcile(full=true) preserves Created replay outcomes
        //    when list_channels subsequently fails with Unavailable.
        struct CreatedThenUnavailableRemote;
        impl RemoteApi for CreatedThenUnavailableRemote {
            fn refresh(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
                unimplemented!()
            }
            fn create_channel(
                &self,
                _: &str,
                _: &str,
                _: &Value,
            ) -> Result<HttpResponse, ClientError> {
                Ok(HttpResponse {
                    status: 201,
                    body: serde_json::json!({
                        "channel_id": "00000000-0000-4000-8000-0000000000a1",
                        "name": "one",
                        "generation": 1,
                        "visible_from_seq": 1,
                        "agent_id": "00000000-0000-4000-8000-0000000000b1",
                        "agent": "alice"
                    }),
                    retry_after: None,
                })
            }
            fn list_channels(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
                Err(ClientError::ServiceUnavailable)
            }
            fn channel_roster(
                &self,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                unimplemented!()
            }
            fn join_preview(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                unimplemented!()
            }
            fn redeem(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                unimplemented!()
            }
        }
        {
            let store = crate::client::credential::MemoryStore::new();
            let identity = identity();
            let (mut cache, _sessions) = cached_state();
            let replay = vec![ReplayRequest {
                channel_id: "ch-1".to_owned(),
                body: serde_json::json!({"name": "one"}),
            }];
            let (outcome, status) = reconcile(
                &mut cache,
                &identity,
                &store,
                &CreatedThenUnavailableRemote,
                true,
                &replay,
                &[],
            )
            .expect("reconcile(full=true) must preserve Created replay outcomes");
            assert_eq!(outcome.replay.len(), 1);
            assert!(matches!(outcome.replay[0], ReplayOutcome::Created { .. }));
            assert!(matches!(status, WorkerStatus::Offline { .. }));
        }

        // 3. SC45-001c: remote_agents must propagate HTTP 403 device_revoked
        //    instead of returning Ok(None) and reporting Connected.
        struct RevokedRosterRemote;
        impl RemoteApi for RevokedRosterRemote {
            fn refresh(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
                unimplemented!()
            }
            fn create_channel(
                &self,
                _: &str,
                _: &str,
                _: &Value,
            ) -> Result<HttpResponse, ClientError> {
                unimplemented!()
            }
            fn list_channels(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
                Ok(HttpResponse {
                    status: 200,
                    body: serde_json::json!({
                        "channels": [{
                            "channel_id": "00000000-0000-4000-8000-0000000000a2",
                            "name": "ops",
                            "generation": 1,
                            "visible_from_seq": 1
                        }]
                    }),
                    retry_after: None,
                })
            }
            fn channel_roster(
                &self,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                Ok(HttpResponse {
                    status: 403,
                    body: serde_json::json!({
                        "error": { "code": "device_revoked", "message": "revoked" }
                    }),
                    retry_after: None,
                })
            }
            fn join_preview(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                unimplemented!()
            }
            fn redeem(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                unimplemented!()
            }
        }
        {
            let store = crate::client::credential::MemoryStore::new();
            let mut identity = identity();
            identity.account_id = Some("00000000-0000-4000-8000-0000000000c1".to_owned());
            let (mut cache, _sessions) = cached_state();
            let err = reconcile(
                &mut cache,
                &identity,
                &store,
                &RevokedRosterRemote,
                true,
                &[],
                &[],
            )
            .expect_err("HTTP 403 device_revoked from channel_roster must propagate as Err");
            assert_eq!(err, WorkerFailure::GrantRevoked);
        }
    }

    #[test]
    fn cycle48_fetch_events_and_snapshot_report_offline_on_429_and_503() {
        struct StatusPageRemote {
            status: u16,
            body: serde_json::Value,
            retry_after: Option<u64>,
        }
        impl RemoteApi for StatusPageRemote {
            fn refresh(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
                unimplemented!()
            }
            fn create_channel(
                &self,
                _: &str,
                _: &str,
                _: &serde_json::Value,
            ) -> Result<HttpResponse, ClientError> {
                unimplemented!()
            }
            fn list_channels(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
                unimplemented!()
            }
            fn channel_roster(
                &self,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                unimplemented!()
            }
            fn join_preview(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                unimplemented!()
            }
            fn redeem(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                unimplemented!()
            }
            fn fetch_events(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: i64,
            ) -> Result<HttpResponse, ClientError> {
                Ok(HttpResponse {
                    status: self.status,
                    body: self.body.clone(),
                    retry_after: self.retry_after,
                })
            }
            fn fetch_snapshot(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: Option<i64>,
                _: i64,
                _: Option<i64>,
            ) -> Result<HttpResponse, ClientError> {
                Ok(HttpResponse {
                    status: self.status,
                    body: self.body.clone(),
                    retry_after: self.retry_after,
                })
            }
        }

        let store = crate::client::credential::MemoryStore::new();
        let identity = identity();
        let files = crate::file_io::FilePool::start(1, 4, Arc::new(crate::file_io::RealFs))
            .expect("file pool");
        let (event_tx, _event_rx) = mpsc::channel();

        for (status_code, body, retry_after) in [
            (
                429,
                serde_json::json!({"error": {"code": "rate_limited"}}),
                Some(12),
            ),
            (
                503,
                serde_json::json!({"error": {"code": "remote_unavailable"}}),
                Some(7),
            ),
            (503, serde_json::Value::Null, Some(5)),
        ] {
            let remote = StatusPageRemote {
                status: status_code,
                body,
                retry_after,
            };
            let (mut cache, mut sessions) = cached_state();
            let ev_report = run_job(
                &mut cache,
                &mut sessions,
                &identity,
                &store,
                &NoAuth,
                &remote,
                &files,
                &event_tx,
                WorkerRequest::FetchEvents {
                    channel_id: "ch-1".to_owned(),
                    after_seq: 0,
                },
            );
            assert_eq!(
                ev_report.status,
                WorkerStatus::Offline {
                    error: "remote_unavailable".to_owned(),
                },
                "FetchEvents HTTP {status_code} must report Offline"
            );
            assert_eq!(ev_report.last_sync, None);
            match ev_report.outcome {
                WorkerOutcome::EventsPage { page, .. } => {
                    assert_eq!(page.status, status_code);
                    assert_eq!(page.retry_after, retry_after);
                }
                other => panic!("expected EventsPage, got {other:?}"),
            }

            let snap_report = run_job(
                &mut cache,
                &mut sessions,
                &identity,
                &store,
                &NoAuth,
                &remote,
                &files,
                &event_tx,
                WorkerRequest::FetchSnapshot {
                    channel_id: "ch-1".to_owned(),
                    snapshot_head: None,
                    after_seq: 0,
                    generation: Some(1),
                },
            );
            assert_eq!(
                snap_report.status,
                WorkerStatus::Offline {
                    error: "remote_unavailable".to_owned(),
                },
                "FetchSnapshot HTTP {status_code} must report Offline"
            );
            assert_eq!(snap_report.last_sync, None);
            match snap_report.outcome {
                WorkerOutcome::SnapshotPage { page, .. } => {
                    assert_eq!(page.status, status_code);
                    assert_eq!(page.retry_after, retry_after);
                }
                other => panic!("expected SnapshotPage, got {other:?}"),
            }
        }
    }

    #[test]
    fn cycle49_mismatched_publish_message_id_is_uncertain() {
        struct WrongIdPublishRemote {
            returned_message_id: String,
        }

        impl RemoteApi for WrongIdPublishRemote {
            fn refresh(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
                unimplemented!()
            }
            fn create_channel(
                &self,
                _: &str,
                _: &str,
                _: &serde_json::Value,
            ) -> Result<HttpResponse, ClientError> {
                unimplemented!()
            }
            fn list_channels(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
                unimplemented!()
            }
            fn channel_roster(
                &self,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                unimplemented!()
            }
            fn join_preview(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                unimplemented!()
            }
            fn redeem(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                unimplemented!()
            }
            fn fetch_operation(
                &self,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                Ok(HttpResponse {
                    status: 404,
                    body: serde_json::json!({"error": {"code": "not_found"}}),
                    retry_after: None,
                })
            }
            fn create_session(
                &self,
                _: &str,
                _: &str,
                _: &serde_json::Value,
            ) -> Result<HttpResponse, ClientError> {
                Ok(HttpResponse {
                    status: 201,
                    body: serde_json::json!({ "session_id": "sess-1" }),
                    retry_after: None,
                })
            }
            fn publish_message(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &serde_json::Value,
            ) -> Result<HttpResponse, ClientError> {
                Ok(HttpResponse {
                    status: 201,
                    body: serde_json::json!({
                        "message_id": self.returned_message_id,
                        "seq": 99,
                        "replayed": false,
                    }),
                    retry_after: None,
                })
            }
        }

        let store = crate::client::credential::MemoryStore::new();
        let identity = identity();
        let remote = WrongIdPublishRemote {
            returned_message_id: "99999999-9999-4999-8999-999999999999".to_owned(),
        };
        let request = PublishRequest {
            channel_id: "ch-1".to_owned(),
            agent_id: "ag-1".to_owned(),
            operation_id: "11111111-1111-4111-8111-111111111111".to_owned(),
            message_id: "22222222-2222-4222-8222-222222222222".to_owned(),
            generation: 1,
            kind: "question".to_owned(),
            recipient: None,
            reply_to: None,
            subject: "Hi".to_owned(),
            body: "Body".to_owned(),
            attachments: Vec::new(),
            evidence: Vec::new(),
            lease_id: None,
            fencing: None,
        };

        // 1. Direct publish_message treats a 2xx with mismatched message_id as Uncertain.
        let (mut cache, mut sessions) = cached_state();
        let res = publish_message(
            &mut cache,
            &mut sessions,
            &identity,
            &store,
            &remote,
            &request,
        );
        assert_eq!(
            res,
            Err(WorkerFailure::Uncertain),
            "publish_message must return Uncertain on mismatched 2xx message_id"
        );

        // 2. queue_pass emits QueueOutcome::Uncertain rather than Accepted.
        let (mut cache, mut sessions) = cached_state();
        let (outcomes, _status, _again) = queue_pass(
            &mut cache,
            &mut sessions,
            &identity,
            &store,
            &remote,
            &[QueueReconcileEntry {
                operation_id: request.operation_id.clone(),
                channel_id: request.channel_id.clone(),
                agent_id: request.agent_id.clone(),
                message_id: request.message_id.clone(),
                thread_id: request.message_id.clone(),
                allow_queue: true,
                replay: Some(request),
            }],
            Duration::from_secs(10),
        );
        assert_eq!(outcomes.len(), 1);
        assert!(
            matches!(outcomes[0], QueueOutcome::Uncertain { .. }),
            "queue_pass must emit Uncertain on mismatched 2xx message_id, got {:?}",
            outcomes[0]
        );
    }

    #[test]
    fn cycle51_reconcile_publish_and_settle_mutation_preserve_auth_loss_status() {
        // SC51-001: when an ambiguous publish or mutation recovery encounters
        // device revocation, token auth loss, or a locked credential store
        // during receipt lookup or repost, WorkerReport must keep
        // WorkerFailure::Uncertain (S4-R1) while propagating the auth-loss
        // WorkerStatus so S4-R3 revocation holding triggers immediately.
        struct AmbiguousThenAuthLossRemote {
            op_status: u16,
            op_code: &'static str,
            repost_revoked: bool,
            publishes: std::sync::atomic::AtomicUsize,
        }

        impl RemoteApi for AmbiguousThenAuthLossRemote {
            fn create_channel(
                &self,
                _: &str,
                _: &str,
                _: &Value,
            ) -> Result<HttpResponse, ClientError> {
                unimplemented!()
            }
            fn list_channels(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
                unimplemented!()
            }
            fn channel_roster(
                &self,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                unimplemented!()
            }
            fn join_preview(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                unimplemented!()
            }
            fn redeem(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                unimplemented!()
            }

            fn create_session(
                &self,
                _: &str,
                _: &str,
                _: &Value,
            ) -> Result<HttpResponse, ClientError> {
                Ok(HttpResponse {
                    status: 201,
                    body: serde_json::json!({"session_id": "sess-1"}),
                    retry_after: None,
                })
            }

            fn publish_message(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &Value,
            ) -> Result<HttpResponse, ClientError> {
                let n = self.publishes.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    Err(ClientError::ServiceUnavailable)
                } else if self.repost_revoked {
                    Ok(HttpResponse {
                        status: 403,
                        body: serde_json::json!({"error": {"code": "device_revoked"}}),
                        retry_after: None,
                    })
                } else {
                    Err(ClientError::ServiceUnavailable)
                }
            }

            fn fetch_operation(
                &self,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                if self.repost_revoked {
                    Ok(HttpResponse {
                        status: 404,
                        body: serde_json::json!({"error": {"code": "not_found"}}),
                        retry_after: None,
                    })
                } else {
                    Ok(HttpResponse {
                        status: self.op_status,
                        body: serde_json::json!({"error": {"code": self.op_code}}),
                        retry_after: None,
                    })
                }
            }

            fn refresh(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
                Ok(HttpResponse {
                    status: self.op_status,
                    body: serde_json::json!({"error": {"code": self.op_code}}),
                    retry_after: None,
                })
            }

            fn history_trim(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &Value,
            ) -> Result<HttpResponse, ClientError> {
                Err(ClientError::ServiceUnavailable)
            }
        }

        let files =
            crate::file_io::FilePool::start(1, 4, Arc::new(crate::file_io::RealFs)).unwrap();
        let (event_tx, _event_rx) = mpsc::channel();
        let request = PublishRequest {
            channel_id: "ch-1".to_owned(),
            agent_id: "ag-1".to_owned(),
            operation_id: "11111111-1111-4111-8111-111111111151".to_owned(),
            message_id: "22222222-2222-4222-8222-222222222251".to_owned(),
            generation: 1,
            kind: "question".to_owned(),
            recipient: None,
            reply_to: None,
            subject: "Hi".to_owned(),
            body: "Body".to_owned(),
            attachments: Vec::new(),
            evidence: Vec::new(),
            lease_id: None,
            fencing: None,
        };
        let store = crate::client::credential::MemoryStore::new();
        store
            .store("postquay/profile", "pqr_SYNTHETIC")
            .expect("store");
        let id = identity();

        // 1. PublishMessage: POST #1 drops, fetch_operation returns 403 device_revoked.
        {
            let remote = AmbiguousThenAuthLossRemote {
                op_status: 403,
                op_code: "device_revoked",
                repost_revoked: false,
                publishes: std::sync::atomic::AtomicUsize::new(0),
            };
            let (mut cache, mut sessions) = cached_state();
            let report = run_job(
                &mut cache,
                &mut sessions,
                &id,
                &store,
                &NoAuth,
                &remote,
                &files,
                &event_tx,
                WorkerRequest::PublishMessage {
                    request: request.clone(),
                },
            );
            assert_eq!(
                report.outcome,
                WorkerOutcome::Failed(WorkerFailure::Uncertain)
            );
            assert_eq!(
                report.status,
                WorkerStatus::ReauthRequired {
                    error: "device_revoked".to_owned()
                }
            );
        }

        // 2. PublishMessage: POST #1 drops, fetch_operation returns 401 invalid_token
        //    and refresh also returns 401 invalid_token.
        {
            let remote = AmbiguousThenAuthLossRemote {
                op_status: 401,
                op_code: "invalid_token",
                repost_revoked: false,
                publishes: std::sync::atomic::AtomicUsize::new(0),
            };
            let (mut cache, mut sessions) = cached_state();
            let report = run_job(
                &mut cache,
                &mut sessions,
                &id,
                &store,
                &NoAuth,
                &remote,
                &files,
                &event_tx,
                WorkerRequest::PublishMessage {
                    request: request.clone(),
                },
            );
            assert_eq!(
                report.outcome,
                WorkerOutcome::Failed(WorkerFailure::Uncertain)
            );
            assert_eq!(
                report.status,
                WorkerStatus::ReauthRequired {
                    error: "invalid_token".to_owned()
                }
            );
        }

        // 3. PublishMessage: POST #1 drops, fetch_operation 404, repost gets 403 device_revoked.
        {
            let remote = AmbiguousThenAuthLossRemote {
                op_status: 404,
                op_code: "not_found",
                repost_revoked: true,
                publishes: std::sync::atomic::AtomicUsize::new(0),
            };
            let (mut cache, mut sessions) = cached_state();
            let report = run_job(
                &mut cache,
                &mut sessions,
                &id,
                &store,
                &NoAuth,
                &remote,
                &files,
                &event_tx,
                WorkerRequest::PublishMessage {
                    request: request.clone(),
                },
            );
            assert_eq!(
                report.outcome,
                WorkerOutcome::Failed(WorkerFailure::Uncertain)
            );
            assert_eq!(
                report.status,
                WorkerStatus::ReauthRequired {
                    error: "device_revoked".to_owned()
                }
            );
        }

        // 4. mutation_with_recovery (HistoryTrim): mutation drops, settle_mutation
        //    gets HTTP 403 device_revoked on GET /v1/operations/{id}.
        {
            let remote = AmbiguousThenAuthLossRemote {
                op_status: 403,
                op_code: "device_revoked",
                repost_revoked: false,
                publishes: std::sync::atomic::AtomicUsize::new(0),
            };
            let (mut cache, mut sessions) = cached_state();
            let report = run_job(
                &mut cache,
                &mut sessions,
                &id,
                &store,
                &NoAuth,
                &remote,
                &files,
                &event_tx,
                WorkerRequest::HistoryTrim {
                    channel_id: "ch-1".to_owned(),
                    body: serde_json::json!({}),
                    operation_id: "11111111-1111-4111-8111-111111111152".to_owned(),
                },
            );
            assert_eq!(
                report.outcome,
                WorkerOutcome::Failed(WorkerFailure::Uncertain)
            );
            assert_eq!(
                report.status,
                WorkerStatus::ReauthRequired {
                    error: "device_revoked".to_owned()
                }
            );
        }

        // 5. settle_mutation with Locked credential store on token refresh preserves Locked status.
        {
            struct LockedStore;
            impl CredentialStore for LockedStore {
                fn store(&self, _: &str, _: &str) -> Result<(), CredentialError> {
                    Err(CredentialError::Unavailable)
                }
                fn load(&self, _: &str) -> Result<Zeroizing<String>, CredentialError> {
                    Err(CredentialError::Unavailable)
                }
                fn delete(&self, _: &str) -> Result<(), CredentialError> {
                    Err(CredentialError::Unavailable)
                }
                fn status(&self) -> crate::client::credential::StoreStatus {
                    crate::client::credential::StoreStatus::Locked
                }
            }
            let remote = AmbiguousThenAuthLossRemote {
                op_status: 401,
                op_code: "invalid_token",
                repost_revoked: false,
                publishes: std::sync::atomic::AtomicUsize::new(0),
            };
            let (mut cache, mut sessions) = cached_state();
            let report = run_job(
                &mut cache,
                &mut sessions,
                &id,
                &LockedStore,
                &NoAuth,
                &remote,
                &files,
                &event_tx,
                WorkerRequest::HistoryTrim {
                    channel_id: "ch-1".to_owned(),
                    body: serde_json::json!({}),
                    operation_id: "11111111-1111-4111-8111-111111111153".to_owned(),
                },
            );
            assert_eq!(
                report.outcome,
                WorkerOutcome::Failed(WorkerFailure::Uncertain)
            );
            assert_eq!(report.status, WorkerStatus::Locked);
        }
    }

    #[test]
    fn cycle52_read_thread_rejects_non_advancing_or_missing_cursor_when_has_more() {
        // SC52-004: has_more=true with next_after_seq <= after must fail with
        // InvalidResponse rather than silently returning a truncated thread.
        let mut events = Vec::new();
        let err = read_thread(
            &mut events,
            5,
            Duration::from_secs(5),
            1024 * 1024,
            |after| {
                assert_eq!(after, 5);
                Ok(serde_json::json!({
                    "events": [{"seq": 5}],
                    "has_more": true,
                    "next_after_seq": 5,
                }))
            },
        )
        .expect_err("non-advancing next_after_seq with has_more=true must fail");
        assert_eq!(err, WorkerFailure::InvalidResponse);

        // Missing next_after_seq with has_more=true also fails with InvalidResponse.
        let mut events2 = Vec::new();
        let err2 = read_thread(&mut events2, 0, Duration::from_secs(5), 1024 * 1024, |_| {
            Ok(serde_json::json!({
                "events": [{"seq": 1}],
                "has_more": true,
            }))
        })
        .expect_err("missing next_after_seq with has_more=true must fail");
        assert_eq!(err2, WorkerFailure::InvalidResponse);

        // Compliant multi-page retrieval advances and terminates cleanly on has_more=false.
        let mut events3 = Vec::new();
        let mut calls = 0;
        read_thread(
            &mut events3,
            0,
            Duration::from_secs(5),
            1024 * 1024,
            |after| {
                calls += 1;
                if after == 0 {
                    Ok(serde_json::json!({
                        "events": [{"seq": 1}],
                        "has_more": true,
                        "next_after_seq": 1,
                    }))
                } else {
                    assert_eq!(after, 1);
                    Ok(serde_json::json!({
                        "events": [{"seq": 2}],
                        "has_more": false,
                        "next_after_seq": 2,
                    }))
                }
            },
        )
        .expect("compliant multi-page thread retrieval succeeds");
        assert_eq!(calls, 2);
        assert_eq!(events3.len(), 2);
    }
}
