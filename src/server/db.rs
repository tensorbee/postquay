//! SQLite access for the server.
//!
//! One dedicated thread owns the single write connection. Requests arrive on a
//! bounded channel and reply through a `tokio::sync::oneshot`. Readers open a
//! separate read-only connection per request. WAL, foreign keys and a busy
//! timeout are set on every connection; the writer uses `synchronous=FULL`.

use crate::server::agents::{self, AssignAgentInput, AssignResult, RenameAgentInput, RenameResult};
use crate::server::approvals;
use crate::server::auth::tokens::{self, IssuedCredentials};
use crate::server::claims::{
    self, ClaimInput, ClaimOutcome, EffectRecordInput, EffectRecordOutcome, EffectResolveInput,
    EffectResolveOutcome, ReleaseInput, ReleaseOutcome, RenewInput, RenewOutcome,
};
use crate::server::config::LifecycleConfig;
use crate::server::context::{AuthContext, MembershipState, OrgRole};
use crate::server::coordination::{
    self, AcknowledgeInput, AcknowledgeOutcome, GrantInput, GrantOutcome, LeaseInput, LeaseOutcome,
    PolicyInput, PolicyOutcome, ReleaseInput as CoordinatorReleaseInput,
    ReleaseOutcome as CoordinatorReleaseOutcome, RequestInput, RequestOutcome,
};
use crate::server::duties::{self, DutyInput, DutyOutcome};
use crate::server::error::AuthError;
use crate::server::events::{AppendedEvent, AttributionSnapshot, EventError, append};
use crate::server::membership::{
    self, ChannelMembershipResult, CreateChannelInput, CreateInvitationInput, CreatedInvitation,
    JoinChannelInput,
};
use crate::server::messages::{self, PublishInput, PublishResult};
use crate::server::sessions::{self, CreateSessionInput, SessionRecord};
use crate::server::stream::StreamHub;
use crate::server::tenancy::{self, AddMemberInput, MemberRecord};
use crate::server::transitions::{
    self, ApplyInput, ApplyOutcome, OverrideInput, OverrideOutcome, PreviewInput, PreviewOutcome,
};
use crate::server::uploads::{
    self, Cancelled, CompleteResult, Headroom, ReservationInput, ReservationResult,
};
use rusqlite::{Connection, OpenFlags};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::oneshot;
use zeroize::Zeroizing;

pub const WRITER_QUEUE_CAPACITY: usize = 64;
pub const BUSY_TIMEOUT: Duration = Duration::from_millis(5_000);

/// A write that needs only the connection and the current time.
pub type WriteJob = Box<dyn FnOnce(&mut Connection, SystemTime) + Send>;

#[allow(clippy::large_enum_variant)] // Short-lived requests on a bounded channel; boxing adds no value.
pub enum WriteRequest {
    #[allow(dead_code)] // Queued by data routes in F-019 onward; unit tests exercise it.
    AppendEvent {
        channel_id: String,
        kind: String,
        payload: String,
        attribution: Option<AttributionSnapshot>,
        reply: oneshot::Sender<Result<AppendedEvent, EventError>>,
    },
    /// One self-contained transaction, run in turn on the writer thread. The
    /// caller's closure owns its own reply.
    Run {
        job: WriteJob,
    },
    Refresh {
        refresh_secret: Zeroizing<String>,
        access_ttl: Duration,
        refresh_ttl: Duration,
        reply: oneshot::Sender<Result<IssuedCredentials, AuthError>>,
    },
    Logout {
        refresh_secret: Zeroizing<String>,
        reply: oneshot::Sender<Result<(), AuthError>>,
    },
    AddMember {
        context: AuthContext,
        input: AddMemberInput,
        reply: oneshot::Sender<Result<MemberRecord, AuthError>>,
    },
    PatchMember {
        context: AuthContext,
        target_account_id: String,
        role: Option<OrgRole>,
        state: Option<MembershipState>,
        reply: oneshot::Sender<Result<MemberRecord, AuthError>>,
    },
    DeleteMember {
        context: AuthContext,
        target_account_id: String,
        reply: oneshot::Sender<Result<(), AuthError>>,
    },
    RevokeDevice {
        context: AuthContext,
        device_id: String,
        reply: oneshot::Sender<Result<(), AuthError>>,
    },
    CreateChannel {
        context: AuthContext,
        input: CreateChannelInput,
        reply: oneshot::Sender<Result<ChannelMembershipResult, AuthError>>,
    },
    CreateInvitation {
        context: AuthContext,
        channel_id: String,
        input: CreateInvitationInput,
        public_origin: String,
        reply: oneshot::Sender<Result<CreatedInvitation, AuthError>>,
    },
    JoinChannel {
        context: AuthContext,
        channel_id: String,
        input: JoinChannelInput,
        reply: oneshot::Sender<Result<ChannelMembershipResult, AuthError>>,
    },
    RedeemInvitation {
        context: AuthContext,
        invite_id: String,
        secret: Zeroizing<String>,
        reply: oneshot::Sender<Result<ChannelMembershipResult, AuthError>>,
    },
    CreateSession {
        context: AuthContext,
        input: CreateSessionInput,
        reply: oneshot::Sender<Result<SessionRecord, AuthError>>,
    },
    HeartbeatSession {
        context: AuthContext,
        session_id: String,
        reply: oneshot::Sender<Result<SessionRecord, AuthError>>,
    },
    EndSession {
        context: AuthContext,
        session_id: String,
        reply: oneshot::Sender<Result<SessionRecord, AuthError>>,
    },
    PatchDevice {
        context: AuthContext,
        device_id: String,
        hostname_label: String,
        reply: oneshot::Sender<Result<(String, String), AuthError>>,
    },
    RenameAgent {
        context: AuthContext,
        channel_id: String,
        agent_id: String,
        input: RenameAgentInput,
        reply: oneshot::Sender<Result<RenameResult, AuthError>>,
    },
    AssignAgent {
        context: AuthContext,
        channel_id: String,
        agent_id: String,
        input: AssignAgentInput,
        reply: oneshot::Sender<Result<AssignResult, AuthError>>,
    },
    PublishMessage {
        context: AuthContext,
        input: PublishInput,
        reply: oneshot::Sender<Result<PublishResult, AuthError>>,
    },
    ManageSharedTask {
        context: AuthContext,
        channel_id: String,
        task_id: String,
        input: crate::server::shared_task_retention::Request,
        reply: oneshot::Sender<Result<serde_json::Value, AuthError>>,
    },
    AppendSharedTask {
        context: AuthContext,
        channel_id: String,
        task_id: String,
        input: crate::server::shared_task_updates::Update,
        restore_epoch: uuid::Uuid,
        reply: oneshot::Sender<Result<serde_json::Value, AuthError>>,
    },
    RequestReview {
        context: AuthContext,
        channel_id: String,
        input: crate::server::reviews::Request,
        reply: oneshot::Sender<Result<serde_json::Value, AuthError>>,
    },
    MutateReview {
        context: AuthContext,
        channel_id: String,
        input: crate::server::reviews::Mutation,
        reply: oneshot::Sender<Result<serde_json::Value, AuthError>>,
    },
    PublishSharedTask {
        context: AuthContext,
        channel_id: String,
        input: crate::server::shared_tasks::Publish,
        restore_epoch: uuid::Uuid,
        reply: oneshot::Sender<Result<serde_json::Value, AuthError>>,
    },
    ReserveUpload {
        context: AuthContext,
        channel_id: String,
        input: ReservationInput,
        headroom: Option<Headroom>,
        refuse_percent: u64,
        reply: oneshot::Sender<Result<ReservationResult, AuthError>>,
    },
    CommitUploadChunk {
        context: AuthContext,
        upload_id: String,
        offset: u64,
        length: u64,
        reply: oneshot::Sender<Result<u64, AuthError>>,
    },
    CompleteUpload {
        context: AuthContext,
        upload_id: String,
        blob_id: String,
        reply: oneshot::Sender<Result<CompleteResult, AuthError>>,
    },
    CancelUpload {
        context: AuthContext,
        upload_id: String,
        reply: oneshot::Sender<Result<Cancelled, AuthError>>,
    },
    DiscardUpload {
        context: AuthContext,
        upload_id: String,
        reason: uploads::Discard,
        reply: oneshot::Sender<Result<(), AuthError>>,
    },
    /// One maintenance sweep: expire due reservations, remove unreferenced
    /// stage files and reclaim unreferenced blobs after grace (F-030, S5-R6).
    /// `block_blobs` is the lease decision read outside the writer.
    SweepUploads {
        now: std::time::SystemTime,
        block_blobs: bool,
        reply: oneshot::Sender<Result<uploads::SweepPlan, AuthError>>,
    },
    /// Grant one execution lease (F-033).
    Claim {
        context: AuthContext,
        input: ClaimInput,
        reply: oneshot::Sender<Result<ClaimOutcome, AuthError>>,
    },
    /// Renew one active execution lease (F-033).
    RenewLease {
        context: AuthContext,
        input: RenewInput,
        reply: oneshot::Sender<Result<RenewOutcome, AuthError>>,
    },
    /// Release one execution lease (F-033).
    ReleaseLease {
        context: AuthContext,
        input: ReleaseInput,
        reply: oneshot::Sender<Result<ReleaseOutcome, AuthError>>,
    },
    /// Record one external-effect checkpoint (F-033).
    RecordEffect {
        context: AuthContext,
        input: EffectRecordInput,
        reply: oneshot::Sender<Result<EffectRecordOutcome, AuthError>>,
    },
    /// Resolve one uncertain external effect (F-033).
    ResolveEffect {
        context: AuthContext,
        input: EffectResolveInput,
        reply: oneshot::Sender<Result<EffectResolveOutcome, AuthError>>,
    },
    /// Request a vacant channel coordinator role (F-034).
    CoordinatorRequest {
        context: AuthContext,
        input: RequestInput,
        reply: oneshot::Sender<Result<RequestOutcome, AuthError>>,
    },
    /// Release the caller's coordinator role (F-034).
    CoordinatorRelease {
        context: AuthContext,
        input: CoordinatorReleaseInput,
        reply: oneshot::Sender<Result<CoordinatorReleaseOutcome, AuthError>>,
    },
    /// Fill a vacant coordinator role by an admin grant (F-034).
    CoordinatorGrant {
        context: AuthContext,
        input: GrantInput,
        reply: oneshot::Sender<Result<GrantOutcome, AuthError>>,
    },
    /// Change the per-channel vacant-role policy (F-034).
    CoordinatorPolicy {
        context: AuthContext,
        input: PolicyInput,
        reply: oneshot::Sender<Result<PolicyOutcome, AuthError>>,
    },
    /// Acquire the session-bound role lease (F-034).
    CoordinatorLease {
        context: AuthContext,
        input: LeaseInput,
        reply: oneshot::Sender<Result<LeaseOutcome, AuthError>>,
    },
    /// Acknowledge one notice receipt (F-034).
    CoordinatorAcknowledge {
        context: AuthContext,
        input: AcknowledgeInput,
        reply: oneshot::Sender<Result<AcknowledgeOutcome, AuthError>>,
    },
    /// Create one expiring transfer preview (F-035).
    TransitionPreview {
        context: AuthContext,
        input: PreviewInput,
        reply: oneshot::Sender<Result<PreviewOutcome, AuthError>>,
    },
    /// Apply one preview: offer, request, accept, decline or cancel (F-035).
    TransitionApply {
        context: AuthContext,
        input: ApplyInput,
        reply: oneshot::Sender<Result<ApplyOutcome, AuthError>>,
    },
    /// Leave the caller's account from one channel (F-039).
    AccountLeave {
        context: AuthContext,
        input: crate::server::account_leave::AccountLeaveInput,
        reply:
            oneshot::Sender<Result<crate::server::account_leave::AccountLeaveOutcome, AuthError>>,
    },
    /// Mint one lifecycle preview ticket (F-040).
    LifecyclePreview {
        context: AuthContext,
        input: crate::server::lifecycle::PreviewInput,
        prepared: Option<crate::server::lifecycle::PreparedLifecyclePreview>,
        reply: oneshot::Sender<Result<crate::server::lifecycle::PreviewOutcome, AuthError>>,
    },
    /// Mint one retention preview ticket (F-044).
    RetentionPreview {
        context: AuthContext,
        input: crate::server::retention::HistoryPreviewInput,
        prepared: Option<crate::server::retention::PreparedPreview>,
        reply: oneshot::Sender<Result<serde_json::Value, AuthError>>,
    },
    /// Grant, update or revoke one standing server policy (F-048).
    PolicyChange {
        context: AuthContext,
        input: crate::server::retention::PolicyInput,
        reply: oneshot::Sender<Result<crate::server::retention::PolicyOutcome, AuthError>>,
    },
    /// Run one due standing policy inside the writer (F-048).
    PolicyRun {
        channel_id: String,
        prepared: Option<crate::server::retention::PreparedPolicyRun>,
        reply: oneshot::Sender<Result<crate::server::retention::PolicyRunOutcome, AuthError>>,
    },
    /// Archive one channel (F-040).
    LifecycleArchive {
        context: AuthContext,
        input: crate::server::lifecycle::LifecycleInput,
        reply: oneshot::Sender<Result<crate::server::lifecycle::ArchiveOutcome, AuthError>>,
    },
    /// Restore one archived channel (F-040).
    LifecycleRestore {
        context: AuthContext,
        input: crate::server::lifecycle::LifecycleInput,
        reply: oneshot::Sender<Result<crate::server::lifecycle::RestoreOutcome, AuthError>>,
    },
    /// Record one second approver for a purge ticket (F-041).
    PurgeApprove {
        context: AuthContext,
        input: crate::server::purge::PurgeApproveInput,
        reply: oneshot::Sender<Result<crate::server::purge::PurgeApproveOutcome, AuthError>>,
    },
    /// Request a purge; the phase CAS races restore (F-041).
    PurgeRequest {
        context: AuthContext,
        input: crate::server::lifecycle::LifecycleInput,
        reply: oneshot::Sender<Result<crate::server::purge::PurgeRequestOutcome, AuthError>>,
    },
    /// Advance one purge job step inside a short writer transaction (F-041).
    PurgeStep {
        job_id: String,
        reply: oneshot::Sender<Result<crate::server::purge::PurgeStepAction, AuthError>>,
    },
    /// Mark the drain complete (F-041).
    PurgeDrainClear {
        job_id: String,
        reply: oneshot::Sender<Result<(), AuthError>>,
    },
    /// Record what the drain is waiting on (F-041).
    PurgeDrainWait {
        job_id: String,
        waiting_on: String,
        held_backups: i64,
        held_backup_latest: Option<String>,
        open_streams: i64,
        reply: oneshot::Sender<Result<(), AuthError>>,
    },
    /// Record file deletion counts (F-041).
    PurgeFilesDone {
        job_id: String,
        report: crate::server::purge::PurgeFileReport,
        reply: oneshot::Sender<Result<(), AuthError>>,
    },
    /// Record the post-cleanup scan (F-041).
    PurgeScanDone {
        job_id: String,
        report: crate::server::purge::PurgeScanReport,
        reply: oneshot::Sender<Result<(), AuthError>>,
    },
    /// Record a content-free failure for a purge job (F-041).
    PurgeFail {
        job_id: String,
        error_class: String,
        report: serde_json::Value,
        reply: oneshot::Sender<Result<(), AuthError>>,
    },
    /// Request one authorised server history trim (F-046).
    TrimRequest {
        context: AuthContext,
        input: crate::server::retention::TrimRequest,
        prepared: Option<crate::server::retention::PreparedTrim>,
        reply: oneshot::Sender<Result<crate::server::retention::TrimOutcome, AuthError>>,
    },
    /// Cancel one trim job (F-046).
    TrimCancel {
        context: AuthContext,
        input: crate::server::retention::TrimCancelInput,
        reply: oneshot::Sender<Result<crate::server::retention::TrimCancelOutcome, AuthError>>,
    },
    /// Advance one trim job step inside a short writer transaction (F-046).
    TrimStep {
        job_id: String,
        reply: oneshot::Sender<Result<crate::server::retention::TrimStepAction, AuthError>>,
    },
    /// Record the file deletion counts of one trim batch (F-046).
    TrimFilesDone {
        job_id: String,
        report: crate::server::retention::TrimFileReport,
        reply: oneshot::Sender<Result<(), AuthError>>,
    },
    /// Record the post-reclamation observation (F-046).
    TrimScanDone {
        job_id: String,
        report: crate::server::retention::TrimScanReport,
        reply: oneshot::Sender<Result<(), AuthError>>,
    },
    /// Record a content-free failure for a trim job (F-046).
    TrimFail {
        job_id: String,
        error_class: String,
        report: serde_json::Value,
        reply: oneshot::Sender<Result<(), AuthError>>,
    },
    /// Create one named duty (F-035).
    DutyCreate {
        context: AuthContext,
        input: DutyInput,
        reply: oneshot::Sender<Result<DutyOutcome, AuthError>>,
    },
    /// Apply an admin-only, phrase-confirmed override (F-035).
    CoordinatorOverride {
        context: AuthContext,
        input: OverrideInput,
        reply: oneshot::Sender<Result<OverrideOutcome, AuthError>>,
    },
    /// Mark the caller's undelivered notice receipts as delivered (F-034).
    MarkNoticesDelivered {
        context: AuthContext,
        channel_id: String,
        event_ids: Vec<String>,
        reply: oneshot::Sender<Result<u64, AuthError>>,
    },
    Shutdown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriterError {
    #[allow(dead_code)] // Produced when a data route finds the bounded queue full.
    QueueFull,
    WriterDown,
    Timeout,
}

impl WriterError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::QueueFull => "queue_full",
            Self::WriterDown => "internal_error",
            Self::Timeout => "shutdown_timeout",
        }
    }

    pub fn retryable(&self) -> bool {
        matches!(self, Self::QueueFull | Self::WriterDown)
    }

    pub fn description(&self) -> &'static str {
        match self {
            Self::QueueFull => "The server write queue is full; retry shortly.",
            Self::WriterDown => "The server writer is not available.",
            Self::Timeout => "The server did not finish writing within the shutdown timeout.",
        }
    }
}

/// Open a connection with the non-persistent server pragmas. Journal mode is
/// left unchanged so a refused database is inspected without being modified.
pub fn open_plain(path: &Path) -> rusqlite::Result<Connection> {
    let connection = Connection::open(path)?;
    connection.pragma_update(None, "foreign_keys", "ON")?;
    connection.busy_timeout(BUSY_TIMEOUT)?;
    connection.pragma_update(None, "synchronous", "FULL")?;
    Ok(connection)
}

/// Switch the database to WAL. This is a persistent header change and is only
/// applied after the database has been accepted as a Postquay server database.
pub fn enable_wal(connection: &Connection) -> rusqlite::Result<()> {
    connection.execute_batch("PRAGMA journal_mode = WAL")
}

/// Open the single writer connection with the server pragmas.
#[allow(dead_code)] // Used by unit-test fixtures; the serve path migrates before enabling WAL.
pub fn open_writer(path: &Path) -> rusqlite::Result<Connection> {
    let connection = open_plain(path)?;
    enable_wal(&connection)?;
    Ok(connection)
}

/// Open a read-only connection. Requests take theirs from [`Readers`]. WAL is a persistent property
/// of the database file, set by the writer; a read-only connection cannot
/// change it.
pub fn open_reader(path: &Path) -> rusqlite::Result<Connection> {
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    // WAL is a persistent property set by the writer. A read-only connection
    // cannot change it, but the statement is a no-op when the file is already
    // in WAL mode; ignore the failure when it is not.
    let _ = connection.execute_batch("PRAGMA journal_mode = WAL");
    connection.busy_timeout(BUSY_TIMEOUT)?;
    connection.pragma_update(None, "query_only", "ON")?;
    connection.pragma_update(None, "foreign_keys", "ON")?;
    Ok(connection)
}

/// Idle read-only connections kept for the next request. Opening one makes
/// SQLite read the whole schema, which costs far more than most reads.
const IDLE_READERS: usize = 8;

/// The shared readers of one database.
#[derive(Clone)]
pub struct Readers(Arc<ReadersInner>);

struct ReadersInner {
    database: PathBuf,
    /// `None` once the server is stopping: then nothing is kept.
    idle: std::sync::Mutex<Option<Vec<Connection>>>,
}

impl Readers {
    pub fn new(database: impl Into<PathBuf>) -> Self {
        Self(Arc::new(ReadersInner {
            database: database.into(),
            idle: std::sync::Mutex::new(Some(Vec::new())),
        }))
    }

    /// An idle reader, or a new one when all are busy.
    pub fn get(&self) -> rusqlite::Result<Reader> {
        let idle = self.idle().as_mut().and_then(Vec::pop);
        let connection = match idle {
            Some(connection) => connection,
            None => open_reader(&self.0.database)?,
        };
        Ok(Reader {
            connection: Some(connection),
            readers: self.clone(),
        })
    }

    /// Close what is idle and keep nothing from now on, so the writer is the
    /// last to close the database.
    pub fn close(&self) {
        *self.idle() = None;
    }

    fn idle(&self) -> std::sync::MutexGuard<'_, Option<Vec<Connection>>> {
        self.0
            .idle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// One borrowed reader. It goes back when it is dropped.
pub struct Reader {
    connection: Option<Connection>,
    readers: Readers,
}

impl std::ops::Deref for Reader {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        self.connection
            .as_ref()
            .expect("a reader until it is dropped")
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        let Some(connection) = self.connection.take() else {
            return;
        };
        // An open transaction would show the next request an old state.
        if !connection.is_autocommit() {
            return;
        }
        if let Some(idle) = self.readers.idle().as_mut()
            && idle.len() < IDLE_READERS
        {
            idle.push(connection);
        }
    }
}

/// Handle to the dedicated writer thread.
pub struct Writer {
    sender: SyncSender<WriteRequest>,
    done: std::sync::Mutex<Receiver<()>>,
    #[allow(dead_code)] // Read by `is_up`; append routes arrive in F-019 onward.
    up: Arc<AtomicBool>,
    /// Monotonic counter incremented after every committed write request so
    /// WAL-reader retention preparations can verify zero intervening writes
    /// in O(1) without lossy aggregate stamps (4SS41-001 / 3SM41-001 / ARCH41-001).
    write_epoch: Arc<std::sync::atomic::AtomicU64>,
    gone: Arc<tokio::sync::Notify>,
    join: Option<JoinHandle<()>>,
}

impl Writer {
    /// Start the writer thread. Returns once the thread is ready to accept
    /// requests. The readiness flag and clock are injected so server state and
    /// the writer share them; tests use a fixed clock.
    pub fn start(
        connection: Connection,
        capacity: usize,
        up: Arc<AtomicBool>,
        clock: Arc<dyn crate::server::Clock>,
        lifecycle: LifecycleConfig,
        hints: Option<Arc<StreamHub>>,
    ) -> Result<Self, WriterError> {
        let (sender, receiver) = sync_channel::<WriteRequest>(capacity);
        let (done_tx, done) = std::sync::mpsc::channel::<()>();
        let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
        let thread_up = Arc::clone(&up);
        let write_epoch = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let thread_write_epoch = Arc::clone(&write_epoch);
        let gone = Arc::new(tokio::sync::Notify::new());
        let thread_gone = Arc::clone(&gone);

        let join = thread::Builder::new()
            .name("postquay-server-writer".to_owned())
            .spawn(move || {
                let _guard = WriterGuard(Arc::clone(&thread_up), thread_gone);
                let mut connection = connection;
                let mut last_data_version: i64 = connection
                    .pragma_query_value(None, "data_version", |row| row.get(0))
                    .unwrap_or(0);
                thread_up.store(true, Ordering::SeqCst);
                let _ = started_tx.send(());
                while let Ok(request) = receiver.recv() {
                    match request {
                        WriteRequest::AppendEvent {
                            channel_id,
                            kind,
                            payload,
                            attribution,
                            reply,
                        } => {
                            let result = append(
                                &mut connection,
                                &channel_id,
                                &kind,
                                &payload,
                                attribution.as_ref(),
                                clock.as_ref(),
                            );
                            let _ = reply.send(result);
                        }
                        WriteRequest::Run { job } => job(&mut connection, clock.now()),
                        WriteRequest::Refresh {
                            refresh_secret,
                            access_ttl,
                            refresh_ttl,
                            reply,
                        } => {
                            let result = tokens::refresh(
                                &mut connection,
                                &refresh_secret,
                                clock.now(),
                                access_ttl,
                                refresh_ttl,
                            );
                            let _ = reply.send(result);
                        }
                        WriteRequest::Logout {
                            refresh_secret,
                            reply,
                        } => {
                            let result =
                                tokens::logout(&mut connection, &refresh_secret, clock.now());
                            let _ = reply.send(result);
                        }
                        WriteRequest::AddMember {
                            context,
                            input,
                            reply,
                        } => {
                            let result =
                                tenancy::add_member(&mut connection, &context, &input, clock.now());
                            let _ = reply.send(result);
                        }
                        WriteRequest::PatchMember {
                            context,
                            target_account_id,
                            role,
                            state,
                            reply,
                        } => {
                            let result = tenancy::patch_member(
                                &mut connection,
                                &context,
                                &target_account_id,
                                role,
                                state,
                                clock.now(),
                            );
                            let _ = reply.send(result);
                        }
                        WriteRequest::DeleteMember {
                            context,
                            target_account_id,
                            reply,
                        } => {
                            let result = tenancy::delete_member(
                                &mut connection,
                                &context,
                                &target_account_id,
                                clock.now(),
                            );
                            let _ = reply.send(result);
                        }
                        WriteRequest::RevokeDevice {
                            context,
                            device_id,
                            reply,
                        } => {
                            let result = tenancy::revoke_device(
                                &mut connection,
                                &context,
                                &device_id,
                                clock.now(),
                            );
                            let _ = reply.send(result);
                        }
                        WriteRequest::CreateChannel {
                            context,
                            input,
                            reply,
                        } => {
                            let result = membership::create_channel(
                                &mut connection,
                                &context,
                                &input,
                                clock.now(),
                            );
                            if let (Ok(joined), Some(hints)) = (&result, &hints)
                                && !joined.replayed
                            {
                                hints.publish_members_changed(
                                    &connection,
                                    &context.org.org_id,
                                    &joined.channel.channel_id,
                                );
                            }
                            let _ = reply.send(result);
                        }
                        WriteRequest::CreateInvitation {
                            context,
                            channel_id,
                            input,
                            public_origin,
                            reply,
                        } => {
                            let result = membership::create_invitation(
                                &mut connection,
                                &context,
                                &channel_id,
                                &input,
                                &public_origin,
                                clock.now(),
                            );
                            let _ = reply.send(result);
                        }
                        WriteRequest::JoinChannel {
                            context,
                            channel_id,
                            input,
                            reply,
                        } => {
                            let result = membership::join_channel(
                                &mut connection,
                                &context,
                                &channel_id,
                                &input,
                                clock.now(),
                            );
                            if let (Ok(joined), Some(hints)) = (&result, &hints)
                                && !joined.replayed
                            {
                                hints.publish_members_changed(
                                    &connection,
                                    &context.org.org_id,
                                    &joined.channel.channel_id,
                                );
                            }
                            let _ = reply.send(result);
                        }
                        WriteRequest::RedeemInvitation {
                            context,
                            invite_id,
                            secret,
                            reply,
                        } => {
                            let result = membership::redeem(
                                &mut connection,
                                &context,
                                &invite_id,
                                &secret,
                                clock.now(),
                            );
                            if let (Ok(joined), Some(hints)) = (&result, &hints)
                                && !joined.replayed
                            {
                                hints.publish_members_changed(
                                    &connection,
                                    &context.org.org_id,
                                    &joined.channel.channel_id,
                                );
                            }
                            let _ = reply.send(result);
                        }
                        WriteRequest::CreateSession {
                            context,
                            input,
                            reply,
                        } => {
                            let result = sessions::create_session(
                                &mut connection,
                                &context,
                                &input,
                                clock.now(),
                            );
                            let _ = reply.send(result);
                        }
                        WriteRequest::HeartbeatSession {
                            context,
                            session_id,
                            reply,
                        } => {
                            let result = sessions::heartbeat(
                                &mut connection,
                                &context,
                                &session_id,
                                clock.now(),
                            );
                            let _ = reply.send(result);
                        }
                        WriteRequest::EndSession {
                            context,
                            session_id,
                            reply,
                        } => {
                            let result = sessions::end_session(
                                &mut connection,
                                &context,
                                &session_id,
                                clock.now(),
                            );
                            let _ = reply.send(result);
                        }
                        WriteRequest::PatchDevice {
                            context,
                            device_id,
                            hostname_label,
                            reply,
                        } => {
                            let result = sessions::patch_device_label(
                                &mut connection,
                                &context,
                                &device_id,
                                &hostname_label,
                                clock.now(),
                            );
                            let _ = reply.send(result);
                        }
                        WriteRequest::RenameAgent {
                            context,
                            channel_id,
                            agent_id,
                            input,
                            reply,
                        } => {
                            let result = agents::rename(
                                &mut connection,
                                &context,
                                &channel_id,
                                &agent_id,
                                &input,
                                clock.now(),
                            );
                            // Everybody shows the name and sends to it.
                            if let (Ok(renamed), Some(hints)) = (&result, &hints)
                                && !renamed.replayed
                            {
                                hints.publish_members_changed(
                                    &connection,
                                    &context.org.org_id,
                                    &channel_id,
                                );
                            }
                            let _ = reply.send(result);
                        }
                        WriteRequest::AssignAgent {
                            context,
                            channel_id,
                            agent_id,
                            input,
                            reply,
                        } => {
                            let result = agents::assign(
                                &mut connection,
                                &context,
                                &channel_id,
                                &agent_id,
                                &input,
                                clock.now(),
                            );
                            if let (Ok(joined), Some(hints)) = (&result, &hints)
                                && !joined.replayed
                            {
                                hints.publish_members_changed(
                                    &connection,
                                    &context.org.org_id,
                                    &channel_id,
                                );
                            }
                            let _ = reply.send(result);
                        }
                        WriteRequest::PublishMessage {
                            context,
                            input,
                            reply,
                        } => {
                            let result = messages::publish_with_hints(
                                &mut connection,
                                &context,
                                &input,
                                clock.now(),
                                hints.as_deref(),
                            );
                            let _ = reply.send(result);
                        }
                        WriteRequest::ManageSharedTask {
                            context,
                            channel_id,
                            task_id,
                            input,
                            reply,
                        } => {
                            let result = crate::server::shared_task_retention::manage(
                                &mut connection,
                                &context,
                                &channel_id,
                                &task_id,
                                input,
                                lifecycle.legal_hold,
                                clock.now(),
                            );
                            let _ = reply.send(result);
                        }
                        WriteRequest::AppendSharedTask {
                            context,
                            channel_id,
                            task_id,
                            input,
                            restore_epoch,
                            reply,
                        } => {
                            let result = crate::server::shared_task_updates::append(
                                &mut connection,
                                &context,
                                &channel_id,
                                &task_id,
                                input,
                                restore_epoch,
                                clock.now(),
                            );
                            let _ = reply.send(result);
                        }
                        WriteRequest::RequestReview {
                            context,
                            channel_id,
                            input,
                            reply,
                        } => {
                            let result = crate::server::reviews::request(
                                &mut connection,
                                &context,
                                &channel_id,
                                input,
                                clock.now(),
                                hints.as_deref(),
                            );
                            let _ = reply.send(result);
                        }
                        WriteRequest::MutateReview {
                            context,
                            channel_id,
                            input,
                            reply,
                        } => {
                            let result = crate::server::reviews::mutate(
                                &mut connection,
                                &context,
                                &channel_id,
                                input,
                                clock.now(),
                                hints.as_deref(),
                            );
                            let _ = reply.send(result);
                        }
                        WriteRequest::PublishSharedTask {
                            context,
                            channel_id,
                            input,
                            restore_epoch,
                            reply,
                        } => {
                            let result = crate::server::shared_tasks::publish(
                                &mut connection,
                                &context,
                                &channel_id,
                                input,
                                restore_epoch,
                                clock.now(),
                            );
                            let _ = reply.send(result);
                        }
                        WriteRequest::ReserveUpload {
                            context,
                            channel_id,
                            input,
                            headroom,
                            refuse_percent,
                            reply,
                        } => {
                            let result = uploads::reserve_with_limit(
                                &mut connection,
                                &context,
                                &channel_id,
                                &input,
                                clock.now(),
                                headroom,
                                refuse_percent,
                            );
                            let _ = reply.send(result);
                        }
                        WriteRequest::CommitUploadChunk {
                            context,
                            upload_id,
                            offset,
                            length,
                            reply,
                        } => {
                            let result = uploads::commit_chunk(
                                &mut connection,
                                &context,
                                &upload_id,
                                offset,
                                length,
                                clock.now(),
                            );
                            let _ = reply.send(result);
                        }
                        WriteRequest::CompleteUpload {
                            context,
                            upload_id,
                            blob_id,
                            reply,
                        } => {
                            let result = uploads::complete(
                                &mut connection,
                                &context,
                                &upload_id,
                                &blob_id,
                                clock.now(),
                            );
                            let _ = reply.send(result);
                        }
                        WriteRequest::CancelUpload {
                            context,
                            upload_id,
                            reply,
                        } => {
                            let result =
                                uploads::cancel(&mut connection, &context, &upload_id, clock.now());
                            let _ = reply.send(result);
                        }
                        WriteRequest::DiscardUpload {
                            context,
                            upload_id,
                            reason,
                            reply,
                        } => {
                            let result =
                                uploads::discard(&mut connection, &context, &upload_id, reason);
                            let _ = reply.send(result);
                        }
                        WriteRequest::SweepUploads {
                            now,
                            block_blobs,
                            reply,
                        } => {
                            let result = uploads::sweep_plan(&mut connection, now, block_blobs);
                            let _ = reply.send(result);
                        }
                        WriteRequest::Claim {
                            context,
                            input,
                            reply,
                        } => {
                            let result =
                                claims::claim(&mut connection, &context, &input, clock.now());
                            let _ = reply.send(result);
                        }
                        WriteRequest::RenewLease {
                            context,
                            input,
                            reply,
                        } => {
                            let result =
                                claims::renew(&mut connection, &context, &input, clock.now());
                            let _ = reply.send(result);
                        }
                        WriteRequest::ReleaseLease {
                            context,
                            input,
                            reply,
                        } => {
                            let result =
                                claims::release(&mut connection, &context, &input, clock.now());
                            let _ = reply.send(result);
                        }
                        WriteRequest::RecordEffect {
                            context,
                            input,
                            reply,
                        } => {
                            let result = claims::record_effect(
                                &mut connection,
                                &context,
                                &input,
                                clock.now(),
                            );
                            let _ = reply.send(result);
                        }
                        WriteRequest::ResolveEffect {
                            context,
                            input,
                            reply,
                        } => {
                            let result = claims::resolve_effect(
                                &mut connection,
                                &context,
                                &input,
                                clock.now(),
                            );
                            let _ = reply.send(result);
                        }
                        WriteRequest::CoordinatorRequest {
                            context,
                            input,
                            reply,
                        } => {
                            let result = coordination::request(
                                &mut connection,
                                &context,
                                &input,
                                clock.now(),
                                hints.as_deref(),
                            );
                            let _ = reply.send(result);
                        }
                        WriteRequest::CoordinatorRelease {
                            context,
                            input,
                            reply,
                        } => {
                            let result = coordination::release(
                                &mut connection,
                                &context,
                                &input,
                                clock.now(),
                                hints.as_deref(),
                            );
                            let _ = reply.send(result);
                        }
                        WriteRequest::CoordinatorGrant {
                            context,
                            input,
                            reply,
                        } => {
                            let result = coordination::grant(
                                &mut connection,
                                &context,
                                &input,
                                clock.now(),
                                hints.as_deref(),
                            );
                            let _ = reply.send(result);
                        }
                        WriteRequest::CoordinatorPolicy {
                            context,
                            input,
                            reply,
                        } => {
                            let result = coordination::policy(
                                &mut connection,
                                &context,
                                &input,
                                clock.now(),
                                hints.as_deref(),
                            );
                            let _ = reply.send(result);
                        }
                        WriteRequest::CoordinatorLease {
                            context,
                            input,
                            reply,
                        } => {
                            let result = coordination::lease(
                                &mut connection,
                                &context,
                                &input,
                                clock.now(),
                                hints.as_deref(),
                            );
                            let _ = reply.send(result);
                        }
                        WriteRequest::CoordinatorAcknowledge {
                            context,
                            input,
                            reply,
                        } => {
                            let result = coordination::acknowledge(
                                &mut connection,
                                &context,
                                &input,
                                clock.now(),
                                hints.as_deref(),
                            );
                            let _ = reply.send(result);
                        }
                        WriteRequest::TransitionPreview {
                            context,
                            input,
                            reply,
                        } => {
                            let result = transitions::preview(
                                &mut connection,
                                &context,
                                &input,
                                clock.now(),
                                hints.as_deref(),
                            );
                            let _ = reply.send(result);
                        }
                        WriteRequest::TransitionApply {
                            context,
                            input,
                            reply,
                        } => {
                            let result = transitions::apply(
                                &mut connection,
                                &context,
                                &input,
                                clock.now(),
                                hints.as_deref(),
                            );
                            let _ = reply.send(result);
                        }
                        WriteRequest::AccountLeave {
                            context,
                            input,
                            reply,
                        } => {
                            let result = crate::server::account_leave::account_leave(
                                &mut connection,
                                &context,
                                &input,
                                clock.now(),
                                hints.as_deref(),
                            );
                            let _ = reply.send(result);
                        }
                        WriteRequest::LifecyclePreview {
                            context,
                            input,
                            prepared,
                            reply,
                        } => {
                            let result = crate::server::lifecycle::preview_with_prepared(
                                &mut connection,
                                &context,
                                &input,
                                clock.now(),
                                &lifecycle,
                                prepared,
                            );
                            let _ = reply.send(result);
                        }
                        WriteRequest::RetentionPreview {
                            context,
                            input,
                            prepared,
                            reply,
                        } => {
                            let result = crate::server::retention::preview_with_prepared(
                                &mut connection,
                                &context,
                                &input,
                                clock.now(),
                                &lifecycle,
                                prepared,
                                Some(crate::server::retention::WriterEpochGuard {
                                    epoch: &thread_write_epoch,
                                    last_data_version: &mut last_data_version,
                                }),
                            );
                            let _ = reply.send(result);
                        }
                        WriteRequest::PolicyChange {
                            context,
                            input,
                            reply,
                        } => {
                            let result = crate::server::retention::policy_change(
                                &mut connection,
                                &context,
                                &input,
                                clock.now(),
                                &lifecycle,
                            );
                            let result = approvals::record(&mut connection, result, clock.now());
                            let _ = reply.send(result);
                        }
                        WriteRequest::PolicyRun {
                            channel_id,
                            prepared,
                            reply,
                        } => {
                            let result = crate::server::retention::policy_run_with_prepared(
                                &mut connection,
                                &channel_id,
                                clock.now(),
                                &lifecycle,
                                hints.as_deref(),
                                prepared,
                                Some(crate::server::retention::WriterEpochGuard {
                                    epoch: &thread_write_epoch,
                                    last_data_version: &mut last_data_version,
                                }),
                            );
                            let _ = reply.send(result);
                        }
                        WriteRequest::LifecycleArchive {
                            context,
                            input,
                            reply,
                        } => {
                            let result = crate::server::lifecycle::archive(
                                &mut connection,
                                &context,
                                &input,
                                clock.now(),
                                &lifecycle,
                                hints.as_deref(),
                            );
                            let result = approvals::record(&mut connection, result, clock.now());
                            let _ = reply.send(result);
                        }
                        WriteRequest::LifecycleRestore {
                            context,
                            input,
                            reply,
                        } => {
                            let result = crate::server::lifecycle::restore(
                                &mut connection,
                                &context,
                                &input,
                                clock.now(),
                                hints.as_deref(),
                            );
                            let _ = reply.send(result);
                        }
                        WriteRequest::PurgeApprove {
                            context,
                            input,
                            reply,
                        } => {
                            let result = crate::server::purge::approve(
                                &mut connection,
                                &context,
                                &input,
                                clock.now(),
                            );
                            let result = approvals::record(&mut connection, result, clock.now());
                            let _ = reply.send(result);
                        }
                        WriteRequest::PurgeRequest {
                            context,
                            input,
                            reply,
                        } => {
                            let result = crate::server::purge::request(
                                &mut connection,
                                &context,
                                &input,
                                clock.now(),
                                &lifecycle,
                                hints.as_deref(),
                            );
                            let result = approvals::record(&mut connection, result, clock.now());
                            let _ = reply.send(result);
                        }
                        WriteRequest::PurgeStep { job_id, reply } => {
                            let result = crate::server::purge::step(
                                &mut connection,
                                &job_id,
                                clock.now(),
                                lifecycle.legal_hold,
                            );
                            let _ = reply.send(result);
                        }
                        WriteRequest::PurgeDrainClear { job_id, reply } => {
                            let result = crate::server::purge::drain_clear(
                                &mut connection,
                                &job_id,
                                clock.now(),
                            );
                            let _ = reply.send(result);
                        }
                        WriteRequest::PurgeDrainWait {
                            job_id,
                            waiting_on,
                            held_backups,
                            held_backup_latest,
                            open_streams,
                            reply,
                        } => {
                            let result = crate::server::purge::drain_wait(
                                &mut connection,
                                &job_id,
                                &waiting_on,
                                held_backups,
                                held_backup_latest.as_deref(),
                                open_streams,
                                clock.now(),
                            );
                            let _ = reply.send(result);
                        }
                        WriteRequest::PurgeFilesDone {
                            job_id,
                            report,
                            reply,
                        } => {
                            let result = crate::server::purge::files_done(
                                &mut connection,
                                &job_id,
                                &report,
                                clock.now(),
                            );
                            let _ = reply.send(result);
                        }
                        WriteRequest::PurgeScanDone {
                            job_id,
                            report,
                            reply,
                        } => {
                            let result = crate::server::purge::scan_done(
                                &mut connection,
                                &job_id,
                                &report,
                                clock.now(),
                            );
                            let _ = reply.send(result);
                        }
                        WriteRequest::PurgeFail {
                            job_id,
                            error_class,
                            report,
                            reply,
                        } => {
                            let result = crate::server::purge::fail(
                                &mut connection,
                                &job_id,
                                &error_class,
                                &report,
                                clock.now(),
                            );
                            let _ = reply.send(result);
                        }
                        WriteRequest::TrimRequest {
                            context,
                            input,
                            prepared,
                            reply,
                        } => {
                            let result = crate::server::retention::trim_request_with_prepared(
                                &mut connection,
                                &context,
                                &input,
                                clock.now(),
                                &lifecycle,
                                hints.as_deref(),
                                prepared,
                                Some(crate::server::retention::WriterEpochGuard {
                                    epoch: &thread_write_epoch,
                                    last_data_version: &mut last_data_version,
                                }),
                            );
                            let result = approvals::record(&mut connection, result, clock.now());
                            let _ = reply.send(result);
                        }
                        WriteRequest::TrimCancel {
                            context,
                            input,
                            reply,
                        } => {
                            let result = crate::server::retention::trim_cancel(
                                &mut connection,
                                &context,
                                &input,
                                clock.now(),
                                hints.as_deref(),
                            );
                            let _ = reply.send(result);
                        }
                        WriteRequest::TrimStep { job_id, reply } => {
                            let result = crate::server::retention::trim_step(
                                &mut connection,
                                &job_id,
                                clock.now(),
                                lifecycle.legal_hold,
                                hints.as_deref(),
                            );
                            let _ = reply.send(result);
                        }
                        WriteRequest::TrimFilesDone {
                            job_id,
                            report,
                            reply,
                        } => {
                            let result = crate::server::retention::trim_files_done(
                                &mut connection,
                                &job_id,
                                &report,
                                clock.now(),
                            );
                            let _ = reply.send(result);
                        }
                        WriteRequest::TrimScanDone {
                            job_id,
                            report,
                            reply,
                        } => {
                            let result = crate::server::retention::trim_scan_done(
                                &mut connection,
                                &job_id,
                                &report,
                                clock.now(),
                            );
                            let _ = reply.send(result);
                        }
                        WriteRequest::TrimFail {
                            job_id,
                            error_class,
                            report,
                            reply,
                        } => {
                            let result = crate::server::retention::trim_fail(
                                &mut connection,
                                &job_id,
                                &error_class,
                                &report,
                                clock.now(),
                                hints.as_deref(),
                            );
                            let _ = reply.send(result);
                        }
                        WriteRequest::DutyCreate {
                            context,
                            input,
                            reply,
                        } => {
                            let result =
                                duties::create(&mut connection, &context, &input, clock.now());
                            let _ = reply.send(result);
                        }
                        WriteRequest::CoordinatorOverride {
                            context,
                            input,
                            reply,
                        } => {
                            let result = transitions::override_proposal(
                                &mut connection,
                                &context,
                                &input,
                                clock.now(),
                                hints.as_deref(),
                            );
                            let _ = reply.send(result);
                        }
                        WriteRequest::MarkNoticesDelivered {
                            context,
                            channel_id,
                            event_ids,
                            reply,
                        } => {
                            let result = coordination::mark_notices_delivered(
                                &mut connection,
                                &context,
                                &channel_id,
                                &event_ids,
                                clock.now(),
                            );
                            let _ = reply.send(result);
                        }
                        WriteRequest::Shutdown => break,
                    }
                    thread_write_epoch.fetch_add(1, Ordering::Release);
                }
                // Bound the shutdown: checkpoint the WAL and truncate it.
                if let Err(error) = connection.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)") {
                    tracing::warn!(error = %error, "WAL checkpoint failed during shutdown");
                }
                let _ = done_tx.send(());
            })
            .map_err(|_| WriterError::WriterDown)?;

        if started_rx.recv_timeout(Duration::from_secs(5)).is_err() {
            return Err(WriterError::WriterDown);
        }

        Ok(Self {
            sender,
            done: std::sync::Mutex::new(done),
            up,
            write_epoch,
            gone,
            join: Some(join),
        })
    }

    #[allow(dead_code)] // Append routes arrive in F-019 onward; unit tests exercise this.
    pub fn is_up(&self) -> bool {
        self.up.load(Ordering::SeqCst)
    }

    /// Ends when the thread did, also when it did so by itself.
    pub async fn ended(&self) {
        self.gone.notified().await;
    }

    /// A cloneable client for the request handlers. The owning `Writer` keeps
    /// the join handle for a bounded shutdown.
    pub fn client(&self) -> WriterClient {
        WriterClient {
            sender: self.sender.clone(),
            up: Arc::clone(&self.up),
            write_epoch: Arc::clone(&self.write_epoch),
        }
    }

    /// Queue one append. The caller awaits the oneshot for the committed event
    /// or a retryable head conflict.
    #[allow(dead_code)] // Append routes arrive in F-019 onward; unit tests exercise this.
    pub fn try_append(
        &self,
        channel_id: String,
        kind: String,
        payload: String,
        attribution: Option<AttributionSnapshot>,
    ) -> Result<oneshot::Receiver<Result<AppendedEvent, EventError>>, WriterError> {
        self.client()
            .try_append(channel_id, kind, payload, attribution)
    }

    /// Stop accepting writes, checkpoint the WAL and close the connection,
    /// bounded by `timeout`.
    pub fn shutdown(mut self, timeout: Duration) -> Result<(), WriterError> {
        let deadline = Instant::now() + timeout;
        loop {
            match self.sender.try_send(WriteRequest::Shutdown) {
                Ok(()) => break,
                Err(TrySendError::Full(_)) => {
                    if Instant::now() >= deadline {
                        return Err(WriterError::Timeout);
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(TrySendError::Disconnected(_)) => break,
            }
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        let done = self.done.lock().map_err(|_| WriterError::WriterDown)?;
        match done.recv_timeout(remaining) {
            Ok(()) => {
                if let Some(join) = self.join.take() {
                    let _ = join.join();
                }
                Ok(())
            }
            Err(_) => Err(WriterError::Timeout),
        }
    }
}

struct WriterGuard(Arc<AtomicBool>, Arc<tokio::sync::Notify>);

impl Drop for WriterGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
        self.1.notify_one();
    }
}

/// Cloneable request handle used by the HTTP handlers. A downed writer fails
/// closed with a retryable `WriterDown`; a full queue reports `QueueFull`.
#[derive(Clone)]
pub struct WriterClient {
    sender: SyncSender<WriteRequest>,
    up: Arc<AtomicBool>,
    write_epoch: Arc<std::sync::atomic::AtomicU64>,
}

impl WriterClient {
    /// A disconnected client for route unit tests that never reach the writer.
    #[cfg(test)]
    pub fn test_client() -> Self {
        let (sender, receiver) = sync_channel(1);
        drop(receiver);
        Self {
            sender,
            up: Arc::new(AtomicBool::new(true)),
            write_epoch: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        }
    }

    /// Monotonic write generation observed before opening a WAL reader
    /// snapshot (4SS41-001 / 3SM41-001 / ARCH41-001).
    pub fn write_epoch(&self) -> u64 {
        self.write_epoch.load(Ordering::Acquire)
    }

    pub fn is_up(&self) -> bool {
        self.up.load(Ordering::SeqCst)
    }

    /// Run one self-contained write on the writer thread and wait for its
    /// result. The closure opens its own transaction.
    pub async fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut Connection, SystemTime) -> Result<T, AuthError> + Send + 'static,
    ) -> Result<Result<T, AuthError>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        let job: WriteJob = Box::new(move |connection, now| {
            let _ = reply.send(work(connection, now));
        });
        send_request(&self.sender, WriteRequest::Run { job })?;
        receiver.await.map_err(|_| WriterError::WriterDown)
    }

    pub fn try_refresh(
        &self,
        refresh_secret: Zeroizing<String>,
        access_ttl: Duration,
        refresh_ttl: Duration,
    ) -> Result<oneshot::Receiver<Result<IssuedCredentials, AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::Refresh {
                refresh_secret,
                access_ttl,
                refresh_ttl,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_logout(
        &self,
        refresh_secret: Zeroizing<String>,
    ) -> Result<oneshot::Receiver<Result<(), AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::Logout {
                refresh_secret,
                reply,
            },
        )?;
        Ok(receiver)
    }

    #[allow(dead_code)] // Append routes arrive in F-020 onward; unit tests exercise this.
    pub fn try_append(
        &self,
        channel_id: String,
        kind: String,
        payload: String,
        attribution: Option<AttributionSnapshot>,
    ) -> Result<oneshot::Receiver<Result<AppendedEvent, EventError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::AppendEvent {
                channel_id,
                kind,
                payload,
                attribution,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_add_member(
        &self,
        context: AuthContext,
        input: AddMemberInput,
    ) -> Result<oneshot::Receiver<Result<MemberRecord, AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::AddMember {
                context,
                input,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_patch_member(
        &self,
        context: AuthContext,
        target_account_id: String,
        role: Option<OrgRole>,
        state: Option<MembershipState>,
    ) -> Result<oneshot::Receiver<Result<MemberRecord, AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::PatchMember {
                context,
                target_account_id,
                role,
                state,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_delete_member(
        &self,
        context: AuthContext,
        target_account_id: String,
    ) -> Result<oneshot::Receiver<Result<(), AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::DeleteMember {
                context,
                target_account_id,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_revoke_device(
        &self,
        context: AuthContext,
        device_id: String,
    ) -> Result<oneshot::Receiver<Result<(), AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::RevokeDevice {
                context,
                device_id,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_create_channel(
        &self,
        context: AuthContext,
        input: CreateChannelInput,
    ) -> Result<oneshot::Receiver<Result<ChannelMembershipResult, AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::CreateChannel {
                context,
                input,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_create_invitation(
        &self,
        context: AuthContext,
        channel_id: String,
        input: CreateInvitationInput,
        public_origin: String,
    ) -> Result<oneshot::Receiver<Result<CreatedInvitation, AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::CreateInvitation {
                context,
                channel_id,
                input,
                public_origin,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_join_channel(
        &self,
        context: AuthContext,
        channel_id: String,
        input: JoinChannelInput,
    ) -> Result<oneshot::Receiver<Result<ChannelMembershipResult, AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::JoinChannel {
                context,
                channel_id,
                input,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_redeem_invitation(
        &self,
        context: AuthContext,
        invite_id: String,
        secret: Zeroizing<String>,
    ) -> Result<oneshot::Receiver<Result<ChannelMembershipResult, AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::RedeemInvitation {
                context,
                invite_id,
                secret,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_create_session(
        &self,
        context: AuthContext,
        input: CreateSessionInput,
    ) -> Result<oneshot::Receiver<Result<SessionRecord, AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::CreateSession {
                context,
                input,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_heartbeat_session(
        &self,
        context: AuthContext,
        session_id: String,
    ) -> Result<oneshot::Receiver<Result<SessionRecord, AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::HeartbeatSession {
                context,
                session_id,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_end_session(
        &self,
        context: AuthContext,
        session_id: String,
    ) -> Result<oneshot::Receiver<Result<SessionRecord, AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::EndSession {
                context,
                session_id,
                reply,
            },
        )?;
        Ok(receiver)
    }

    #[allow(clippy::type_complexity)]
    pub fn try_patch_device(
        &self,
        context: AuthContext,
        device_id: String,
        hostname_label: String,
    ) -> Result<oneshot::Receiver<Result<(String, String), AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::PatchDevice {
                context,
                device_id,
                hostname_label,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_rename_agent(
        &self,
        context: AuthContext,
        channel_id: String,
        agent_id: String,
        input: RenameAgentInput,
    ) -> Result<oneshot::Receiver<Result<RenameResult, AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::RenameAgent {
                context,
                channel_id,
                agent_id,
                input,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_assign_agent(
        &self,
        context: AuthContext,
        channel_id: String,
        agent_id: String,
        input: AssignAgentInput,
    ) -> Result<oneshot::Receiver<Result<AssignResult, AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::AssignAgent {
                context,
                channel_id,
                agent_id,
                input,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_publish_message(
        &self,
        context: AuthContext,
        input: PublishInput,
    ) -> Result<oneshot::Receiver<Result<PublishResult, AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::PublishMessage {
                context,
                input,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_manage_shared_task(
        &self,
        context: AuthContext,
        channel_id: String,
        task_id: String,
        input: crate::server::shared_task_retention::Request,
    ) -> Result<oneshot::Receiver<Result<serde_json::Value, AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::ManageSharedTask {
                context,
                channel_id,
                task_id,
                input,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_request_review(
        &self,
        context: AuthContext,
        channel_id: String,
        input: crate::server::reviews::Request,
    ) -> Result<oneshot::Receiver<Result<serde_json::Value, AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::RequestReview {
                context,
                channel_id,
                input,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_mutate_review(
        &self,
        context: AuthContext,
        channel_id: String,
        input: crate::server::reviews::Mutation,
    ) -> Result<oneshot::Receiver<Result<serde_json::Value, AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::MutateReview {
                context,
                channel_id,
                input,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_append_shared_task(
        &self,
        context: AuthContext,
        channel_id: String,
        task_id: String,
        input: crate::server::shared_task_updates::Update,
        restore_epoch: uuid::Uuid,
    ) -> Result<oneshot::Receiver<Result<serde_json::Value, AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::AppendSharedTask {
                context,
                channel_id,
                task_id,
                input,
                restore_epoch,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_publish_shared_task(
        &self,
        context: AuthContext,
        channel_id: String,
        input: crate::server::shared_tasks::Publish,
        restore_epoch: uuid::Uuid,
    ) -> Result<oneshot::Receiver<Result<serde_json::Value, AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::PublishSharedTask {
                context,
                channel_id,
                input,
                restore_epoch,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_reserve_upload(
        &self,
        context: AuthContext,
        channel_id: String,
        input: ReservationInput,
        headroom: Option<Headroom>,
        refuse_percent: u64,
    ) -> Result<oneshot::Receiver<Result<ReservationResult, AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::ReserveUpload {
                context,
                channel_id,
                input,
                headroom,
                refuse_percent,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_commit_upload_chunk(
        &self,
        context: AuthContext,
        upload_id: String,
        offset: u64,
        length: u64,
    ) -> Result<oneshot::Receiver<Result<u64, AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::CommitUploadChunk {
                context,
                upload_id,
                offset,
                length,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_complete_upload(
        &self,
        context: AuthContext,
        upload_id: String,
        blob_id: String,
    ) -> Result<oneshot::Receiver<Result<CompleteResult, AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::CompleteUpload {
                context,
                upload_id,
                blob_id,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_cancel_upload(
        &self,
        context: AuthContext,
        upload_id: String,
    ) -> Result<oneshot::Receiver<Result<Cancelled, AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::CancelUpload {
                context,
                upload_id,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_discard_upload(
        &self,
        context: AuthContext,
        upload_id: String,
        reason: uploads::Discard,
    ) -> Result<oneshot::Receiver<Result<(), AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::DiscardUpload {
                context,
                upload_id,
                reason,
                reply,
            },
        )?;
        Ok(receiver)
    }

    /// Queue one maintenance sweep. The writer owns the transaction; the
    /// caller awaits the content-free report. `block_blobs` is the lease
    /// decision taken before the request.
    pub fn try_sweep_uploads(
        &self,
        now: std::time::SystemTime,
        block_blobs: bool,
    ) -> Result<oneshot::Receiver<Result<uploads::SweepPlan, AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::SweepUploads {
                now,
                block_blobs,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_claim(
        &self,
        context: AuthContext,
        input: ClaimInput,
    ) -> Result<oneshot::Receiver<Result<ClaimOutcome, AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::Claim {
                context,
                input,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_renew_lease(
        &self,
        context: AuthContext,
        input: RenewInput,
    ) -> Result<oneshot::Receiver<Result<RenewOutcome, AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::RenewLease {
                context,
                input,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_release_lease(
        &self,
        context: AuthContext,
        input: ReleaseInput,
    ) -> Result<oneshot::Receiver<Result<ReleaseOutcome, AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::ReleaseLease {
                context,
                input,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_record_effect(
        &self,
        context: AuthContext,
        input: EffectRecordInput,
    ) -> Result<oneshot::Receiver<Result<EffectRecordOutcome, AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::RecordEffect {
                context,
                input,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_resolve_effect(
        &self,
        context: AuthContext,
        input: EffectResolveInput,
    ) -> Result<oneshot::Receiver<Result<EffectResolveOutcome, AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::ResolveEffect {
                context,
                input,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_coordinator_request(
        &self,
        context: AuthContext,
        input: RequestInput,
    ) -> Result<oneshot::Receiver<Result<RequestOutcome, AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::CoordinatorRequest {
                context,
                input,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_coordinator_release(
        &self,
        context: AuthContext,
        input: CoordinatorReleaseInput,
    ) -> Result<oneshot::Receiver<Result<CoordinatorReleaseOutcome, AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::CoordinatorRelease {
                context,
                input,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_coordinator_grant(
        &self,
        context: AuthContext,
        input: GrantInput,
    ) -> Result<oneshot::Receiver<Result<GrantOutcome, AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::CoordinatorGrant {
                context,
                input,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_coordinator_policy(
        &self,
        context: AuthContext,
        input: PolicyInput,
    ) -> Result<oneshot::Receiver<Result<PolicyOutcome, AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::CoordinatorPolicy {
                context,
                input,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_coordinator_lease(
        &self,
        context: AuthContext,
        input: LeaseInput,
    ) -> Result<oneshot::Receiver<Result<LeaseOutcome, AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::CoordinatorLease {
                context,
                input,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_coordinator_acknowledge(
        &self,
        context: AuthContext,
        input: AcknowledgeInput,
    ) -> Result<oneshot::Receiver<Result<AcknowledgeOutcome, AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::CoordinatorAcknowledge {
                context,
                input,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_transition_preview(
        &self,
        context: AuthContext,
        input: PreviewInput,
    ) -> Result<oneshot::Receiver<Result<PreviewOutcome, AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::TransitionPreview {
                context,
                input,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_transition_apply(
        &self,
        context: AuthContext,
        input: ApplyInput,
    ) -> Result<oneshot::Receiver<Result<ApplyOutcome, AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::TransitionApply {
                context,
                input,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_account_leave(
        &self,
        context: AuthContext,
        input: crate::server::account_leave::AccountLeaveInput,
    ) -> Result<
        oneshot::Receiver<Result<crate::server::account_leave::AccountLeaveOutcome, AuthError>>,
        WriterError,
    > {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::AccountLeave {
                context,
                input,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_duty_create(
        &self,
        context: AuthContext,
        input: DutyInput,
    ) -> Result<oneshot::Receiver<Result<DutyOutcome, AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::DutyCreate {
                context,
                input,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_lifecycle_preview(
        &self,
        context: AuthContext,
        input: crate::server::lifecycle::PreviewInput,
        prepared: Option<crate::server::lifecycle::PreparedLifecyclePreview>,
    ) -> Result<
        oneshot::Receiver<Result<crate::server::lifecycle::PreviewOutcome, AuthError>>,
        WriterError,
    > {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::LifecyclePreview {
                context,
                input,
                prepared,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_retention_preview(
        &self,
        context: AuthContext,
        input: crate::server::retention::HistoryPreviewInput,
        prepared: Option<crate::server::retention::PreparedPreview>,
    ) -> Result<oneshot::Receiver<Result<serde_json::Value, AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::RetentionPreview {
                context,
                input,
                prepared,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_policy_change(
        &self,
        context: AuthContext,
        input: crate::server::retention::PolicyInput,
    ) -> Result<
        oneshot::Receiver<Result<crate::server::retention::PolicyOutcome, AuthError>>,
        WriterError,
    > {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::PolicyChange {
                context,
                input,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_policy_run(
        &self,
        channel_id: String,
        prepared: Option<crate::server::retention::PreparedPolicyRun>,
    ) -> Result<
        oneshot::Receiver<Result<crate::server::retention::PolicyRunOutcome, AuthError>>,
        WriterError,
    > {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::PolicyRun {
                channel_id,
                prepared,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_lifecycle_archive(
        &self,
        context: AuthContext,
        input: crate::server::lifecycle::LifecycleInput,
    ) -> Result<
        oneshot::Receiver<Result<crate::server::lifecycle::ArchiveOutcome, AuthError>>,
        WriterError,
    > {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::LifecycleArchive {
                context,
                input,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_lifecycle_restore(
        &self,
        context: AuthContext,
        input: crate::server::lifecycle::LifecycleInput,
    ) -> Result<
        oneshot::Receiver<Result<crate::server::lifecycle::RestoreOutcome, AuthError>>,
        WriterError,
    > {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::LifecycleRestore {
                context,
                input,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_purge_approve(
        &self,
        context: AuthContext,
        input: crate::server::purge::PurgeApproveInput,
    ) -> Result<
        oneshot::Receiver<Result<crate::server::purge::PurgeApproveOutcome, AuthError>>,
        WriterError,
    > {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::PurgeApprove {
                context,
                input,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_purge_request(
        &self,
        context: AuthContext,
        input: crate::server::lifecycle::LifecycleInput,
    ) -> Result<
        oneshot::Receiver<Result<crate::server::purge::PurgeRequestOutcome, AuthError>>,
        WriterError,
    > {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::PurgeRequest {
                context,
                input,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_purge_step(
        &self,
        job_id: String,
    ) -> Result<
        oneshot::Receiver<Result<crate::server::purge::PurgeStepAction, AuthError>>,
        WriterError,
    > {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(&self.sender, WriteRequest::PurgeStep { job_id, reply })?;
        Ok(receiver)
    }

    pub fn try_purge_drain_clear(
        &self,
        job_id: String,
    ) -> Result<oneshot::Receiver<Result<(), AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::PurgeDrainClear { job_id, reply },
        )?;
        Ok(receiver)
    }

    pub fn try_purge_drain_wait(
        &self,
        job_id: String,
        waiting_on: String,
        held_backups: i64,
        held_backup_latest: Option<String>,
        open_streams: i64,
    ) -> Result<oneshot::Receiver<Result<(), AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::PurgeDrainWait {
                job_id,
                waiting_on,
                held_backups,
                held_backup_latest,
                open_streams,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_purge_files_done(
        &self,
        job_id: String,
        report: crate::server::purge::PurgeFileReport,
    ) -> Result<oneshot::Receiver<Result<(), AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::PurgeFilesDone {
                job_id,
                report,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_purge_scan_done(
        &self,
        job_id: String,
        report: crate::server::purge::PurgeScanReport,
    ) -> Result<oneshot::Receiver<Result<(), AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::PurgeScanDone {
                job_id,
                report,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_purge_fail(
        &self,
        job_id: String,
        error_class: String,
        report: serde_json::Value,
    ) -> Result<oneshot::Receiver<Result<(), AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::PurgeFail {
                job_id,
                error_class,
                report,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_trim_request(
        &self,
        context: AuthContext,
        input: crate::server::retention::TrimRequest,
        prepared: Option<crate::server::retention::PreparedTrim>,
    ) -> Result<
        oneshot::Receiver<Result<crate::server::retention::TrimOutcome, AuthError>>,
        WriterError,
    > {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::TrimRequest {
                context,
                input,
                prepared,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_trim_cancel(
        &self,
        context: AuthContext,
        input: crate::server::retention::TrimCancelInput,
    ) -> Result<
        oneshot::Receiver<Result<crate::server::retention::TrimCancelOutcome, AuthError>>,
        WriterError,
    > {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::TrimCancel {
                context,
                input,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_trim_step(
        &self,
        job_id: String,
    ) -> Result<
        oneshot::Receiver<Result<crate::server::retention::TrimStepAction, AuthError>>,
        WriterError,
    > {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(&self.sender, WriteRequest::TrimStep { job_id, reply })?;
        Ok(receiver)
    }

    pub fn try_trim_files_done(
        &self,
        job_id: String,
        report: crate::server::retention::TrimFileReport,
    ) -> Result<oneshot::Receiver<Result<(), AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::TrimFilesDone {
                job_id,
                report,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_trim_scan_done(
        &self,
        job_id: String,
        report: crate::server::retention::TrimScanReport,
    ) -> Result<oneshot::Receiver<Result<(), AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::TrimScanDone {
                job_id,
                report,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_trim_fail(
        &self,
        job_id: String,
        error_class: String,
        report: serde_json::Value,
    ) -> Result<oneshot::Receiver<Result<(), AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::TrimFail {
                job_id,
                error_class,
                report,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_coordinator_override(
        &self,
        context: AuthContext,
        input: OverrideInput,
    ) -> Result<oneshot::Receiver<Result<OverrideOutcome, AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::CoordinatorOverride {
                context,
                input,
                reply,
            },
        )?;
        Ok(receiver)
    }

    pub fn try_mark_notices_delivered(
        &self,
        context: AuthContext,
        channel_id: String,
        event_ids: Vec<String>,
    ) -> Result<oneshot::Receiver<Result<u64, AuthError>>, WriterError> {
        if !self.is_up() {
            return Err(WriterError::WriterDown);
        }
        let (reply, receiver) = oneshot::channel();
        send_request(
            &self.sender,
            WriteRequest::MarkNoticesDelivered {
                context,
                channel_id,
                event_ids,
                reply,
            },
        )?;
        Ok(receiver)
    }
}

#[allow(dead_code)] // Append routes arrive in F-020 onward; unit tests exercise this.
fn send_request(
    sender: &SyncSender<WriteRequest>,
    request: WriteRequest,
) -> Result<(), WriterError> {
    match sender.try_send(request) {
        Ok(()) => Ok(()),
        Err(TrySendError::Full(_)) => Err(WriterError::QueueFull),
        Err(TrySendError::Disconnected(_)) => Err(WriterError::WriterDown),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::test_support;
    use std::collections::HashSet;

    fn start_writer(connection: Connection) -> Writer {
        Writer::start(
            connection,
            WRITER_QUEUE_CAPACITY,
            Arc::new(AtomicBool::new(false)),
            Arc::new(test_support::FixedClock::at(0)),
            crate::server::config::LifecycleConfig::default(),
            None,
        )
        .expect("writer")
    }

    #[test]
    fn writer_pragmas_are_set() {
        let (_directory, path, _connection) = test_support::temp_database();
        let connection = open_writer(&path).expect("writer");
        let journal_mode: String = connection
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .expect("journal mode");
        assert_eq!(journal_mode.to_lowercase(), "wal");
        let foreign_keys: i64 = connection
            .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
            .expect("foreign keys");
        assert_eq!(foreign_keys, 1);
        let busy_timeout: i64 = connection
            .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
            .expect("busy timeout");
        assert_eq!(busy_timeout, BUSY_TIMEOUT.as_millis() as i64);
        let synchronous: i64 = connection
            .query_row("PRAGMA synchronous", [], |row| row.get(0))
            .expect("synchronous");
        assert_eq!(synchronous, 2);
    }

    #[test]
    fn readers_are_read_only() {
        let (_directory, path, _connection) = test_support::temp_database();
        let reader = open_reader(&path).expect("reader");
        let query_only: i64 = reader
            .query_row("PRAGMA query_only", [], |row| row.get(0))
            .expect("query only");
        assert_eq!(query_only, 1);
        let write = reader.execute(
            "INSERT INTO organisations (org_id, name, created_at) VALUES (?1, 'x', 'x')",
            [uuid::Uuid::new_v4().to_string()],
        );
        assert!(write.is_err(), "reader must not write");
    }

    #[test]
    fn a_reader_sees_committed_events_after_the_writer_commits() {
        let (_directory, path, connection) = test_support::temp_database();
        let channel = test_support::fixture_channel(&connection);
        let writer = start_writer(connection);

        let receiver = writer
            .try_append(channel.clone(), "status".to_owned(), "{}".to_owned(), None)
            .expect("queued");
        let event = receiver.blocking_recv().expect("reply").expect("appended");
        assert_eq!(event.seq, 1);

        let reader = open_reader(&path).expect("reader");
        let count: i64 = reader
            .query_row(
                "SELECT count(*) FROM events WHERE channel_id = ?1",
                [&channel],
                |row| row.get(0),
            )
            .expect("count");
        assert_eq!(count, 1);

        writer.shutdown(Duration::from_secs(5)).expect("shutdown");
    }

    #[test]
    fn concurrent_appends_are_serialised_without_gaps() {
        let (_directory, path, connection) = test_support::temp_database();
        let channel = test_support::fixture_channel(&connection);
        let writer = Arc::new(start_writer(connection));

        let mut handles = Vec::new();
        for _ in 0..8 {
            let writer = Arc::clone(&writer);
            let channel = channel.clone();
            handles.push(thread::spawn(move || {
                for _ in 0..25 {
                    let receiver = writer
                        .try_append(channel.clone(), "race".to_owned(), "{}".to_owned(), None)
                        .expect("queued");
                    receiver.blocking_recv().expect("reply").expect("appended");
                }
            }));
        }
        for handle in handles {
            handle.join().expect("thread");
        }

        let writer = Arc::into_inner(writer).expect("sole owner");
        writer.shutdown(Duration::from_secs(5)).expect("shutdown");

        let connection = open_reader(&path).expect("reader");
        let count: i64 = connection
            .query_row(
                "SELECT count(*) FROM events WHERE channel_id = ?1",
                [&channel],
                |row| row.get(0),
            )
            .expect("count");
        assert_eq!(count, 200);
        let sequences: Vec<i64> = {
            let mut statement = connection
                .prepare("SELECT seq FROM events WHERE channel_id = ?1 ORDER BY seq")
                .expect("prepare");
            statement
                .query_map([&channel], |row| row.get(0))
                .expect("query")
                .collect::<Result<_, _>>()
                .expect("collect")
        };
        assert_eq!(sequences, (1..=200).collect::<Vec<_>>());
        let head: i64 = connection
            .query_row(
                "SELECT head_seq FROM channels WHERE channel_id = ?1",
                [&channel],
                |row| row.get(0),
            )
            .expect("head");
        assert_eq!(head, 200);

        let ids: HashSet<String> = {
            let mut statement = connection
                .prepare("SELECT event_id FROM events WHERE channel_id = ?1")
                .expect("prepare");
            statement
                .query_map([&channel], |row| row.get(0))
                .expect("query")
                .collect::<Result<_, _>>()
                .expect("collect")
        };
        assert_eq!(ids.len(), 200);
    }

    #[test]
    fn a_full_queue_maps_to_a_retryable_error() {
        let (sender, receiver) = sync_channel::<WriteRequest>(1);
        send_request(&sender, WriteRequest::Shutdown).expect("first request fits");
        let error = send_request(&sender, WriteRequest::Shutdown).expect_err("queue is full");
        assert_eq!(error, WriterError::QueueFull);
        assert!(error.retryable());
        assert_eq!(error.code(), "queue_full");
        drop(receiver);

        let error = send_request(&sender, WriteRequest::Shutdown).expect_err("disconnected");
        assert_eq!(error, WriterError::WriterDown);
    }

    #[test]
    fn shutdown_checkpoints_the_wal_and_preserves_events() {
        let (_directory, path, connection) = test_support::temp_database();
        let channel = test_support::fixture_channel(&connection);
        let up = Arc::new(AtomicBool::new(false));
        let writer = Writer::start(
            connection,
            WRITER_QUEUE_CAPACITY,
            Arc::clone(&up),
            Arc::new(test_support::FixedClock::at(0)),
            crate::server::config::LifecycleConfig::default(),
            None,
        )
        .expect("writer");
        for _ in 0..3 {
            let receiver = writer
                .try_append(channel.clone(), "status".to_owned(), "{}".to_owned(), None)
                .expect("queued");
            receiver.blocking_recv().expect("reply").expect("appended");
        }
        assert!(up.load(Ordering::SeqCst));
        writer.shutdown(Duration::from_secs(5)).expect("shutdown");
        assert!(!up.load(Ordering::SeqCst), "writer is down after shutdown");

        let wal = path.with_extension("sqlite3-wal");
        if let Ok(metadata) = std::fs::metadata(&wal) {
            assert_eq!(metadata.len(), 0, "checkpoint truncated the WAL");
        }

        let connection = open_writer(&path).expect("reopen");
        assert_eq!(test_support::event_count(&connection, &channel), 3);
        assert_eq!(test_support::head(&connection, &channel), 3);
    }

    #[test]
    fn a_reader_is_used_again_until_the_server_stops() {
        let (_directory, path, _connection) = test_support::temp_database();
        let readers = Readers::new(&path);
        let kept = |readers: &Readers| readers.idle().as_ref().map(Vec::len);
        {
            let first = readers.get().expect("reader");
            let _second = readers.get().expect("a second one meanwhile");
            assert!(first.execute("CREATE TABLE nope (id INTEGER)", []).is_err());
        }
        assert_eq!(kept(&readers), Some(2));
        let borrowed = readers.get().expect("reader");
        assert_eq!(kept(&readers), Some(1), "an idle one was taken");
        readers.close();
        drop(borrowed);
        assert_eq!(kept(&readers), None, "nothing stays open");
    }

    /// A fault in one job ends the thread. The server hears of it and ends too.
    #[tokio::test]
    async fn a_writer_that_ends_by_itself_is_noticed() {
        let (_directory, _path, connection) = test_support::temp_database();
        let up = Arc::new(AtomicBool::new(false));
        let writer = Writer::start(
            connection,
            WRITER_QUEUE_CAPACITY,
            Arc::clone(&up),
            Arc::new(test_support::FixedClock::at(0)),
            crate::server::config::LifecycleConfig::default(),
            None,
        )
        .expect("writer");
        let wait = Duration::from_millis(50);
        assert!(tokio::time::timeout(wait, writer.ended()).await.is_err());
        let client = writer.client();
        let job = client.run(|_, _| -> Result<(), AuthError> { panic!("synthetic") });
        assert!(matches!(job.await, Err(WriterError::WriterDown)));
        tokio::time::timeout(Duration::from_secs(5), writer.ended())
            .await
            .expect("it is told");
    }
}
