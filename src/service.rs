//! Foreground local service and bounded JSON version 1 native IPC.
//!
//! One process owns a private state directory. It takes a file lock before
//! opening the journal or replacing a stale endpoint. Unix clients verify the
//! peer UID and Windows clients verify the peer user SID before exchanging
//! content. The same dispatch serves every platform.

use crate::attachments;
use crate::bindings;
use crate::client::credential::{
    CredentialError, CredentialStore, KeyringStore, StoreStatus, credential_ref,
};
use crate::client::http::{AuthHttp, RemoteApi, UreqAuthHttp, UreqRemoteApi};
use crate::client::ws::{MAX_FETCHES_PER_TICK, StreamClient, TungsteniteStreamClient};
use crate::client::{self, ClientError};
use crate::domain::{self, Envelope, ErrorBody};
use crate::file_io::{ChunkResult, CopyResult, FileFailure, FileOps, FilePool, RealFs, SourceInfo};
use crate::ipc::{self, Connection, JOURNAL_FILE, PROTOCOL_VERSION, REQUEST_LIMIT, RESPONSE_LIMIT};
use crate::journal::Journal;
use crate::lifecycle::{Lifecycle, LifecycleError, Preferences};
use crate::messages;
use crate::profiles::{self, ProfileRow, ProfileRuntime, RuntimeProfile};
use crate::retention;
use crate::session::{self, Grant, Sessions};
use crate::snapshot;
use crate::spool::{self, Spool};
use crate::supervisor::{self, SupervisorError};
use crate::sync::{self, SyncRuntime};
use crate::workers::{
    AttachmentRef, DownloadOutcome, PublishRequest, QueueOutcome, QueueReconcileEntry,
    ReconcileOutcome, ReplayOutcome, SESSION_HEARTBEAT, WORKER_POLL, WORKER_RESULT_TIMEOUT,
    WorkerEvent, WorkerFailure, WorkerIdentity, WorkerOutcome, WorkerRegistry, WorkerReport,
    WorkerRequest, WorkerStatus,
};
use rusqlite::OptionalExtension;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};
use uuid::Uuid;

#[derive(Debug)]
#[cfg_attr(not(unix), allow(dead_code))]
pub enum ServiceError {
    Io(io::Error),
    Journal(crate::journal::JournalError),
    AlreadyRunning,
    #[allow(dead_code)] // Constructed on unsupported platforms.
    UnsupportedPlatform,
    InvalidStateDir(String),
    Lifecycle(LifecycleError),
    Supervisor(SupervisorError),
    Unavailable,
    PeerRejected,
    /// The client stopped waiting for a command the daemon defers to a profile
    /// worker. The worker may still finish the remote operation.
    ClientTimeout(String),
    Protocol(String),
}

impl fmt::Display for ServiceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "local service I/O error: {error}"),
            Self::Journal(error) => write!(formatter, "journal error: {error}"),
            Self::AlreadyRunning => {
                write!(formatter, "another service owns this state directory")
            }
            Self::UnsupportedPlatform => {
                write!(
                    formatter,
                    "local service IPC is not supported on this platform yet"
                )
            }
            Self::InvalidStateDir(message) => {
                write!(formatter, "invalid service state directory: {message}")
            }
            Self::Lifecycle(error) => write!(formatter, "local service lifecycle error: {error}"),
            Self::Supervisor(error) => write!(formatter, "local service install error: {error}"),
            Self::Unavailable => write!(formatter, "the local service is not running"),
            Self::PeerRejected => write!(formatter, "the local peer is not the current user"),
            Self::ClientTimeout(command) => write!(
                formatter,
                "the local service did not answer {command} before the remote timeout"
            ),
            Self::Protocol(message) => write!(formatter, "protocol error: {message}"),
        }
    }
}

impl std::error::Error for ServiceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Journal(error) => Some(error),
            Self::Lifecycle(error) => Some(error),
            Self::Supervisor(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for ServiceError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<ipc::Error> for ServiceError {
    fn from(error: ipc::Error) -> Self {
        match error {
            ipc::Error::Io(error) => Self::Io(error),
            ipc::Error::InvalidState(message) => Self::InvalidStateDir(message),
            ipc::Error::AlreadyRunning => Self::AlreadyRunning,
            ipc::Error::Unavailable => Self::Unavailable,
            ipc::Error::PeerRejected => Self::PeerRejected,
            ipc::Error::Disconnected => Self::Io(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "the local client disconnected",
            )),
        }
    }
}

impl From<crate::journal::JournalError> for ServiceError {
    fn from(error: crate::journal::JournalError) -> Self {
        Self::Journal(error)
    }
}

impl From<rusqlite::Error> for ServiceError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Journal(crate::journal::JournalError::from(error))
    }
}

impl From<LifecycleError> for ServiceError {
    fn from(error: LifecycleError) -> Self {
        Self::Lifecycle(error)
    }
}

impl From<SupervisorError> for ServiceError {
    fn from(error: SupervisorError) -> Self {
        Self::Supervisor(error)
    }
}

/// Resolve the per-user state directory or an absolute POSTQUAY_HOME override.
pub fn state_dir() -> Result<PathBuf, ServiceError> {
    if let Some(home) = std::env::var_os("POSTQUAY_HOME") {
        let path = PathBuf::from(home);
        if !path.is_absolute() {
            return Err(ServiceError::InvalidStateDir(
                "POSTQUAY_HOME must be an absolute path".into(),
            ));
        }
        return Ok(path);
    }

    #[cfg(target_os = "macos")]
    {
        let home = home_dir()?;
        Ok(home.join("Library/Application Support/Postquay"))
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(state) = std::env::var_os("XDG_STATE_HOME") {
            let state = PathBuf::from(state);
            if !state.is_absolute() {
                return Err(ServiceError::InvalidStateDir(
                    "XDG_STATE_HOME must be an absolute path".into(),
                ));
            }
            Ok(state.join("postquay"))
        } else {
            let home = home_dir()?;
            Ok(home.join(".local/state/postquay"))
        }
    }

    #[cfg(windows)]
    {
        let local = std::env::var_os("LOCALAPPDATA")
            .ok_or_else(|| ServiceError::InvalidStateDir("LOCALAPPDATA is not set".into()))?;
        let local = PathBuf::from(local);
        if !local.is_absolute() {
            return Err(ServiceError::InvalidStateDir(
                "LOCALAPPDATA must be an absolute path".into(),
            ));
        }
        Ok(local.join("Postquay"))
    }

    #[cfg(not(any(unix, windows)))]
    {
        Err(ServiceError::UnsupportedPlatform)
    }
}

#[cfg(unix)]
fn home_dir() -> Result<PathBuf, ServiceError> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| ServiceError::InvalidStateDir("HOME is not set".into()))?;
    if !home.is_absolute() {
        return Err(ServiceError::InvalidStateDir(
            "HOME must be an absolute path".into(),
        ));
    }
    Ok(home)
}

/// Explicit start. Clears a durable manual stop before taking the service
/// lock and running in the foreground.
pub fn start() -> Result<(), ServiceError> {
    run_foreground(true)
}

/// Login supervisor entry point. A durable manual stop is honoured by exiting
/// successfully without opening the journal or endpoint.
pub fn run() -> Result<(), ServiceError> {
    run_foreground(false)
}

fn run_foreground(explicit_start: bool) -> Result<(), ServiceError> {
    let path = state_dir()?;
    let state = match ipc::ensure_state_dir(&path, true)? {
        Some(path) => path,
        None => unreachable!("start always creates the state directory"),
    };
    let _lock = ipc::acquire_lock(&state)?;
    let lifecycle = Lifecycle::load(&state)?;

    if !explicit_start && lifecycle.preferences().manual_stop {
        print_skipped(&state, lifecycle.preferences())?;
        return Ok(());
    }

    let store: Arc<dyn CredentialStore> = Arc::new(KeyringStore);
    let auth_http: Arc<dyn AuthHttp> = Arc::new(UreqAuthHttp);
    let remote: Arc<dyn RemoteApi> = Arc::new(UreqRemoteApi);
    let stream: Arc<dyn StreamClient> = Arc::new(TungsteniteStreamClient::new());
    run_daemon(
        state,
        lifecycle,
        explicit_start,
        store,
        auth_http,
        remote,
        stream,
        DaemonTuning::default(),
        true,
    )
}

/// Process-local daemon tuning. Production uses the documented intervals and
/// the real filesystem; tests inject a smaller poll scale, a fault filesystem or
/// a shorter sweep grace instead of an environment variable (ruling R1).
#[derive(Clone)]
struct DaemonTuning {
    poll_scale: f64,
    sweep_grace: Duration,
    files: Arc<dyn FileOps>,
}

impl Default for DaemonTuning {
    fn default() -> Self {
        Self {
            poll_scale: 1.0,
            sweep_grace: spool::DEFAULT_SWEEP_GRACE,
            files: Arc::new(RealFs),
        }
    }
}

/// The foreground daemon. Remote network I/O runs on one worker thread per
/// signed-in profile; this thread only reads requests, writes the journal and
/// persists the observed profile state. Tests inject the credential store, the
/// remote API, the stream client and the poll scale and run the same loop.
#[allow(clippy::too_many_arguments)] // The injected dependencies are explicit.
fn run_daemon(
    state: PathBuf,
    mut lifecycle: Lifecycle,
    explicit_start: bool,
    store: Arc<dyn CredentialStore>,
    auth_http: Arc<dyn AuthHttp>,
    remote: Arc<dyn RemoteApi>,
    stream: Arc<dyn StreamClient>,
    tuning: DaemonTuning,
    announce: bool,
) -> Result<(), ServiceError> {
    let journal_path = state.join(JOURNAL_FILE);
    ipc::refuse_reparse(&journal_path, "journal file")?;
    let mut journal = Journal::open(&journal_path)?;
    let schema_version = journal.schema_version()?;
    let spool = Spool::open(&state)
        .map_err(|error| ServiceError::InvalidStateDir(format!("spool directory: {error}")))?;
    let files = std::sync::Arc::new(FilePool::start(
        crate::file_io::FILE_THREADS,
        crate::file_io::FILE_QUEUE,
        tuning.files.clone(),
    )?);
    // A crash mid-copy leaves a temp file and a pending row; a crash after the
    // rename but before the commit leaves a staged row with no reference. The
    // sweep removes both before any request is served.
    let _ = spool::sweep(
        journal.connection(),
        &files,
        tuning.files.as_ref(),
        &spool,
        tuning.sweep_grace,
    );
    // An interrupted hydration never claims `verified`: every `hydrating` row
    // returns to `remote` before any request is served, and unreferenced cache
    // temp files are removed. A retry starts a fresh temp file.
    let _ = attachments::reconcile_hydrations(journal.connection());
    let _ = attachments::prepare_cache(&state);
    for path in attachments::cache_temp_files(&state).unwrap_or_default() {
        files.remove(&path);
    }
    // F-045: a local trim that stopped between its row commit and the file
    // deletion leaves unreferenced cache files. The sweep removes them before
    // any request is served.
    for path in attachments::orphan_cache_files(journal.connection(), &state).unwrap_or_default() {
        files.remove(&path);
    }
    let mut profiles =
        ProfileRuntime::restore(journal.connection_mut(), store.as_ref(), SystemTime::now())
            .map_err(|error| {
                ServiceError::Protocol(format!("profile restore failed: {}", error.code()))
            })?;
    let (event_tx, event_rx) = mpsc::channel::<WorkerEvent>();
    let mut workers = WorkerRegistry::new(
        store.clone(),
        auth_http,
        remote,
        stream,
        files.clone(),
        event_tx,
    );
    // Start one worker per signed-in profile. A paused profile keeps its
    // channels paused and gets no worker until it signs in again.
    for profile in profiles.profiles() {
        if profile.status == profiles::REAUTH_REQUIRED || profile.status == profiles::LOCKED {
            continue;
        }
        workers.ensure(WorkerIdentity::from_runtime(profile), None);
    }

    let (connection_tx, connection_rx) = mpsc::channel::<Connection>();
    let accept = AcceptLoop::start(state.clone(), connection_tx)?;
    if explicit_start && let Err(error) = lifecycle.set_manual_stop(false) {
        accept.stop(&state);
        return Err(error.into());
    }
    if announce && let Err(error) = print_ready(schema_version, &state, lifecycle.preferences()) {
        accept.stop(&state);
        return Err(error);
    }

    let mut sessions = Sessions::default();
    let mut preflight: HashMap<String, Preflight> = HashMap::new();
    let mut pending: Vec<PendingRemote> = Vec::new();
    // F-038: an in-memory coordination cache. It is never persisted, so a
    // restart leaves every channel `stale` until the operator fetches again.
    let mut coordination = snapshot::CoordinationCache::default();
    // Reconcile only after readiness, on the workers. Replaying a provisioning
    // row or refreshing connection status never delays the ready line, and a
    // worker panic or authentication failure pauses only its own profile.
    if let Ok(rows) = profiles::list(journal.connection()) {
        for row in rows {
            if row.desired_state != profiles::SIGNED_IN {
                continue;
            }
            let paused = profiles
                .by_id(&row.profile_id)
                .map(|entry| entry.status.clone())
                .is_some_and(|status| {
                    status == profiles::REAUTH_REQUIRED || status == profiles::LOCKED
                });
            if paused {
                continue;
            }
            if let Some(deferred) = background_reconcile(&journal, &row, &mut workers) {
                pending.push(PendingRemote {
                    deferred,
                    connection: None,
                    deadline: Instant::now() + WORKER_RESULT_TIMEOUT,
                });
            }
        }
    }

    let mut sync_runtime = SyncRuntime {
        poll_scale: tuning.poll_scale,
        ..SyncRuntime::default()
    };
    // Every running channel and every channel with pending rows owes a
    // tombstone probe before any replay on this start (F-042, S7-R8).
    mark_purge_checks(&journal, &mut sync_runtime);
    // Promote interrupted effect intents before any new claim can repeat the
    // external action. Then renew every lease the daemon still believes active;
    // a failed renewal marks it locally instead of reviving it.
    let _ = crate::claims::mark_interrupted_uncertain(journal.connection());
    for deferred in background_lease_renewals(&journal, &profiles, &mut workers) {
        pending.push(PendingRemote {
            deferred,
            connection: None,
            deadline: Instant::now() + WORKER_RESULT_TIMEOUT,
        });
    }
    for deferred in background_effect_reports(&journal, &profiles, &mut workers) {
        pending.push(PendingRemote {
            deferred,
            connection: None,
            deadline: Instant::now() + WORKER_RESULT_TIMEOUT,
        });
    }
    // Expire consented rows that passed their deadline before any replay, then
    // reconcile queued and uncertain rows once the ready line is out. This is
    // bounded per profile and never delays startup.
    let _ = messages::expire_queued(journal.connection());
    if let Ok(profiles_with_queue) = messages::profiles_with_queue(journal.connection()) {
        sync_runtime.reconcile_due.extend(profiles_with_queue);
    }
    for deferred in background_purge_checks(
        &journal,
        &profiles,
        &mut workers,
        &mut sync_runtime,
        MAX_PENDING_REMOTE.saturating_sub(pending.len()),
    ) {
        pending.push(PendingRemote {
            deferred,
            connection: None,
            deadline: Instant::now() + WORKER_RESULT_TIMEOUT,
        });
    }
    for deferred in background_retirement_checks(
        &journal,
        &profiles,
        &mut workers,
        &mut sync_runtime,
        MAX_PENDING_REMOTE.saturating_sub(pending.len()),
    ) {
        pending.push(PendingRemote {
            deferred,
            connection: None,
            deadline: Instant::now() + WORKER_RESULT_TIMEOUT,
        });
    }
    for deferred in background_queue_reconcile(
        &mut journal,
        &profiles,
        &mut workers,
        &mut sync_runtime,
        MAX_PENDING_REMOTE.saturating_sub(pending.len()),
    ) {
        pending.push(PendingRemote {
            deferred,
            connection: None,
            deadline: Instant::now() + WORKER_RESULT_TIMEOUT,
        });
    }
    // A running remote channel catches up as soon as the daemon is ready; the
    // same helper runs on the 30 s tick and after a reconnect.
    for deferred in background_sync(
        &journal,
        &profiles,
        &mut workers,
        &mut sync_runtime,
        MAX_PENDING_REMOTE.saturating_sub(pending.len()),
    ) {
        pending.push(PendingRemote {
            deferred,
            connection: None,
            deadline: Instant::now() + WORKER_RESULT_TIMEOUT,
        });
    }

    // Run every due owner-approved local policy once at start (F-048). A
    // missed slot runs once and never once per slot.
    let _ = run_local_policy_due_at(&mut journal, &files, SystemTime::now());
    // F-051: keep the newest 500 wake records per binding and drop anything
    // older than 30 days before serving.
    let _ = crate::wake::sweep(journal.connection());
    // One dedicated supervisor thread owns every fixed launcher spawn.
    let wake_supervisor = crate::wake::WakeSupervisor::start();

    let result = daemon_loop(
        &mut journal,
        &mut lifecycle,
        &mut sessions,
        store.as_ref(),
        &mut profiles,
        &mut workers,
        &mut preflight,
        &accept,
        &connection_rx,
        &mut pending,
        &mut sync_runtime,
        &event_rx,
        &files,
        &spool,
        &mut coordination,
        &wake_supervisor,
    );
    drop(wake_supervisor);
    accept.stop(&state);
    workers.stop_all();
    result
}

/// The number of deferred remote commands one service holds. It bounds the
/// connections and worker replies a single local user can pin at once.
const MAX_PENDING_REMOTE: usize = 64;

/// Bound the attachment commands one local user can pin. Each one holds a
/// connection while its file jobs run on the bounded pool.
const MAX_PENDING_ATTACHMENTS: usize = 16;

/// The client chunk size: the server's 1 MiB PATCH limit (S5-R1).
const CLIENT_CHUNK_BYTES: u64 = 1024 * 1024;
/// A short pause before retrying a resume after a broken link.
const WORKER_RETRY_BACKOFF: Duration = Duration::from_millis(250);

/// One accepted local connection waiting for a profile worker. The connection
/// is answered when the worker report arrives, so the accept loop never blocks
/// on a remote call.
struct PendingRemote {
    deferred: DeferredRemote,
    connection: Option<Connection>,
    deadline: Instant,
}

#[allow(clippy::too_many_arguments)] // The injected daemon state is explicit.
fn daemon_loop(
    journal: &mut Journal,
    lifecycle: &mut Lifecycle,
    sessions: &mut Sessions,
    store: &dyn CredentialStore,
    profiles: &mut ProfileRuntime,
    workers: &mut WorkerRegistry,
    preflight: &mut HashMap<String, Preflight>,
    accept: &AcceptLoop,
    connection_rx: &Receiver<Connection>,
    pending: &mut Vec<PendingRemote>,
    sync_runtime: &mut SyncRuntime,
    events: &Receiver<WorkerEvent>,
    files: &FilePool,
    spool_dir: &Spool,
    coordination: &mut snapshot::CoordinationCache,
    wake: &crate::wake::WakeSupervisor,
) -> Result<(), ServiceError> {
    let mut last_heartbeat = Instant::now();
    let mut last_policy_tick = Instant::now();
    let mut last_wake_tick = Instant::now();
    let mut pending_attachments: Vec<PendingAttach> = Vec::new();
    let mut pending_uploads: Vec<PendingUpload> = Vec::new();
    let mut pending_hydrations: Vec<PendingHydration> = Vec::new();
    let mut pending_waits: Vec<PendingWait> = Vec::new();
    loop {
        // F-051: apply supervisor reports here. The supervisor never opens the
        // journal; this thread alone writes the wake outcome.
        while let Some(report) = wake.try_report() {
            crate::wake::apply_report(journal.connection(), &report);
        }
        // Hints and stream state changes are process-local; the service thread
        // remains the only journal writer and schedules the fetch here.
        drain_worker_events(journal, profiles, workers, events, sync_runtime);
        // Attachment staging: the file pool copies while this thread answers
        // other requests. The short reservation and commit transactions run
        // here; no transaction is held across the copy.
        let mut attach_index = 0;
        while attach_index < pending_attachments.len() {
            let done = pending_attachments[attach_index]
                .poll(journal, files, spool_dir, sessions, lifecycle);
            if done {
                let entry = pending_attachments.remove(attach_index);
                if let Some(mut connection) = entry.connection
                    && let Some(outcome) = entry.outcome
                {
                    let _ = connection.send(limit_response(outcome).to_string().as_bytes());
                    let _ = connection.flush();
                }
                if let Some(upload) = entry.upload {
                    pending_uploads.push(*upload);
                }
            } else if !pending_attachments[attach_index].timed_out
                && Instant::now() >= pending_attachments[attach_index].deadline
            {
                pending_attachments[attach_index].timed_out = true;
                if let Some(mut connection) = pending_attachments[attach_index].connection.take() {
                    let error = ErrorBody::new(
                        "remote_unavailable",
                        true,
                        "The attachment send did not answer in time and may still finish staging; check `agent receipt OPERATION_ID`.",
                    );
                    let envelope =
                        failure(pending_attachments[attach_index].request_id.clone(), error);
                    let _ = connection.send(limit_response(envelope).to_string().as_bytes());
                    let _ = connection.flush();
                }
            } else {
                attach_index += 1;
            }
        }
        // Remote uploads: one chunk job at a time per entry, resumed after a
        // broken link or restart while the profile is signed in (S5-R2).
        let mut upload_index = 0;
        while upload_index < pending_uploads.len() {
            let done = pending_uploads[upload_index].poll(
                journal, profiles, workers, sessions, lifecycle, files, spool_dir,
            );
            if done {
                pending_uploads.remove(upload_index);
            } else {
                upload_index += 1;
            }
        }
        let upload_slots = MAX_PENDING_ATTACHMENTS.saturating_sub(pending_uploads.len());
        resume_uploads(journal, profiles, &mut pending_uploads, upload_slots);
        release_expired_uploads(journal, files, spool_dir);

        // Explicit hydrations: the worker streams the network and the file pool
        // writes and verifies the cache. The service only settles the row.
        let mut hydration_index = 0;
        while hydration_index < pending_hydrations.len() {
            let done = pending_hydrations[hydration_index].poll(journal, files);
            if done {
                let entry = pending_hydrations.remove(hydration_index);
                if let Some(mut connection) = entry.connection
                    && let Some(outcome) = entry.outcome
                {
                    let _ = connection.send(limit_response(outcome).to_string().as_bytes());
                    let _ = connection.flush();
                }
            } else if !pending_hydrations[hydration_index].timed_out
                && Instant::now() >= pending_hydrations[hydration_index].deadline
            {
                pending_hydrations[hydration_index].timed_out = true;
                pending_hydrations[hydration_index].fail_download(
                    journal,
                    files,
                    "download_failed",
                );
                if let Some(mut connection) = pending_hydrations[hydration_index].connection.take()
                    && let Some(outcome) = pending_hydrations[hydration_index].outcome.take()
                {
                    let _ = connection.send(limit_response(outcome).to_string().as_bytes());
                    let _ = connection.flush();
                }
            } else {
                hydration_index += 1;
            }
        }

        // Bounded waits (F-049): recheck the live session, channel state and
        // the caller's addressed head on every pass while the accept loop keeps
        // serving. A stop, revoke or expiry answers its documented error.
        let mut wait_index = 0;
        while wait_index < pending_waits.len() {
            match pending_waits[wait_index].poll(journal, sessions) {
                WaitPoll::Done(envelope) => {
                    let entry = pending_waits.remove(wait_index);
                    if let Some(mut connection) = entry.connection {
                        let _ = connection.send(limit_response(envelope).to_string().as_bytes());
                        let _ = connection.flush();
                    }
                }
                WaitPoll::Pending => wait_index += 1,
            }
        }

        // The accepting thread is the only place that can fail to accept. If
        // it died, stop instead of serving forever without new clients.
        if let Some(error) = accept.take_failure() {
            return Err(error.into());
        }
        let mut index = 0;
        while index < pending.len() {
            if pending[index].deferred.poll() {
                let entry = pending.remove(index);
                let envelope = resolve_deferred(
                    entry.deferred,
                    journal,
                    profiles,
                    workers,
                    store,
                    sync_runtime,
                    coordination,
                    files,
                    lifecycle.preferences().paused,
                    Some(wake),
                );
                if let Some(mut connection) = entry.connection {
                    let _ = connection.send(limit_response(envelope).to_string().as_bytes());
                    let _ = connection.flush();
                }
            } else if Instant::now() >= pending[index].deadline {
                let entry = pending.remove(index);
                match &entry.deferred.kind {
                    DeferredKind::Sync { channel_id, .. } => {
                        // A timed-out catch-up job releases the single-flight
                        // slot; the next tick retries from the persisted cursor.
                        sync_runtime.finish(channel_id);
                    }
                    DeferredKind::Tombstone { channel_id, .. } => {
                        // A timed-out probe is inconclusive; keep it due.
                        sync_runtime.finish_purge_probe(channel_id);
                        sync_runtime.purge_due.insert(channel_id.clone());
                    }
                    DeferredKind::Retirements { channel_id, .. } => {
                        // A timed-out feed fetch is inconclusive; replay and
                        // ingest stay gated until it answers (F-047).
                        sync_runtime.finish_retirement_fetch(channel_id);
                        sync_runtime.schedule_retirement_retry(
                            channel_id,
                            std::time::Duration::from_secs(30),
                        );
                    }
                    _ => {}
                }
                if let Some(mut connection) = entry.connection {
                    let error = remote_timeout(&entry.deferred.kind);
                    let envelope = failure(entry.deferred.request_id.clone(), error);
                    let _ = connection.send(limit_response(envelope).to_string().as_bytes());
                    let _ = connection.flush();
                }
            } else {
                index += 1;
            }
        }

        // Continue a channel that has another page or whose refusal backoff
        // has expired, without waiting for the 30 s baseline tick.
        for deferred in follow_up_sync(
            journal,
            profiles,
            workers,
            sync_runtime,
            MAX_PENDING_REMOTE.saturating_sub(pending.len()),
        ) {
            pending.push(PendingRemote {
                deferred,
                connection: None,
                deadline: Instant::now() + WORKER_RESULT_TIMEOUT,
            });
        }

        // Probe purges before any replay. It runs on the worker so the accept
        // loop keeps serving.
        for deferred in background_purge_checks(
            journal,
            profiles,
            workers,
            sync_runtime,
            MAX_PENDING_REMOTE.saturating_sub(pending.len()),
        ) {
            pending.push(PendingRemote {
                deferred,
                connection: None,
                deadline: Instant::now() + WORKER_RESULT_TIMEOUT,
            });
        }

        // Apply the retirement feed after the tombstone probe and before any
        // replay or ingest (F-047).
        for deferred in background_retirement_checks(
            journal,
            profiles,
            workers,
            sync_runtime,
            MAX_PENDING_REMOTE.saturating_sub(pending.len()),
        ) {
            pending.push(PendingRemote {
                deferred,
                connection: None,
                deadline: Instant::now() + WORKER_RESULT_TIMEOUT,
            });
        }

        // Reconcile queued and uncertain rows for profiles due a pass. It runs
        // on the worker so the accept loop keeps serving.
        for deferred in background_queue_reconcile(
            journal,
            profiles,
            workers,
            sync_runtime,
            MAX_PENDING_REMOTE.saturating_sub(pending.len()),
        ) {
            pending.push(PendingRemote {
                deferred,
                connection: None,
                deadline: Instant::now() + WORKER_RESULT_TIMEOUT,
            });
        }

        if last_heartbeat.elapsed() >= SESSION_HEARTBEAT {
            last_heartbeat = Instant::now();
            for deferred in background_heartbeats(journal, profiles, workers) {
                if pending.len() < MAX_PENDING_REMOTE {
                    pending.push(PendingRemote {
                        deferred,
                        connection: None,
                        deadline: Instant::now() + WORKER_RESULT_TIMEOUT,
                    });
                }
            }
        }

        // A local retention policy runs at start and hourly (F-048). The
        // scheduler uses the journal only and never contacts the server.
        if last_policy_tick.elapsed()
            >= Duration::from_secs(crate::retention::LOCAL_POLICY_INTERVAL_SECONDS)
        {
            last_policy_tick = Instant::now();
            let _ = run_local_policy_due_at(journal, files, SystemTime::now());
        }
        if last_wake_tick.elapsed() >= Duration::from_secs(3600) {
            last_wake_tick = Instant::now();
            let _ = crate::wake::sweep(journal.connection());
        }

        // Ask each profile with running channels to open its hint socket once.
        start_streams(journal, workers, sync_runtime);
        for deferred in poll_sync(
            journal,
            profiles,
            workers,
            sync_runtime,
            MAX_PENDING_REMOTE.saturating_sub(pending.len()),
        ) {
            pending.push(PendingRemote {
                deferred,
                connection: None,
                deadline: Instant::now() + WORKER_RESULT_TIMEOUT,
            });
        }

        match connection_rx.recv_timeout(WORKER_POLL) {
            Ok(mut connection) => {
                let result = handle_connection(
                    &mut connection,
                    journal,
                    lifecycle,
                    sessions,
                    store,
                    profiles,
                    workers,
                    preflight,
                    sync_runtime,
                    files,
                    spool_dir,
                    coordination,
                    Some(wake),
                );
                match result {
                    DispatchResult::Reply(envelope, stop) => {
                        let _ = connection.send(limit_response(envelope).to_string().as_bytes());
                        let _ = connection.flush();
                        if stop {
                            break;
                        }
                    }
                    DispatchResult::Deferred(deferred) => {
                        if pending.len() >= MAX_PENDING_REMOTE {
                            // Bound the deferred work one local user can pin.
                            let envelope = failure(deferred.request_id.clone(), service_busy());
                            let _ =
                                connection.send(limit_response(envelope).to_string().as_bytes());
                            let _ = connection.flush();
                        } else {
                            pending.push(PendingRemote {
                                deferred: *deferred,
                                connection: Some(connection),
                                deadline: Instant::now() + WORKER_RESULT_TIMEOUT,
                            });
                        }
                    }
                    DispatchResult::DeferredAttach(attach) => {
                        if pending_attachments.len() >= MAX_PENDING_ATTACHMENTS {
                            let envelope = failure(attach.request_id.clone(), service_busy());
                            let _ =
                                connection.send(limit_response(envelope).to_string().as_bytes());
                            let _ = connection.flush();
                        } else {
                            let mut attach = *attach;
                            attach.connection = Some(connection);
                            pending_attachments.push(attach);
                        }
                    }
                    DispatchResult::DeferredHydration(hydration) => {
                        if pending_hydrations.len() >= MAX_PENDING_ATTACHMENTS {
                            let envelope = failure(hydration.request_id.clone(), service_busy());
                            let _ =
                                connection.send(limit_response(envelope).to_string().as_bytes());
                            let _ = connection.flush();
                        } else {
                            let mut hydration = *hydration;
                            hydration.connection = Some(connection);
                            pending_hydrations.push(hydration);
                        }
                    }
                    DispatchResult::DeferredWait(wait) => {
                        if pending_waits.len() >= crate::contract::MAX_PENDING_WAITS {
                            let envelope = failure(wait.request_id.clone(), service_busy());
                            let _ =
                                connection.send(limit_response(envelope).to_string().as_bytes());
                            let _ = connection.flush();
                        } else {
                            let mut wait = *wait;
                            wait.connection = Some(connection);
                            pending_waits.push(wait);
                        }
                    }
                    DispatchResult::ReplyThenBackground(envelope, stop, background) => {
                        let _ = connection.send(limit_response(envelope).to_string().as_bytes());
                        let _ = connection.flush();
                        for deferred in background {
                            if pending.len() < MAX_PENDING_REMOTE {
                                pending.push(PendingRemote {
                                    deferred,
                                    connection: None,
                                    deadline: Instant::now() + WORKER_RESULT_TIMEOUT,
                                });
                            }
                        }
                        if stop {
                            break;
                        }
                    }
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    Ok(())
}

/// The accepting thread only binds, verifies peers and forwards connections.
/// The service thread owns the journal and answers every request.
struct AcceptLoop {
    handle: thread::JoinHandle<()>,
    shutdown: Arc<AtomicBool>,
    error: Arc<Mutex<Option<ipc::Error>>>,
}

impl AcceptLoop {
    fn start(state: PathBuf, connections: mpsc::Sender<Connection>) -> Result<Self, ServiceError> {
        let (ready_tx, ready_rx) = mpsc::channel();
        let shutdown = Arc::new(AtomicBool::new(false));
        let error = Arc::new(Mutex::new(None));
        let thread_shutdown = Arc::clone(&shutdown);
        let thread_error = Arc::clone(&error);
        let handle = thread::Builder::new()
            .name("postquay-ipc-accept".into())
            .spawn(move || {
                let mut listener = match ipc::bind(&state) {
                    Ok(listener) => {
                        let _ = ready_tx.send(Ok(()));
                        listener
                    }
                    Err(error) => {
                        let _ = ready_tx.send(Err(error));
                        return;
                    }
                };
                loop {
                    if thread_shutdown.load(Ordering::SeqCst) {
                        break;
                    }
                    match listener.accept() {
                        Ok(connection) => {
                            if connections.send(connection).is_err() {
                                break;
                            }
                        }
                        Err(ipc::Error::PeerRejected | ipc::Error::Disconnected) => continue,
                        Err(error) => {
                            *thread_error
                                .lock()
                                .unwrap_or_else(|poison| poison.into_inner()) = Some(error);
                            break;
                        }
                    }
                }
                listener.close();
            })
            .map_err(|_| ServiceError::Protocol("could not start the IPC accept thread".into()))?;
        match ready_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                let _ = handle.join();
                return Err(error.into());
            }
            Err(_) => {
                let _ = handle.join();
                return Err(ServiceError::Protocol(
                    "the IPC listener stopped during start".into(),
                ));
            }
        }
        Ok(Self {
            handle,
            shutdown,
            error,
        })
    }

    /// Take a fatal accept error recorded by the accepting thread.
    fn take_failure(&self) -> Option<ipc::Error> {
        self.error
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take()
    }

    /// Stop the accepting thread and remove the endpoint. A self-connect wakes
    /// a blocked accept so the thread observes the shutdown flag.
    fn stop(self, state: &Path) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = ipc::connect(state);
        let _ = self.handle.join();
        let _ = self
            .error
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take();
    }
}

pub fn status() -> Result<Value, ServiceError> {
    request_with("status", json!({}), true)
}

pub fn state() -> Result<Value, ServiceError> {
    match request_with("state", json!({}), false) {
        Ok(value) => Ok(value),
        Err(ServiceError::Unavailable) => stopped_state_value(),
        Err(error) => Err(error),
    }
}

pub fn stop() -> Result<Value, ServiceError> {
    match request_with("stop", json!({}), false) {
        Ok(value) => Ok(value),
        Err(ServiceError::Unavailable) => offline_manual_stop(),
        Err(error) => Err(error),
    }
}

pub fn pause() -> Result<Value, ServiceError> {
    set_paused(true)
}

pub fn resume() -> Result<Value, ServiceError> {
    set_paused(false)
}

pub fn install_at_login() -> Result<Value, ServiceError> {
    let state = state_dir()?;
    let installation = supervisor::install(&state)?;
    Ok(Envelope::success(
        domain::request_id(),
        json!({"service": "local"}),
        json!({
            "installed_at_login": true,
            "changed": installation.changed,
            "unit_path": installation.unit_path.display().to_string(),
            "wants_path": installation.wants_path.display().to_string(),
        }),
    )
    .to_json())
}

pub fn uninstall_at_login() -> Result<Value, ServiceError> {
    let removal = supervisor::uninstall()?;
    Ok(Envelope::success(
        domain::request_id(),
        json!({"service": "local"}),
        json!({
            "installed_at_login": false,
            "changed": removal.changed,
            "unit_path": removal.unit_path.display().to_string(),
            "wants_path": removal.wants_path.display().to_string(),
        }),
    )
    .to_json())
}

pub fn channel_create(name: &str, agent: &str) -> Result<Value, ServiceError> {
    request_with(
        "channel_create",
        json!({"channel": name, "agent": agent}),
        false,
    )
}

pub fn channel_create_remote(
    name: &str,
    profile: &str,
    agent: &str,
    team_open: bool,
) -> Result<Value, ServiceError> {
    request_with(
        "channel_create_remote",
        json!({
            "channel": name,
            "profile": profile,
            "agent": agent,
            "team_open": team_open,
        }),
        false,
    )
}

pub fn channel_join_preview(profile: &str, invitation: &str) -> Result<Value, ServiceError> {
    request_with(
        "channel_join_preview",
        json!({"profile": profile, "invitation": invitation}),
        false,
    )
}

pub fn channel_join(profile: &str, invitation: &str) -> Result<Value, ServiceError> {
    request_with(
        "channel_join",
        json!({"profile": profile, "invitation": invitation}),
        false,
    )
}

/// Preview the caller's own departure from a remote channel (F-037). The
/// daemon merges the local held-draft and spool counts into the response.
pub fn channel_leave_preview(
    profile: &str,
    channel: &str,
    successor: Option<&str>,
) -> Result<Value, ServiceError> {
    let mut fields = Map::new();
    fields.insert("profile".into(), json!(profile));
    fields.insert("channel".into(), json!(channel));
    if let Some(successor) = successor {
        fields.insert("successor_agent_id".into(), json!(successor));
    }
    request_with("channel_leave_preview", Value::Object(fields), false)
}

/// Apply a departure preview. The resolved proposal, when the preview named
/// one, is passed back so the server can re-bind the same transfer scope.
pub fn channel_leave(
    profile: &str,
    channel: &str,
    preview_id: &str,
    proposal_id: Option<&str>,
) -> Result<Value, ServiceError> {
    let mut fields = Map::new();
    fields.insert("profile".into(), json!(profile));
    fields.insert("channel".into(), json!(channel));
    fields.insert("preview_id".into(), json!(preview_id));
    if let Some(proposal_id) = proposal_id {
        fields.insert("proposal_id".into(), json!(proposal_id));
    }
    request_with("channel_leave", Value::Object(fields), false)
}

pub fn channel_list() -> Result<Value, ServiceError> {
    request_with("channel_list", json!({}), false)
}

/// Leave the caller's account from one remote channel (F-039). The account and
/// device come from the profile; the command is deferred under the worker
/// budget.
pub fn channel_account_leave(
    profile: &str,
    channel: &str,
    transfer_admin_to: Option<&str>,
) -> Result<Value, ServiceError> {
    let mut fields = Map::new();
    fields.insert("profile".into(), json!(profile));
    fields.insert("channel".into(), json!(channel));
    if let Some(transfer) = transfer_admin_to {
        fields.insert("transfer_admin_to".into(), json!(transfer));
    }
    request_with("channel_account_leave", Value::Object(fields), false)
}

pub fn channel_lifecycle_preview(
    profile: &str,
    channel: &str,
    action: &str,
) -> Result<Value, ServiceError> {
    let mut fields = Map::new();
    fields.insert("profile".into(), json!(profile));
    fields.insert("channel".into(), json!(channel));
    fields.insert("action".into(), json!(action));
    request_with("channel_lifecycle_preview", Value::Object(fields), false)
}

/// Preview retention eligibility (F-044). The local scope keeps the 2 s local
/// budget and never contacts the server; the server scope joins the deferred
/// worker budget.
pub fn history_preview(
    profile: Option<&str>,
    channel: &str,
    scope: &str,
    before: Option<&str>,
    older_than_seconds: Option<u64>,
    attachments_only: bool,
) -> Result<Value, ServiceError> {
    let mut fields = Map::new();
    fields.insert("channel".into(), json!(channel));
    fields.insert("scope".into(), json!(scope));
    if let Some(profile) = profile {
        fields.insert("profile".into(), json!(profile));
    }
    if let Some(before) = before {
        fields.insert("before".into(), json!(before));
    }
    if let Some(seconds) = older_than_seconds {
        fields.insert("older_than_seconds".into(), json!(seconds));
    }
    if attachments_only {
        fields.insert("attachments_only".into(), json!(true));
    }
    let path = state_dir()?;
    let timeout = if scope == "local" {
        ipc::IO_TIMEOUT
    } else {
        ipc::DEFERRED_READ_TIMEOUT
    };
    request_at_with(
        &path,
        "history_preview",
        Value::Object(fields),
        false,
        timeout,
    )
}

/// Apply one unexpired local preview (F-045). It is a local command: no worker
/// request is made, so it keeps the 2 s budget and works offline.
pub fn history_apply(preview_id: &str) -> Result<Value, ServiceError> {
    request_with(
        "history_apply",
        serde_json::json!({"preview_id": preview_id}),
        false,
    )
}

/// Rehydrate one evicted thread from the server (F-045). The worker fetches
/// bounded filtered event pages; the daemon writes one transaction.
pub fn history_retrieve(
    profile: Option<&str>,
    channel: &str,
    thread: &str,
) -> Result<Value, ServiceError> {
    let mut fields = Map::new();
    fields.insert("channel".into(), json!(channel));
    fields.insert("thread".into(), json!(thread));
    if let Some(profile) = profile {
        fields.insert("profile".into(), json!(profile));
    }
    let path = state_dir()?;
    request_at_with(
        &path,
        "history_retrieve",
        Value::Object(fields),
        false,
        ipc::DEFERRED_READ_TIMEOUT,
    )
}

/// Request one authorised server history trim (F-046). The worker submits the
/// trim route with a freshly generated operation ID.
pub fn history_trim(
    profile: &str,
    channel: &str,
    preview_id: &str,
    confirm: &str,
) -> Result<Value, ServiceError> {
    let mut fields = Map::new();
    fields.insert("profile".into(), json!(profile));
    fields.insert("channel".into(), json!(channel));
    fields.insert("preview_id".into(), json!(preview_id));
    fields.insert("confirm".into(), json!(confirm));
    request_with("history_trim", Value::Object(fields), false)
}

/// Cancel one trim job (F-046). It is a server mutation and requires a signed-in
/// profile; the server enforces admin and a fresh sign-in.
pub fn history_cancel(profile: Option<&str>, job_id: &str) -> Result<Value, ServiceError> {
    let mut fields = Map::new();
    if let Some(profile) = profile {
        fields.insert("profile".into(), json!(profile));
    }
    fields.insert("job_id".into(), json!(job_id));
    request_with("history_cancel", Value::Object(fields), false)
}

/// Enable, update or disable one retention policy (F-048). A local policy keeps
/// the 2 s local budget; a server policy joins the deferred worker budget.
#[allow(clippy::too_many_arguments)]
pub fn history_policy(
    profile: Option<&str>,
    channel: &str,
    scope: &str,
    enabled: Option<bool>,
    older_than_seconds: Option<u64>,
    interval_seconds: Option<u64>,
    max_batch_threads: Option<i64>,
    max_batch_bytes: Option<i64>,
    expires_in_seconds: Option<i64>,
    confirm: Option<&str>,
    action: Option<&str>,
) -> Result<Value, ServiceError> {
    let mut fields = Map::new();
    fields.insert("channel".into(), json!(channel));
    fields.insert("scope".into(), json!(scope));
    if let Some(profile) = profile {
        fields.insert("profile".into(), json!(profile));
    }
    if let Some(enabled) = enabled {
        fields.insert("enabled".into(), json!(enabled));
    }
    if let Some(seconds) = older_than_seconds {
        fields.insert("older_than_seconds".into(), json!(seconds));
    }
    if let Some(seconds) = interval_seconds {
        fields.insert("interval_seconds".into(), json!(seconds));
    }
    if let Some(threads) = max_batch_threads {
        fields.insert("max_batch_threads".into(), json!(threads));
    }
    if let Some(bytes) = max_batch_bytes {
        fields.insert("max_batch_bytes".into(), json!(bytes));
    }
    if let Some(seconds) = expires_in_seconds {
        fields.insert("expires_in_seconds".into(), json!(seconds));
    }
    if let Some(confirm) = confirm {
        fields.insert("confirm".into(), json!(confirm));
    }
    if let Some(action) = action {
        fields.insert("action".into(), json!(action));
    }
    let path = state_dir()?;
    let timeout = if scope == "local" {
        ipc::IO_TIMEOUT
    } else {
        ipc::DEFERRED_READ_TIMEOUT
    };
    request_at_with(
        &path,
        "history_policy",
        Value::Object(fields),
        false,
        timeout,
    )
}

/// Read one retention policy and its on-demand estimate (F-048). A profile
/// selects the server policy; without one the local policy is read.
pub fn history_policy_status(profile: Option<&str>, channel: &str) -> Result<Value, ServiceError> {
    let mut fields = Map::new();
    fields.insert("channel".into(), json!(channel));
    if let Some(profile) = profile {
        fields.insert("profile".into(), json!(profile));
    }
    let path = state_dir()?;
    let timeout = if profile.is_some() {
        ipc::DEFERRED_READ_TIMEOUT
    } else {
        ipc::IO_TIMEOUT
    };
    request_at_with(
        &path,
        "history_policy_status",
        Value::Object(fields),
        false,
        timeout,
    )
}

/// Read the opt-in wake state per binding (F-051). It is a local read with the
/// 2 s budget and never returns a launcher path, body, subject or label.
pub fn wake_status(
    binding: Option<&str>,
    channel: Option<&str>,
    profile: Option<&str>,
) -> Result<Value, ServiceError> {
    let mut fields = Map::new();
    if let Some(binding) = binding {
        fields.insert("binding".into(), json!(binding));
    }
    if let Some(channel) = channel {
        fields.insert("channel".into(), json!(channel));
    }
    if let Some(profile) = profile {
        fields.insert("profile".into(), json!(profile));
    }
    request_with("wake_status", Value::Object(fields), false)
}

/// Enable, update or disable one binding's host automation (F-051).
#[allow(clippy::too_many_arguments)] // The fixed launcher and bounds are explicit.
pub fn wake_configure(
    binding: &str,
    enable: bool,
    disable: bool,
    host: Option<&str>,
    launcher: Option<&str>,
    launcher_args: &[String],
    coalesce_seconds: Option<i64>,
    rate_limit_per_hour: Option<i64>,
    max_runtime_seconds: Option<i64>,
    confirmed: bool,
) -> Result<Value, ServiceError> {
    let mut fields = Map::new();
    fields.insert("binding".into(), json!(binding));
    fields.insert("enable".into(), json!(enable));
    fields.insert("disable".into(), json!(disable));
    fields.insert("confirmed".into(), json!(confirmed));
    if let Some(host) = host {
        fields.insert("host".into(), json!(host));
    }
    if let Some(launcher) = launcher {
        fields.insert("launcher".into(), json!(launcher));
    }
    if !launcher_args.is_empty() {
        fields.insert("launcher_args".into(), json!(launcher_args));
    }
    if let Some(coalesce) = coalesce_seconds {
        fields.insert("coalesce".into(), json!(coalesce));
    }
    if let Some(rate_limit) = rate_limit_per_hour {
        fields.insert("rate_limit".into(), json!(rate_limit));
    }
    if let Some(max_runtime) = max_runtime_seconds {
        fields.insert("max_runtime".into(), json!(max_runtime));
    }
    request_with("wake_configure", Value::Object(fields), false)
}

pub fn channel_archive(
    profile: &str,
    channel: &str,
    ticket: &str,
    confirm: &str,
) -> Result<Value, ServiceError> {
    let mut fields = Map::new();
    fields.insert("profile".into(), json!(profile));
    fields.insert("channel".into(), json!(channel));
    fields.insert("ticket".into(), json!(ticket));
    fields.insert("confirm".into(), json!(confirm));
    request_with("channel_archive", Value::Object(fields), false)
}

pub fn channel_restore(
    profile: &str,
    channel: &str,
    ticket: &str,
    confirm: &str,
) -> Result<Value, ServiceError> {
    let mut fields = Map::new();
    fields.insert("profile".into(), json!(profile));
    fields.insert("channel".into(), json!(channel));
    fields.insert("ticket".into(), json!(ticket));
    fields.insert("confirm".into(), json!(confirm));
    request_with("channel_restore", Value::Object(fields), false)
}

pub fn channel_status(profile: &str, channel: &str) -> Result<Value, ServiceError> {
    let mut fields = Map::new();
    fields.insert("profile".into(), json!(profile));
    fields.insert("channel".into(), json!(channel));
    request_with("channel_status", Value::Object(fields), false)
}

/// Detach one remote channel locally (F-039/F-043). It is a local command: no
/// worker request or server call is submitted, and the reply is the journal
/// result.
pub fn channel_detach(
    profile: &str,
    channel: &str,
    keep_held: bool,
    discard_pending: bool,
    export: Option<&str>,
    remove_cache: bool,
) -> Result<Value, ServiceError> {
    let mut fields = Map::new();
    fields.insert("profile".into(), json!(profile));
    fields.insert("channel".into(), json!(channel));
    fields.insert("keep_held".into(), json!(keep_held));
    fields.insert("discard_pending".into(), json!(discard_pending));
    fields.insert("remove_cache".into(), json!(remove_cache));
    if let Some(export) = export {
        fields.insert("export".into(), json!(export));
    }
    request_with("channel_detach", Value::Object(fields), false)
}

/// Re-bind one detached remote channel locally (F-039/F-043). It leaves the
/// channel stopped and never contacts the server.
pub fn channel_reattach(
    profile: &str,
    channel: &str,
    root: Option<&str>,
    agent: Option<&str>,
) -> Result<Value, ServiceError> {
    let mut fields = Map::new();
    fields.insert("profile".into(), json!(profile));
    fields.insert("channel".into(), json!(channel));
    if let Some(root) = root {
        fields.insert("root".into(), json!(root));
    }
    if let Some(agent) = agent {
        fields.insert("agent".into(), json!(agent));
    }
    request_with("channel_reattach", Value::Object(fields), false)
}

/// Request one purge job with the preview ticket and exact phrase (F-043). The
/// daemon generates the operation ID so a lost response can be settled.
pub fn channel_purge(
    profile: &str,
    channel: &str,
    ticket: &str,
    confirm: &str,
) -> Result<Value, ServiceError> {
    let mut fields = Map::new();
    fields.insert("profile".into(), json!(profile));
    fields.insert("channel".into(), json!(channel));
    fields.insert("ticket".into(), json!(ticket));
    fields.insert("confirm".into(), json!(confirm));
    request_with("channel_purge", Value::Object(fields), false)
}

/// Approve one purge ticket as a second distinct human administrator (F-043).
pub fn channel_purge_approve(
    profile: &str,
    channel: &str,
    ticket: &str,
) -> Result<Value, ServiceError> {
    let mut fields = Map::new();
    fields.insert("profile".into(), json!(profile));
    fields.insert("channel".into(), json!(channel));
    fields.insert("ticket".into(), json!(ticket));
    request_with("channel_purge_approve", Value::Object(fields), false)
}

pub fn job_status(profile: Option<&str>, job_id: &str) -> Result<Value, ServiceError> {
    let mut fields = Map::new();
    if let Some(profile) = profile {
        fields.insert("profile".into(), json!(profile));
    }
    fields.insert("job_id".into(), json!(job_id));
    request_with("job_status", Value::Object(fields), false)
}

pub fn sync_status(profile: Option<&str>, channel: Option<&str>) -> Result<Value, ServiceError> {
    let mut fields = Map::new();
    if let Some(profile) = profile {
        fields.insert("profile".into(), json!(profile));
    }
    if let Some(channel) = channel {
        fields.insert("channel".into(), json!(channel));
    }
    request_with("sync_status", Value::Object(fields), false)
}

pub fn sync_repair(channel: &str, profile: Option<&str>) -> Result<Value, ServiceError> {
    let mut fields = Map::new();
    fields.insert("channel".into(), json!(channel));
    if let Some(profile) = profile {
        fields.insert("profile".into(), json!(profile));
    }
    request_with("sync_repair", Value::Object(fields), false)
}

pub fn roster(profile: Option<&str>, channel: Option<&str>) -> Result<Value, ServiceError> {
    let mut fields = Map::new();
    if let Some(profile) = profile {
        fields.insert("profile".into(), json!(profile));
    }
    if let Some(channel) = channel {
        fields.insert("channel".into(), json!(channel));
    }
    // A remote roster is fetched by the profile worker; local channels keep
    // the journal-only view.
    if profile.is_some() && channel.is_some() {
        return request_with("roster_remote", Value::Object(fields), false);
    }
    request_with("roster", Value::Object(fields), false)
}

pub fn queue_list(channel: Option<&str>, profile: Option<&str>) -> Result<Value, ServiceError> {
    let mut fields = Map::new();
    if let Some(channel) = channel {
        fields.insert("channel".into(), json!(channel));
    }
    if let Some(profile) = profile {
        fields.insert("profile".into(), json!(profile));
    }
    request_with("queue_list", Value::Object(fields), false)
}

pub fn queue_discard(operation_id: &str) -> Result<Value, ServiceError> {
    request_with(
        "queue_discard",
        json!({"operation_id": operation_id}),
        false,
    )
}

pub fn queue_resubmit(operation_id: &str) -> Result<Value, ServiceError> {
    request_with(
        "queue_resubmit",
        json!({"operation_id": operation_id}),
        false,
    )
}

pub fn device_set_label(profile: &str, label: &str) -> Result<Value, ServiceError> {
    request_with(
        "device_set_label",
        json!({"profile": profile, "label": label}),
        false,
    )
}

pub fn agent_rename(
    profile: &str,
    channel: &str,
    agent_id: &str,
    name: &str,
    operation_id: &str,
) -> Result<Value, ServiceError> {
    request_with(
        "agent_rename",
        json!({
            "profile": profile,
            "channel": channel,
            "agent_id": agent_id,
            "name": name,
            "operation_id": operation_id,
        }),
        false,
    )
}

pub fn agent_assign(
    profile: &str,
    channel: &str,
    agent_id: &str,
    account_id: &str,
    operation_id: &str,
) -> Result<Value, ServiceError> {
    request_with(
        "agent_assign",
        json!({
            "profile": profile,
            "channel": channel,
            "agent_id": agent_id,
            "account_id": account_id,
            "operation_id": operation_id,
        }),
        false,
    )
}

pub fn profile_list(all: bool) -> Result<Value, ServiceError> {
    request_with("profile_list", json!({"all": all}), false)
}

pub fn channel_start(name: &str, profile: Option<&str>) -> Result<Value, ServiceError> {
    let mut fields = Map::new();
    fields.insert("channel".into(), json!(name));
    if let Some(profile) = profile {
        fields.insert("profile".into(), json!(profile));
    }
    request_with("channel_start", Value::Object(fields), false)
}

pub fn channel_stop(name: &str, profile: Option<&str>) -> Result<Value, ServiceError> {
    let mut fields = Map::new();
    fields.insert("channel".into(), json!(name));
    if let Some(profile) = profile {
        fields.insert("profile".into(), json!(profile));
    }
    request_with("channel_stop", Value::Object(fields), false)
}

pub fn bind(
    path: &str,
    channel: &str,
    agent: &str,
    profile: Option<&str>,
) -> Result<Value, ServiceError> {
    let mut fields = Map::new();
    fields.insert("path".into(), json!(path));
    fields.insert("channel".into(), json!(channel));
    fields.insert("agent".into(), json!(agent));
    if let Some(profile) = profile {
        fields.insert("profile".into(), json!(profile));
    }
    request_with("bind", Value::Object(fields), false)
}

pub fn session_launch(binding_id: &str, ttl_seconds: u64) -> Result<Value, ServiceError> {
    request_with(
        "session_launch",
        json!({"binding_id": binding_id, "ttl_seconds": ttl_seconds}),
        false,
    )
}

pub fn session_revoke(session_id: &str) -> Result<Value, ServiceError> {
    request_with("session_revoke", json!({"session_id": session_id}), false)
}

pub fn context(session: &str) -> Result<Value, ServiceError> {
    request_with("context", json!({"session": session}), false)
}

pub fn send(fields: Value) -> Result<Value, ServiceError> {
    request_with("send", fields, false)
}

pub fn reply(fields: Value) -> Result<Value, ServiceError> {
    request_with("reply", fields, false)
}

pub fn resolve(fields: Value) -> Result<Value, ServiceError> {
    request_with("resolve", fields, false)
}

pub fn inbox(
    session: &str,
    open: bool,
    limit: usize,
    cursor: Option<&str>,
) -> Result<Value, ServiceError> {
    let mut fields = json!({"session": session, "open": open, "limit": limit});
    if let Some(cursor) = cursor {
        fields["cursor"] = json!(cursor);
    }
    request_with("inbox", fields, false)
}

/// One bounded `wait` (F-049). The client budget is the requested timeout plus
/// a small slack, so the daemon can answer a timeout before the socket closes.
pub fn wait(
    session: &str,
    timeout_seconds: u64,
    after_seq: Option<i64>,
) -> Result<Value, ServiceError> {
    let mut fields = json!({"session": session, "timeout_seconds": timeout_seconds});
    if let Some(after_seq) = after_seq {
        fields["after_seq"] = json!(after_seq);
    }
    let path = state_dir()?;
    let budget = Duration::from_secs(timeout_seconds + crate::contract::WAIT_BUDGET_SLACK_SECONDS);
    request_at_with(&path, "wait", fields, false, budget)
}

pub fn thread(session: &str, thread_id: &str) -> Result<Value, ServiceError> {
    request_with(
        "thread",
        json!({"session": session, "thread_id": thread_id}),
        false,
    )
}

pub fn receipt(session: &str, operation_id: &str) -> Result<Value, ServiceError> {
    request_with(
        "receipt",
        json!({"session": session, "operation_id": operation_id}),
        false,
    )
}

pub fn claim(session: &str, fields: Value) -> Result<Value, ServiceError> {
    let mut fields = fields.as_object().cloned().unwrap_or_default();
    fields.insert("session".into(), json!(session));
    request_with("claim", Value::Object(fields), false)
}

pub fn renew(session: &str, fields: Value) -> Result<Value, ServiceError> {
    let mut fields = fields.as_object().cloned().unwrap_or_default();
    fields.insert("session".into(), json!(session));
    request_with("renew", Value::Object(fields), false)
}

pub fn release(session: &str, fields: Value) -> Result<Value, ServiceError> {
    let mut fields = fields.as_object().cloned().unwrap_or_default();
    fields.insert("session".into(), json!(session));
    request_with("release", Value::Object(fields), false)
}

pub fn effect_record(session: &str, fields: Value) -> Result<Value, ServiceError> {
    let mut fields = fields.as_object().cloned().unwrap_or_default();
    fields.insert("session".into(), json!(session));
    request_with("effect_record", Value::Object(fields), false)
}

pub fn effect_resolve(session: &str, fields: Value) -> Result<Value, ServiceError> {
    let mut fields = fields.as_object().cloned().unwrap_or_default();
    fields.insert("session".into(), json!(session));
    request_with("effect_resolve", Value::Object(fields), false)
}

/// Read the bounded coordination view (F-034). Local channels return
/// `unsupported`; the service never simulates a server role.
pub fn coordination(session: &str) -> Result<Value, ServiceError> {
    request_with("agent_coordination", json!({"session": session}), false)
}

/// Apply one coordinator transition. The worker reads the current revision,
/// lease or receipt and then submits the mutation.
pub fn transition(
    session: &str,
    action: &str,
    event_id: Option<&str>,
) -> Result<Value, ServiceError> {
    let mut fields = json!({"session": session, "action": action});
    if let Some(event_id) = event_id {
        fields["event_id"] = json!(event_id);
    }
    request_with("agent_transition", fields, false)
}

/// Fill a vacant coordinator role by an admin grant.
pub fn coordination_grant(session: &str, target_agent_id: &str) -> Result<Value, ServiceError> {
    request_with(
        "agent_coordination_grant",
        json!({"session": session, "target_agent_id": target_agent_id}),
        false,
    )
}

/// Grant a vacant coordinator role from the operator terminal (F-038).
pub fn coordination_grant_operator(
    profile: &str,
    channel: &str,
    target_agent_id: &str,
) -> Result<Value, ServiceError> {
    request_with(
        "coordination_grant",
        json!({
            "profile": profile,
            "channel": channel,
            "target_agent_id": target_agent_id,
        }),
        false,
    )
}

/// Change the per-channel vacant-role policy.
pub fn coordination_policy(session: &str, self_request: bool) -> Result<Value, ServiceError> {
    request_with(
        "agent_coordination_policy",
        json!({"session": session, "self_request": if self_request { 1 } else { 0 }}),
        false,
    )
}

/// Create one expiring transfer preview (F-035). The worker injects the bound
/// session; the payload carries only the selected scope.
pub fn transition_preview(session: &str, fields: Value) -> Result<Value, ServiceError> {
    let mut fields = fields.as_object().cloned().unwrap_or_default();
    fields.insert("session".into(), json!(session));
    request_with("agent_transition_preview", Value::Object(fields), false)
}

/// Apply one preview (F-035).
pub fn transition_apply(session: &str, fields: Value) -> Result<Value, ServiceError> {
    let mut fields = fields.as_object().cloned().unwrap_or_default();
    fields.insert("session".into(), json!(session));
    request_with("agent_transition_apply", Value::Object(fields), false)
}

/// Read the bounded coordination view for the operator terminal (F-038). The
/// daemon resolves the profile's own agent; no agent session is involved.
pub fn coordination_view(profile: &str, channel: &str) -> Result<Value, ServiceError> {
    request_with(
        "coordination",
        json!({"profile": profile, "channel": channel}),
        false,
    )
}

/// Preview a transfer or proposal action from the operator terminal (F-038).
pub fn transition_preview_operator(
    profile: &str,
    channel: &str,
    fields: Value,
) -> Result<Value, ServiceError> {
    let mut fields = fields.as_object().cloned().unwrap_or_default();
    fields.insert("profile".into(), json!(profile));
    fields.insert("channel".into(), json!(channel));
    request_with("transition_preview", Value::Object(fields), false)
}

/// Apply a transfer or proposal preview from the operator terminal (F-038).
pub fn transition_operator(
    profile: &str,
    channel: &str,
    fields: Value,
) -> Result<Value, ServiceError> {
    let mut fields = fields.as_object().cloned().unwrap_or_default();
    fields.insert("profile".into(), json!(profile));
    fields.insert("channel".into(), json!(channel));
    request_with("transition", Value::Object(fields), false)
}

/// Read the latest transfer or leave receipt from the operator terminal
/// (F-038). It reads the account-keyed mutation receipt as well as a message
/// receipt.
pub fn receipt_operator(
    profile: &str,
    channel: &str,
    operation_id: &str,
) -> Result<Value, ServiceError> {
    request_with(
        "receipt",
        json!({"profile": profile, "channel": channel, "operation_id": operation_id}),
        false,
    )
}

/// Create one named duty (F-035). Operator-only; never available to an agent
/// session.
pub fn coordination_duty_create(
    profile: &str,
    channel: &str,
    name: &str,
    holder_agent_id: Option<&str>,
) -> Result<Value, ServiceError> {
    let mut fields = json!({
        "profile": profile,
        "channel": channel,
        "name": name,
        "operation_id": Uuid::new_v4().to_string(),
    });
    if let Some(holder) = holder_agent_id {
        fields["holder_agent_id"] = json!(holder);
    }
    request_with("coordination_duty_create", fields, false)
}

/// Apply an operator override (F-035). Operator-only; never available to an
/// agent session.
pub fn coordination_override(
    profile: &str,
    channel: &str,
    preview_id: &str,
    reason: &str,
    confirm: &str,
    reconcile_required: bool,
) -> Result<Value, ServiceError> {
    request_with(
        "coordination_override",
        json!({
            "profile": profile,
            "channel": channel,
            "preview_id": preview_id,
            "reason": reason,
            "confirm": confirm,
            "reconcile_required": reconcile_required,
            "operation_id": Uuid::new_v4().to_string(),
        }),
        false,
    )
}

/// Explicit hydration of one remote attachment (F-030). A verified row answers
/// without a network call; a remote or corrupt row starts a download.
pub fn attachment(session: &str, message_id: &str, file_id: i64) -> Result<Value, ServiceError> {
    request_with(
        "attachment",
        json!({"session": session, "message_id": message_id, "file_id": file_id}),
        false,
    )
}

/// Read-only bounded operator snapshot used by the live terminal.
pub fn snapshot() -> Result<Value, ServiceError> {
    request_with("snapshot", json!({}), false)
}

/// Check that a profile name is free and the credential store is usable before
/// any browser or device flow starts.
pub fn login_preflight(profile: &str, origin: &str) -> Result<Value, ServiceError> {
    request_with(
        "login_preflight",
        json!({"profile": profile, "origin": origin}),
        false,
    )
}

/// The metadata and credentials handed to the daemon after a verified exchange.
/// The refresh secret is written to the OS credential store, never to the
/// journal; the access token lives in service memory only.
pub struct LoginCompletion<'a> {
    pub profile: &'a str,
    pub origin: &'a str,
    pub issuer: &'a str,
    pub organisation_id: Option<&'a str>,
    pub organisation_name: Option<&'a str>,
    pub account_id: &'a str,
    pub username: Option<&'a str>,
    pub subject: &'a str,
    pub device_id: &'a str,
    pub hostname_label: &'a str,
    pub refresh_secret: &'a str,
    pub access_token: &'a str,
    pub access_expires_at: &'a str,
}

pub fn login_complete(completion: LoginCompletion<'_>) -> Result<Value, ServiceError> {
    let mut account = Map::new();
    account.insert("account_id".into(), json!(completion.account_id));
    if let Some(username) = completion.username {
        account.insert("username".into(), json!(username));
    }
    account.insert("subject".into(), json!(completion.subject));
    let mut device = Map::new();
    device.insert("device_id".into(), json!(completion.device_id));
    device.insert("hostname_label".into(), json!(completion.hostname_label));
    let mut fields = Map::new();
    fields.insert("profile".into(), json!(completion.profile));
    fields.insert("origin".into(), json!(completion.origin));
    fields.insert("issuer".into(), json!(completion.issuer));
    if let Some(organisation_id) = completion.organisation_id {
        fields.insert("organisation_id".into(), json!(organisation_id));
    }
    if let Some(organisation_name) = completion.organisation_name {
        fields.insert("organisation_name".into(), json!(organisation_name));
    }
    fields.insert("account".into(), Value::Object(account));
    fields.insert("device".into(), Value::Object(device));
    fields.insert("refresh_secret".into(), json!(completion.refresh_secret));
    fields.insert("access_token".into(), json!(completion.access_token));
    fields.insert(
        "access_expires_at".into(),
        json!(completion.access_expires_at),
    );
    request_with("login_complete", Value::Object(fields), false)
}

/// Sign out one profile: revoke the grant, delete the stored secret, drop
/// in-memory state and mark the row `logged_out`.
pub fn profile_logout(profile: &str) -> Result<Value, ServiceError> {
    request_with("profile_logout", json!({"profile": profile}), false)
}

fn installed_at_login() -> bool {
    supervisor::is_installed().unwrap_or(false)
}

fn lifecycle_value(
    request_id: String,
    state: &str,
    preferences: Preferences,
    installed: bool,
) -> Value {
    Envelope::success(
        request_id,
        json!({"service": "local"}),
        lifecycle_value_data(state, preferences, installed),
    )
    .to_json()
}

fn lifecycle_value_data(state: &str, preferences: Preferences, installed: bool) -> Value {
    json!({
        "state": state,
        "paused": preferences.paused,
        "manual_stop": preferences.manual_stop,
        "installed_at_login": installed,
    })
}

fn stopped_state_value() -> Result<Value, ServiceError> {
    let request_id = domain::request_id();
    let path = state_dir()?;
    let state = ipc::ensure_state_dir(&path, false)?;
    let preferences = match state {
        Some(state) => Lifecycle::load(&state)?.preferences(),
        None => Preferences::default(),
    };
    Ok(lifecycle_value(
        request_id,
        "stopped",
        preferences,
        installed_at_login(),
    ))
}

fn offline_manual_stop() -> Result<Value, ServiceError> {
    let request_id = domain::request_id();
    let path = state_dir()?;
    let state = match ipc::ensure_state_dir(&path, true)? {
        Some(state) => state,
        None => unreachable!("stop creates the state directory"),
    };
    match ipc::acquire_lock(&state) {
        Ok(_lock) => {
            let mut lifecycle = Lifecycle::load(&state)?;
            lifecycle.set_manual_stop(true)?;
            Ok(lifecycle_value(
                request_id,
                "stopped",
                lifecycle.preferences(),
                installed_at_login(),
            ))
        }
        Err(ipc::Error::AlreadyRunning) => request_with("stop", json!({}), false),
        Err(error) => Err(error.into()),
    }
}

fn set_paused(paused: bool) -> Result<Value, ServiceError> {
    let command = if paused { "pause" } else { "resume" };
    match request_with(command, json!({}), false) {
        Ok(value) => Ok(value),
        Err(ServiceError::Unavailable) => {
            let request_id = domain::request_id();
            let path = state_dir()?;
            let state = match ipc::ensure_state_dir(&path, true)? {
                Some(state) => state,
                None => unreachable!("pause and resume create the state directory"),
            };
            match ipc::acquire_lock(&state) {
                Ok(_lock) => {
                    let mut lifecycle = Lifecycle::load(&state)?;
                    lifecycle.set_paused(paused)?;
                    Ok(lifecycle_value(
                        request_id,
                        "stopped",
                        lifecycle.preferences(),
                        installed_at_login(),
                    ))
                }
                Err(ipc::Error::AlreadyRunning) => request_with(command, json!({}), false),
                Err(error) => Err(error.into()),
            }
        }
        Err(error) => Err(error),
    }
}

fn print_ready(
    schema_version: i64,
    state: &Path,
    preferences: Preferences,
) -> Result<(), ServiceError> {
    let envelope = Envelope::success(
        domain::request_id(),
        json!({"service": "local"}),
        json!({
            "state": "running",
            "pid": std::process::id(),
            "schema_version": schema_version,
            "state_dir": state.display().to_string(),
            "paused": preferences.paused,
            "manual_stop": preferences.manual_stop,
        }),
    );
    println!("{envelope}");
    io::stdout().flush()?;
    Ok(())
}

fn print_skipped(state: &Path, preferences: Preferences) -> Result<(), ServiceError> {
    let envelope = Envelope::success(
        domain::request_id(),
        json!({"service": "local"}),
        json!({
            "state": "skipped",
            "reason": "manual_stop",
            "state_dir": state.display().to_string(),
            "paused": preferences.paused,
            "manual_stop": preferences.manual_stop,
        }),
    );
    println!("{envelope}");
    io::stdout().flush()?;
    Ok(())
}

/// Commands the daemon answers only after a profile worker finishes. They get
/// the longer client budget; every other command keeps `ipc::IO_TIMEOUT` so a
/// stuck local service still fails fast.
fn client_read_timeout(command: &str) -> Duration {
    match command {
        // F-049: a bounded wait gets its own budget plus a small slack; the
        // caller normally passes an explicit budget for its requested timeout.
        "wait" => Duration::from_secs(
            crate::contract::WAIT_DEFAULT_SECONDS + crate::contract::WAIT_BUDGET_SLACK_SECONDS,
        ),
        "channel_create_remote"
        | "channel_join_preview"
        | "channel_join"
        | "channel_leave_preview"
        | "channel_leave"
        | "channel_account_leave"
        | "channel_lifecycle_preview"
        | "history_preview"
        | "history_retrieve"
        | "history_trim"
        | "history_cancel"
        | "history_policy"
        | "history_policy_status"
        | "channel_archive"
        | "channel_restore"
        | "channel_purge"
        | "channel_purge_approve"
        | "channel_status"
        | "job_status"
        | "channel_list"
        | "profile_logout"
        | "roster_remote"
        | "agent_rename"
        | "agent_assign"
        | "device_set_label"
        | "send"
        | "reply"
        | "resolve"
        | "receipt"
        | "attachment"
        | "claim"
        | "renew"
        | "release"
        | "effect_record"
        | "effect_resolve"
        | "coordination"
        | "coordination_grant"
        | "transition"
        | "transition_preview"
        | "agent_coordination"
        | "agent_transition"
        | "agent_coordination_grant"
        | "agent_coordination_policy"
        | "agent_transition_preview"
        | "agent_transition_apply"
        | "coordination_duty_create"
        | "coordination_override"
        | "queue_resubmit" => ipc::DEFERRED_READ_TIMEOUT,
        _ => ipc::IO_TIMEOUT,
    }
}

fn request_with(command: &str, fields: Value, allow_stopped: bool) -> Result<Value, ServiceError> {
    let path = state_dir()?;
    request_at(&path, command, fields, allow_stopped)
}

/// Send one request to the service at `path` and wait for its response with
/// the budget its command needs.
fn request_at(
    path: &Path,
    command: &str,
    fields: Value,
    allow_stopped: bool,
) -> Result<Value, ServiceError> {
    request_at_with(
        path,
        command,
        fields,
        allow_stopped,
        client_read_timeout(command),
    )
}

fn request_at_with(
    path: &Path,
    command: &str,
    fields: Value,
    allow_stopped: bool,
    read_timeout: Duration,
) -> Result<Value, ServiceError> {
    let request_id = domain::request_id();
    let state = match ipc::ensure_state_dir(path, false)? {
        Some(path) => path,
        None => {
            return if allow_stopped {
                stopped_state_value()
            } else {
                Err(ServiceError::Unavailable)
            };
        }
    };
    let mut connection = match ipc::connect(&state) {
        Ok(connection) => connection,
        Err(ipc::Error::Unavailable) => {
            return if allow_stopped {
                stopped_state_value()
            } else {
                Err(ServiceError::Unavailable)
            };
        }
        Err(error) => return Err(error.into()),
    };
    connection.set_read_timeout(read_timeout)?;

    let mut object = fields
        .as_object()
        .cloned()
        .ok_or_else(|| ServiceError::Protocol("request fields are not an object".into()))?;
    object.insert("version".into(), json!(PROTOCOL_VERSION));
    object.insert("request_id".into(), json!(request_id.clone()));
    object.insert("command".into(), json!(command));
    let request = Value::Object(object);
    let text = request.to_string();
    if text.len() > REQUEST_LIMIT {
        return Err(ServiceError::Protocol("request exceeds size limit".into()));
    }
    connection.send(text.as_bytes())?;
    connection.finish_send()?;

    let buffer = match connection.recv(RESPONSE_LIMIT) {
        Ok(buffer) => buffer,
        // The daemon may still finish this remote operation on its worker, so
        // the CLI reports a background outcome instead of a bare I/O error.
        Err(ipc::Error::Io(error)) if ipc::is_timeout(&error) => {
            return Err(ServiceError::ClientTimeout(command.to_owned()));
        }
        Err(error) => return Err(error.into()),
    };
    // The response has been read; confirm it so the Windows server can
    // disconnect without discarding buffered pipe data.
    let _ = connection.acknowledge();
    let value: Value = serde_json::from_slice(&buffer)
        .map_err(|_| ServiceError::Protocol("response is not valid JSON".into()))?;
    validate_response(&value, &request_id)?;
    Ok(value)
}

fn validate_response(value: &Value, expected_id: &str) -> Result<(), ServiceError> {
    let object = value
        .as_object()
        .ok_or_else(|| ServiceError::Protocol("response is not an object".into()))?;
    if object.get("version").and_then(Value::as_u64) != Some(PROTOCOL_VERSION) {
        return Err(ServiceError::Protocol("response version mismatch".into()));
    }
    if object.get("request_id").and_then(Value::as_str) != Some(expected_id) {
        return Err(ServiceError::Protocol(
            "response request ID mismatch".into(),
        ));
    }
    if !object.contains_key("context") {
        return Err(ServiceError::Protocol("response context is missing".into()));
    }
    match object.get("ok").and_then(Value::as_bool) {
        Some(true) => {
            if !object.get("data").is_some_and(Value::is_object) {
                return Err(ServiceError::Protocol("response data is missing".into()));
            }
            if object.contains_key("error") {
                return Err(ServiceError::Protocol(
                    "success response contains an error".into(),
                ));
            }
        }
        Some(false) => {
            if object.contains_key("data") {
                return Err(ServiceError::Protocol(
                    "failure response contains data".into(),
                ));
            }
            let error = object
                .get("error")
                .and_then(Value::as_object)
                .ok_or_else(|| ServiceError::Protocol("response error is missing".into()))?;
            if !error.get("code").is_some_and(Value::is_string)
                || !error.get("retryable").is_some_and(Value::is_boolean)
                || !error.get("description").is_some_and(Value::is_string)
            {
                return Err(ServiceError::Protocol(
                    "response error shape is invalid".into(),
                ));
            }
        }
        None => return Err(ServiceError::Protocol("response ok is missing".into())),
    }
    Ok(())
}

const PREFLIGHT_TTL: Duration = Duration::from_secs(600);

/// One successful `login_preflight`, keyed by profile name. The daemon only
/// remembers the normalised origin; no secret is held between connections.
#[derive(Debug)]
struct Preflight {
    origin: String,
    created_at: Instant,
}

/// A preflight authorises one completion for the same normalised origin within
/// the bounded window. An expired entry is dropped so it cannot authorise a
/// later login.
fn preflight_allows(
    preflight: &mut HashMap<String, Preflight>,
    profile: &str,
    origin: &str,
) -> bool {
    let now = Instant::now();
    let expired = preflight
        .get(profile)
        .is_some_and(|entry| now.duration_since(entry.created_at) > PREFLIGHT_TTL);
    if expired {
        preflight.remove(profile);
    }
    preflight
        .get(profile)
        .is_some_and(|entry| entry.origin == origin)
}

struct LoginAccount {
    account_id: String,
    username: Option<String>,
    subject: String,
}

struct LoginDevice {
    device_id: String,
    hostname_label: String,
}

/// A remote command handed to a profile worker. The service thread keeps the
/// journal and the client connection; the worker owns the network call.
struct DeferredRemote {
    request_id: String,
    kind: DeferredKind,
    replies: Vec<PendingReply>,
}

struct PendingReply {
    profile_id: String,
    receiver: Receiver<WorkerReport>,
    report: Option<WorkerReport>,
}

enum DeferredKind {
    Create {
        row: ProfileRow,
        channel_id: String,
        channel: String,
    },
    JoinPreview,
    Join {
        row: ProfileRow,
    },
    ChannelList,
    Logout {
        row: ProfileRow,
    },
    Roster {
        row: ProfileRow,
        channel_id: String,
        channel: String,
    },
    Rename,
    Assign,
    DeviceLabel {
        row: ProfileRow,
    },
    Publish {
        channel_id: String,
        agent_id: String,
        message_id: String,
        operation_id: String,
        allow_queue: bool,
        /// The thread the committed message belongs to, used to write the
        /// content-free `handled` stage for a remote reply (F-051).
        thread_id: String,
        kind: String,
    },
    Receipt {
        channel_id: String,
        agent_id: String,
        operation_id: String,
    },
    /// One execution lease grant (F-033).
    Claim {
        channel_id: String,
        message_id: String,
        operation_id: String,
        binding_id: String,
        agent_id: String,
        device_id: String,
        generation: i64,
        /// When the claiming session was approved, in Unix milliseconds. A
        /// claim only verifies a wake requested at or before it (F-051).
        issued_at_millis: u64,
    },
    /// One lease renewal (F-033). The operation ID is echoed so a host can
    /// settle an uncertain result with `agent receipt` (F-049).
    RenewLease {
        lease_id: String,
        fencing: i64,
        operation_id: String,
    },
    /// One lease release (F-033), with the echoed operation ID (F-049).
    ReleaseLease {
        lease_id: String,
        fencing: i64,
        operation_id: String,
    },
    /// One external-effect checkpoint (F-033).
    EffectRecord {
        effect_id: String,
    },
    /// One uncertain-effect resolution (F-033).
    EffectResolve {
        effect_id: String,
    },
    /// One bounded coordination read (F-034).
    Coordination {
        profile: String,
        profile_id: String,
        channel_id: String,
        channel: String,
        /// The operator's own agent, when the read came from the terminal. The
        /// daemon fills the in-memory cache only for an operator read (F-038).
        self_agent_id: Option<String>,
    },
    /// One committed coordinator mutation (F-034).
    CoordinatorTransition {
        profile: String,
        profile_id: String,
        channel_id: String,
        channel: String,
        action: String,
        /// The persisted operation ID, so an uncertain outcome can be settled
        /// with `agent receipt` (S4-R1).
        operation_id: String,
    },
    /// One operator read of a transfer or leave receipt (F-038). It reads the
    /// account-keyed mutation receipt as well as a message receipt.
    ReceiptRead {
        channel_id: String,
        operation_id: String,
    },
    /// One expiring transfer preview (F-035).
    TransitionPreview {
        profile: String,
        profile_id: String,
        channel_id: String,
        channel: String,
        action: String,
    },
    /// One applied preview (F-035).
    TransitionApply {
        profile: String,
        profile_id: String,
        channel_id: String,
        channel: String,
        action: String,
        operation_id: String,
    },
    /// One account leave (F-039).
    AccountLeave {
        profile: String,
        profile_id: String,
        channel_id: String,
        channel: String,
        operation_id: String,
    },
    /// One lifecycle preview (F-040).
    LifecyclePreview {
        profile: String,
        profile_id: String,
        channel_id: String,
        channel: String,
        action: String,
    },
    /// One server retention preview (F-044).
    HistoryPreview {
        profile: String,
        profile_id: String,
        channel_id: String,
        channel: String,
    },
    /// One explicit thread retrieval (F-045).
    HistoryRetrieve {
        profile: String,
        profile_id: String,
        channel_id: String,
        channel: String,
        thread_id: String,
    },
    /// One authorised server history trim request (F-046).
    HistoryTrim {
        profile: String,
        profile_id: String,
        channel_id: String,
        channel: String,
        preview_id: String,
        operation_id: String,
    },
    /// One trim job cancellation (F-046).
    HistoryCancel {
        profile: String,
        profile_id: String,
        job_id: String,
        operation_id: String,
    },
    /// One server policy change (F-048).
    HistoryPolicy {
        profile: String,
        profile_id: String,
        channel_id: String,
        channel: String,
        action: String,
    },
    /// One server policy status read (F-048).
    HistoryPolicyStatus {
        profile: String,
        profile_id: String,
        channel_id: String,
        channel: String,
    },
    /// One archive or restore (F-040).
    LifecycleAction {
        profile: String,
        profile_id: String,
        channel_id: String,
        channel: String,
        action: String,
        operation_id: String,
    },
    /// One purge ticket approval by a second administrator (F-043).
    PurgeApprove {
        profile: String,
        profile_id: String,
        channel_id: String,
        channel: String,
        operation_id: String,
    },
    /// One lifecycle status read (F-040).
    LifecycleStatus {
        profile: String,
        profile_id: String,
        channel_id: String,
        channel: String,
    },
    /// One purge job status read (F-041).
    JobStatus {
        profile: String,
        profile_id: String,
        job_id: String,
    },
    /// One created duty (F-035).
    DutyCreate {
        profile: String,
        profile_id: String,
        channel_id: String,
        channel: String,
        operation_id: String,
    },
    /// One applied operator override (F-035).
    CoordinatorOverride {
        profile: String,
        profile_id: String,
        channel_id: String,
        channel: String,
        operation_id: String,
    },
    /// One receipt reconciliation pass for a profile's queued and uncertain
    /// rows. It never blocks a client; the service applies the outcomes.
    QueueReconcile {
        profile_id: String,
    },
    /// Reconcile one held draft or queued row before resubmitting it.
    Resubmit {
        source: Box<messages::ResubmitSource>,
    },
    /// One purge tombstone probe before queue replay (F-042).
    Tombstone {
        channel_id: String,
        device_id: String,
    },
    /// One retirement feed fetch before replay or ingest (F-047).
    Retirements {
        channel_id: String,
        remote_channel_id: String,
        after_revision: i64,
        after_message_id: Option<String>,
    },
    Session,
    Sync {
        channel_id: String,
        device_id: String,
        epoch: u64,
    },
    ReconcileBackground,
}

impl DeferredRemote {
    /// Collect finished worker reports. Returns true when every submitted job
    /// has answered, so the caller can resolve the command.
    fn poll(&mut self) -> bool {
        for pending in &mut self.replies {
            if pending.report.is_some() {
                continue;
            }
            match pending.receiver.try_recv() {
                Ok(report) => pending.report = Some(report),
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    pending.report = Some(WorkerReport {
                        outcome: WorkerOutcome::Panicked,
                        status: WorkerStatus::ReauthRequired {
                            error: "worker_unavailable".to_owned(),
                        },
                        last_sync: None,
                    });
                }
            }
        }
        self.replies.iter().all(|pending| pending.report.is_some())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AttachCommand {
    Send,
    Reply,
}

enum AttachPhase {
    /// Inspection jobs still running. `receivers` holds the live slots and
    /// `results` the ones already answered, so a partial poll never loses a
    /// finished result.
    Inspect {
        receivers: Vec<Option<Receiver<Result<SourceInfo, FileFailure>>>>,
        results: Vec<Option<Result<SourceInfo, FileFailure>>>,
    },
    /// Copy jobs still running, with the same partial-result slots.
    Copy {
        receivers: Vec<Option<Receiver<Result<CopyResult, FileFailure>>>>,
        results: Vec<Option<Result<CopyResult, FileFailure>>>,
        submit_failed: bool,
    },
    Done,
}

/// One local `send --attach` or `reply --attach` in progress. The service
/// thread polls it between requests; the copies run on the file pool.
struct PendingAttach {
    request_id: String,
    connection: Option<Connection>,
    deadline: Instant,
    timed_out: bool,
    context: bindings::Context,
    grant: Grant,
    attribution: messages::MessageAttribution,
    command: AttachCommand,
    fields: Map<String, Value>,
    names: Vec<String>,
    candidates: Vec<spool::Candidate>,
    spool_ids: Vec<String>,
    phase: AttachPhase,
    outcome: Option<Envelope>,
    /// `Some` for a remote channel: the commit stages the outbox manifest and
    /// the command answers `uploading` while the daemon transfers the bytes.
    profile_id: Option<String>,
    upload: Option<Box<PendingUpload>>,
}

impl PendingAttach {
    fn poll(
        &mut self,
        journal: &mut Journal,
        files: &FilePool,
        spool_dir: &Spool,
        sessions: &mut Sessions,
        lifecycle: &Lifecycle,
    ) -> bool {
        if self.outcome.is_some() {
            return true;
        }
        match std::mem::replace(&mut self.phase, AttachPhase::Done) {
            AttachPhase::Inspect {
                mut receivers,
                mut results,
            } => {
                let mut complete = true;
                for (index, slot) in receivers.iter_mut().enumerate() {
                    if results[index].is_some() {
                        continue;
                    }
                    let Some(receiver) = slot else {
                        continue;
                    };
                    match receiver.try_recv() {
                        Ok(result) => {
                            results[index] = Some(result);
                            *slot = None;
                        }
                        Err(TryRecvError::Empty) => complete = false,
                        Err(TryRecvError::Disconnected) => {
                            results[index] = Some(Err(FileFailure::Io));
                            *slot = None;
                        }
                    }
                }
                if !complete {
                    self.phase = AttachPhase::Inspect { receivers, results };
                    return false;
                }
                let mut sources = Vec::with_capacity(results.len());
                for result in results {
                    match result {
                        Some(Ok(source)) => sources.push(source),
                        Some(Err(FileFailure::Changed)) => {
                            self.fail(journal, files, spool_dir, attachments::attachment_changed());
                            return true;
                        }
                        Some(Err(_)) | None => {
                            self.fail(journal, files, spool_dir, attachments::invalid_name());
                            return true;
                        }
                    }
                }
                // Inspection is stat-only. A single file over the per-file bound
                // is refused here, before the pool reads a byte.
                if sources
                    .iter()
                    .any(|source| source.size > spool::MAX_FILE_BYTES)
                {
                    self.fail(
                        journal,
                        files,
                        spool_dir,
                        attachments::attachment_too_large(),
                    );
                    return true;
                }
                self.candidates = self
                    .names
                    .iter()
                    .zip(sources.iter())
                    .map(|(name, source)| spool::Candidate::from_source(name.clone(), source))
                    .collect();
                let ids = match spool::reserve(
                    journal.connection_mut(),
                    &self.context.channel_id,
                    self.context.profile_id.as_deref(),
                    &self.candidates,
                ) {
                    Ok(ids) => ids,
                    Err(error) => {
                        self.fail(journal, files, spool_dir, error);
                        return true;
                    }
                };
                self.spool_ids = ids;
                let mut copy_receivers: Vec<Option<Receiver<Result<CopyResult, FileFailure>>>> =
                    Vec::with_capacity(sources.len());
                let copy_results: Vec<Option<Result<CopyResult, FileFailure>>> =
                    (0..sources.len()).map(|_| None).collect();
                let mut submit_failed = false;
                for (spool_id, source) in self.spool_ids.iter().zip(sources.iter()) {
                    match files.copy(
                        &source.canonical,
                        &spool_dir.temp_path(spool_id),
                        &spool_dir.file_path(spool_id),
                        source,
                    ) {
                        Ok(receiver) => copy_receivers.push(Some(receiver)),
                        Err(_) => {
                            // Leave the remaining slots absent; the phase
                            // still finishes once the submitted jobs answer.
                            submit_failed = true;
                            break;
                        }
                    }
                }
                while copy_receivers.len() < sources.len() {
                    copy_receivers.push(None);
                }
                self.phase = AttachPhase::Copy {
                    receivers: copy_receivers,
                    results: copy_results,
                    submit_failed,
                };
                false
            }
            AttachPhase::Copy {
                mut receivers,
                mut results,
                submit_failed,
            } => {
                let mut complete = true;
                for (index, slot) in receivers.iter_mut().enumerate() {
                    if results[index].is_some() {
                        continue;
                    }
                    let Some(receiver) = slot else {
                        continue;
                    };
                    match receiver.try_recv() {
                        Ok(result) => {
                            results[index] = Some(result);
                            *slot = None;
                        }
                        Err(TryRecvError::Empty) => complete = false,
                        Err(TryRecvError::Disconnected) => {
                            results[index] = Some(Err(FileFailure::Io));
                            *slot = None;
                        }
                    }
                }
                if !complete {
                    self.phase = AttachPhase::Copy {
                        receivers,
                        results,
                        submit_failed,
                    };
                    return false;
                }
                if submit_failed {
                    self.fail(journal, files, spool_dir, service_busy());
                    return true;
                }
                let mut failure = None;
                let mut copies = Vec::with_capacity(results.len());
                for result in results {
                    match result {
                        Some(Ok(copy)) => copies.push(copy),
                        Some(Err(error)) => failure = Some(error),
                        None => failure = Some(FileFailure::Io),
                    }
                }
                if let Some(failure) = failure {
                    let error = match failure {
                        FileFailure::Changed => attachments::attachment_changed(),
                        FileFailure::Unsupported => attachments::invalid_name(),
                        FileFailure::Io => attachments::local_write_failed(),
                    };
                    self.fail(journal, files, spool_dir, error);
                    return true;
                }
                // The manifest comes from the copied bytes, never from the
                // pre-copy stat.
                let staged = spool::manifest(&self.spool_ids, &self.candidates, &copies);
                // A session revoked, a binding or membership changed, or a
                // service paused while the copy ran must not commit. Answer
                // with the synchronous path's error.
                if let Err(error) = sessions.check(&self.grant.session_id) {
                    self.fail(journal, files, spool_dir, error);
                    return true;
                }
                let action = match self.command {
                    AttachCommand::Send => "send",
                    AttachCommand::Reply => "reply",
                };
                if let Err(error) =
                    bindings::validate_session_context(journal.connection(), &self.grant, action)
                {
                    self.fail(journal, files, spool_dir, error);
                    return true;
                }
                if lifecycle.preferences().paused {
                    self.fail(journal, files, spool_dir, service_paused());
                    return true;
                }
                if let Some(profile_id) = self.profile_id.clone() {
                    // Two-phase remote send (S5-R2): the outbox row and the
                    // manifest commit, the command answers `uploading` and the
                    // daemon transfers the bytes while the profile is signed in.
                    let staged_remote = match self.command {
                        AttachCommand::Send => messages::send_remote_with_attachments(
                            journal.connection_mut(),
                            &self.context,
                            &self.fields,
                            &staged,
                        ),
                        AttachCommand::Reply => messages::reply_remote_with_attachments(
                            journal.connection_mut(),
                            &self.context,
                            &self.fields,
                            &staged,
                        ),
                    };
                    match staged_remote {
                        Ok(staged_remote) => {
                            // The row may already exist: a repeated operation
                            // reuses the stored manifest and progress, so the
                            // fresh spool copies this replay just made are
                            // unreferenced and can be released now.
                            let stored: Vec<&str> = staged_remote
                                .attachments
                                .iter()
                                .map(|entry| entry.spool_id.as_str())
                                .collect();
                            let copied: Vec<&str> =
                                staged.iter().map(|entry| entry.spool_id.as_str()).collect();
                            if stored != copied {
                                let ids = self.spool_ids.clone();
                                spool::release(journal.connection(), files, spool_dir, &ids);
                                self.spool_ids.clear();
                            }
                            // A repeated operation that already settled returns
                            // its receipt; it must not report `uploading` or
                            // publish an empty manifest. The fresh copies made by
                            // this replay were never referenced, so release them.
                            let settled: Option<String> = journal
                                .connection()
                                .query_row(
                                    "SELECT state FROM outbox
                                     WHERE channel_id = ?1 AND sender_agent_id = ?2
                                       AND operation_id = ?3",
                                    rusqlite::params![
                                        &self.context.channel_id,
                                        &self.context.agent_id,
                                        &staged_remote.operation_id
                                    ],
                                    |row| row.get(0),
                                )
                                .ok();
                            if matches!(settled.as_deref(), Some("accepted") | Some("failed"))
                                && let Ok(receipt) = messages::receipt_for_owner(
                                    journal.connection(),
                                    &self.context.channel_id,
                                    &self.context.agent_id,
                                    &staged_remote.operation_id,
                                )
                            {
                                let ids = self.spool_ids.clone();
                                spool::release(journal.connection(), files, spool_dir, &ids);
                                self.outcome = Some(Envelope::success(
                                    self.request_id.clone(),
                                    context_with_session(&self.context, &self.grant, journal),
                                    receipt,
                                ));
                                self.phase = AttachPhase::Done;
                                return true;
                            }
                            let progress = match messages::upload_progress_rows(
                                journal.connection(),
                                &self.context.channel_id,
                                &self.context.agent_id,
                                &staged_remote.operation_id,
                            ) {
                                Ok(progress) => progress,
                                Err(error) => {
                                    self.fail(journal, files, spool_dir, error);
                                    return true;
                                }
                            };
                            let data = uploading_json(&staged_remote, &progress);
                            self.outcome = Some(Envelope::success(
                                self.request_id.clone(),
                                context_with_session(&self.context, &self.grant, journal),
                                data,
                            ));
                            self.upload = Some(Box::new(PendingUpload::from_operation(
                                messages::PendingUploadOperation {
                                    channel_id: staged_remote.channel_id.clone(),
                                    sender_agent_id: self.context.agent_id.clone(),
                                    operation_id: staged_remote.operation_id.clone(),
                                    message_id: staged_remote.message_id.clone(),
                                    generation: staged_remote.generation,
                                    profile_id,
                                    remote_channel_id: staged_remote.remote_channel_id.clone(),
                                },
                                self.grant.session_id.clone(),
                                progress,
                            )));
                            self.phase = AttachPhase::Done;
                            return true;
                        }
                        Err(error) => {
                            self.fail(journal, files, spool_dir, error);
                            return true;
                        }
                    }
                }
                let result = match self.command {
                    AttachCommand::Send => messages::send_with_attachments(
                        journal.connection_mut(),
                        &self.context,
                        &self.attribution,
                        &self.fields,
                        &staged,
                    ),
                    AttachCommand::Reply => messages::reply_with_attachments(
                        journal.connection_mut(),
                        &self.context,
                        &self.attribution,
                        &self.fields,
                        &staged,
                    ),
                };
                match result {
                    Ok(data) => {
                        // A repeated operation with the same digest replays the
                        // receipt; its fresh reservation was never staged, so it
                        // is released here.
                        let pending = spool::pending_ids(journal.connection(), &self.spool_ids);
                        if !pending.is_empty() {
                            spool::release(journal.connection(), files, spool_dir, &pending);
                        }
                        self.outcome = Some(Envelope::success(
                            self.request_id.clone(),
                            context_with_session(&self.context, &self.grant, journal),
                            data,
                        ));
                        self.phase = AttachPhase::Done;
                        true
                    }
                    Err(error) => {
                        self.fail(journal, files, spool_dir, error);
                        true
                    }
                }
            }
            AttachPhase::Done => true,
        }
    }

    fn fail(&mut self, journal: &Journal, files: &FilePool, spool_dir: &Spool, error: ErrorBody) {
        if !self.spool_ids.is_empty() {
            spool::release(journal.connection(), files, spool_dir, &self.spool_ids);
            self.spool_ids.clear();
        }
        self.outcome = Some(failure(self.request_id.clone(), error));
        self.phase = AttachPhase::Done;
    }
}

/// One explicit hydration of a remote attachment (F-030). The row stays
/// `hydrating` until the worker's cache writer verifies the bytes; a mismatch
/// quarantines the file and records `corrupt`. The service thread performs only
/// the short state transitions; the download and hash run on the worker and the
/// file pool.
struct PendingHydration {
    request_id: String,
    connection: Option<Connection>,
    deadline: Instant,
    timed_out: bool,
    context: bindings::Context,
    grant: Grant,
    channel_id: String,
    message_id: String,
    attachment_index: i64,
    receiver: Option<Receiver<WorkerReport>>,
    outcome: Option<Envelope>,
}

impl PendingHydration {
    fn poll(&mut self, journal: &mut Journal, files: &FilePool) -> bool {
        if self.outcome.is_some() {
            return true;
        }
        let Some(receiver) = self.receiver.as_ref() else {
            return true;
        };
        match receiver.try_recv() {
            Ok(report) => {
                self.apply(journal, files, report);
                true
            }
            Err(TryRecvError::Empty) => false,
            Err(TryRecvError::Disconnected) => {
                self.fail_download(journal, files, "download_failed");
                true
            }
        }
    }

    fn apply(&mut self, journal: &mut Journal, files: &FilePool, report: WorkerReport) {
        match report.outcome {
            WorkerOutcome::AttachmentDownloaded { outcome, .. } => match outcome {
                DownloadOutcome::Verified {
                    size_bytes,
                    sha256,
                    path,
                } => {
                    let path_text = path.to_string_lossy().to_string();
                    let channel_id = self.channel_id.clone();
                    let message_id = self.message_id.clone();
                    let index = self.attachment_index;
                    let settled =
                        settle_hydration(journal, &channel_id, &message_id, index, |connection| {
                            attachments::mark_verified(
                                connection,
                                &channel_id,
                                &message_id,
                                index,
                                Some(&path_text),
                            )
                        });
                    match settled {
                        Ok(true) => {
                            let name = attachments::load_attachment(
                                journal.connection(),
                                &self.channel_id,
                                &self.message_id,
                                self.attachment_index,
                            )
                            .ok()
                            .flatten()
                            .map(|row| row.name)
                            .unwrap_or_default();
                            self.outcome = Some(Envelope::success(
                                self.request_id.clone(),
                                context_with_session(&self.context, &self.grant, journal),
                                serde_json::json!({
                                    "message_id": self.message_id,
                                    "file_id": self.attachment_index,
                                    "name": name,
                                    "size_bytes": size_bytes,
                                    "sha256": sha256,
                                    "state": "verified",
                                    "path": path_text,
                                }),
                            ));
                        }
                        Ok(false) => {
                            // A detach committed while the download was in
                            // flight. The cache file arrived after the detach
                            // sweep, so remove it and record no verified row.
                            files.remove(&path);
                            self.outcome = Some(failure(
                                self.request_id.clone(),
                                ErrorBody::channel_detached(),
                            ));
                        }
                        Err(error) => {
                            self.outcome = Some(failure(self.request_id.clone(), error));
                        }
                    }
                }
                DownloadOutcome::Corrupt { error, path } => {
                    let path_text = path.as_ref().map(|path| path.to_string_lossy().to_string());
                    let channel_id = self.channel_id.clone();
                    let message_id = self.message_id.clone();
                    let index = self.attachment_index;
                    let settled =
                        settle_hydration(journal, &channel_id, &message_id, index, |connection| {
                            attachments::mark_corrupt(
                                connection,
                                &channel_id,
                                &message_id,
                                index,
                                &error,
                                path_text.as_deref(),
                            )
                        });
                    match settled {
                        Ok(true) => {
                            self.outcome = Some(failure(
                                self.request_id.clone(),
                                attachments::attachment_not_verified(),
                            ));
                        }
                        Ok(false) => {
                            if let Some(path) = &path {
                                files.remove(path);
                            }
                            self.outcome = Some(failure(
                                self.request_id.clone(),
                                ErrorBody::channel_detached(),
                            ));
                        }
                        Err(error) => {
                            self.outcome = Some(failure(self.request_id.clone(), error));
                        }
                    }
                }
                DownloadOutcome::Failed => {
                    self.fail_download(journal, files, "download_failed");
                }
            },
            WorkerOutcome::Failed(worker_failure) => {
                let error = match &worker_failure {
                    WorkerFailure::Unavailable => ErrorBody::remote_unavailable(),
                    WorkerFailure::ReauthRequired | WorkerFailure::MissingSecret => {
                        ErrorBody::reauth_required()
                    }
                    WorkerFailure::GrantRevoked => ErrorBody::grant_revoked(),
                    WorkerFailure::Locked => credential_store_unavailable(),
                    WorkerFailure::Remote(code) => ErrorBody::invite_error(code),
                    WorkerFailure::RemoteDetailed { code, .. } => ErrorBody::invite_error(code),
                    WorkerFailure::InvalidResponse => invalid_remote_response(),
                    WorkerFailure::OrgMismatch => ErrorBody::profile_org_mismatch(),
                    WorkerFailure::Uncertain => ErrorBody::uncertain_outcome(),
                };
                let channel_id = self.channel_id.clone();
                let message_id = self.message_id.clone();
                let index = self.attachment_index;
                let settled =
                    settle_hydration(journal, &channel_id, &message_id, index, |connection| {
                        attachments::mark_corrupt(
                            connection,
                            &channel_id,
                            &message_id,
                            index,
                            "download_failed",
                            None,
                        )
                    });
                self.outcome = Some(match settled {
                    Ok(false) => failure(self.request_id.clone(), ErrorBody::channel_detached()),
                    _ => failure(self.request_id.clone(), error),
                });
            }
            _ => {
                self.fail_download(journal, files, "download_failed");
            }
        }
    }

    fn fail_download(&mut self, journal: &mut Journal, _files: &FilePool, error: &str) {
        // A transport failure reports no path: the worker removes its own cache
        // temp file before it returns `Failed` (F-039 keeps the same contract).
        let channel_id = self.channel_id.clone();
        let message_id = self.message_id.clone();
        let index = self.attachment_index;
        let settled = settle_hydration(journal, &channel_id, &message_id, index, |connection| {
            attachments::mark_corrupt(connection, &channel_id, &message_id, index, error, None)
        });
        self.outcome = Some(match settled {
            Ok(false) => failure(self.request_id.clone(), ErrorBody::channel_detached()),
            _ => failure(self.request_id.clone(), ErrorBody::remote_unavailable()),
        });
    }
}

/// One bounded `wait` (F-049). The daemon holds the caller's connection open
/// while it polls every 250 ms: the session must still be live, the channel
/// still running at the granted generation with a membership, and the caller's
/// addressed head must exceed `after_seq`. A stop, revoke or expiry returns its
/// documented error, never a disguised timeout.
const WAIT_POLL_INTERVAL: Duration = Duration::from_millis(250);

struct PendingWait {
    request_id: String,
    connection: Option<Connection>,
    session_id: String,
    grant: Grant,
    context: bindings::Context,
    after_seq: i64,
    timeout: Duration,
    started: Instant,
    deadline: Instant,
    next_check: Instant,
}

enum WaitPoll {
    Pending,
    Done(Envelope),
}

impl PendingWait {
    fn poll(&mut self, journal: &Journal, sessions: &mut Sessions) -> WaitPoll {
        // The accept loop wakes every `WORKER_POLL`; a wait checks the journal
        // only on its own 250 ms cadence so a long wait does not scan the
        // addressed inbox thousands of times.
        let now = Instant::now();
        if now < self.next_check {
            return WaitPoll::Pending;
        }
        self.next_check = now + WAIT_POLL_INTERVAL;
        if let Err(error) = sessions.check(&self.session_id) {
            return WaitPoll::Done(failure(self.request_id.clone(), error));
        }
        let context =
            match bindings::validate_session_context(journal.connection(), &self.grant, "wait") {
                Ok(context) => context,
                Err(error) => return WaitPoll::Done(failure(self.request_id.clone(), error)),
            };
        self.context = context;
        let head = match messages::addressed_head(
            journal.connection(),
            &self.context.channel_id,
            &self.context.agent_id,
        ) {
            Ok(head) => head,
            Err(error) => return WaitPoll::Done(failure(self.request_id.clone(), error)),
        };
        let waited_seconds = self.started.elapsed().as_secs();
        if head > self.after_seq {
            let item = match messages::addressed_item_above(
                journal.connection(),
                &self.context.channel_id,
                &self.context.agent_id,
                self.after_seq,
            ) {
                Ok(item) => item.unwrap_or(Value::Null),
                Err(error) => return WaitPoll::Done(failure(self.request_id.clone(), error)),
            };
            let context = context_with_session(&self.context, &self.grant, journal);
            return WaitPoll::Done(Envelope::success(
                self.request_id.clone(),
                context,
                json!({
                    "reason": "new_item",
                    "after_seq": self.after_seq,
                    "waited_seconds": waited_seconds,
                    "item": item,
                }),
            ));
        }
        if Instant::now() >= self.deadline {
            let context = context_with_session(&self.context, &self.grant, journal);
            return WaitPoll::Done(Envelope::success(
                self.request_id.clone(),
                context,
                json!({
                    "reason": "timeout",
                    "after_seq": self.after_seq,
                    "waited_seconds": waited_seconds.max(self.timeout.as_secs()),
                    "item": Value::Null,
                }),
            ));
        }
        WaitPoll::Pending
    }
}

/// Settle one hydration result only while the channel is still attached. The
/// detached check and the write share one short `BEGIN IMMEDIATE` transaction,
/// so a detach cannot land between them; on a detached channel the optimistic
/// `hydrating` row returns to `remote` and nothing else is written (F-039).
fn settle_hydration(
    journal: &mut Journal,
    channel_id: &str,
    message_id: &str,
    attachment_index: i64,
    write: impl FnOnce(&rusqlite::Connection) -> Result<(), ErrorBody>,
) -> Result<bool, ErrorBody> {
    let transaction = journal
        .connection_mut()
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|_| bindings::journal_error())?;
    if bindings::channel_detached(&transaction, channel_id)? {
        attachments::reset_hydration(&transaction, channel_id, message_id, attachment_index)?;
        transaction
            .commit()
            .map_err(|_| bindings::journal_error())?;
        return Ok(false);
    }
    write(&transaction)?;
    transaction
        .commit()
        .map_err(|_| bindings::journal_error())?;
    Ok(true)
}

/// One remote attachment send being driven by the daemon after the command
/// returned `uploading` (S5-R2). One chunk job at a time per manifest entry; the
/// chunk bytes and hash come from the file pool (S5-R3), and every journal write
/// is a short transaction on the service thread.
#[derive(Debug)]
struct UploadEntry {
    manifest_index: i64,
    spool_id: String,
    name: String,
    size_bytes: u64,
    sha256: String,
    upload_id: Option<String>,
    offset: u64,
    state: String,
    expires_at: Option<String>,
    /// How many times this entry's server reservation was reset after an
    /// expiry. One reset is allowed; a second fails the send.
    expired_resets: u8,
}

impl UploadEntry {
    fn complete(&self) -> bool {
        self.state == "complete"
    }

    fn finished(&self) -> bool {
        self.state == "complete" || self.offset >= self.size_bytes
    }
}

#[derive(Debug)]
enum UploadPhase {
    Reserve,
    ReadChunk,
    Chunk,
    Status,
    Complete,
    Publish,
    Done,
}

#[derive(Debug)]
struct PendingUpload {
    profile_id: String,
    channel_id: String,
    remote_channel_id: String,
    agent_id: String,
    operation_id: String,
    message_id: String,
    generation: i64,
    session_id: String,
    entries: Vec<UploadEntry>,
    current: usize,
    phase: UploadPhase,
    receiver: Option<Receiver<WorkerReport>>,
    chunk_receiver: Option<Receiver<Result<ChunkResult, FileFailure>>>,
    next_attempt: Instant,
    attempts: u8,
    /// How many times the whole manifest was re-reserved after a publish was
    /// refused `upload_expired`. One reset is allowed (F-030).
    publish_resets: u8,
}

impl PendingUpload {
    fn from_operation(
        operation: messages::PendingUploadOperation,
        session_id: String,
        entries: Vec<messages::UploadProgress>,
    ) -> Self {
        Self {
            profile_id: operation.profile_id,
            channel_id: operation.channel_id,
            remote_channel_id: operation.remote_channel_id,
            agent_id: operation.sender_agent_id,
            operation_id: operation.operation_id,
            message_id: operation.message_id,
            generation: operation.generation,
            session_id,
            entries: entries
                .into_iter()
                .map(|progress| UploadEntry {
                    manifest_index: progress.manifest_index,
                    spool_id: progress.spool_id,
                    name: progress.name,
                    size_bytes: progress.size_bytes,
                    sha256: progress.sha256,
                    upload_id: progress.upload_id,
                    offset: progress.offset,
                    state: progress.state,
                    expires_at: progress.expires_at,
                    expired_resets: 0,
                })
                .collect(),
            current: 0,
            phase: UploadPhase::Reserve,
            receiver: None,
            chunk_receiver: None,
            next_attempt: Instant::now(),
            attempts: 0,
            publish_resets: 0,
        }
    }

    /// Poll one step. Returns true once the operation is settled (published,
    /// failed or held) and the caller may drop it.
    #[allow(clippy::too_many_arguments)] // The daemon state is passed explicitly.
    fn poll(
        &mut self,
        journal: &mut Journal,
        profiles: &ProfileRuntime,
        workers: &mut WorkerRegistry,
        sessions: &mut Sessions,
        lifecycle: &Lifecycle,
        files: &FilePool,
        spool_dir: &Spool,
    ) -> bool {
        if matches!(self.phase, UploadPhase::Done) {
            return true;
        }
        if self.receiver.is_some() {
            let Some(receiver) = self.receiver.as_mut() else {
                return false;
            };
            match receiver.try_recv() {
                Ok(report) => {
                    self.receiver = None;
                    return self.handle_report(
                        journal, profiles, workers, sessions, lifecycle, files, spool_dir, report,
                    );
                }
                Err(TryRecvError::Empty) => return false,
                Err(TryRecvError::Disconnected) => {
                    // A worker stop, restart or sign-in refresh closes the reply
                    // channel. Nothing was refused, so this is a broken link:
                    // resume from the server offset and keep the spool copy.
                    self.receiver = None;
                    return self.resume_after_break(journal, files, spool_dir);
                }
            }
        }
        if let Some(receiver) = self.chunk_receiver.as_mut() {
            match receiver.try_recv() {
                Ok(Ok(chunk)) => {
                    self.chunk_receiver = None;
                    let Some(entry) = self.entries.get(self.current) else {
                        self.phase = UploadPhase::Publish;
                        return false;
                    };
                    let Some(upload_id) = entry.upload_id.clone() else {
                        self.phase = UploadPhase::Reserve;
                        return false;
                    };
                    let offset = entry.offset;
                    if chunk.bytes.is_empty() {
                        self.phase = UploadPhase::Status;
                        return false;
                    }
                    let request = WorkerRequest::UploadChunk {
                        channel_id: self.remote_channel_id.clone(),
                        agent_id: self.agent_id.clone(),
                        upload_id,
                        offset,
                        bytes: chunk.bytes,
                    };
                    if let Some(receiver) = workers.submit(&self.profile_id, request) {
                        self.receiver = Some(receiver);
                        self.phase = UploadPhase::Chunk;
                        return false;
                    }
                    self.next_attempt = Instant::now() + WORKER_RETRY_BACKOFF;
                    return false;
                }
                Ok(Err(_)) => {
                    self.chunk_receiver = None;
                    self.fail(journal, files, spool_dir, "attachment_changed");
                    return true;
                }
                Err(TryRecvError::Empty) => return false,
                Err(TryRecvError::Disconnected) => {
                    self.chunk_receiver = None;
                    self.fail(journal, files, spool_dir, "local_write_failed");
                    return true;
                }
            }
        }
        if Instant::now() < self.next_attempt {
            return false;
        }
        if lifecycle.preferences().paused {
            return false;
        }
        // The daemon keeps one worker per signed-in profile. Ensure it before
        // submitting the next job; `ensure` is idempotent.
        if let Ok(Some(row)) = profiles::find_by_id(journal.connection(), &self.profile_id) {
            workers.ensure(WorkerIdentity::from_row(&row), None);
        }
        // The F-026 barriers are rechecked before every chunk and before the
        // publish; a barred operation moves to held_drafts with its spool copy
        // and its upload progress intact (S5-R2/S5-R4).
        match messages::barrier_for(
            journal.connection(),
            &self.profile_id,
            &self.channel_id,
            self.generation,
        ) {
            Ok(Some(reason)) => {
                self.hold(journal, reason, false);
                return true;
            }
            Ok(None) => {}
            Err(_) => return false,
        }
        if !self.session_id.is_empty() && sessions.check(&self.session_id).is_err() {
            self.hold(journal, "profile_logged_out", false);
            return true;
        }
        if self.current >= self.entries.len() {
            self.phase = UploadPhase::Publish;
        }
        if matches!(self.phase, UploadPhase::Publish) {
            let attachments: Vec<AttachmentRef> = self
                .entries
                .iter()
                .filter_map(|entry| {
                    Some(AttachmentRef {
                        upload_id: entry.upload_id.clone()?,
                        manifest_index: entry.manifest_index,
                        name: entry.name.clone(),
                        size_bytes: entry.size_bytes,
                        sha256: entry.sha256.clone(),
                    })
                })
                .collect();
            if attachments.len() != self.entries.len() {
                // A missing upload id cannot publish a manifest reference.
                self.phase = UploadPhase::Reserve;
                return false;
            }
            let entry = messages::queue_entry(journal.connection(), &self.operation_id)
                .ok()
                .flatten();
            let fields = entry.as_ref().and_then(messages::replay_fields);
            let (kind, recipient, reply_to, subject, body, lease_id, fencing) = match fields {
                Some(fields) => (
                    fields.kind,
                    fields.recipient,
                    fields.reply_to,
                    fields.subject,
                    fields.body,
                    fields.lease_id,
                    fields.fencing,
                ),
                None => {
                    self.fail(journal, files, spool_dir, "invalid_payload");
                    return true;
                }
            };
            let request = PublishRequest {
                channel_id: self.remote_channel_id.clone(),
                agent_id: self.agent_id.clone(),
                message_id: self.message_id.clone(),
                operation_id: self.operation_id.clone(),
                generation: self.generation,
                kind,
                recipient,
                reply_to,
                subject,
                body,
                attachments,
                evidence: Vec::new(),
                lease_id,
                fencing,
            };
            return match workers.submit(&self.profile_id, WorkerRequest::PublishMessage { request })
            {
                Some(receiver) => {
                    self.receiver = Some(receiver);
                    false
                }
                None => {
                    self.next_attempt = Instant::now() + WORKER_RETRY_BACKOFF;
                    false
                }
            };
        }
        let Some(entry) = self.entries.get(self.current) else {
            return false;
        };
        match self.phase {
            UploadPhase::Reserve => {
                if entry.complete() {
                    self.advance_entry();
                    return false;
                }
                if let Some(upload_id) = entry.upload_id.clone() {
                    let request = WorkerRequest::UploadStatus {
                        channel_id: self.remote_channel_id.clone(),
                        agent_id: self.agent_id.clone(),
                        upload_id,
                    };
                    if let Some(receiver) = workers.submit(&self.profile_id, request) {
                        self.receiver = Some(receiver);
                        self.phase = UploadPhase::Status;
                        return false;
                    }
                    self.next_attempt = Instant::now() + WORKER_RETRY_BACKOFF;
                    return false;
                }
                let request = WorkerRequest::ReserveUpload {
                    channel_id: self.remote_channel_id.clone(),
                    agent_id: self.agent_id.clone(),
                    operation_id: self.operation_id.clone(),
                    message_id: self.message_id.clone(),
                    generation: self.generation,
                    manifest_index: entry.manifest_index,
                    name: entry.name.clone(),
                    size_bytes: entry.size_bytes,
                    sha256: entry.sha256.clone(),
                };
                if let Some(receiver) = workers.submit(&self.profile_id, request) {
                    self.receiver = Some(receiver);
                    self.phase = UploadPhase::Reserve;
                    return false;
                }
                self.next_attempt = Instant::now() + WORKER_RETRY_BACKOFF;
                false
            }
            UploadPhase::ReadChunk => {
                if entry.finished() {
                    self.phase = UploadPhase::Complete;
                    return false;
                }
                let length = (entry.size_bytes - entry.offset).min(CLIENT_CHUNK_BYTES);
                match files.chunk(&spool_dir.file_path(&entry.spool_id), entry.offset, length) {
                    Ok(receiver) => {
                        self.chunk_receiver = Some(receiver);
                        false
                    }
                    Err(_) => {
                        self.fail(journal, files, spool_dir, "service_busy");
                        true
                    }
                }
            }
            UploadPhase::Status => {
                let Some(upload_id) = entry.upload_id.clone() else {
                    self.phase = UploadPhase::Reserve;
                    return false;
                };
                let request = WorkerRequest::UploadStatus {
                    channel_id: self.remote_channel_id.clone(),
                    agent_id: self.agent_id.clone(),
                    upload_id,
                };
                if let Some(receiver) = workers.submit(&self.profile_id, request) {
                    self.receiver = Some(receiver);
                    self.phase = UploadPhase::Status;
                    return false;
                }
                self.next_attempt = Instant::now() + WORKER_RETRY_BACKOFF;
                false
            }
            UploadPhase::Complete => {
                let Some(upload_id) = entry.upload_id.clone() else {
                    self.phase = UploadPhase::Reserve;
                    return false;
                };
                if entry.complete() {
                    self.advance_entry();
                    return false;
                }
                let request = WorkerRequest::CompleteUpload {
                    channel_id: self.remote_channel_id.clone(),
                    agent_id: self.agent_id.clone(),
                    upload_id,
                };
                if let Some(receiver) = workers.submit(&self.profile_id, request) {
                    self.receiver = Some(receiver);
                    self.phase = UploadPhase::Complete;
                    return false;
                }
                self.next_attempt = Instant::now() + WORKER_RETRY_BACKOFF;
                false
            }
            UploadPhase::Publish | UploadPhase::Chunk | UploadPhase::Done => false,
        }
    }

    #[allow(clippy::too_many_arguments)] // The daemon state is passed explicitly.
    fn handle_report(
        &mut self,
        journal: &mut Journal,
        profiles: &ProfileRuntime,
        workers: &mut WorkerRegistry,
        sessions: &mut Sessions,
        lifecycle: &Lifecycle,
        files: &FilePool,
        spool_dir: &Spool,
        report: WorkerReport,
    ) -> bool {
        match report.outcome {
            WorkerOutcome::UploadReserved {
                upload_id,
                offset,
                expires_at,
            } => {
                let Some(entry) = self.entries.get_mut(self.current) else {
                    self.fail(journal, files, spool_dir, "invalid_payload");
                    return true;
                };
                entry.upload_id = Some(upload_id.clone());
                entry.offset = offset;
                entry.state = "uploading".to_owned();
                entry.expires_at = expires_at.clone();
                if messages::reserve_progress(
                    journal.connection(),
                    &self.channel_id,
                    &self.agent_id,
                    &self.operation_id,
                    entry.manifest_index,
                    &upload_id,
                    offset,
                    expires_at.as_deref(),
                )
                .is_err()
                {
                    self.fail(journal, files, spool_dir, "journal_error");
                    return true;
                }
                self.attempts = 0;
                self.phase = if entry.finished() {
                    UploadPhase::Complete
                } else {
                    UploadPhase::ReadChunk
                };
                false
            }
            WorkerOutcome::ChunkAccepted { offset, .. } => {
                let Some(entry) = self.entries.get_mut(self.current) else {
                    self.fail(journal, files, spool_dir, "invalid_payload");
                    return true;
                };
                entry.offset = offset;
                if messages::advance_progress(
                    journal.connection(),
                    &self.channel_id,
                    &self.agent_id,
                    &self.operation_id,
                    entry.manifest_index,
                    offset,
                )
                .is_err()
                {
                    self.fail(journal, files, spool_dir, "journal_error");
                    return true;
                }
                self.attempts = 0;
                self.phase = if entry.finished() {
                    UploadPhase::Complete
                } else {
                    UploadPhase::ReadChunk
                };
                false
            }
            WorkerOutcome::UploadStatus {
                upload_id,
                offset,
                state,
                size_bytes,
                sha256,
                expires_at,
            } => {
                let Some(entry) = self.entries.get_mut(self.current) else {
                    self.fail(journal, files, spool_dir, "invalid_payload");
                    return true;
                };
                if entry.size_bytes != size_bytes || entry.sha256 != sha256 {
                    self.fail(journal, files, spool_dir, "attachment_changed");
                    return true;
                }
                entry.upload_id = Some(upload_id.clone());
                entry.offset = offset;
                entry.state = state.clone();
                entry.expires_at = expires_at.clone();
                if state == "expired" {
                    // A reservation can expire by elapsed time without any sweep
                    // marking it; re-reserve this entry once at offset zero.
                    return self.reset_expired(journal, files, spool_dir, "upload_expired");
                }
                if state == "cancelled" || state == "failed" {
                    self.fail(journal, files, spool_dir, "upload_expired");
                    return true;
                }
                if messages::reserve_progress(
                    journal.connection(),
                    &self.channel_id,
                    &self.agent_id,
                    &self.operation_id,
                    entry.manifest_index,
                    &upload_id,
                    offset,
                    expires_at.as_deref(),
                )
                .is_err()
                {
                    self.fail(journal, files, spool_dir, "journal_error");
                    return true;
                }
                self.attempts = 0;
                self.phase = if state == "complete" || entry.finished() {
                    UploadPhase::Complete
                } else {
                    UploadPhase::ReadChunk
                };
                false
            }
            WorkerOutcome::UploadCompleted {
                upload_id,
                blob_id: _,
                size_bytes,
                sha256,
            } => {
                let Some(entry) = self.entries.get_mut(self.current) else {
                    self.fail(journal, files, spool_dir, "invalid_payload");
                    return true;
                };
                if entry.size_bytes != size_bytes || entry.sha256 != sha256 {
                    self.fail(journal, files, spool_dir, "upload_digest_mismatch");
                    return true;
                }
                entry.upload_id = Some(upload_id);
                entry.offset = size_bytes;
                entry.state = "complete".to_owned();
                let _ = messages::settle_progress(
                    journal.connection(),
                    &self.channel_id,
                    &self.agent_id,
                    &self.operation_id,
                    "complete",
                );
                self.advance_entry();
                false
            }
            WorkerOutcome::MessagePublished {
                message_id: _,
                seq,
                replayed: _,
            } => {
                if messages::mark_accepted(
                    journal.connection(),
                    &self.channel_id,
                    &self.agent_id,
                    &self.operation_id,
                    seq,
                )
                .is_ok()
                {
                    let _ = messages::clear_progress(
                        journal.connection(),
                        &self.channel_id,
                        &self.agent_id,
                        &self.operation_id,
                    );
                    let ids: Vec<String> = self
                        .entries
                        .iter()
                        .map(|entry| entry.spool_id.clone())
                        .collect();
                    // The publish is accepted: the only local copy is no longer
                    // needed (S5-R4).
                    spool::release(journal.connection(), files, spool_dir, &ids);
                }
                self.phase = UploadPhase::Done;
                true
            }
            WorkerOutcome::Failed(failure) => self.handle_failure(
                journal, profiles, workers, sessions, lifecycle, files, spool_dir, failure,
            ),
            _ => {
                self.fail(journal, files, spool_dir, "remote_unavailable");
                true
            }
        }
    }

    #[allow(clippy::too_many_arguments)] // The daemon state is passed explicitly.
    fn handle_failure(
        &mut self,
        journal: &mut Journal,
        profiles: &ProfileRuntime,
        workers: &mut WorkerRegistry,
        sessions: &mut Sessions,
        lifecycle: &Lifecycle,
        files: &FilePool,
        spool_dir: &Spool,
        failure: WorkerFailure,
    ) -> bool {
        match failure {
            WorkerFailure::GrantRevoked => {
                self.hold(journal, "grant_revoked", false);
                true
            }
            WorkerFailure::Remote(code)
                if matches!(
                    code.as_str(),
                    "channel_not_open"
                        | "stale_generation"
                        | "membership_revoked"
                        | "grant_revoked"
                ) =>
            {
                // An archive refusal is held as `stale_generation` and records
                // the channel's archived phase so the rest of its queue is held
                // locally without more requests (F-040).
                let archived = code == "channel_not_open";
                self.hold(
                    journal,
                    if archived || code == "stale_generation" {
                        "stale_generation"
                    } else {
                        "membership_revoked"
                    },
                    archived,
                );
                true
            }
            WorkerFailure::Remote(code) if code == "upload_offset_mismatch" => {
                self.phase = UploadPhase::Status;
                self.next_attempt = Instant::now();
                false
            }
            WorkerFailure::Remote(code) if code == "upload_expired" => {
                if matches!(self.phase, UploadPhase::Publish) {
                    // The sweep may reclaim a completed upload whose blob was
                    // never published (F-030). The publish is refused 410; the
                    // manifest is re-reserved once from the spool copy.
                    self.reset_publish_expired(journal, files, spool_dir, &code)
                } else {
                    self.reset_expired(journal, files, spool_dir, &code)
                }
            }
            WorkerFailure::Remote(code)
                if matches!(
                    code.as_str(),
                    "not_found"
                        | "upload_not_complete"
                        | "upload_size_mismatch"
                        | "upload_digest_mismatch"
                        | "request_too_large"
                        | "insufficient_storage"
                        | "attachment_quota_exceeded"
                        | "invalid_attachment_name"
                ) =>
            {
                self.fail(journal, files, spool_dir, &code);
                true
            }
            WorkerFailure::Unavailable => self.resume_after_break(journal, files, spool_dir),
            WorkerFailure::Uncertain => {
                // The publish may have committed; the receipt reconciliation
                // settles it and keeps the spool copy (S5-R4).
                let _ = messages::mark_state(
                    journal.connection(),
                    &self.channel_id,
                    &self.agent_id,
                    &self.operation_id,
                    "uncertain",
                    None,
                );
                self.phase = UploadPhase::Done;
                true
            }
            WorkerFailure::ReauthRequired
            | WorkerFailure::Locked
            | WorkerFailure::MissingSecret => {
                self.next_attempt = Instant::now() + WORKER_RETRY_BACKOFF;
                let _ = profiles;
                let _ = workers;
                let _ = sessions;
                let _ = lifecycle;
                false
            }
            WorkerFailure::Remote(code) => {
                self.fail(journal, files, spool_dir, &code);
                true
            }
            _ => {
                self.fail(journal, files, spool_dir, "remote_unavailable");
                true
            }
        }
    }

    fn resume_after_break(
        &mut self,
        journal: &mut Journal,
        files: &FilePool,
        spool_dir: &Spool,
    ) -> bool {
        self.attempts = self.attempts.saturating_add(1);
        if self.attempts > 12 {
            self.fail(journal, files, spool_dir, "remote_unavailable");
            return true;
        }
        self.phase = UploadPhase::Status;
        self.next_attempt = Instant::now() + WORKER_RETRY_BACKOFF;
        false
    }

    /// Reset one entry after the server reported its reservation expired. The
    /// same operation and manifest index re-reserve at offset zero and discard
    /// the stale stage. One reset is allowed; a second expiry, or an outbox row
    /// that has itself expired, fails the send and releases its spool copy
    /// (S5-R4). Without this a send that paused for more than 24 hours could
    /// never upload again.
    fn reset_expired(
        &mut self,
        journal: &mut Journal,
        files: &FilePool,
        spool_dir: &Spool,
        code: &str,
    ) -> bool {
        let queue_expired =
            messages::queue_expired(journal.connection(), &self.operation_id).unwrap_or(true);
        let already_reset = self
            .entries
            .get(self.current)
            .is_none_or(|entry| entry.expired_resets >= 1);
        if queue_expired || already_reset {
            self.fail(journal, files, spool_dir, code);
            return true;
        }
        let manifest_index = self.entries[self.current].manifest_index;
        {
            let entry = &mut self.entries[self.current];
            entry.upload_id = None;
            entry.offset = 0;
            entry.state = "reserved".to_owned();
            entry.expires_at = None;
            entry.expired_resets = 1;
        }
        if messages::reset_progress(
            journal.connection(),
            &self.channel_id,
            &self.agent_id,
            &self.operation_id,
            manifest_index,
        )
        .is_err()
        {
            self.fail(journal, files, spool_dir, "journal_error");
            return true;
        }
        self.attempts = 0;
        self.phase = UploadPhase::Reserve;
        self.next_attempt = Instant::now();
        false
    }

    /// Re-reserve the whole manifest once after a publish is refused
    /// `upload_expired`. The sweep reclaims every completed-but-unpublished
    /// upload past the grace period (F-030), so every entry of the manifest may
    /// have lost its server reservation. The spool copy still exists before
    /// accept (S5-R4), so each entry is uploaded again. A second publish expiry,
    /// or an outbox row that has itself expired, fails the send and releases the
    /// spool copies.
    fn reset_publish_expired(
        &mut self,
        journal: &mut Journal,
        files: &FilePool,
        spool_dir: &Spool,
        code: &str,
    ) -> bool {
        let queue_expired =
            messages::queue_expired(journal.connection(), &self.operation_id).unwrap_or(true);
        if queue_expired || self.publish_resets >= 1 {
            self.fail(journal, files, spool_dir, code);
            return true;
        }
        self.publish_resets = 1;
        let manifest_indices: Vec<i64> = self
            .entries
            .iter_mut()
            .map(|entry| {
                entry.upload_id = None;
                entry.offset = 0;
                entry.state = "reserved".to_owned();
                entry.expires_at = None;
                entry.manifest_index
            })
            .collect();
        for manifest_index in manifest_indices {
            if messages::reset_progress(
                journal.connection(),
                &self.channel_id,
                &self.agent_id,
                &self.operation_id,
                manifest_index,
            )
            .is_err()
            {
                self.fail(journal, files, spool_dir, "journal_error");
                return true;
            }
        }
        self.current = 0;
        self.phase = UploadPhase::Reserve;
        self.attempts = 0;
        self.next_attempt = Instant::now();
        false
    }

    fn advance_entry(&mut self) {
        self.current += 1;
        if self.current >= self.entries.len() {
            self.phase = UploadPhase::Publish;
        } else {
            self.phase = UploadPhase::Reserve;
        }
        self.attempts = 0;
    }

    fn hold(&mut self, journal: &mut Journal, reason: &str, archived: bool) {
        if let Ok(Some(entry)) = messages::queue_entry(journal.connection(), &self.operation_id) {
            let held = if archived {
                messages::hold_draft_archived(journal.connection_mut(), &entry)
            } else {
                messages::hold_draft(journal.connection_mut(), &entry, reason)
            };
            if held.is_ok() {
                // The held draft keeps the spool copy and upload_progress so a
                // resubmit resumes from the durable offset (S5-R4).
            }
        }
        self.phase = UploadPhase::Done;
    }

    fn fail(&mut self, journal: &mut Journal, files: &FilePool, spool_dir: &Spool, code: &str) {
        let _ = messages::mark_state(
            journal.connection(),
            &self.channel_id,
            &self.agent_id,
            &self.operation_id,
            "failed",
            Some(code),
        );
        let ids: Vec<String> = self
            .entries
            .iter()
            .map(|entry| entry.spool_id.clone())
            .collect();
        // A failed or expired send deletes its spool copies and its durable
        // progress (S5-R4); only an accepted publish or a held draft keeps it.
        spool::release(journal.connection(), files, spool_dir, &ids);
        let _ = messages::clear_progress(
            journal.connection(),
            &self.channel_id,
            &self.agent_id,
            &self.operation_id,
        );
        self.phase = UploadPhase::Done;
    }
}

/// Delete the spool copies and progress of an expired queued attachment send.
/// `expire_queued` marks the row failed; this removes the only local copy and
/// its durable offsets (S5-R4).
fn release_expired_uploads(journal: &Journal, files: &FilePool, spool_dir: &Spool) {
    let Ok(operations) = messages::expired_upload_operations(journal.connection()) else {
        return;
    };
    for (channel_id, agent_id, operation_id) in operations {
        let Ok(progress) = messages::upload_progress_rows(
            journal.connection(),
            &channel_id,
            &agent_id,
            &operation_id,
        ) else {
            continue;
        };
        let ids: Vec<String> = progress.into_iter().map(|entry| entry.spool_id).collect();
        spool::release(journal.connection(), files, spool_dir, &ids);
        let _ =
            messages::clear_progress(journal.connection(), &channel_id, &agent_id, &operation_id);
    }
}

/// Schedule uploads for every queued operation with unfinished progress. It
/// resumes after a restart or a broken link; a profile that is not signed in is
/// skipped until the next tick (S5-R2).
fn resume_uploads(
    journal: &Journal,
    profiles: &ProfileRuntime,
    pending_uploads: &mut Vec<PendingUpload>,
    limit: usize,
) {
    if limit == 0 {
        return;
    }
    let Ok(operations) = messages::pending_upload_operations(journal.connection()) else {
        return;
    };
    for operation in operations {
        if pending_uploads.len() >= limit {
            break;
        }
        if pending_uploads
            .iter()
            .any(|upload| upload.operation_id == operation.operation_id)
        {
            continue;
        }
        if !profile_sendable(journal.connection(), profiles, &operation.profile_id) {
            continue;
        }
        let Ok(progress) = messages::upload_progress_rows(
            journal.connection(),
            &operation.channel_id,
            &operation.sender_agent_id,
            &operation.operation_id,
        ) else {
            continue;
        };
        if progress.is_empty() {
            continue;
        }
        pending_uploads.push(PendingUpload::from_operation(
            operation,
            String::new(),
            progress,
        ));
    }
}

fn invalid_payload() -> ErrorBody {
    ErrorBody::new(
        "invalid_payload",
        false,
        "The request payload is invalid or contains unsupported fields.",
    )
}

fn invalid_parent() -> ErrorBody {
    ErrorBody::new(
        "invalid_parent",
        false,
        "The reply target is unknown or in another thread.",
    )
}

/// Hash one local spool file on the file pool. The service thread never hashes
/// a file itself (S5-R3); it only waits for the bounded pool, never holding a
/// journal transaction.
fn hash_spool_file(files: &FilePool, path: &Path) -> Result<(u64, String), FileFailure> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match files.hash_file(path) {
            Ok(receiver) => return receiver.recv().map_err(|_| FileFailure::Io)?,
            Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(2)),
            Err(_) => return Err(FileFailure::Io),
        }
    }
}

/// Check the explicit evidence list of a resolution against this client's own
/// journal (S5-R5). Every reference must be a committed attachment of a message
/// in the same channel and thread; a remote attachment must already be
/// `verified` (hydrated and hash-checked locally), and a local spool file is
/// re-hashed on the file pool. A missing, changed, unhydrated or corrupt
/// attachment refuses `evidence_unverified` before any server call.
fn check_resolution_evidence(
    journal: &Journal,
    files: &FilePool,
    spool: &Spool,
    context: &bindings::Context,
    fields: &Map<String, Value>,
) -> Result<(Vec<attachments::EvidenceRef>, Option<String>), ErrorBody> {
    let evidence = match fields.get("evidence") {
        None | Some(Value::Null) => Vec::new(),
        Some(value) => attachments::parse_evidence(value)?,
    };
    if evidence.is_empty() {
        return Ok((Vec::new(), None));
    }
    let parent_id = fields
        .get("parent_id")
        .and_then(Value::as_str)
        .ok_or_else(invalid_payload)?;
    let thread_id =
        attachments::message_thread(journal.connection(), &context.channel_id, parent_id)?
            .ok_or_else(invalid_parent)?;

    for item in &evidence {
        let item_thread = attachments::message_thread(
            journal.connection(),
            &context.channel_id,
            &item.message_id,
        )?
        .ok_or_else(attachments::evidence_unverified)?;
        if item_thread != thread_id {
            return Err(attachments::evidence_unverified());
        }
        let row = attachments::load_attachment(
            journal.connection(),
            &context.channel_id,
            &item.message_id,
            item.file_id,
        )?
        .ok_or_else(attachments::evidence_unverified)?;
        match row.origin.as_str() {
            "local" => {
                let spool_id = row
                    .spool_id
                    .as_deref()
                    .ok_or_else(attachments::evidence_unverified)?;
                let path = spool.file_path(spool_id);
                match hash_spool_file(files, &path) {
                    Ok((size, sha256)) if size == row.size_bytes && sha256 == row.sha256 => {
                        attachments::mark_verified(
                            journal.connection(),
                            &context.channel_id,
                            &item.message_id,
                            item.file_id,
                            None,
                        )?;
                    }
                    Ok((size, _)) if size != row.size_bytes => {
                        attachments::mark_corrupt(
                            journal.connection(),
                            &context.channel_id,
                            &item.message_id,
                            item.file_id,
                            attachments::SIZE_MISMATCH,
                            None,
                        )?;
                        return Err(attachments::evidence_unverified());
                    }
                    Ok(_) => {
                        attachments::mark_corrupt(
                            journal.connection(),
                            &context.channel_id,
                            &item.message_id,
                            item.file_id,
                            attachments::DIGEST_MISMATCH,
                            None,
                        )?;
                        return Err(attachments::evidence_unverified());
                    }
                    Err(_) => {
                        attachments::mark_corrupt(
                            journal.connection(),
                            &context.channel_id,
                            &item.message_id,
                            item.file_id,
                            attachments::MISSING_LOCAL_FILE,
                            None,
                        )?;
                        return Err(attachments::evidence_unverified());
                    }
                }
            }
            "remote" => {
                if row.state != attachments::VerificationState::Verified.as_str() {
                    return Err(attachments::evidence_unverified());
                }
                let present = row
                    .cache_path
                    .as_deref()
                    .map(Path::new)
                    .is_some_and(Path::exists);
                if !present {
                    attachments::mark_corrupt(
                        journal.connection(),
                        &context.channel_id,
                        &item.message_id,
                        item.file_id,
                        attachments::MISSING_LOCAL_FILE,
                        None,
                    )?;
                    return Err(attachments::evidence_unverified());
                }
            }
            _ => return Err(attachments::evidence_unverified()),
        }
    }
    // Record the time the last referenced file was verified, not the time the
    // check began: the event payload's boundary is the completed hash.
    let verified_at: String = journal
        .connection()
        .query_row("SELECT strftime('%Y-%m-%dT%H:%M:%SZ', 'now')", [], |row| {
            row.get(0)
        })
        .map_err(|_| bindings::journal_error())?;
    Ok((evidence, Some(verified_at)))
}

/// The documented `agent attachment` envelope for one row. A corrupt or
/// hydrating row never carries a `path`.
#[allow(clippy::too_many_arguments)] // The context, grant and row are explicit.
fn attachment_envelope(
    request_id: &str,
    context: &bindings::Context,
    grant: &Grant,
    journal: &Journal,
    message_id: &str,
    file_id: i64,
    row: &attachments::AttachmentRow,
    path: Option<&Path>,
) -> Envelope {
    let mut data = json!({
        "message_id": message_id,
        "file_id": file_id,
        "name": row.name,
        "size_bytes": row.size_bytes,
        "sha256": row.sha256,
        "state": row.state,
    });
    if let Some(error) = &row.error {
        data["error"] = json!(error);
    }
    if row.state == attachments::VerificationState::Hydrating.as_str() {
        data["offset"] = json!(row.download_offset());
    }
    if let Some(path) = path {
        data["path"] = json!(path.to_string_lossy().to_string());
    }
    Envelope::success(
        request_id.to_owned(),
        context_with_session(context, grant, journal),
        data,
    )
}

/// Start one explicit hydration of a remote attachment. The row becomes
/// `hydrating` in one short transaction, the worker streams into the private
/// cache through the file pool, and the pending entry settles the row. A second
/// request while the row is hydrating returns its progress instead of starting
/// a second download.
#[allow(clippy::too_many_arguments)] // The dispatch state is explicit.
fn start_hydration(
    journal: &mut Journal,
    profiles: &ProfileRuntime,
    workers: &mut WorkerRegistry,
    files: &FilePool,
    spool: &Spool,
    request_id: String,
    context: bindings::Context,
    grant: Grant,
    message_id: &str,
    file_id: i64,
) -> DispatchResult {
    let reply = |error: ErrorBody| DispatchResult::Reply(failure(request_id.clone(), error), false);
    let row = match attachments::load_attachment(
        journal.connection(),
        &context.channel_id,
        message_id,
        file_id,
    ) {
        Ok(Some(row)) => row,
        Ok(None) => return reply(attachments::attachment_not_found()),
        Err(error) => return reply(error),
    };
    // A local attachment is the only copy of its bytes. Re-hash the spool file
    // on the file pool; a restored file becomes verified again, while a changed
    // or missing one is recorded corrupt and refused (S5-R3, S5-R5).
    if row.origin == "local" {
        let Some(path) = row
            .spool_id
            .as_deref()
            .map(|spool_id| spool.file_path(spool_id))
        else {
            let _ = attachments::mark_corrupt(
                journal.connection(),
                &context.channel_id,
                message_id,
                file_id,
                attachments::MISSING_LOCAL_FILE,
                None,
            );
            return reply(attachments::attachment_not_verified());
        };
        if !path.exists() {
            let _ = attachments::mark_corrupt(
                journal.connection(),
                &context.channel_id,
                message_id,
                file_id,
                attachments::MISSING_LOCAL_FILE,
                None,
            );
            return reply(attachments::attachment_not_verified());
        }
        match hash_spool_file(files, &path) {
            Ok((size, sha256)) if size == row.size_bytes && sha256 == row.sha256 => {
                let _ = attachments::mark_verified(
                    journal.connection(),
                    &context.channel_id,
                    message_id,
                    file_id,
                    None,
                );
                // Reload so a row retried from `corrupt` reports `verified`.
                let row = attachments::load_attachment(
                    journal.connection(),
                    &context.channel_id,
                    message_id,
                    file_id,
                )
                .ok()
                .flatten()
                .unwrap_or(row);
                return DispatchResult::Reply(
                    attachment_envelope(
                        &request_id,
                        &context,
                        &grant,
                        journal,
                        message_id,
                        file_id,
                        &row,
                        Some(&path),
                    ),
                    false,
                );
            }
            Ok((size, _)) => {
                let _ = attachments::mark_corrupt(
                    journal.connection(),
                    &context.channel_id,
                    message_id,
                    file_id,
                    if size == row.size_bytes {
                        attachments::DIGEST_MISMATCH
                    } else {
                        attachments::SIZE_MISMATCH
                    },
                    None,
                );
                return reply(attachments::attachment_not_verified());
            }
            Err(_) => {
                let _ = attachments::mark_corrupt(
                    journal.connection(),
                    &context.channel_id,
                    message_id,
                    file_id,
                    attachments::MISSING_LOCAL_FILE,
                    None,
                );
                return reply(attachments::attachment_not_verified());
            }
        }
    }

    let state = attachments::VerificationState::parse(&row.state);
    match state {
        Some(attachments::VerificationState::Verified) => {
            let Some(path) = row.cache_path.as_deref().map(PathBuf::from) else {
                let _ = attachments::mark_corrupt(
                    journal.connection(),
                    &context.channel_id,
                    message_id,
                    file_id,
                    attachments::MISSING_LOCAL_FILE,
                    None,
                );
                return reply(attachments::attachment_not_verified());
            };
            if !path.exists() {
                let _ = attachments::mark_corrupt(
                    journal.connection(),
                    &context.channel_id,
                    message_id,
                    file_id,
                    attachments::MISSING_LOCAL_FILE,
                    None,
                );
                return reply(attachments::attachment_not_verified());
            }
            // Re-hash the cached file on the file pool. A file that changed
            // since verification is quarantined/recorded and refused, never
            // returned as verified (S5-R3, S5-R5).
            match hash_spool_file(files, &path) {
                Ok((size, sha256)) if size == row.size_bytes && sha256 == row.sha256 => {}
                Ok((size, _)) => {
                    // A cache file that changed after verification is corrupt
                    // and must leave the valid cache path. Move it into the
                    // quarantine root before recording the state; if the move
                    // fails, remove it so corrupt bytes are never exposed.
                    let nonce = Uuid::new_v4().to_string();
                    let destination = attachments::quarantine_file(
                        spool.state_dir(),
                        &context.channel_id,
                        message_id,
                        file_id,
                        &nonce,
                    );
                    let quarantined = match files.quarantine(&path, &destination) {
                        Ok(receiver) => matches!(receiver.recv(), Ok(Ok(()))),
                        Err(_) => false,
                    };
                    if !quarantined {
                        files.remove(&path);
                    }
                    let cache_path = quarantined.then(|| destination.to_string_lossy().to_string());
                    let _ = attachments::mark_corrupt(
                        journal.connection(),
                        &context.channel_id,
                        message_id,
                        file_id,
                        if size == row.size_bytes {
                            attachments::DIGEST_MISMATCH
                        } else {
                            attachments::SIZE_MISMATCH
                        },
                        cache_path.as_deref(),
                    );
                    return reply(attachments::attachment_not_verified());
                }
                Err(_) => {
                    let _ = attachments::mark_corrupt(
                        journal.connection(),
                        &context.channel_id,
                        message_id,
                        file_id,
                        attachments::MISSING_LOCAL_FILE,
                        None,
                    );
                    return reply(attachments::attachment_not_verified());
                }
            }
            return DispatchResult::Reply(
                attachment_envelope(
                    &request_id,
                    &context,
                    &grant,
                    journal,
                    message_id,
                    file_id,
                    &row,
                    Some(&path),
                ),
                false,
            );
        }
        Some(attachments::VerificationState::Hydrating) => {
            return DispatchResult::Reply(
                attachment_envelope(
                    &request_id,
                    &context,
                    &grant,
                    journal,
                    message_id,
                    file_id,
                    &row,
                    None,
                ),
                false,
            );
        }
        Some(attachments::VerificationState::Remote | attachments::VerificationState::Corrupt) => {}
        None => return reply(attachments::attachment_not_verified()),
    }
    let profile_id = match remote_profile(journal.connection(), profiles, &context) {
        Ok(Some(profile_id)) => profile_id,
        Ok(None) => return reply(ErrorBody::remote_unavailable()),
        Err(error) => return reply(error),
    };
    let remote_channel_id = match context.remote_channel_id.clone() {
        Some(channel_id) => channel_id,
        None => return reply(ErrorBody::remote_unavailable()),
    };
    if attachments::prepare_cache(spool.state_dir()).is_err() {
        return reply(attachments::local_write_failed());
    }
    // A retry replaces the previous corrupt record. Only a corrupt row is
    // cleaned here: a verified file is never removed because its state is not
    // `corrupt`. Both a quarantined file and a changed file still inside the
    // valid cache path are removed before the fresh download starts.
    if row.state == attachments::VerificationState::Corrupt.as_str()
        && let Some(previous) = row.cache_path.as_deref()
        && Path::new(previous).starts_with(spool.state_dir().join(attachments::CACHE_DIR))
    {
        files.remove(Path::new(previous));
    }
    if !matches!(
        attachments::mark_hydrating(
            journal.connection(),
            &context.channel_id,
            message_id,
            file_id
        ),
        Ok(true)
    ) {
        // Another path settled the row first; report its current state.
        return match attachments::load_attachment(
            journal.connection(),
            &context.channel_id,
            message_id,
            file_id,
        ) {
            Ok(Some(row)) => DispatchResult::Reply(
                attachment_envelope(
                    &request_id,
                    &context,
                    &grant,
                    journal,
                    message_id,
                    file_id,
                    &row,
                    None,
                ),
                false,
            ),
            Ok(None) => reply(attachments::attachment_not_found()),
            Err(error) => reply(error),
        };
    }
    let nonce = Uuid::new_v4().to_string();
    if attachments::prepare_cache_channel(spool.state_dir(), &context.channel_id).is_err() {
        return reply(ErrorBody::new(
            "download_failed",
            true,
            "The attachment cache directory could not be prepared.",
        ));
    }
    let temp = attachments::cache_temp_file(spool.state_dir(), &context.channel_id, &nonce);
    let final_path =
        attachments::cache_file(spool.state_dir(), &context.channel_id, message_id, file_id);
    let quarantine_path = attachments::quarantine_file(
        spool.state_dir(),
        &context.channel_id,
        message_id,
        file_id,
        &nonce,
    );
    let receiver = workers.submit(
        &profile_id,
        WorkerRequest::DownloadAttachment {
            channel_id: context.channel_id.clone(),
            remote_channel_id,
            message_id: message_id.to_owned(),
            attachment_index: file_id,
            temp,
            final_path,
            quarantine_path,
            expected_size: row.size_bytes,
            expected_sha256: row.sha256.clone(),
            offset: 0,
        },
    );
    match receiver {
        Some(receiver) => DispatchResult::DeferredHydration(Box::new(PendingHydration {
            request_id,
            connection: None,
            deadline: Instant::now() + Duration::from_secs(600),
            timed_out: false,
            channel_id: context.channel_id.clone(),
            message_id: message_id.to_owned(),
            attachment_index: file_id,
            context,
            grant,
            receiver: Some(receiver),
            outcome: None,
        })),
        None => {
            let _ = attachments::mark_corrupt(
                journal.connection(),
                &context.channel_id,
                message_id,
                file_id,
                "download_failed",
                None,
            );
            reply(ErrorBody::remote_unavailable())
        }
    }
}

enum DispatchResult {
    Reply(Envelope, bool),
    Deferred(Box<DeferredRemote>),
    /// A local attachment send: the file pool copies while the accept loop
    /// keeps answering other requests.
    DeferredAttach(Box<PendingAttach>),
    /// An explicit hydration of a remote attachment: the worker streams into
    /// the cache through the file pool while the accept loop keeps answering.
    DeferredHydration(Box<PendingHydration>),
    /// A bounded `wait` (F-049): the accept loop keeps answering while the
    /// daemon polls the journal for the caller's next addressed item.
    DeferredWait(Box<PendingWait>),
    /// Answer the local command now, then poll background session jobs.
    ReplyThenBackground(Envelope, bool, Vec<DeferredRemote>),
}

#[allow(clippy::too_many_arguments)] // The injected runtime state is passed explicitly; grouping hides the daemon wiring.
fn handle_connection(
    connection: &mut Connection,
    journal: &mut Journal,
    lifecycle: &mut Lifecycle,
    sessions: &mut Sessions,
    store: &dyn CredentialStore,
    profiles: &mut ProfileRuntime,
    workers: &mut WorkerRegistry,
    preflight: &mut HashMap<String, Preflight>,
    sync_runtime: &mut SyncRuntime,
    files: &FilePool,
    spool_dir: &Spool,
    coordination: &mut snapshot::CoordinationCache,
    wake: Option<&crate::wake::WakeSupervisor>,
) -> DispatchResult {
    let buffer = match connection.recv(REQUEST_LIMIT) {
        Ok(buffer) => buffer,
        Err(ipc::Error::InvalidState(_)) => {
            return DispatchResult::Reply(
                failure(domain::request_id(), request_too_large()),
                false,
            );
        }
        Err(_) => {
            return DispatchResult::Reply(failure(domain::request_id(), invalid_request()), false);
        }
    };
    let value: Value = match serde_json::from_slice(&buffer) {
        Ok(value) => value,
        Err(_) => {
            return DispatchResult::Reply(failure(domain::request_id(), invalid_request()), false);
        }
    };
    dispatch_async(
        &value,
        journal,
        lifecycle,
        sessions,
        store,
        profiles,
        workers,
        preflight,
        sync_runtime,
        files,
        spool_dir,
        coordination,
        wake,
    )
}

#[allow(clippy::too_many_arguments)] // Mirrors handle_connection; the injected state is explicit.
fn dispatch_async(
    value: &Value,
    journal: &mut Journal,
    lifecycle: &mut Lifecycle,
    sessions: &mut Sessions,
    store: &dyn CredentialStore,
    profiles: &mut ProfileRuntime,
    workers: &mut WorkerRegistry,
    preflight: &mut HashMap<String, Preflight>,
    sync_runtime: &mut SyncRuntime,
    files: &FilePool,
    spool_dir: &Spool,
    coordination: &mut snapshot::CoordinationCache,
    wake: Option<&crate::wake::WakeSupervisor>,
) -> DispatchResult {
    let request_id = match value.get("request_id").and_then(Value::as_str) {
        Some(id) => match Uuid::parse_str(id) {
            Ok(uuid) => uuid.to_string(),
            Err(_) => {
                return DispatchResult::Reply(
                    failure(domain::request_id(), invalid_request()),
                    false,
                );
            }
        },
        None => {
            return DispatchResult::Reply(failure(domain::request_id(), invalid_request()), false);
        }
    };

    if value.get("version").and_then(Value::as_u64) != Some(PROTOCOL_VERSION) {
        return DispatchResult::Reply(
            failure(request_id, ErrorBody::unsupported_protocol()),
            false,
        );
    }

    let command = match value.get("command").and_then(Value::as_str) {
        Some(command) => command,
        None => return DispatchResult::Reply(failure(request_id, invalid_request()), false),
    };

    let agent_command = matches!(
        command,
        "context"
            | "send"
            | "reply"
            | "resolve"
            | "inbox"
            | "thread"
            | "receipt"
            | "wait"
            | "attachment"
            | "claim"
            | "renew"
            | "release"
            | "effect_record"
            | "effect_resolve"
            | "agent_coordination"
            | "agent_transition"
            | "agent_coordination_grant"
            | "agent_coordination_policy"
            | "agent_transition_preview"
            | "agent_transition_apply"
    );
    if !agent_command && value.get("session").is_some() {
        return DispatchResult::Reply(failure(request_id, ErrorBody::operator_forbidden()), false);
    }
    let session_token = value
        .get("session")
        .and_then(Value::as_str)
        .map(str::to_owned);
    // `receipt` is reused unchanged by an agent session and, without a session,
    // by the operator terminal reading a mutation receipt (F-038).
    if agent_command && session_token.is_none() && command != "receipt" {
        return DispatchResult::Reply(failure(request_id, ErrorBody::session_required()), false);
    }
    let session_token = session_token.unwrap_or_default();

    if let Some(result) = remote_command(
        command,
        value,
        &request_id,
        journal,
        profiles,
        workers,
        sessions,
        &session_token,
        coordination,
    ) {
        return result;
    }

    let mut pending_result: Option<DispatchResult> = None;
    let (envelope, stop) = match command {
        "wake_status" => {
            let result = (|| {
                reject_fields(
                    value,
                    &[
                        "version",
                        "request_id",
                        "command",
                        "binding",
                        "channel",
                        "profile",
                    ],
                )?;
                let binding = optional_uuid(value, "binding")?;
                let channel = optional_text(value, "channel", crate::names::MAX_LOOKUP_NAME)?;
                let profile = optional_text(value, "profile", 32)?;
                let mut channel_id: Option<String> = None;
                if let Some(channel) = &channel {
                    channel_id = Some(
                        bindings::resolve_channel(
                            journal.connection(),
                            channel,
                            profile.as_deref(),
                        )?
                        .channel_id,
                    );
                }
                let mut profile_id: Option<String> = None;
                if let Some(profile) = &profile {
                    if !client::validate_profile_name(profile) {
                        return Err(profile_invalid());
                    }
                    profile_id = Some(
                        profiles::find_by_name(journal.connection(), profile)
                            .map_err(profile_error_body)?
                            .ok_or_else(ErrorBody::unknown_profile)?
                            .profile_id,
                    );
                }
                crate::wake::status_value(
                    journal.connection(),
                    binding.as_deref(),
                    channel_id.as_deref(),
                    profile_id.as_deref(),
                )
            })();
            (command_result(request_id, result), false)
        }
        "wake_configure" => {
            let result = (|| {
                reject_fields(
                    value,
                    &[
                        "version",
                        "request_id",
                        "command",
                        "binding",
                        "enable",
                        "disable",
                        "host",
                        "launcher",
                        "launcher_args",
                        "coalesce",
                        "rate_limit",
                        "max_runtime",
                        "confirmed",
                    ],
                )?;
                let binding_id = field(value, "binding")?;
                if Uuid::parse_str(binding_id).is_err() {
                    return Err(invalid_request());
                }
                let enable = optional_switch(value, "enable")?;
                let disable = optional_switch(value, "disable")?;
                let host = optional_text(value, "host", 32)?;
                let launcher = optional_text(value, "launcher", 4096)?;
                let launcher_args: Vec<String> = match value.get("launcher_args") {
                    None | Some(Value::Null) => Vec::new(),
                    Some(Value::Array(items)) => {
                        let mut args = Vec::with_capacity(items.len());
                        for item in items {
                            let Some(arg) = item.as_str() else {
                                return Err(invalid_request());
                            };
                            if arg.len() > 4096
                                || arg.contains('\0')
                                || arg.chars().any(char::is_control)
                            {
                                return Err(invalid_request());
                            }
                            args.push(arg.to_owned());
                        }
                        args
                    }
                    Some(_) => return Err(invalid_request()),
                };
                let request = crate::wake::ConfigureRequest {
                    binding_id,
                    enable,
                    disable,
                    host: host.as_deref(),
                    launcher: launcher.as_deref(),
                    launcher_args: &launcher_args,
                    coalesce_seconds: optional_i64(value, "coalesce")?,
                    rate_limit_per_hour: optional_i64(value, "rate_limit")?,
                    max_runtime_seconds: optional_i64(value, "max_runtime")?,
                    confirmed: optional_switch(value, "confirmed")?,
                };
                crate::wake::configure(journal.connection(), &request)
            })();
            (command_result(request_id, result), false)
        }
        "queue_list" => {
            let result = (|| {
                reject_fields(
                    value,
                    &["version", "request_id", "command", "channel", "profile"],
                )?;
                let channel = optional_text(value, "channel", crate::names::MAX_LOOKUP_NAME)?;
                if let Some(channel) = &channel
                    && !crate::names::is_valid_lookup_name(channel)
                {
                    return Err(invalid_name());
                }
                let profile = optional_text(value, "profile", 32)?;
                if let Some(profile) = &profile
                    && !client::validate_profile_name(profile)
                {
                    return Err(profile_invalid());
                }
                let _ = messages::expire_queued(journal.connection());
                release_expired_uploads(journal, files, spool_dir);
                spool::reclaim(journal.connection(), files, spool_dir);
                messages::queue_values(journal.connection(), channel.as_deref(), profile.as_deref())
            })();
            (command_result(request_id, result), false)
        }
        "queue_discard" => {
            let result = (|| {
                reject_fields(value, &["version", "request_id", "command", "operation_id"])?;
                let operation_id = field(value, "operation_id")?;
                let value = messages::discard(journal.connection_mut(), operation_id)?;
                // A discarded held draft or queued row loses its spool rows and
                // files; a local message keeps them through message_attachments.
                spool::reclaim(journal.connection(), files, spool_dir);
                Ok(value)
            })();
            (command_result(request_id, result), false)
        }
        "history_preview" => {
            pending_result = Some(history_preview_command(
                value,
                &request_id,
                journal,
                profiles,
                workers,
                sync_runtime,
            ));
            (success(domain::request_id(), Value::Null), false)
        }
        "history_apply" => {
            pending_result = Some(history_apply_command(
                value,
                &request_id,
                journal,
                sync_runtime,
                files,
                spool_dir,
            ));
            (success(domain::request_id(), Value::Null), false)
        }
        "history_retrieve" => {
            pending_result = Some(history_retrieve_command(
                value,
                &request_id,
                journal,
                profiles,
                workers,
            ));
            (success(domain::request_id(), Value::Null), false)
        }
        "history_policy" => {
            pending_result = Some(history_policy_command(
                value,
                &request_id,
                journal,
                profiles,
                workers,
            ));
            (success(domain::request_id(), Value::Null), false)
        }
        "history_policy_status" => {
            pending_result = Some(history_policy_status_command(
                value,
                &request_id,
                journal,
                profiles,
                workers,
            ));
            (success(domain::request_id(), Value::Null), false)
        }
        "status" => match journal.schema_version() {
            Ok(schema_version) => {
                let preferences = lifecycle.preferences();
                (
                    success(
                        request_id,
                        json!({
                            "state": "running",
                            "pid": std::process::id(),
                            "schema_version": schema_version,
                            "paused": preferences.paused,
                            "manual_stop": preferences.manual_stop,
                        }),
                    ),
                    false,
                )
            }
            Err(_) => (failure(request_id, bindings::journal_error()), false),
        },
        "state" => match journal.schema_version() {
            Ok(schema_version) => {
                let preferences = lifecycle.preferences();
                (
                    success(
                        request_id,
                        json!({
                            "state": "running",
                            "pid": std::process::id(),
                            "schema_version": schema_version,
                            "paused": preferences.paused,
                            "manual_stop": preferences.manual_stop,
                            "installed_at_login": installed_at_login(),
                        }),
                    ),
                    false,
                )
            }
            Err(_) => (failure(request_id, bindings::journal_error()), false),
        },
        "pause" => match lifecycle.set_paused(true) {
            Ok(()) => (
                success(
                    request_id,
                    lifecycle_value_data("running", lifecycle.preferences(), installed_at_login()),
                ),
                false,
            ),
            Err(_) => (failure(request_id, lifecycle_error()), false),
        },
        "resume" => match lifecycle.set_paused(false) {
            Ok(()) => (
                success(
                    request_id,
                    lifecycle_value_data("running", lifecycle.preferences(), installed_at_login()),
                ),
                false,
            ),
            Err(_) => (failure(request_id, lifecycle_error()), false),
        },
        "stop" => match lifecycle.set_manual_stop(true) {
            Ok(()) => (
                success(
                    request_id,
                    lifecycle_value_data("stopped", lifecycle.preferences(), installed_at_login()),
                ),
                true,
            ),
            Err(_) => (failure(request_id, lifecycle_error()), false),
        },
        "session_launch" => {
            let result = (|| {
                if !cfg!(target_os = "linux") {
                    return Err(ErrorBody::unsupported_platform());
                }
                reject_fields(
                    value,
                    &[
                        "version",
                        "request_id",
                        "command",
                        "binding_id",
                        "ttl_seconds",
                    ],
                )?;
                let binding_id = field(value, "binding_id")?;
                let ttl_seconds = match value.get("ttl_seconds") {
                    Some(ttl) => ttl.as_u64().ok_or_else(ErrorBody::invalid_ttl)?,
                    None => session::DEFAULT_TTL_SECONDS,
                };
                let context = bindings::binding_context(journal.connection(), binding_id)?;
                let identity = match &context.profile_id {
                    None => session::Identity::local(&state_dir().map_err(|_| {
                        ErrorBody::new(
                            "invalid_state_directory",
                            false,
                            "The state directory is unavailable.",
                        )
                    })?),
                    Some(profile_id) => {
                        let profile = profiles::find_by_id(journal.connection(), profile_id)
                            .map_err(profile_error_body)?
                            .ok_or_else(|| {
                                ErrorBody::new(
                                    "unknown_profile",
                                    false,
                                    "The profile is not available.",
                                )
                            })?;
                        session::Identity::remote(
                            profile.account_id.as_deref(),
                            profile.device_id.as_deref(),
                        )
                    }
                };
                let (grant, capability) = sessions.create(&context, &identity, ttl_seconds)?;
                let expires_in_seconds = grant.expires_in_seconds();
                let expires_at = grant.expires_at_epoch;
                Ok(json!({
                    "session_id": grant.session_id,
                    "instance_id": grant.instance_id,
                    "binding_id": grant.binding_id,
                    "channel_id": grant.channel_id,
                    "channel": grant.channel,
                    "generation": grant.generation,
                    "agent_id": grant.agent_id,
                    "agent": grant.agent,
                    "root": grant.root,
                    "actions": grant.actions,
                    "expires_in_seconds": expires_in_seconds,
                    "expires_at": expires_at,
                    "capability": capability,
                }))
            })();
            (command_result(request_id, result), false)
        }
        "session_revoke" => {
            let result = (|| {
                if !cfg!(target_os = "linux") {
                    return Err(ErrorBody::unsupported_platform());
                }
                reject_fields(value, &["version", "request_id", "command", "session_id"])?;
                let session_id = field(value, "session_id")?;
                let binding = sessions.binding_for(session_id);
                let changed = sessions.revoke(session_id)?;
                // F-051: a revoke cancels pending wakes of that binding.
                if changed && let Some(binding) = binding {
                    let _ = crate::wake::cancel_binding(
                        journal.connection(),
                        &binding,
                        crate::wake::CLASS_SESSION_REVOKED,
                    );
                }
                Ok(json!({
                    "session_id": session_id,
                    "revoked": true,
                    "changed": changed,
                }))
            })();
            (command_result(request_id, result), false)
        }
        "snapshot" => {
            let result = (|| {
                reject_fields(value, &["version", "request_id", "command"])?;
                let state = state_dir().map_err(|_| {
                    ErrorBody::new(
                        "invalid_state_directory",
                        false,
                        "The state directory is unavailable.",
                    )
                })?;
                let mut snapshot =
                    snapshot::snapshot(journal.connection(), profiles, &state, coordination)?;
                if let Some(channels) = snapshot.get_mut("channels").and_then(Value::as_array_mut) {
                    for channel in channels {
                        let Some(channel_id) = channel
                            .get("channel_id")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                        else {
                            continue;
                        };
                        if let Some(head) = sync_runtime.heads.get(&channel_id) {
                            let last_seq =
                                channel.get("last_seq").and_then(Value::as_i64).unwrap_or(0);
                            channel["head_seq"] = json!(head.head_seq);
                            channel["lag"] = json!((head.head_seq - last_seq).max(0));
                            channel["last_sync"] = json!(head.last_sync);
                        }
                        if let Some(profile_id) = channel
                            .get("profile_id")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                        {
                            let info = sync_runtime.streams.get(&profile_id);
                            channel["stream"] =
                                json!(info.map(|info| info.state.clone()).unwrap_or_else(|| {
                                    crate::client::ws::StreamState::Polling.as_str().to_owned()
                                }));
                            channel["backoff_ms"] =
                                json!(info.map(|info| info.backoff_ms).unwrap_or(0));
                            channel["last_hint_at"] =
                                json!(info.and_then(|info| info.last_hint_at.clone()));
                            channel["next_poll"] =
                                json!(sync_runtime.poll_due.get(&channel_id).map(|at| {
                                    let remaining = at.saturating_duration_since(Instant::now());
                                    crate::server::events::rfc3339_utc(
                                        SystemTime::now() + remaining,
                                    )
                                }));
                        }
                    }
                }
                let preferences = lifecycle.preferences();
                if let Some(object) = snapshot.as_object_mut() {
                    object.insert("paused".into(), json!(preferences.paused));
                    object.insert("manual_stop".into(), json!(preferences.manual_stop));
                }
                Ok(snapshot)
            })();
            (command_result(request_id, result), false)
        }
        "channel_create" => {
            let result = (|| {
                reject_fields(
                    value,
                    &["version", "request_id", "command", "channel", "agent"],
                )?;
                let channel = field(value, "channel")?;
                let agent = field(value, "agent")?;
                bindings::create_channel(journal.connection_mut(), channel, agent)
            })();
            (command_result(request_id, result), false)
        }
        "channel_start" => {
            let result = (|| {
                reject_fields(
                    value,
                    &["version", "request_id", "command", "channel", "profile"],
                )?;
                let channel = field(value, "channel")?;
                let profile = optional_text(value, "profile", 32)?;
                bindings::set_channel_state(
                    journal.connection(),
                    channel,
                    profile.as_deref(),
                    "running",
                )
            })();
            match result {
                Ok(data) => {
                    let mut background = Vec::new();
                    if let Some(channel_id) = data.get("channel_id").and_then(Value::as_str) {
                        // An explicit start owes a tombstone probe and the
                        // retirement feed before its first replay (F-042/F-047).
                        sync_runtime.require_purge_check(channel_id);
                        sync_runtime.require_retirement_check(channel_id);
                        if let Some(deferred) =
                            session_background(journal, profiles, workers, channel_id, true)
                        {
                            background.push(deferred);
                        }
                        if let Ok(Some(target)) = sync::target(journal.connection(), channel_id)
                            && let Some(deferred) =
                                submit_sync(journal, profiles, workers, sync_runtime, &target)
                        {
                            background.push(deferred);
                        }
                    }
                    pending_result = Some(DispatchResult::ReplyThenBackground(
                        success(request_id, data),
                        false,
                        background,
                    ));
                    (success(domain::request_id(), Value::Null), false)
                }
                Err(error) => {
                    pending_result = Some(DispatchResult::Reply(failure(request_id, error), false));
                    (success(domain::request_id(), Value::Null), false)
                }
            }
        }
        "channel_stop" => {
            let result = (|| {
                reject_fields(
                    value,
                    &["version", "request_id", "command", "channel", "profile"],
                )?;
                let channel = field(value, "channel")?;
                let profile = optional_text(value, "profile", 32)?;
                bindings::set_channel_state(
                    journal.connection(),
                    channel,
                    profile.as_deref(),
                    "stopped",
                )
            })();
            match result {
                Ok(data) => {
                    let mut background = Vec::new();
                    if let Some(channel_id) = data.get("channel_id").and_then(Value::as_str) {
                        // F-051: a stop cancels every pending wake of this
                        // channel in the same short transaction as the stop.
                        let _ = crate::wake::cancel_channel(
                            journal.connection(),
                            channel_id,
                            crate::wake::CLASS_CHANNEL_STOPPED,
                        );
                        // Release claims before ending the session; a local stop
                        // never waits on the network (docs/experience.md).
                        background.extend(release_channel_leases(
                            journal, profiles, workers, channel_id,
                        ));
                        if let Some(deferred) =
                            session_background(journal, profiles, workers, channel_id, false)
                        {
                            background.push(deferred);
                        }
                    }
                    pending_result = Some(DispatchResult::ReplyThenBackground(
                        success(request_id, data),
                        false,
                        background,
                    ));
                    (success(domain::request_id(), Value::Null), false)
                }
                Err(error) => {
                    pending_result = Some(DispatchResult::Reply(failure(request_id, error), false));
                    (success(domain::request_id(), Value::Null), false)
                }
            }
        }
        "channel_detach" => {
            let result = (|| {
                reject_fields(
                    value,
                    &[
                        "version",
                        "request_id",
                        "command",
                        "channel",
                        "profile",
                        "keep_held",
                        "discard_pending",
                        "export",
                        "remove_cache",
                    ],
                )?;
                let channel = field(value, "channel")?;
                let profile = field(value, "profile")?;
                let options = bindings::DetachOptions {
                    keep_held: optional_switch(value, "keep_held")?,
                    discard_pending: optional_switch(value, "discard_pending")?,
                    export: optional_text(value, "export", 4096)?.map(PathBuf::from),
                    remove_cache: optional_switch(value, "remove_cache")?,
                };
                // `--keep-held` and `--discard-pending` are exclusive choices.
                // Refuse the pair before resolving the channel, capturing the
                // session target or touching the journal.
                if options.keep_held && options.discard_pending {
                    return Err(ErrorBody::invalid_request());
                }
                // The detach transaction deletes the binding rows and, with
                // `--remove-cache`, the local claim rows. Capture the remote
                // session target and active leases first so the best-effort
                // cleanup can still run after the reply (F-039, S5-R3).
                let resolved =
                    bindings::resolve_channel(journal.connection(), channel, Some(profile)).ok();
                // F-051: cancellation precedes the detach, which cascades the
                // wake rows with the bindings.
                if let Some(resolved) = resolved.as_ref() {
                    let _ = crate::wake::cancel_channel(
                        journal.connection(),
                        &resolved.channel_id,
                        crate::wake::CLASS_CHANNEL_STOPPED,
                    );
                }
                let target = resolved.as_ref().and_then(|resolved| {
                    bindings::remote_session_target(journal.connection(), &resolved.channel_id)
                        .ok()
                        .flatten()
                });
                let leases = resolved
                    .as_ref()
                    .map(|resolved| {
                        crate::claims::active_leases(journal.connection())
                            .unwrap_or_default()
                            .into_iter()
                            .filter(|lease| lease.channel_id == resolved.channel_id)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                let data = bindings::detach(
                    journal.connection_mut(),
                    spool_dir.state_dir(),
                    files,
                    spool_dir,
                    channel,
                    profile,
                    &options,
                )?;
                Ok((data, target, leases))
            })();
            match result {
                Ok((data, target, leases)) => {
                    let mut background = Vec::new();
                    if let Some(target) = target {
                        // A local detach never waits on the network: an offline
                        // or signed-out profile simply skips both steps.
                        background.extend(release_leases_for(
                            journal, profiles, workers, &target, &leases,
                        ));
                        if let Some(deferred) =
                            session_background_for(journal, profiles, workers, &target, false)
                        {
                            background.push(deferred);
                        }
                    }
                    pending_result = Some(DispatchResult::ReplyThenBackground(
                        success(request_id, data),
                        false,
                        background,
                    ));
                    (success(domain::request_id(), Value::Null), false)
                }
                Err(error) => {
                    pending_result = Some(DispatchResult::Reply(failure(request_id, error), false));
                    (success(domain::request_id(), Value::Null), false)
                }
            }
        }
        "channel_reattach" => {
            let result = (|| {
                reject_fields(
                    value,
                    &[
                        "version",
                        "request_id",
                        "command",
                        "channel",
                        "profile",
                        "root",
                        "agent",
                    ],
                )?;
                let channel = field(value, "channel")?;
                let profile = field(value, "profile")?;
                let root = optional_text(value, "root", 4096)?;
                let agent = optional_text(value, "agent", 32)?;
                bindings::reattach(
                    journal.connection_mut(),
                    channel,
                    profile,
                    root.as_deref(),
                    agent.as_deref(),
                )
            })();
            (command_result(request_id, result), false)
        }
        "bind" => {
            let result = (|| {
                reject_fields(
                    value,
                    &[
                        "version",
                        "request_id",
                        "command",
                        "path",
                        "channel",
                        "agent",
                        "profile",
                    ],
                )?;
                let path = field(value, "path")?;
                let channel = field(value, "channel")?;
                let agent = field(value, "agent")?;
                let profile = optional_text(value, "profile", 32)?;
                bindings::bind_path(
                    journal.connection_mut(),
                    path,
                    channel,
                    agent,
                    profile.as_deref(),
                )
            })();
            (command_result(request_id, result), false)
        }
        "roster" => {
            let result = (|| {
                reject_fields(
                    value,
                    &["version", "request_id", "command", "profile", "channel"],
                )?;
                let profile = optional_text(value, "profile", 32)?;
                let channel = optional_text(value, "channel", crate::names::MAX_LOOKUP_NAME)?;
                bindings::roster(journal.connection(), profile.as_deref(), channel.as_deref())
            })();
            (command_result(request_id, result), false)
        }
        "sync_status" => {
            let result = (|| {
                reject_fields(
                    value,
                    &["version", "request_id", "command", "profile", "channel"],
                )?;
                let profile = optional_text(value, "profile", 32)?;
                let channel = optional_text(value, "channel", crate::names::MAX_LOOKUP_NAME)?;
                sync::status(
                    journal.connection(),
                    profile.as_deref(),
                    channel.as_deref(),
                    sync_runtime,
                )
            })();
            (command_result(request_id, result), false)
        }
        "sync_repair" => {
            let result = (|| {
                reject_fields(
                    value,
                    &["version", "request_id", "command", "channel", "profile"],
                )?;
                let channel = field(value, "channel")?;
                let profile = optional_text(value, "profile", 32)?;
                let repaired = sync::repair(journal.connection(), channel, profile.as_deref())?;
                if let Some(id) = repaired.get("channel_id").and_then(Value::as_str) {
                    sync_runtime.bump_epoch(id);
                }
                Ok(repaired)
            })();
            match result {
                Ok(data) => {
                    let mut background = Vec::new();
                    if let Some(channel_id) = data.get("channel_id").and_then(Value::as_str)
                        && let Ok(Some(target)) = sync::target(journal.connection(), channel_id)
                        && let Some(deferred) =
                            submit_sync(journal, profiles, workers, sync_runtime, &target)
                    {
                        background.push(deferred);
                    }
                    pending_result = Some(DispatchResult::ReplyThenBackground(
                        success(request_id, data),
                        false,
                        background,
                    ));
                    (success(domain::request_id(), Value::Null), false)
                }
                Err(error) => {
                    pending_result = Some(DispatchResult::Reply(failure(request_id, error), false));
                    (success(domain::request_id(), Value::Null), false)
                }
            }
        }
        "profile_list" => {
            let result = (|| {
                reject_fields(value, &["version", "request_id", "command", "all"])?;
                let all = match value.get("all") {
                    None | Some(Value::Null) => false,
                    Some(Value::Bool(flag)) => *flag,
                    Some(_) => return Err(invalid_request()),
                };
                let values = profiles::profile_values(journal.connection(), profiles, all)
                    .map_err(profile_error_body)?;
                Ok(json!({"profiles": values}))
            })();
            (command_result(request_id, result), false)
        }
        "login_preflight" => {
            let result = (|| {
                reject_fields(
                    value,
                    &["version", "request_id", "command", "profile", "origin"],
                )?;
                let profile = field(value, "profile")?;
                if !client::validate_profile_name(profile) {
                    return Err(ClientError::InvalidProfile.to_error_body());
                }
                let origin = client::validate_origin(field(value, "origin")?)
                    .map_err(ClientError::to_error_body)?;

                let existing = profiles::find_by_name(journal.connection(), profile)
                    .map_err(profile_error_body)?;
                if existing
                    .as_ref()
                    .is_some_and(|row| row.desired_state == profiles::SIGNED_IN)
                {
                    return Err(ClientError::ProfileExists.to_error_body());
                }
                // Offer the previous device only for the same origin. The
                // server still decides whether to reuse it or create a new one.
                let previous_device_id = existing
                    .as_ref()
                    .filter(|row| row.origin == origin)
                    .and_then(|row| row.device_id.clone());

                if store.status() != StoreStatus::Available {
                    return Err(ClientError::CredentialStoreUnavailable.to_error_body());
                }

                let now = Instant::now();
                preflight.retain(|_, entry| now.duration_since(entry.created_at) <= PREFLIGHT_TTL);
                preflight.insert(
                    profile.to_owned(),
                    Preflight {
                        origin: origin.clone(),
                        created_at: now,
                    },
                );
                let mut data = json!({
                    "profile": profile,
                    "origin": origin,
                    "ready": true,
                });
                if let Some(device_id) = previous_device_id {
                    data["device_id"] = json!(device_id);
                }
                Ok(data)
            })();
            (command_result(request_id, result), false)
        }
        "login_complete" => {
            let result = (|| {
                reject_fields(
                    value,
                    &[
                        "version",
                        "request_id",
                        "command",
                        "profile",
                        "origin",
                        "issuer",
                        "organisation_id",
                        "organisation_name",
                        "account",
                        "device",
                        "refresh_secret",
                        "access_token",
                        "access_expires_at",
                    ],
                )?;
                let profile = field(value, "profile")?;
                if !client::validate_profile_name(profile) {
                    return Err(ClientError::InvalidProfile.to_error_body());
                }
                let origin = client::validate_origin(field(value, "origin")?)
                    .map_err(ClientError::to_error_body)?;
                let preflight_ok = preflight_allows(preflight, profile, &origin);
                if !preflight_ok {
                    return Err(invalid_request());
                }
                let issuer = client::validate_issuer(field(value, "issuer")?)
                    .map_err(ClientError::to_error_body)?;
                let organisation_id = optional_uuid(value, "organisation_id")?;
                let organisation_name = optional_text(value, "organisation_name", 128)?;
                if organisation_name.is_some() != organisation_id.is_some() {
                    return Err(invalid_request());
                }
                let account = parse_login_account(value)?;
                let device = parse_login_device(value)?;
                let refresh_secret = field(value, "refresh_secret")?;
                if !crate::server::auth::tokens::is_well_formed(
                    refresh_secret,
                    crate::server::auth::tokens::REFRESH_TOKEN_PREFIX,
                ) {
                    return Err(invalid_request());
                }
                let access_token = field(value, "access_token")?;
                if !crate::server::auth::tokens::is_well_formed(
                    access_token,
                    crate::server::auth::tokens::ACCESS_TOKEN_PREFIX,
                ) {
                    return Err(invalid_request());
                }
                let access_expires_at = field(value, "access_expires_at")?.to_owned();
                if access_expires_at.is_empty()
                    || access_expires_at.len() > 64
                    || access_expires_at.chars().any(char::is_control)
                {
                    return Err(invalid_request());
                }

                // Reuse the row's profile id when a signed-out profile is
                // signing in again, so `credential_ref = postquay/<profile_id>`
                // stays true and the old keyring entry is overwritten rather
                // than orphaned under a second reference.
                let profile_id = match profiles::find_by_name(journal.connection(), profile)
                    .map_err(profile_error_body)?
                {
                    Some(row) if row.desired_state == profiles::SIGNED_IN => {
                        return Err(ClientError::ProfileExists.to_error_body());
                    }
                    Some(row) => row.profile_id,
                    None => Uuid::new_v4().to_string(),
                };
                let reference = credential_ref(&profile_id);
                if store.store(&reference, refresh_secret).is_err() {
                    // The exchange already happened; the CLI revokes it when
                    // this command fails. The daemon performs no remote I/O on
                    // the service thread.
                    return Err(ClientError::CredentialStoreUnavailable.to_error_body());
                }
                let new_profile = profiles::NewProfile {
                    profile_id: &profile_id,
                    name: profile,
                    origin: &origin,
                    organisation_id: organisation_id.as_deref(),
                    organisation_name: organisation_name.as_deref(),
                    subject: Some(&account.subject),
                    account_id: &account.account_id,
                    device_id: &device.device_id,
                    credential_ref: &reference,
                    now: SystemTime::now(),
                };
                let row = match profiles::upsert_signed_in(journal.connection_mut(), &new_profile) {
                    Ok(row) => row,
                    Err(error) => {
                        let _ = store.delete(&reference);
                        return Err(profile_error_body(error));
                    }
                };
                profiles.insert(RuntimeProfile {
                    profile_id: row.profile_id.clone(),
                    name: row.name.clone(),
                    origin: row.origin.clone(),
                    organisation_id: row.organisation_id.clone(),
                    organisation_name: row.organisation_name.clone(),
                    subject: row.subject.clone(),
                    account_id: row.account_id.clone(),
                    device_id: row.device_id.clone(),
                    credential_ref: row.credential_ref.clone(),
                    status: profiles::CONNECTED.to_owned(),
                    last_sync: None,
                    last_error: None,
                });
                // Re-login reactivates the same profile id and unpauses only its
                // channels; other profiles and local channels were never paused.
                profiles::resume_profile_channels(
                    journal.connection(),
                    &row.profile_id,
                    SystemTime::now(),
                )
                .map_err(profile_error_body)?;
                // Restart the profile worker with the fresh access token. The
                // worker owns all network I/O and the token stays in its memory.
                workers.stop(&row.profile_id);
                sync_runtime.stream_started.remove(&row.profile_id);
                sync_runtime.clear_stream_paused(&row.profile_id);
                workers.ensure(
                    WorkerIdentity::from_row(&row),
                    Some(access_token.to_owned()),
                );
                // Re-login resumes the worker and reconciles queued or
                // uncertain rows after expiring overdue consented work. A
                // tombstone probe precedes every replay (F-042, S7-R8).
                let _ = messages::expire_queued(journal.connection());
                mark_purge_checks(journal, sync_runtime);
                sync_runtime.reconcile_due.insert(row.profile_id.clone());
                preflight.remove(profile);
                Ok(json!({
                    "profile": row.name,
                    "profile_id": row.profile_id,
                    "origin": row.origin,
                    "issuer": issuer,
                    "account": {
                        "account_id": row.account_id,
                        "username": account.username,
                        "subject": row.subject,
                    },
                    "device": {
                        "device_id": row.device_id,
                        "hostname_label": device.hostname_label,
                    },
                    "organisation_id": row.organisation_id,
                    "organisation_name": row.organisation_name,
                    "observed_state": row.observed_state,
                }))
            })();
            (command_result(request_id, result), false)
        }
        "context" => {
            let result = (|| {
                reject_fields(value, &["version", "request_id", "command", "session"])?;
                let (context, grant) =
                    authorize_session(sessions, &session_token, journal, "context")?;
                Ok(context_with_session(&context, &grant, journal))
            })();
            match result {
                Ok(context) => (Envelope::success(request_id, context, json!({})), false),
                Err(error) => (failure(request_id, error), false),
            }
        }
        "send" => {
            let parsed = (|| {
                reject_fields(
                    value,
                    &[
                        "version",
                        "request_id",
                        "command",
                        "session",
                        "operation_id",
                        "to",
                        "kind",
                        "subject",
                        "body",
                        "requires_response",
                        "allow_queue",
                        "attachments",
                    ],
                )?;
                let (context, grant) =
                    authorize_session(sessions, &session_token, journal, "send")?;
                if lifecycle.preferences().paused {
                    return Err(service_paused());
                }
                let mut fields = payload(value);
                let (paths, names) = parse_attachment_fields(&mut fields)?;
                let profile_id = remote_profile(journal.connection(), profiles, &context)?;
                if let Some(profile_id) = profile_id.as_deref()
                    && !paths.is_empty()
                {
                    // Attaching files is consent for the transfer to run past the
                    // command. Without consent a profile already known offline is
                    // refused before any copy (S5-R2).
                    let allow_queue = fields
                        .get("allow_queue")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if !allow_queue && !profile_sendable(journal.connection(), profiles, profile_id)
                    {
                        return Err(ErrorBody::remote_unavailable());
                    }
                }
                Ok((context, grant, fields, profile_id, paths, names))
            })();
            match parsed {
                Err(error) => {
                    pending_result = Some(DispatchResult::Reply(failure(request_id, error), false));
                    (success(domain::request_id(), Value::Null), false)
                }
                Ok((context, grant, fields, profile_id, paths, names)) if !paths.is_empty() => {
                    pending_result = Some(start_attachment(
                        request_id,
                        context,
                        grant,
                        AttachCommand::Send,
                        fields,
                        paths,
                        names,
                        files,
                        profile_id,
                    ));
                    (success(domain::request_id(), Value::Null), false)
                }
                Ok((context, grant, fields, None, _, _)) => {
                    match messages::send(
                        journal.connection_mut(),
                        &context,
                        &message_attribution(&grant),
                        &fields,
                    ) {
                        Ok(data) => (
                            Envelope::success(
                                request_id,
                                context_with_session(&context, &grant, journal),
                                data,
                            ),
                            false,
                        ),
                        Err(error) => {
                            pending_result =
                                Some(DispatchResult::Reply(failure(request_id, error), false));
                            (success(domain::request_id(), Value::Null), false)
                        }
                    }
                }
                Ok((context, grant, fields, Some(profile_id), _, _)) => {
                    let allow_queue = fields
                        .get("allow_queue")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let sendable = profile_sendable(journal.connection(), profiles, &profile_id);
                    if !allow_queue && !sendable {
                        pending_result = Some(DispatchResult::Reply(
                            failure(request_id, send_unavailable_without_consent()),
                            false,
                        ));
                    } else {
                        match messages::send_remote(journal.connection_mut(), &context, &fields) {
                            Ok(staged) => {
                                if !sendable {
                                    // Consent is explicit and the row is
                                    // queued before any network call.
                                    pending_result = Some(DispatchResult::Reply(
                                        queued_envelope(
                                            request_id, journal, &context, &grant, &staged,
                                        ),
                                        false,
                                    ));
                                } else {
                                    match submit_publish(
                                        journal,
                                        profiles,
                                        workers,
                                        request_id.clone(),
                                        &profile_id,
                                        &context,
                                        &staged,
                                    ) {
                                        Ok(deferred) => {
                                            pending_result =
                                                Some(DispatchResult::Deferred(Box::new(deferred)));
                                        }
                                        Err(error) => {
                                            pending_result = Some(DispatchResult::Reply(
                                                failure(request_id, error),
                                                false,
                                            ));
                                        }
                                    }
                                }
                            }
                            Err(error) => {
                                pending_result =
                                    Some(DispatchResult::Reply(failure(request_id, error), false));
                            }
                        }
                    }
                    (success(domain::request_id(), Value::Null), false)
                }
            }
        }
        "reply" => {
            let parsed = (|| {
                reject_fields(
                    value,
                    &[
                        "version",
                        "request_id",
                        "command",
                        "session",
                        "operation_id",
                        "parent_id",
                        "kind",
                        "subject",
                        "body",
                        "requires_response",
                        "allow_queue",
                        "attachments",
                    ],
                )?;
                let (context, grant) =
                    authorize_session(sessions, &session_token, journal, "reply")?;
                if lifecycle.preferences().paused {
                    return Err(service_paused());
                }
                let mut fields = payload(value);
                let (paths, names) = parse_attachment_fields(&mut fields)?;
                let profile_id = remote_profile(journal.connection(), profiles, &context)?;
                if let Some(profile_id) = profile_id.as_deref()
                    && !paths.is_empty()
                {
                    // Attaching files is consent for the transfer to run past the
                    // command. Without consent a profile already known offline is
                    // refused before any copy (S5-R2).
                    let allow_queue = fields
                        .get("allow_queue")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if !allow_queue && !profile_sendable(journal.connection(), profiles, profile_id)
                    {
                        return Err(ErrorBody::remote_unavailable());
                    }
                }
                Ok((context, grant, fields, profile_id, paths, names))
            })();
            match parsed {
                Err(error) => {
                    pending_result = Some(DispatchResult::Reply(failure(request_id, error), false));
                    (success(domain::request_id(), Value::Null), false)
                }
                Ok((context, grant, fields, profile_id, paths, names)) if !paths.is_empty() => {
                    pending_result = Some(start_attachment(
                        request_id,
                        context,
                        grant,
                        AttachCommand::Reply,
                        fields,
                        paths,
                        names,
                        files,
                        profile_id,
                    ));
                    (success(domain::request_id(), Value::Null), false)
                }
                Ok((context, grant, fields, None, _, _)) => {
                    match messages::reply(
                        journal.connection_mut(),
                        &context,
                        &message_attribution(&grant),
                        &fields,
                    ) {
                        Ok(data) => (
                            Envelope::success(
                                request_id,
                                context_with_session(&context, &grant, journal),
                                data,
                            ),
                            false,
                        ),
                        Err(error) => {
                            pending_result =
                                Some(DispatchResult::Reply(failure(request_id, error), false));
                            (success(domain::request_id(), Value::Null), false)
                        }
                    }
                }
                Ok((context, grant, fields, Some(profile_id), _, _)) => {
                    let allow_queue = fields
                        .get("allow_queue")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let sendable = profile_sendable(journal.connection(), profiles, &profile_id);
                    if !allow_queue && !sendable {
                        pending_result = Some(DispatchResult::Reply(
                            failure(request_id, send_unavailable_without_consent()),
                            false,
                        ));
                    } else {
                        match messages::reply_remote(journal.connection_mut(), &context, &fields) {
                            Ok(staged) => {
                                if !sendable {
                                    pending_result = Some(DispatchResult::Reply(
                                        queued_envelope(
                                            request_id, journal, &context, &grant, &staged,
                                        ),
                                        false,
                                    ));
                                } else {
                                    match submit_publish(
                                        journal,
                                        profiles,
                                        workers,
                                        request_id.clone(),
                                        &profile_id,
                                        &context,
                                        &staged,
                                    ) {
                                        Ok(deferred) => {
                                            pending_result =
                                                Some(DispatchResult::Deferred(Box::new(deferred)));
                                        }
                                        Err(error) => {
                                            pending_result = Some(DispatchResult::Reply(
                                                failure(request_id, error),
                                                false,
                                            ));
                                        }
                                    }
                                }
                            }
                            Err(error) => {
                                pending_result =
                                    Some(DispatchResult::Reply(failure(request_id, error), false));
                            }
                        }
                    }
                    (success(domain::request_id(), Value::Null), false)
                }
            }
        }
        "resolve" => {
            let parsed = (|| {
                reject_fields(
                    value,
                    &[
                        "version",
                        "request_id",
                        "command",
                        "session",
                        "operation_id",
                        "parent_id",
                        "body",
                        "requires_response",
                        "allow_queue",
                        "evidence",
                    ],
                )?;
                let (context, grant) =
                    authorize_session(sessions, &session_token, journal, "resolve")?;
                if lifecycle.preferences().paused {
                    return Err(service_paused());
                }
                let profile_id = remote_profile(journal.connection(), profiles, &context)?;
                Ok((context, grant, payload(value), profile_id))
            })();
            match parsed {
                Err(error) => {
                    pending_result = Some(DispatchResult::Reply(failure(request_id, error), false));
                    (success(domain::request_id(), Value::Null), false)
                }
                Ok((context, grant, fields, None)) => {
                    let evidence = match check_resolution_evidence(
                        journal, files, spool_dir, &context, &fields,
                    ) {
                        Ok(value) => value,
                        Err(error) => {
                            return DispatchResult::Reply(failure(request_id, error), false);
                        }
                    };
                    match messages::resolve(
                        journal.connection_mut(),
                        &context,
                        &message_attribution(&grant),
                        &fields,
                        &evidence.0,
                        evidence.1,
                    ) {
                        Ok(data) => (
                            Envelope::success(
                                request_id,
                                context_with_session(&context, &grant, journal),
                                data,
                            ),
                            false,
                        ),
                        Err(error) => {
                            pending_result =
                                Some(DispatchResult::Reply(failure(request_id, error), false));
                            (success(domain::request_id(), Value::Null), false)
                        }
                    }
                }
                Ok((context, grant, fields, Some(profile_id))) => {
                    let evidence = match check_resolution_evidence(
                        journal, files, spool_dir, &context, &fields,
                    ) {
                        Ok(value) => value,
                        Err(error) => {
                            return DispatchResult::Reply(failure(request_id, error), false);
                        }
                    };
                    let allow_queue = fields
                        .get("allow_queue")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let sendable = profile_sendable(journal.connection(), profiles, &profile_id);
                    if !allow_queue && !sendable {
                        pending_result = Some(DispatchResult::Reply(
                            failure(request_id, send_unavailable_without_consent()),
                            false,
                        ));
                    } else {
                        match messages::resolve_remote(
                            journal.connection_mut(),
                            &context,
                            &fields,
                            &evidence.0,
                        ) {
                            Ok(staged) => {
                                if !sendable {
                                    pending_result = Some(DispatchResult::Reply(
                                        queued_envelope(
                                            request_id, journal, &context, &grant, &staged,
                                        ),
                                        false,
                                    ));
                                } else {
                                    match submit_publish(
                                        journal,
                                        profiles,
                                        workers,
                                        request_id.clone(),
                                        &profile_id,
                                        &context,
                                        &staged,
                                    ) {
                                        Ok(deferred) => {
                                            pending_result =
                                                Some(DispatchResult::Deferred(Box::new(deferred)));
                                        }
                                        Err(error) => {
                                            pending_result = Some(DispatchResult::Reply(
                                                failure(request_id, error),
                                                false,
                                            ));
                                        }
                                    }
                                }
                            }
                            Err(error) => {
                                pending_result =
                                    Some(DispatchResult::Reply(failure(request_id, error), false));
                            }
                        }
                    }
                    (success(domain::request_id(), Value::Null), false)
                }
            }
        }
        "attachment" => {
            let parsed = (|| {
                reject_fields(
                    value,
                    &[
                        "version",
                        "request_id",
                        "command",
                        "session",
                        "message_id",
                        "file_id",
                    ],
                )?;
                let (context, grant) =
                    authorize_session(sessions, &session_token, journal, "attachment")?;
                if lifecycle.preferences().paused {
                    return Err(service_paused());
                }
                let fields = payload(value);
                let message_id = fields
                    .get("message_id")
                    .and_then(Value::as_str)
                    .ok_or_else(invalid_payload)?;
                if Uuid::parse_str(message_id).is_err() {
                    return Err(invalid_payload());
                }
                let file_id = fields
                    .get("file_id")
                    .and_then(Value::as_i64)
                    .ok_or_else(invalid_payload)?;
                if !(1..=attachments::MAX_ATTACHMENTS as i64).contains(&file_id) {
                    return Err(invalid_payload());
                }
                Ok((context, grant, message_id.to_owned(), file_id))
            })();
            match parsed {
                Err(error) => {
                    pending_result = Some(DispatchResult::Reply(failure(request_id, error), false));
                    (success(domain::request_id(), Value::Null), false)
                }
                Ok((context, grant, message_id, file_id)) => {
                    pending_result = Some(start_hydration(
                        journal,
                        profiles,
                        workers,
                        files,
                        spool_dir,
                        request_id,
                        context,
                        grant,
                        &message_id,
                        file_id,
                    ));
                    (success(domain::request_id(), Value::Null), false)
                }
            }
        }
        "inbox" => {
            let result = (|| {
                let mut allowed = crate::contract::ENVELOPE_FIELDS.to_vec();
                allowed.extend_from_slice(crate::contract::INBOX_FIELDS);
                reject_fields(value, &allowed)?;
                let open = optional_switch(value, "open")?;
                let limit = match value.get("limit") {
                    None | Some(Value::Null) => crate::contract::INBOX_LIMIT_DEFAULT,
                    Some(Value::Number(number)) => {
                        let limit = number.as_u64().ok_or_else(invalid_request)?;
                        if !(1..=crate::contract::INBOX_MAX as u64).contains(&limit) {
                            return Err(invalid_request());
                        }
                        limit as usize
                    }
                    Some(_) => return Err(invalid_request()),
                };
                let cursor = optional_text(value, "cursor", crate::contract::CURSOR_BYTES)?;
                let (context, grant) =
                    authorize_session(sessions, &session_token, journal, "inbox")?;
                // F-024 ingest stores remote messages in the local journal, so
                // the inbox is readable even while the profile is offline.
                let data = messages::inbox(
                    journal.connection(),
                    &context,
                    open,
                    limit,
                    cursor.as_deref(),
                )?;
                Ok((context_with_session(&context, &grant, journal), data))
            })();
            context_command(request_id, result)
        }
        "wait" => {
            pending_result = Some(wait_command(
                value,
                &request_id,
                journal,
                sessions,
                &session_token,
            ));
            (success(domain::request_id(), Value::Null), false)
        }
        "thread" => {
            let result = (|| {
                reject_fields(
                    value,
                    &["version", "request_id", "command", "session", "thread_id"],
                )?;
                let thread_id = field(value, "thread_id")?;
                let (context, grant) =
                    authorize_session(sessions, &session_token, journal, "thread")?;
                let data = messages::thread(journal.connection(), &context, thread_id)?;
                Ok((context_with_session(&context, &grant, journal), data))
            })();
            context_command(request_id, result)
        }
        "receipt" => {
            let result = (|| {
                reject_fields(
                    value,
                    &[
                        "version",
                        "request_id",
                        "command",
                        "session",
                        "operation_id",
                    ],
                )?;
                let operation_id = field(value, "operation_id")?;
                let (context, grant) =
                    authorize_session(sessions, &session_token, journal, "receipt")?;
                let profile_id = remote_profile(journal.connection(), profiles, &context)?;
                let state = messages::outbox_state(journal.connection(), &context, operation_id)?;
                Ok((context, grant, operation_id.to_owned(), profile_id, state))
            })();
            match result {
                Err(error) => {
                    pending_result = Some(DispatchResult::Reply(failure(request_id, error), false));
                    (success(domain::request_id(), Value::Null), false)
                }
                Ok((context, _grant, operation_id, Some(profile_id), Some(state)))
                    if state == "uncertain" =>
                {
                    match submit_receipt(
                        journal,
                        profiles,
                        workers,
                        request_id.clone(),
                        &profile_id,
                        &context,
                        &operation_id,
                    ) {
                        Ok(deferred) => {
                            pending_result = Some(DispatchResult::Deferred(Box::new(deferred)));
                            (success(domain::request_id(), Value::Null), false)
                        }
                        Err(error) => {
                            pending_result =
                                Some(DispatchResult::Reply(failure(request_id, error), false));
                            (success(domain::request_id(), Value::Null), false)
                        }
                    }
                }
                Ok((context, grant, operation_id, profile_id, _)) => {
                    match messages::receipt(journal.connection(), &context, &operation_id) {
                        Ok(data) => (
                            Envelope::success(
                                request_id,
                                context_with_session(&context, &grant, journal),
                                data,
                            ),
                            false,
                        ),
                        Err(error) if error.code == "unknown_receipt" && profile_id.is_some() => {
                            // A transition, leave or coordinator mutation keeps
                            // its receipt on the server only. Read the
                            // account-keyed mutation receipt with the same
                            // operation ID, so an uncertain outcome reported at
                            // exit 7 can be settled (S4-R1).
                            let profile_id = profile_id.expect("checked above");
                            match submit_mutation_receipt(
                                journal,
                                profiles,
                                workers,
                                request_id.clone(),
                                &profile_id,
                                &context,
                                &operation_id,
                            ) {
                                Ok(deferred) => {
                                    pending_result =
                                        Some(DispatchResult::Deferred(Box::new(deferred)));
                                    (success(domain::request_id(), Value::Null), false)
                                }
                                Err(error) => {
                                    pending_result = Some(DispatchResult::Reply(
                                        failure(request_id, error),
                                        false,
                                    ));
                                    (success(domain::request_id(), Value::Null), false)
                                }
                            }
                        }
                        Err(error) => {
                            pending_result =
                                Some(DispatchResult::Reply(failure(request_id, error), false));
                            (success(domain::request_id(), Value::Null), false)
                        }
                    }
                }
            }
        }
        _ => (
            failure(
                request_id,
                ErrorBody::new(
                    "unsupported_command",
                    false,
                    "The service command is not supported.",
                ),
            ),
            false,
        ),
    };
    // F-051: a committed local send, reply or resolution records the delivery
    // stages and considers one wake. The stage writes are separate short
    // transactions, so a failed stage never rolls back the message (S9-R6).
    if matches!(command, "send" | "reply" | "resolve") {
        wake_after_delivery(journal, lifecycle, wake, &envelope);
    }
    match pending_result {
        Some(result) => result,
        None => DispatchResult::Reply(envelope, stop),
    }
}

/// Record `received`/`notified` for a committed local message and request a
/// wake for each enabled binding of its recipient. The envelope carries only
/// IDs and state words, never content.
fn wake_after_delivery(
    journal: &Journal,
    lifecycle: &Lifecycle,
    wake: Option<&crate::wake::WakeSupervisor>,
    envelope: &Envelope,
) {
    let Some(data) = envelope.data.as_ref() else {
        return;
    };
    let Some(message_id) = data.get("message_id").and_then(Value::as_str) else {
        return;
    };
    let Some(channel_id) = envelope.context.get("channel_id").and_then(Value::as_str) else {
        return;
    };
    let paused = lifecycle.preferences().paused;
    let running = crate::wake::channel_running(journal.connection(), channel_id).unwrap_or(false);
    let recipient = data.get("recipient_id").and_then(Value::as_str);
    crate::wake::record_delivery(
        journal.connection(),
        channel_id,
        message_id,
        recipient,
        !paused && running,
    );
    if let Some(recipient) = recipient
        && let Some(supervisor) = wake
    {
        crate::wake::request_wake(
            journal.connection(),
            supervisor,
            channel_id,
            message_id,
            recipient,
            paused,
        );
    }
    let kind = data.get("kind").and_then(Value::as_str).unwrap_or_default();
    if matches!(kind, "ack" | "answer" | "clarification" | "resolution")
        && let Some(thread_id) = data.get("thread_id").and_then(Value::as_str)
        && let Some(agent_id) = envelope.context.get("agent_id").and_then(Value::as_str)
    {
        crate::wake::record_handled(journal.connection(), channel_id, thread_id, agent_id);
    }
}

fn parse_invitation(text: &str) -> Result<client::Invitation, ErrorBody> {
    client::parse_invitation(text).map_err(|error| error.to_error_body())
}

/// Dispatch the remote commands to a profile worker. Local commands are handled
/// on the service thread; these return either a deferred result (the accept loop
/// continues while the worker performs network I/O) or an immediate validation
/// failure.
#[allow(clippy::too_many_arguments)]
fn remote_command(
    command: &str,
    value: &Value,
    request_id: &str,
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    workers: &mut WorkerRegistry,
    sessions: &mut Sessions,
    session_token: &str,
    coordination: &mut snapshot::CoordinationCache,
) -> Option<DispatchResult> {
    match command {
        "receipt" if session_token.is_empty() => Some(receipt_operator_command(
            value, request_id, journal, profiles, workers,
        )),
        "claim" => Some(claim_command(
            value,
            request_id,
            journal,
            profiles,
            workers,
            sessions,
            session_token,
        )),
        "renew" => Some(renew_lease_command(
            value,
            request_id,
            journal,
            profiles,
            workers,
            sessions,
            session_token,
        )),
        "release" => Some(release_lease_command(
            value,
            request_id,
            journal,
            profiles,
            workers,
            sessions,
            session_token,
        )),
        "effect_record" => Some(effect_record_command(
            value,
            request_id,
            journal,
            profiles,
            workers,
            sessions,
            session_token,
        )),
        "effect_resolve" => Some(effect_resolve_command(
            value,
            request_id,
            journal,
            profiles,
            workers,
            sessions,
            session_token,
        )),
        "coordination_grant" => Some(coordination_grant_operator_command(
            value, request_id, journal, profiles, workers,
        )),
        "coordination" => Some(coordination_view_command(
            value,
            request_id,
            journal,
            profiles,
            workers,
            coordination,
        )),
        "transition_preview" => Some(transition_preview_operator_command(
            value, request_id, journal, profiles, workers,
        )),
        "transition" => Some(transition_operator_command(
            value, request_id, journal, profiles, workers,
        )),
        "agent_coordination" => Some(coordination_command(
            value,
            request_id,
            journal,
            profiles,
            workers,
            sessions,
            session_token,
        )),
        "agent_transition" => Some(transition_command(
            value,
            request_id,
            journal,
            profiles,
            workers,
            sessions,
            session_token,
        )),
        "agent_coordination_grant" => Some(coordination_grant_command(
            value,
            request_id,
            journal,
            profiles,
            workers,
            sessions,
            session_token,
        )),
        "agent_coordination_policy" => Some(coordination_policy_command(
            value,
            request_id,
            journal,
            profiles,
            workers,
            sessions,
            session_token,
        )),
        "agent_transition_preview" => Some(transition_preview_command(
            value,
            request_id,
            journal,
            profiles,
            workers,
            sessions,
            session_token,
        )),
        "agent_transition_apply" => Some(transition_apply_command(
            value,
            request_id,
            journal,
            profiles,
            workers,
            sessions,
            session_token,
        )),
        "coordination_duty_create" => Some(coordination_duty_create_command(
            value, request_id, journal, profiles, workers,
        )),
        "coordination_override" => Some(coordination_override_command(
            value, request_id, journal, profiles, workers,
        )),
        "channel_create_remote" => Some(channel_create_remote_command(
            value, request_id, journal, profiles, workers,
        )),
        "channel_join_preview" => Some(channel_join_preview_command(
            value, request_id, journal, profiles, workers,
        )),
        "channel_join" => Some(channel_join_command(
            value, request_id, journal, profiles, workers,
        )),
        "channel_leave_preview" => Some(channel_leave_preview_command(
            value, request_id, journal, profiles, workers,
        )),
        "channel_leave" => Some(channel_leave_command(
            value, request_id, journal, profiles, workers,
        )),
        "channel_account_leave" => Some(channel_account_leave_command(
            value, request_id, journal, profiles, workers,
        )),
        "channel_lifecycle_preview" => Some(channel_lifecycle_preview_command(
            value, request_id, journal, profiles, workers,
        )),
        "channel_archive" => Some(channel_lifecycle_action_command(
            value, request_id, journal, profiles, workers, "archive",
        )),
        "channel_restore" => Some(channel_lifecycle_action_command(
            value, request_id, journal, profiles, workers, "restore",
        )),
        "channel_purge" => Some(channel_lifecycle_action_command(
            value, request_id, journal, profiles, workers, "purge",
        )),
        "channel_purge_approve" => Some(channel_purge_approve_command(
            value, request_id, journal, profiles, workers,
        )),
        "channel_status" => Some(channel_status_command(
            value, request_id, journal, profiles, workers,
        )),
        "job_status" => Some(job_status_command(
            value, request_id, journal, profiles, workers,
        )),
        "history_trim" => Some(history_trim_command(
            value, request_id, journal, profiles, workers,
        )),
        "history_cancel" => Some(history_cancel_command(
            value, request_id, journal, profiles, workers,
        )),
        "channel_list" => Some(channel_list_command(
            value, request_id, journal, profiles, workers,
        )),
        "profile_logout" => Some(profile_logout_command(value, request_id, journal, workers)),
        "device_set_label" => Some(device_set_label_command(
            value, request_id, journal, profiles, workers,
        )),
        "agent_rename" => Some(agent_rename_command(
            value, request_id, journal, profiles, workers,
        )),
        "agent_assign" => Some(agent_assign_command(
            value, request_id, journal, profiles, workers,
        )),
        "roster_remote" => Some(roster_remote_command(
            value, request_id, journal, profiles, workers,
        )),
        "queue_resubmit" => Some(queue_resubmit_command(
            value, request_id, journal, profiles, workers,
        )),
        _ => None,
    }
}

/// Synchronous dispatch for unit tests. The daemon uses `dispatch_async` and
/// answers deferred commands from the accept loop.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn dispatch(
    value: &Value,
    journal: &mut Journal,
    lifecycle: &mut Lifecycle,
    sessions: &mut Sessions,
    store: &dyn CredentialStore,
    profiles: &mut ProfileRuntime,
    workers: &mut WorkerRegistry,
    preflight: &mut HashMap<String, Preflight>,
    sync_runtime: &mut SyncRuntime,
) -> (Envelope, bool) {
    let directory = tempfile::tempdir().expect("dispatch spool");
    let spool_dir = Spool::open(directory.path()).expect("spool");
    let ops: Arc<dyn FileOps> = Arc::new(RealFs);
    let files = FilePool::start(2, 8, ops.clone()).expect("file pool");
    let mut coordination = snapshot::CoordinationCache::default();
    dispatch_with(
        value,
        journal,
        lifecycle,
        sessions,
        store,
        profiles,
        workers,
        preflight,
        sync_runtime,
        &files,
        &spool_dir,
        &mut coordination,
    )
}

/// Dispatch with an injected spool and file pool, used by attachment tests.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn dispatch_with(
    value: &Value,
    journal: &mut Journal,
    lifecycle: &mut Lifecycle,
    sessions: &mut Sessions,
    store: &dyn CredentialStore,
    profiles: &mut ProfileRuntime,
    workers: &mut WorkerRegistry,
    preflight: &mut HashMap<String, Preflight>,
    sync_runtime: &mut SyncRuntime,
    files: &FilePool,
    spool_dir: &Spool,
    coordination: &mut snapshot::CoordinationCache,
) -> (Envelope, bool) {
    match dispatch_async(
        value,
        journal,
        lifecycle,
        sessions,
        store,
        profiles,
        workers,
        preflight,
        sync_runtime,
        files,
        spool_dir,
        coordination,
        None,
    ) {
        DispatchResult::Reply(envelope, stop) => (envelope, stop),
        DispatchResult::Deferred(deferred) => {
            let mut deferred = *deferred;
            let deadline = Instant::now() + WORKER_RESULT_TIMEOUT;
            while !deferred.poll() && Instant::now() < deadline {
                thread::sleep(WORKER_POLL);
            }
            let envelope = resolve_deferred(
                deferred,
                journal,
                profiles,
                workers,
                store,
                sync_runtime,
                coordination,
                files,
                lifecycle.preferences().paused,
                None,
            );
            (envelope, false)
        }
        DispatchResult::DeferredAttach(mut attach) => {
            let deadline = Instant::now() + WORKER_RESULT_TIMEOUT;
            while !attach.poll(journal, files, spool_dir, sessions, lifecycle)
                && Instant::now() < deadline
            {
                thread::sleep(WORKER_POLL);
            }
            let request_id = attach.request_id.clone();
            let envelope = attach.outcome.unwrap_or_else(|| {
                failure(
                    request_id,
                    ErrorBody::new(
                        "remote_unavailable",
                        true,
                        "The attachment send did not answer in time and may still finish staging; check `agent receipt OPERATION_ID`.",
                    ),
                )
            });
            (envelope, false)
        }
        DispatchResult::DeferredHydration(mut hydration) => {
            let deadline = Instant::now() + WORKER_RESULT_TIMEOUT;
            while !hydration.poll(journal, files) && Instant::now() < deadline {
                thread::sleep(WORKER_POLL);
            }
            if hydration.outcome.is_none() {
                hydration.fail_download(journal, files, "download_failed");
            }
            let envelope = hydration
                .outcome
                .take()
                .unwrap_or_else(|| failure(hydration.request_id.clone(), service_busy()));
            (envelope, false)
        }
        DispatchResult::DeferredWait(mut wait) => {
            let deadline = Instant::now() + WORKER_RESULT_TIMEOUT;
            loop {
                match wait.poll(journal, sessions) {
                    WaitPoll::Done(envelope) => break (envelope, false),
                    WaitPoll::Pending if Instant::now() >= deadline => {
                        break (failure(wait.request_id.clone(), service_busy()), false);
                    }
                    WaitPoll::Pending => thread::sleep(WORKER_POLL),
                }
            }
        }
        DispatchResult::ReplyThenBackground(envelope, stop, background) => {
            for deferred in background {
                let mut deferred = deferred;
                let deadline = Instant::now() + WORKER_RESULT_TIMEOUT;
                while !deferred.poll() && Instant::now() < deadline {
                    thread::sleep(WORKER_POLL);
                }
                let _ = resolve_deferred(
                    deferred,
                    journal,
                    profiles,
                    workers,
                    store,
                    sync_runtime,
                    coordination,
                    files,
                    lifecycle.preferences().paused,
                    None,
                );
            }
            (envelope, stop)
        }
    }
}

fn channel_create_remote_command(
    value: &Value,
    request_id: &str,
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    workers: &mut WorkerRegistry,
) -> DispatchResult {
    let result = (|| -> Result<DeferredRemote, ErrorBody> {
        reject_fields(
            value,
            &[
                "version",
                "request_id",
                "command",
                "channel",
                "profile",
                "agent",
                "team_open",
            ],
        )?;
        let channel = field(value, "channel")?;
        let profile = field(value, "profile")?;
        let agent = field(value, "agent")?;
        let team_open = match value.get("team_open") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(flag)) => *flag,
            Some(_) => return Err(invalid_request()),
        };
        if !crate::names::is_valid_short_name(channel) || !crate::names::is_valid_short_name(agent)
        {
            return Err(invalid_name());
        }
        let row = profile_access(journal, profiles, workers, profile)?;
        let visibility = if team_open { "team_open" } else { "private" };
        let operation_id = Uuid::new_v4().to_string();
        // Persist the provisioning request before any network call. A retry
        // after a lost response reuses this exact operation ID and body.
        let pending = bindings::pending_remote_channel(
            journal.connection_mut(),
            channel,
            &row.profile_id,
            agent,
            visibility,
            &operation_id,
        )?;
        let operation_id = pending
            .get("operation_id")
            .and_then(Value::as_str)
            .ok_or_else(invalid_remote_response)?
            .to_owned();
        let channel_id = pending
            .get("channel_id")
            .and_then(Value::as_str)
            .ok_or_else(invalid_remote_response)?
            .to_owned();
        let body = json!({
            "name": channel,
            "visibility": visibility,
            "agent": agent,
            "operation_id": operation_id,
        });
        let receiver = workers
            .submit(&row.profile_id, WorkerRequest::CreateChannel { body })
            .ok_or_else(ErrorBody::profile_offline)?;
        let profile_id = row.profile_id.clone();
        Ok(DeferredRemote {
            request_id: request_id.to_owned(),
            kind: DeferredKind::Create {
                row,
                channel_id,
                channel: channel.to_owned(),
            },
            replies: vec![PendingReply {
                profile_id,
                receiver,
                report: None,
            }],
        })
    })();
    match result {
        Ok(deferred) => DispatchResult::Deferred(Box::new(deferred)),
        Err(error) => DispatchResult::Reply(failure(request_id.to_owned(), error), false),
    }
}

fn channel_join_preview_command(
    value: &Value,
    request_id: &str,
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    workers: &mut WorkerRegistry,
) -> DispatchResult {
    let result = (|| -> Result<DeferredRemote, ErrorBody> {
        reject_fields(
            value,
            &["version", "request_id", "command", "profile", "invitation"],
        )?;
        let profile = field(value, "profile")?;
        let invitation = parse_invitation(field(value, "invitation")?)?;
        let row = profile_access(journal, profiles, workers, profile)?;
        check_invitation_origin(&row, &invitation)?;
        let receiver = workers
            .submit(
                &row.profile_id,
                WorkerRequest::JoinPreview {
                    invite_id: invitation.invite_id,
                    secret: invitation.secret,
                },
            )
            .ok_or_else(ErrorBody::profile_offline)?;
        Ok(DeferredRemote {
            request_id: request_id.to_owned(),
            kind: DeferredKind::JoinPreview,
            replies: vec![PendingReply {
                profile_id: row.profile_id,
                receiver,
                report: None,
            }],
        })
    })();
    match result {
        Ok(deferred) => DispatchResult::Deferred(Box::new(deferred)),
        Err(error) => DispatchResult::Reply(failure(request_id.to_owned(), error), false),
    }
}

fn channel_join_command(
    value: &Value,
    request_id: &str,
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    workers: &mut WorkerRegistry,
) -> DispatchResult {
    let result = (|| -> Result<DeferredRemote, ErrorBody> {
        reject_fields(
            value,
            &["version", "request_id", "command", "profile", "invitation"],
        )?;
        let profile = field(value, "profile")?;
        let invitation = parse_invitation(field(value, "invitation")?)?;
        let row = profile_access(journal, profiles, workers, profile)?;
        check_invitation_origin(&row, &invitation)?;
        // The worker previews without consuming and refuses a different
        // organisation before the redeem request is sent.
        let receiver = workers
            .submit(
                &row.profile_id,
                WorkerRequest::Join {
                    invite_id: invitation.invite_id,
                    secret: invitation.secret,
                    expected_organisation: row.organisation_id.clone(),
                },
            )
            .ok_or_else(ErrorBody::profile_offline)?;
        let profile_id = row.profile_id.clone();
        Ok(DeferredRemote {
            request_id: request_id.to_owned(),
            kind: DeferredKind::Join { row },
            replies: vec![PendingReply {
                profile_id,
                receiver,
                report: None,
            }],
        })
    })();
    match result {
        Ok(deferred) => DispatchResult::Deferred(Box::new(deferred)),
        Err(error) => DispatchResult::Reply(failure(request_id.to_owned(), error), false),
    }
}

/// Resolve the operator's channel for a departure. A local channel is
/// `unsupported` before any profile or worker work; a remote channel without a
/// live membership is `membership_revoked`. The agent is the profile's own
/// remote membership, never a body field.
fn resolve_leave_channel(
    connection: &rusqlite::Connection,
    channel: &str,
    profile: &str,
) -> Result<(bindings::ChannelRef, String), ErrorBody> {
    let resolved = match bindings::resolve_channel(connection, channel, Some(profile)) {
        Ok(resolved) => resolved,
        Err(error) => {
            // A channel created locally has no profile, so a profile-scoped
            // lookup does not find it. Recognise it by name and fail closed.
            if error.code == "unknown_channel"
                && let Ok(local) = bindings::resolve_channel(connection, channel, None)
                && local.profile_id.is_none()
            {
                return Err(ErrorBody::unsupported_leave());
            }
            return Err(error);
        }
    };
    if resolved.remote_channel_id.is_none() {
        return Err(ErrorBody::unsupported_leave());
    }
    let agent_id = bindings::remote_session_target(connection, &resolved.channel_id)?
        .map(|(_, _, agent_id)| agent_id)
        .ok_or_else(ErrorBody::membership_revoked)?;
    Ok((resolved, agent_id))
}

/// Resolve a remote channel for an admin lifecycle command (F-040). The
/// lifecycle action is account-scoped on the server, so no agent is required;
/// a local channel is refused with `unsupported`.
fn resolve_lifecycle_channel(
    connection: &rusqlite::Connection,
    channel: &str,
    profile: &str,
) -> Result<bindings::ChannelRef, ErrorBody> {
    let resolved = match bindings::resolve_channel(connection, channel, Some(profile)) {
        Ok(resolved) => resolved,
        Err(error) => {
            if error.code == "unknown_channel"
                && let Ok(local) = bindings::resolve_channel(connection, channel, None)
                && local.profile_id.is_none()
            {
                return Err(ErrorBody::unsupported_lifecycle());
            }
            return Err(error);
        }
    };
    if resolved.remote_channel_id.is_none() {
        return Err(ErrorBody::unsupported_lifecycle());
    }
    if bindings::channel_purged(connection, &resolved.channel_id)? {
        return Err(ErrorBody::channel_purged());
    }
    Ok(resolved)
}

/// The operator's own agent for a remote channel (F-038). A local channel is
/// refused with `unsupported` and the caller-supplied body never names an agent.
fn resolve_operator_channel(
    connection: &rusqlite::Connection,
    channel: &str,
    profile: &str,
    unsupported: fn() -> ErrorBody,
) -> Result<(bindings::ChannelRef, String), ErrorBody> {
    let resolved = match bindings::resolve_channel(connection, channel, Some(profile)) {
        Ok(resolved) => resolved,
        Err(error) => {
            if error.code == "unknown_channel"
                && let Ok(local) = bindings::resolve_channel(connection, channel, None)
                && local.profile_id.is_none()
            {
                return Err(unsupported());
            }
            return Err(error);
        }
    };
    if resolved.remote_channel_id.is_none() {
        return Err(unsupported());
    }
    let agent_id = bindings::remote_session_target(connection, &resolved.channel_id)?
        .map(|(_, _, agent_id)| agent_id)
        .ok_or_else(ErrorBody::membership_revoked)?;
    Ok((resolved, agent_id))
}

fn channel_generation(connection: &rusqlite::Connection, channel_id: &str) -> Option<i64> {
    connection
        .query_row(
            "SELECT generation FROM channels WHERE channel_id = ?1",
            rusqlite::params![channel_id],
            |row| row.get::<_, i64>(0),
        )
        .ok()
}

/// Preview the operator's own departure from a remote channel (F-037). The
/// caller's agent is the profile's remote membership, never a body field.
fn channel_leave_preview_command(
    value: &Value,
    request_id: &str,
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    workers: &mut WorkerRegistry,
) -> DispatchResult {
    let result = (|| -> Result<DeferredRemote, ErrorBody> {
        reject_fields(
            value,
            &[
                "version",
                "request_id",
                "command",
                "profile",
                "channel",
                "successor_agent_id",
            ],
        )?;
        let profile = field(value, "profile")?;
        let channel = field(value, "channel")?;
        let successor = optional_uuid(value, "successor_agent_id")?;
        let (resolved, agent_id) = resolve_leave_channel(journal.connection(), channel, profile)?;
        let row = profile_access(journal, profiles, workers, profile)?;
        let remote_channel_id = resolved
            .remote_channel_id
            .clone()
            .ok_or_else(ErrorBody::unsupported_leave)?;
        let mut body = json!({"action": "leave"});
        if let Some(successor) = successor {
            body["successor_agent_id"] = json!(successor);
        }
        let receiver = workers
            .submit(
                &row.profile_id,
                WorkerRequest::TransitionPreview {
                    channel_id: remote_channel_id,
                    agent_id,
                    body,
                },
            )
            .ok_or_else(ErrorBody::profile_offline)?;
        Ok(DeferredRemote {
            request_id: request_id.to_owned(),
            kind: DeferredKind::TransitionPreview {
                profile: resolved.profile.clone().unwrap_or_default(),
                profile_id: row.profile_id.clone(),
                channel_id: resolved.channel_id,
                channel: resolved.name,
                action: "leave".to_owned(),
            },
            replies: vec![PendingReply {
                profile_id: row.profile_id,
                receiver,
                report: None,
            }],
        })
    })();
    match result {
        Ok(deferred) => DispatchResult::Deferred(Box::new(deferred)),
        Err(error) => DispatchResult::Reply(failure(request_id.to_owned(), error), false),
    }
}

/// Apply the operator's own departure preview (F-037). The daemon holds the
/// channel's queued and uncertain rows with `membership_revoked` after the
/// server commits, and preserves held drafts, upload progress and spool copies.
fn channel_leave_command(
    value: &Value,
    request_id: &str,
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    workers: &mut WorkerRegistry,
) -> DispatchResult {
    let result = (|| -> Result<DeferredRemote, ErrorBody> {
        reject_fields(
            value,
            &[
                "version",
                "request_id",
                "command",
                "profile",
                "channel",
                "preview_id",
                "proposal_id",
            ],
        )?;
        let profile = field(value, "profile")?;
        let channel = field(value, "channel")?;
        let preview_id = field(value, "preview_id")?;
        if Uuid::parse_str(preview_id).is_err() {
            return Err(invalid_request());
        }
        let proposal_id = optional_uuid(value, "proposal_id")?;
        let (resolved, agent_id) = resolve_leave_channel(journal.connection(), channel, profile)?;
        let row = profile_access(journal, profiles, workers, profile)?;
        let remote_channel_id = resolved
            .remote_channel_id
            .clone()
            .ok_or_else(ErrorBody::unsupported_leave)?;
        let operation_id = Uuid::new_v4().to_string();
        let mut body = json!({"action": "leave", "preview_id": preview_id});
        if let Some(proposal_id) = proposal_id {
            body["proposal_id"] = json!(proposal_id);
        }
        let receiver = workers
            .submit(
                &row.profile_id,
                WorkerRequest::TransitionApply {
                    channel_id: remote_channel_id,
                    agent_id,
                    body,
                    operation_id: operation_id.clone(),
                },
            )
            .ok_or_else(ErrorBody::profile_offline)?;
        Ok(DeferredRemote {
            request_id: request_id.to_owned(),
            kind: DeferredKind::TransitionApply {
                profile: resolved.profile.clone().unwrap_or_default(),
                profile_id: row.profile_id.clone(),
                channel_id: resolved.channel_id,
                channel: resolved.name,
                action: "leave".to_owned(),
                operation_id,
            },
            replies: vec![PendingReply {
                profile_id: row.profile_id,
                receiver,
                report: None,
            }],
        })
    })();
    match result {
        Ok(deferred) => DispatchResult::Deferred(Box::new(deferred)),
        Err(error) => DispatchResult::Reply(failure(request_id.to_owned(), error), false),
    }
}

/// Leave the caller's whole account from one channel (F-039). The account comes
/// from the profile token; the body carries only an optional admin transfer
/// target. After the server commits, the daemon holds queued and uncertain rows
/// with `membership_revoked`, exactly as an agent departure does.
fn channel_account_leave_command(
    value: &Value,
    request_id: &str,
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    workers: &mut WorkerRegistry,
) -> DispatchResult {
    let result = (|| -> Result<DeferredRemote, ErrorBody> {
        reject_fields(
            value,
            &[
                "version",
                "request_id",
                "command",
                "profile",
                "channel",
                "transfer_admin_to",
            ],
        )?;
        let profile = field(value, "profile")?;
        let channel = field(value, "channel")?;
        let transfer = optional_uuid(value, "transfer_admin_to")?;
        let (resolved, _agent_id) = resolve_leave_channel(journal.connection(), channel, profile)?;
        let row = profile_access(journal, profiles, workers, profile)?;
        let remote_channel_id = resolved
            .remote_channel_id
            .clone()
            .ok_or_else(ErrorBody::unsupported_leave)?;
        let operation_id = Uuid::new_v4().to_string();
        let mut body = json!({"operation_id": operation_id});
        if let Some(transfer) = transfer {
            body["transfer_admin_to_agent_id"] = json!(transfer);
        }
        let receiver = workers
            .submit(
                &row.profile_id,
                WorkerRequest::AccountLeave {
                    channel_id: remote_channel_id,
                    body,
                    operation_id: operation_id.clone(),
                },
            )
            .ok_or_else(ErrorBody::profile_offline)?;
        Ok(DeferredRemote {
            request_id: request_id.to_owned(),
            kind: DeferredKind::AccountLeave {
                profile: resolved.profile.clone().unwrap_or_default(),
                profile_id: row.profile_id.clone(),
                channel_id: resolved.channel_id,
                channel: resolved.name,
                operation_id,
            },
            replies: vec![PendingReply {
                profile_id: row.profile_id,
                receiver,
                report: None,
            }],
        })
    })();
    match result {
        Ok(deferred) => DispatchResult::Deferred(Box::new(deferred)),
        Err(error) => DispatchResult::Reply(failure(request_id.to_owned(), error), false),
    }
}

/// Mint one lifecycle preview ticket (F-040). The daemon merges a content-free
/// local pending block after the server preview returns.
fn channel_lifecycle_preview_command(
    value: &Value,
    request_id: &str,
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    workers: &mut WorkerRegistry,
) -> DispatchResult {
    let result = (|| -> Result<DeferredRemote, ErrorBody> {
        reject_fields(
            value,
            &[
                "version",
                "request_id",
                "command",
                "profile",
                "channel",
                "action",
            ],
        )?;
        let profile = field(value, "profile")?;
        let channel = field(value, "channel")?;
        let action = field(value, "action")?;
        if !matches!(action, "archive" | "restore" | "purge") {
            return Err(invalid_request());
        }
        let resolved = resolve_lifecycle_channel(journal.connection(), channel, profile)?;
        let row = profile_access(journal, profiles, workers, profile)?;
        let remote_channel_id = resolved
            .remote_channel_id
            .clone()
            .ok_or_else(ErrorBody::unsupported_lifecycle)?;
        let receiver = workers
            .submit(
                &row.profile_id,
                WorkerRequest::LifecyclePreview {
                    channel_id: remote_channel_id,
                    action: action.to_owned(),
                },
            )
            .ok_or_else(ErrorBody::profile_offline)?;
        Ok(DeferredRemote {
            request_id: request_id.to_owned(),
            kind: DeferredKind::LifecyclePreview {
                profile: resolved.profile.clone().unwrap_or_default(),
                profile_id: row.profile_id.clone(),
                channel_id: resolved.channel_id,
                channel: resolved.name,
                action: action.to_owned(),
            },
            replies: vec![PendingReply {
                profile_id: row.profile_id,
                receiver,
                report: None,
            }],
        })
    })();
    match result {
        Ok(deferred) => DispatchResult::Deferred(Box::new(deferred)),
        Err(error) => DispatchResult::Reply(failure(request_id.to_owned(), error), false),
    }
}

/// Preview retention eligibility (F-044). Local scope reads the journal in one
/// read transaction, keeps the 2 s budget and never contacts the server. Server
/// scope submits one worker request and merges the content-free local block.
fn history_preview_command(
    value: &Value,
    request_id: &str,
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    workers: &mut WorkerRegistry,
    sync_runtime: &mut SyncRuntime,
) -> DispatchResult {
    let result = (|| -> Result<DispatchResult, ErrorBody> {
        reject_fields(
            value,
            &[
                "version",
                "request_id",
                "command",
                "profile",
                "channel",
                "scope",
                "before",
                "older_than_seconds",
                "attachments_only",
            ],
        )?;
        let channel = field(value, "channel")?;
        let scope = field(value, "scope")?;
        if !matches!(scope, "local" | "server") {
            return Err(invalid_request());
        }
        let profile = optional_text(value, "profile", 32)?;
        if let Some(profile) = &profile
            && !client::validate_profile_name(profile)
        {
            return Err(profile_invalid());
        }
        let before = optional_text(value, "before", 32)?;
        let older_than_seconds = value
            .get("older_than_seconds")
            .map(|value| value.as_u64().ok_or_else(invalid_request))
            .transpose()?;
        if before.is_some() == older_than_seconds.is_some() {
            return Err(invalid_request());
        }
        let attachments_only = optional_switch(value, "attachments_only")?;
        if scope == "server" && attachments_only {
            return Err(invalid_request());
        }
        let resolved = resolve_history_channel(journal.connection(), channel, profile.as_deref())?;
        if scope == "local" {
            let Some(profile_id) = resolved.profile_id.clone() else {
                return Err(ErrorBody::unsupported_history());
            };
            if bindings::channel_purged(journal.connection(), &resolved.channel_id)? {
                return Err(ErrorBody::channel_purged());
            }
            if history_membership_revoked(journal.connection(), &resolved.channel_id)? {
                return Err(ErrorBody::membership_revoked());
            }
            let cutoff = match before {
                Some(before) => retention::normalize_cutoff(&before).ok_or_else(invalid_request)?,
                None => retention::cutoff_from_age(
                    SystemTime::now(),
                    older_than_seconds.unwrap_or_default(),
                ),
            };
            let preview = retention::local_preview(
                journal.connection(),
                &resolved.channel_id,
                &cutoff,
                attachments_only,
            )?;
            let mut body =
                local_history_value(journal.connection(), &resolved, &preview, attachments_only)?;
            if !preview.empty {
                let device_id = profiles::find_by_id(journal.connection(), &profile_id)
                    .ok()
                    .flatten()
                    .and_then(|row| row.device_id)
                    .unwrap_or_default();
                let preview_id = sync_runtime
                    .history_previews
                    .store(
                        &profile_id,
                        &device_id,
                        &resolved.channel_id,
                        &cutoff,
                        preview.high_water_seq,
                        &preview.digest,
                        body.clone(),
                        Instant::now(),
                    )
                    .ok_or_else(|| {
                        ErrorBody::new(
                            "preview_too_large",
                            false,
                            "The local preview exceeds its bounded size; narrow the cutoff and retry.",
                        )
                    })?;
                if let Some(object) = body.as_object_mut() {
                    object.insert("preview_id".into(), json!(preview_id));
                    object.insert(
                        "expires_at".into(),
                        json!(crate::server::events::rfc3339_utc(
                            SystemTime::now()
                                + Duration::from_secs(retention::LOCAL_PREVIEW_TTL_SECONDS)
                        )),
                    );
                }
            }
            return Ok(DispatchResult::Reply(
                success(request_id.to_owned(), body),
                false,
            ));
        }

        let Some(profile) = profile else {
            return Err(invalid_request());
        };
        let row = profile_access(journal, profiles, workers, &profile)?;
        let remote_channel_id = resolved
            .remote_channel_id
            .clone()
            .ok_or_else(ErrorBody::unsupported_lifecycle)?;
        let mut body = Map::new();
        body.insert("scope".into(), json!("server"));
        if let Some(before) = before {
            body.insert("before".into(), json!(before));
        }
        if let Some(seconds) = older_than_seconds {
            body.insert("older_than_seconds".into(), json!(seconds));
        }
        let receiver = workers
            .submit(
                &row.profile_id,
                WorkerRequest::HistoryPreview {
                    channel_id: remote_channel_id,
                    body: Value::Object(body),
                },
            )
            .ok_or_else(ErrorBody::profile_offline)?;
        Ok(DispatchResult::Deferred(Box::new(DeferredRemote {
            request_id: request_id.to_owned(),
            kind: DeferredKind::HistoryPreview {
                profile: resolved.profile.clone().unwrap_or_default(),
                profile_id: row.profile_id.clone(),
                channel_id: resolved.channel_id,
                channel: resolved.name,
            },
            replies: vec![PendingReply {
                profile_id: row.profile_id,
                receiver,
                report: None,
            }],
        })))
    })();
    match result {
        Ok(result) => result,
        Err(error) => DispatchResult::Reply(failure(request_id.to_owned(), error), false),
    }
}

/// Apply one unexpired, unchanged local preview (F-045). It recomputes
/// eligibility at the preview's cutoff and high-water mark, applies one thread
/// per short transaction, then schedules cache-file deletion on the file pool.
/// No worker request is made, so it works offline and keeps the 2 s budget.
fn history_apply_command(
    value: &Value,
    request_id: &str,
    journal: &mut Journal,
    sync_runtime: &mut SyncRuntime,
    files: &FilePool,
    spool_dir: &Spool,
) -> DispatchResult {
    let result = (|| -> Result<DispatchResult, ErrorBody> {
        reject_fields(value, &["version", "request_id", "command", "preview_id"])?;
        let preview_id = field(value, "preview_id")?;
        if Uuid::parse_str(preview_id).is_err() {
            return Err(invalid_request());
        }
        let preview = sync_runtime
            .history_previews
            .take_by_id(preview_id, Instant::now())?;
        let connection = journal.connection();
        let exists: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM channels WHERE channel_id = ?1)",
                rusqlite::params![preview.channel_id],
                |row| row.get(0),
            )
            .map_err(|_| bindings::journal_error())?;
        if !exists {
            return Err(history_stale_preview("expired"));
        }
        if bindings::channel_purged(connection, &preview.channel_id)? {
            return Err(ErrorBody::channel_purged());
        }
        if history_membership_revoked(connection, &preview.channel_id)? {
            return Err(ErrorBody::membership_revoked());
        }
        let local_channel: i64 = connection
            .query_row(
                "SELECT remote_channel_id IS NULL FROM channels WHERE channel_id = ?1",
                rusqlite::params![preview.channel_id],
                |row| row.get(0),
            )
            .map_err(|_| bindings::journal_error())?;
        if local_channel != 0 {
            return Err(ErrorBody::unsupported_history());
        }
        let attachments_only = preview
            .data
            .get("attachments_only")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let recomputed = retention::local_preview_at(
            connection,
            &preview.channel_id,
            &preview.cutoff,
            preview.high_water_seq,
            attachments_only,
        )?;
        if recomputed.digest != preview.digest {
            return Err(history_stale_preview("changed"));
        }

        let channel = preview
            .data
            .get("channel")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let profile = preview
            .data
            .get("profile")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let base = json!({
            "scope": "local",
            "channel_id": preview.channel_id,
            "channel": channel,
            "profile": profile,
            "profile_id": preview.profile_id,
            "cutoff": preview.cutoff,
            "cutoff_local": retention::local_cutoff(&preview.cutoff),
            "high_water_seq": preview.high_water_seq,
            "attachments_only": attachments_only,
            "reasons": preview.data.get("reasons").cloned().unwrap_or(Value::Null),
        });
        if recomputed.empty {
            let mut body = base;
            if let Some(object) = body.as_object_mut() {
                object.insert("trim_id".into(), Value::Null);
                object.insert("state".into(), json!("empty"));
                object.insert(
                    "counts".into(),
                    json!({"threads": 0, "messages": 0, "attachments": 0, "files": 0, "bytes": 0}),
                );
                object.insert(
                    "cache_bytes_remaining".into(),
                    json!(retention::cache_bytes_remaining(
                        connection,
                        &preview.channel_id
                    )?),
                );
                object.insert(
                    "sqlite_free_pages".into(),
                    json!(retention::sqlite_free_pages(connection)),
                );
                object.insert(
                    "wal_bytes".into(),
                    json!(journal_wal_bytes(spool_dir.state_dir())),
                );
            }
            return Ok(DispatchResult::Reply(
                success(request_id.to_owned(), body),
                false,
            ));
        }

        let counts_json = serde_json::json!({
            "threads": recomputed.counts.threads,
            "messages": recomputed.counts.messages,
            "attachments": recomputed.counts.attachments,
            "bytes": recomputed.counts.bytes,
        })
        .to_string();
        let trim_id = retention::start_local_trim(
            journal.connection(),
            &preview.channel_id,
            &preview.cutoff,
            preview.high_water_seq,
            &counts_json,
        )?;
        let rows = match retention::apply_local_rows(
            journal.connection_mut(),
            &preview.channel_id,
            &recomputed.eligible_threads,
            attachments_only,
        ) {
            Ok(rows) => rows,
            Err(error) => {
                let code = error.code;
                let _ = retention::set_local_trim_state(
                    journal.connection(),
                    &trim_id,
                    "failed",
                    &counts_json,
                    Some(code),
                );
                return Err(error);
            }
        };
        let done_counts = json!({
            "threads": rows.threads,
            "messages": rows.messages,
            "attachments": rows.attachments,
            "files": rows.cache_files.len(),
            "bytes": rows.bytes,
        });
        let done_json = done_counts.to_string();
        retention::set_local_trim_state(
            journal.connection(),
            &trim_id,
            "rows_done",
            &done_json,
            None,
        )?;
        for path in &rows.cache_files {
            files.remove(path);
        }
        retention::set_local_trim_state(
            journal.connection(),
            &trim_id,
            "completed",
            &done_json,
            None,
        )?;

        let mut body = base;
        if let Some(object) = body.as_object_mut() {
            object.insert("trim_id".into(), json!(trim_id));
            object.insert("state".into(), json!("completed"));
            object.insert("counts".into(), done_counts);
            object.insert(
                "cache_bytes_remaining".into(),
                json!(retention::cache_bytes_remaining(
                    journal.connection(),
                    &preview.channel_id
                )?),
            );
            object.insert(
                "sqlite_free_pages".into(),
                json!(retention::sqlite_free_pages(journal.connection())),
            );
            object.insert(
                "wal_bytes".into(),
                json!(journal_wal_bytes(spool_dir.state_dir())),
            );
        }
        Ok(DispatchResult::Reply(
            success(request_id.to_owned(), body),
            false,
        ))
    })();
    match result {
        Ok(result) => result,
        Err(error) => DispatchResult::Reply(failure(request_id.to_owned(), error), false),
    }
}

fn history_stale_preview(reason: &str) -> ErrorBody {
    ErrorBody::new(
        "stale_preview",
        false,
        "The local preview expired or changed; run the preview again.",
    )
    .with_details(json!({"reason": reason}))
}

/// Enable, update or disable one retention policy (F-048). A local policy is a
/// separate journal row and never calls the server. A server policy is a
/// deferred worker request and the server validates the phrase and fresh
/// sign-in.
fn history_policy_command(
    value: &Value,
    request_id: &str,
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    workers: &mut WorkerRegistry,
) -> DispatchResult {
    let result = (|| -> Result<DispatchResult, ErrorBody> {
        reject_fields(
            value,
            &[
                "version",
                "request_id",
                "command",
                "profile",
                "channel",
                "scope",
                "enabled",
                "older_than_seconds",
                "interval_seconds",
                "max_batch_threads",
                "max_batch_bytes",
                "expires_in_seconds",
                "confirm",
                "action",
            ],
        )?;
        let channel = field(value, "channel")?;
        let scope = field(value, "scope")?;
        if !matches!(scope, "local" | "server") {
            return Err(invalid_request());
        }
        let requested_action = value.get("action").and_then(Value::as_str);
        if let Some(action) = requested_action
            && !matches!(action, "grant" | "update" | "revoke")
        {
            return Err(invalid_request());
        }
        let enabled = value
            .get("enabled")
            .and_then(Value::as_bool)
            .ok_or_else(invalid_request)?;
        if let Some(action) = requested_action
            && (action == "revoke") == enabled
        {
            return Err(invalid_request());
        }
        let profile = value.get("profile").and_then(Value::as_str);
        if scope == "server" && profile.is_none() {
            return Err(invalid_request());
        }
        let resolved = resolve_history_channel(journal.connection(), channel, profile)?;
        if resolved.remote_channel_id.is_none() {
            return Err(ErrorBody::unsupported_history());
        }
        if scope == "local" {
            if let Some(error) =
                history_channel_refusal(journal.connection(), &resolved.channel_id)?
            {
                return Err(error);
            }
            let current = local_policy_values(journal.connection(), &resolved.channel_id)?;
            let older_than = value
                .get("older_than_seconds")
                .and_then(Value::as_u64)
                .or(current.map(|row| row.0))
                .unwrap_or(crate::retention::LOCAL_POLICY_DEFAULT_OLDER_THAN_SECONDS);
            let interval = value
                .get("interval_seconds")
                .and_then(Value::as_u64)
                .or(current.map(|row| row.1))
                .unwrap_or(crate::retention::LOCAL_POLICY_DEFAULT_INTERVAL_SECONDS);
            let threads = value
                .get("max_batch_threads")
                .and_then(Value::as_i64)
                .or(current.map(|row| row.2))
                .unwrap_or(crate::retention::LOCAL_POLICY_DEFAULT_MAX_BATCH_THREADS);
            let bytes = value
                .get("max_batch_bytes")
                .and_then(Value::as_i64)
                .or(current.map(|row| row.3))
                .unwrap_or(crate::retention::LOCAL_POLICY_DEFAULT_MAX_BATCH_BYTES);
            // `off` maps to disabled; the interval stays the previous value so a
            // later enable does not lose the schedule.
            let (enabled, interval) = if interval == 0 {
                (
                    false,
                    current
                        .map(|row| row.1)
                        .unwrap_or(crate::retention::LOCAL_POLICY_DEFAULT_INTERVAL_SECONDS),
                )
            } else {
                (enabled, interval)
            };
            let status = crate::retention::local_policy_set(
                journal.connection(),
                &resolved.channel_id,
                enabled,
                older_than,
                interval,
                threads,
                bytes,
                SystemTime::now(),
            )?;
            let mut body = status;
            if let Some(object) = body.as_object_mut() {
                object.insert("channel".into(), json!(resolved.name));
                object.insert("profile".into(), json!(resolved.profile));
                object.insert("profile_id".into(), json!(resolved.profile_id));
            }
            return Ok(DispatchResult::Reply(
                success(request_id.to_owned(), body),
                false,
            ));
        }
        let profile = profile.expect("server scope requires a profile");
        let row = profile_access(journal, profiles, workers, profile)?;
        let remote_channel_id = resolved
            .remote_channel_id
            .clone()
            .ok_or_else(ErrorBody::unsupported_history)?;
        let operation_id = Uuid::new_v4().to_string();
        let action = requested_action.unwrap_or(if enabled { "grant" } else { "revoke" });
        let mut body = serde_json::Map::new();
        body.insert("operation_id".into(), json!(operation_id));
        body.insert("action".into(), json!(action));
        for (key, field_name) in [
            ("min_age_seconds", "older_than_seconds"),
            ("max_batch_threads", "max_batch_threads"),
            ("max_batch_bytes", "max_batch_bytes"),
            ("interval_seconds", "interval_seconds"),
            ("expires_in_seconds", "expires_in_seconds"),
        ] {
            if let Some(value) = value.get(field_name) {
                body.insert(key.into(), value.clone());
            }
        }
        if let Some(confirm) = value.get("confirm") {
            body.insert("confirm".into(), confirm.clone());
        }
        let receiver = workers
            .submit(
                &row.profile_id,
                WorkerRequest::HistoryPolicy {
                    channel_id: remote_channel_id,
                    body: Value::Object(body),
                    operation_id: operation_id.clone(),
                },
            )
            .ok_or_else(ErrorBody::profile_offline)?;
        Ok(DispatchResult::Deferred(Box::new(DeferredRemote {
            request_id: request_id.to_owned(),
            kind: DeferredKind::HistoryPolicy {
                profile: resolved.profile.clone().unwrap_or_default(),
                profile_id: row.profile_id.clone(),
                channel_id: resolved.channel_id,
                channel: resolved.name,
                action: action.to_owned(),
            },
            replies: vec![PendingReply {
                profile_id: row.profile_id,
                receiver,
                report: None,
            }],
        })))
    })();
    match result {
        Ok(result) => result,
        Err(error) => DispatchResult::Reply(failure(request_id.to_owned(), error), false),
    }
}

type LocalPolicyValues = (u64, u64, i64, i64);

fn local_policy_values(
    connection: &rusqlite::Connection,
    channel_id: &str,
) -> Result<Option<LocalPolicyValues>, ErrorBody> {
    connection
        .query_row(
            "SELECT older_than_seconds, interval_seconds, max_batch_threads,
                    max_batch_bytes
             FROM retention_policies WHERE channel_id = ?1",
            rusqlite::params![channel_id],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?.max(1) as u64,
                    row.get::<_, i64>(1)?.max(1) as u64,
                    row.get(2)?,
                    row.get(3)?,
                ))
            },
        )
        .optional()
        .map_err(|_| bindings::journal_error())
}

/// Read one local policy or one server policy (F-048). A profile selects the
/// server read; without one the local journal is read.
fn history_policy_status_command(
    value: &Value,
    request_id: &str,
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    workers: &mut WorkerRegistry,
) -> DispatchResult {
    let result = (|| -> Result<DispatchResult, ErrorBody> {
        reject_fields(
            value,
            &["version", "request_id", "command", "profile", "channel"],
        )?;
        let channel = field(value, "channel")?;
        let profile = value.get("profile").and_then(Value::as_str);
        let resolved = resolve_history_channel(journal.connection(), channel, profile)?;
        if resolved.remote_channel_id.is_none() {
            return Err(ErrorBody::unsupported_history());
        }
        if let Some(profile) = profile {
            let row = profile_access(journal, profiles, workers, profile)?;
            let remote_channel_id = resolved
                .remote_channel_id
                .clone()
                .ok_or_else(ErrorBody::unsupported_history)?;
            let receiver = workers
                .submit(
                    &row.profile_id,
                    WorkerRequest::HistoryPolicyStatus {
                        channel_id: remote_channel_id,
                    },
                )
                .ok_or_else(ErrorBody::profile_offline)?;
            return Ok(DispatchResult::Deferred(Box::new(DeferredRemote {
                request_id: request_id.to_owned(),
                kind: DeferredKind::HistoryPolicyStatus {
                    profile: resolved.profile.clone().unwrap_or_default(),
                    profile_id: row.profile_id.clone(),
                    channel_id: resolved.channel_id,
                    channel: resolved.name,
                },
                replies: vec![PendingReply {
                    profile_id: row.profile_id,
                    receiver,
                    report: None,
                }],
            })));
        }
        if let Some(error) = history_channel_refusal(journal.connection(), &resolved.channel_id)? {
            return Err(error);
        }
        let status = crate::retention::local_policy_status(
            journal.connection(),
            &resolved.channel_id,
            SystemTime::now(),
        )?;
        let mut body = status;
        if let Some(object) = body.as_object_mut() {
            object.insert("channel".into(), json!(resolved.name));
            object.insert("profile".into(), json!(resolved.profile));
            object.insert("profile_id".into(), json!(resolved.profile_id));
        }
        Ok(DispatchResult::Reply(
            success(request_id.to_owned(), body),
            false,
        ))
    })();
    match result {
        Ok(result) => result,
        Err(error) => DispatchResult::Reply(failure(request_id.to_owned(), error), false),
    }
}

/// Run every due local retention policy at one instant (F-048). It uses F-045's
/// apply path, records a content-free result, collapses missed slots to one run
/// and pauses visibly on a volume spike, a partial failure or an unavailable
/// channel. It never calls the server.
fn run_local_policy_due_at(
    journal: &mut Journal,
    files: &FilePool,
    now: SystemTime,
) -> Result<(), ErrorBody> {
    let now_text = crate::server::events::rfc3339_utc(now);
    let due = crate::retention::local_policy_due(journal.connection(), now)?;
    for policy in due {
        let channel_id = policy.channel_id.clone();
        let next_due_at =
            crate::server::events::rfc3339_utc(now + Duration::from_secs(policy.interval_seconds));
        if bindings::channel_purged(journal.connection(), &channel_id)? {
            let report = json!({"outcome": "paused", "reason": "channel_unavailable"});
            crate::retention::local_policy_pause(
                journal.connection(),
                &channel_id,
                "channel_unavailable",
                &report,
                &now_text,
            )?;
            continue;
        }
        if history_membership_revoked(journal.connection(), &channel_id)? {
            let report = json!({"outcome": "paused", "reason": "channel_unavailable"});
            crate::retention::local_policy_pause(
                journal.connection(),
                &channel_id,
                "channel_unavailable",
                &report,
                &now_text,
            )?;
            continue;
        }
        let cutoff = crate::retention::cutoff_from_age(now, policy.older_than_seconds);
        let preview =
            crate::retention::local_preview(journal.connection(), &channel_id, &cutoff, false)?;
        if preview.counts.threads > policy.max_batch_threads
            || preview.counts.bytes > policy.max_batch_bytes as u64
        {
            let report = json!({
                "outcome": "paused",
                "reason": "volume_exceeded",
                "threads": preview.counts.threads,
                "messages": preview.counts.messages,
                "attachments": preview.counts.attachments,
                "bytes": preview.counts.bytes,
            });
            crate::retention::local_policy_pause(
                journal.connection(),
                &channel_id,
                "volume_exceeded",
                &report,
                &now_text,
            )?;
            continue;
        }
        if preview.empty {
            let report = json!({
                "threads": 0,
                "messages": 0,
                "attachments": 0,
                "files": 0,
                "bytes": 0,
            });
            crate::retention::local_policy_record_run(
                journal.connection(),
                &channel_id,
                None,
                "completed",
                &report,
                &next_due_at,
                &now_text,
            )?;
            continue;
        }
        let high_water: i64 = journal
            .connection()
            .query_row(
                "SELECT COALESCE(MAX(sequence), 0) FROM events WHERE channel_id = ?1",
                rusqlite::params![channel_id],
                |row| row.get(0),
            )
            .map_err(|_| bindings::journal_error())?;
        let counts_json = json!({
            "threads": preview.counts.threads,
            "messages": preview.counts.messages,
            "attachments": preview.counts.attachments,
            "bytes": preview.counts.bytes,
        })
        .to_string();
        let trim_id = crate::retention::start_local_trim_triggered(
            journal.connection(),
            &channel_id,
            &cutoff,
            high_water,
            &counts_json,
            "schedule",
        )?;
        let rows = match crate::retention::apply_local_rows(
            journal.connection_mut(),
            &channel_id,
            &preview.eligible_threads,
            false,
        ) {
            Ok(rows) => rows,
            Err(error) => {
                let code = error.code;
                let _ = crate::retention::set_local_trim_state(
                    journal.connection(),
                    &trim_id,
                    "failed",
                    &counts_json,
                    Some(code),
                );
                let report = json!({
                    "outcome": "failed",
                    "error_class": code,
                    "threads": preview.counts.threads,
                    "messages": preview.counts.messages,
                    "attachments": preview.counts.attachments,
                    "bytes": preview.counts.bytes,
                });
                crate::retention::local_policy_pause(
                    journal.connection(),
                    &channel_id,
                    "local_failure",
                    &report,
                    &now_text,
                )?;
                continue;
            }
        };
        let done_counts = json!({
            "threads": rows.threads,
            "messages": rows.messages,
            "attachments": rows.attachments,
            "files": rows.cache_files.len(),
            "bytes": rows.bytes,
        });
        let done_json = done_counts.to_string();
        crate::retention::set_local_trim_state(
            journal.connection(),
            &trim_id,
            "rows_done",
            &done_json,
            None,
        )?;
        for path in &rows.cache_files {
            files.remove(path);
        }
        crate::retention::set_local_trim_state(
            journal.connection(),
            &trim_id,
            "completed",
            &done_json,
            None,
        )?;
        crate::retention::local_policy_record_run(
            journal.connection(),
            &channel_id,
            Some(&trim_id),
            "completed",
            &done_counts,
            &next_due_at,
            &now_text,
        )?;
    }
    Ok(())
}

/// The journal WAL sidecar's size. A missing sidecar is zero.
fn journal_wal_bytes(state_dir: &std::path::Path) -> i64 {
    let mut path = state_dir.join(JOURNAL_FILE).into_os_string();
    path.push("-wal");
    std::fs::metadata(std::path::Path::new(&path))
        .map(|metadata| metadata.len() as i64)
        .unwrap_or(0)
}

/// Rehydrate one evicted thread (F-045). A thread that was never evicted is
/// answered locally with `already_present` and no write; otherwise the worker
/// fetches bounded filtered pages and the daemon writes one transaction.
fn history_retrieve_command(
    value: &Value,
    request_id: &str,
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    workers: &mut WorkerRegistry,
) -> DispatchResult {
    let result = (|| -> Result<DispatchResult, ErrorBody> {
        reject_fields(
            value,
            &[
                "version",
                "request_id",
                "command",
                "profile",
                "channel",
                "thread",
            ],
        )?;
        let channel = field(value, "channel")?;
        let thread_id = field(value, "thread")?;
        if Uuid::parse_str(thread_id).is_err() {
            return Err(invalid_request());
        }
        let profile = optional_text(value, "profile", 32)?;
        if let Some(profile) = &profile
            && !client::validate_profile_name(profile)
        {
            return Err(profile_invalid());
        }
        let resolved = resolve_history_channel(journal.connection(), channel, profile.as_deref())?;
        let Some(_profile_id) = resolved.profile_id.clone() else {
            return Err(ErrorBody::unsupported_history());
        };
        if let Some(error) = history_channel_refusal(journal.connection(), &resolved.channel_id)? {
            return Err(error);
        }
        let Some(remote_channel_id) = resolved.remote_channel_id.clone() else {
            return Err(ErrorBody::unsupported_history());
        };
        let connection = journal.connection();
        let known: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM messages
                 WHERE channel_id = ?1 AND thread_id = ?2)",
                rusqlite::params![resolved.channel_id, thread_id],
                |row| row.get(0),
            )
            .map_err(|_| bindings::journal_error())?;
        let evicted: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM messages
                 WHERE channel_id = ?1 AND thread_id = ?2 AND evicted_at IS NOT NULL)",
                rusqlite::params![resolved.channel_id, thread_id],
                |row| row.get(0),
            )
            .map_err(|_| bindings::journal_error())?;
        let base = json!({
            "scope": "local",
            "channel_id": resolved.channel_id,
            "channel": resolved.name,
            "profile": resolved.profile,
            "profile_id": resolved.profile_id,
            "thread_id": thread_id,
        });
        if known && !evicted {
            let mut body = base;
            if let Some(object) = body.as_object_mut() {
                object.insert("already_present".into(), json!(true));
                object.insert(
                    "counts".into(),
                    json!({"updated": 0, "inserted": 0, "attachments": 0}),
                );
            }
            return Ok(DispatchResult::Reply(
                success(request_id.to_owned(), body),
                false,
            ));
        }

        // Start after the thread's first server sequence when known, or after
        // the first local event that names one of its messages.
        let first_seq: Option<i64> = connection
            .query_row(
                "SELECT MIN(remote_seq) FROM messages
                 WHERE channel_id = ?1 AND thread_id = ?2 AND remote_seq IS NOT NULL",
                rusqlite::params![resolved.channel_id, thread_id],
                |row| row.get::<_, Option<i64>>(0),
            )
            .map_err(|_| bindings::journal_error())?;
        let first_seq = match first_seq {
            Some(seq) => seq,
            None => connection
                .query_row(
                    "SELECT MIN(e.sequence) FROM events e
                     WHERE e.channel_id = ?1 AND e.kind = 'message_published'
                       AND json_extract(e.payload, '$.message_id') IN (
                           SELECT message_id FROM messages
                           WHERE channel_id = ?1 AND thread_id = ?2
                       )",
                    rusqlite::params![resolved.channel_id, thread_id],
                    |row| row.get::<_, Option<i64>>(0),
                )
                .map_err(|_| bindings::journal_error())?
                .unwrap_or(1),
        };
        let after_seq = (first_seq - 1).max(0);

        let Some(profile) = resolved.profile.clone() else {
            return Err(profile_invalid());
        };
        let row = profile_access(journal, profiles, workers, &profile)?;
        let receiver = workers
            .submit(
                &row.profile_id,
                WorkerRequest::HistoryRetrieve {
                    channel_id: remote_channel_id,
                    thread_id: thread_id.to_owned(),
                    after_seq,
                },
            )
            .ok_or_else(ErrorBody::profile_offline)?;
        Ok(DispatchResult::Deferred(Box::new(DeferredRemote {
            request_id: request_id.to_owned(),
            kind: DeferredKind::HistoryRetrieve {
                profile,
                profile_id: row.profile_id.clone(),
                channel_id: resolved.channel_id,
                channel: resolved.name,
                thread_id: thread_id.to_owned(),
            },
            replies: vec![PendingReply {
                profile_id: row.profile_id,
                receiver,
                report: None,
            }],
        })))
    })();
    match result {
        Ok(result) => result,
        Err(error) => DispatchResult::Reply(failure(request_id.to_owned(), error), false),
    }
}

/// Resolve a channel by short name or immutable ID, with an optional profile.
fn resolve_history_channel(
    connection: &rusqlite::Connection,
    channel: &str,
    profile: Option<&str>,
) -> Result<bindings::ChannelRef, ErrorBody> {
    match bindings::resolve_channel(connection, channel, profile) {
        Ok(resolved) => Ok(resolved),
        Err(error)
            if matches!(error.code, "invalid_name" | "unknown_channel")
                && Uuid::parse_str(channel).is_ok() =>
        {
            if let Some(profile) = profile
                && !client::validate_profile_name(profile)
            {
                return Err(profile_invalid());
            }
            match connection.query_row(
                "SELECT c.channel_id, c.name, c.generation, c.desired_state,
                        c.observed_state, c.profile_id, p.name, c.remote_channel_id,
                        c.detached_at, c.cache_cleared_at
                 FROM channels c
                 LEFT JOIN profiles p ON p.profile_id = c.profile_id
                 WHERE c.channel_id = ?1 AND (?2 IS NULL OR p.name = ?2)",
                rusqlite::params![channel, profile],
                |row| {
                    Ok(bindings::ChannelRef {
                        channel_id: row.get(0)?,
                        name: row.get(1)?,
                        generation: row.get(2)?,
                        desired: row.get(3)?,
                        observed: row.get(4)?,
                        profile_id: row.get(5)?,
                        profile: row.get(6)?,
                        remote_channel_id: row.get(7)?,
                        detached_at: row.get(8)?,
                        cache_cleared_at: row.get(9)?,
                    })
                },
            ) {
                Ok(resolved) => Ok(resolved),
                Err(rusqlite::Error::QueryReturnedNoRows) => Err(error),
                Err(_) => Err(bindings::journal_error()),
            }
        }
        Err(error) => Err(error),
    }
}

fn history_membership_revoked(
    connection: &rusqlite::Connection,
    channel_id: &str,
) -> Result<bool, ErrorBody> {
    connection
        .query_row(
            "SELECT observed_state = 'membership_revoked'
                    OR COALESCE(last_error, '') = 'membership_revoked'
             FROM channels WHERE channel_id = ?1",
            rusqlite::params![channel_id],
            |row| row.get::<_, i64>(0),
        )
        .map(|value| value != 0)
        .map_err(|_| bindings::journal_error())
}

/// A local history command is refused on a channel that is already purged or
/// whose membership was revoked (F-045). The same check runs again when an
/// explicit retrieval reply arrives, so a purge that landed while the worker
/// was fetching cannot write content back into the local channel.
fn history_channel_refusal(
    connection: &rusqlite::Connection,
    channel_id: &str,
) -> Result<Option<ErrorBody>, ErrorBody> {
    if bindings::channel_purged(connection, channel_id)? {
        return Ok(Some(ErrorBody::channel_purged()));
    }
    if history_membership_revoked(connection, channel_id)? {
        return Ok(Some(ErrorBody::membership_revoked()));
    }
    Ok(None)
}

fn history_reasons(value: &crate::retention::RetentionResult) -> Value {
    Value::Object(
        value
            .reasons
            .iter()
            .map(|(reason, count)| ((*reason).to_owned(), json!(count)))
            .collect(),
    )
}

/// The local-scope preview response: counts, reasons, unique bytes, the local
/// pending/spool block and a local ticket ID. It never carries content.
fn local_history_value(
    connection: &rusqlite::Connection,
    resolved: &bindings::ChannelRef,
    preview: &crate::retention::RetentionResult,
    attachments_only: bool,
) -> Result<Value, ErrorBody> {
    let local = snapshot::leave_local(connection, &resolved.channel_id)?;
    Ok(json!({
        "scope": "local",
        "channel_id": resolved.channel_id,
        "channel": resolved.name,
        "profile": resolved.profile,
        "profile_id": resolved.profile_id,
        "cutoff": preview.cutoff,
        "cutoff_local": retention::local_cutoff(&preview.cutoff),
        "high_water_seq": preview.high_water_seq,
        "empty": preview.empty,
        "counts": {
            "threads": preview.counts.threads,
            "messages": preview.counts.messages,
            "attachments": preview.counts.attachments,
            "bytes": preview.counts.bytes,
        },
        "reasons": history_reasons(preview),
        "estimated_delay_seconds": retention::estimated_delay_seconds(&preview.counts),
        "attachments_only": attachments_only,
        "preview_id": Value::Null,
        "expires_at": Value::Null,
        "digest": preview.digest,
        "retention_revision": 0,
        "legal_hold": false,
        "devices": [],
        "backup_expiry": Value::Null,
        "backup_expiry_known": false,
        "local": local,
    }))
}

/// Archive or restore one remote channel (F-040). The ticket and phrase come
/// from the server preview; the daemon generates the operation ID so a lost
/// response can be settled through the account-keyed receipt.
fn channel_lifecycle_action_command(
    value: &Value,
    request_id: &str,
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    workers: &mut WorkerRegistry,
    action: &str,
) -> DispatchResult {
    let result = (|| -> Result<DeferredRemote, ErrorBody> {
        reject_fields(
            value,
            &[
                "version",
                "request_id",
                "command",
                "profile",
                "channel",
                "ticket",
                "confirm",
            ],
        )?;
        let profile = field(value, "profile")?;
        let channel = field(value, "channel")?;
        let ticket = field(value, "ticket")?;
        let confirm = field(value, "confirm")?;
        let resolved = resolve_lifecycle_channel(journal.connection(), channel, profile)?;
        let row = profile_access(journal, profiles, workers, profile)?;
        let remote_channel_id = resolved
            .remote_channel_id
            .clone()
            .ok_or_else(ErrorBody::unsupported_lifecycle)?;
        let operation_id = Uuid::new_v4().to_string();
        let body = json!({
            "operation_id": operation_id,
            "ticket_id": ticket,
            "confirm": confirm,
        });
        let receiver = workers
            .submit(
                &row.profile_id,
                WorkerRequest::LifecycleAction {
                    channel_id: remote_channel_id,
                    action: action.to_owned(),
                    body,
                    operation_id: operation_id.clone(),
                },
            )
            .ok_or_else(ErrorBody::profile_offline)?;
        Ok(DeferredRemote {
            request_id: request_id.to_owned(),
            kind: DeferredKind::LifecycleAction {
                profile: resolved.profile.clone().unwrap_or_default(),
                profile_id: row.profile_id.clone(),
                channel_id: resolved.channel_id,
                channel: resolved.name,
                action: action.to_owned(),
                operation_id,
            },
            replies: vec![PendingReply {
                profile_id: row.profile_id,
                receiver,
                report: None,
            }],
        })
    })();
    match result {
        Ok(deferred) => DispatchResult::Deferred(Box::new(deferred)),
        Err(error) => DispatchResult::Reply(failure(request_id.to_owned(), error), false),
    }
}

/// Approve one purge ticket as a second distinct human administrator (F-043).
/// The requester and approver paths stay separate commands.
fn channel_purge_approve_command(
    value: &Value,
    request_id: &str,
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    workers: &mut WorkerRegistry,
) -> DispatchResult {
    let result = (|| -> Result<DeferredRemote, ErrorBody> {
        reject_fields(
            value,
            &[
                "version",
                "request_id",
                "command",
                "profile",
                "channel",
                "ticket",
            ],
        )?;
        let profile = field(value, "profile")?;
        let channel = field(value, "channel")?;
        let ticket = field(value, "ticket")?;
        let resolved = resolve_lifecycle_channel(journal.connection(), channel, profile)?;
        let row = profile_access(journal, profiles, workers, profile)?;
        let remote_channel_id = resolved
            .remote_channel_id
            .clone()
            .ok_or_else(ErrorBody::unsupported_lifecycle)?;
        let operation_id = Uuid::new_v4().to_string();
        let body = json!({
            "operation_id": operation_id,
            "ticket_id": ticket,
        });
        let receiver = workers
            .submit(
                &row.profile_id,
                WorkerRequest::PurgeApprove {
                    channel_id: remote_channel_id,
                    body,
                    operation_id: operation_id.clone(),
                },
            )
            .ok_or_else(ErrorBody::profile_offline)?;
        Ok(DeferredRemote {
            request_id: request_id.to_owned(),
            kind: DeferredKind::PurgeApprove {
                profile: resolved.profile.clone().unwrap_or_default(),
                profile_id: row.profile_id.clone(),
                channel_id: resolved.channel_id,
                channel: resolved.name,
                operation_id,
            },
            replies: vec![PendingReply {
                profile_id: row.profile_id,
                receiver,
                report: None,
            }],
        })
    })();
    match result {
        Ok(deferred) => DispatchResult::Deferred(Box::new(deferred)),
        Err(error) => DispatchResult::Reply(failure(request_id.to_owned(), error), false),
    }
}

/// Read one channel's lifecycle status (F-040).
fn channel_status_command(
    value: &Value,
    request_id: &str,
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    workers: &mut WorkerRegistry,
) -> DispatchResult {
    let result = (|| -> Result<DeferredRemote, ErrorBody> {
        reject_fields(
            value,
            &["version", "request_id", "command", "profile", "channel"],
        )?;
        let profile = field(value, "profile")?;
        let channel = field(value, "channel")?;
        let resolved = resolve_lifecycle_channel(journal.connection(), channel, profile)?;
        let row = profile_access(journal, profiles, workers, profile)?;
        let remote_channel_id = resolved
            .remote_channel_id
            .clone()
            .ok_or_else(ErrorBody::unsupported_lifecycle)?;
        let receiver = workers
            .submit(
                &row.profile_id,
                WorkerRequest::LifecycleStatus {
                    channel_id: remote_channel_id,
                },
            )
            .ok_or_else(ErrorBody::profile_offline)?;
        Ok(DeferredRemote {
            request_id: request_id.to_owned(),
            kind: DeferredKind::LifecycleStatus {
                profile: resolved.profile.clone().unwrap_or_default(),
                profile_id: row.profile_id.clone(),
                channel_id: resolved.channel_id,
                channel: resolved.name,
            },
            replies: vec![PendingReply {
                profile_id: row.profile_id,
                receiver,
                report: None,
            }],
        })
    })();
    match result {
        Ok(deferred) => DispatchResult::Deferred(Box::new(deferred)),
        Err(error) => DispatchResult::Reply(failure(request_id.to_owned(), error), false),
    }
}

/// Request one authorised server history trim (F-046). The worker generates an
/// operation ID, submits the trim route and settles an uncertain outcome with
/// the account-keyed receipt.
fn history_trim_command(
    value: &Value,
    request_id: &str,
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    workers: &mut WorkerRegistry,
) -> DispatchResult {
    let result = (|| -> Result<DeferredRemote, ErrorBody> {
        reject_fields(
            value,
            &[
                "version",
                "request_id",
                "command",
                "profile",
                "channel",
                "preview_id",
                "confirm",
            ],
        )?;
        let profile = field(value, "profile")?;
        let channel = field(value, "channel")?;
        let preview_id = field(value, "preview_id")?;
        let confirm = field(value, "confirm")?;
        if Uuid::parse_str(preview_id).is_err() {
            return Err(invalid_request());
        }
        let resolved = resolve_history_channel(journal.connection(), channel, Some(profile))?;
        let row = profile_access(journal, profiles, workers, profile)?;
        let remote_channel_id = resolved
            .remote_channel_id
            .clone()
            .ok_or_else(ErrorBody::unsupported_history)?;
        let operation_id = Uuid::new_v4().to_string();
        let body = json!({
            "operation_id": operation_id,
            "preview_id": preview_id,
            "confirm": confirm,
        });
        let receiver = workers
            .submit(
                &row.profile_id,
                WorkerRequest::HistoryTrim {
                    channel_id: remote_channel_id,
                    body,
                    operation_id: operation_id.clone(),
                },
            )
            .ok_or_else(ErrorBody::profile_offline)?;
        Ok(DeferredRemote {
            request_id: request_id.to_owned(),
            kind: DeferredKind::HistoryTrim {
                profile: resolved.profile.clone().unwrap_or_default(),
                profile_id: row.profile_id.clone(),
                channel_id: resolved.channel_id,
                channel: resolved.name,
                preview_id: preview_id.to_owned(),
                operation_id,
            },
            replies: vec![PendingReply {
                profile_id: row.profile_id,
                receiver,
                report: None,
            }],
        })
    })();
    match result {
        Ok(deferred) => DispatchResult::Deferred(Box::new(deferred)),
        Err(error) => DispatchResult::Reply(failure(request_id.to_owned(), error), false),
    }
}

/// Cancel one trim job (F-046). Trim jobs only; a purge job answers
/// `job_not_cancellable` on the server.
fn history_cancel_command(
    value: &Value,
    request_id: &str,
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    workers: &mut WorkerRegistry,
) -> DispatchResult {
    let result = (|| -> Result<DeferredRemote, ErrorBody> {
        reject_fields(
            value,
            &["version", "request_id", "command", "profile", "job_id"],
        )?;
        let profile = match value.get("profile").and_then(Value::as_str) {
            Some(profile) => profile.to_owned(),
            None => {
                let rows = profiles::list(journal.connection()).map_err(profile_error_body)?;
                let mut signed_in = rows
                    .into_iter()
                    .filter(|row| row.desired_state == profiles::SIGNED_IN);
                let first = signed_in.next().ok_or_else(ErrorBody::profile_offline)?;
                if signed_in.next().is_some() {
                    return Err(ErrorBody::ambiguous_profile());
                }
                first.name
            }
        };
        let job_id = field(value, "job_id")?;
        if Uuid::parse_str(job_id).is_err() {
            return Err(ErrorBody::invalid_payload());
        }
        let row = profile_access(journal, profiles, workers, &profile)?;
        let operation_id = Uuid::new_v4().to_string();
        let body = json!({ "operation_id": operation_id });
        let receiver = workers
            .submit(
                &row.profile_id,
                WorkerRequest::HistoryCancel {
                    job_id: job_id.to_owned(),
                    body,
                    operation_id: operation_id.clone(),
                },
            )
            .ok_or_else(ErrorBody::profile_offline)?;
        Ok(DeferredRemote {
            request_id: request_id.to_owned(),
            kind: DeferredKind::HistoryCancel {
                profile: profile.to_owned(),
                profile_id: row.profile_id.clone(),
                job_id: job_id.to_owned(),
                operation_id,
            },
            replies: vec![PendingReply {
                profile_id: row.profile_id,
                receiver,
                report: None,
            }],
        })
    })();
    match result {
        Ok(deferred) => DispatchResult::Deferred(Box::new(deferred)),
        Err(error) => DispatchResult::Reply(failure(request_id.to_owned(), error), false),
    }
}

/// Read one purge or trim job's durable status (F-041/F-046).
fn job_status_command(
    value: &Value,
    request_id: &str,
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    workers: &mut WorkerRegistry,
) -> DispatchResult {
    let result = (|| -> Result<DeferredRemote, ErrorBody> {
        reject_fields(
            value,
            &["version", "request_id", "command", "profile", "job_id"],
        )?;
        let profile = match value.get("profile").and_then(Value::as_str) {
            Some(profile) => profile.to_owned(),
            None => {
                let rows = profiles::list(journal.connection()).map_err(profile_error_body)?;
                let mut signed_in = rows
                    .into_iter()
                    .filter(|row| row.desired_state == profiles::SIGNED_IN);
                let first = signed_in.next().ok_or_else(ErrorBody::profile_offline)?;
                if signed_in.next().is_some() {
                    return Err(ErrorBody::ambiguous_profile());
                }
                first.name
            }
        };
        let job_id = field(value, "job_id")?;
        if Uuid::parse_str(job_id).is_err() {
            return Err(ErrorBody::invalid_payload());
        }
        let row = profile_access(journal, profiles, workers, &profile)?;
        let receiver = workers
            .submit(
                &row.profile_id,
                WorkerRequest::JobStatus {
                    job_id: job_id.to_owned(),
                },
            )
            .ok_or_else(ErrorBody::profile_offline)?;
        Ok(DeferredRemote {
            request_id: request_id.to_owned(),
            kind: DeferredKind::JobStatus {
                profile: profile.to_owned(),
                profile_id: row.profile_id.clone(),
                job_id: job_id.to_owned(),
            },
            replies: vec![PendingReply {
                profile_id: row.profile_id,
                receiver,
                report: None,
            }],
        })
    })();
    match result {
        Ok(deferred) => DispatchResult::Deferred(Box::new(deferred)),
        Err(error) => DispatchResult::Reply(failure(request_id.to_owned(), error), false),
    }
}

fn channel_list_command(
    value: &Value,
    request_id: &str,
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    workers: &mut WorkerRegistry,
) -> DispatchResult {
    let result = (|| -> Result<DispatchResult, ErrorBody> {
        reject_fields(value, &["version", "request_id", "command"])?;
        let rows = profiles::list(journal.connection()).map_err(profile_error_body)?;
        let mut replies = Vec::new();
        for row in rows {
            if row.desired_state != profiles::SIGNED_IN {
                continue;
            }
            let paused = profiles
                .by_id(&row.profile_id)
                .map(|entry| entry.status.clone())
                .is_some_and(|status| {
                    status == profiles::REAUTH_REQUIRED || status == profiles::LOCKED
                });
            if paused {
                continue;
            }
            let identity = WorkerIdentity::from_row(&row);
            if !workers.ensure(identity, None) {
                continue;
            }
            let replay = replay_requests(journal, &row.profile_id)?;
            let known = bindings::remote_ids(journal.connection(), &row.profile_id)?;
            if let Some(receiver) = workers.submit(
                &row.profile_id,
                WorkerRequest::Reconcile {
                    full: true,
                    replay,
                    known_remote_ids: known,
                },
            ) {
                replies.push(PendingReply {
                    profile_id: row.profile_id,
                    receiver,
                    report: None,
                });
            }
        }
        if replies.is_empty() {
            let data = bindings::channel_list(journal.connection(), profiles)?;
            return Ok(DispatchResult::Reply(
                success(request_id.to_owned(), data),
                false,
            ));
        }
        Ok(DispatchResult::Deferred(Box::new(DeferredRemote {
            request_id: request_id.to_owned(),
            kind: DeferredKind::ChannelList,
            replies,
        })))
    })();
    match result {
        Ok(outcome) => outcome,
        Err(error) => DispatchResult::Reply(failure(request_id.to_owned(), error), false),
    }
}

fn profile_logout_command(
    value: &Value,
    request_id: &str,
    journal: &mut Journal,
    workers: &mut WorkerRegistry,
) -> DispatchResult {
    let result = (|| -> Result<DispatchResult, ErrorBody> {
        reject_fields(value, &["version", "request_id", "command", "profile"])?;
        let profile = field(value, "profile")?;
        if !client::validate_profile_name(profile) {
            return Err(ClientError::InvalidProfile.to_error_body());
        }
        let row = profiles::find_by_name(journal.connection(), profile)
            .map_err(profile_error_body)?
            .ok_or_else(|| ClientError::InvalidProfile.to_error_body())?;
        if row.desired_state != profiles::SIGNED_IN {
            return Ok(DispatchResult::Reply(
                success(
                    request_id.to_owned(),
                    json!({
                        "profile": row.name,
                        "logged_out": true,
                        "state": profiles::LOGGED_OUT,
                    }),
                ),
                false,
            ));
        }
        let identity = WorkerIdentity::from_row(&row);
        if !workers.ensure(identity, None) {
            return Err(ErrorBody::profile_offline());
        }
        // Logout authenticates with the refresh secret, so it works after
        // access-token expiry. The worker revokes; the service thread deletes
        // the secret and writes the journal.
        let receiver = workers
            .submit(&row.profile_id, WorkerRequest::Logout)
            .ok_or_else(ErrorBody::profile_offline)?;
        let profile_id = row.profile_id.clone();
        Ok(DispatchResult::Deferred(Box::new(DeferredRemote {
            request_id: request_id.to_owned(),
            kind: DeferredKind::Logout { row },
            replies: vec![PendingReply {
                profile_id,
                receiver,
                report: None,
            }],
        })))
    })();
    match result {
        Ok(outcome) => outcome,
        Err(error) => DispatchResult::Reply(failure(request_id.to_owned(), error), false),
    }
}

fn queue_resubmit_command(
    value: &Value,
    request_id: &str,
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    workers: &mut WorkerRegistry,
) -> DispatchResult {
    let result = (|| -> Result<DispatchResult, ErrorBody> {
        reject_fields(value, &["version", "request_id", "command", "operation_id"])?;
        let operation_id = field(value, "operation_id")?;
        // Expiry and barriers are evaluated before the receipt lookup; a row
        // that can no longer be sent is never replayed late.
        let _ = messages::expire_queued(journal.connection());
        let source = messages::resubmit_source(journal.connection(), operation_id)?;
        if messages::source_expired(journal.connection(), &source)? {
            return Err(ErrorBody::queue_expired());
        }
        // A reply to a thread the server retired is never sent. It stays held
        // until the operator discards it (F-047, S8-R9).
        if source.held && source.reason.as_deref() == Some("thread_retired") {
            return Err(ErrorBody::thread_retired());
        }
        if let Some(reason) = messages::barrier_for(
            journal.connection(),
            &source.profile_id,
            &source.channel_id,
            source.generation,
        )? {
            if !source.held
                && let Some(entry) = messages::queue_entry(journal.connection(), operation_id)?
            {
                messages::hold_draft(journal.connection_mut(), &entry, reason)?;
            }
            return Err(barrier_body(reason));
        }
        // A held draft pinned to a stale generation stays held even while the
        // local generation still equals the draft's: catch-up has not landed
        // yet, and a stale draft is never rebased (S4-R3). Refuse before any
        // remote lookup so a resubmit cannot report `queued` for a row the
        // next publish will refuse.
        if source.held && source.reason.as_deref() == Some("stale_generation") {
            return Err(barrier_body("stale_generation"));
        }
        worker_profile(journal, profiles, workers, &source.profile_id)?;
        let profile_id = source.profile_id.clone();
        let receiver = workers
            .submit(
                &profile_id,
                WorkerRequest::FetchOperation {
                    channel_id: source.remote_channel_id.clone(),
                    operation_id: source.operation_id.clone(),
                },
            )
            .ok_or_else(ErrorBody::remote_unavailable)?;
        Ok(DispatchResult::Deferred(Box::new(DeferredRemote {
            request_id: request_id.to_owned(),
            kind: DeferredKind::Resubmit {
                source: Box::new(source),
            },
            replies: vec![PendingReply {
                profile_id,
                receiver,
                report: None,
            }],
        })))
    })();
    match result {
        Ok(outcome) => outcome,
        Err(error) => DispatchResult::Reply(failure(request_id.to_owned(), error), false),
    }
}

fn device_set_label_command(
    value: &Value,
    request_id: &str,
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    workers: &mut WorkerRegistry,
) -> DispatchResult {
    let result = (|| -> Result<DeferredRemote, ErrorBody> {
        reject_fields(
            value,
            &["version", "request_id", "command", "profile", "label"],
        )?;
        let profile = field(value, "profile")?;
        let label = field(value, "label")?;
        validate_remote_label(label, 64)?;
        let row = profile_access(journal, profiles, workers, profile)?;
        let device_id = row
            .device_id
            .clone()
            .ok_or_else(ErrorBody::profile_offline)?;
        let receiver = workers
            .submit(
                &row.profile_id,
                WorkerRequest::PatchDevice {
                    device_id,
                    body: json!({"hostname_label": label}),
                },
            )
            .ok_or_else(ErrorBody::profile_offline)?;
        Ok(DeferredRemote {
            request_id: request_id.to_owned(),
            kind: DeferredKind::DeviceLabel { row: row.clone() },
            replies: vec![PendingReply {
                profile_id: row.profile_id.clone(),
                receiver,
                report: None,
            }],
        })
    })();
    match result {
        Ok(deferred) => DispatchResult::Deferred(Box::new(deferred)),
        Err(error) => DispatchResult::Reply(failure(request_id.to_owned(), error), false),
    }
}

fn lease_not_found() -> ErrorBody {
    ErrorBody::new("not_found", false, "The lease was not found.")
}

fn lease_expired() -> ErrorBody {
    ErrorBody::new(
        "lease_expired",
        false,
        "The lease expired; acquire a fresh claim before acting.",
    )
}

fn lease_superseded() -> ErrorBody {
    ErrorBody::new(
        "lease_superseded",
        false,
        "The lease is no longer the current claim; a newer fencing number superseded it.",
    )
}

fn invalid_effect_state() -> ErrorBody {
    ErrorBody::new(
        "invalid_effect_state",
        false,
        "The effect phase or resolution transition is not allowed.",
    )
}

fn valid_effect_phase(phase: &str) -> bool {
    matches!(
        phase,
        crate::claims::PHASE_INTENT
            | crate::claims::PHASE_STARTED
            | crate::claims::PHASE_COMPLETED
            | crate::claims::PHASE_UNCERTAIN
    )
}

fn valid_resolution(resolution: &str) -> bool {
    matches!(
        resolution,
        crate::claims::RESOLUTION_COMPLETED
            | crate::claims::RESOLUTION_NOT_STARTED
            | crate::claims::RESOLUTION_UNKNOWN_ACCEPTED
    )
}

#[allow(clippy::too_many_arguments)]
fn claim_command(
    value: &Value,
    request_id: &str,
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    workers: &mut WorkerRegistry,
    sessions: &mut Sessions,
    session_token: &str,
) -> DispatchResult {
    let result = (|| -> Result<DeferredRemote, ErrorBody> {
        reject_fields(
            value,
            &[
                "version",
                "request_id",
                "command",
                "session",
                "operation_id",
                "message_id",
                "generation",
            ],
        )?;
        let operation_id = field(value, "operation_id")?;
        let message_id = field(value, "message_id")?;
        if Uuid::parse_str(operation_id).is_err() || Uuid::parse_str(message_id).is_err() {
            return Err(invalid_request());
        }
        let (context, grant) = authorize_session(sessions, session_token, journal, "claim")?;
        let profile_id = remote_profile(journal.connection(), profiles, &context)?
            .ok_or_else(ErrorBody::unsupported_claims)?;
        let remote_channel_id = context
            .remote_channel_id
            .clone()
            .ok_or_else(ErrorBody::unsupported_claims)?;
        let generation = match value.get("generation") {
            None => context.generation,
            Some(Value::Number(number)) => number.as_i64().ok_or_else(invalid_request)?,
            Some(_) => return Err(invalid_request()),
        };
        if generation < 1 {
            return Err(invalid_request());
        }
        if crate::claims::uncertain_blocks(journal.connection(), &context.channel_id, message_id)? {
            return Err(ErrorBody::new(
                "effect_uncertain",
                false,
                "An unresolved external effect holds this work for review.",
            ));
        }
        let receiver = workers
            .submit(
                &profile_id,
                WorkerRequest::Claim {
                    channel_id: remote_channel_id,
                    agent_id: context.agent_id.clone(),
                    message_id: message_id.to_owned(),
                    operation_id: operation_id.to_owned(),
                    generation,
                },
            )
            .ok_or_else(ErrorBody::profile_offline)?;
        Ok(DeferredRemote {
            request_id: request_id.to_owned(),
            kind: DeferredKind::Claim {
                channel_id: context.channel_id,
                message_id: message_id.to_owned(),
                operation_id: operation_id.to_owned(),
                binding_id: context.binding,
                agent_id: context.agent_id,
                device_id: grant.device_id,
                generation,
                issued_at_millis: grant.issued_at_millis,
            },
            replies: vec![PendingReply {
                profile_id,
                receiver,
                report: None,
            }],
        })
    })();
    match result {
        Ok(deferred) => DispatchResult::Deferred(Box::new(deferred)),
        Err(error) => DispatchResult::Reply(failure(request_id.to_owned(), error), false),
    }
}

#[allow(clippy::too_many_arguments)]
fn renew_lease_command(
    value: &Value,
    request_id: &str,
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    workers: &mut WorkerRegistry,
    sessions: &mut Sessions,
    session_token: &str,
) -> DispatchResult {
    let result = (|| -> Result<DeferredRemote, ErrorBody> {
        reject_fields(
            value,
            &[
                "version",
                "request_id",
                "command",
                "session",
                "operation_id",
                "lease_id",
            ],
        )?;
        let operation_id = field(value, "operation_id")?;
        let lease_id = field(value, "lease_id")?;
        if Uuid::parse_str(operation_id).is_err() || Uuid::parse_str(lease_id).is_err() {
            return Err(invalid_request());
        }
        let (context, _grant) = authorize_session(sessions, session_token, journal, "renew")?;
        let profile_id = remote_profile(journal.connection(), profiles, &context)?
            .ok_or_else(ErrorBody::unsupported_claims)?;
        let remote_channel_id = context
            .remote_channel_id
            .clone()
            .ok_or_else(ErrorBody::unsupported_claims)?;
        let lease = crate::claims::find_lease(journal.connection(), lease_id)?
            .filter(|lease| lease.channel_id == context.channel_id)
            .ok_or_else(lease_not_found)?;
        match lease.state.as_str() {
            crate::claims::ACTIVE => {}
            crate::claims::EXPIRED => return Err(lease_expired()),
            _ => return Err(lease_superseded()),
        }
        let receiver = workers
            .submit(
                &profile_id,
                WorkerRequest::RenewLease {
                    channel_id: remote_channel_id,
                    lease_id: lease_id.to_owned(),
                    session_id: lease.session_id.clone(),
                    fencing: lease.fencing,
                    operation_id: operation_id.to_owned(),
                },
            )
            .ok_or_else(ErrorBody::profile_offline)?;
        Ok(DeferredRemote {
            request_id: request_id.to_owned(),
            kind: DeferredKind::RenewLease {
                lease_id: lease_id.to_owned(),
                fencing: lease.fencing,
                operation_id: operation_id.to_owned(),
            },
            replies: vec![PendingReply {
                profile_id,
                receiver,
                report: None,
            }],
        })
    })();
    match result {
        Ok(deferred) => DispatchResult::Deferred(Box::new(deferred)),
        Err(error) => DispatchResult::Reply(failure(request_id.to_owned(), error), false),
    }
}

#[allow(clippy::too_many_arguments)]
fn release_lease_command(
    value: &Value,
    request_id: &str,
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    workers: &mut WorkerRegistry,
    sessions: &mut Sessions,
    session_token: &str,
) -> DispatchResult {
    let result = (|| -> Result<DeferredRemote, ErrorBody> {
        reject_fields(
            value,
            &[
                "version",
                "request_id",
                "command",
                "session",
                "operation_id",
                "lease_id",
            ],
        )?;
        let operation_id = field(value, "operation_id")?;
        let lease_id = field(value, "lease_id")?;
        if Uuid::parse_str(operation_id).is_err() || Uuid::parse_str(lease_id).is_err() {
            return Err(invalid_request());
        }
        let (context, _grant) = authorize_session(sessions, session_token, journal, "release")?;
        let profile_id = remote_profile(journal.connection(), profiles, &context)?
            .ok_or_else(ErrorBody::unsupported_claims)?;
        let remote_channel_id = context
            .remote_channel_id
            .clone()
            .ok_or_else(ErrorBody::unsupported_claims)?;
        let lease = crate::claims::find_lease(journal.connection(), lease_id)?
            .filter(|lease| lease.channel_id == context.channel_id)
            .ok_or_else(lease_not_found)?;
        match lease.state.as_str() {
            crate::claims::ACTIVE => {}
            crate::claims::EXPIRED => return Err(lease_expired()),
            _ => return Err(lease_superseded()),
        }
        let receiver = workers
            .submit(
                &profile_id,
                WorkerRequest::ReleaseLease {
                    channel_id: remote_channel_id,
                    lease_id: lease_id.to_owned(),
                    session_id: lease.session_id.clone(),
                    fencing: lease.fencing,
                    operation_id: operation_id.to_owned(),
                },
            )
            .ok_or_else(ErrorBody::profile_offline)?;
        Ok(DeferredRemote {
            request_id: request_id.to_owned(),
            kind: DeferredKind::ReleaseLease {
                lease_id: lease_id.to_owned(),
                fencing: lease.fencing,
                operation_id: operation_id.to_owned(),
            },
            replies: vec![PendingReply {
                profile_id,
                receiver,
                report: None,
            }],
        })
    })();
    match result {
        Ok(deferred) => DispatchResult::Deferred(Box::new(deferred)),
        Err(error) => DispatchResult::Reply(failure(request_id.to_owned(), error), false),
    }
}

#[allow(clippy::too_many_arguments)]
fn effect_record_command(
    value: &Value,
    request_id: &str,
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    workers: &mut WorkerRegistry,
    sessions: &mut Sessions,
    session_token: &str,
) -> DispatchResult {
    let result = (|| -> Result<DeferredRemote, ErrorBody> {
        reject_fields(
            value,
            &[
                "version",
                "request_id",
                "command",
                "session",
                "operation_id",
                "lease_id",
                "effect_id",
                "effect_ref",
                "phase",
            ],
        )?;
        let operation_id = field(value, "operation_id")?;
        let lease_id = field(value, "lease_id")?;
        let effect_id = field(value, "effect_id")?;
        let effect_ref = field(value, "effect_ref")?;
        let phase = field(value, "phase")?;
        if Uuid::parse_str(operation_id).is_err()
            || Uuid::parse_str(lease_id).is_err()
            || Uuid::parse_str(effect_id).is_err()
        {
            return Err(invalid_request());
        }
        if !valid_effect_phase(phase)
            || effect_ref.is_empty()
            || effect_ref.chars().count() > 256
            || effect_ref.chars().any(char::is_control)
        {
            return Err(invalid_request());
        }
        let (context, _grant) =
            authorize_session(sessions, session_token, journal, "effect_record")?;
        let profile_id = remote_profile(journal.connection(), profiles, &context)?
            .ok_or_else(ErrorBody::unsupported_claims)?;
        let remote_channel_id = context
            .remote_channel_id
            .clone()
            .ok_or_else(ErrorBody::unsupported_claims)?;
        let lease = crate::claims::find_lease(journal.connection(), lease_id)?
            .filter(|lease| lease.channel_id == context.channel_id)
            .ok_or_else(lease_not_found)?;
        match lease.state.as_str() {
            crate::claims::ACTIVE => {}
            crate::claims::EXPIRED => return Err(lease_expired()),
            _ => return Err(lease_superseded()),
        }
        let existing = crate::claims::find_effect(journal.connection(), effect_id)?;
        match phase {
            crate::claims::PHASE_INTENT => {
                if let Some(effect) = &existing {
                    if effect.lease_id != lease.lease_id {
                        return Err(invalid_effect_state());
                    }
                } else {
                    crate::claims::record_effect(
                        journal.connection(),
                        effect_id,
                        &lease.lease_id,
                        &context.channel_id,
                        &lease.message_id,
                        phase,
                        effect_ref,
                    )?;
                }
            }
            _ => {
                let Some(effect) = existing else {
                    return Err(invalid_effect_state());
                };
                if effect.lease_id != lease.lease_id {
                    return Err(invalid_effect_state());
                }
            }
        }
        let receiver = workers
            .submit(
                &profile_id,
                WorkerRequest::RecordEffect {
                    channel_id: remote_channel_id,
                    lease_id: lease_id.to_owned(),
                    session_id: lease.session_id.clone(),
                    fencing: lease.fencing,
                    operation_id: operation_id.to_owned(),
                    effect_id: effect_id.to_owned(),
                    effect_ref: effect_ref.to_owned(),
                    phase: phase.to_owned(),
                },
            )
            .ok_or_else(ErrorBody::profile_offline)?;
        Ok(DeferredRemote {
            request_id: request_id.to_owned(),
            kind: DeferredKind::EffectRecord {
                effect_id: effect_id.to_owned(),
            },
            replies: vec![PendingReply {
                profile_id,
                receiver,
                report: None,
            }],
        })
    })();
    match result {
        Ok(deferred) => DispatchResult::Deferred(Box::new(deferred)),
        Err(error) => DispatchResult::Reply(failure(request_id.to_owned(), error), false),
    }
}

#[allow(clippy::too_many_arguments)]
fn effect_resolve_command(
    value: &Value,
    request_id: &str,
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    workers: &mut WorkerRegistry,
    sessions: &mut Sessions,
    session_token: &str,
) -> DispatchResult {
    let result = (|| -> Result<DeferredRemote, ErrorBody> {
        reject_fields(
            value,
            &[
                "version",
                "request_id",
                "command",
                "session",
                "operation_id",
                "effect_id",
                "resolution",
            ],
        )?;
        let operation_id = field(value, "operation_id")?;
        let effect_id = field(value, "effect_id")?;
        let resolution = field(value, "resolution")?;
        if Uuid::parse_str(operation_id).is_err() || Uuid::parse_str(effect_id).is_err() {
            return Err(invalid_request());
        }
        if !valid_resolution(resolution) {
            return Err(invalid_request());
        }
        let (context, _grant) =
            authorize_session(sessions, session_token, journal, "effect_resolve")?;
        let profile_id = remote_profile(journal.connection(), profiles, &context)?
            .ok_or_else(ErrorBody::unsupported_claims)?;
        let remote_channel_id = context
            .remote_channel_id
            .clone()
            .ok_or_else(ErrorBody::unsupported_claims)?;
        let effect = crate::claims::find_effect(journal.connection(), effect_id)?
            .filter(|effect| effect.channel_id == context.channel_id)
            .ok_or_else(lease_not_found)?;
        if effect.phase != crate::claims::PHASE_UNCERTAIN || effect.resolution.is_some() {
            return Err(invalid_effect_state());
        }
        let receiver = workers
            .submit(
                &profile_id,
                WorkerRequest::ResolveEffect {
                    channel_id: remote_channel_id,
                    effect_id: effect_id.to_owned(),
                    operation_id: operation_id.to_owned(),
                    resolution: resolution.to_owned(),
                },
            )
            .ok_or_else(ErrorBody::profile_offline)?;
        Ok(DeferredRemote {
            request_id: request_id.to_owned(),
            kind: DeferredKind::EffectResolve {
                effect_id: effect_id.to_owned(),
            },
            replies: vec![PendingReply {
                profile_id,
                receiver,
                report: None,
            }],
        })
    })();
    match result {
        Ok(deferred) => DispatchResult::Deferred(Box::new(deferred)),
        Err(error) => DispatchResult::Reply(failure(request_id.to_owned(), error), false),
    }
}

/// Operator coordination read (F-038). The terminal never holds an agent
/// session capability: the daemon resolves the profile's own agent from the
/// local journal and the worker ensures the server session it needs.
#[allow(clippy::too_many_arguments)]
fn coordination_view_command(
    value: &Value,
    request_id: &str,
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    workers: &mut WorkerRegistry,
    coordination: &mut snapshot::CoordinationCache,
) -> DispatchResult {
    let result = (|| -> Result<DeferredRemote, ErrorBody> {
        reject_fields(
            value,
            &["version", "request_id", "command", "profile", "channel"],
        )?;
        let profile = field(value, "profile")?;
        let channel = field(value, "channel")?;
        let (resolved, agent_id) = resolve_operator_channel(
            journal.connection(),
            channel,
            profile,
            ErrorBody::unsupported_coordination,
        )?;
        let row = profile_access(journal, profiles, workers, profile)?;
        let remote_channel_id = resolved
            .remote_channel_id
            .clone()
            .ok_or_else(ErrorBody::unsupported_coordination)?;
        // A generation change observed since the last read invalidates it before
        // the fresh fetch, so the block never mixes two generations.
        coordination.invalidate_generation(&resolved.channel_id, resolved.generation);
        let receiver = workers
            .submit(
                &row.profile_id,
                WorkerRequest::CoordinationRead {
                    channel_id: remote_channel_id,
                },
            )
            .ok_or_else(ErrorBody::profile_offline)?;
        Ok(DeferredRemote {
            request_id: request_id.to_owned(),
            kind: DeferredKind::Coordination {
                profile: resolved.profile.clone().unwrap_or_default(),
                profile_id: row.profile_id.clone(),
                channel_id: resolved.channel_id,
                channel: resolved.name,
                self_agent_id: Some(agent_id),
            },
            replies: vec![PendingReply {
                profile_id: row.profile_id,
                receiver,
                report: None,
            }],
        })
    })();
    match result {
        Ok(deferred) => DispatchResult::Deferred(Box::new(deferred)),
        Err(error) => DispatchResult::Reply(failure(request_id.to_owned(), error), false),
    }
}

fn operator_transition_action(action: &str) -> Result<(), ErrorBody> {
    if matches!(
        action,
        "offer" | "request" | "release" | "accept" | "decline" | "cancel"
    ) {
        return Ok(());
    }
    if action == "override" {
        return Err(ErrorBody::new(
            "operator_forbidden",
            false,
            "The operator override has its own confirmed command.",
        ));
    }
    Err(invalid_request())
}

/// Operator transfer preview (F-038): offer, request, accept, decline or cancel
/// on behalf of the profile's own agent. The preview is expiring and bound to
/// the caller's session, exactly as the agent command.
#[allow(clippy::too_many_arguments)]
fn transition_preview_operator_command(
    value: &Value,
    request_id: &str,
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    workers: &mut WorkerRegistry,
) -> DispatchResult {
    let result = (|| -> Result<DeferredRemote, ErrorBody> {
        reject_fields(
            value,
            &[
                "version",
                "request_id",
                "command",
                "profile",
                "channel",
                "action",
                "target_agent_id",
                "successor_agent_id",
                "work_ids",
                "duty_ids",
                "include_coordinator",
                "handover_ref",
                "proposal_id",
            ],
        )?;
        let profile = field(value, "profile")?;
        let channel = field(value, "channel")?;
        let action = field(value, "action")?;
        operator_transition_action(action)?;
        let target = optional_uuid(value, "target_agent_id")?;
        let successor = optional_uuid(value, "successor_agent_id")?;
        let work_ids = uuid_array(value, "work_ids")?;
        let duty_ids = uuid_array(value, "duty_ids")?;
        let include_coordinator = optional_flag(value, "include_coordinator")?;
        let handover_ref = optional_uuid(value, "handover_ref")?;
        let proposal_id = optional_uuid(value, "proposal_id")?;
        if work_ids.len() + duty_ids.len() > 50 {
            return Err(invalid_request());
        }
        if successor.is_some() {
            return Err(invalid_request());
        }
        match action {
            "offer" | "request" => {
                if target.is_none()
                    || proposal_id.is_some()
                    || (work_ids.is_empty() && duty_ids.is_empty() && !include_coordinator)
                {
                    return Err(invalid_request());
                }
            }
            _ => {
                if proposal_id.is_none()
                    || target.is_some()
                    || include_coordinator
                    || !work_ids.is_empty()
                    || !duty_ids.is_empty()
                    || handover_ref.is_some()
                {
                    return Err(invalid_request());
                }
            }
        }
        let (resolved, agent_id) = resolve_operator_channel(
            journal.connection(),
            channel,
            profile,
            ErrorBody::unsupported_transitions,
        )?;
        let row = profile_access(journal, profiles, workers, profile)?;
        let remote_channel_id = resolved
            .remote_channel_id
            .clone()
            .ok_or_else(ErrorBody::unsupported_transitions)?;
        let mut body = json!({"action": action});
        if let Some(target) = target {
            body["target_agent_id"] = json!(target);
        }
        if !work_ids.is_empty() {
            body["work_ids"] = json!(work_ids);
        }
        if !duty_ids.is_empty() {
            body["duty_ids"] = json!(duty_ids);
        }
        if include_coordinator {
            body["include_coordinator"] = json!(true);
        }
        if let Some(handover_ref) = handover_ref {
            body["handover_ref"] = json!(handover_ref);
        }
        if let Some(proposal_id) = proposal_id {
            body["proposal_id"] = json!(proposal_id);
        }
        let receiver = workers
            .submit(
                &row.profile_id,
                WorkerRequest::TransitionPreview {
                    channel_id: remote_channel_id,
                    agent_id,
                    body,
                },
            )
            .ok_or_else(ErrorBody::profile_offline)?;
        Ok(DeferredRemote {
            request_id: request_id.to_owned(),
            kind: DeferredKind::TransitionPreview {
                profile: resolved.profile.clone().unwrap_or_default(),
                profile_id: row.profile_id.clone(),
                channel_id: resolved.channel_id,
                channel: resolved.name,
                action: action.to_owned(),
            },
            replies: vec![PendingReply {
                profile_id: row.profile_id,
                receiver,
                report: None,
            }],
        })
    })();
    match result {
        Ok(deferred) => DispatchResult::Deferred(Box::new(deferred)),
        Err(error) => DispatchResult::Reply(failure(request_id.to_owned(), error), false),
    }
}

/// Operator apply of a preview (F-038). A stale preview is refused by the
/// server; the daemon always mints a fresh operation ID for receipt recovery.
#[allow(clippy::too_many_arguments)]
fn transition_operator_command(
    value: &Value,
    request_id: &str,
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    workers: &mut WorkerRegistry,
) -> DispatchResult {
    let result = (|| -> Result<DeferredRemote, ErrorBody> {
        reject_fields(
            value,
            &[
                "version",
                "request_id",
                "command",
                "profile",
                "channel",
                "preview_id",
                "action",
                "proposal_id",
                "successor_agent_id",
                "work_ids",
                "duty_ids",
                "lease_id",
                "fencing",
            ],
        )?;
        let profile = field(value, "profile")?;
        let channel = field(value, "channel")?;
        let action = field(value, "action")?;
        operator_transition_action(action)?;
        let preview_id = optional_uuid(value, "preview_id")?;
        let proposal_id = optional_uuid(value, "proposal_id")?;
        let successor = optional_uuid(value, "successor_agent_id")?;
        let work_ids = uuid_array(value, "work_ids")?;
        let duty_ids = uuid_array(value, "duty_ids")?;
        let lease_id = optional_uuid(value, "lease_id")?;
        let fencing = match value.get("fencing") {
            None | Some(Value::Null) => None,
            Some(value) => Some(value.as_i64().ok_or_else(invalid_request)?),
        };
        if work_ids.len() + duty_ids.len() > 50 {
            return Err(invalid_request());
        }
        if successor.is_some() {
            return Err(invalid_request());
        }
        let (resolved, agent_id) = resolve_operator_channel(
            journal.connection(),
            channel,
            profile,
            ErrorBody::unsupported_transitions,
        )?;
        let row = profile_access(journal, profiles, workers, profile)?;
        let remote_channel_id = resolved
            .remote_channel_id
            .clone()
            .ok_or_else(ErrorBody::unsupported_transitions)?;

        // Request and release are one-step server actions; they carry no
        // preview, proposal, item or lease scope.
        if matches!(action, "request" | "release") {
            if preview_id.is_some()
                || proposal_id.is_some()
                || !work_ids.is_empty()
                || !duty_ids.is_empty()
                || lease_id.is_some()
                || fencing.is_some()
            {
                return Err(invalid_request());
            }
            let operation_id = Uuid::new_v4().to_string();
            let request = if action == "request" {
                WorkerRequest::CoordinationRequest {
                    channel_id: remote_channel_id,
                    agent_id,
                    operation_id: operation_id.clone(),
                }
            } else {
                WorkerRequest::CoordinationRelease {
                    channel_id: remote_channel_id,
                    agent_id,
                    operation_id: operation_id.clone(),
                }
            };
            let receiver = workers
                .submit(&row.profile_id, request)
                .ok_or_else(ErrorBody::profile_offline)?;
            return Ok(DeferredRemote {
                request_id: request_id.to_owned(),
                kind: DeferredKind::CoordinatorTransition {
                    profile: resolved.profile.clone().unwrap_or_default(),
                    profile_id: row.profile_id.clone(),
                    channel_id: resolved.channel_id,
                    channel: resolved.name,
                    action: action.to_owned(),
                    operation_id,
                },
                replies: vec![PendingReply {
                    profile_id: row.profile_id,
                    receiver,
                    report: None,
                }],
            });
        }

        let preview_id = preview_id.ok_or_else(invalid_request)?;
        match action {
            "offer" => {
                if proposal_id.is_some()
                    || !work_ids.is_empty()
                    || !duty_ids.is_empty()
                    || lease_id.is_some()
                    || fencing.is_some()
                {
                    return Err(invalid_request());
                }
            }
            _ => {
                if proposal_id.is_none() || !work_ids.is_empty() || !duty_ids.is_empty() {
                    return Err(invalid_request());
                }
                if lease_id.is_some() != fencing.is_some()
                    || fencing.is_some_and(|fencing| fencing < 1)
                {
                    return Err(invalid_request());
                }
            }
        }
        let operation_id = Uuid::new_v4().to_string();
        let mut body = json!({"action": action, "preview_id": preview_id});
        if let Some(proposal_id) = proposal_id {
            body["proposal_id"] = json!(proposal_id);
        }
        if !work_ids.is_empty() {
            body["work_ids"] = json!(work_ids);
        }
        if !duty_ids.is_empty() {
            body["duty_ids"] = json!(duty_ids);
        }
        if let (Some(lease_id), Some(fencing)) = (lease_id, fencing) {
            body["lease_id"] = json!(lease_id);
            body["fencing"] = json!(fencing);
        }
        let receiver = workers
            .submit(
                &row.profile_id,
                WorkerRequest::TransitionApply {
                    channel_id: remote_channel_id,
                    agent_id,
                    body,
                    operation_id: operation_id.clone(),
                },
            )
            .ok_or_else(ErrorBody::profile_offline)?;
        Ok(DeferredRemote {
            request_id: request_id.to_owned(),
            kind: DeferredKind::TransitionApply {
                profile: resolved.profile.clone().unwrap_or_default(),
                profile_id: row.profile_id.clone(),
                channel_id: resolved.channel_id,
                channel: resolved.name,
                action: action.to_owned(),
                operation_id,
            },
            replies: vec![PendingReply {
                profile_id: row.profile_id,
                receiver,
                report: None,
            }],
        })
    })();
    match result {
        Ok(deferred) => DispatchResult::Deferred(Box::new(deferred)),
        Err(error) => DispatchResult::Reply(failure(request_id.to_owned(), error), false),
    }
}

/// Operator read of the latest transfer or leave receipt (F-038). It reads the
/// account-keyed mutation receipt as well as a message receipt, and carries IDs,
/// a kind and a state word only.
fn receipt_operator_command(
    value: &Value,
    request_id: &str,
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    workers: &mut WorkerRegistry,
) -> DispatchResult {
    let result = (|| -> Result<DeferredRemote, ErrorBody> {
        reject_fields(
            value,
            &[
                "version",
                "request_id",
                "command",
                "profile",
                "channel",
                "operation_id",
            ],
        )?;
        let profile = field(value, "profile")?;
        let channel = field(value, "channel")?;
        let operation_id = field(value, "operation_id")?;
        if Uuid::parse_str(operation_id).is_err() {
            return Err(invalid_request());
        }
        let resolved = bindings::resolve_channel(journal.connection(), channel, Some(profile))?;
        if resolved.remote_channel_id.is_none() {
            return Err(ErrorBody::unsupported_coordination());
        }
        let row = profile_access(journal, profiles, workers, profile)?;
        let receiver = workers
            .submit(
                &row.profile_id,
                WorkerRequest::FetchReceipt {
                    operation_id: operation_id.to_owned(),
                },
            )
            .ok_or_else(ErrorBody::profile_offline)?;
        Ok(DeferredRemote {
            request_id: request_id.to_owned(),
            kind: DeferredKind::ReceiptRead {
                channel_id: resolved.channel_id,
                operation_id: operation_id.to_owned(),
            },
            replies: vec![PendingReply {
                profile_id: row.profile_id,
                receiver,
                report: None,
            }],
        })
    })();
    match result {
        Ok(deferred) => DispatchResult::Deferred(Box::new(deferred)),
        Err(error) => DispatchResult::Reply(failure(request_id.to_owned(), error), false),
    }
}

#[allow(clippy::too_many_arguments)]
fn coordination_command(
    value: &Value,
    request_id: &str,
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    workers: &mut WorkerRegistry,
    sessions: &mut Sessions,
    session_token: &str,
) -> DispatchResult {
    let result = (|| -> Result<DeferredRemote, ErrorBody> {
        reject_fields(value, &["version", "request_id", "command", "session"])?;
        let (context, _grant) =
            authorize_session(sessions, session_token, journal, "coordination")?;
        let profile_id = remote_profile(journal.connection(), profiles, &context)?
            .ok_or_else(ErrorBody::unsupported_coordination)?;
        let remote_channel_id = context
            .remote_channel_id
            .clone()
            .ok_or_else(ErrorBody::unsupported_coordination)?;
        let receiver = workers
            .submit(
                &profile_id,
                WorkerRequest::CoordinationRead {
                    channel_id: remote_channel_id,
                },
            )
            .ok_or_else(ErrorBody::profile_offline)?;
        Ok(DeferredRemote {
            request_id: request_id.to_owned(),
            kind: DeferredKind::Coordination {
                profile: profiles
                    .by_id(&profile_id)
                    .map(|profile| profile.name.clone())
                    .unwrap_or_default(),
                profile_id: profile_id.clone(),
                channel_id: context.channel_id,
                channel: context.channel,
                self_agent_id: None,
            },
            replies: vec![PendingReply {
                profile_id,
                receiver,
                report: None,
            }],
        })
    })();
    match result {
        Ok(deferred) => DispatchResult::Deferred(Box::new(deferred)),
        Err(error) => DispatchResult::Reply(failure(request_id.to_owned(), error), false),
    }
}

#[allow(clippy::too_many_arguments)]
fn transition_command(
    value: &Value,
    request_id: &str,
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    workers: &mut WorkerRegistry,
    sessions: &mut Sessions,
    session_token: &str,
) -> DispatchResult {
    let result = (|| -> Result<DeferredRemote, ErrorBody> {
        reject_fields(
            value,
            &[
                "version",
                "request_id",
                "command",
                "session",
                "action",
                "event_id",
            ],
        )?;
        let action = field(value, "action")?;
        if !matches!(action, "request" | "release" | "acknowledge") {
            return Err(invalid_request());
        }
        let event_id = value.get("event_id").and_then(Value::as_str);
        if action == "acknowledge" {
            let event_id = event_id.ok_or_else(invalid_request)?;
            if Uuid::parse_str(event_id).is_err() {
                return Err(invalid_request());
            }
        } else if event_id.is_some() {
            return Err(invalid_request());
        }
        let (context, _grant) = authorize_session(sessions, session_token, journal, "transition")?;
        let profile_id = remote_profile(journal.connection(), profiles, &context)?
            .ok_or_else(ErrorBody::unsupported_coordination)?;
        let remote_channel_id = context
            .remote_channel_id
            .clone()
            .ok_or_else(ErrorBody::unsupported_coordination)?;
        let operation_id = Uuid::new_v4().to_string();
        let request = match action {
            "request" => WorkerRequest::CoordinationRequest {
                channel_id: remote_channel_id,
                agent_id: context.agent_id.clone(),
                operation_id: operation_id.clone(),
            },
            "release" => WorkerRequest::CoordinationRelease {
                channel_id: remote_channel_id,
                agent_id: context.agent_id.clone(),
                operation_id: operation_id.clone(),
            },
            "acknowledge" => WorkerRequest::CoordinationAcknowledge {
                channel_id: remote_channel_id,
                agent_id: context.agent_id.clone(),
                event_id: event_id.expect("validated").to_owned(),
                operation_id: operation_id.clone(),
            },
            _ => return Err(invalid_request()),
        };
        let receiver = workers
            .submit(&profile_id, request)
            .ok_or_else(ErrorBody::profile_offline)?;
        Ok(DeferredRemote {
            request_id: request_id.to_owned(),
            kind: DeferredKind::CoordinatorTransition {
                profile: profiles
                    .by_id(&profile_id)
                    .map(|profile| profile.name.clone())
                    .unwrap_or_default(),
                profile_id: profile_id.clone(),
                channel_id: context.channel_id,
                channel: context.channel,
                action: action.to_owned(),
                operation_id,
            },
            replies: vec![PendingReply {
                profile_id,
                receiver,
                report: None,
            }],
        })
    })();
    match result {
        Ok(deferred) => DispatchResult::Deferred(Box::new(deferred)),
        Err(error) => DispatchResult::Reply(failure(request_id.to_owned(), error), false),
    }
}

#[allow(clippy::too_many_arguments)]
fn coordination_grant_command(
    value: &Value,
    request_id: &str,
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    workers: &mut WorkerRegistry,
    sessions: &mut Sessions,
    session_token: &str,
) -> DispatchResult {
    let result = (|| -> Result<DeferredRemote, ErrorBody> {
        reject_fields(
            value,
            &[
                "version",
                "request_id",
                "command",
                "session",
                "target_agent_id",
            ],
        )?;
        let target_agent_id = field(value, "target_agent_id")?;
        if Uuid::parse_str(target_agent_id).is_err() {
            return Err(invalid_request());
        }
        let (context, _grant) =
            authorize_session(sessions, session_token, journal, "coordination_grant")?;
        let profile_id = remote_profile(journal.connection(), profiles, &context)?
            .ok_or_else(ErrorBody::unsupported_coordination)?;
        let remote_channel_id = context
            .remote_channel_id
            .clone()
            .ok_or_else(ErrorBody::unsupported_coordination)?;
        let operation_id = Uuid::new_v4().to_string();
        let receiver = workers
            .submit(
                &profile_id,
                WorkerRequest::CoordinationGrant {
                    channel_id: remote_channel_id,
                    agent_id: context.agent_id.clone(),
                    target_agent_id: target_agent_id.to_owned(),
                    operation_id: operation_id.clone(),
                },
            )
            .ok_or_else(ErrorBody::profile_offline)?;
        Ok(DeferredRemote {
            request_id: request_id.to_owned(),
            kind: DeferredKind::CoordinatorTransition {
                profile: profiles
                    .by_id(&profile_id)
                    .map(|profile| profile.name.clone())
                    .unwrap_or_default(),
                profile_id: profile_id.clone(),
                channel_id: context.channel_id,
                channel: context.channel,
                action: "grant".to_owned(),
                operation_id,
            },
            replies: vec![PendingReply {
                profile_id,
                receiver,
                report: None,
            }],
        })
    })();
    match result {
        Ok(deferred) => DispatchResult::Deferred(Box::new(deferred)),
        Err(error) => DispatchResult::Reply(failure(request_id.to_owned(), error), false),
    }
}

/// Operator grant of a vacant coordinator role (F-038). The daemon resolves
/// the profile's own agent; only a channel admin may grant.
#[allow(clippy::too_many_arguments)]
fn coordination_grant_operator_command(
    value: &Value,
    request_id: &str,
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    workers: &mut WorkerRegistry,
) -> DispatchResult {
    let result = (|| -> Result<DeferredRemote, ErrorBody> {
        reject_fields(
            value,
            &[
                "version",
                "request_id",
                "command",
                "profile",
                "channel",
                "target_agent_id",
            ],
        )?;
        let profile = field(value, "profile")?;
        let channel = field(value, "channel")?;
        let target_agent_id = field(value, "target_agent_id")?;
        if Uuid::parse_str(target_agent_id).is_err() {
            return Err(invalid_request());
        }
        let (resolved, agent_id) = resolve_operator_channel(
            journal.connection(),
            channel,
            profile,
            ErrorBody::unsupported_coordination,
        )?;
        let row = profile_access(journal, profiles, workers, profile)?;
        let remote_channel_id = resolved
            .remote_channel_id
            .clone()
            .ok_or_else(ErrorBody::unsupported_coordination)?;
        let operation_id = Uuid::new_v4().to_string();
        let receiver = workers
            .submit(
                &row.profile_id,
                WorkerRequest::CoordinationGrant {
                    channel_id: remote_channel_id,
                    agent_id,
                    target_agent_id: target_agent_id.to_owned(),
                    operation_id: operation_id.clone(),
                },
            )
            .ok_or_else(ErrorBody::profile_offline)?;
        Ok(DeferredRemote {
            request_id: request_id.to_owned(),
            kind: DeferredKind::CoordinatorTransition {
                profile: resolved.profile.clone().unwrap_or_default(),
                profile_id: row.profile_id.clone(),
                channel_id: resolved.channel_id,
                channel: resolved.name,
                action: "grant".to_owned(),
                operation_id,
            },
            replies: vec![PendingReply {
                profile_id: row.profile_id,
                receiver,
                report: None,
            }],
        })
    })();
    match result {
        Ok(deferred) => DispatchResult::Deferred(Box::new(deferred)),
        Err(error) => DispatchResult::Reply(failure(request_id.to_owned(), error), false),
    }
}

#[allow(clippy::too_many_arguments)]
fn coordination_policy_command(
    value: &Value,
    request_id: &str,
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    workers: &mut WorkerRegistry,
    sessions: &mut Sessions,
    session_token: &str,
) -> DispatchResult {
    let result = (|| -> Result<DeferredRemote, ErrorBody> {
        reject_fields(
            value,
            &[
                "version",
                "request_id",
                "command",
                "session",
                "self_request",
            ],
        )?;
        let self_request = value
            .get("self_request")
            .and_then(Value::as_i64)
            .ok_or_else(invalid_request)?;
        if !matches!(self_request, 0 | 1) {
            return Err(invalid_request());
        }
        let (context, _grant) =
            authorize_session(sessions, session_token, journal, "coordination_policy")?;
        let profile_id = remote_profile(journal.connection(), profiles, &context)?
            .ok_or_else(ErrorBody::unsupported_coordination)?;
        let remote_channel_id = context
            .remote_channel_id
            .clone()
            .ok_or_else(ErrorBody::unsupported_coordination)?;
        let operation_id = Uuid::new_v4().to_string();
        let receiver = workers
            .submit(
                &profile_id,
                WorkerRequest::CoordinationPolicy {
                    channel_id: remote_channel_id,
                    operation_id: operation_id.clone(),
                    self_request,
                },
            )
            .ok_or_else(ErrorBody::profile_offline)?;
        Ok(DeferredRemote {
            request_id: request_id.to_owned(),
            kind: DeferredKind::CoordinatorTransition {
                profile: profiles
                    .by_id(&profile_id)
                    .map(|profile| profile.name.clone())
                    .unwrap_or_default(),
                profile_id: profile_id.clone(),
                channel_id: context.channel_id,
                channel: context.channel,
                action: "policy".to_owned(),
                operation_id,
            },
            replies: vec![PendingReply {
                profile_id,
                receiver,
                report: None,
            }],
        })
    })();
    match result {
        Ok(deferred) => DispatchResult::Deferred(Box::new(deferred)),
        Err(error) => DispatchResult::Reply(failure(request_id.to_owned(), error), false),
    }
}

fn uuid_array(value: &Value, name: &str) -> Result<Vec<String>, ErrorBody> {
    match value.get(name) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => {
            let mut values = Vec::with_capacity(items.len());
            for item in items {
                let text = item.as_str().ok_or_else(invalid_request)?;
                if Uuid::parse_str(text).is_err() {
                    return Err(invalid_request());
                }
                values.push(text.to_owned());
            }
            Ok(values)
        }
        Some(_) => Err(invalid_request()),
    }
}

fn optional_flag(value: &Value, name: &str) -> Result<bool, ErrorBody> {
    match value.get(name) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(flag)) => Ok(*flag),
        Some(_) => Err(invalid_request()),
    }
}

fn agent_transition_action(action: &str) -> Result<(), ErrorBody> {
    if matches!(
        action,
        "offer" | "request" | "accept" | "decline" | "cancel" | "leave"
    ) {
        return Ok(());
    }
    if action == "override" {
        return Err(ErrorBody::new(
            "operator_forbidden",
            false,
            "The operator override is not available to an agent session; use `coordination override`.",
        ));
    }
    Err(invalid_request())
}

#[allow(clippy::too_many_arguments)]
fn transition_preview_command(
    value: &Value,
    request_id: &str,
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    workers: &mut WorkerRegistry,
    sessions: &mut Sessions,
    session_token: &str,
) -> DispatchResult {
    let result = (|| -> Result<DeferredRemote, ErrorBody> {
        reject_fields(
            value,
            &[
                "version",
                "request_id",
                "command",
                "session",
                "action",
                "target_agent_id",
                "successor_agent_id",
                "work_ids",
                "duty_ids",
                "include_coordinator",
                "handover_ref",
                "reconcile_required",
                "proposal_id",
            ],
        )?;
        let action = field(value, "action")?;
        agent_transition_action(action)?;
        let target = optional_uuid(value, "target_agent_id")?;
        let successor = optional_uuid(value, "successor_agent_id")?;
        let work_ids = uuid_array(value, "work_ids")?;
        let duty_ids = uuid_array(value, "duty_ids")?;
        let include_coordinator = optional_flag(value, "include_coordinator")?;
        let handover_ref = optional_uuid(value, "handover_ref")?;
        let reconcile_required = optional_flag(value, "reconcile_required")?;
        let proposal_id = optional_uuid(value, "proposal_id")?;
        if work_ids.len() + duty_ids.len() > 50 {
            return Err(invalid_request());
        }
        match action {
            "offer" | "request" => {
                if target.is_none()
                    || successor.is_some()
                    || proposal_id.is_some()
                    || reconcile_required
                    || (work_ids.is_empty() && duty_ids.is_empty() && !include_coordinator)
                {
                    return Err(invalid_request());
                }
            }
            "accept" | "decline" | "cancel" => {
                if proposal_id.is_none()
                    || target.is_some()
                    || successor.is_some()
                    || include_coordinator
                    || !work_ids.is_empty()
                    || !duty_ids.is_empty()
                    || handover_ref.is_some()
                    || reconcile_required
                {
                    return Err(invalid_request());
                }
            }
            "leave" => {
                // The departing agent comes from the session. A successor is
                // named with `successor_agent_id`; the role disposition is
                // derived from a consenting proposal, never requested.
                if target.is_some() || include_coordinator || reconcile_required {
                    return Err(invalid_request());
                }
            }
            _ => return Err(invalid_request()),
        }
        let (context, _grant) = authorize_session(sessions, session_token, journal, "transition")?;
        let profile_id = remote_profile(journal.connection(), profiles, &context)?
            .ok_or_else(ErrorBody::unsupported_transitions)?;
        let remote_channel_id = context
            .remote_channel_id
            .clone()
            .ok_or_else(ErrorBody::unsupported_transitions)?;
        let mut body = json!({"action": action});
        if let Some(target) = target {
            body["target_agent_id"] = json!(target);
        }
        if let Some(successor) = successor {
            body["successor_agent_id"] = json!(successor);
        }
        if !work_ids.is_empty() {
            body["work_ids"] = json!(work_ids);
        }
        if !duty_ids.is_empty() {
            body["duty_ids"] = json!(duty_ids);
        }
        if include_coordinator {
            body["include_coordinator"] = json!(true);
        }
        if let Some(handover_ref) = handover_ref {
            body["handover_ref"] = json!(handover_ref);
        }
        if let Some(proposal_id) = proposal_id {
            body["proposal_id"] = json!(proposal_id);
        }
        let receiver = workers
            .submit(
                &profile_id,
                WorkerRequest::TransitionPreview {
                    channel_id: remote_channel_id,
                    agent_id: context.agent_id.clone(),
                    body,
                },
            )
            .ok_or_else(ErrorBody::profile_offline)?;
        Ok(DeferredRemote {
            request_id: request_id.to_owned(),
            kind: DeferredKind::TransitionPreview {
                profile: profiles
                    .by_id(&profile_id)
                    .map(|profile| profile.name.clone())
                    .unwrap_or_default(),
                profile_id: profile_id.clone(),
                channel_id: context.channel_id,
                channel: context.channel,
                action: action.to_owned(),
            },
            replies: vec![PendingReply {
                profile_id,
                receiver,
                report: None,
            }],
        })
    })();
    match result {
        Ok(deferred) => DispatchResult::Deferred(Box::new(deferred)),
        Err(error) => DispatchResult::Reply(failure(request_id.to_owned(), error), false),
    }
}

#[allow(clippy::too_many_arguments)]
fn transition_apply_command(
    value: &Value,
    request_id: &str,
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    workers: &mut WorkerRegistry,
    sessions: &mut Sessions,
    session_token: &str,
) -> DispatchResult {
    let result = (|| -> Result<DeferredRemote, ErrorBody> {
        reject_fields(
            value,
            &[
                "version",
                "request_id",
                "command",
                "session",
                "preview_id",
                "action",
                "proposal_id",
                "successor_agent_id",
                "work_ids",
                "duty_ids",
                "lease_id",
                "fencing",
            ],
        )?;
        let preview_id = field(value, "preview_id")?;
        if Uuid::parse_str(preview_id).is_err() {
            return Err(invalid_request());
        }
        let action = field(value, "action")?;
        agent_transition_action(action)?;
        let proposal_id = optional_uuid(value, "proposal_id")?;
        let successor = optional_uuid(value, "successor_agent_id")?;
        let work_ids = uuid_array(value, "work_ids")?;
        let duty_ids = uuid_array(value, "duty_ids")?;
        let lease_id = optional_uuid(value, "lease_id")?;
        let fencing = match value.get("fencing") {
            None | Some(Value::Null) => None,
            Some(value) => Some(value.as_i64().ok_or_else(invalid_request)?),
        };
        if work_ids.len() + duty_ids.len() > 50 {
            return Err(invalid_request());
        }
        match action {
            "offer" | "request" => {
                if proposal_id.is_some()
                    || successor.is_some()
                    || !work_ids.is_empty()
                    || !duty_ids.is_empty()
                    || lease_id.is_some()
                    || fencing.is_some()
                {
                    return Err(invalid_request());
                }
            }
            "accept" | "decline" | "cancel" => {
                if proposal_id.is_none()
                    || successor.is_some()
                    || !work_ids.is_empty()
                    || !duty_ids.is_empty()
                {
                    return Err(invalid_request());
                }
                if lease_id.is_some() != fencing.is_some()
                    || fencing.is_some_and(|fencing| fencing < 1)
                {
                    return Err(invalid_request());
                }
            }
            "leave" => {
                if lease_id.is_some() || fencing.is_some() {
                    return Err(invalid_request());
                }
            }
            _ => return Err(invalid_request()),
        }
        let (context, _grant) = authorize_session(sessions, session_token, journal, "transition")?;
        let profile_id = remote_profile(journal.connection(), profiles, &context)?
            .ok_or_else(ErrorBody::unsupported_transitions)?;
        let remote_channel_id = context
            .remote_channel_id
            .clone()
            .ok_or_else(ErrorBody::unsupported_transitions)?;
        let operation_id = Uuid::new_v4().to_string();
        let mut body = json!({"action": action, "preview_id": preview_id});
        if let Some(proposal_id) = proposal_id {
            body["proposal_id"] = json!(proposal_id);
        }
        if let Some(successor) = successor {
            body["successor_agent_id"] = json!(successor);
        }
        if !work_ids.is_empty() {
            body["work_ids"] = json!(work_ids);
        }
        if !duty_ids.is_empty() {
            body["duty_ids"] = json!(duty_ids);
        }
        if let (Some(lease_id), Some(fencing)) = (lease_id, fencing) {
            body["lease_id"] = json!(lease_id);
            body["fencing"] = json!(fencing);
        }
        let receiver = workers
            .submit(
                &profile_id,
                WorkerRequest::TransitionApply {
                    channel_id: remote_channel_id,
                    agent_id: context.agent_id.clone(),
                    body,
                    operation_id: operation_id.clone(),
                },
            )
            .ok_or_else(ErrorBody::profile_offline)?;
        Ok(DeferredRemote {
            request_id: request_id.to_owned(),
            kind: DeferredKind::TransitionApply {
                profile: profiles
                    .by_id(&profile_id)
                    .map(|profile| profile.name.clone())
                    .unwrap_or_default(),
                profile_id: profile_id.clone(),
                channel_id: context.channel_id,
                channel: context.channel,
                action: action.to_owned(),
                operation_id,
            },
            replies: vec![PendingReply {
                profile_id,
                receiver,
                report: None,
            }],
        })
    })();
    match result {
        Ok(deferred) => DispatchResult::Deferred(Box::new(deferred)),
        Err(error) => DispatchResult::Reply(failure(request_id.to_owned(), error), false),
    }
}

fn coordination_duty_create_command(
    value: &Value,
    request_id: &str,
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    workers: &mut WorkerRegistry,
) -> DispatchResult {
    let result = (|| -> Result<DeferredRemote, ErrorBody> {
        reject_fields(
            value,
            &[
                "version",
                "request_id",
                "command",
                "profile",
                "channel",
                "name",
                "holder_agent_id",
                "operation_id",
            ],
        )?;
        let profile = field(value, "profile")?;
        let channel = field(value, "channel")?;
        let name = field(value, "name")?;
        let operation_id = field(value, "operation_id")?;
        if Uuid::parse_str(operation_id).is_err() {
            return Err(invalid_request());
        }
        let chars = name.chars().count();
        if !(1..=64).contains(&chars) || name.chars().any(char::is_control) {
            return Err(ErrorBody::new(
                "invalid_name",
                false,
                "Duty names must be 1 to 64 characters without control characters.",
            ));
        }
        let holder_agent_id = optional_uuid(value, "holder_agent_id")?;
        let row = profile_access(journal, profiles, workers, profile)?;
        let resolved = bindings::resolve_channel(journal.connection(), channel, Some(profile))?;
        let remote_channel_id = resolved
            .remote_channel_id
            .clone()
            .ok_or_else(ErrorBody::profile_offline)?;
        let mut body = json!({"operation_id": operation_id, "name": name});
        if let Some(holder) = holder_agent_id {
            body["holder_agent_id"] = json!(holder);
        }
        let receiver = workers
            .submit(
                &row.profile_id,
                WorkerRequest::DutyCreate {
                    channel_id: remote_channel_id,
                    body,
                },
            )
            .ok_or_else(ErrorBody::profile_offline)?;
        Ok(DeferredRemote {
            request_id: request_id.to_owned(),
            kind: DeferredKind::DutyCreate {
                profile: resolved.profile.clone().unwrap_or_default(),
                profile_id: row.profile_id.clone(),
                channel_id: resolved.channel_id.clone(),
                channel: resolved.name.clone(),
                operation_id: operation_id.to_owned(),
            },
            replies: vec![PendingReply {
                profile_id: row.profile_id.clone(),
                receiver,
                report: None,
            }],
        })
    })();
    match result {
        Ok(deferred) => DispatchResult::Deferred(Box::new(deferred)),
        Err(error) => DispatchResult::Reply(failure(request_id.to_owned(), error), false),
    }
}

fn coordination_override_command(
    value: &Value,
    request_id: &str,
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    workers: &mut WorkerRegistry,
) -> DispatchResult {
    let result = (|| -> Result<DeferredRemote, ErrorBody> {
        reject_fields(
            value,
            &[
                "version",
                "request_id",
                "command",
                "profile",
                "channel",
                "preview_id",
                "reason",
                "confirm",
                "reconcile_required",
                "operation_id",
            ],
        )?;
        let profile = field(value, "profile")?;
        let channel = field(value, "channel")?;
        let preview_id = field(value, "preview_id")?;
        let reason = field(value, "reason")?;
        let confirm = field(value, "confirm")?;
        let reconcile_required = optional_flag(value, "reconcile_required")?;
        let operation_id = field(value, "operation_id")?;
        if Uuid::parse_str(preview_id).is_err() || Uuid::parse_str(operation_id).is_err() {
            return Err(invalid_request());
        }
        let reason_chars = reason.chars().count();
        if !(1..=512).contains(&reason_chars) || reason.chars().any(char::is_control) {
            return Err(invalid_request());
        }
        if confirm.is_empty() || confirm.len() > 64 {
            return Err(invalid_request());
        }
        let row = profile_access(journal, profiles, workers, profile)?;
        let resolved = bindings::resolve_channel(journal.connection(), channel, Some(profile))?;
        let remote_channel_id = resolved
            .remote_channel_id
            .clone()
            .ok_or_else(ErrorBody::profile_offline)?;
        let body = json!({
            "operation_id": operation_id,
            "preview_id": preview_id,
            "reason": reason,
            "confirm": confirm,
            "reconcile_required": reconcile_required,
        });
        let receiver = workers
            .submit(
                &row.profile_id,
                WorkerRequest::CoordinatorOverride {
                    channel_id: remote_channel_id,
                    body,
                },
            )
            .ok_or_else(ErrorBody::profile_offline)?;
        Ok(DeferredRemote {
            request_id: request_id.to_owned(),
            kind: DeferredKind::CoordinatorOverride {
                profile: resolved.profile.clone().unwrap_or_default(),
                profile_id: row.profile_id.clone(),
                channel_id: resolved.channel_id.clone(),
                channel: resolved.name.clone(),
                operation_id: operation_id.to_owned(),
            },
            replies: vec![PendingReply {
                profile_id: row.profile_id.clone(),
                receiver,
                report: None,
            }],
        })
    })();
    match result {
        Ok(deferred) => DispatchResult::Deferred(Box::new(deferred)),
        Err(error) => DispatchResult::Reply(failure(request_id.to_owned(), error), false),
    }
}

fn agent_rename_command(
    value: &Value,
    request_id: &str,
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    workers: &mut WorkerRegistry,
) -> DispatchResult {
    let result = (|| -> Result<DeferredRemote, ErrorBody> {
        reject_fields(
            value,
            &[
                "version",
                "request_id",
                "command",
                "profile",
                "channel",
                "agent_id",
                "name",
                "operation_id",
            ],
        )?;
        let profile = field(value, "profile")?;
        let channel = field(value, "channel")?;
        let agent_id = field(value, "agent_id")?;
        let name = field(value, "name")?;
        let operation_id = field(value, "operation_id")?;
        if Uuid::parse_str(agent_id).is_err() || Uuid::parse_str(operation_id).is_err() {
            return Err(invalid_request());
        }
        if !crate::names::is_valid_short_name(name) {
            return Err(invalid_name());
        }
        let row = profile_access(journal, profiles, workers, profile)?;
        let resolved = bindings::resolve_channel(journal.connection(), channel, Some(profile))?;
        let channel_id = resolved
            .remote_channel_id
            .clone()
            .ok_or_else(ErrorBody::profile_offline)?;
        let receiver = workers
            .submit(
                &row.profile_id,
                WorkerRequest::RenameAgent {
                    channel_id,
                    agent_id: agent_id.to_owned(),
                    body: json!({"name": name, "operation_id": operation_id}),
                },
            )
            .ok_or_else(ErrorBody::profile_offline)?;
        Ok(DeferredRemote {
            request_id: request_id.to_owned(),
            kind: DeferredKind::Rename,
            replies: vec![PendingReply {
                profile_id: row.profile_id.clone(),
                receiver,
                report: None,
            }],
        })
    })();
    match result {
        Ok(deferred) => DispatchResult::Deferred(Box::new(deferred)),
        Err(error) => DispatchResult::Reply(failure(request_id.to_owned(), error), false),
    }
}

fn agent_assign_command(
    value: &Value,
    request_id: &str,
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    workers: &mut WorkerRegistry,
) -> DispatchResult {
    let result = (|| -> Result<DeferredRemote, ErrorBody> {
        reject_fields(
            value,
            &[
                "version",
                "request_id",
                "command",
                "profile",
                "channel",
                "agent_id",
                "account_id",
                "operation_id",
            ],
        )?;
        let profile = field(value, "profile")?;
        let channel = field(value, "channel")?;
        let agent_id = field(value, "agent_id")?;
        let account_id = field(value, "account_id")?;
        let operation_id = field(value, "operation_id")?;
        if Uuid::parse_str(agent_id).is_err()
            || Uuid::parse_str(account_id).is_err()
            || Uuid::parse_str(operation_id).is_err()
        {
            return Err(invalid_request());
        }
        let row = profile_access(journal, profiles, workers, profile)?;
        let resolved = bindings::resolve_channel(journal.connection(), channel, Some(profile))?;
        let channel_id = resolved
            .remote_channel_id
            .clone()
            .ok_or_else(ErrorBody::profile_offline)?;
        let receiver = workers
            .submit(
                &row.profile_id,
                WorkerRequest::AssignAgent {
                    channel_id,
                    agent_id: agent_id.to_owned(),
                    body: json!({"account_id": account_id, "operation_id": operation_id}),
                },
            )
            .ok_or_else(ErrorBody::profile_offline)?;
        Ok(DeferredRemote {
            request_id: request_id.to_owned(),
            kind: DeferredKind::Assign,
            replies: vec![PendingReply {
                profile_id: row.profile_id.clone(),
                receiver,
                report: None,
            }],
        })
    })();
    match result {
        Ok(deferred) => DispatchResult::Deferred(Box::new(deferred)),
        Err(error) => DispatchResult::Reply(failure(request_id.to_owned(), error), false),
    }
}

fn roster_remote_command(
    value: &Value,
    request_id: &str,
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    workers: &mut WorkerRegistry,
) -> DispatchResult {
    let result = (|| -> Result<DeferredRemote, ErrorBody> {
        reject_fields(
            value,
            &["version", "request_id", "command", "profile", "channel"],
        )?;
        let profile = field(value, "profile")?;
        let channel = field(value, "channel")?;
        let row = profile_access(journal, profiles, workers, profile)?;
        let resolved = bindings::resolve_channel(journal.connection(), channel, Some(profile))?;
        let channel_id = resolved
            .remote_channel_id
            .clone()
            .ok_or_else(ErrorBody::profile_offline)?;
        let receiver = workers
            .submit(
                &row.profile_id,
                WorkerRequest::FetchRoster {
                    channel_id: channel_id.clone(),
                },
            )
            .ok_or_else(ErrorBody::profile_offline)?;
        Ok(DeferredRemote {
            request_id: request_id.to_owned(),
            kind: DeferredKind::Roster {
                row: row.clone(),
                channel_id,
                channel: channel.to_owned(),
            },
            replies: vec![PendingReply {
                profile_id: row.profile_id.clone(),
                receiver,
                report: None,
            }],
        })
    })();
    match result {
        Ok(deferred) => DispatchResult::Deferred(Box::new(deferred)),
        Err(error) => DispatchResult::Reply(failure(request_id.to_owned(), error), false),
    }
}

/// Start the post-readiness reconciliation job for one restored profile.
fn background_reconcile(
    journal: &Journal,
    row: &ProfileRow,
    workers: &mut WorkerRegistry,
) -> Option<DeferredRemote> {
    let identity = WorkerIdentity::from_row(row);
    if !workers.ensure(identity, None) {
        return None;
    }
    let replay = replay_requests(journal, &row.profile_id).ok()?;
    let known = bindings::remote_ids(journal.connection(), &row.profile_id).ok()?;
    let receiver = workers.submit(
        &row.profile_id,
        WorkerRequest::Reconcile {
            full: false,
            replay,
            known_remote_ids: known,
        },
    )?;
    Some(DeferredRemote {
        request_id: domain::request_id(),
        kind: DeferredKind::ReconcileBackground,
        replies: vec![PendingReply {
            profile_id: row.profile_id.clone(),
            receiver,
            report: None,
        }],
    })
}

/// Rebuild the replay bodies for persisted provisioning rows. The service
/// thread reads the journal; the worker only sends the exact stored request.
fn replay_requests(
    journal: &Journal,
    profile_id: &str,
) -> Result<Vec<crate::workers::ReplayRequest>, ErrorBody> {
    Ok(
        bindings::provisioning_rows(journal.connection(), profile_id)?
            .into_iter()
            .filter_map(|row| {
                let operation_id = row.operation_id?;
                Some(crate::workers::ReplayRequest {
                    channel_id: row.channel_id,
                    body: json!({
                        "name": row.name,
                        "visibility": row.visibility,
                        "agent": row.agent,
                        "operation_id": operation_id,
                    }),
                })
            })
            .collect(),
    )
}

/// Apply one worker report to the profile runtime and the journal. Only the
/// service thread writes the journal. A stale report for a profile that is no
/// longer signed in is ignored.
fn apply_worker_status(
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    sync_runtime: &mut SyncRuntime,
    profile_id: &str,
    status: &WorkerStatus,
    last_sync: Option<&str>,
) -> Result<(), ErrorBody> {
    let Some(row) =
        profiles::find_by_id(journal.connection(), profile_id).map_err(profile_error_body)?
    else {
        return Ok(());
    };
    if row.desired_state != profiles::SIGNED_IN {
        return Ok(());
    }
    match status {
        WorkerStatus::Connected => {
            set_profile_connected(journal, profiles, sync_runtime, profile_id, last_sync)?;
            Ok(())
        }
        WorkerStatus::Offline { error } => {
            set_profile_offline(journal, profiles, profile_id, error)
        }
        WorkerStatus::ReauthRequired { error } => {
            mark_profile_reauth(journal, profiles, profile_id, error)
        }
        WorkerStatus::Locked => mark_profile_locked(journal, profiles, profile_id),
    }
}

/// Apply one worker report without letting a stale `Connected` report clear a
/// stream pause. A socket that closed with 1008 or a refused upgrade keeps only
/// its own profile `reauth_required` until re-login clears the pause.
fn apply_worker_status_guarded(
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    sync_runtime: &mut SyncRuntime,
    profile_id: &str,
    status: &WorkerStatus,
    last_sync: Option<&str>,
) -> Result<(), ErrorBody> {
    if matches!(status, WorkerStatus::Connected) && sync_runtime.stream_paused(profile_id) {
        // Keep the pause and its original error (a 1008 close or a refused
        // upgrade) rather than letting a late `Connected` report clear it.
        return Ok(());
    }
    apply_worker_status(
        journal,
        profiles,
        sync_runtime,
        profile_id,
        status,
        last_sync,
    )
}

#[derive(Clone, Copy)]
enum RemoteFailureClass {
    /// A user-issued remote command: an unreachable origin is retryable
    /// `service_unavailable` (exit 4), as F-019 documents for an unreachable
    /// server.
    Command,
    /// A background or list reconciliation: report `remote_unavailable`.
    Reconcile,
    /// A lifecycle read or mutation: an unreachable origin is the documented
    /// retryable `remote_unavailable` (exit 4, F-043).
    Lifecycle,
}

fn remote_failure_body(failure: &WorkerFailure, class: RemoteFailureClass) -> ErrorBody {
    match failure {
        WorkerFailure::Unavailable => match class {
            RemoteFailureClass::Command => ErrorBody::new(
                "service_unavailable",
                true,
                "The remote service is unreachable; retry when it is available.",
            ),
            RemoteFailureClass::Reconcile | RemoteFailureClass::Lifecycle => {
                ErrorBody::remote_unavailable()
            }
        },
        WorkerFailure::ReauthRequired | WorkerFailure::MissingSecret => {
            ErrorBody::reauth_required()
        }
        WorkerFailure::GrantRevoked => ErrorBody::grant_revoked(),
        WorkerFailure::Locked => credential_store_unavailable(),
        WorkerFailure::Remote(code) => ErrorBody::invite_error(code),
        WorkerFailure::RemoteDetailed { code, details } => {
            let mut map = serde_json::Map::new();
            if let Some(reason) = &details.reason {
                map.insert("reason".into(), json!(reason));
            }
            if let Some(earliest) = &details.earliest_purge_at {
                map.insert("earliest_purge_at".into(), json!(earliest));
            }
            if let Some(phase) = &details.phase {
                map.insert("phase".into(), json!(phase));
            }
            if let Some(job_id) = &details.job_id {
                map.insert("job_id".into(), json!(job_id));
            }
            ErrorBody::invite_error(code).with_details(Value::Object(map))
        }
        WorkerFailure::InvalidResponse => invalid_remote_response(),
        WorkerFailure::OrgMismatch => ErrorBody::profile_org_mismatch(),
        WorkerFailure::Uncertain => ErrorBody::uncertain_outcome(),
    }
}

/// Apply the replay and adoption parts of a reconciliation outcome. Returns
/// whether several remote channels share a name without a local row.
fn apply_reconcile(
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    profile_id: &str,
    outcome: &ReconcileOutcome,
) -> Result<bool, ErrorBody> {
    for replay in &outcome.replay {
        match replay {
            ReplayOutcome::Created { channel_id, remote } => {
                bindings::complete_remote_channel(
                    journal.connection_mut(),
                    channel_id,
                    &remote.channel_id,
                    &remote.agent_id,
                    &remote.agent_name,
                    remote.generation,
                    remote.visible_from_seq,
                )?;
            }
            ReplayOutcome::Conflict { channel_id } => {
                bindings::delete_pending_channel(journal.connection(), channel_id)?;
            }
            ReplayOutcome::Failed { error, .. } => {
                // Keep the provisioning row and its operation ID for a later
                // retry; record the last error on the profile.
                if let Some(entry) = profiles.by_id_mut(profile_id) {
                    entry.last_error = Some(error.clone());
                }
            }
        }
    }

    // Count distinct remote channels per name. The server lists one row per
    // membership, so one remote channel can appear several times; that is not an
    // ambiguity and both memberships are adopted into the same local row.
    let mut names: HashMap<&str, usize> = HashMap::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for channel in &outcome.channels {
        if seen.insert(channel.remote_channel_id.as_str()) {
            *names.entry(channel.name.as_str()).or_default() += 1;
        }
    }
    let mut ambiguous = false;
    for channel in &outcome.channels {
        if !channel.known && names.get(channel.name.as_str()).copied().unwrap_or(0) > 1 {
            // Several different remote channels share a name; never auto-select.
            ambiguous = true;
            if let Some(entry) = profiles.by_id_mut(profile_id) {
                entry.last_error = Some("ambiguous_remote_channel".to_owned());
            }
            continue;
        }
        bindings::adopt_remote_channel(
            journal.connection_mut(),
            profile_id,
            &channel.remote_channel_id,
            &channel.name,
            channel.generation,
            channel.visible_from_seq,
            channel
                .agent
                .as_ref()
                .map(|(agent_id, agent_name)| (agent_id.as_str(), agent_name.as_str())),
        )?;
    }
    Ok(ambiguous)
}

/// Turn the worker reports for one deferred command into a response envelope.
/// Every journal write happens here, on the service thread.
#[allow(clippy::too_many_arguments)] // The deferred command needs every runtime and the file pool.
fn resolve_deferred(
    mut deferred: DeferredRemote,
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    workers: &mut WorkerRegistry,
    store: &dyn CredentialStore,
    sync_runtime: &mut SyncRuntime,
    coordination: &mut snapshot::CoordinationCache,
    files: &FilePool,
    paused: bool,
    wake: Option<&crate::wake::WakeSupervisor>,
) -> Envelope {
    for pending in &mut deferred.replies {
        if pending.report.is_none() {
            pending.report = Some(WorkerReport {
                outcome: WorkerOutcome::Panicked,
                status: WorkerStatus::ReauthRequired {
                    error: "worker_unavailable".to_owned(),
                },
                last_sync: None,
            });
        }
    }
    let mut reports: Vec<(String, WorkerReport)> = deferred
        .replies
        .into_iter()
        .map(|pending| (pending.profile_id, pending.report.expect("polled")))
        .collect();
    let request_id = deferred.request_id;

    match deferred.kind {
        DeferredKind::Create {
            row,
            channel_id,
            channel,
        } => {
            let (profile_id, report) = reports.pop().expect("one worker reply");
            if let Err(error) = apply_worker_status_guarded(
                journal,
                profiles,
                sync_runtime,
                &profile_id,
                &report.status,
                report.last_sync.as_deref(),
            ) {
                return failure(request_id, error);
            }
            match report.outcome {
                WorkerOutcome::Created(created) => {
                    match bindings::complete_remote_channel(
                        journal.connection_mut(),
                        &channel_id,
                        &created.channel_id,
                        &created.agent_id,
                        &created.agent_name,
                        created.generation,
                        created.visible_from_seq,
                    ) {
                        Ok(()) => success(
                            request_id,
                            json!({
                                "channel_id": channel_id,
                                "channel": channel,
                                "profile": row.name,
                                "profile_id": row.profile_id,
                                "remote_channel_id": created.channel_id,
                                "generation": created.generation,
                                "desired": "stopped",
                                "observed": "stopped",
                                "agent_id": created.agent_id,
                                "agent": created.agent_name,
                                "visible_from_seq": created.visible_from_seq,
                                "replayed": created.replayed,
                            }),
                        ),
                        Err(error) => failure(request_id, error),
                    }
                }
                WorkerOutcome::Failed(WorkerFailure::Remote(code))
                    if matches!(code.as_str(), "channel_exists" | "operation_conflict") =>
                {
                    // The server refused without a matching membership; roll
                    // the pending local row back.
                    let _ = bindings::delete_pending_channel(journal.connection(), &channel_id);
                    failure(request_id, ErrorBody::channel_create_conflict())
                }
                WorkerOutcome::Failed(worker_failure) => failure(
                    request_id,
                    remote_failure_body(&worker_failure, RemoteFailureClass::Command),
                ),
                WorkerOutcome::Panicked => failure(request_id, ErrorBody::reauth_required()),
                _ => failure(request_id, invalid_remote_response()),
            }
        }
        DeferredKind::JoinPreview => {
            let (profile_id, report) = reports.pop().expect("one worker reply");
            if let Err(error) = apply_worker_status_guarded(
                journal,
                profiles,
                sync_runtime,
                &profile_id,
                &report.status,
                report.last_sync.as_deref(),
            ) {
                return failure(request_id, error);
            }
            match report.outcome {
                WorkerOutcome::Preview(preview) => success(
                    request_id,
                    json!({
                        "origin": preview.origin,
                        "organisation_id": preview.org_id,
                        "organisation_name": preview.org_name,
                        "channel_id": preview.channel_id,
                        "channel": preview.channel_name,
                        "display_name": preview.display_name,
                        "inviter_account_id": preview.inviter_account_id,
                        "agent": preview.offered_agent,
                        "history_policy": preview.history_policy,
                        "visible_from_seq": preview.visible_from_seq,
                    }),
                ),
                WorkerOutcome::Failed(worker_failure) => failure(
                    request_id,
                    remote_failure_body(&worker_failure, RemoteFailureClass::Command),
                ),
                WorkerOutcome::Panicked => failure(request_id, ErrorBody::reauth_required()),
                _ => failure(request_id, invalid_remote_response()),
            }
        }
        DeferredKind::Join { row } => {
            let (profile_id, report) = reports.pop().expect("one worker reply");
            if let Err(error) = apply_worker_status_guarded(
                journal,
                profiles,
                sync_runtime,
                &profile_id,
                &report.status,
                report.last_sync.as_deref(),
            ) {
                return failure(request_id, error);
            }
            match report.outcome {
                WorkerOutcome::Joined(membership) => {
                    match complete_join(journal, &row, &membership) {
                        Ok(()) => success(
                            request_id,
                            json!({
                                "channel_id": membership.channel_id,
                                "channel": membership.name,
                                "profile": row.name,
                                "profile_id": row.profile_id,
                                "remote_channel_id": membership.channel_id,
                                "generation": membership.generation,
                                "desired": "stopped",
                                "observed": "offline",
                                "agent_id": membership.agent_id,
                                "agent": membership.agent_name,
                                "visible_from_seq": membership.visible_from_seq,
                                "history_policy": membership.history_policy,
                            }),
                        ),
                        Err(error) => failure(request_id, error),
                    }
                }
                WorkerOutcome::Failed(worker_failure) => failure(
                    request_id,
                    remote_failure_body(&worker_failure, RemoteFailureClass::Command),
                ),
                WorkerOutcome::Panicked => failure(request_id, ErrorBody::reauth_required()),
                _ => failure(request_id, invalid_remote_response()),
            }
        }
        DeferredKind::ChannelList => {
            let mut ambiguous = false;
            for (profile_id, report) in reports {
                let _ = apply_worker_status_guarded(
                    journal,
                    profiles,
                    sync_runtime,
                    &profile_id,
                    &report.status,
                    report.last_sync.as_deref(),
                );
                match report.outcome {
                    WorkerOutcome::Reconciled(outcome) => {
                        match apply_reconcile(journal, profiles, &profile_id, &outcome) {
                            Ok(found) => ambiguous |= found,
                            Err(error) => return failure(request_id, error),
                        }
                    }
                    WorkerOutcome::Failed(worker_failure) => {
                        // The local list still returns; record the retryable
                        // remote-read failure on the profile.
                        let body =
                            remote_failure_body(&worker_failure, RemoteFailureClass::Reconcile);
                        if let Some(entry) = profiles.by_id_mut(&profile_id) {
                            entry.last_error = Some(body.code.to_owned());
                        }
                    }
                    _ => {}
                }
            }
            match bindings::channel_list(journal.connection(), profiles) {
                Ok(_) if ambiguous => failure(request_id, ErrorBody::ambiguous_remote_channel()),
                Ok(data) => success(request_id, data),
                Err(error) => failure(request_id, error),
            }
        }
        DeferredKind::Roster {
            row,
            channel_id,
            channel,
        } => {
            let (profile_id, report) = reports.pop().expect("one worker reply");
            if let Err(error) = apply_worker_status_guarded(
                journal,
                profiles,
                sync_runtime,
                &profile_id,
                &report.status,
                report.last_sync.as_deref(),
            ) {
                return failure(request_id, error);
            }
            match report.outcome {
                WorkerOutcome::Roster(body) => {
                    let mut agents = body
                        .get("agents")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    for agent in &mut agents {
                        if let Some(object) = agent.as_object_mut() {
                            let agent_id =
                                object.get("agent_id").and_then(Value::as_str).unwrap_or("");
                            let count = bindings::binding_count(
                                journal.connection(),
                                &channel_id,
                                agent_id,
                            )
                            .unwrap_or(0);
                            object.insert("binding_count".into(), json!(count));
                        }
                    }
                    success(
                        request_id,
                        json!({
                            "channel_id": channel_id,
                            "channel": channel,
                            "profile": row.name,
                            "profile_id": row.profile_id,
                            "agents": agents,
                        }),
                    )
                }
                WorkerOutcome::Failed(worker_failure) => failure(
                    request_id,
                    remote_failure_body(&worker_failure, RemoteFailureClass::Command),
                ),
                WorkerOutcome::Panicked => failure(request_id, ErrorBody::reauth_required()),
                _ => failure(request_id, invalid_remote_response()),
            }
        }
        DeferredKind::Rename => {
            let (profile_id, report) = reports.pop().expect("one worker reply");
            if let Err(error) = apply_worker_status_guarded(
                journal,
                profiles,
                sync_runtime,
                &profile_id,
                &report.status,
                report.last_sync.as_deref(),
            ) {
                return failure(request_id, error);
            }
            match report.outcome {
                WorkerOutcome::Renamed(body) => success(request_id, body),
                WorkerOutcome::Failed(worker_failure) => failure(
                    request_id,
                    remote_failure_body(&worker_failure, RemoteFailureClass::Command),
                ),
                WorkerOutcome::Panicked => failure(request_id, ErrorBody::reauth_required()),
                _ => failure(request_id, invalid_remote_response()),
            }
        }
        DeferredKind::Assign => {
            let (profile_id, report) = reports.pop().expect("one worker reply");
            if let Err(error) = apply_worker_status_guarded(
                journal,
                profiles,
                sync_runtime,
                &profile_id,
                &report.status,
                report.last_sync.as_deref(),
            ) {
                return failure(request_id, error);
            }
            match report.outcome {
                WorkerOutcome::Assigned(body) => success(request_id, body),
                WorkerOutcome::Failed(worker_failure) => failure(
                    request_id,
                    remote_failure_body(&worker_failure, RemoteFailureClass::Command),
                ),
                WorkerOutcome::Panicked => failure(request_id, ErrorBody::reauth_required()),
                _ => failure(request_id, invalid_remote_response()),
            }
        }
        DeferredKind::DeviceLabel { row } => {
            let (profile_id, report) = reports.pop().expect("one worker reply");
            if let Err(error) = apply_worker_status_guarded(
                journal,
                profiles,
                sync_runtime,
                &profile_id,
                &report.status,
                report.last_sync.as_deref(),
            ) {
                return failure(request_id, error);
            }
            match report.outcome {
                WorkerOutcome::DevicePatched(body) => success(
                    request_id,
                    json!({
                        "profile": row.name,
                        "profile_id": row.profile_id,
                        "device_id": body.get("device_id").cloned().unwrap_or(Value::Null),
                        "hostname_label": body.get("hostname_label").cloned().unwrap_or(Value::Null),
                    }),
                ),
                WorkerOutcome::Failed(worker_failure) => failure(
                    request_id,
                    remote_failure_body(&worker_failure, RemoteFailureClass::Command),
                ),
                WorkerOutcome::Panicked => failure(request_id, ErrorBody::reauth_required()),
                _ => failure(request_id, invalid_remote_response()),
            }
        }
        DeferredKind::Logout { row } => {
            let (profile_id, report) = reports.pop().expect("one worker reply");
            // A failed logout never changes the signed-in row here; the
            // observed status still records a pause, authentication or
            // transport failure for this profile only.
            if !matches!(report.outcome, WorkerOutcome::LoggedOut) {
                let _ = apply_worker_status_guarded(
                    journal,
                    profiles,
                    sync_runtime,
                    &profile_id,
                    &report.status,
                    report.last_sync.as_deref(),
                );
            }
            match report.outcome {
                WorkerOutcome::LoggedOut => {
                    if let Some(reference) = row.credential_ref.as_deref() {
                        match store.delete(reference) {
                            Ok(()) | Err(CredentialError::NotFound) => {}
                            Err(_) => {
                                return failure(request_id, credential_store_unavailable());
                            }
                        }
                    }
                    if let Err(error) = profiles::set_observed(
                        journal.connection(),
                        &row.profile_id,
                        profiles::SIGNED_OUT,
                        profiles::LOGGED_OUT,
                        None,
                        SystemTime::now(),
                    )
                    .map_err(profile_error_body)
                    {
                        return failure(request_id, error);
                    }
                    if let Err(error) = profiles::pause_profile_channels(
                        journal.connection(),
                        &row.profile_id,
                        profiles::REAUTH_REQUIRED,
                        SystemTime::now(),
                    )
                    .map_err(profile_error_body)
                    {
                        return failure(request_id, error);
                    }
                    workers.stop(&row.profile_id);
                    sync_runtime.stream_started.remove(&row.profile_id);
                    sync_runtime.clear_stream_paused(&row.profile_id);
                    profiles.remove_by_name(&row.name);
                    success(
                        request_id,
                        json!({
                            "profile": row.name,
                            "logged_out": true,
                            "state": profiles::LOGGED_OUT,
                        }),
                    )
                }
                WorkerOutcome::Failed(WorkerFailure::Locked) => {
                    failure(request_id, credential_store_unavailable())
                }
                WorkerOutcome::Failed(WorkerFailure::Unavailable) => failure(
                    request_id,
                    ErrorBody::new(
                        "service_unavailable",
                        true,
                        "The remote service is unreachable; the profile remains signed in and its stored secret is kept.",
                    ),
                ),
                WorkerOutcome::Failed(worker_failure) => failure(
                    request_id,
                    remote_failure_body(&worker_failure, RemoteFailureClass::Command),
                ),
                WorkerOutcome::Panicked => failure(
                    request_id,
                    ErrorBody::new(
                        "service_unavailable",
                        true,
                        "The profile worker failed during logout; retry.",
                    ),
                ),
                _ => failure(request_id, invalid_remote_response()),
            }
        }
        DeferredKind::Publish {
            channel_id,
            agent_id,
            message_id,
            operation_id,
            allow_queue,
            thread_id,
            kind,
        } => {
            let (profile_id, report) = reports.pop().expect("one worker reply");
            if let Err(error) = apply_worker_status_guarded(
                journal,
                profiles,
                sync_runtime,
                &profile_id,
                &report.status,
                report.last_sync.as_deref(),
            ) {
                return failure(request_id, error);
            }
            match report.outcome {
                WorkerOutcome::MessagePublished {
                    message_id: returned,
                    seq,
                    replayed,
                } => {
                    if returned != message_id {
                        return failure(request_id, invalid_remote_response());
                    }
                    if let Err(error) = messages::mark_accepted(
                        journal.connection(),
                        &channel_id,
                        &agent_id,
                        &operation_id,
                        seq,
                    ) {
                        return failure(request_id, error);
                    }
                    // F-051: a committed remote reply records `handled` for the
                    // addressed item in that thread. A send or status marker
                    // writes nothing here.
                    if matches!(
                        kind.as_str(),
                        "ack" | "answer" | "clarification" | "resolution"
                    ) {
                        crate::wake::record_handled(
                            journal.connection(),
                            &channel_id,
                            &thread_id,
                            &agent_id,
                        );
                    }
                    match messages::receipt_for_owner(
                        journal.connection(),
                        &channel_id,
                        &agent_id,
                        &operation_id,
                    ) {
                        Ok(mut data) => {
                            data["replayed"] = json!(replayed);
                            success(request_id, data)
                        }
                        Err(error) => failure(request_id, error),
                    }
                }
                WorkerOutcome::Failed(WorkerFailure::Uncertain) => {
                    let _ = messages::mark_state(
                        journal.connection(),
                        &channel_id,
                        &agent_id,
                        &operation_id,
                        "uncertain",
                        Some("uncertain_outcome"),
                    );
                    sync_runtime.reconcile_due.insert(profile_id.clone());
                    failure(request_id, ErrorBody::uncertain_outcome())
                }
                WorkerOutcome::Failed(WorkerFailure::Unavailable) if allow_queue => {
                    // The request never reached the server. The consented row
                    // stays queued and expires on its own deadline.
                    sync_runtime.reconcile_due.insert(profile_id.clone());
                    match messages::receipt_for_owner(
                        journal.connection(),
                        &channel_id,
                        &agent_id,
                        &operation_id,
                    ) {
                        Ok(data) => success(request_id, data),
                        Err(error) => failure(request_id, error),
                    }
                }
                WorkerOutcome::Failed(worker_failure) if allow_queue => {
                    if let Some((reason, _)) = crate::workers::held_reason(&worker_failure) {
                        let archived = crate::workers::archived_refusal(&worker_failure);
                        match messages::queue_entry(journal.connection(), &operation_id) {
                            Ok(Some(entry)) => {
                                let held = if archived {
                                    messages::hold_draft_archived(journal.connection_mut(), &entry)
                                } else {
                                    messages::hold_draft(journal.connection_mut(), &entry, reason)
                                };
                                if let Err(error) = held {
                                    return failure(request_id, error);
                                }
                            }
                            Ok(None) => {}
                            Err(error) => return failure(request_id, error),
                        }
                        return failure(request_id, barrier_body(reason));
                    }
                    let body = remote_failure_body(&worker_failure, RemoteFailureClass::Command);
                    let _ = messages::mark_state(
                        journal.connection(),
                        &channel_id,
                        &agent_id,
                        &operation_id,
                        "failed",
                        Some(body.code),
                    );
                    failure(request_id, body)
                }
                WorkerOutcome::Failed(worker_failure) => {
                    let body = remote_failure_body(&worker_failure, RemoteFailureClass::Command);
                    let _ = messages::mark_state(
                        journal.connection(),
                        &channel_id,
                        &agent_id,
                        &operation_id,
                        "failed",
                        Some(body.code),
                    );
                    failure(request_id, body)
                }
                WorkerOutcome::Panicked => {
                    // A panic during a publish says nothing about whether the
                    // request committed; it is uncertain, not reauth_required.
                    let _ = messages::mark_state(
                        journal.connection(),
                        &channel_id,
                        &agent_id,
                        &operation_id,
                        "uncertain",
                        Some("uncertain_outcome"),
                    );
                    sync_runtime.reconcile_due.insert(profile_id.clone());
                    failure(request_id, ErrorBody::uncertain_outcome())
                }
                _ => failure(request_id, invalid_remote_response()),
            }
        }
        DeferredKind::Receipt {
            channel_id,
            agent_id,
            operation_id,
        } => {
            let (profile_id, report) = reports.pop().expect("one worker reply");
            if let Err(error) = apply_worker_status_guarded(
                journal,
                profiles,
                sync_runtime,
                &profile_id,
                &report.status,
                report.last_sync.as_deref(),
            ) {
                return failure(request_id, error);
            }
            match report.outcome {
                WorkerOutcome::OperationFound {
                    channel_id: returned,
                    seq,
                    ..
                } => {
                    if returned != channel_id {
                        return failure(request_id, invalid_remote_response());
                    }
                    if let Err(error) = messages::mark_accepted(
                        journal.connection(),
                        &channel_id,
                        &agent_id,
                        &operation_id,
                        seq,
                    ) {
                        return failure(request_id, error);
                    }
                }
                WorkerOutcome::OperationMissing => {}
                WorkerOutcome::Failed(worker_failure) => {
                    return failure(
                        request_id,
                        remote_failure_body(&worker_failure, RemoteFailureClass::Command),
                    );
                }
                WorkerOutcome::Panicked => {
                    return failure(request_id, ErrorBody::reauth_required());
                }
                _ => return failure(request_id, invalid_remote_response()),
            }
            match messages::receipt_for_owner(
                journal.connection(),
                &channel_id,
                &agent_id,
                &operation_id,
            ) {
                Ok(data) => success(request_id, data),
                Err(error) => failure(request_id, error),
            }
        }
        DeferredKind::QueueReconcile { profile_id } => {
            let (returned_profile, report) = reports.pop().expect("one worker reply");
            if returned_profile != profile_id {
                return failure(request_id, invalid_remote_response());
            }
            if let Err(error) = apply_worker_status_guarded(
                journal,
                profiles,
                sync_runtime,
                &profile_id,
                &report.status,
                report.last_sync.as_deref(),
            ) {
                return failure(request_id, error);
            }
            match report.outcome {
                WorkerOutcome::QueueReconciled { outcomes } => {
                    if let Err(error) = apply_queue_outcomes(journal, &outcomes) {
                        return failure(request_id, error);
                    }
                }
                // A failed or panicked pass changed nothing; the rows keep
                // their state and wait for the next reconnect or re-login.
                WorkerOutcome::Failed(_) | WorkerOutcome::Panicked => {}
                _ => return failure(request_id, invalid_remote_response()),
            }
            success(request_id, json!({"reconciled": true}))
        }
        DeferredKind::Resubmit { source } => {
            let (profile_id, report) = reports.pop().expect("one worker reply");
            if profile_id != source.profile_id {
                return failure(request_id, invalid_remote_response());
            }
            if let Err(error) = apply_worker_status_guarded(
                journal,
                profiles,
                sync_runtime,
                &profile_id,
                &report.status,
                report.last_sync.as_deref(),
            ) {
                return failure(request_id, error);
            }
            match report.outcome {
                WorkerOutcome::OperationFound {
                    channel_id: returned,
                    seq,
                    ..
                } => {
                    if returned != source.remote_channel_id {
                        return failure(request_id, invalid_remote_response());
                    }
                    if let Err(error) =
                        messages::accept_held(journal.connection_mut(), &source, seq)
                    {
                        return failure(request_id, error);
                    }
                    match messages::receipt_for_owner(
                        journal.connection(),
                        &source.channel_id,
                        &source.sender_agent_id,
                        &source.operation_id,
                    ) {
                        Ok(data) => success(request_id, data),
                        Err(error) => failure(request_id, error),
                    }
                }
                WorkerOutcome::OperationMissing => {
                    // Re-read the server-observed barriers after the lookup;
                    // a refusal or revocation recorded meanwhile wins.
                    match messages::barrier_for(
                        journal.connection(),
                        &source.profile_id,
                        &source.channel_id,
                        source.generation,
                    ) {
                        Ok(Some(reason)) => {
                            if !source.held {
                                match messages::queue_entry(
                                    journal.connection(),
                                    &source.operation_id,
                                ) {
                                    Ok(Some(entry)) => {
                                        if let Err(error) = messages::hold_draft(
                                            journal.connection_mut(),
                                            &entry,
                                            reason,
                                        ) {
                                            return failure(request_id, error);
                                        }
                                    }
                                    Ok(None) => {}
                                    Err(error) => return failure(request_id, error),
                                }
                            }
                            return failure(request_id, barrier_body(reason));
                        }
                        Err(error) => return failure(request_id, error),
                        Ok(None) => {}
                    }
                    let new_operation_id = Uuid::new_v4().to_string();
                    let operation_id = match messages::resubmit_commit(
                        journal.connection_mut(),
                        &source,
                        &new_operation_id,
                    ) {
                        Ok(operation_id) => operation_id,
                        Err(error) => return failure(request_id, error),
                    };
                    // A resubmitted attachment keeps its original operation ID
                    // and progress; the upload scheduler owns it. A plain row
                    // uses the normal reconciliation path.
                    let has_progress = messages::upload_progress_rows(
                        journal.connection(),
                        &source.channel_id,
                        &source.sender_agent_id,
                        &operation_id,
                    )
                    .is_ok_and(|progress| !progress.is_empty());
                    if !has_progress {
                        sync_runtime.reconcile_due.insert(source.profile_id.clone());
                    }
                    success(
                        request_id,
                        json!({
                            "operation_id": operation_id,
                            "message_id": source.message_id,
                            "state": "queued",
                            "replayed": false,
                        }),
                    )
                }
                WorkerOutcome::Failed(worker_failure) => {
                    if let Some((reason, _)) = crate::workers::held_reason(&worker_failure) {
                        if !source.held {
                            let archived = crate::workers::archived_refusal(&worker_failure);
                            match messages::queue_entry(journal.connection(), &source.operation_id)
                            {
                                Ok(Some(entry)) => {
                                    let held = if archived {
                                        messages::hold_draft_archived(
                                            journal.connection_mut(),
                                            &entry,
                                        )
                                    } else {
                                        messages::hold_draft(
                                            journal.connection_mut(),
                                            &entry,
                                            reason,
                                        )
                                    };
                                    if let Err(error) = held {
                                        return failure(request_id, error);
                                    }
                                }
                                Ok(None) => {}
                                Err(error) => return failure(request_id, error),
                            }
                        }
                        return failure(request_id, barrier_body(reason));
                    }
                    failure(
                        request_id,
                        remote_failure_body(&worker_failure, RemoteFailureClass::Command),
                    )
                }
                WorkerOutcome::Panicked => failure(request_id, ErrorBody::uncertain_outcome()),
                _ => failure(request_id, invalid_remote_response()),
            }
        }
        DeferredKind::Session => {
            for (profile_id, report) in reports {
                let _ = apply_worker_status_guarded(
                    journal,
                    profiles,
                    sync_runtime,
                    &profile_id,
                    &report.status,
                    report.last_sync.as_deref(),
                );
            }
            // No client is waiting for a background session job.
            success(request_id, json!({"session": "synced"}))
        }
        DeferredKind::Claim {
            channel_id,
            message_id,
            operation_id,
            binding_id,
            agent_id,
            device_id,
            generation,
            issued_at_millis,
        } => {
            let (profile_id, report) = reports.pop().expect("one worker reply");
            if let Err(error) = apply_worker_status_guarded(
                journal,
                profiles,
                sync_runtime,
                &profile_id,
                &report.status,
                report.last_sync.as_deref(),
            ) {
                return failure(request_id, error);
            }
            match report.outcome {
                WorkerOutcome::ClaimGranted {
                    lease_id,
                    fencing,
                    expires_at,
                    session_id,
                    replayed,
                    existing,
                } => {
                    if let Err(error) = crate::claims::record_grant(
                        journal.connection(),
                        &lease_id,
                        &channel_id,
                        &message_id,
                        fencing,
                        &agent_id,
                        &session_id,
                        &device_id,
                        &expires_at,
                    ) {
                        return failure(request_id, error);
                    }
                    // F-051: a real claim report is the only source of
                    // `claimed`. A report that arrives after the channel
                    // stopped is a cancellation and writes no stage. The
                    // claiming session's issue time gates verification.
                    crate::wake::record_claimed(
                        journal.connection(),
                        &channel_id,
                        &message_id,
                        &binding_id,
                        issued_at_millis,
                    );
                    success(
                        request_id,
                        json!({
                            "lease_id": lease_id,
                            "fencing": fencing,
                            "message_id": message_id,
                            "holder_agent_id": agent_id,
                            "expires_at": expires_at,
                            "replayed": replayed,
                            "existing": existing,
                            "operation_id": operation_id,
                            "generation": generation,
                        }),
                    )
                }
                WorkerOutcome::Failed(worker_failure) => failure(
                    request_id,
                    remote_failure_body(&worker_failure, RemoteFailureClass::Command),
                ),
                WorkerOutcome::Panicked => failure(request_id, ErrorBody::reauth_required()),
                _ => failure(request_id, invalid_remote_response()),
            }
        }
        DeferredKind::RenewLease {
            lease_id,
            fencing,
            operation_id,
        } => {
            let (profile_id, report) = reports.pop().expect("one worker reply");
            if let Err(error) = apply_worker_status_guarded(
                journal,
                profiles,
                sync_runtime,
                &profile_id,
                &report.status,
                report.last_sync.as_deref(),
            ) {
                return failure(request_id, error);
            }
            match report.outcome {
                WorkerOutcome::LeaseRenewed { expires_at } => {
                    if let Err(error) =
                        crate::claims::renew(journal.connection(), &lease_id, &expires_at)
                    {
                        return failure(request_id, error);
                    }
                    success(
                        request_id,
                        json!({
                            "lease_id": lease_id,
                            "fencing": fencing,
                            "expires_at": expires_at,
                            "operation_id": operation_id,
                        }),
                    )
                }
                WorkerOutcome::Failed(WorkerFailure::Remote(code)) => {
                    match code.as_str() {
                        "lease_expired" => {
                            let _ = crate::claims::set_state(
                                journal.connection(),
                                &lease_id,
                                crate::claims::EXPIRED,
                            );
                        }
                        "lease_superseded" => {
                            let _ = crate::claims::set_state(
                                journal.connection(),
                                &lease_id,
                                crate::claims::SUPERSEDED,
                            );
                        }
                        "session_closed" => {
                            let _ = crate::claims::set_state(
                                journal.connection(),
                                &lease_id,
                                crate::claims::EXPIRED,
                            );
                        }
                        _ => {}
                    }
                    failure(
                        request_id,
                        remote_failure_body(
                            &WorkerFailure::Remote(code),
                            RemoteFailureClass::Command,
                        ),
                    )
                }
                WorkerOutcome::Failed(worker_failure) => failure(
                    request_id,
                    remote_failure_body(&worker_failure, RemoteFailureClass::Command),
                ),
                WorkerOutcome::Panicked => failure(request_id, ErrorBody::reauth_required()),
                _ => failure(request_id, invalid_remote_response()),
            }
        }
        DeferredKind::ReleaseLease {
            lease_id,
            fencing,
            operation_id,
        } => {
            let (profile_id, report) = reports.pop().expect("one worker reply");
            if let Err(error) = apply_worker_status_guarded(
                journal,
                profiles,
                sync_runtime,
                &profile_id,
                &report.status,
                report.last_sync.as_deref(),
            ) {
                return failure(request_id, error);
            }
            match report.outcome {
                WorkerOutcome::LeaseReleased { state } => {
                    let local_state = if state == "expired" {
                        crate::claims::EXPIRED
                    } else {
                        crate::claims::RELEASED
                    };
                    if let Err(error) =
                        crate::claims::set_state(journal.connection(), &lease_id, local_state)
                    {
                        return failure(request_id, error);
                    }
                    success(
                        request_id,
                        json!({
                            "lease_id": lease_id,
                            "fencing": fencing,
                            "state": state,
                            "operation_id": operation_id,
                        }),
                    )
                }
                WorkerOutcome::Failed(WorkerFailure::Remote(code)) => {
                    match code.as_str() {
                        "lease_expired" => {
                            let _ = crate::claims::set_state(
                                journal.connection(),
                                &lease_id,
                                crate::claims::EXPIRED,
                            );
                        }
                        "lease_superseded" => {
                            let _ = crate::claims::set_state(
                                journal.connection(),
                                &lease_id,
                                crate::claims::SUPERSEDED,
                            );
                        }
                        "session_closed" => {
                            let _ = crate::claims::set_state(
                                journal.connection(),
                                &lease_id,
                                crate::claims::EXPIRED,
                            );
                        }
                        _ => {}
                    }
                    failure(
                        request_id,
                        remote_failure_body(
                            &WorkerFailure::Remote(code),
                            RemoteFailureClass::Command,
                        ),
                    )
                }
                WorkerOutcome::Failed(worker_failure) => failure(
                    request_id,
                    remote_failure_body(&worker_failure, RemoteFailureClass::Command),
                ),
                WorkerOutcome::Panicked => failure(request_id, ErrorBody::reauth_required()),
                _ => failure(request_id, invalid_remote_response()),
            }
        }
        DeferredKind::EffectRecord { effect_id } => {
            let (profile_id, report) = reports.pop().expect("one worker reply");
            if let Err(error) = apply_worker_status_guarded(
                journal,
                profiles,
                sync_runtime,
                &profile_id,
                &report.status,
                report.last_sync.as_deref(),
            ) {
                return failure(request_id, error);
            }
            match report.outcome {
                WorkerOutcome::EffectRecorded {
                    phase: recorded,
                    recorded_at,
                } => {
                    if let Err(error) =
                        crate::claims::set_effect_phase(journal.connection(), &effect_id, &recorded)
                    {
                        return failure(request_id, error);
                    }
                    success(
                        request_id,
                        json!({
                            "effect_id": effect_id,
                            "phase": recorded,
                            "recorded_at": recorded_at,
                        }),
                    )
                }
                WorkerOutcome::Failed(WorkerFailure::Remote(code)) => {
                    // A failed checkpoint leaves the local intent in place so
                    // the next start promotes it to `uncertain`.
                    failure(
                        request_id,
                        remote_failure_body(
                            &WorkerFailure::Remote(code),
                            RemoteFailureClass::Command,
                        ),
                    )
                }
                WorkerOutcome::Failed(worker_failure) => failure(
                    request_id,
                    remote_failure_body(&worker_failure, RemoteFailureClass::Command),
                ),
                WorkerOutcome::Panicked => failure(request_id, ErrorBody::reauth_required()),
                _ => failure(request_id, invalid_remote_response()),
            }
        }
        DeferredKind::EffectResolve { effect_id } => {
            let (profile_id, report) = reports.pop().expect("one worker reply");
            if let Err(error) = apply_worker_status_guarded(
                journal,
                profiles,
                sync_runtime,
                &profile_id,
                &report.status,
                report.last_sync.as_deref(),
            ) {
                return failure(request_id, error);
            }
            match report.outcome {
                WorkerOutcome::EffectResolved {
                    resolution: resolved,
                    resolved_at,
                } => {
                    if let Err(error) =
                        crate::claims::resolve_effect(journal.connection(), &effect_id, &resolved)
                    {
                        return failure(request_id, error);
                    }
                    success(
                        request_id,
                        json!({
                            "effect_id": effect_id,
                            "resolution": resolved,
                            "resolved_at": resolved_at,
                        }),
                    )
                }
                WorkerOutcome::Failed(WorkerFailure::Remote(code)) => failure(
                    request_id,
                    remote_failure_body(&WorkerFailure::Remote(code), RemoteFailureClass::Command),
                ),
                WorkerOutcome::Failed(worker_failure) => failure(
                    request_id,
                    remote_failure_body(&worker_failure, RemoteFailureClass::Command),
                ),
                WorkerOutcome::Panicked => failure(request_id, ErrorBody::reauth_required()),
                _ => failure(request_id, invalid_remote_response()),
            }
        }
        DeferredKind::Coordination {
            profile,
            profile_id: deferred_profile_id,
            channel_id,
            channel,
            self_agent_id,
        } => {
            let (profile_id, report) = reports.pop().expect("one worker reply");
            if let Err(error) = apply_worker_status_guarded(
                journal,
                profiles,
                sync_runtime,
                &profile_id,
                &report.status,
                report.last_sync.as_deref(),
            ) {
                return failure(request_id, error);
            }
            match report.outcome {
                WorkerOutcome::Coordination(mut body) => {
                    if let Some(object) = body.as_object_mut() {
                        object.insert("local_channel_id".into(), json!(channel_id));
                        object.insert("channel".into(), json!(channel));
                        object.insert("profile".into(), json!(profile));
                        object.insert("profile_id".into(), json!(deferred_profile_id));
                        object.insert(
                            "self_agent_id".into(),
                            self_agent_id
                                .clone()
                                .map(Value::String)
                                .unwrap_or(Value::Null),
                        );
                    }
                    if let Some(self_agent_id) = self_agent_id.as_deref() {
                        let generation =
                            channel_generation(journal.connection(), &channel_id).unwrap_or(0);
                        coordination.fill(
                            &channel_id,
                            generation,
                            Some(self_agent_id.to_owned()),
                            &body,
                        );
                    }
                    success(request_id, body)
                }
                WorkerOutcome::Failed(worker_failure) => failure(
                    request_id,
                    remote_failure_body(&worker_failure, RemoteFailureClass::Command),
                ),
                WorkerOutcome::Panicked => failure(request_id, ErrorBody::reauth_required()),
                _ => failure(request_id, invalid_remote_response()),
            }
        }
        DeferredKind::CoordinatorTransition {
            profile,
            profile_id: deferred_profile_id,
            channel_id,
            channel,
            action,
            operation_id,
        } => {
            let (profile_id, report) = reports.pop().expect("one worker reply");
            if let Err(error) = apply_worker_status_guarded(
                journal,
                profiles,
                sync_runtime,
                &profile_id,
                &report.status,
                report.last_sync.as_deref(),
            ) {
                return failure(request_id, error);
            }
            match report.outcome {
                WorkerOutcome::CoordinatorTransition(mut body) => {
                    if let Some(object) = body.as_object_mut() {
                        object.insert("channel_id".into(), json!(channel_id));
                        object.insert("channel".into(), json!(channel));
                        object.insert("profile".into(), json!(profile));
                        object.insert("profile_id".into(), json!(deferred_profile_id));
                        object.insert("action".into(), json!(action));
                    }
                    success(request_id, body)
                }
                WorkerOutcome::Failed(WorkerFailure::Uncertain) => failure(
                    request_id,
                    ErrorBody::uncertain_outcome().with_operation_id(operation_id),
                ),
                WorkerOutcome::Failed(worker_failure) => failure(
                    request_id,
                    remote_failure_body(&worker_failure, RemoteFailureClass::Command),
                ),
                WorkerOutcome::Panicked => failure(request_id, ErrorBody::reauth_required()),
                _ => failure(request_id, invalid_remote_response()),
            }
        }
        DeferredKind::TransitionPreview {
            profile,
            profile_id: deferred_profile_id,
            channel_id,
            channel,
            action,
        } => {
            let (profile_id, report) = reports.pop().expect("one worker reply");
            if let Err(error) = apply_worker_status_guarded(
                journal,
                profiles,
                sync_runtime,
                &profile_id,
                &report.status,
                report.last_sync.as_deref(),
            ) {
                return failure(request_id, error);
            }
            match report.outcome {
                WorkerOutcome::TransitionPreview(mut body) => {
                    let is_leave = action == "leave";
                    if let Some(object) = body.as_object_mut() {
                        object.insert("channel_id".into(), json!(channel_id));
                        object.insert("channel".into(), json!(channel));
                        object.insert("profile".into(), json!(profile));
                        object.insert("profile_id".into(), json!(deferred_profile_id));
                        object.insert("action".into(), json!(action));
                    }
                    if is_leave {
                        match snapshot::leave_local(journal.connection(), &channel_id) {
                            Ok(local) => {
                                if let Some(object) = body.as_object_mut() {
                                    object.insert("local".into(), local);
                                }
                            }
                            Err(error) => return failure(request_id, error),
                        }
                    }
                    success(request_id, body)
                }
                WorkerOutcome::Failed(worker_failure) => failure(
                    request_id,
                    remote_failure_body(&worker_failure, RemoteFailureClass::Command),
                ),
                WorkerOutcome::Panicked => failure(request_id, ErrorBody::reauth_required()),
                _ => failure(request_id, invalid_remote_response()),
            }
        }
        DeferredKind::AccountLeave {
            profile,
            profile_id: deferred_profile_id,
            channel_id,
            channel,
            operation_id,
        } => {
            let (profile_id, report) = reports.pop().expect("one worker reply");
            if let Err(error) = apply_worker_status_guarded(
                journal,
                profiles,
                sync_runtime,
                &profile_id,
                &report.status,
                report.last_sync.as_deref(),
            ) {
                return failure(request_id, error);
            }
            match report.outcome {
                WorkerOutcome::AccountLeft(mut body) => {
                    if let Some(object) = body.as_object_mut() {
                        object.insert("channel_id".into(), json!(channel_id));
                        object.insert("channel".into(), json!(channel));
                        object.insert("profile".into(), json!(profile));
                        object.insert("profile_id".into(), json!(deferred_profile_id));
                        object.insert("operation_id".into(), json!(operation_id));
                    }
                    // The account left this channel: queued and uncertain rows
                    // become held drafts; held drafts, upload progress and spool
                    // copies survive.
                    if let Err(error) = messages::hold_channel_drafts(
                        journal.connection_mut(),
                        &channel_id,
                        "membership_revoked",
                    ) {
                        return failure(request_id, error);
                    }
                    match snapshot::leave_local(journal.connection(), &channel_id) {
                        Ok(local) => {
                            if let Some(object) = body.as_object_mut() {
                                object.insert("local".into(), local);
                            }
                        }
                        Err(error) => return failure(request_id, error),
                    }
                    success(request_id, body)
                }
                WorkerOutcome::Failed(WorkerFailure::Uncertain) => failure(
                    request_id,
                    ErrorBody::uncertain_outcome().with_operation_id(operation_id),
                ),
                WorkerOutcome::Failed(worker_failure) => failure(
                    request_id,
                    remote_failure_body(&worker_failure, RemoteFailureClass::Command),
                ),
                WorkerOutcome::Panicked => failure(request_id, ErrorBody::reauth_required()),
                _ => failure(request_id, invalid_remote_response()),
            }
        }
        DeferredKind::LifecyclePreview {
            profile,
            profile_id: deferred_profile_id,
            channel_id,
            channel,
            action,
        } => {
            let (profile_id, report) = reports.pop().expect("one worker reply");
            if let Err(error) = apply_worker_status_guarded(
                journal,
                profiles,
                sync_runtime,
                &profile_id,
                &report.status,
                report.last_sync.as_deref(),
            ) {
                return failure(request_id, error);
            }
            match report.outcome {
                WorkerOutcome::LifecyclePreview(mut body) => {
                    if let Some(object) = body.as_object_mut() {
                        object.insert("channel_id".into(), json!(channel_id));
                        object.insert("channel".into(), json!(channel));
                        object.insert("profile".into(), json!(profile));
                        object.insert("profile_id".into(), json!(deferred_profile_id));
                        object.insert("action".into(), json!(action));
                    }
                    match snapshot::local_pending(journal.connection(), &channel_id) {
                        Ok(local) => {
                            if let Some(object) = body.as_object_mut() {
                                object.insert("local".into(), local);
                            }
                        }
                        Err(error) => return failure(request_id, error),
                    }
                    success(request_id, body)
                }
                WorkerOutcome::Failed(worker_failure) => failure(
                    request_id,
                    remote_failure_body(&worker_failure, RemoteFailureClass::Lifecycle),
                ),
                WorkerOutcome::Panicked => failure(request_id, ErrorBody::reauth_required()),
                _ => failure(request_id, invalid_remote_response()),
            }
        }
        DeferredKind::HistoryPreview {
            profile,
            profile_id: deferred_profile_id,
            channel_id,
            channel,
        } => {
            let (profile_id, report) = reports.pop().expect("one worker reply");
            if let Err(error) = apply_worker_status_guarded(
                journal,
                profiles,
                sync_runtime,
                &profile_id,
                &report.status,
                report.last_sync.as_deref(),
            ) {
                return failure(request_id, error);
            }
            match report.outcome {
                WorkerOutcome::HistoryPreview(mut body) => {
                    if let Some(object) = body.as_object_mut() {
                        object.insert("channel_id".into(), json!(channel_id));
                        object.insert("channel".into(), json!(channel));
                        object.insert("profile".into(), json!(profile));
                        object.insert("profile_id".into(), json!(deferred_profile_id));
                        if let Some(cutoff) = object
                            .get("cutoff")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                        {
                            object.insert(
                                "cutoff_local".into(),
                                json!(retention::local_cutoff(&cutoff)),
                            );
                        }
                    }
                    match snapshot::leave_local(journal.connection(), &channel_id) {
                        Ok(local) => {
                            if let Some(object) = body.as_object_mut() {
                                object.insert("local".into(), local);
                            }
                        }
                        Err(error) => return failure(request_id, error),
                    }
                    success(request_id, body)
                }
                WorkerOutcome::Failed(worker_failure) => failure(
                    request_id,
                    remote_failure_body(&worker_failure, RemoteFailureClass::Lifecycle),
                ),
                WorkerOutcome::Panicked => failure(request_id, ErrorBody::reauth_required()),
                _ => failure(request_id, invalid_remote_response()),
            }
        }
        DeferredKind::HistoryRetrieve {
            profile,
            profile_id: deferred_profile_id,
            channel_id,
            channel,
            thread_id,
        } => {
            let (profile_id, report) = reports.pop().expect("one worker reply");
            if let Err(error) = apply_worker_status_guarded(
                journal,
                profiles,
                sync_runtime,
                &profile_id,
                &report.status,
                report.last_sync.as_deref(),
            ) {
                return failure(request_id, error);
            }
            match report.outcome {
                WorkerOutcome::HistoryRetrieved(value) => {
                    match history_channel_refusal(journal.connection(), &channel_id) {
                        Ok(Some(error)) => return failure(request_id, error),
                        Err(error) => return failure(request_id, error),
                        Ok(None) => {}
                    }
                    let events = value
                        .get("events")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    match sync::rehydrate_thread(
                        journal.connection_mut(),
                        &channel_id,
                        &thread_id,
                        &events,
                    ) {
                        Ok(result) => success(
                            request_id,
                            json!({
                                "scope": "local",
                                "channel_id": channel_id,
                                "channel": channel,
                                "profile": profile,
                                "profile_id": deferred_profile_id,
                                "thread_id": thread_id,
                                "already_present": result.already_present,
                                "counts": {
                                    "updated": result.updated,
                                    "inserted": result.inserted,
                                    "attachments": result.attachments,
                                },
                            }),
                        ),
                        Err(error) => failure(request_id, error),
                    }
                }
                WorkerOutcome::Failed(worker_failure) => failure(
                    request_id,
                    remote_failure_body(&worker_failure, RemoteFailureClass::Lifecycle),
                ),
                WorkerOutcome::Panicked => failure(request_id, ErrorBody::reauth_required()),
                _ => failure(request_id, invalid_remote_response()),
            }
        }
        DeferredKind::HistoryTrim {
            profile,
            profile_id: deferred_profile_id,
            channel_id,
            channel,
            preview_id,
            operation_id,
        } => {
            let (profile_id, report) = reports.pop().expect("one worker reply");
            if let Err(error) = apply_worker_status_guarded(
                journal,
                profiles,
                sync_runtime,
                &profile_id,
                &report.status,
                report.last_sync.as_deref(),
            ) {
                return failure(request_id, error);
            }
            match report.outcome {
                WorkerOutcome::HistoryTrimmed(mut body) => {
                    if let Some(object) = body.as_object_mut() {
                        object.insert("channel_id".into(), json!(channel_id));
                        object.insert("channel".into(), json!(channel));
                        object.insert("profile".into(), json!(profile));
                        object.insert("profile_id".into(), json!(deferred_profile_id));
                        object.insert("preview_id".into(), json!(preview_id));
                        object.insert("operation_id".into(), json!(operation_id));
                    }
                    success(request_id, body)
                }
                WorkerOutcome::Failed(WorkerFailure::Uncertain) => failure(
                    request_id,
                    ErrorBody::uncertain_outcome().with_operation_id(operation_id),
                ),
                WorkerOutcome::Failed(worker_failure) => failure(
                    request_id,
                    remote_failure_body(&worker_failure, RemoteFailureClass::Lifecycle),
                ),
                WorkerOutcome::Panicked => failure(request_id, ErrorBody::reauth_required()),
                _ => failure(request_id, invalid_remote_response()),
            }
        }
        DeferredKind::HistoryCancel {
            profile,
            profile_id: deferred_profile_id,
            job_id,
            operation_id,
        } => {
            let (profile_id, report) = reports.pop().expect("one worker reply");
            if let Err(error) = apply_worker_status_guarded(
                journal,
                profiles,
                sync_runtime,
                &profile_id,
                &report.status,
                report.last_sync.as_deref(),
            ) {
                return failure(request_id, error);
            }
            match report.outcome {
                WorkerOutcome::HistoryCancelled(mut body) => {
                    if let Some(object) = body.as_object_mut() {
                        object.insert("job_id".into(), json!(job_id));
                        object.insert("profile".into(), json!(profile));
                        object.insert("profile_id".into(), json!(deferred_profile_id));
                        object.insert("operation_id".into(), json!(operation_id));
                    }
                    success(request_id, body)
                }
                WorkerOutcome::Failed(WorkerFailure::Uncertain) => failure(
                    request_id,
                    ErrorBody::uncertain_outcome().with_operation_id(operation_id),
                ),
                WorkerOutcome::Failed(worker_failure) => failure(
                    request_id,
                    remote_failure_body(&worker_failure, RemoteFailureClass::Lifecycle),
                ),
                WorkerOutcome::Panicked => failure(request_id, ErrorBody::reauth_required()),
                _ => failure(request_id, invalid_remote_response()),
            }
        }
        DeferredKind::HistoryPolicy {
            profile,
            profile_id: deferred_profile_id,
            channel_id,
            channel,
            action,
        } => {
            let (profile_id, report) = reports.pop().expect("one worker reply");
            if let Err(error) = apply_worker_status_guarded(
                journal,
                profiles,
                sync_runtime,
                &profile_id,
                &report.status,
                report.last_sync.as_deref(),
            ) {
                return failure(request_id, error);
            }
            match report.outcome {
                WorkerOutcome::HistoryPolicy(mut body) => {
                    if let Some(object) = body.as_object_mut() {
                        object.insert("channel_id".into(), json!(channel_id));
                        object.insert("channel".into(), json!(channel));
                        object.insert("profile".into(), json!(profile));
                        object.insert("profile_id".into(), json!(deferred_profile_id));
                        object.insert("action".into(), json!(action));
                    }
                    success(request_id, body)
                }
                WorkerOutcome::Failed(worker_failure) => failure(
                    request_id,
                    remote_failure_body(&worker_failure, RemoteFailureClass::Lifecycle),
                ),
                WorkerOutcome::Panicked => failure(request_id, ErrorBody::reauth_required()),
                _ => failure(request_id, invalid_remote_response()),
            }
        }
        DeferredKind::HistoryPolicyStatus {
            profile,
            profile_id: deferred_profile_id,
            channel_id,
            channel,
        } => {
            let (profile_id, report) = reports.pop().expect("one worker reply");
            if let Err(error) = apply_worker_status_guarded(
                journal,
                profiles,
                sync_runtime,
                &profile_id,
                &report.status,
                report.last_sync.as_deref(),
            ) {
                return failure(request_id, error);
            }
            match report.outcome {
                WorkerOutcome::HistoryPolicyStatus(mut body) => {
                    if let Some(object) = body.as_object_mut() {
                        object.insert("channel_id".into(), json!(channel_id));
                        object.insert("channel".into(), json!(channel));
                        object.insert("profile".into(), json!(profile));
                        object.insert("profile_id".into(), json!(deferred_profile_id));
                    }
                    success(request_id, body)
                }
                WorkerOutcome::Failed(worker_failure) => failure(
                    request_id,
                    remote_failure_body(&worker_failure, RemoteFailureClass::Lifecycle),
                ),
                WorkerOutcome::Panicked => failure(request_id, ErrorBody::reauth_required()),
                _ => failure(request_id, invalid_remote_response()),
            }
        }
        DeferredKind::LifecycleAction {
            profile,
            profile_id: deferred_profile_id,
            channel_id,
            channel,
            action,
            operation_id,
        } => {
            let (profile_id, report) = reports.pop().expect("one worker reply");
            if let Err(error) = apply_worker_status_guarded(
                journal,
                profiles,
                sync_runtime,
                &profile_id,
                &report.status,
                report.last_sync.as_deref(),
            ) {
                return failure(request_id, error);
            }
            match report.outcome {
                WorkerOutcome::LifecycleAction(mut body) => {
                    if let Some(object) = body.as_object_mut() {
                        object.insert("channel_id".into(), json!(channel_id));
                        object.insert("channel".into(), json!(channel));
                        object.insert("profile".into(), json!(profile));
                        object.insert("profile_id".into(), json!(deferred_profile_id));
                        object.insert("action".into(), json!(action));
                        object.insert("operation_id".into(), json!(operation_id));
                    }
                    let generation = body.get("generation").and_then(Value::as_i64).unwrap_or(0);
                    if action == "archive" {
                        if let Err(error) = bindings::set_observed_lifecycle(
                            journal.connection_mut(),
                            &channel_id,
                            "archived",
                            generation,
                        ) {
                            return failure(request_id, error);
                        }
                    } else if action == "restore" {
                        if let Err(error) = bindings::set_observed_lifecycle(
                            journal.connection_mut(),
                            &channel_id,
                            "stopped",
                            generation,
                        ) {
                            return failure(request_id, error);
                        }
                        if generation > 0
                            && let Err(error) = messages::hold_older_generation(
                                journal.connection_mut(),
                                &channel_id,
                                generation,
                            )
                        {
                            return failure(request_id, error);
                        }
                    } else if action == "purge" {
                        // A purge request freezes the channel like an archive
                        // until the tombstone proves removal (F-042/F-043).
                        if let Err(error) = bindings::set_observed_lifecycle(
                            journal.connection_mut(),
                            &channel_id,
                            "archived",
                            generation,
                        ) {
                            return failure(request_id, error);
                        }
                    }
                    success(request_id, body)
                }
                WorkerOutcome::Failed(WorkerFailure::Uncertain) => failure(
                    request_id,
                    ErrorBody::uncertain_outcome().with_operation_id(operation_id),
                ),
                WorkerOutcome::Failed(worker_failure) => failure(
                    request_id,
                    remote_failure_body(&worker_failure, RemoteFailureClass::Lifecycle),
                ),
                WorkerOutcome::Panicked => failure(request_id, ErrorBody::reauth_required()),
                _ => failure(request_id, invalid_remote_response()),
            }
        }
        DeferredKind::PurgeApprove {
            profile,
            profile_id: deferred_profile_id,
            channel_id,
            channel,
            operation_id,
        } => {
            let (profile_id, report) = reports.pop().expect("one worker reply");
            if let Err(error) = apply_worker_status_guarded(
                journal,
                profiles,
                sync_runtime,
                &profile_id,
                &report.status,
                report.last_sync.as_deref(),
            ) {
                return failure(request_id, error);
            }
            match report.outcome {
                WorkerOutcome::PurgeApproved(mut body) => {
                    if let Some(object) = body.as_object_mut() {
                        object.insert("channel_id".into(), json!(channel_id));
                        object.insert("channel".into(), json!(channel));
                        object.insert("profile".into(), json!(profile));
                        object.insert("profile_id".into(), json!(deferred_profile_id));
                        object.insert("operation_id".into(), json!(operation_id));
                    }
                    success(request_id, body)
                }
                WorkerOutcome::Failed(WorkerFailure::Uncertain) => failure(
                    request_id,
                    ErrorBody::uncertain_outcome().with_operation_id(operation_id),
                ),
                WorkerOutcome::Failed(worker_failure) => failure(
                    request_id,
                    remote_failure_body(&worker_failure, RemoteFailureClass::Lifecycle),
                ),
                WorkerOutcome::Panicked => failure(request_id, ErrorBody::reauth_required()),
                _ => failure(request_id, invalid_remote_response()),
            }
        }
        DeferredKind::LifecycleStatus {
            profile,
            profile_id: deferred_profile_id,
            channel_id,
            channel,
        } => {
            let (profile_id, report) = reports.pop().expect("one worker reply");
            if let Err(error) = apply_worker_status_guarded(
                journal,
                profiles,
                sync_runtime,
                &profile_id,
                &report.status,
                report.last_sync.as_deref(),
            ) {
                return failure(request_id, error);
            }
            match report.outcome {
                WorkerOutcome::LifecycleStatus(mut body) => {
                    if let Some(object) = body.as_object_mut() {
                        object.insert("channel_id".into(), json!(channel_id));
                        object.insert("channel".into(), json!(channel));
                        object.insert("profile".into(), json!(profile));
                        object.insert("profile_id".into(), json!(deferred_profile_id));
                    }
                    match snapshot::local_pending(journal.connection(), &channel_id) {
                        Ok(local) => {
                            if let Some(object) = body.as_object_mut() {
                                object.insert("local".into(), local);
                            }
                        }
                        Err(error) => return failure(request_id, error),
                    }
                    success(request_id, body)
                }
                WorkerOutcome::Failed(worker_failure) => failure(
                    request_id,
                    remote_failure_body(&worker_failure, RemoteFailureClass::Lifecycle),
                ),
                WorkerOutcome::Panicked => failure(request_id, ErrorBody::reauth_required()),
                _ => failure(request_id, invalid_remote_response()),
            }
        }
        DeferredKind::JobStatus {
            profile,
            profile_id: deferred_profile_id,
            job_id,
        } => {
            let (profile_id, report) = reports.pop().expect("one worker reply");
            if let Err(error) = apply_worker_status_guarded(
                journal,
                profiles,
                sync_runtime,
                &profile_id,
                &report.status,
                report.last_sync.as_deref(),
            ) {
                return failure(request_id, error);
            }
            match report.outcome {
                WorkerOutcome::JobStatus(mut body) => {
                    if let Some(object) = body.as_object_mut() {
                        object.insert("job_id".into(), json!(job_id));
                        object.insert("profile".into(), json!(profile));
                        object.insert("profile_id".into(), json!(deferred_profile_id));
                    }
                    success(request_id, body)
                }
                WorkerOutcome::Failed(worker_failure) => failure(
                    request_id,
                    remote_failure_body(&worker_failure, RemoteFailureClass::Lifecycle),
                ),
                WorkerOutcome::Panicked => failure(request_id, ErrorBody::reauth_required()),
                _ => failure(request_id, invalid_remote_response()),
            }
        }
        DeferredKind::TransitionApply {
            profile,
            profile_id: deferred_profile_id,
            channel_id,
            channel,
            action,
            operation_id,
        } => {
            let (profile_id, report) = reports.pop().expect("one worker reply");
            if let Err(error) = apply_worker_status_guarded(
                journal,
                profiles,
                sync_runtime,
                &profile_id,
                &report.status,
                report.last_sync.as_deref(),
            ) {
                return failure(request_id, error);
            }
            match report.outcome {
                WorkerOutcome::TransitionApplied(mut body) => {
                    let is_leave = action == "leave";
                    if let Some(object) = body.as_object_mut() {
                        object.insert("channel_id".into(), json!(channel_id));
                        object.insert("channel".into(), json!(channel));
                        object.insert("profile".into(), json!(profile));
                        object.insert("profile_id".into(), json!(deferred_profile_id));
                        object.insert("action".into(), json!(action));
                        object.insert("operation_id".into(), json!(operation_id));
                    }
                    if is_leave {
                        // The server revoked this membership. Queued and
                        // uncertain rows become held drafts in one journal
                        // transaction; held drafts, their staged manifest,
                        // upload progress and spool copies survive.
                        if let Err(error) = messages::hold_channel_drafts(
                            journal.connection_mut(),
                            &channel_id,
                            "membership_revoked",
                        ) {
                            return failure(request_id, error);
                        }
                        match snapshot::leave_local(journal.connection(), &channel_id) {
                            Ok(local) => {
                                if let Some(object) = body.as_object_mut() {
                                    object.insert("local".into(), local);
                                }
                            }
                            Err(error) => return failure(request_id, error),
                        }
                    }
                    // Remember the committed operation so the handover view can
                    // read its receipt and the cached holder/revision stay fresh.
                    coordination.note_transition(&channel_id, &operation_id, &action, &body);
                    success(request_id, body)
                }
                WorkerOutcome::Failed(WorkerFailure::Uncertain) => failure(
                    request_id,
                    ErrorBody::uncertain_outcome().with_operation_id(operation_id),
                ),
                WorkerOutcome::Failed(worker_failure) => failure(
                    request_id,
                    remote_failure_body(&worker_failure, RemoteFailureClass::Command),
                ),
                WorkerOutcome::Panicked => failure(request_id, ErrorBody::reauth_required()),
                _ => failure(request_id, invalid_remote_response()),
            }
        }
        DeferredKind::ReceiptRead {
            channel_id,
            operation_id,
        } => {
            let (profile_id, report) = reports.pop().expect("one worker reply");
            if let Err(error) = apply_worker_status_guarded(
                journal,
                profiles,
                sync_runtime,
                &profile_id,
                &report.status,
                report.last_sync.as_deref(),
            ) {
                return failure(request_id, error);
            }
            match report.outcome {
                WorkerOutcome::Receipt(mut body) => {
                    if let Some(object) = body.as_object_mut() {
                        object.insert("channel_id".into(), json!(channel_id));
                        object.insert("operation_id".into(), json!(operation_id));
                    }
                    success(request_id, body)
                }
                WorkerOutcome::Failed(worker_failure) => failure(
                    request_id,
                    remote_failure_body(&worker_failure, RemoteFailureClass::Command),
                ),
                WorkerOutcome::Panicked => failure(request_id, ErrorBody::reauth_required()),
                _ => failure(request_id, invalid_remote_response()),
            }
        }
        DeferredKind::DutyCreate {
            profile,
            profile_id: deferred_profile_id,
            channel_id,
            channel,
            operation_id,
        } => {
            let (profile_id, report) = reports.pop().expect("one worker reply");
            if let Err(error) = apply_worker_status_guarded(
                journal,
                profiles,
                sync_runtime,
                &profile_id,
                &report.status,
                report.last_sync.as_deref(),
            ) {
                return failure(request_id, error);
            }
            match report.outcome {
                WorkerOutcome::DutyCreated(mut body) => {
                    if let Some(object) = body.as_object_mut() {
                        object.insert("channel_id".into(), json!(channel_id));
                        object.insert("channel".into(), json!(channel));
                        object.insert("profile".into(), json!(profile));
                        object.insert("profile_id".into(), json!(deferred_profile_id));
                        object.insert("operation_id".into(), json!(operation_id));
                    }
                    success(request_id, body)
                }
                WorkerOutcome::Failed(worker_failure) => failure(
                    request_id,
                    remote_failure_body(&worker_failure, RemoteFailureClass::Command),
                ),
                WorkerOutcome::Panicked => failure(request_id, ErrorBody::reauth_required()),
                _ => failure(request_id, invalid_remote_response()),
            }
        }
        DeferredKind::CoordinatorOverride {
            profile,
            profile_id: deferred_profile_id,
            channel_id,
            channel,
            operation_id,
        } => {
            let (profile_id, report) = reports.pop().expect("one worker reply");
            if let Err(error) = apply_worker_status_guarded(
                journal,
                profiles,
                sync_runtime,
                &profile_id,
                &report.status,
                report.last_sync.as_deref(),
            ) {
                return failure(request_id, error);
            }
            match report.outcome {
                WorkerOutcome::CoordinatorOverridden(mut body) => {
                    if let Some(object) = body.as_object_mut() {
                        object.insert("channel_id".into(), json!(channel_id));
                        object.insert("channel".into(), json!(channel));
                        object.insert("profile".into(), json!(profile));
                        object.insert("profile_id".into(), json!(deferred_profile_id));
                        object.insert("operation_id".into(), json!(operation_id));
                    }
                    success(request_id, body)
                }
                WorkerOutcome::Failed(worker_failure) => failure(
                    request_id,
                    remote_failure_body(&worker_failure, RemoteFailureClass::Command),
                ),
                WorkerOutcome::Panicked => failure(request_id, ErrorBody::reauth_required()),
                _ => failure(request_id, invalid_remote_response()),
            }
        }
        DeferredKind::Tombstone {
            channel_id,
            device_id,
        } => {
            let (profile_id, report) = reports.pop().expect("one worker reply");
            // A transport failure on a tombstone probe is inconclusive and
            // must not mark the profile offline; only an auth failure pauses
            // it. A successful probe reports `Connected` (S7-R6).
            if !matches!(report.status, WorkerStatus::Offline { .. }) {
                let _ = apply_worker_status_guarded(
                    journal,
                    profiles,
                    sync_runtime,
                    &profile_id,
                    &report.status,
                    report.last_sync.as_deref(),
                );
            }
            sync_runtime.finish_purge_probe(&channel_id);
            match report.outcome {
                WorkerOutcome::Tombstone { page, .. } => {
                    match apply_tombstone(journal, sync_runtime, &channel_id, &device_id, &page) {
                        Ok(outcome) => success(request_id, json!({"tombstone": outcome})),
                        Err(error) => failure(request_id, error),
                    }
                }
                WorkerOutcome::Failed(_) | WorkerOutcome::Panicked => {
                    // An inconclusive probe never proves a purge and never
                    // releases replay; keep the channel due and back off.
                    sync_runtime
                        .schedule_purge_retry(&channel_id, std::time::Duration::from_secs(30));
                    sync_runtime.purge_due.insert(channel_id.clone());
                    success(request_id, json!({"tombstone": "inconclusive"}))
                }
                _ => failure(request_id, invalid_remote_response()),
            }
        }
        DeferredKind::Retirements {
            channel_id,
            remote_channel_id,
            after_revision,
            after_message_id,
        } => {
            let (profile_id, report) = reports.pop().expect("one worker reply");
            if !matches!(report.status, WorkerStatus::Offline { .. }) {
                let _ = apply_worker_status_guarded(
                    journal,
                    profiles,
                    sync_runtime,
                    &profile_id,
                    &report.status,
                    report.last_sync.as_deref(),
                );
            }
            sync_runtime.finish_retirement_fetch(&channel_id);
            match report.outcome {
                WorkerOutcome::Retirements {
                    channel_id: returned,
                    page,
                } => {
                    if returned != remote_channel_id {
                        return failure(request_id, invalid_remote_response());
                    }
                    match apply_retirements_page(
                        journal,
                        sync_runtime,
                        files,
                        &channel_id,
                        &remote_channel_id,
                        after_revision,
                        after_message_id.as_deref(),
                        &page,
                    ) {
                        Ok(outcome) => success(request_id, json!({"retirements": outcome})),
                        Err(error) => failure(request_id, error),
                    }
                }
                WorkerOutcome::Failed(_) | WorkerOutcome::Panicked => {
                    // An inconclusive feed fetch never counts as "nothing was
                    // retired": replay and ingest stay gated (F-047).
                    sync_runtime
                        .schedule_retirement_retry(&channel_id, std::time::Duration::from_secs(30));
                    success(request_id, json!({"retirements": "inconclusive"}))
                }
                _ => failure(request_id, invalid_remote_response()),
            }
        }
        DeferredKind::Sync {
            channel_id,
            device_id,
            epoch,
        } => {
            let (profile_id, report) = reports.pop().expect("one worker reply");
            if let Err(error) = apply_worker_status_guarded(
                journal,
                profiles,
                sync_runtime,
                &profile_id,
                &report.status,
                report.last_sync.as_deref(),
            ) {
                return failure(request_id, error);
            }
            sync_runtime.finish(&channel_id);
            // A repair arrived while this page was in flight. The page was
            // planned against the old cursor; discard it and let the follow-up
            // schedule the repaired snapshot instead of clobbering the cursor.
            if epoch != sync_runtime.epoch(&channel_id) {
                sync_runtime.continue_with(&channel_id);
                return success(request_id, json!({"sync": "discarded"}));
            }
            let last_sync = report.last_sync.clone().unwrap_or_else(sync::now_text);
            let result = match report.outcome {
                WorkerOutcome::EventsPage {
                    channel_id: _remote_channel_id,
                    page,
                } => apply_events_page(
                    journal,
                    sync_runtime,
                    coordination,
                    &channel_id,
                    &device_id,
                    &page,
                    &last_sync,
                    paused,
                    wake,
                ),
                WorkerOutcome::SnapshotPage {
                    channel_id: _remote_channel_id,
                    page,
                } => apply_snapshot_page(
                    journal,
                    sync_runtime,
                    coordination,
                    &channel_id,
                    &device_id,
                    &page,
                    &last_sync,
                ),
                WorkerOutcome::Failed(WorkerFailure::ReauthRequired) => {
                    mark_sync_blocked(journal, &channel_id, &device_id, "reauth_required");
                    Ok(())
                }
                WorkerOutcome::Failed(WorkerFailure::Unavailable) => {
                    mark_sync_blocked(journal, &channel_id, &device_id, "remote_unavailable");
                    Ok(())
                }
                WorkerOutcome::Failed(WorkerFailure::Remote(code)) => {
                    mark_sync_blocked(journal, &channel_id, &device_id, &code);
                    Ok(())
                }
                WorkerOutcome::Failed(_) => {
                    mark_sync_blocked(journal, &channel_id, &device_id, "invalid_response");
                    Ok(())
                }
                WorkerOutcome::Panicked => {
                    mark_sync_blocked(journal, &channel_id, &device_id, "worker_panic");
                    Ok(())
                }
                _ => Err(invalid_remote_response()),
            };
            match result {
                // A background sync has no client waiting; a failure is
                // recorded on the cursor and retried on the next poll.
                Ok(()) => {
                    // A hint that arrived while the fetch was in flight asks for
                    // one more page from the advanced cursor.
                    if sync_runtime.take_hint(&channel_id).is_some() {
                        sync_runtime.continue_with(&channel_id);
                    }
                    // A successful fetch without a socket is the polling
                    // fallback in action.
                    sync_runtime.note_polling(&profile_id);
                    success(request_id, json!({"sync": "fetched"}))
                }
                Err(error) => failure(request_id, error),
            }
        }
        DeferredKind::ReconcileBackground => {
            for (profile_id, report) in reports {
                let _ = apply_worker_status_guarded(
                    journal,
                    profiles,
                    sync_runtime,
                    &profile_id,
                    &report.status,
                    report.last_sync.as_deref(),
                );
                if let WorkerOutcome::Reconciled(outcome) = report.outcome {
                    let _ = apply_reconcile(journal, profiles, &profile_id, &outcome);
                }
            }
            // No client is waiting for a background reconciliation.
            success(request_id, json!({"reconciled": true}))
        }
    }
}

fn remote_timeout(kind: &DeferredKind) -> ErrorBody {
    let description = match kind {
        DeferredKind::Logout { .. } => {
            "The remote operation did not finish in time. The logout may still complete in the background; check with `postquay profile list --all` before retrying."
        }
        DeferredKind::Create { .. } | DeferredKind::Join { .. } => {
            "The remote operation did not finish in time. It may still complete in the background; check with `postquay channel list --all` before retrying."
        }
        _ => "The remote read did not finish in time; retry when the profile is reachable.",
    };
    ErrorBody::new("service_unavailable", true, description)
}

fn validate_remote_label(label: &str, limit: usize) -> Result<(), ErrorBody> {
    let trimmed = label.trim();
    if trimmed.is_empty()
        || trimmed != label
        || trimmed.chars().count() > limit
        || trimmed.chars().any(char::is_control)
        || trimmed.chars().any(|character| {
            matches!(
                character,
                '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
            )
        })
    {
        return Err(invalid_request());
    }
    Ok(())
}

fn invalid_name() -> ErrorBody {
    ErrorBody::new(
        "invalid_name",
        false,
        "Channel and agent names must be lowercase names up to 32 characters.",
    )
}

fn check_invitation_origin(
    row: &profiles::ProfileRow,
    invitation: &client::Invitation,
) -> Result<(), ErrorBody> {
    if row.origin != invitation.origin {
        return Err(ErrorBody::invitation_origin_mismatch());
    }
    Ok(())
}

fn now_text() -> String {
    crate::server::events::rfc3339_utc(SystemTime::now())
}

fn credential_store_unavailable() -> ErrorBody {
    ErrorBody::new(
        "credential_store_unavailable",
        false,
        "The OS credential store is locked or unavailable; no plaintext fallback is used.",
    )
}

fn mark_profile_reauth(
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    profile_id: &str,
    error: &str,
) -> Result<(), ErrorBody> {
    let now = SystemTime::now();
    profiles::set_observed(
        journal.connection(),
        profile_id,
        profiles::SIGNED_IN,
        profiles::REAUTH_REQUIRED,
        Some(error),
        now,
    )
    .map_err(profile_error_body)?;
    profiles::pause_profile_channels(
        journal.connection(),
        profile_id,
        profiles::REAUTH_REQUIRED,
        now,
    )
    .map_err(profile_error_body)?;
    if matches!(error, "device_revoked" | "grant_revoked") {
        // F-051: a revoked device grant observed on reconnect cancels pending
        // wakes for that profile's channels.
        let _ = crate::wake::cancel_profile(
            journal.connection(),
            profile_id,
            crate::wake::CLASS_GRANT_REVOKED,
        );
    }
    if let Some(entry) = profiles.by_id_mut(profile_id) {
        entry.status = profiles::REAUTH_REQUIRED.to_owned();
        entry.last_error = Some(error.to_owned());
    }
    Ok(())
}

fn mark_profile_locked(
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    profile_id: &str,
) -> Result<(), ErrorBody> {
    let now = SystemTime::now();
    profiles::set_observed(
        journal.connection(),
        profile_id,
        profiles::SIGNED_IN,
        profiles::LOCKED,
        Some("credential_store_unavailable"),
        now,
    )
    .map_err(profile_error_body)?;
    profiles::pause_profile_channels(journal.connection(), profile_id, profiles::LOCKED, now)
        .map_err(profile_error_body)?;
    if let Some(entry) = profiles.by_id_mut(profile_id) {
        entry.status = profiles::LOCKED.to_owned();
        entry.last_error = Some("credential_store_unavailable".to_owned());
    }
    Ok(())
}

fn set_profile_offline(
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    profile_id: &str,
    error: &str,
) -> Result<(), ErrorBody> {
    profiles::set_observed(
        journal.connection(),
        profile_id,
        profiles::SIGNED_IN,
        profiles::OFFLINE,
        Some(error),
        SystemTime::now(),
    )
    .map_err(profile_error_body)?;
    if let Some(entry) = profiles.by_id_mut(profile_id) {
        entry.status = profiles::OFFLINE.to_owned();
        entry.last_error = Some(error.to_owned());
    }
    Ok(())
}

fn set_profile_connected(
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    sync_runtime: &mut SyncRuntime,
    profile_id: &str,
    last_sync: Option<&str>,
) -> Result<(), ErrorBody> {
    let reconnected = profiles
        .by_id(profile_id)
        .map(|entry| entry.status != profiles::CONNECTED)
        .unwrap_or(false);
    let now = last_sync.map(str::to_owned).unwrap_or_else(now_text);
    profiles::set_observed(
        journal.connection(),
        profile_id,
        profiles::SIGNED_IN,
        profiles::CONNECTED,
        None,
        SystemTime::now(),
    )
    .map_err(profile_error_body)?;
    if let Some(entry) = profiles.by_id_mut(profile_id) {
        entry.status = profiles::CONNECTED.to_owned();
        entry.last_error = None;
        entry.last_sync = Some(now);
    }
    if reconnected {
        // Reconcile queued and uncertain rows on reconnect, after expiring
        // consented rows whose deadline passed while the profile was away. A
        // tombstone probe precedes every replay (F-042, S7-R8).
        let _ = messages::expire_queued(journal.connection());
        mark_purge_checks(journal, sync_runtime);
        sync_runtime.reconcile_due.insert(profile_id.to_owned());
    }
    Ok(())
}

/// Return the journal row for one signed-in profile and make sure its worker is
/// running. The service thread performs no network call here; the worker
/// refreshes the access token on the first job.
fn profile_access(
    journal: &Journal,
    profiles: &ProfileRuntime,
    workers: &mut WorkerRegistry,
    profile_name: &str,
) -> Result<ProfileRow, ErrorBody> {
    if !client::validate_profile_name(profile_name) {
        return Err(profile_invalid());
    }
    let row = profiles::find_by_name(journal.connection(), profile_name)
        .map_err(profile_error_body)?
        .ok_or_else(ErrorBody::unknown_profile)?;
    if row.desired_state != profiles::SIGNED_IN {
        return Err(ErrorBody::profile_offline());
    }
    if let Some(entry) = profiles.by_id(&row.profile_id) {
        match entry.status.as_str() {
            profiles::REAUTH_REQUIRED => return Err(ErrorBody::reauth_required()),
            profiles::LOCKED => return Err(credential_store_unavailable()),
            _ => {}
        }
    }
    if !workers.ensure(WorkerIdentity::from_row(&row), None) {
        return Err(ErrorBody::profile_offline());
    }
    Ok(row)
}

/// Write the adopted remote membership after a redeem. The service thread is
/// the only journal writer; a local failure is reported so the next
/// `channel list --all` can adopt the membership by remote ID.
fn complete_join(
    journal: &mut Journal,
    row: &ProfileRow,
    membership: &crate::workers::RemoteMembership,
) -> Result<(), ErrorBody> {
    bindings::adopt_remote_channel(
        journal.connection_mut(),
        &row.profile_id,
        &membership.channel_id,
        &membership.name,
        membership.generation,
        membership.visible_from_seq,
        Some((&membership.agent_id, &membership.agent_name)),
    )
    .map(|_| ())
    .map_err(|_| ErrorBody::local_record_failed())
}

fn invalid_remote_response() -> ErrorBody {
    ErrorBody::new(
        "invalid_response",
        false,
        "The remote service returned an invalid response.",
    )
}

/// Resolve a profile-owned channel and fail closed when its profile needs
/// reauthentication. `None` means a local channel.
fn remote_profile(
    connection: &rusqlite::Connection,
    profiles: &ProfileRuntime,
    context: &bindings::Context,
) -> Result<Option<String>, ErrorBody> {
    let Some((profile_id, _)) = bindings::channel_profile(connection, &context.channel_id)? else {
        return Ok(None);
    };
    let status = profiles
        .by_id(&profile_id)
        .map(|entry| entry.status.clone())
        .or_else(|| {
            profiles::find_by_id(connection, &profile_id)
                .ok()
                .flatten()
                .map(|row| row.observed_state)
        });
    match status.as_deref() {
        Some(profiles::REAUTH_REQUIRED) | Some(profiles::LOCKED) => {
            Err(ErrorBody::reauth_required())
        }
        _ => Ok(Some(profile_id)),
    }
}

/// Load one signed-in profile row and ensure its worker is running. No network
/// call happens here; the worker refreshes the token on the first job.
fn worker_profile(
    journal: &Journal,
    profiles: &ProfileRuntime,
    workers: &mut WorkerRegistry,
    profile_id: &str,
) -> Result<ProfileRow, ErrorBody> {
    let row = profiles::find_by_id(journal.connection(), profile_id)
        .map_err(profile_error_body)?
        .ok_or_else(ErrorBody::unknown_profile)?;
    if row.desired_state != profiles::SIGNED_IN {
        return Err(ErrorBody::profile_offline());
    }
    if let Some(entry) = profiles.by_id(profile_id) {
        match entry.status.as_str() {
            profiles::REAUTH_REQUIRED => return Err(ErrorBody::reauth_required()),
            profiles::LOCKED => return Err(credential_store_unavailable()),
            _ => {}
        }
    }
    if !workers.ensure(WorkerIdentity::from_row(&row), None) {
        return Err(ErrorBody::profile_offline());
    }
    Ok(row)
}

/// Whether a remote send may be attempted now. A profile known `offline`,
/// `reauth_required` or `locked` is not sendable; the caller either refuses a
/// non-consented send or commits a consented one as queued without a network
/// call.
fn profile_sendable(
    connection: &rusqlite::Connection,
    profiles: &ProfileRuntime,
    profile_id: &str,
) -> bool {
    let Some(row) = profiles::find_by_id(connection, profile_id).ok().flatten() else {
        return false;
    };
    if row.desired_state != profiles::SIGNED_IN {
        return false;
    }
    let (status, last_error) = profiles
        .by_id(profile_id)
        .map(|entry| (entry.status.clone(), entry.last_error.clone()))
        .unwrap_or_else(|| (row.observed_state.clone(), row.last_error.clone()));
    // A profile restored at startup is `offline` with no recorded error: the
    // first job may still connect, so a plain send is attempted. A profile
    // whose last connection failed is known offline and must use consent.
    status == profiles::CONNECTED || (status == profiles::OFFLINE && last_error.is_none())
}

/// The retryable refusal for a send without consent while the profile is not
/// connected. It names the explicit per-send flag.
fn send_unavailable_without_consent() -> ErrorBody {
    ErrorBody::new(
        "remote_unavailable",
        true,
        "The profile is not connected; retry when it is available or send with allow_queue: true to queue explicitly.",
    )
}

/// The receipt-shaped answer for a consented row committed as queued without a
/// network call.
fn queued_envelope(
    request_id: String,
    journal: &Journal,
    context: &bindings::Context,
    grant: &session::Grant,
    staged: &messages::RemoteMessage,
) -> Envelope {
    match messages::receipt_for_owner(
        journal.connection(),
        &context.channel_id,
        &context.agent_id,
        &staged.operation_id,
    ) {
        Ok(data) => Envelope::success(
            request_id,
            context_with_session(context, grant, journal),
            data,
        ),
        Err(error) => failure(request_id, error),
    }
}

/// The thread a staged remote message belongs to. A reply inherits its parent's
/// thread; a top-level message starts its own. The lookup is local only.
fn reply_thread(journal: &Journal, staged: &messages::RemoteMessage) -> String {
    let Some(parent) = staged.reply_to.as_deref() else {
        return staged.message_id.clone();
    };
    journal
        .connection()
        .query_row(
            "SELECT thread_id FROM messages WHERE channel_id = ?1 AND message_id = ?2",
            rusqlite::params![&staged.channel_id, parent],
            |row| row.get::<_, String>(0),
        )
        .unwrap_or_else(|_| staged.message_id.clone())
}

#[allow(clippy::too_many_arguments)] // The journal, registry and staged message are explicit.
fn submit_publish(
    journal: &Journal,
    profiles: &ProfileRuntime,
    workers: &mut WorkerRegistry,
    request_id: String,
    profile_id: &str,
    context: &bindings::Context,
    staged: &messages::RemoteMessage,
) -> Result<DeferredRemote, ErrorBody> {
    worker_profile(journal, profiles, workers, profile_id)?;
    let request = PublishRequest {
        // The worker speaks to the server channel; the local channel ID keys
        // only the outbox and receipt rows.
        channel_id: staged.remote_channel_id.clone(),
        agent_id: context.agent_id.clone(),
        message_id: staged.message_id.clone(),
        operation_id: staged.operation_id.clone(),
        generation: staged.generation,
        kind: staged.kind.clone(),
        recipient: staged.recipient.clone(),
        reply_to: staged.reply_to.clone(),
        subject: staged.subject.clone(),
        body: staged.body.clone(),
        attachments: Vec::new(),
        evidence: staged.evidence.clone(),
        lease_id: staged.lease_id.clone(),
        fencing: staged.fencing,
    };
    let receiver = workers
        .submit(profile_id, WorkerRequest::PublishMessage { request })
        .ok_or_else(ErrorBody::remote_unavailable)?;
    Ok(DeferredRemote {
        request_id,
        kind: DeferredKind::Publish {
            channel_id: staged.channel_id.clone(),
            agent_id: context.agent_id.clone(),
            message_id: staged.message_id.clone(),
            operation_id: staged.operation_id.clone(),
            allow_queue: staged.allow_queue,
            thread_id: reply_thread(journal, staged),
            kind: staged.kind.clone(),
        },
        replies: vec![PendingReply {
            profile_id: profile_id.to_owned(),
            receiver,
            report: None,
        }],
    })
}

#[allow(clippy::too_many_arguments)] // Mirrors submit_publish; the IDs are explicit.
fn submit_receipt(
    journal: &Journal,
    profiles: &ProfileRuntime,
    workers: &mut WorkerRegistry,
    request_id: String,
    profile_id: &str,
    context: &bindings::Context,
    operation_id: &str,
) -> Result<DeferredRemote, ErrorBody> {
    worker_profile(journal, profiles, workers, profile_id)?;
    let remote_channel_id = context.remote_channel_id.clone().unwrap_or_default();
    let receiver = workers
        .submit(
            profile_id,
            WorkerRequest::FetchOperation {
                channel_id: remote_channel_id,
                operation_id: operation_id.to_owned(),
            },
        )
        .ok_or_else(ErrorBody::remote_unavailable)?;
    Ok(DeferredRemote {
        request_id,
        kind: DeferredKind::Receipt {
            channel_id: context.channel_id.clone(),
            agent_id: context.agent_id.clone(),
            operation_id: operation_id.to_owned(),
        },
        replies: vec![PendingReply {
            profile_id: profile_id.to_owned(),
            receiver,
            report: None,
        }],
    })
}

/// Read one account-keyed transition, leave or coordinator receipt for an
/// agent's `receipt OPERATION_ID`. Unlike a message receipt there is no local
/// outbox row to settle, so the bounded server receipt is returned directly.
fn submit_mutation_receipt(
    journal: &Journal,
    profiles: &ProfileRuntime,
    workers: &mut WorkerRegistry,
    request_id: String,
    profile_id: &str,
    context: &bindings::Context,
    operation_id: &str,
) -> Result<DeferredRemote, ErrorBody> {
    worker_profile(journal, profiles, workers, profile_id)?;
    let receiver = workers
        .submit(
            profile_id,
            WorkerRequest::FetchReceipt {
                operation_id: operation_id.to_owned(),
            },
        )
        .ok_or_else(ErrorBody::remote_unavailable)?;
    Ok(DeferredRemote {
        request_id,
        kind: DeferredKind::ReceiptRead {
            channel_id: context.channel_id.clone(),
            operation_id: operation_id.to_owned(),
        },
        replies: vec![PendingReply {
            profile_id: profile_id.to_owned(),
            receiver,
            report: None,
        }],
    })
}

/// Submit a background start or end of the profile's server agent session.
/// The local `channel start|stop` answer is never delayed by this job.
fn session_background(
    journal: &Journal,
    profiles: &ProfileRuntime,
    workers: &mut WorkerRegistry,
    channel_id: &str,
    start: bool,
) -> Option<DeferredRemote> {
    let target = bindings::remote_session_target(journal.connection(), channel_id).ok()??;
    session_background_for(journal, profiles, workers, &target, start)
}

/// The same session job from an already resolved `(profile_id,
/// remote_channel_id, agent_id)` target. Detach resolves it before its
/// transaction deletes the binding rows (F-039).
fn session_background_for(
    journal: &Journal,
    profiles: &ProfileRuntime,
    workers: &mut WorkerRegistry,
    target: &(String, String, String),
    start: bool,
) -> Option<DeferredRemote> {
    let (profile_id, remote_channel_id, agent_id) = target;
    let row = profiles::find_by_id(journal.connection(), profile_id).ok()??;
    if row.desired_state != profiles::SIGNED_IN {
        return None;
    }
    if let Some(entry) = profiles.by_id(profile_id)
        && matches!(
            entry.status.as_str(),
            profiles::REAUTH_REQUIRED | profiles::LOCKED
        )
    {
        return None;
    }
    if !workers.ensure(WorkerIdentity::from_row(&row), None) {
        return None;
    }
    let request = if start {
        WorkerRequest::StartSession {
            channel_id: remote_channel_id.clone(),
            agent_id: agent_id.clone(),
        }
    } else {
        WorkerRequest::EndSession {
            channel_id: remote_channel_id.clone(),
        }
    };
    let receiver = workers.submit(profile_id, request)?;
    Some(DeferredRemote {
        request_id: domain::request_id(),
        kind: DeferredKind::Session,
        replies: vec![PendingReply {
            profile_id: profile_id.clone(),
            receiver,
            report: None,
        }],
    })
}

/// One startup renewal per locally active lease. The worker reuses or renews
/// the server session; a failed renewal marks the lease locally.
fn background_lease_renewals(
    journal: &Journal,
    profiles: &ProfileRuntime,
    workers: &mut WorkerRegistry,
) -> Vec<DeferredRemote> {
    let Ok(leases) = crate::claims::active_leases(journal.connection()) else {
        return Vec::new();
    };
    let mut jobs = Vec::new();
    for lease in leases {
        let Ok(Some((profile_id, remote_channel_id, _agent_id))) =
            bindings::remote_session_target(journal.connection(), &lease.channel_id)
        else {
            continue;
        };
        let Ok(Some(row)) = profiles::find_by_id(journal.connection(), &profile_id) else {
            continue;
        };
        if row.desired_state != profiles::SIGNED_IN {
            continue;
        }
        if let Some(entry) = profiles.by_id(&profile_id)
            && matches!(
                entry.status.as_str(),
                profiles::REAUTH_REQUIRED | profiles::LOCKED
            )
        {
            continue;
        }
        if !workers.ensure(WorkerIdentity::from_row(&row), None) {
            continue;
        }
        let operation_id = domain::request_id();
        let Some(receiver) = workers.submit(
            &profile_id,
            WorkerRequest::RenewLease {
                channel_id: remote_channel_id,
                lease_id: lease.lease_id.clone(),
                session_id: lease.session_id.clone(),
                fencing: lease.fencing,
                operation_id: operation_id.clone(),
            },
        ) else {
            continue;
        };
        jobs.push(DeferredRemote {
            request_id: domain::request_id(),
            kind: DeferredKind::RenewLease {
                lease_id: lease.lease_id,
                fencing: lease.fencing,
                operation_id,
            },
            replies: vec![PendingReply {
                profile_id,
                receiver,
                report: None,
            }],
        });
    }
    jobs
}

/// Best-effort release of every active lease on a channel when it stops. The
/// network call never blocks the stop; a failed release is handled like a
/// failed renewal and marks the lease locally.
fn release_channel_leases(
    journal: &Journal,
    profiles: &ProfileRuntime,
    workers: &mut WorkerRegistry,
    channel_id: &str,
) -> Vec<DeferredRemote> {
    let Ok(leases) = crate::claims::active_leases(journal.connection()) else {
        return Vec::new();
    };
    let Ok(Some(target)) = bindings::remote_session_target(journal.connection(), channel_id) else {
        return Vec::new();
    };
    let leases: Vec<crate::claims::LeaseRow> = leases
        .into_iter()
        .filter(|lease| lease.channel_id == channel_id)
        .collect();
    release_leases_for(journal, profiles, workers, &target, &leases)
}

/// The same best-effort release from a pre-resolved target and lease set. A
/// detach captures both before its transaction, because `--remove-cache`
/// deletes the local claim rows and the binding rows (F-039).
fn release_leases_for(
    journal: &Journal,
    profiles: &ProfileRuntime,
    workers: &mut WorkerRegistry,
    target: &(String, String, String),
    leases: &[crate::claims::LeaseRow],
) -> Vec<DeferredRemote> {
    let (profile_id, remote_channel_id, _agent_id) = target;
    let Ok(Some(row)) = profiles::find_by_id(journal.connection(), profile_id) else {
        return Vec::new();
    };
    if row.desired_state != profiles::SIGNED_IN {
        return Vec::new();
    }
    if let Some(entry) = profiles.by_id(profile_id)
        && matches!(
            entry.status.as_str(),
            profiles::REAUTH_REQUIRED | profiles::LOCKED
        )
    {
        return Vec::new();
    }
    if !workers.ensure(WorkerIdentity::from_row(&row), None) {
        return Vec::new();
    }
    let mut jobs = Vec::new();
    for lease in leases {
        let operation_id = domain::request_id();
        let Some(receiver) = workers.submit(
            profile_id,
            WorkerRequest::ReleaseLease {
                channel_id: remote_channel_id.clone(),
                lease_id: lease.lease_id.clone(),
                session_id: lease.session_id.clone(),
                fencing: lease.fencing,
                operation_id: operation_id.clone(),
            },
        ) else {
            continue;
        };
        jobs.push(DeferredRemote {
            request_id: domain::request_id(),
            kind: DeferredKind::ReleaseLease {
                lease_id: lease.lease_id.clone(),
                fencing: lease.fencing,
                operation_id,
            },
            replies: vec![PendingReply {
                profile_id: profile_id.clone(),
                receiver,
                report: None,
            }],
        });
    }
    jobs
}

/// Report each unresolved uncertain effect to the server once a session exists.
/// The local hold applies even when the report cannot be made.
fn background_effect_reports(
    journal: &Journal,
    profiles: &ProfileRuntime,
    workers: &mut WorkerRegistry,
) -> Vec<DeferredRemote> {
    let Ok(effects) = crate::claims::uncertain_effects(journal.connection()) else {
        return Vec::new();
    };
    let mut jobs = Vec::new();
    for effect in effects {
        let Ok(Some(lease)) = crate::claims::find_lease(journal.connection(), &effect.lease_id)
        else {
            continue;
        };
        if lease.state != crate::claims::ACTIVE {
            continue;
        }
        let Ok(Some((profile_id, remote_channel_id, _agent_id))) =
            bindings::remote_session_target(journal.connection(), &effect.channel_id)
        else {
            continue;
        };
        let Ok(Some(row)) = profiles::find_by_id(journal.connection(), &profile_id) else {
            continue;
        };
        if row.desired_state != profiles::SIGNED_IN {
            continue;
        }
        if let Some(entry) = profiles.by_id(&profile_id)
            && matches!(
                entry.status.as_str(),
                profiles::REAUTH_REQUIRED | profiles::LOCKED
            )
        {
            continue;
        }
        if !workers.ensure(WorkerIdentity::from_row(&row), None) {
            continue;
        }
        let Some(receiver) = workers.submit(
            &profile_id,
            WorkerRequest::RecordEffect {
                channel_id: remote_channel_id,
                lease_id: lease.lease_id.clone(),
                session_id: lease.session_id.clone(),
                fencing: lease.fencing,
                operation_id: domain::request_id(),
                effect_id: effect.effect_id.clone(),
                effect_ref: effect.effect_ref.clone(),
                phase: crate::claims::PHASE_UNCERTAIN.to_owned(),
            },
        ) else {
            continue;
        };
        jobs.push(DeferredRemote {
            request_id: domain::request_id(),
            kind: DeferredKind::EffectRecord {
                effect_id: effect.effect_id,
            },
            replies: vec![PendingReply {
                profile_id,
                receiver,
                report: None,
            }],
        });
    }
    jobs
}

/// One heartbeat job per running remote channel. The worker reuses a fresh
/// cached session without a network call and renews a stale one.
fn background_heartbeats(
    journal: &Journal,
    profiles: &ProfileRuntime,
    workers: &mut WorkerRegistry,
) -> Vec<DeferredRemote> {
    let Ok(targets) = bindings::running_remote_targets(journal.connection()) else {
        return Vec::new();
    };
    let mut jobs = Vec::new();
    for (profile_id, remote_channel_id, agent_id) in targets {
        let Ok(Some(row)) = profiles::find_by_id(journal.connection(), &profile_id) else {
            continue;
        };
        if row.desired_state != profiles::SIGNED_IN {
            continue;
        }
        if let Some(entry) = profiles.by_id(&profile_id)
            && matches!(
                entry.status.as_str(),
                profiles::REAUTH_REQUIRED | profiles::LOCKED
            )
        {
            continue;
        }
        if !workers.ensure(WorkerIdentity::from_row(&row), None) {
            continue;
        }
        let Some(receiver) = workers.submit(
            &profile_id,
            WorkerRequest::HeartbeatSession {
                channel_id: remote_channel_id,
                agent_id,
            },
        ) else {
            continue;
        };
        jobs.push(DeferredRemote {
            request_id: domain::request_id(),
            kind: DeferredKind::Session,
            replies: vec![PendingReply {
                profile_id,
                receiver,
                report: None,
            }],
        });
    }
    jobs
}

/// Quarantine every pending row after a restored server reports a head or
/// generation behind this device, then schedule a fixed-head snapshot rebuild.
/// Local accepted messages and receipts stay; local events above the restored
/// head are deleted so reused sequence numbers cannot be skipped (F-042).
fn apply_regression(
    journal: &mut Journal,
    sync_runtime: &mut SyncRuntime,
    channel_id: &str,
    device_id: &str,
    server_head: i64,
    server_generation: i64,
    reason: &'static str,
) -> Result<(), ErrorBody> {
    let report = crate::sync_quarantine::quarantine_regression(
        journal.connection_mut(),
        channel_id,
        device_id,
        server_head,
        server_generation,
        reason,
    )?;
    let _ = report;
    // The cursor is now in `snapshot`; the next planned request is a snapshot.
    sync_runtime.clear_gap(channel_id);
    sync_runtime.clear_refusal(channel_id);
    sync_runtime.continue_with(channel_id);
    Ok(())
}

/// Apply one raw retirement feed page on the journal thread (F-047). A 200
/// page is applied and the applied cursor advances only to
/// `complete_through_revision`; a mid-group page therefore never claims a
/// revision it has not fully seen, and the remainder is fetched with the
/// secondary cursor. A uniform 404 or an inconclusive answer never counts as
/// "nothing was retired": replay and ingest stay gated until a complete page
/// lands.
#[allow(clippy::too_many_arguments)]
fn apply_retirements_page(
    journal: &mut Journal,
    sync_runtime: &mut SyncRuntime,
    files: &FilePool,
    channel_id: &str,
    remote_channel_id: &str,
    after_revision: i64,
    after_message_id: Option<&str>,
    page: &crate::workers::RemotePage,
) -> Result<&'static str, ErrorBody> {
    match page.status {
        200 => {
            let value: Value =
                serde_json::from_str(&page.body).map_err(|_| invalid_remote_response())?;
            let feed = sync::parse_retirement_feed(&value)?;
            if feed.channel_id != remote_channel_id || feed.next_after_revision < after_revision {
                return Err(invalid_remote_response());
            }
            // A page that claims more to come without moving either cursor
            // would loop forever; refuse it as malformed.
            if feed.has_more
                && feed.next_after_revision == after_revision
                && feed.next_after_message_id.as_deref() == after_message_id
            {
                return Err(invalid_remote_response());
            }
            let applied = sync::apply_retirements(journal.connection_mut(), channel_id, &feed)?;
            // The in-run cursor follows every applied page; the persisted
            // applied revision advances only to `complete_through_revision`.
            sync_runtime.note_retirement_page(
                channel_id,
                feed.next_after_revision,
                feed.next_after_message_id.clone(),
            );
            // Cache files are handed to the file pool only after the journal
            // transaction committed (S5-R3).
            for path in &applied.cache_files {
                files.remove(path);
            }
            if !feed.has_more {
                // A compliant server reports every returned record and completes
                // the published revision on its last page. Anything less would
                // leave the barrier closed forever, so refuse it.
                if feed.complete_through_revision < feed.retention_revision {
                    return Err(invalid_remote_response());
                }
                sync_runtime.mark_retirement_applied(channel_id);
                // A page discarded for a higher retention revision is refetched
                // from the same cursor now that the feed is applied.
                sync_runtime.continue_with(channel_id);
                Ok("applied")
            } else {
                // Keep the channel due so the next page is fetched from the
                // same cursor; re-applying a record is idempotent.
                sync_runtime.schedule_retirement_retry(channel_id, std::time::Duration::ZERO);
                Ok("partial")
            }
        }
        _ => {
            // 404 (revoked membership, another organisation or an unknown
            // channel) and 401/403/429/5xx are inconclusive. Retry with a
            // backoff; nothing replays or ingests in the meantime (F-047).
            sync_runtime.schedule_retirement_retry(channel_id, std::time::Duration::from_secs(30));
            Ok("inconclusive")
        }
    }
}

/// Apply one tombstone probe result. Only a 200 tombstone proves a purge and
/// stops the channel for good; a 404 is `membership_revoked`, which holds
/// replay without cleanup; any other answer is inconclusive and retried
/// (S7-R6).
fn apply_tombstone(
    journal: &mut Journal,
    sync_runtime: &mut SyncRuntime,
    channel_id: &str,
    device_id: &str,
    page: &crate::workers::RemotePage,
) -> Result<&'static str, ErrorBody> {
    match page.status {
        200 => {
            let body: Value =
                serde_json::from_str(&page.body).map_err(|_| invalid_remote_response())?;
            let generation = body
                .get("generation")
                .and_then(Value::as_i64)
                .ok_or_else(invalid_remote_response)?;
            let outcome = body
                .get("outcome")
                .and_then(Value::as_str)
                .ok_or_else(invalid_remote_response)?;
            if outcome != "removed" {
                // A live channel of this organisation: no purge, replay may
                // proceed.
                sync_runtime.mark_purge_checked(channel_id);
                return Ok("present");
            }
            bindings::apply_purged(journal.connection_mut(), channel_id, generation)?;
            sync_runtime.clear_purge(channel_id);
            sync_runtime.clear_retirement(channel_id);
            sync_runtime.stop_follow_up(channel_id);
            sync_runtime.clear_gap(channel_id);
            sync_runtime.clear_refusal(channel_id);
            Ok("purged")
        }
        404 => {
            // The uniform answer for a revoked membership, another organisation
            // or a missing channel. It never proves a purge and triggers no
            // destructive cleanup (S7-R6). The channel stops syncing and its
            // unsent rows become held drafts with `membership_revoked`.
            messages::hold_channel_drafts(
                journal.connection_mut(),
                channel_id,
                "membership_revoked",
            )?;
            let _ = crate::wake::cancel_channel(
                journal.connection(),
                channel_id,
                crate::wake::CLASS_MEMBERSHIP_REVOKED,
            );
            journal
                .connection()
                .execute(
                    "UPDATE channels
                     SET desired_state = 'stopped',
                         updated_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
                     WHERE channel_id = ?1",
                    rusqlite::params![channel_id],
                )
                .map_err(|_| invalid_remote_response())?;
            let _ = journal.connection().execute(
                "UPDATE sync_cursors
                 SET last_error = 'membership_revoked',
                     updated_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
                 WHERE channel_id = ?1 AND device_id = ?2",
                rusqlite::params![channel_id, device_id],
            );
            sync_runtime.mark_purge_held(channel_id);
            Ok("membership_revoked")
        }
        _ => {
            // 401/403/429/5xx and a transport failure are inconclusive. Retry
            // with a backoff; nothing replays in the meantime.
            sync_runtime.schedule_purge_retry(channel_id, std::time::Duration::from_secs(30));
            sync_runtime.purge_due.insert(channel_id.to_owned());
            Ok("inconclusive")
        }
    }
}

/// Apply one raw events page on the journal thread. The worker owns the
/// network call; the cursor, event, message and inbox row commit here.
#[allow(clippy::too_many_arguments)] // The daemon state and wake supervisor are explicit.
fn apply_events_page(
    journal: &mut Journal,
    sync_runtime: &mut SyncRuntime,
    coordination: &mut snapshot::CoordinationCache,
    channel_id: &str,
    device_id: &str,
    page: &crate::workers::RemotePage,
    last_sync: &str,
    paused: bool,
    wake: Option<&crate::wake::WakeSupervisor>,
) -> Result<(), ErrorBody> {
    let value: Value = serde_json::from_str(&page.body).map_err(|_| invalid_remote_response())?;
    // A detach may have committed while this page was in flight. Nothing from
    // the page is applied: no message, no cursor advance and no runtime head.
    // The ingest rechecks inside its own transaction (F-039).
    if bindings::channel_detached(journal.connection(), channel_id)? {
        sync_runtime.stop_follow_up(channel_id);
        sync_runtime.take_hint(channel_id);
        return Ok(());
    }
    match page.status {
        200 => {
            let parsed = sync::parse_events_page(&value)?;
            // A page that reports a retention revision above the fully applied
            // retirement cursor was fetched before the feed landed (or between
            // partial pages). It is discarded and the feed applies before any
            // ingest (F-047).
            let applied =
                sync::local_retirement_applied_revision(journal.connection(), channel_id)?;
            if parsed.retention_revision > applied {
                sync_runtime.retirement_page_discarded(channel_id);
                return Ok(());
            }
            // A catch-up page that carries a coordination change invalidates the
            // cached read: the terminal must re-fetch before it mutates (F-038).
            if parsed.events.iter().any(|event| {
                matches!(
                    event.kind.as_str(),
                    "coordinator_changed"
                        | "member_left"
                        | "member_joined"
                        | "work_transferred"
                        | "proposal_closed"
                )
            }) {
                coordination.invalidate(channel_id);
            }
            sync_runtime.record_head(channel_id, parsed.head_seq, last_sync.to_owned());
            sync_runtime.clear_refusal(channel_id);
            let result = if paused {
                sync::ingest_events_notifying(
                    journal.connection_mut(),
                    channel_id,
                    device_id,
                    &parsed,
                    false,
                )?
            } else {
                sync::ingest_events(journal.connection_mut(), channel_id, device_id, &parsed)?
            };
            match result {
                sync::IngestResult::Advanced {
                    has_more,
                    addressed,
                } => {
                    sync_runtime.clear_gap(channel_id);
                    if has_more {
                        sync_runtime.continue_with(channel_id);
                    }
                    // F-051: one wake decision per newly stored addressed item.
                    // The stage write already committed with the page.
                    for item in addressed {
                        if let Some(supervisor) = wake {
                            crate::wake::request_wake(
                                journal.connection(),
                                supervisor,
                                channel_id,
                                &item.message_id,
                                &item.agent_id,
                                paused,
                            );
                        }
                    }
                }
                sync::IngestResult::Duplicate => {
                    sync_runtime.clear_gap(channel_id);
                }
                sync::IngestResult::Gap { .. } => {
                    // Two honest refetches from the same cursor, then a
                    // snapshot repair. Never guess the missing sequence.
                    if sync_runtime.gap_attempt(channel_id) >= 2 {
                        sync::require_snapshot(journal.connection(), channel_id, device_id, None)?;
                        sync_runtime.clear_gap(channel_id);
                    }
                    sync_runtime.continue_with(channel_id);
                }
                sync::IngestResult::Detached => {
                    // The detach landed inside the applying transaction.
                    sync_runtime.stop_follow_up(channel_id);
                    sync_runtime.take_hint(channel_id);
                }
                sync::IngestResult::Regression {
                    server_head,
                    server_generation,
                    reason,
                } => {
                    apply_regression(
                        journal,
                        sync_runtime,
                        channel_id,
                        device_id,
                        server_head,
                        server_generation,
                        reason,
                    )?;
                }
            }
            Ok(())
        }
        410 => {
            let retained = value.get("retained_from_seq").and_then(Value::as_i64);
            sync::require_snapshot(journal.connection(), channel_id, device_id, retained)?;
            sync_runtime.schedule_retry(channel_id, sync::refusal_backoff(1));
            Ok(())
        }
        409 => refuse_for_repair(
            journal,
            sync_runtime,
            channel_id,
            device_id,
            "stale_generation",
        ),
        status => {
            let code = value
                .get("error")
                .and_then(|error| error.get("code"))
                .and_then(Value::as_str)
                .unwrap_or("invalid_response");
            let _ = status;
            if let Some(seconds) = page.retry_after {
                // A 429/503 poll response honours `Retry-After` instead of the
                // baseline interval.
                sync_runtime
                    .schedule_retry(channel_id, crate::client::ws::retry_after_delay(seconds));
            }
            mark_sync_blocked(journal, channel_id, device_id, code);
            Ok(())
        }
    }
}

fn apply_snapshot_page(
    journal: &mut Journal,
    sync_runtime: &mut SyncRuntime,
    coordination: &mut snapshot::CoordinationCache,
    channel_id: &str,
    device_id: &str,
    page: &crate::workers::RemotePage,
    last_sync: &str,
) -> Result<(), ErrorBody> {
    let value: Value = serde_json::from_str(&page.body).map_err(|_| invalid_remote_response())?;
    // A detach may have committed while this snapshot page was in flight
    // (F-039). Nothing from the page is applied.
    if bindings::channel_detached(journal.connection(), channel_id)? {
        sync_runtime.stop_follow_up(channel_id);
        sync_runtime.take_hint(channel_id);
        return Ok(());
    }
    match page.status {
        200 => {
            let parsed = sync::parse_snapshot_page(&value)?;
            let applied =
                sync::local_retirement_applied_revision(journal.connection(), channel_id)?;
            if parsed.retention_revision > applied {
                // A snapshot fetched before the retirement feed landed must
                // not resurrect content; discard it and apply the feed first
                // (F-047).
                sync_runtime.retirement_page_discarded(channel_id);
                return Ok(());
            }
            coordination.invalidate_generation(channel_id, parsed.generation);
            sync_runtime.record_head(channel_id, parsed.snapshot_head, last_sync.to_owned());
            // A successful snapshot page does not clear a refusal count: only a
            // successful events page (the tail replay) proves the repair ended.
            match sync::ingest_snapshot(journal.connection_mut(), channel_id, device_id, &parsed)? {
                sync::SnapshotResult::Advanced { has_more } => {
                    sync_runtime.clear_gap(channel_id);
                    if has_more {
                        sync_runtime.continue_with(channel_id);
                    }
                }
                sync::SnapshotResult::Complete => {
                    sync_runtime.clear_gap(channel_id);
                    // Replay the tail from the pinned head through the events
                    // route so nothing appended between pages is missed.
                    sync_runtime.continue_with(channel_id);
                }
                sync::SnapshotResult::Detached => {
                    sync_runtime.stop_follow_up(channel_id);
                    sync_runtime.take_hint(channel_id);
                }
                sync::SnapshotResult::Regression {
                    server_head,
                    server_generation,
                    reason,
                } => {
                    apply_regression(
                        journal,
                        sync_runtime,
                        channel_id,
                        device_id,
                        server_head,
                        server_generation,
                        reason,
                    )?;
                }
            }
            Ok(())
        }
        410 => {
            let retained = value.get("retained_from_seq").and_then(Value::as_i64);
            sync::require_snapshot(journal.connection(), channel_id, device_id, retained)?;
            sync_runtime.schedule_retry(channel_id, sync::refusal_backoff(1));
            Ok(())
        }
        409 => refuse_for_repair(
            journal,
            sync_runtime,
            channel_id,
            device_id,
            "stale_generation",
        ),
        _ => {
            let code = value
                .get("error")
                .and_then(|error| error.get("code"))
                .and_then(Value::as_str)
                .unwrap_or("invalid_response");
            if let Some(seconds) = page.retry_after {
                sync_runtime
                    .schedule_retry(channel_id, crate::client::ws::retry_after_delay(seconds));
            }
            mark_sync_blocked(journal, channel_id, device_id, code);
            Ok(())
        }
    }
}

/// A 409 clears both snapshot pins and retries after a capped backoff. After a
/// bounded number of consecutive refusals the channel is marked blocked and
/// only the baseline tick tries again, so a stale local generation cannot spin
/// against the server.
fn refuse_for_repair(
    journal: &mut Journal,
    sync_runtime: &mut SyncRuntime,
    channel_id: &str,
    device_id: &str,
    code: &str,
) -> Result<(), ErrorBody> {
    let count = sync_runtime.note_refusal(channel_id);
    sync::require_snapshot(journal.connection(), channel_id, device_id, None)?;
    if count > sync::MAX_CONSECUTIVE_REFUSALS {
        mark_sync_blocked(journal, channel_id, device_id, code);
        sync_runtime.stop_follow_up(channel_id);
    } else {
        sync_runtime.schedule_retry(channel_id, sync::refusal_backoff(count));
    }
    Ok(())
}

fn mark_sync_blocked(journal: &Journal, channel_id: &str, device_id: &str, error: &str) {
    if let Ok(Some(cursor)) = sync::cursor(journal.connection(), channel_id, device_id) {
        let _ = sync::mark_state(
            journal.connection(),
            channel_id,
            device_id,
            "blocked",
            Some(error),
            cursor.last_seq,
        );
    }
}

/// Drain hints and stream-state changes from profile workers. This is the only
/// place a hint turns into a scheduled journal fetch.
fn drain_worker_events(
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    workers: &mut WorkerRegistry,
    events: &Receiver<WorkerEvent>,
    sync_runtime: &mut SyncRuntime,
) {
    while let Ok(event) = events.try_recv() {
        match event {
            WorkerEvent::Hint { profile_id, hint } => {
                // A detached channel accepts no server result (F-039); a hint
                // must not schedule a fetch that would only be discarded.
                if bindings::channel_detached(journal.connection(), &hint.channel_id)
                    .unwrap_or(false)
                {
                    continue;
                }
                sync_runtime.note_hint(
                    &profile_id,
                    &hint.channel_id,
                    hint.head_seq,
                    hint.generation,
                );
            }
            WorkerEvent::Ready {
                profile_id,
                channels,
            } => {
                let channels: Vec<(String, i64)> = channels
                    .into_iter()
                    .filter(|channel| {
                        !bindings::channel_detached(journal.connection(), &channel.channel_id)
                            .unwrap_or(false)
                    })
                    .map(|channel| (channel.channel_id, channel.head_seq))
                    .collect();
                sync_runtime.note_ready(&profile_id, &channels);
            }
            WorkerEvent::Stream {
                profile_id,
                state,
                backoff_ms,
            } => sync_runtime.note_stream(&profile_id, state.as_str(), backoff_ms),
            WorkerEvent::StreamAuth { profile_id, error } => {
                // A 1008 close or a 401/403 at the upgrade pauses only this
                // profile through the existing observed-state path. The worker
                // is stopped so no in-flight report can clear the pause; the
                // polling fallback follows the existing reauth rules and
                // re-login restarts the worker and its socket.
                let _ = apply_worker_status(
                    journal,
                    profiles,
                    sync_runtime,
                    &profile_id,
                    &WorkerStatus::ReauthRequired { error },
                    None,
                );
                sync_runtime.note_stream(
                    &profile_id,
                    crate::client::ws::StreamState::Polling.as_str(),
                    0,
                );
                sync_runtime.note_stream_paused(&profile_id);
                workers.stop(&profile_id);
            }
            WorkerEvent::DownloadProgress {
                channel_id,
                message_id,
                attachment_index,
                offset,
            } => {
                // Content-free progress for a hydrating row. A stale event for a
                // row that has already settled is ignored by the state guard, and
                // a detached channel records no progress (F-039).
                let _ = journal.connection().execute(
                    "UPDATE message_attachments SET download_offset = ?4
                     WHERE channel_id = ?1 AND message_id = ?2 AND attachment_index = ?3
                       AND verification_state = 'hydrating'
                       AND EXISTS(SELECT 1 FROM channels c
                                  WHERE c.channel_id = message_attachments.channel_id
                                    AND c.detached_at IS NULL)",
                    rusqlite::params![channel_id, message_id, attachment_index, offset as i64],
                );
            }
        }
    }
}

/// Ask each profile with a running channel to open its hint socket once. The
/// worker reconnects itself afterwards with capped backoff.
fn start_streams(journal: &Journal, workers: &mut WorkerRegistry, sync_runtime: &mut SyncRuntime) {
    let Ok(targets) = sync::running_targets(journal.connection()) else {
        return;
    };
    let mut profiles: HashSet<String> = HashSet::new();
    for target in &targets {
        profiles.insert(target.profile_id.clone());
    }
    for profile_id in profiles {
        if sync_runtime.stream_started.contains(&profile_id)
            || sync_runtime.stream_paused(&profile_id)
        {
            continue;
        }
        if workers.start_stream(&profile_id) {
            sync_runtime.stream_started.insert(profile_id);
        }
    }
}

/// The polling fallback scheduler. At most eight fetches per tick, round-robin
/// across channels, one outstanding fetch per channel. Active channels poll
/// every 30 s and idle channels every 120 s, both ±20% jitter. A pending hint
/// makes its channel due immediately and coalesces to the highest head.
fn poll_sync(
    journal: &Journal,
    profiles: &ProfileRuntime,
    workers: &mut WorkerRegistry,
    sync_runtime: &mut SyncRuntime,
    limit: usize,
) -> Vec<DeferredRemote> {
    if limit == 0 {
        return Vec::new();
    }
    let Ok(targets) = sync::running_targets(journal.connection()) else {
        return Vec::new();
    };
    if targets.is_empty() {
        return Vec::new();
    }
    let now = Instant::now();
    let start = sync_runtime.rotation % targets.len();
    let mut jobs = Vec::new();
    for offset in 0..targets.len() {
        if jobs.len() >= limit.min(MAX_FETCHES_PER_TICK) {
            break;
        }
        let target = &targets[(start + offset) % targets.len()];
        let hinted = sync_runtime.has_hint(&target.channel_id);
        let ready = sync_runtime.has_ready(&target.channel_id);
        if sync_runtime.stream_connected(&target.profile_id) && !hinted && !ready {
            // The socket is up and no hint or `ready` owes a fetch; polling is
            // a fallback, not a second schedule.
            continue;
        }
        if !sync_runtime.poll_ready(&target.channel_id, now) {
            continue;
        }
        let jitter = rand::random::<f64>();
        let active = target.active || sync_runtime.recently_active(&target.channel_id, now);
        let interval = crate::client::ws::poll_interval(active, jitter)
            .mul_f64(sync_runtime.poll_scale.max(0.001));
        // Schedule the baseline poll whether or not this tick can submit, so a
        // page continued by `follow_up_sync` does not trigger an immediate
        // second baseline fetch when it finishes.
        sync_runtime.schedule_poll(&target.channel_id, now + interval);
        if sync_runtime.is_inflight(&target.channel_id) {
            continue;
        }
        if let Some(deferred) = submit_sync(journal, profiles, workers, sync_runtime, target) {
            // The fetch plans from the cursor; the hint only made it due.
            sync_runtime.take_hint(&target.channel_id);
            sync_runtime.take_ready(&target.channel_id);
            jobs.push(deferred);
        }
    }
    sync_runtime.rotation = (start + 1) % targets.len();
    jobs
}

/// Submit one catch-up job for a target if its profile is signed in and its
/// worker is running. Single-flight is enforced by `SyncRuntime`.
fn submit_sync(
    journal: &Journal,
    profiles: &ProfileRuntime,
    workers: &mut WorkerRegistry,
    sync_runtime: &mut SyncRuntime,
    target: &sync::SyncTarget,
) -> Option<DeferredRemote> {
    if sync_runtime.is_inflight(&target.channel_id) {
        return None;
    }
    let row = profiles::find_by_id(journal.connection(), &target.profile_id).ok()??;
    if row.desired_state != profiles::SIGNED_IN {
        return None;
    }
    if let Some(entry) = profiles.by_id(&target.profile_id)
        && matches!(
            entry.status.as_str(),
            profiles::REAUTH_REQUIRED | profiles::LOCKED
        )
    {
        return None;
    }
    if !workers.ensure(WorkerIdentity::from_row(&row), None) {
        return None;
    }
    let request = sync::plan(journal.connection(), target).ok()?;

    let worker_request = match request {
        sync::SyncRequest::Events { after_seq } => WorkerRequest::FetchEvents {
            channel_id: target.remote_channel_id.clone(),
            after_seq,
        },
        sync::SyncRequest::Snapshot {
            snapshot_head,
            after_seq,
            generation,
        } => WorkerRequest::FetchSnapshot {
            channel_id: target.remote_channel_id.clone(),
            snapshot_head,
            after_seq,
            generation,
        },
    };
    let receiver = workers.submit(&target.profile_id, worker_request)?;
    sync_runtime.begin(&target.channel_id);
    Some(DeferredRemote {
        request_id: domain::request_id(),
        kind: DeferredKind::Sync {
            channel_id: target.channel_id.clone(),
            device_id: target.device_id.clone(),
            epoch: sync_runtime.epoch(&target.channel_id),
        },
        replies: vec![PendingReply {
            profile_id: target.profile_id.clone(),
            receiver,
            report: None,
        }],
    })
}

/// One job per running remote channel, rotated so a large backlog on one
/// channel cannot starve another.
fn background_sync(
    journal: &Journal,
    profiles: &ProfileRuntime,
    workers: &mut WorkerRegistry,
    sync_runtime: &mut SyncRuntime,
    limit: usize,
) -> Vec<DeferredRemote> {
    if limit == 0 {
        return Vec::new();
    }
    let Ok(targets) = sync::running_targets(journal.connection()) else {
        return Vec::new();
    };
    if targets.is_empty() {
        return Vec::new();
    }
    let start = sync_runtime.rotation % targets.len();
    let mut jobs = Vec::new();
    for offset in 0..targets.len() {
        if jobs.len() >= limit {
            break;
        }
        let target = &targets[(start + offset) % targets.len()];
        if let Some(deferred) = submit_sync(journal, profiles, workers, sync_runtime, target) {
            jobs.push(deferred);
        }
    }
    sync_runtime.rotation = (start + 1) % targets.len();
    jobs
}

/// Continue a channel that asked for its next page or a repair. The flag is
/// cleared before the job is submitted, so a failed submit is retried on the
/// next tick instead of spinning.
fn follow_up_sync(
    journal: &Journal,
    profiles: &ProfileRuntime,
    workers: &mut WorkerRegistry,
    sync_runtime: &mut SyncRuntime,
    limit: usize,
) -> Vec<DeferredRemote> {
    if limit == 0 {
        return Vec::new();
    }
    let channels = sync_runtime.more.iter().cloned().collect::<Vec<_>>();
    let mut jobs = Vec::new();
    for channel_id in channels {
        if jobs.len() >= limit {
            break;
        }
        if sync_runtime.is_inflight(&channel_id) {
            continue;
        }
        if !sync_runtime.retry_ready(&channel_id) {
            // A refused channel keeps its follow-up flag and waits out the
            // capped backoff instead of spinning.
            continue;
        }
        if !sync_runtime.take_more(&channel_id) {
            continue;
        }
        sync_runtime.clear_retry(&channel_id);
        let Ok(Some(target)) = sync::target(journal.connection(), &channel_id) else {
            continue;
        };
        if let Some(deferred) = submit_sync(journal, profiles, workers, sync_runtime, &target) {
            jobs.push(deferred);
        }
    }
    jobs
}

/// Build the worker's reconciliation entry for one row. A row keeps its consent
/// and gets a replay request only when its stored payload can be reproduced
/// exactly; a row with a missing, damaged or digest-mismatched payload is
/// receipt-only and can never publish default content.
fn queue_request(
    connection: &rusqlite::Connection,
    entry: messages::QueueEntry,
) -> QueueReconcileEntry {
    let attachments = messages::upload_progress_rows(
        connection,
        &entry.channel_id,
        &entry.sender_agent_id,
        &entry.operation_id,
    )
    .unwrap_or_default()
    .into_iter()
    .filter(|progress| progress.state == "complete")
    .filter_map(|progress| {
        Some(AttachmentRef {
            upload_id: progress.upload_id?,
            manifest_index: progress.manifest_index,
            name: progress.name,
            size_bytes: progress.size_bytes,
            sha256: progress.sha256,
        })
    })
    .collect();
    let replay = messages::replay_fields(&entry).map(|fields| PublishRequest {
        channel_id: entry.remote_channel_id.clone(),
        agent_id: entry.sender_agent_id.clone(),
        message_id: entry.message_id.clone(),
        operation_id: entry.operation_id.clone(),
        generation: entry.generation,
        kind: fields.kind,
        recipient: fields.recipient,
        reply_to: fields.reply_to,
        subject: fields.subject,
        body: fields.body,
        attachments,
        evidence: fields.evidence,
        lease_id: fields.lease_id,
        fencing: fields.fencing,
    });
    QueueReconcileEntry {
        channel_id: entry.remote_channel_id,
        operation_id: entry.operation_id,
        allow_queue: entry.allow_queue,
        replay,
    }
}

/// Evaluate the S4-R3 pause barriers on the service thread before any row is
/// handed to a worker. A consented row with a recorded server-observed barrier
/// moves to `held_drafts` in one transaction and is never sent. A row without
/// consent is reconciled by receipt only and is never replayed. A journal error
/// keeps the row in the outbox for the next pass.
fn prepare_queue_entries(
    journal: &mut Journal,
    entries: Vec<messages::QueueEntry>,
) -> Vec<QueueReconcileEntry> {
    let mut prepared = Vec::new();
    for entry in entries {
        // A queued attachment row is owned by the upload state machine until
        // every manifest entry is complete. Replaying it earlier would publish
        // an empty manifest and lose the bytes, so reconciliation waits for
        // `resume_uploads` to finish the transfer.
        let progress = messages::upload_progress_rows(
            journal.connection(),
            &entry.channel_id,
            &entry.sender_agent_id,
            &entry.operation_id,
        )
        .unwrap_or_default();
        if progress.iter().any(|item| item.state != "complete") {
            continue;
        }
        match messages::barrier_for(
            journal.connection(),
            &entry.profile_id,
            &entry.channel_id,
            entry.generation,
        ) {
            Ok(Some(reason)) => {
                if entry.allow_queue {
                    // Hold before submission: a barred consented row must never
                    // reach a replay, even though its receipt is unknown.
                    if messages::hold_draft(journal.connection_mut(), &entry, reason).is_err() {
                        // Leave it queued; the next pass retries the hold.
                        continue;
                    }
                    continue;
                }
                // A barred row without consent is reconciled by receipt only.
                let mut prepared_entry = queue_request(journal.connection(), entry);
                prepared_entry.replay = None;
                prepared.push(prepared_entry);
            }
            Ok(None) => prepared.push(queue_request(journal.connection(), entry)),
            Err(_) => continue,
        }
    }
    prepared
}

/// Mark every running channel and every channel with pending rows as owing a
/// purge tombstone probe. Called at start, reconnect and re-login (S7-R8). The
/// same channels owe the retirement feed before replay (F-047).
fn mark_purge_checks(journal: &Journal, sync_runtime: &mut SyncRuntime) {
    if let Ok(targets) = sync::running_targets(journal.connection()) {
        for target in targets {
            sync_runtime.require_purge_check(&target.channel_id);
            sync_runtime.require_retirement_check(&target.channel_id);
        }
    }
    if let Ok(channels) = messages::channels_with_pending(journal.connection()) {
        for channel_id in channels {
            sync_runtime.require_purge_check(&channel_id);
            sync_runtime.require_retirement_check(&channel_id);
        }
    }
}

/// Submit one purge tombstone probe per due channel. A probe is single-flight
/// per channel and waits out an inconclusive answer's backoff.
fn background_purge_checks(
    journal: &Journal,
    profiles: &ProfileRuntime,
    workers: &mut WorkerRegistry,
    sync_runtime: &mut SyncRuntime,
    limit: usize,
) -> Vec<DeferredRemote> {
    if limit == 0 {
        return Vec::new();
    }
    let due: Vec<String> = sync_runtime.purge_due.iter().cloned().collect();
    let mut jobs = Vec::new();
    for channel_id in due {
        if jobs.len() >= limit {
            break;
        }
        // A probe is single-flight per channel but never shares the catch-up
        // `inflight` slot, so a slow probe cannot block an events fetch.
        if sync_runtime.purge_inflight(&channel_id) || !sync_runtime.purge_retry_ready(&channel_id)
        {
            continue;
        }
        let Ok(Some(target)) = sync::target(journal.connection(), &channel_id) else {
            // Not a running remote target: nothing can replay from it.
            sync_runtime.mark_purge_checked(&channel_id);
            continue;
        };
        let Ok(Some(row)) = profiles::find_by_id(journal.connection(), &target.profile_id) else {
            continue;
        };
        if row.desired_state != profiles::SIGNED_IN {
            continue;
        }
        if let Some(entry) = profiles.by_id(&target.profile_id)
            && matches!(
                entry.status.as_str(),
                profiles::REAUTH_REQUIRED | profiles::LOCKED
            )
        {
            continue;
        }
        if !workers.ensure(WorkerIdentity::from_row(&row), None) {
            continue;
        }
        let Some(receiver) = workers.submit(
            &target.profile_id,
            WorkerRequest::FetchTombstone {
                channel_id: target.remote_channel_id.clone(),
            },
        ) else {
            continue;
        };
        sync_runtime.take_purge_due(&channel_id);
        sync_runtime.begin_purge_probe(&channel_id);
        jobs.push(DeferredRemote {
            request_id: domain::request_id(),
            kind: DeferredKind::Tombstone {
                channel_id: channel_id.clone(),
                device_id: target.device_id.clone(),
            },
            replies: vec![PendingReply {
                profile_id: target.profile_id.clone(),
                receiver,
                report: None,
            }],
        });
    }
    jobs
}

/// Submit one retirement feed fetch per due channel (F-047). The fetch runs
/// after the channel's tombstone probe answered and before any replay or
/// ingest. A fetch is single-flight per channel and waits out a backoff.
fn background_retirement_checks(
    journal: &Journal,
    profiles: &ProfileRuntime,
    workers: &mut WorkerRegistry,
    sync_runtime: &mut SyncRuntime,
    limit: usize,
) -> Vec<DeferredRemote> {
    if limit == 0 {
        return Vec::new();
    }
    let due: Vec<String> = sync_runtime.retirement_due.iter().cloned().collect();
    let mut jobs = Vec::new();
    for channel_id in due {
        if jobs.len() >= limit {
            break;
        }
        if sync_runtime.retirement_inflight(&channel_id)
            || !sync_runtime.retirement_retry_ready(&channel_id)
        {
            continue;
        }
        // The retirement feed runs after the tombstone probe. A channel whose
        // probe is inconclusive or held is not fetched yet (F-047).
        if !sync_runtime.purge_checked(&channel_id) {
            continue;
        }
        let Ok(Some(target)) = sync::target(journal.connection(), &channel_id) else {
            // Not a running remote target: nothing can replay or ingest from
            // it, so no feed exists to apply.
            sync_runtime.mark_retirement_applied(&channel_id);
            continue;
        };
        let Ok(Some(row)) = profiles::find_by_id(journal.connection(), &target.profile_id) else {
            continue;
        };
        if row.desired_state != profiles::SIGNED_IN {
            continue;
        }
        if let Some(entry) = profiles.by_id(&target.profile_id)
            && matches!(
                entry.status.as_str(),
                profiles::REAUTH_REQUIRED | profiles::LOCKED
            )
        {
            continue;
        }
        if !workers.ensure(WorkerIdentity::from_row(&row), None) {
            continue;
        }
        let persisted: i64 = journal
            .connection()
            .query_row(
                "SELECT retirement_applied_revision FROM channels WHERE channel_id = ?1",
                rusqlite::params![channel_id],
                |row| row.get(0),
            )
            .unwrap_or(0);
        let after_revision;
        let after_message_id;
        {
            let (revision, message_id) = sync_runtime.retirement_cursor_for(&channel_id, persisted);
            after_revision = revision;
            after_message_id = message_id;
        }
        let Some(receiver) = workers.submit(
            &target.profile_id,
            WorkerRequest::FetchRetirements {
                channel_id: target.remote_channel_id.clone(),
                after_revision,
                after_message_id: after_message_id.clone(),
            },
        ) else {
            continue;
        };
        sync_runtime.take_retirement_due(&channel_id);
        sync_runtime.begin_retirement_fetch(&channel_id);
        jobs.push(DeferredRemote {
            request_id: domain::request_id(),
            kind: DeferredKind::Retirements {
                channel_id: channel_id.clone(),
                remote_channel_id: target.remote_channel_id.clone(),
                after_revision,
                after_message_id,
            },
            replies: vec![PendingReply {
                profile_id: target.profile_id.clone(),
                receiver,
                report: None,
            }],
        });
    }
    jobs
}

/// Submit one reconciliation pass per profile in `reconcile_due`. The due flag
/// is cleared before submission so a failed submit waits for the next trigger
/// instead of spinning. A paused profile is skipped until re-login. Barriers are
/// applied before any worker sees a row. A channel that has not been probed for
/// a purge tombstone is skipped and marked due, so nothing replays before the
/// probe answers (F-042, S7-R8).
fn background_queue_reconcile(
    journal: &mut Journal,
    profiles: &ProfileRuntime,
    workers: &mut WorkerRegistry,
    sync_runtime: &mut SyncRuntime,
    limit: usize,
) -> Vec<DeferredRemote> {
    if limit == 0 {
        return Vec::new();
    }
    let due: Vec<String> = sync_runtime.reconcile_due.iter().cloned().collect();
    let mut jobs = Vec::new();
    for profile_id in due {
        if jobs.len() >= limit {
            break;
        }
        sync_runtime.reconcile_due.remove(&profile_id);
        let Ok(Some(row)) = profiles::find_by_id(journal.connection(), &profile_id) else {
            continue;
        };
        if row.desired_state != profiles::SIGNED_IN {
            continue;
        }
        if let Some(entry) = profiles.by_id(&profile_id)
            && matches!(
                entry.status.as_str(),
                profiles::REAUTH_REQUIRED | profiles::LOCKED | profiles::OFFLINE
            )
        {
            // A reconnect or re-login sets the due flag again.
            continue;
        }
        let _ = messages::expire_queued(journal.connection());
        let Ok(entries) = messages::reconciliation_entries(journal.connection(), &profile_id)
        else {
            continue;
        };
        if entries.is_empty() {
            // No queued or uncertain rows remain for this profile; do not keep
            // the profile perpetually due (F-042 purge gate).
            continue;
        }
        // A channel must be probed for a purge tombstone and have applied the
        // retirement feed before its rows may replay (F-042/F-047). An
        // unchecked channel is marked due and skipped; the probe and feed
        // schedule themselves on the next tick.
        let mut checked = Vec::new();
        for entry in entries {
            let channel_id = &entry.channel_id;
            if sync_runtime.purge_checked(channel_id) && sync_runtime.retirement_applied(channel_id)
            {
                checked.push(entry);
            } else if !sync_runtime.purge_held(channel_id) {
                // A held channel (membership_revoked) stays held until a new
                // reconnect or re-login probes it again.
                if !sync_runtime.purge_checked(channel_id) {
                    sync_runtime.require_purge_check(channel_id);
                }
                sync_runtime.require_retirement_check(channel_id);
            }
        }
        if checked.is_empty() {
            // Nothing may replay until every channel is purge-checked. Keep the
            // profile due so the next tick retries once the probe answers.
            sync_runtime.reconcile_due.insert(profile_id.clone());
            continue;
        }
        let prepared = prepare_queue_entries(journal, checked);
        if prepared.is_empty() {
            continue;
        }
        if !workers.ensure(WorkerIdentity::from_row(&row), None) {
            continue;
        }
        let Some(receiver) = workers.submit(
            &profile_id,
            WorkerRequest::QueueReconcile { entries: prepared },
        ) else {
            continue;
        };
        jobs.push(DeferredRemote {
            request_id: domain::request_id(),
            kind: DeferredKind::QueueReconcile {
                profile_id: profile_id.clone(),
            },
            replies: vec![PendingReply {
                profile_id,
                receiver,
                report: None,
            }],
        });
    }
    jobs
}

/// Apply one reconciliation pass to the journal. Every change is a single row
/// update or the atomic held-draft move; a refusal never appends an event and
/// nothing is retried from here.
fn apply_queue_outcomes(journal: &mut Journal, outcomes: &[QueueOutcome]) -> Result<(), ErrorBody> {
    for outcome in outcomes {
        match outcome {
            QueueOutcome::Accepted {
                operation_id, seq, ..
            } => {
                let Some(entry) = messages::queue_entry(journal.connection(), operation_id)? else {
                    continue;
                };
                messages::mark_accepted(
                    journal.connection(),
                    &entry.channel_id,
                    &entry.sender_agent_id,
                    operation_id,
                    *seq,
                )?;
            }
            QueueOutcome::NotCommitted { operation_id } => {
                let Some(entry) = messages::queue_entry(journal.connection(), operation_id)? else {
                    continue;
                };
                messages::mark_state(
                    journal.connection(),
                    &entry.channel_id,
                    &entry.sender_agent_id,
                    operation_id,
                    "failed",
                    Some("not_committed"),
                )?;
            }
            QueueOutcome::Held {
                operation_id,
                reason,
                archived,
                ..
            } => {
                let Some(entry) = messages::queue_entry(journal.connection(), operation_id)? else {
                    continue;
                };
                if *archived {
                    messages::hold_draft_archived(journal.connection_mut(), &entry)?;
                } else {
                    messages::hold_draft(journal.connection_mut(), &entry, reason)?;
                }
            }
            QueueOutcome::Failed { operation_id, code } => {
                let Some(entry) = messages::queue_entry(journal.connection(), operation_id)? else {
                    continue;
                };
                messages::mark_state(
                    journal.connection(),
                    &entry.channel_id,
                    &entry.sender_agent_id,
                    operation_id,
                    "failed",
                    Some(code),
                )?;
            }
            QueueOutcome::Uncertain { operation_id } => {
                let Some(entry) = messages::queue_entry(journal.connection(), operation_id)? else {
                    continue;
                };
                messages::mark_state(
                    journal.connection(),
                    &entry.channel_id,
                    &entry.sender_agent_id,
                    operation_id,
                    "uncertain",
                    Some("uncertain_outcome"),
                )?;
            }
            QueueOutcome::Retry { .. } => {}
        }
    }
    Ok(())
}

/// The error body for one S4-R3 barrier reason.
fn barrier_body(reason: &str) -> ErrorBody {
    match reason {
        "grant_revoked" => ErrorBody::grant_revoked(),
        "membership_revoked" => ErrorBody::membership_revoked(),
        "profile_logged_out" => ErrorBody::profile_logged_out(),
        "stale_generation" => ErrorBody::stale_generation(),
        _ => ErrorBody::new(
            "not_resubmittable",
            false,
            "The queued write is held for review.",
        ),
    }
}

fn profile_invalid() -> ErrorBody {
    ErrorBody::new(
        "invalid_profile",
        false,
        "A profile name must be 1-32 lowercase ASCII letters, digits or interior hyphens and start with a letter.",
    )
}

fn profile_error_body(error: profiles::ProfileError) -> ErrorBody {
    ErrorBody::new(error.code(), false, error.description())
}

fn optional_uuid(value: &Value, name: &str) -> Result<Option<String>, ErrorBody> {
    match value.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Uuid::parse_str(text)
            .map(|_| Some(text.clone()))
            .map_err(|_| invalid_request()),
        Some(_) => Err(invalid_request()),
    }
}

fn optional_text(value: &Value, name: &str, maximum: usize) -> Result<Option<String>, ErrorBody> {
    match value.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty()
                || trimmed.len() > maximum
                || trimmed.chars().any(char::is_control)
            {
                return Err(invalid_request());
            }
            Ok(Some(trimmed.to_owned()))
        }
        Some(_) => Err(invalid_request()),
    }
}

fn optional_switch(value: &Value, name: &str) -> Result<bool, ErrorBody> {
    match value.get(name) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(invalid_request()),
    }
}

fn optional_i64(value: &Value, name: &str) -> Result<Option<i64>, ErrorBody> {
    match value.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => number.as_i64().map(Some).ok_or_else(invalid_request),
        Some(_) => Err(invalid_request()),
    }
}

fn parse_login_account(value: &Value) -> Result<LoginAccount, ErrorBody> {
    let account = value
        .get("account")
        .and_then(Value::as_object)
        .ok_or_else(invalid_request)?;
    if account
        .keys()
        .any(|key| !matches!(key.as_str(), "account_id" | "username" | "subject"))
    {
        return Err(invalid_request());
    }
    let account_id = account
        .get("account_id")
        .and_then(Value::as_str)
        .filter(|text| Uuid::parse_str(text).is_ok())
        .ok_or_else(invalid_request)?
        .to_owned();
    let username = match account.get("username") {
        None | Some(Value::Null) => None,
        Some(Value::String(text))
            if !text.is_empty() && text.len() <= 256 && !text.chars().any(char::is_control) =>
        {
            Some(text.clone())
        }
        Some(_) => return Err(invalid_request()),
    };
    let subject = account
        .get("subject")
        .and_then(Value::as_str)
        .filter(|text| {
            !text.trim().is_empty() && text.len() <= 256 && !text.chars().any(char::is_control)
        })
        .ok_or_else(invalid_request)?
        .to_owned();
    Ok(LoginAccount {
        account_id,
        username,
        subject,
    })
}

fn parse_login_device(value: &Value) -> Result<LoginDevice, ErrorBody> {
    let device = value
        .get("device")
        .and_then(Value::as_object)
        .ok_or_else(invalid_request)?;
    if device
        .keys()
        .any(|key| !matches!(key.as_str(), "device_id" | "hostname_label"))
    {
        return Err(invalid_request());
    }
    let device_id = device
        .get("device_id")
        .and_then(Value::as_str)
        .filter(|text| Uuid::parse_str(text).is_ok())
        .ok_or_else(invalid_request)?
        .to_owned();
    let hostname_label = device
        .get("hostname_label")
        .and_then(Value::as_str)
        .filter(|text| {
            !text.trim().is_empty() && text.len() <= 128 && !text.chars().any(char::is_control)
        })
        .ok_or_else(invalid_request)?
        .to_owned();
    Ok(LoginDevice {
        device_id,
        hostname_label,
    })
}

fn authorize_session(
    sessions: &mut Sessions,
    capability: &str,
    journal: &Journal,
    action: &str,
) -> Result<(bindings::Context, session::Grant), ErrorBody> {
    let grant = sessions.authorize(capability)?;
    let context = bindings::validate_session_context(journal.connection(), &grant, action)?;
    // F-051: this is the only source of the `session started` stage. Only a
    // session issued at or after the wake request marks it; a session already
    // running before the wake never marks or verifies a later wake, and a
    // session outside the runtime window marks it without verifying (S9-R3).
    crate::wake::record_session_started(
        journal.connection(),
        &context.binding,
        grant.issued_at_millis,
    );
    Ok((context, grant))
}

fn message_attribution(grant: &session::Grant) -> messages::MessageAttribution {
    messages::MessageAttribution {
        agent_name: grant.agent.clone(),
        account_id: grant.account_id.clone(),
        username: grant.username.clone(),
        hostname: grant.hostname.clone(),
        device_id: grant.device_id.clone(),
        session_id: grant.session_id.clone(),
    }
}

fn context_with_session(
    context: &bindings::Context,
    grant: &session::Grant,
    journal: &Journal,
) -> Value {
    let mut value = context.to_json();
    if let Some(object) = value.as_object_mut() {
        object.insert("session_id".into(), json!(grant.session_id.clone()));
        object.insert("account_id".into(), json!(grant.account_id.clone()));
        object.insert("username".into(), json!(grant.username.clone()));
        object.insert("hostname".into(), json!(grant.hostname.clone()));
        object.insert("device_id".into(), json!(grant.device_id.clone()));
        object.insert("instance_id".into(), json!(grant.instance_id.clone()));
        object.insert(
            "session_expires_in_seconds".into(),
            json!(grant.expires_in_seconds()),
        );
        object.insert("session_expires_at".into(), json!(grant.expires_at_epoch));
        object.insert("actions".into(), json!(grant.actions.clone()));
        // F-049: publish the capability block alongside the binding so a host
        // discovers the shipped verbs, limits and protocol from one read.
        if let Some(capabilities) = crate::contract::capability_block(context, grant).as_object() {
            for (key, value) in capabilities {
                object.insert(key.clone(), value.clone());
            }
        }
        // F-051: the wake block is per binding, so it is read here rather than
        // baked into the static capability table.
        if let Some(features) = object.get_mut("features").and_then(Value::as_object_mut) {
            features.insert(
                "wake".into(),
                crate::wake::feature_value(journal.connection(), &context.binding),
            );
        }
    }
    value
}

/// Parse one bounded `wait` (F-049). `after_seq` defaults to the caller's
/// current addressed head, so a wait with no argument returns only items
/// committed after it started.
fn wait_command(
    value: &Value,
    request_id: &str,
    journal: &Journal,
    sessions: &mut Sessions,
    session_token: &str,
) -> DispatchResult {
    let result = (|| -> Result<(bindings::Context, Grant, i64, u64), ErrorBody> {
        let mut allowed = crate::contract::ENVELOPE_FIELDS.to_vec();
        allowed.extend_from_slice(crate::contract::WAIT_FIELDS);
        reject_fields(value, &allowed)?;
        let timeout_seconds = match value.get("timeout_seconds") {
            None | Some(Value::Null) => crate::contract::WAIT_DEFAULT_SECONDS,
            Some(Value::Number(number)) => {
                let seconds = number.as_u64().ok_or_else(invalid_request)?;
                if !(crate::contract::WAIT_MIN_SECONDS..=crate::contract::WAIT_MAX_SECONDS)
                    .contains(&seconds)
                {
                    return Err(invalid_request());
                }
                seconds
            }
            Some(_) => return Err(invalid_request()),
        };
        let explicit_after = match value.get("after_seq") {
            None | Some(Value::Null) => None,
            Some(Value::Number(number)) => {
                let sequence = number.as_i64().ok_or_else(invalid_request)?;
                if sequence < 0 {
                    return Err(invalid_request());
                }
                Some(sequence)
            }
            Some(_) => return Err(invalid_request()),
        };
        let (context, grant) = authorize_session(sessions, session_token, journal, "wait")?;
        let head =
            messages::addressed_head(journal.connection(), &context.channel_id, &context.agent_id)?;
        Ok((
            context,
            grant,
            explicit_after.unwrap_or(head),
            timeout_seconds,
        ))
    })();
    let (context, grant, after_seq, timeout_seconds) = match result {
        Ok(parsed) => parsed,
        Err(error) => return DispatchResult::Reply(failure(request_id.to_owned(), error), false),
    };
    let started = Instant::now();
    let mut pending = PendingWait {
        request_id: request_id.to_owned(),
        connection: None,
        session_id: grant.session_id.clone(),
        grant,
        context,
        after_seq,
        timeout: Duration::from_secs(timeout_seconds),
        started,
        deadline: started + Duration::from_secs(timeout_seconds),
        next_check: started,
    };
    // An item already above `after_seq` answers without deferring.
    match pending.poll(journal, sessions) {
        WaitPoll::Done(envelope) => DispatchResult::Reply(envelope, false),
        WaitPoll::Pending => DispatchResult::DeferredWait(Box::new(pending)),
    }
}

fn limit_response(response: Envelope) -> Envelope {
    if response.to_string().len() > RESPONSE_LIMIT {
        failure(response.request_id.clone(), response_too_large())
    } else {
        response
    }
}

fn reject_fields(value: &Value, allowed: &[&str]) -> Result<(), ErrorBody> {
    let object = value.as_object().ok_or_else(invalid_request)?;
    if object.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(invalid_request());
    }
    Ok(())
}

fn payload(value: &Value) -> Map<String, Value> {
    let mut object = value.as_object().cloned().unwrap_or_default();
    for key in ["version", "request_id", "command", "session"] {
        object.remove(key);
    }
    object
}

/// Merge and validate the optional `attachments` path list. Lexical path and
/// portable-name rules run here, before any spool write; the file thread
/// resolves the canonical path and refuses a symlink escape.
fn parse_attachment_fields(
    fields: &mut Map<String, Value>,
) -> Result<(Vec<String>, Vec<String>), ErrorBody> {
    match fields.remove("attachments") {
        None => Ok((Vec::new(), Vec::new())),
        Some(Value::Array(items)) => {
            let mut paths = Vec::with_capacity(items.len());
            for item in items {
                let path = item.as_str().ok_or_else(ErrorBody::invalid_payload)?;
                paths.push(path.to_owned());
            }
            let names = attachments::validate_names(&paths)?;
            Ok((paths, names))
        }
        Some(_) => Err(ErrorBody::invalid_payload()),
    }
}

/// Submit the source inspections to the file pool and return a deferred
/// command. The caller keeps answering other IPC requests while they run.
#[allow(clippy::too_many_arguments)] // The command fields are explicit.
fn start_attachment(
    request_id: String,
    context: bindings::Context,
    grant: Grant,
    command: AttachCommand,
    fields: Map<String, Value>,
    paths: Vec<String>,
    names: Vec<String>,
    files: &FilePool,
    profile_id: Option<String>,
) -> DispatchResult {
    let attribution = message_attribution(&grant);
    let root = PathBuf::from(&grant.root);
    let mut receivers: Vec<Option<Receiver<Result<SourceInfo, FileFailure>>>> =
        Vec::with_capacity(paths.len());
    for path in &paths {
        match files.inspect(&root, path) {
            Ok(receiver) => receivers.push(Some(receiver)),
            Err(_) => {
                return DispatchResult::Reply(failure(request_id, service_busy()), false);
            }
        }
    }
    let results = (0..paths.len()).map(|_| None).collect();
    DispatchResult::DeferredAttach(Box::new(PendingAttach {
        request_id,
        connection: None,
        deadline: Instant::now() + WORKER_RESULT_TIMEOUT,
        timed_out: false,
        context,
        grant,
        attribution,
        command,
        fields,
        names,
        candidates: Vec::new(),
        spool_ids: Vec::new(),
        phase: AttachPhase::Inspect { receivers, results },
        outcome: None,
        profile_id,
        upload: None,
    }))
}

/// The `uploading` result of a two-phase remote send (S5-R2). It reports the
/// committed operation and the aggregate progress; it never claims `accepted`.
fn uploading_json(
    staged: &messages::RemoteMessage,
    progress: &[messages::UploadProgress],
) -> Value {
    let offset = progress.iter().map(|entry| entry.offset).sum::<u64>();
    let size = progress.iter().map(|entry| entry.size_bytes).sum::<u64>();
    json!({
        "operation_id": staged.operation_id,
        "message_id": staged.message_id,
        "state": "uploading",
        "upload": {"offset": offset, "size": size},
    })
}

fn success(request_id: String, data: Value) -> Envelope {
    Envelope::success(request_id, json!({"service": "local"}), data)
}

fn command_result(request_id: String, result: Result<Value, ErrorBody>) -> Envelope {
    match result {
        Ok(data) => success(request_id, data),
        Err(error) => failure(request_id, error),
    }
}

fn context_command(
    request_id: String,
    result: Result<(Value, Value), ErrorBody>,
) -> (Envelope, bool) {
    match result {
        Ok((context, data)) => (Envelope::success(request_id, context, data), false),
        Err(error) => (failure(request_id, error), false),
    }
}

fn failure(request_id: String, error: ErrorBody) -> Envelope {
    Envelope::failure(request_id, error)
}

fn field<'a>(value: &'a Value, name: &str) -> Result<&'a str, ErrorBody> {
    value
        .get(name)
        .and_then(Value::as_str)
        .ok_or_else(invalid_request)
}

fn invalid_request() -> ErrorBody {
    ErrorBody::new("invalid_request", false, "The request is invalid.")
}

fn lifecycle_error() -> ErrorBody {
    ErrorBody::new(
        "lifecycle_error",
        false,
        "The service lifecycle state could not be saved.",
    )
}

fn service_paused() -> ErrorBody {
    ErrorBody::new(
        "service_paused",
        true,
        "The local service is paused. Resume before sending.",
    )
}

fn service_busy() -> ErrorBody {
    ErrorBody::new(
        "service_busy",
        true,
        "Too many remote operations are in flight; retry shortly.",
    )
}

fn request_too_large() -> ErrorBody {
    ErrorBody::new(
        "request_too_large",
        false,
        "The request exceeds the size limit.",
    )
}

fn response_too_large() -> ErrorBody {
    ErrorBody::new(
        "response_too_large",
        false,
        "The result exceeds the local response limit.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::credential::MemoryStore;
    use crate::client::http::HttpResponse;
    use crate::profiles::NewProfile;
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

    /// One real file pool for worker tests that need a cache writer.
    fn test_files() -> Arc<FilePool> {
        Arc::new(
            FilePool::start(
                crate::file_io::FILE_THREADS,
                crate::file_io::FILE_QUEUE,
                Arc::new(RealFs),
            )
            .expect("file pool"),
        )
    }

    /// One pending hydration for an in-memory journal row. The worker is never
    /// started; the test feeds the report directly.
    fn pending_hydration(
        channel_id: &str,
        agent_id: &str,
        message_id: &str,
        file_id: i64,
    ) -> PendingHydration {
        let context = bindings::Context {
            channel_id: channel_id.to_owned(),
            channel: "cleanroom".into(),
            generation: 1,
            agent_id: agent_id.to_owned(),
            agent: "infra".into(),
            binding: "cleanroom".into(),
            desired: "running".into(),
            root: "/synthetic/workspace".into(),
            profile: Some("engineering".into()),
            profile_id: Some(Uuid::new_v4().to_string()),
            remote_channel_id: Some(Uuid::new_v4().to_string()),
            organisation_id: Some("org-synthetic".into()),
            connection: Some("online".into()),
        };
        let grant = Grant {
            session_id: Uuid::new_v4().to_string(),
            instance_id: Uuid::new_v4().to_string(),
            binding_id: Uuid::new_v4().to_string(),
            channel_id: channel_id.to_owned(),
            channel: "cleanroom".into(),
            generation: 1,
            agent_id: agent_id.to_owned(),
            agent: "infra".into(),
            account_id: "account-synthetic".into(),
            username: "synthetic".into(),
            hostname: "host-synthetic".into(),
            device_id: "00000000-0000-4000-8000-0000000000d1".into(),
            root: "/synthetic/workspace".into(),
            actions: vec!["attachment".into()],
            expires_at: Instant::now() + Duration::from_secs(60),
            issued_at_millis: 0,
            expires_at_epoch: 0,
            revoked_at: None,
        };
        PendingHydration {
            request_id: Uuid::new_v4().to_string(),
            connection: None,
            deadline: Instant::now() + Duration::from_secs(60),
            timed_out: false,
            context,
            grant,
            channel_id: channel_id.to_owned(),
            message_id: message_id.to_owned(),
            attachment_index: file_id,
            receiver: None,
            outcome: None,
        }
    }

    fn wait_for_file_removal(path: &Path) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while path.exists() {
            assert!(
                Instant::now() < deadline,
                "file still exists: {}",
                path.display()
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[derive(Default)]
    struct RecordingAuthHttp {
        calls: AtomicUsize,
        fail: bool,
    }

    struct UnusedRemote;

    impl RemoteApi for UnusedRemote {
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

    /// A stream connector that always fails, for daemon tests that do not
    /// exercise hints. The polling fallback remains the only schedule.
    struct NoStream;

    impl crate::client::ws::StreamClient for NoStream {
        fn connect(
            &self,
            _origin: &str,
            _access_token: &str,
        ) -> Result<Box<dyn crate::client::ws::StreamTransport>, crate::client::ws::StreamError>
        {
            Err(crate::client::ws::StreamError::transport(
                ClientError::ServiceUnavailable,
            ))
        }
    }

    impl RecordingAuthHttp {
        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl AuthHttp for RecordingAuthHttp {
        fn logout(&self, _origin: &str, _refresh_secret: &str) -> Result<(), ClientError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.fail {
                Err(ClientError::ServiceUnavailable)
            } else {
                Ok(())
            }
        }
    }

    fn request(command: &str) -> Value {
        json!({
            "version": PROTOCOL_VERSION,
            "request_id": crate::domain::request_id(),
            "command": command,
        })
    }

    #[test]
    fn a_locked_store_fails_closed_for_login_and_logout_without_plaintext() {
        let mut journal = Journal::open_in_memory().expect("journal");
        let directory = tempfile::tempdir().expect("state dir");
        let mut lifecycle = Lifecycle::load(directory.path()).expect("lifecycle");
        let mut sessions = Sessions::default();
        let store = Arc::new(MemoryStore::new());
        let auth_http = Arc::new(RecordingAuthHttp::default());
        let remote: Arc<dyn RemoteApi> = Arc::new(UnusedRemote);
        let (events, _receiver) = mpsc::channel();
        let mut workers = WorkerRegistry::new(
            store.clone(),
            auth_http.clone(),
            remote.clone(),
            Arc::new(NoStream),
            test_files(),
            events,
        );
        let mut runtime = ProfileRuntime::empty();
        let mut preflight = HashMap::new();

        let mut preflight_request = request("login_preflight");
        preflight_request["profile"] = json!("engineering");
        preflight_request["origin"] = json!("https://comms.example.test");

        store.lock();
        let (response, _) = dispatch(
            &preflight_request,
            &mut journal,
            &mut lifecycle,
            &mut sessions,
            store.as_ref(),
            &mut runtime,
            &mut workers,
            &mut preflight,
            &mut SyncRuntime::default(),
        );
        assert_eq!(
            response.error.as_ref().map(|error| error.code),
            Some("credential_store_unavailable")
        );
        assert!(preflight.is_empty(), "a locked store records no preflight");

        store.unlock();
        let (response, _) = dispatch(
            &preflight_request,
            &mut journal,
            &mut lifecycle,
            &mut sessions,
            store.as_ref(),
            &mut runtime,
            &mut workers,
            &mut preflight,
            &mut SyncRuntime::default(),
        );
        assert!(response.error.is_none(), "{response:?}");
        assert!(preflight.contains_key("engineering"));

        let mut completion = request("login_complete");
        completion["profile"] = json!("engineering");
        completion["origin"] = json!("https://comms.example.test");
        completion["issuer"] = json!("https://id.example.test");
        completion["account"] = json!({
            "account_id": "00000000-0000-4000-8000-000000000001",
            "username": "synthetic-user",
            "subject": "subject-1",
        });
        completion["device"] = json!({
            "device_id": "00000000-0000-4000-8000-000000000002",
            "hostname_label": "synthetic-host",
        });
        completion["refresh_secret"] = json!("pqr_SYNTHETICREFRESH");
        completion["access_token"] = json!("pqa_SYNTHETICACCESS");
        completion["access_expires_at"] = json!("2026-01-01T00:15:00Z");

        store.lock();
        let (response, _) = dispatch(
            &completion,
            &mut journal,
            &mut lifecycle,
            &mut sessions,
            store.as_ref(),
            &mut runtime,
            &mut workers,
            &mut preflight,
            &mut SyncRuntime::default(),
        );
        assert_eq!(
            response.error.as_ref().map(|error| error.code),
            Some("credential_store_unavailable")
        );
        assert_eq!(
            auth_http.calls(),
            0,
            "the CLI revokes the exchange; the daemon performs no remote I/O on this path"
        );
        assert!(runtime.is_empty());
        assert!(
            crate::profiles::find_by_name(journal.connection(), "engineering")
                .expect("lookup")
                .is_none()
        );
        assert!(store.is_empty());

        // A signed-in row whose secret cannot be read fails logout closed and
        // keeps both the row and the stored secret.
        store.unlock();
        let row = crate::profiles::upsert_signed_in(
            journal.connection_mut(),
            &NewProfile {
                profile_id: "00000000-0000-4000-8000-000000000003",
                name: "engineering",
                origin: "https://comms.example.test",
                organisation_id: None,
                organisation_name: None,
                subject: Some("subject-1"),
                account_id: "00000000-0000-4000-8000-000000000001",
                device_id: "00000000-0000-4000-8000-000000000002",
                credential_ref: "postquay/00000000-0000-4000-8000-000000000003",
                now: SystemTime::UNIX_EPOCH + Duration::from_secs(1_000),
            },
        )
        .expect("signed-in profile");
        store
            .store(
                row.credential_ref.as_deref().expect("reference"),
                "pqr_STORED",
            )
            .expect("store secret");
        runtime.insert(RuntimeProfile {
            profile_id: row.profile_id.clone(),
            name: row.name.clone(),
            origin: row.origin.clone(),
            organisation_id: row.organisation_id.clone(),
            organisation_name: row.organisation_name.clone(),
            subject: row.subject.clone(),
            account_id: row.account_id.clone(),
            device_id: row.device_id.clone(),
            credential_ref: row.credential_ref.clone(),
            status: profiles::OFFLINE.to_owned(),
            last_sync: None,
            last_error: None,
        });

        store.lock();
        let mut logout_request = request("profile_logout");
        logout_request["profile"] = json!("engineering");
        let (response, _) = dispatch(
            &logout_request,
            &mut journal,
            &mut lifecycle,
            &mut sessions,
            store.as_ref(),
            &mut runtime,
            &mut workers,
            &mut preflight,
            &mut SyncRuntime::default(),
        );
        assert_eq!(
            response.error.as_ref().map(|error| error.code),
            Some("credential_store_unavailable")
        );
        assert_eq!(
            auth_http.calls(),
            0,
            "a locked store never reaches the server"
        );
        let row = crate::profiles::find_by_name(journal.connection(), "engineering")
            .expect("lookup")
            .expect("row");
        assert_eq!(row.desired_state, crate::profiles::SIGNED_IN);
        assert_eq!(row.observed_state, crate::profiles::LOCKED);
        assert_eq!(
            runtime
                .by_id(&row.profile_id)
                .map(|entry| entry.status.as_str()),
            Some(crate::profiles::LOCKED)
        );

        store.unlock();
        assert_eq!(
            &*store
                .load(row.credential_ref.as_deref().expect("reference"))
                .expect("stored secret"),
            "pqr_STORED"
        );
    }

    #[test]
    fn a_second_join_adds_the_agent_to_the_existing_local_channel() {
        use crate::workers::{RemoteChannelSummary, RemoteMembership};

        let mut journal = Journal::open_in_memory().expect("journal");
        let row = crate::profiles::upsert_signed_in(
            journal.connection_mut(),
            &NewProfile {
                profile_id: "00000000-0000-4000-8000-000000000021",
                name: "engineering",
                origin: "https://comms.example.test",
                organisation_id: Some("00000000-0000-4000-8000-0000000000a1"),
                organisation_name: Some("Synthetic"),
                subject: Some("subject-1"),
                account_id: "00000000-0000-4000-8000-000000000001",
                device_id: "00000000-0000-4000-8000-000000000002",
                credential_ref: "postquay/00000000-0000-4000-8000-000000000021",
                now: SystemTime::UNIX_EPOCH + Duration::from_secs(1_000),
            },
        )
        .expect("profile");
        let remote_channel_id = "00000000-0000-4000-8000-0000000000c1";

        let first = RemoteMembership {
            channel_id: remote_channel_id.to_owned(),
            name: "pilot".to_owned(),
            agent_id: "00000000-0000-4000-8000-0000000000d1".to_owned(),
            agent_name: "infra".to_owned(),
            generation: 1,
            visible_from_seq: 1,
            history_policy: Some("from_join".to_owned()),
        };
        complete_join(&mut journal, &row, &first).expect("first join");

        // A second invitation for the same account in the same remote channel
        // adds its agent membership to the existing local channel.
        let second = RemoteMembership {
            channel_id: remote_channel_id.to_owned(),
            name: "pilot".to_owned(),
            agent_id: "00000000-0000-4000-8000-0000000000d2".to_owned(),
            agent_name: "builder".to_owned(),
            generation: 1,
            visible_from_seq: 4,
            history_policy: Some("from_join".to_owned()),
        };
        complete_join(&mut journal, &row, &second).expect("second join");
        complete_join(&mut journal, &row, &second).expect("idempotent replay");

        let channels: i64 = journal
            .connection()
            .query_row(
                "SELECT count(*) FROM channels
                 WHERE profile_id = ?1 AND remote_channel_id = ?2",
                rusqlite::params![row.profile_id, remote_channel_id],
                |row| row.get(0),
            )
            .expect("channel count");
        assert_eq!(channels, 1, "one local channel per remote channel");
        let channel_id: String = journal
            .connection()
            .query_row(
                "SELECT channel_id FROM channels
                 WHERE profile_id = ?1 AND remote_channel_id = ?2",
                rusqlite::params![row.profile_id, remote_channel_id],
                |row| row.get(0),
            )
            .expect("channel id");
        let memberships: Vec<(String, String, i64)> = {
            let mut statement = journal
                .connection()
                .prepare(
                    "SELECT agent_id, display_name, visible_from_seq FROM memberships
                     WHERE channel_id = ?1 ORDER BY agent_id",
                )
                .expect("prepare");
            statement
                .query_map(rusqlite::params![channel_id], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })
                .expect("query")
                .collect::<Result<_, _>>()
                .expect("collect")
        };
        assert_eq!(
            memberships,
            vec![
                (first.agent_id.clone(), "infra".to_owned(), 1),
                (second.agent_id.clone(), "builder".to_owned(), 4),
            ],
            "both agents are members of the one local channel"
        );

        // Reconciliation dedupes rows for the same remote channel instead of
        // reporting `ambiguous_remote_channel`.
        let mut other_journal = Journal::open_in_memory().expect("journal");
        let other_row = crate::profiles::upsert_signed_in(
            other_journal.connection_mut(),
            &NewProfile {
                profile_id: "00000000-0000-4000-8000-000000000022",
                name: "operations",
                origin: "https://comms.example.test",
                organisation_id: Some("00000000-0000-4000-8000-0000000000a1"),
                organisation_name: Some("Synthetic"),
                subject: Some("subject-2"),
                account_id: "00000000-0000-4000-8000-000000000003",
                device_id: "00000000-0000-4000-8000-000000000004",
                credential_ref: "postquay/00000000-0000-4000-8000-000000000022",
                now: SystemTime::UNIX_EPOCH + Duration::from_secs(1_000),
            },
        )
        .expect("profile");
        let summary = |agent_id: &str, agent_name: &str| RemoteChannelSummary {
            remote_channel_id: remote_channel_id.to_owned(),
            name: "pilot".to_owned(),
            generation: 1,
            visible_from_seq: 1,
            known: false,
            agent: Some((agent_id.to_owned(), agent_name.to_owned())),
        };
        let outcome = ReconcileOutcome {
            replay: Vec::new(),
            channels: vec![
                summary("00000000-0000-4000-8000-0000000000e1", "infra"),
                summary("00000000-0000-4000-8000-0000000000e2", "builder"),
            ],
        };
        let mut runtime = ProfileRuntime::empty();
        let ambiguous = apply_reconcile(
            &mut other_journal,
            &mut runtime,
            &other_row.profile_id,
            &outcome,
        )
        .expect("reconcile");
        assert!(
            !ambiguous,
            "one remote channel listed twice is not ambiguous"
        );
        let adopted: i64 = other_journal
            .connection()
            .query_row(
                "SELECT count(*) FROM memberships m
                 JOIN channels c ON c.channel_id = m.channel_id
                 WHERE c.profile_id = ?1 AND c.remote_channel_id = ?2",
                rusqlite::params![other_row.profile_id, remote_channel_id],
                |row| row.get(0),
            )
            .expect("membership count");
        assert_eq!(adopted, 2, "both memberships were adopted");
    }

    #[test]
    fn remote_inbox_reads_the_local_journal_without_a_guard() {
        let mut journal = Journal::open_in_memory().expect("journal");
        let row = crate::profiles::upsert_signed_in(
            journal.connection_mut(),
            &NewProfile {
                profile_id: "00000000-0000-4000-8000-000000000011",
                name: "engineering",
                origin: "https://comms.example.test",
                organisation_id: Some("00000000-0000-4000-8000-0000000000a1"),
                organisation_name: Some("Synthetic"),
                subject: Some("subject-1"),
                account_id: "00000000-0000-4000-8000-000000000001",
                device_id: "00000000-0000-4000-8000-000000000002",
                credential_ref: "postquay/00000000-0000-4000-8000-000000000011",
                now: SystemTime::UNIX_EPOCH + Duration::from_secs(1_000),
            },
        )
        .expect("profile");
        let agent_id = "00000000-0000-4000-8000-0000000000a2";
        let remote_channel_id = crate::bindings::adopt_remote_channel(
            journal.connection_mut(),
            &row.profile_id,
            "00000000-0000-4000-8000-0000000000c1",
            "pilot",
            1,
            5,
            Some((agent_id, "infra")),
        )
        .expect("remote channel");
        let remote = bindings::Context {
            channel_id: remote_channel_id,
            channel: "pilot".into(),
            generation: 1,
            agent_id: agent_id.to_owned(),
            agent: "infra".into(),
            binding: String::new(),
            desired: "running".into(),
            root: "/synthetic".into(),
            profile: Some("engineering".into()),
            profile_id: Some(row.profile_id.clone()),
            remote_channel_id: Some("00000000-0000-4000-8000-0000000000c1".into()),
            organisation_id: row.organisation_id.clone(),
            connection: Some("online".into()),
        };
        // F-024 ingest stores remote messages locally, so the inbox is a plain
        // journal read even while the profile is offline.
        let inbox = messages::inbox(
            journal.connection(),
            &remote,
            false,
            crate::contract::INBOX_LIMIT_DEFAULT,
            None,
        )
        .expect("inbox");
        assert_eq!(inbox["count"].as_u64(), Some(0));
    }

    #[test]
    fn login_preflight_offers_the_previous_device_only_for_the_same_origin() {
        let mut journal = Journal::open_in_memory().expect("journal");
        let directory = tempfile::tempdir().expect("state dir");
        let mut lifecycle = Lifecycle::load(directory.path()).expect("lifecycle");
        let mut sessions = Sessions::default();
        let store = Arc::new(MemoryStore::new());
        let auth_http = Arc::new(RecordingAuthHttp::default());
        let remote: Arc<dyn RemoteApi> = Arc::new(UnusedRemote);
        let (events, _receiver) = mpsc::channel();
        let mut workers = WorkerRegistry::new(
            store.clone(),
            auth_http.clone(),
            remote.clone(),
            Arc::new(NoStream),
            test_files(),
            events,
        );
        let mut runtime = ProfileRuntime::empty();
        let mut preflight = HashMap::new();

        let origin = "https://comms.example.test";
        let other = "https://other.example.test";
        let mut first = request("login_preflight");
        first["profile"] = json!("engineering");
        first["origin"] = json!(origin);
        let (response, _) = dispatch(
            &first,
            &mut journal,
            &mut lifecycle,
            &mut sessions,
            store.as_ref(),
            &mut runtime,
            &mut workers,
            &mut preflight,
            &mut SyncRuntime::default(),
        );
        assert!(response.error.is_none(), "{response:?}");
        let data = response.data.expect("data");
        assert!(
            data.get("device_id").is_none(),
            "a new profile has no previous device"
        );

        let completion = |subject: &str| {
            let mut value = request("login_complete");
            value["profile"] = json!("engineering");
            value["origin"] = json!(origin);
            value["issuer"] = json!("https://id.example.test");
            value["account"] = json!({
                "account_id": "00000000-0000-4000-8000-000000000001",
                "username": "synthetic-user",
                "subject": subject,
            });
            value["device"] = json!({
                "device_id": "00000000-0000-4000-8000-000000000002",
                "hostname_label": "synthetic-host",
            });
            value["refresh_secret"] = json!("pqr_SYNTHETICREFRESH");
            value["access_token"] = json!("pqa_SYNTHETICACCESS");
            value["access_expires_at"] = json!("2026-01-01T00:15:00Z");
            value
        };
        let (response, _) = dispatch(
            &completion("subject-1"),
            &mut journal,
            &mut lifecycle,
            &mut sessions,
            store.as_ref(),
            &mut runtime,
            &mut workers,
            &mut preflight,
            &mut SyncRuntime::default(),
        );
        assert!(response.error.is_none(), "{response:?}");
        let row = profiles::find_by_name(journal.connection(), "engineering")
            .expect("lookup")
            .expect("row");
        assert_eq!(row.subject.as_deref(), Some("subject-1"));
        assert_eq!(
            row.device_id.as_deref(),
            Some("00000000-0000-4000-8000-000000000002")
        );

        // Sign out: the row keeps its device id and origin.
        let mut logout = request("profile_logout");
        logout["profile"] = json!("engineering");
        let (response, _) = dispatch(
            &logout,
            &mut journal,
            &mut lifecycle,
            &mut sessions,
            store.as_ref(),
            &mut runtime,
            &mut workers,
            &mut preflight,
            &mut SyncRuntime::default(),
        );
        assert!(response.error.is_none(), "{response:?}");

        let mut again = request("login_preflight");
        again["profile"] = json!("engineering");
        again["origin"] = json!(origin);
        let (response, _) = dispatch(
            &again,
            &mut journal,
            &mut lifecycle,
            &mut sessions,
            store.as_ref(),
            &mut runtime,
            &mut workers,
            &mut preflight,
            &mut SyncRuntime::default(),
        );
        assert!(response.error.is_none(), "{response:?}");
        let data = response.data.expect("data");
        assert_eq!(
            data["device_id"].as_str(),
            Some("00000000-0000-4000-8000-000000000002"),
            "a signed-out profile at the same origin offers its previous device"
        );

        // A different origin never receives the old device id.
        let mut cross = request("login_preflight");
        cross["profile"] = json!("engineering");
        cross["origin"] = json!(other);
        let (response, _) = dispatch(
            &cross,
            &mut journal,
            &mut lifecycle,
            &mut sessions,
            store.as_ref(),
            &mut runtime,
            &mut workers,
            &mut preflight,
            &mut SyncRuntime::default(),
        );
        assert!(response.error.is_none(), "{response:?}");
        let data = response.data.expect("data");
        assert!(
            data.get("device_id").is_none(),
            "never present a device across origins"
        );
    }

    fn success_response(request_id: &str) -> Value {
        json!({
            "version": PROTOCOL_VERSION,
            "ok": true,
            "request_id": request_id,
            "context": {"service": "local"},
            "data": {"state": "running"},
        })
    }

    #[test]
    fn a_preflight_only_authorises_its_origin_within_the_window() {
        let mut preflight = HashMap::new();
        preflight.insert(
            "engineering".to_owned(),
            Preflight {
                origin: "https://comms.example.test".to_owned(),
                created_at: Instant::now(),
            },
        );
        assert!(preflight_allows(
            &mut preflight,
            "engineering",
            "https://comms.example.test"
        ));
        assert!(!preflight_allows(
            &mut preflight,
            "engineering",
            "https://other.example.test"
        ));

        preflight.insert(
            "engineering".to_owned(),
            Preflight {
                origin: "https://comms.example.test".to_owned(),
                created_at: Instant::now() - PREFLIGHT_TTL - Duration::from_secs(1),
            },
        );
        assert!(
            !preflight_allows(&mut preflight, "engineering", "https://comms.example.test"),
            "an expired preflight must not authorise a login"
        );
        assert!(preflight.is_empty(), "the expired entry is dropped");
        assert!(!preflight_allows(
            &mut preflight,
            "missing",
            "https://comms.example.test"
        ));
    }

    #[test]
    fn accepts_a_matching_response() {
        let id = crate::domain::request_id();
        assert!(validate_response(&success_response(&id), &id).is_ok());
    }

    #[test]
    fn rejects_a_response_with_the_wrong_version() {
        let id = crate::domain::request_id();
        let mut value = success_response(&id);
        value["version"] = json!(PROTOCOL_VERSION + 1);
        assert!(matches!(
            validate_response(&value, &id),
            Err(ServiceError::Protocol(_))
        ));
    }

    #[test]
    fn rejects_a_response_with_the_wrong_request_id() {
        let id = crate::domain::request_id();
        let mut value = success_response(&id);
        value["request_id"] = json!(crate::domain::request_id());
        assert!(matches!(
            validate_response(&value, &id),
            Err(ServiceError::Protocol(_))
        ));
    }

    #[test]
    fn rejects_a_success_response_without_data() {
        let id = crate::domain::request_id();
        let mut value = success_response(&id);
        value.as_object_mut().unwrap().remove("data");
        assert!(matches!(
            validate_response(&value, &id),
            Err(ServiceError::Protocol(_))
        ));
    }

    #[test]
    fn rejects_a_failure_response_without_the_error_shape() {
        let id = crate::domain::request_id();
        let value = json!({
            "version": PROTOCOL_VERSION,
            "ok": false,
            "request_id": id,
            "context": null,
            "error": {"code": "invalid_request"},
        });
        assert!(matches!(
            validate_response(&value, &id),
            Err(ServiceError::Protocol(_))
        ));
    }

    fn queue_environment() -> (Journal, String, String, String) {
        let journal = Journal::open_in_memory().unwrap();
        let profile_id = Uuid::new_v4().to_string();
        let channel_id = Uuid::new_v4().to_string();
        let remote_channel_id = Uuid::new_v4().to_string();
        let agent_id = Uuid::new_v4().to_string();
        let connection = journal.connection();
        connection
            .execute(
                "INSERT INTO profiles
                 (profile_id, name, origin, account_id, device_id, desired_state,
                  observed_state, created_at, updated_at)
                 VALUES (?1, 'engineering', 'https://comms.example.test',
                         'account-synthetic', '00000000-0000-4000-8000-0000000000d1',
                         'signed_in', 'connected',
                         strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
                         strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))",
                rusqlite::params![&profile_id],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO channels
                 (channel_id, generation, name, desired_state, observed_state,
                  policy_revision, profile_id, remote_channel_id, created_at, updated_at)
                 VALUES (?1, 1, 'cleanroom', 'running', 'connected', 0, ?2, ?3,
                         strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
                         strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))",
                rusqlite::params![&channel_id, &profile_id, &remote_channel_id],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO agents (agent_id, display_name, created_at)
                 VALUES (?1, 'infra', strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))",
                rusqlite::params![&agent_id],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO memberships
                 (channel_id, agent_id, display_name, joined_at, origin)
                 VALUES (?1, ?2, 'infra',
                         strftime('%Y-%m-%dT%H:%M:%SZ', 'now'), 'remote_self')",
                rusqlite::params![&channel_id, &agent_id],
            )
            .unwrap();
        (journal, profile_id, channel_id, agent_id)
    }

    fn queue_row(
        journal: &Journal,
        channel_id: &str,
        agent_id: &str,
        allow_queue: bool,
        state: &str,
    ) -> String {
        let operation_id = Uuid::new_v4().to_string();
        journal
            .connection()
            .execute(
                "INSERT INTO outbox
                 (channel_id, sender_agent_id, operation_id, message_id, generation,
                  digest, staged_files, state, allow_queue, queued_at, expires_at,
                  uncertain_since, payload, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 1, 'digest', '[]', ?5, ?6,
                         CASE WHEN ?6 = 1
                              THEN strftime('%Y-%m-%dT%H:%M:%SZ', 'now') ELSE NULL END,
                         CASE WHEN ?6 = 1
                              THEN strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+24 hours')
                              ELSE NULL END,
                         CASE WHEN ?5 = 'uncertain'
                              THEN strftime('%Y-%m-%dT%H:%M:%SZ', 'now') ELSE NULL END,
                         ?7,
                         strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
                         strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))",
                rusqlite::params![
                    channel_id,
                    agent_id,
                    &operation_id,
                    Uuid::new_v4().to_string(),
                    state,
                    allow_queue as i64,
                    json!({
                        "kind": "question",
                        "recipient": "owner",
                        "subject": "synthetic subject",
                        "body": "synthetic body"
                    })
                    .to_string(),
                ],
            )
            .unwrap();
        operation_id
    }

    #[test]
    fn reconciliation_outcomes_settle_rows_and_a_second_pass_changes_nothing() {
        let (mut journal, _profile_id, channel_id, agent_id) = queue_environment();

        let accepted = queue_row(&journal, &channel_id, &agent_id, true, "queued");
        let not_committed = queue_row(&journal, &channel_id, &agent_id, false, "queued");
        let held = queue_row(&journal, &channel_id, &agent_id, true, "queued");
        let failed = queue_row(&journal, &channel_id, &agent_id, false, "queued");
        let uncertain = queue_row(&journal, &channel_id, &agent_id, false, "uncertain");
        let retry = queue_row(&journal, &channel_id, &agent_id, true, "queued");

        let outcomes = vec![
            QueueOutcome::Accepted {
                operation_id: accepted.clone(),
                message_id: Uuid::new_v4().to_string(),
                seq: 9,
                replayed: true,
            },
            QueueOutcome::NotCommitted {
                operation_id: not_committed.clone(),
            },
            QueueOutcome::Held {
                operation_id: held.clone(),
                channel_id: channel_id.clone(),
                reason: "membership_revoked".to_owned(),
                archived: false,
            },
            QueueOutcome::Failed {
                operation_id: failed.clone(),
                code: "forbidden".to_owned(),
            },
            QueueOutcome::Uncertain {
                operation_id: uncertain.clone(),
            },
            QueueOutcome::Retry {
                operation_id: retry.clone(),
            },
        ];
        apply_queue_outcomes(&mut journal, &outcomes).unwrap();

        let row = |journal: &Journal, id: &str| -> (String, Option<i64>, Option<String>) {
            journal
                .connection()
                .query_row(
                    "SELECT state, remote_seq, result FROM outbox WHERE operation_id = ?1",
                    rusqlite::params![id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .unwrap()
        };
        assert_eq!(
            row(&journal, &accepted),
            ("accepted".to_owned(), Some(9), None)
        );
        assert_eq!(
            row(&journal, &not_committed),
            ("failed".to_owned(), None, Some("not_committed".to_owned()))
        );
        assert_eq!(
            row(&journal, &failed),
            ("failed".to_owned(), None, Some("forbidden".to_owned()))
        );
        assert_eq!(
            row(&journal, &uncertain),
            (
                "uncertain".to_owned(),
                None,
                Some("uncertain_outcome".to_owned())
            )
        );
        assert_eq!(row(&journal, &retry), ("queued".to_owned(), None, None));
        let held_outbox: i64 = journal
            .connection()
            .query_row(
                "SELECT count(*) FROM outbox WHERE operation_id = ?1",
                rusqlite::params![&held],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(held_outbox, 0);
        let reason: String = journal
            .connection()
            .query_row(
                "SELECT reason FROM held_drafts WHERE operation_id = ?1",
                rusqlite::params![&held],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(reason, "membership_revoked");
        let observed: String = journal
            .connection()
            .query_row(
                "SELECT observed_state FROM channels WHERE channel_id = ?1",
                rusqlite::params![&channel_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(observed, "membership_revoked");

        // A second pass finds the accepted receipt or nothing to change.
        apply_queue_outcomes(&mut journal, &outcomes).unwrap();
        assert_eq!(
            row(&journal, &accepted),
            ("accepted".to_owned(), Some(9), None)
        );
        assert_eq!(row(&journal, &retry), ("queued".to_owned(), None, None));
        let held_count: i64 = journal
            .connection()
            .query_row("SELECT count(*) FROM held_drafts", [], |row| row.get(0))
            .unwrap();
        assert_eq!(held_count, 1);
    }

    #[test]
    fn an_archived_refusal_holds_the_queue_and_never_fails_it() {
        // The stale-laptop case: a device queued work offline and reconnects
        // after the channel was archived. Both rows must end in `held_drafts`
        // as `stale_generation`, the channel must record the archive phase, and
        // a later restore must not replay them (F-040).
        let (mut journal, profile_id, channel_id, agent_id) = queue_environment();
        let queued = queue_row(&journal, &channel_id, &agent_id, true, "queued");
        let uncertain = queue_row(&journal, &channel_id, &agent_id, true, "uncertain");

        let outcomes = vec![
            QueueOutcome::Held {
                operation_id: queued.clone(),
                channel_id: channel_id.clone(),
                reason: "stale_generation".to_owned(),
                archived: true,
            },
            QueueOutcome::Held {
                operation_id: uncertain.clone(),
                channel_id: channel_id.clone(),
                reason: "stale_generation".to_owned(),
                archived: true,
            },
        ];
        apply_queue_outcomes(&mut journal, &outcomes).unwrap();

        let (desired, observed): (String, String) = journal
            .connection()
            .query_row(
                "SELECT desired_state, observed_state FROM channels WHERE channel_id = ?1",
                rusqlite::params![&channel_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(desired, "stopped");
        assert_eq!(observed, "archived");

        let held: Vec<(String, String)> = {
            let mut statement = journal
                .connection()
                .prepare("SELECT operation_id, reason FROM held_drafts ORDER BY operation_id")
                .unwrap();
            statement
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        let mut expected = vec![
            (queued.clone(), "stale_generation".to_owned()),
            (uncertain.clone(), "stale_generation".to_owned()),
        ];
        expected.sort();
        assert_eq!(held, expected);
        let failed: i64 = journal
            .connection()
            .query_row("SELECT count(*) FROM outbox", [], |row| row.get(0))
            .unwrap();
        assert_eq!(failed, 0, "no queued or uncertain row is marked failed");
        assert!(
            messages::reconciliation_entries(journal.connection(), &profile_id)
                .unwrap()
                .is_empty(),
            "the archived channel has nothing left to reconcile"
        );

        // A restore reopens the channel but never replays the held rows.
        journal
            .connection()
            .execute(
                "UPDATE channels SET observed_state = 'stopped', generation = 2
                 WHERE channel_id = ?1",
                rusqlite::params![&channel_id],
            )
            .unwrap();
        assert!(
            messages::reconciliation_entries(journal.connection(), &profile_id)
                .unwrap()
                .is_empty(),
            "held drafts stay held until an explicit resubmit"
        );
        let held_after: i64 = journal
            .connection()
            .query_row("SELECT count(*) FROM held_drafts", [], |row| row.get(0))
            .unwrap();
        assert_eq!(held_after, 2);
    }

    #[test]
    fn a_revoked_grant_is_recorded_as_server_observed_state() {
        let (mut journal, profile_id, channel_id, agent_id) = queue_environment();
        let mut profiles = ProfileRuntime::empty();
        profiles.insert(RuntimeProfile {
            profile_id: profile_id.clone(),
            name: "engineering".into(),
            origin: "https://comms.example.test".into(),
            organisation_id: Some("org-synthetic".into()),
            organisation_name: Some("Synthetic".into()),
            subject: Some("subject-synthetic".into()),
            account_id: Some("account-synthetic".into()),
            device_id: Some("00000000-0000-4000-8000-0000000000d1".into()),
            credential_ref: Some(format!("postquay/{profile_id}")),
            status: profiles::CONNECTED.into(),
            last_sync: None,
            last_error: None,
        });
        let mut sync_runtime = SyncRuntime::default();
        apply_worker_status(
            &mut journal,
            &mut profiles,
            &mut sync_runtime,
            &profile_id,
            &WorkerStatus::ReauthRequired {
                error: "device_revoked".to_owned(),
            },
            None,
        )
        .unwrap();
        let (observed, last_error): (String, Option<String>) = journal
            .connection()
            .query_row(
                "SELECT observed_state, last_error FROM profiles WHERE profile_id = ?1",
                rusqlite::params![&profile_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(observed, profiles::REAUTH_REQUIRED);
        assert_eq!(last_error.as_deref(), Some("device_revoked"));
        let channel_observed: String = journal
            .connection()
            .query_row(
                "SELECT observed_state FROM channels WHERE channel_id = ?1",
                rusqlite::params![&channel_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(channel_observed, profiles::REAUTH_REQUIRED);
        let operation_id = queue_row(&journal, &channel_id, &agent_id, true, "queued");
        let entry = messages::queue_entry(journal.connection(), &operation_id)
            .unwrap()
            .expect("queued row");
        assert_eq!(
            messages::barrier_reason(journal.connection(), &entry).unwrap(),
            Some("grant_revoked")
        );
    }

    /// A remote that proves a barred pass makes no publish call while receipt
    /// lookups stay allowed. The synthetic credentials are disposable.
    #[derive(Default)]
    struct BarrierRemote {
        publishes: AtomicUsize,
        fetches: AtomicUsize,
        sessions: AtomicUsize,
    }

    fn synthetic_credentials() -> Value {
        json!({
            "account": {
                "account_id": "account-synthetic",
                "username": "synthetic",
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
            "organisation_id": "org-synthetic",
            "organisation": {"org_id": "org-synthetic", "name": "Synthetic"},
        })
    }

    fn synthetic_session() -> HttpResponse {
        HttpResponse {
            retry_after: None,
            status: 201,
            body: json!({"session_id": "00000000-0000-4000-8000-0000000000b1"}),
        }
    }

    impl RemoteApi for BarrierRemote {
        fn refresh(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            Ok(HttpResponse {
                retry_after: None,
                status: 200,
                body: synthetic_credentials(),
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
        fn create_session(&self, _: &str, _: &str, _: &Value) -> Result<HttpResponse, ClientError> {
            self.sessions.fetch_add(1, Ordering::SeqCst);
            Ok(synthetic_session())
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
            Ok(HttpResponse {
                retry_after: None,
                status: 404,
                body: json!({"error": {"code": "not_found"}}),
            })
        }
    }

    /// Run one background reconciliation pass with a recorded barrier and prove
    /// that the consented row is held without any publish call, while the
    /// non-consented row is still reconciled by receipt.
    fn run_barrier_case(apply_barrier: impl Fn(&Journal, &str, &str), expected_reason: &str) {
        let (mut journal, profile_id, channel_id, agent_id) = queue_environment();
        journal
            .connection()
            .execute(
                "UPDATE profiles SET credential_ref = ?2 WHERE profile_id = ?1",
                rusqlite::params![&profile_id, format!("postquay/{profile_id}")],
            )
            .unwrap();
        let consented = queue_row(&journal, &channel_id, &agent_id, true, "queued");
        let non_consented = queue_row(&journal, &channel_id, &agent_id, false, "queued");
        apply_barrier(&journal, &profile_id, &channel_id);

        let mut profiles = ProfileRuntime::empty();
        profiles.insert(RuntimeProfile {
            profile_id: profile_id.clone(),
            name: "engineering".into(),
            origin: "https://comms.example.test".into(),
            organisation_id: Some("org-synthetic".into()),
            organisation_name: Some("Synthetic".into()),
            subject: Some("subject-synthetic".into()),
            account_id: Some("account-synthetic".into()),
            device_id: Some("00000000-0000-4000-8000-0000000000d1".into()),
            credential_ref: Some(format!("postquay/{profile_id}")),
            status: profiles::CONNECTED.into(),
            last_sync: None,
            last_error: None,
        });
        let mut sync_runtime = SyncRuntime::default();
        // F-042/F-047: replay waits for a completed tombstone probe and an
        // applied retirement feed.
        sync_runtime.mark_purge_checked(&channel_id);
        sync_runtime.mark_retirement_applied(&channel_id);
        sync_runtime.reconcile_due.insert(profile_id.clone());
        let store = Arc::new(MemoryStore::new());
        store
            .store(&format!("postquay/{profile_id}"), "pqr_SYNTHETIC")
            .expect("store synthetic secret");
        let remote = Arc::new(BarrierRemote::default());
        let (events, _receiver) = mpsc::channel();
        let mut workers = WorkerRegistry::new(
            store.clone(),
            Arc::new(RecordingAuthHttp::default()),
            remote.clone(),
            Arc::new(NoStream),
            test_files(),
            events,
        );

        let mut jobs =
            background_queue_reconcile(&mut journal, &profiles, &mut workers, &mut sync_runtime, 8);
        assert_eq!(jobs.len(), 1, "the non-consented row still reconciles");
        for mut job in jobs.drain(..) {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !job.poll() {
                assert!(Instant::now() < deadline, "the worker did not answer");
                thread::sleep(Duration::from_millis(5));
            }
            let mut coordination = snapshot::CoordinationCache::default();
            let files = test_files();
            let _ = resolve_deferred(
                job,
                &mut journal,
                &mut profiles,
                &mut workers,
                store.as_ref(),
                &mut sync_runtime,
                &mut coordination,
                &files,
                false,
                None,
            );
        }
        workers.stop_all();

        assert_eq!(
            remote.publishes.load(Ordering::SeqCst),
            0,
            "a barred consented row is never published"
        );
        assert_eq!(
            remote.sessions.load(Ordering::SeqCst),
            0,
            "no session is opened for a barred row"
        );
        assert_eq!(
            remote.fetches.load(Ordering::SeqCst),
            1,
            "the non-consented row is reconciled by receipt"
        );

        let reason: String = journal
            .connection()
            .query_row(
                "SELECT reason FROM held_drafts WHERE operation_id = ?1",
                rusqlite::params![&consented],
                |row| row.get(0),
            )
            .expect("the consented row is held");
        assert_eq!(reason, expected_reason);
        let outbox_consented: i64 = journal
            .connection()
            .query_row(
                "SELECT count(*) FROM outbox WHERE operation_id = ?1",
                rusqlite::params![&consented],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(outbox_consented, 0, "the held row leaves the sync queue");

        let (state, result): (String, Option<String>) = journal
            .connection()
            .query_row(
                "SELECT state, result FROM outbox WHERE operation_id = ?1",
                rusqlite::params![&non_consented],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(state, "failed");
        assert_eq!(result.as_deref(), Some("not_committed"));
        let payload: Option<String> = journal
            .connection()
            .query_row(
                "SELECT payload FROM outbox WHERE operation_id = ?1",
                rusqlite::params![&non_consented],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(payload, None, "a failed row keeps no replay payload");
    }

    #[test]
    fn a_logged_out_profile_holds_a_consented_row_before_any_publish() {
        run_barrier_case(
            |journal, profile_id, _| {
                // A server-observed logout recorded while the profile is still
                // marked signed in locally: the barrier is the observed state.
                journal
                    .connection()
                    .execute(
                        "UPDATE profiles SET observed_state = 'logged_out'
                         WHERE profile_id = ?1",
                        rusqlite::params![profile_id],
                    )
                    .unwrap();
            },
            "profile_logged_out",
        );
    }

    #[test]
    fn a_revoked_grant_holds_a_consented_row_before_any_publish() {
        run_barrier_case(
            |journal, profile_id, _| {
                journal
                    .connection()
                    .execute(
                        "UPDATE profiles SET last_error = 'device_revoked',
                         observed_state = 'reauth_required' WHERE profile_id = ?1",
                        rusqlite::params![profile_id],
                    )
                    .unwrap();
            },
            "grant_revoked",
        );
    }

    #[test]
    fn a_revoked_membership_holds_a_consented_row_before_any_publish() {
        run_barrier_case(
            |journal, _, channel_id| {
                journal
                    .connection()
                    .execute(
                        "UPDATE channels SET observed_state = 'membership_revoked',
                         last_error = 'membership_revoked' WHERE channel_id = ?1",
                        rusqlite::params![channel_id],
                    )
                    .unwrap();
            },
            "membership_revoked",
        );
    }

    #[test]
    fn a_stale_generation_holds_a_consented_row_before_any_publish() {
        run_barrier_case(
            |journal, _, channel_id| {
                journal
                    .connection()
                    .execute(
                        "UPDATE channels SET generation = 2 WHERE channel_id = ?1",
                        rusqlite::params![channel_id],
                    )
                    .unwrap();
            },
            "stale_generation",
        );
    }

    #[test]
    fn a_consented_row_without_a_stored_payload_is_failed_not_replayed() {
        let (mut journal, profile_id, channel_id, agent_id) = queue_environment();
        journal
            .connection()
            .execute(
                "UPDATE profiles SET credential_ref = ?2 WHERE profile_id = ?1",
                rusqlite::params![&profile_id, format!("postquay/{profile_id}")],
            )
            .unwrap();
        let operation_id = queue_row(&journal, &channel_id, &agent_id, true, "queued");
        journal
            .connection()
            .execute(
                "UPDATE outbox SET payload = NULL WHERE operation_id = ?1",
                rusqlite::params![&operation_id],
            )
            .unwrap();
        let mut profiles = ProfileRuntime::empty();
        profiles.insert(RuntimeProfile {
            profile_id: profile_id.clone(),
            name: "engineering".into(),
            origin: "https://comms.example.test".into(),
            organisation_id: Some("org-synthetic".into()),
            organisation_name: Some("Synthetic".into()),
            subject: Some("subject-synthetic".into()),
            account_id: Some("account-synthetic".into()),
            device_id: Some("00000000-0000-4000-8000-0000000000d1".into()),
            credential_ref: Some(format!("postquay/{profile_id}")),
            status: profiles::CONNECTED.into(),
            last_sync: None,
            last_error: None,
        });
        let mut sync_runtime = SyncRuntime::default();
        // F-042/F-047: replay waits for a completed tombstone probe and an
        // applied retirement feed.
        sync_runtime.mark_purge_checked(&channel_id);
        sync_runtime.mark_retirement_applied(&channel_id);
        sync_runtime.reconcile_due.insert(profile_id.clone());
        let store = Arc::new(MemoryStore::new());
        store
            .store(&format!("postquay/{profile_id}"), "pqr_SYNTHETIC")
            .expect("store synthetic secret");
        let remote = Arc::new(BarrierRemote::default());
        let (events, _receiver) = mpsc::channel();
        let mut workers = WorkerRegistry::new(
            store.clone(),
            Arc::new(RecordingAuthHttp::default()),
            remote.clone(),
            Arc::new(NoStream),
            test_files(),
            events,
        );
        let mut jobs =
            background_queue_reconcile(&mut journal, &profiles, &mut workers, &mut sync_runtime, 8);
        assert_eq!(jobs.len(), 1);
        for mut job in jobs.drain(..) {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !job.poll() {
                assert!(Instant::now() < deadline, "the worker did not answer");
                thread::sleep(Duration::from_millis(5));
            }
            let mut coordination = snapshot::CoordinationCache::default();
            let files = test_files();
            let _ = resolve_deferred(
                job,
                &mut journal,
                &mut profiles,
                &mut workers,
                store.as_ref(),
                &mut sync_runtime,
                &mut coordination,
                &files,
                false,
                None,
            );
        }
        workers.stop_all();

        assert_eq!(
            remote.publishes.load(Ordering::SeqCst),
            0,
            "a row without a stored payload must never publish defaults"
        );
        assert_eq!(remote.sessions.load(Ordering::SeqCst), 0);
        assert_eq!(remote.fetches.load(Ordering::SeqCst), 1);
        let (state, result, payload): (String, Option<String>, Option<String>) = journal
            .connection()
            .query_row(
                "SELECT state, result, payload FROM outbox WHERE operation_id = ?1",
                rusqlite::params![&operation_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(state, "failed");
        assert_eq!(result.as_deref(), Some("payload_unavailable"));
        assert_eq!(payload, None);
    }

    /// Dispatch harness for attachment tests. It holds one persistent spool so
    /// a send, inbox read and discard observe the same files.
    struct Harness {
        journal: Journal,
        lifecycle: Lifecycle,
        sessions: Sessions,
        store: Arc<MemoryStore>,
        workers: WorkerRegistry,
        runtime: ProfileRuntime,
        preflight: HashMap<String, Preflight>,
        sync_runtime: SyncRuntime,
        spool_dir: Spool,
        files: Arc<FilePool>,
        state: tempfile::TempDir,
        coordination: snapshot::CoordinationCache,
    }

    impl Harness {
        fn new() -> Self {
            Self::with_ops(Arc::new(RealFs))
        }

        fn with_ops(ops: Arc<dyn FileOps>) -> Self {
            let state = tempfile::tempdir().expect("state dir");
            let journal = Journal::open_in_memory().expect("journal");
            let lifecycle = Lifecycle::load(state.path()).expect("lifecycle");
            let sessions = Sessions::default();
            let store = Arc::new(MemoryStore::new());
            let auth_http = Arc::new(RecordingAuthHttp::default());
            let remote: Arc<dyn RemoteApi> = Arc::new(UnusedRemote);
            let (events, _receiver) = mpsc::channel();
            let spool_dir = Spool::open(state.path()).expect("spool");
            let files = Arc::new(FilePool::start(2, 8, ops).expect("file pool"));
            let workers = WorkerRegistry::new(
                store.clone(),
                auth_http,
                remote,
                Arc::new(NoStream),
                files.clone(),
                events,
            );
            Self {
                journal,
                lifecycle,
                sessions,
                store,
                workers,
                runtime: ProfileRuntime::empty(),
                preflight: HashMap::new(),
                sync_runtime: SyncRuntime::default(),
                spool_dir,
                files,
                state,
                coordination: snapshot::CoordinationCache::default(),
            }
        }

        fn dispatch(&mut self, value: &Value) -> Envelope {
            let (envelope, _) = dispatch_with(
                value,
                &mut self.journal,
                &mut self.lifecycle,
                &mut self.sessions,
                self.store.as_ref(),
                &mut self.runtime,
                &mut self.workers,
                &mut self.preflight,
                &mut self.sync_runtime,
                &self.files,
                &self.spool_dir,
                &mut self.coordination,
            );
            envelope
        }

        fn local_capability(&mut self, workspace: &Path) -> String {
            self.local_capabilities(workspace).0
        }

        fn local_capabilities(&mut self, workspace: &Path) -> (String, String) {
            bindings::create_channel(self.journal.connection_mut(), "local", "alpha")
                .expect("local channel");
            bindings::set_channel_state(self.journal.connection(), "local", None, "running")
                .expect("running");
            let sender = bindings::bind_path(
                self.journal.connection_mut(),
                workspace.to_str().expect("utf8 workspace"),
                "local",
                "alpha",
                None,
            )
            .expect("sender");
            let recipient = bindings::bind_path(
                self.journal.connection_mut(),
                workspace.to_str().expect("utf8 workspace"),
                "local",
                "beta",
                None,
            )
            .expect("recipient");
            let identity = session::Identity::local(self.state.path());
            let mut capability = |bound: &Value| {
                let context = bindings::binding_context(
                    self.journal.connection(),
                    bound["binding_id"].as_str().expect("binding id"),
                )
                .expect("context");
                self.sessions
                    .create(&context, &identity, 600)
                    .expect("session")
                    .1
            };
            (capability(&sender), capability(&recipient))
        }

        fn remote_capability(&mut self, workspace: &Path) -> String {
            let profile_id = Uuid::new_v4().to_string();
            profiles::upsert_signed_in(
                self.journal.connection_mut(),
                &NewProfile {
                    profile_id: &profile_id,
                    name: "engineering",
                    origin: "https://comms.example.test",
                    organisation_id: Some("org-synthetic"),
                    organisation_name: Some("Synthetic"),
                    subject: Some("subject-synthetic"),
                    account_id: "account-synthetic",
                    device_id: "00000000-0000-4000-8000-0000000000d1",
                    credential_ref: "synthetic",
                    now: SystemTime::UNIX_EPOCH + Duration::from_secs(1_000),
                },
            )
            .expect("profile");
            let agent_id = Uuid::new_v4().to_string();
            bindings::adopt_remote_channel(
                self.journal.connection_mut(),
                &profile_id,
                &Uuid::new_v4().to_string(),
                "remote",
                1,
                1,
                Some((&agent_id, "alpha")),
            )
            .expect("remote channel");
            bindings::set_channel_state(
                self.journal.connection(),
                "remote",
                Some("engineering"),
                "running",
            )
            .expect("running");
            let bound = bindings::bind_path(
                self.journal.connection_mut(),
                workspace.to_str().expect("utf8 workspace"),
                "remote",
                "alpha",
                Some("engineering"),
            )
            .expect("binding");
            let context = bindings::binding_context(
                self.journal.connection(),
                bound["binding_id"].as_str().expect("binding id"),
            )
            .expect("context");
            let identity = session::Identity::remote(
                Some("account-synthetic"),
                Some("00000000-0000-4000-8000-0000000000d1"),
            );
            let (_grant, capability) = self
                .sessions
                .create(&context, &identity, 600)
                .expect("session");
            capability
        }

        fn send(&mut self, capability: &str, operation_id: &str, attachments: &[&str]) -> Envelope {
            self.dispatch(&json!({
                "version": PROTOCOL_VERSION,
                "request_id": Uuid::new_v4().to_string(),
                "command": "send",
                "session": capability,
                "operation_id": operation_id,
                "to": "beta",
                "kind": "question",
                "subject": "evidence",
                "body": "see attached",
                "attachments": attachments,
            }))
        }

        fn reply(
            &mut self,
            capability: &str,
            operation_id: &str,
            parent_id: &str,
            attachments: &[&str],
        ) -> Envelope {
            self.dispatch(&json!({
                "version": PROTOCOL_VERSION,
                "request_id": Uuid::new_v4().to_string(),
                "command": "reply",
                "session": capability,
                "operation_id": operation_id,
                "parent_id": parent_id,
                "kind": "answer",
                "subject": "",
                "body": "attached answer",
                "attachments": attachments,
            }))
        }

        fn inbox(&mut self, capability: &str) -> Envelope {
            self.dispatch(&json!({
                "version": PROTOCOL_VERSION,
                "request_id": Uuid::new_v4().to_string(),
                "command": "inbox",
                "session": capability,
            }))
        }

        fn thread(&mut self, capability: &str, thread_id: &str) -> Envelope {
            self.dispatch(&json!({
                "version": PROTOCOL_VERSION,
                "request_id": Uuid::new_v4().to_string(),
                "command": "thread",
                "session": capability,
                "thread_id": thread_id,
            }))
        }

        fn attachment(&mut self, capability: &str, message_id: &str, file_id: i64) -> Envelope {
            self.dispatch(&json!({
                "version": PROTOCOL_VERSION,
                "request_id": Uuid::new_v4().to_string(),
                "command": "attachment",
                "session": capability,
                "message_id": message_id,
                "file_id": file_id,
            }))
        }

        fn resolve(&mut self, capability: &str, parent_id: &str, evidence: Value) -> Envelope {
            self.dispatch(&json!({
                "version": PROTOCOL_VERSION,
                "request_id": Uuid::new_v4().to_string(),
                "command": "resolve",
                "session": capability,
                "operation_id": Uuid::new_v4().to_string(),
                "parent_id": parent_id,
                "body": "done",
                "evidence": evidence,
            }))
        }

        fn spool_rows(&self) -> Vec<(String, String, String, u64)> {
            let mut statement = self
                .journal
                .connection()
                .prepare("SELECT spool_id, name, state, size_bytes FROM spool_files ORDER BY name")
                .expect("spool rows");
            statement
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)? as u64,
                    ))
                })
                .expect("rows")
                .collect::<Result<Vec<_>, _>>()
                .expect("collect")
        }

        fn attachment_rows(&self) -> Vec<(u32, String, String, u64, String)> {
            let mut statement = self
                .journal
                .connection()
                .prepare(
                    "SELECT attachment_index, origin, name, size_bytes, sha256
                     FROM message_attachments ORDER BY attachment_index",
                )
                .expect("attachment rows");
            statement
                .query_map([], |row| {
                    Ok((
                        row.get::<_, i64>(0)? as u32,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)? as u64,
                        row.get::<_, String>(4)?,
                    ))
                })
                .expect("rows")
                .collect::<Result<Vec<_>, _>>()
                .expect("collect")
        }

        fn attachment_state(&self, file_id: i64) -> String {
            self.journal
                .connection()
                .query_row(
                    "SELECT verification_state FROM message_attachments
                     WHERE attachment_index = ?1",
                    [file_id],
                    |row| row.get(0),
                )
                .expect("attachment state")
        }

        fn count(&self, table: &str) -> i64 {
            self.journal
                .connection()
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .expect("count")
        }
    }

    fn write_file(root: &Path, relative: &str, bytes: &[u8]) -> PathBuf {
        let path = root.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("parent");
        }
        std::fs::write(&path, bytes).expect("write");
        path
    }

    fn digest(path: &Path) -> String {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(std::fs::read(path).expect("read"));
        format!("{:x}", hasher.finalize())
    }

    /// A file pool that records whether a copy (the only operation that reads
    /// bytes) was ever submitted, while delegating inspection to `RealFs`.
    #[derive(Default)]
    struct CountingFs {
        copies: AtomicUsize,
        inspects: AtomicUsize,
    }

    impl FileOps for CountingFs {
        fn inspect(&self, root: &Path, relative: &str) -> Result<SourceInfo, FileFailure> {
            self.inspects.fetch_add(1, Ordering::SeqCst);
            RealFs.inspect(root, relative)
        }
        fn copy(
            &self,
            source: &Path,
            temp: &Path,
            final_path: &Path,
            expected: &SourceInfo,
        ) -> Result<CopyResult, FileFailure> {
            self.copies.fetch_add(1, Ordering::SeqCst);
            RealFs.copy(source, temp, final_path, expected)
        }
        fn remove(&self, path: &Path) {
            RealFs.remove(path)
        }
        fn list(&self, dir: &Path) -> Result<Vec<PathBuf>, FileFailure> {
            RealFs.list(dir)
        }
    }

    /// A copy that signals when it starts and waits for a test to release it,
    /// so a session or lifecycle change lands while the copy is in flight.
    struct GatedFs {
        started: Arc<AtomicBool>,
        gate: Arc<(Mutex<bool>, std::sync::Condvar)>,
    }

    impl GatedFs {
        fn gate() -> (Arc<AtomicBool>, Arc<(Mutex<bool>, std::sync::Condvar)>) {
            (
                Arc::new(AtomicBool::new(false)),
                Arc::new((Mutex::new(false), std::sync::Condvar::new())),
            )
        }

        fn release(gate: &Arc<(Mutex<bool>, std::sync::Condvar)>) {
            let (lock, condvar) = &**gate;
            *lock.lock().unwrap() = true;
            condvar.notify_all();
        }
    }

    impl FileOps for GatedFs {
        fn inspect(&self, root: &Path, relative: &str) -> Result<SourceInfo, FileFailure> {
            RealFs.inspect(root, relative)
        }
        fn copy(
            &self,
            source: &Path,
            temp: &Path,
            final_path: &Path,
            expected: &SourceInfo,
        ) -> Result<CopyResult, FileFailure> {
            self.started.store(true, Ordering::SeqCst);
            let (lock, condvar) = &*self.gate;
            let mut released = lock.lock().unwrap();
            while !*released {
                released = condvar.wait(released).unwrap();
            }
            RealFs.copy(source, temp, final_path, expected)
        }
        fn remove(&self, path: &Path) {
            RealFs.remove(path)
        }
        fn list(&self, dir: &Path) -> Result<Vec<PathBuf>, FileFailure> {
            RealFs.list(dir)
        }
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777
    }

    #[test]
    fn a_local_send_with_two_files_commits_one_manifest_and_shows_metadata() {
        let workspace = tempfile::tempdir().expect("workspace");
        let mut harness = Harness::new();
        let (capability, recipient) = harness.local_capabilities(workspace.path());
        let report = write_file(workspace.path(), "Report.txt", &[b'a'; 2048]);
        let notes = write_file(workspace.path(), "docs/notes.txt", b"notes");
        let expected_report = digest(&report);
        let expected_notes = digest(&notes);

        let response = harness.send(
            &capability,
            &Uuid::new_v4().to_string(),
            &["Report.txt", "docs/notes.txt"],
        );
        assert!(response.error.is_none(), "{response:?}");
        let thread_id = response.data.as_ref().expect("data")["thread_id"]
            .as_str()
            .expect("thread id")
            .to_owned();

        let rows = harness.spool_rows();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].1, "Report.txt");
        assert_eq!(rows[0].2, "staged");
        assert_eq!(rows[0].3, 2048);
        assert_eq!(rows[1].1, "notes.txt");
        assert_eq!(rows[1].3, 5);
        assert_eq!(harness.count("messages"), 1);
        assert_eq!(harness.count("events"), 1);
        assert_eq!(harness.count("outbox"), 1);

        let attachments = harness.attachment_rows();
        assert_eq!(attachments.len(), 2);
        assert_eq!(
            attachments[0],
            (
                1,
                "local".into(),
                "Report.txt".into(),
                2048,
                expected_report.clone()
            )
        );
        assert_eq!(
            attachments[1],
            (2, "local".into(), "notes.txt".into(), 5, expected_notes)
        );

        let (manifest_digest, staged_files): (Option<String>, String) = harness
            .journal
            .connection()
            .query_row(
                "SELECT m.manifest_digest, o.staged_files FROM messages m
                 JOIN outbox o ON o.message_id = m.message_id",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("manifest");
        assert!(
            manifest_digest
                .as_deref()
                .is_some_and(|digest| digest.len() == 64)
        );
        let staged: Value = serde_json::from_str(&staged_files).expect("manifest json");
        assert_eq!(staged.as_array().expect("array").len(), 2);
        assert_eq!(staged[0]["name"].as_str(), Some("Report.txt"));
        assert_eq!(staged[0]["index"].as_u64(), Some(1));

        // The files themselves are private, non-executable and opaque.
        #[cfg(unix)]
        {
            assert_eq!(mode(harness.spool_dir.root()), 0o700);
            assert_eq!(mode(harness.spool_dir.temp()), 0o700);
            for (spool_id, ..) in &rows {
                assert_eq!(mode(&harness.spool_dir.file_path(spool_id)), 0o600);
                assert_eq!(spool_id.len(), 36, "the disk name is an opaque UUID");
            }
        }

        let inbox = harness.inbox(&recipient);
        assert!(inbox.error.is_none(), "{inbox:?}");
        let messages = inbox.data.as_ref().expect("data")["messages"]
            .as_array()
            .expect("messages");
        let message = messages
            .iter()
            .find(|message| message["thread_id"] == thread_id)
            .expect("thread message");
        let shown = message["attachments"].as_array().expect("attachments");
        assert_eq!(shown.len(), 2);
        assert_eq!(shown[0]["file_id"].as_i64(), Some(1));
        assert_eq!(shown[0]["name"].as_str(), Some("Report.txt"));
        assert_eq!(shown[0]["size_bytes"].as_u64(), Some(2048));
        assert_eq!(shown[0]["sha256"].as_str(), Some(expected_report.as_str()));
        assert_eq!(shown[0]["state"].as_str(), Some("verified"));
        assert_eq!(shown[0]["error"].as_str(), None);

        let thread = harness.thread(&capability, &thread_id);
        assert!(thread.error.is_none(), "{thread:?}");
        let messages = thread.data.as_ref().expect("data")["messages"]
            .as_array()
            .expect("messages");
        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0]["attachments"]
                .as_array()
                .expect("attachments")
                .len(),
            2
        );
    }

    #[test]
    fn a_local_reply_with_an_attachment_commits_and_reads_back() {
        let workspace = tempfile::tempdir().expect("workspace");
        let mut harness = Harness::new();
        let (capability, recipient) = harness.local_capabilities(workspace.path());
        write_file(workspace.path(), "Report.txt", b"first");
        let response = harness.send(&capability, &Uuid::new_v4().to_string(), &["Report.txt"]);
        assert!(response.error.is_none(), "{response:?}");
        let parent_id = response.data.as_ref().expect("data")["message_id"]
            .as_str()
            .expect("message id")
            .to_owned();
        let thread_id = response.data.as_ref().expect("data")["thread_id"]
            .as_str()
            .expect("thread id")
            .to_owned();

        write_file(workspace.path(), "Answer.txt", b"second");
        let reply = harness.reply(
            &recipient,
            &Uuid::new_v4().to_string(),
            &parent_id,
            &["Answer.txt"],
        );
        assert!(reply.error.is_none(), "{reply:?}");
        assert_eq!(harness.count("message_attachments"), 2);
        assert_eq!(harness.spool_rows().len(), 2);

        let thread = harness.thread(&capability, &thread_id);
        let messages = thread.data.as_ref().expect("data")["messages"]
            .as_array()
            .expect("messages");
        assert_eq!(messages.len(), 2);
        assert_eq!(
            messages[1]["attachments"][0]["name"].as_str(),
            Some("Answer.txt")
        );
    }

    /// A synthetic server for the upload state machine: one reservation, 1 MiB
    /// chunks, a status lookup, a completion and a publish. The first chunk
    /// fails once to model a broken link.
    #[derive(Default)]
    struct UploadRemote {
        reserves: AtomicUsize,
        chunks: AtomicUsize,
        completes: AtomicUsize,
        complete_requests: AtomicUsize,
        publishes: AtomicUsize,
        durable: AtomicU64,
        size: AtomicU64,
        sha: Mutex<Option<String>>,
        fail_once: AtomicBool,
        /// Return 410 `upload_expired` for this many chunk requests before the
        /// synthetic server accepts bytes again.
        expire_chunks: AtomicUsize,
        /// Return 410 `upload_expired` for this many publish requests, modelling
        /// a completed upload whose blob was reclaimed by the sweep.
        expire_publishes: AtomicUsize,
        /// Return 409 `channel_not_open` for this many publish requests,
        /// modelling a channel archived while the upload was in flight (F-040).
        not_open_publishes: AtomicUsize,
        /// Answer this many chunk requests with 408, modelling a route timeout
        /// or a proxy timeout on a slow link.
        chunk_timeouts: AtomicUsize,
        /// Answer this many completion requests with 408, modelling the
        /// server's completion route timing out or a proxy timeout.
        complete_timeouts: AtomicUsize,
        publish_body: Mutex<Option<Value>>,
    }

    impl RemoteApi for UploadRemote {
        fn refresh(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            Ok(HttpResponse {
                retry_after: None,
                status: 200,
                body: synthetic_credentials(),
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
        fn create_session(&self, _: &str, _: &str, _: &Value) -> Result<HttpResponse, ClientError> {
            Ok(synthetic_session())
        }
        fn reserve_upload(
            &self,
            _: &str,
            _: &str,
            _: &str,
            body: &Value,
        ) -> Result<HttpResponse, ClientError> {
            self.reserves.fetch_add(1, Ordering::SeqCst);
            let size = body["size_bytes"].as_u64().unwrap_or(0);
            self.size.store(size, Ordering::SeqCst);
            // An idempotent replay of an expired reservation restarts at zero.
            self.durable.store(0, Ordering::SeqCst);
            *self.sha.lock().unwrap() = body["sha256"].as_str().map(str::to_owned);
            Ok(HttpResponse {
                retry_after: None,
                status: 201,
                body: json!({
                    "upload_id": "00000000-0000-4000-8000-0000000000e9",
                    "offset": 0,
                    "size_bytes": size,
                    "sha256": body["sha256"],
                    "state": "reserved",
                    "expires_at": "2030-01-01T00:00:00Z",
                }),
            })
        }
        fn upload_chunk(
            &self,
            _: &str,
            _: &str,
            _: &str,
            offset: u64,
            bytes: &[u8],
        ) -> Result<HttpResponse, ClientError> {
            if self.fail_once.swap(false, Ordering::SeqCst) {
                return Err(ClientError::ServiceUnavailable);
            }
            if self.chunk_timeouts.load(Ordering::SeqCst) > 0 {
                self.chunk_timeouts.fetch_sub(1, Ordering::SeqCst);
                return Ok(HttpResponse {
                    retry_after: None,
                    status: 408,
                    body: Value::Null,
                });
            }
            if self.expire_chunks.load(Ordering::SeqCst) > 0 {
                self.expire_chunks.fetch_sub(1, Ordering::SeqCst);
                return Ok(HttpResponse {
                    retry_after: None,
                    status: 410,
                    body: json!({"error": {"code": "upload_expired"}}),
                });
            }
            self.chunks.fetch_add(1, Ordering::SeqCst);
            let end = offset + bytes.len() as u64;
            self.durable.store(end, Ordering::SeqCst);
            Ok(HttpResponse {
                retry_after: None,
                status: 200,
                body: json!({"upload_id": "00000000-0000-4000-8000-0000000000e9", "offset": end}),
            })
        }
        fn upload_status(&self, _: &str, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            let size = self.size.load(Ordering::SeqCst);
            let sha = self.sha.lock().unwrap().clone().unwrap_or_default();
            Ok(HttpResponse {
                retry_after: None,
                status: 200,
                body: json!({
                    "upload_id": "00000000-0000-4000-8000-0000000000e9",
                    "channel_id": "00000000-0000-4000-8000-0000000000c1",
                    "offset": self.durable.load(Ordering::SeqCst),
                    "size_bytes": size,
                    "sha256": sha,
                    "state": "uploading",
                    "expires_at": "2030-01-01T00:00:00Z",
                }),
            })
        }
        fn complete_upload(&self, _: &str, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            self.complete_requests.fetch_add(1, Ordering::SeqCst);
            if self.complete_timeouts.load(Ordering::SeqCst) > 0 {
                self.complete_timeouts.fetch_sub(1, Ordering::SeqCst);
                return Ok(HttpResponse {
                    retry_after: None,
                    status: 408,
                    body: Value::Null,
                });
            }
            self.completes.fetch_add(1, Ordering::SeqCst);
            let size = self.size.load(Ordering::SeqCst);
            let sha = self.sha.lock().unwrap().clone().unwrap_or_default();
            Ok(HttpResponse {
                retry_after: None,
                status: 200,
                body: json!({
                    "upload_id": "00000000-0000-4000-8000-0000000000e9",
                    "blob_id": "00000000-0000-4000-8000-0000000000b9",
                    "size_bytes": size,
                    "sha256": sha,
                }),
            })
        }
        fn publish_message(
            &self,
            _: &str,
            _: &str,
            _: &str,
            body: &Value,
        ) -> Result<HttpResponse, ClientError> {
            self.publishes.fetch_add(1, Ordering::SeqCst);
            if self.not_open_publishes.load(Ordering::SeqCst) > 0 {
                self.not_open_publishes.fetch_sub(1, Ordering::SeqCst);
                return Ok(HttpResponse {
                    retry_after: None,
                    status: 409,
                    body: json!({"error": {"code": "channel_not_open"}}),
                });
            }
            if self.expire_publishes.load(Ordering::SeqCst) > 0 {
                self.expire_publishes.fetch_sub(1, Ordering::SeqCst);
                return Ok(HttpResponse {
                    retry_after: None,
                    status: 410,
                    body: json!({"error": {"code": "upload_expired"}}),
                });
            }
            *self.publish_body.lock().unwrap() = Some(body.clone());
            Ok(HttpResponse {
                retry_after: None,
                status: 201,
                body: json!({
                    "message_id": body["message_id"],
                    "seq": 1,
                    "replayed": false,
                }),
            })
        }
        fn cancel_upload(&self, _: &str, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
            Ok(HttpResponse {
                retry_after: None,
                status: 204,
                body: Value::Null,
            })
        }
    }

    #[test]
    fn a_remote_upload_resumes_after_a_broken_chunk_and_deletes_the_spool_on_accept() {
        let (mut journal, profile_id, channel_id, agent_id) = queue_environment();
        let state = tempfile::tempdir().expect("state");
        let spool_dir = Spool::open(state.path()).expect("spool");
        let files = FilePool::start(2, 8, Arc::new(RealFs)).expect("file pool");
        let bytes: Vec<u8> = (0..(3 * 1024 * 1024 + 1234))
            .map(|index| (index * 31) as u8)
            .collect();
        let sha = format!("{:x}", Sha256::digest(&bytes));
        let spool_id = Uuid::new_v4().to_string();
        std::fs::write(spool_dir.file_path(&spool_id), &bytes).expect("spool bytes");
        journal
            .connection()
            .execute(
                "INSERT INTO spool_files
                 (spool_id, channel_id, profile_id, name, size_bytes, sha256,
                  state, created_at, staged_at)
                 VALUES (?1, ?2, ?3, 'evidence.bin', ?4, ?5, 'staged',
                         strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
                         strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))",
                rusqlite::params![
                    &spool_id,
                    &channel_id,
                    &profile_id,
                    bytes.len() as i64,
                    &sha
                ],
            )
            .expect("spool row");
        let manifest = attachments::ManifestEntry::new(
            spool_id.clone(),
            1,
            "evidence.bin".to_owned(),
            bytes.len() as u64,
            sha.clone(),
        );
        let operation_id = Uuid::new_v4().to_string();
        let message_id = Uuid::new_v4().to_string();
        let payload = json!({
            "kind": "question",
            "recipient": "beta",
            "reply_to": null,
            "subject": "evidence",
            "body": "see attached",
        })
        .to_string();
        let base = crate::server::messages::digest_fields(
            &message_id,
            "question",
            "beta",
            "",
            "evidence",
            "see attached",
        );
        let digest = attachments::outbox_digest(&base, std::slice::from_ref(&manifest));
        journal
            .connection()
            .execute(
                "INSERT INTO outbox
                 (channel_id, sender_agent_id, operation_id, message_id, generation,
                  digest, staged_files, state, allow_queue, queued_at, expires_at,
                  payload, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6, 'queued', 1,
                         strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
                         strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+24 hours'),
                         ?7,
                         strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
                         strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))",
                rusqlite::params![
                    &channel_id,
                    &agent_id,
                    &operation_id,
                    &message_id,
                    &digest,
                    attachments::staged_files(std::slice::from_ref(&manifest)),
                    &payload,
                ],
            )
            .expect("outbox");
        journal
            .connection()
            .execute(
                "INSERT INTO upload_progress
                 (channel_id, sender_agent_id, operation_id, manifest_index, upload_id,
                  spool_id, name, size_bytes, sha256, offset, state, expires_at, updated_at)
                 VALUES (?1, ?2, ?3, 1, NULL, ?4, 'evidence.bin', ?5, ?6, 0, 'reserved',
                         NULL, strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))",
                rusqlite::params![
                    &channel_id,
                    &agent_id,
                    &operation_id,
                    &spool_id,
                    bytes.len() as i64,
                    &sha,
                ],
            )
            .expect("upload progress");

        let mut profiles = ProfileRuntime::empty();
        profiles.insert(RuntimeProfile {
            profile_id: profile_id.clone(),
            name: "engineering".into(),
            origin: "https://comms.example.test".into(),
            organisation_id: Some("org-synthetic".into()),
            organisation_name: Some("Synthetic".into()),
            subject: Some("subject-synthetic".into()),
            account_id: Some("account-synthetic".into()),
            device_id: Some("00000000-0000-4000-8000-0000000000d1".into()),
            credential_ref: Some(format!("postquay/{profile_id}")),
            status: profiles::CONNECTED.into(),
            last_sync: None,
            last_error: None,
        });
        journal
            .connection()
            .execute(
                "UPDATE profiles SET credential_ref = ?2 WHERE profile_id = ?1",
                rusqlite::params![&profile_id, format!("postquay/{profile_id}")],
            )
            .expect("credential ref");
        let store = Arc::new(MemoryStore::new());
        store
            .store(&format!("postquay/{profile_id}"), "pqr_SYNTHETIC")
            .expect("store secret");
        let remote = Arc::new(UploadRemote::default());
        remote.size.store(bytes.len() as u64, Ordering::SeqCst);
        *remote.sha.lock().unwrap() = Some(sha.clone());
        remote.fail_once.store(true, Ordering::SeqCst);
        let (events, _receiver) = mpsc::channel();
        let mut workers = WorkerRegistry::new(
            store.clone(),
            Arc::new(RecordingAuthHttp::default()),
            remote.clone(),
            Arc::new(NoStream),
            test_files(),
            events,
        );
        let mut sessions = Sessions::default();
        let lifecycle = Lifecycle::load(state.path()).expect("lifecycle");
        let progress = messages::upload_progress_rows(
            journal.connection(),
            &channel_id,
            &agent_id,
            &operation_id,
        )
        .expect("progress");
        let mut upload = PendingUpload::from_operation(
            messages::PendingUploadOperation {
                channel_id: channel_id.clone(),
                sender_agent_id: agent_id.clone(),
                operation_id: operation_id.clone(),
                message_id: message_id.clone(),
                generation: 1,
                profile_id: profile_id.clone(),
                remote_channel_id: Uuid::new_v4().to_string(),
            },
            String::new(),
            progress,
        );
        let queued = messages::queue_entry(journal.connection(), &operation_id)
            .expect("queue lookup")
            .expect("queued row");
        assert!(
            messages::replay_fields(&queued).is_some(),
            "the staged payload must be replayable: digest={} staged={}",
            queued.digest,
            queued.staged_files
        );
        let deadline = Instant::now() + Duration::from_secs(20);
        while !upload.poll(
            &mut journal,
            &profiles,
            &mut workers,
            &mut sessions,
            &lifecycle,
            &files,
            &spool_dir,
        ) {
            assert!(
                Instant::now() < deadline,
                "the upload did not settle: phase={:?} receiver={} entries={:?} reserves={} chunks={} completes={} publishes={}",
                upload.phase,
                upload.receiver.is_some(),
                upload.entries,
                remote.reserves.load(Ordering::SeqCst),
                remote.chunks.load(Ordering::SeqCst),
                remote.completes.load(Ordering::SeqCst),
                remote.publishes.load(Ordering::SeqCst),
            );
            thread::sleep(Duration::from_millis(5));
        }
        workers.stop_all();

        assert_eq!(remote.reserves.load(Ordering::SeqCst), 1);
        assert!(remote.chunks.load(Ordering::SeqCst) >= 3);
        assert_eq!(remote.completes.load(Ordering::SeqCst), 1);
        assert_eq!(remote.publishes.load(Ordering::SeqCst), 1);
        assert_eq!(remote.durable.load(Ordering::SeqCst), bytes.len() as u64);
        let body = remote
            .publish_body
            .lock()
            .unwrap()
            .clone()
            .expect("publish body");
        let attachments = body["attachments"].as_array().expect("attachments");
        assert_eq!(attachments.len(), 1);
        assert_eq!(
            attachments[0]["upload_id"].as_str(),
            Some("00000000-0000-4000-8000-0000000000e9")
        );
        assert_eq!(attachments[0]["sha256"].as_str(), Some(sha.as_str()));

        let (state, remote_seq): (String, i64) = journal
            .connection()
            .query_row(
                "SELECT state, remote_seq FROM outbox WHERE operation_id = ?1",
                [&operation_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("outbox");
        assert_eq!(state, "accepted");
        assert_eq!(remote_seq, 1);
        assert_eq!(harness_count(&journal, "spool_files"), 0);
        assert_eq!(harness_count(&journal, "upload_progress"), 0);
        let deadline = Instant::now() + Duration::from_secs(2);
        while spool_dir.file_path(&spool_id).exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !spool_dir.file_path(&spool_id).exists(),
            "the spool copy is deleted only after the publish is accepted"
        );
    }

    /// A synthetic daemon around one attachment upload: one queued outbox row,
    /// one durable progress row and a spool copy. `expire_chunks` makes the
    /// synthetic server refuse that many chunk requests with 410
    /// `upload_expired` before it accepts bytes again.
    struct UploadFixture {
        journal: Journal,
        profiles: ProfileRuntime,
        workers: WorkerRegistry,
        sessions: Sessions,
        lifecycle: Lifecycle,
        files: FilePool,
        spool_dir: Spool,
        remote: Arc<UploadRemote>,
        upload: PendingUpload,
        operation_id: String,
        spool_id: String,
        _state: tempfile::TempDir,
    }

    impl UploadFixture {
        fn new(bytes: &[u8], expire_chunks: usize, expire_publishes: usize) -> Self {
            let (journal, profile_id, channel_id, agent_id) = queue_environment();
            let state = tempfile::tempdir().expect("state");
            let spool_dir = Spool::open(state.path()).expect("spool");
            let files = FilePool::start(2, 8, Arc::new(RealFs)).expect("file pool");
            let sha = format!("{:x}", Sha256::digest(bytes));
            let spool_id = Uuid::new_v4().to_string();
            std::fs::write(spool_dir.file_path(&spool_id), bytes).expect("spool bytes");
            journal
                .connection()
                .execute(
                    "INSERT INTO spool_files
                     (spool_id, channel_id, profile_id, name, size_bytes, sha256,
                      state, created_at, staged_at)
                     VALUES (?1, ?2, ?3, 'evidence.bin', ?4, ?5, 'staged',
                             strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
                             strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))",
                    rusqlite::params![
                        &spool_id,
                        &channel_id,
                        &profile_id,
                        bytes.len() as i64,
                        &sha,
                    ],
                )
                .expect("spool row");
            let manifest = attachments::ManifestEntry::new(
                spool_id.clone(),
                1,
                "evidence.bin".to_owned(),
                bytes.len() as u64,
                sha.clone(),
            );
            let operation_id = Uuid::new_v4().to_string();
            let message_id = Uuid::new_v4().to_string();
            let payload = json!({
                "kind": "question",
                "recipient": "beta",
                "reply_to": null,
                "subject": "evidence",
                "body": "see attached",
            })
            .to_string();
            let base = crate::server::messages::digest_fields(
                &message_id,
                "question",
                "beta",
                "",
                "evidence",
                "see attached",
            );
            let digest = attachments::outbox_digest(&base, std::slice::from_ref(&manifest));
            journal
                .connection()
                .execute(
                    "INSERT INTO outbox
                     (channel_id, sender_agent_id, operation_id, message_id, generation,
                      digest, staged_files, state, allow_queue, queued_at, expires_at,
                      payload, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6, 'queued', 1,
                             strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
                             strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+24 hours'),
                             ?7,
                             strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
                             strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))",
                    rusqlite::params![
                        &channel_id,
                        &agent_id,
                        &operation_id,
                        &message_id,
                        &digest,
                        attachments::staged_files(std::slice::from_ref(&manifest)),
                        &payload,
                    ],
                )
                .expect("outbox");
            journal
                .connection()
                .execute(
                    "INSERT INTO upload_progress
                     (channel_id, sender_agent_id, operation_id, manifest_index, upload_id,
                      spool_id, name, size_bytes, sha256, offset, state, expires_at, updated_at)
                     VALUES (?1, ?2, ?3, 1, NULL, ?4, 'evidence.bin', ?5, ?6, 0, 'reserved',
                             NULL, strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))",
                    rusqlite::params![
                        &channel_id,
                        &agent_id,
                        &operation_id,
                        &spool_id,
                        bytes.len() as i64,
                        &sha,
                    ],
                )
                .expect("upload progress");

            let mut profiles = ProfileRuntime::empty();
            profiles.insert(RuntimeProfile {
                profile_id: profile_id.clone(),
                name: "engineering".into(),
                origin: "https://comms.example.test".into(),
                organisation_id: Some("org-synthetic".into()),
                organisation_name: Some("Synthetic".into()),
                subject: Some("subject-synthetic".into()),
                account_id: Some("account-synthetic".into()),
                device_id: Some("00000000-0000-4000-8000-0000000000d1".into()),
                credential_ref: Some(format!("postquay/{profile_id}")),
                status: profiles::CONNECTED.into(),
                last_sync: None,
                last_error: None,
            });
            journal
                .connection()
                .execute(
                    "UPDATE profiles SET credential_ref = ?2 WHERE profile_id = ?1",
                    rusqlite::params![&profile_id, format!("postquay/{profile_id}")],
                )
                .expect("credential ref");
            let store = Arc::new(MemoryStore::new());
            store
                .store(&format!("postquay/{profile_id}"), "pqr_SYNTHETIC")
                .expect("store secret");
            let remote = Arc::new(UploadRemote::default());
            remote.size.store(bytes.len() as u64, Ordering::SeqCst);
            *remote.sha.lock().unwrap() = Some(sha.clone());
            remote.expire_chunks.store(expire_chunks, Ordering::SeqCst);
            remote
                .expire_publishes
                .store(expire_publishes, Ordering::SeqCst);
            let (events, _receiver) = mpsc::channel();
            let workers = WorkerRegistry::new(
                store,
                Arc::new(RecordingAuthHttp::default()),
                remote.clone(),
                Arc::new(NoStream),
                test_files(),
                events,
            );
            let lifecycle = Lifecycle::load(state.path()).expect("lifecycle");
            let progress = messages::upload_progress_rows(
                journal.connection(),
                &channel_id,
                &agent_id,
                &operation_id,
            )
            .expect("progress");
            let upload = PendingUpload::from_operation(
                messages::PendingUploadOperation {
                    channel_id,
                    sender_agent_id: agent_id,
                    operation_id: operation_id.clone(),
                    message_id,
                    generation: 1,
                    profile_id,
                    remote_channel_id: Uuid::new_v4().to_string(),
                },
                String::new(),
                progress,
            );
            Self {
                journal,
                profiles,
                workers,
                sessions: Sessions::default(),
                lifecycle,
                files,
                spool_dir,
                remote,
                upload,
                operation_id,
                spool_id,
                _state: state,
            }
        }

        fn poll(&mut self) -> bool {
            self.upload.poll(
                &mut self.journal,
                &self.profiles,
                &mut self.workers,
                &mut self.sessions,
                &self.lifecycle,
                &self.files,
                &self.spool_dir,
            )
        }

        fn settle(&mut self) {
            let deadline = Instant::now() + Duration::from_secs(20);
            while !self.poll() {
                assert!(
                    Instant::now() < deadline,
                    "the upload did not settle: phase={:?} receiver={} entries={:?}",
                    self.upload.phase,
                    self.upload.receiver.is_some(),
                    self.upload.entries,
                );
                thread::sleep(Duration::from_millis(5));
            }
            self.workers.stop_all();
        }

        fn outbox_state(&self) -> (String, Option<String>) {
            self.journal
                .connection()
                .query_row(
                    "SELECT state, result FROM outbox WHERE operation_id = ?1",
                    rusqlite::params![&self.operation_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .expect("outbox")
        }

        fn held_draft(&self) -> (String, String) {
            self.journal
                .connection()
                .query_row(
                    "SELECT operation_id, reason FROM held_drafts WHERE operation_id = ?1",
                    rusqlite::params![&self.operation_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .expect("held draft")
        }

        fn spool_exists(&self) -> bool {
            self.spool_dir.file_path(&self.spool_id).exists()
        }

        /// Spool removal is submitted to the file pool, so a deleted row and
        /// file may settle a moment after the journal transaction.
        fn wait_for_spool_removal(&self) {
            let deadline = Instant::now() + Duration::from_secs(2);
            while self.spool_exists() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
        }
    }

    #[test]
    fn an_expired_upload_reservation_is_reset_once_and_the_send_completes() {
        let bytes: Vec<u8> = (0..(2 * 1024 * 1024 + 17))
            .map(|index| (index * 7) as u8)
            .collect();
        let mut fixture = UploadFixture::new(&bytes, 1, 0);
        fixture.settle();

        assert_eq!(
            fixture.remote.reserves.load(Ordering::SeqCst),
            2,
            "an expired reservation is replayed once at offset zero"
        );
        assert_eq!(fixture.remote.completes.load(Ordering::SeqCst), 1);
        assert_eq!(fixture.remote.publishes.load(Ordering::SeqCst), 1);
        assert_eq!(
            fixture.remote.durable.load(Ordering::SeqCst),
            bytes.len() as u64
        );
        let (state, _) = fixture.outbox_state();
        assert_eq!(state, "accepted");
        assert_eq!(harness_count(&fixture.journal, "upload_progress"), 0);
        assert_eq!(harness_count(&fixture.journal, "spool_files"), 0);
        fixture.wait_for_spool_removal();
        assert!(
            !fixture.spool_exists(),
            "the accepted publish deletes the spool copy"
        );
    }

    #[test]
    fn a_chunk_and_completion_timeout_resume_from_the_durable_offset_and_publish() {
        let bytes: Vec<u8> = (0..(1024 * 1024 + 37))
            .map(|index| (index * 13) as u8)
            .collect();
        let mut fixture = UploadFixture::new(&bytes, 0, 0);
        fixture.remote.chunk_timeouts.store(1, Ordering::SeqCst);
        fixture.remote.complete_timeouts.store(1, Ordering::SeqCst);
        fixture.settle();

        assert_eq!(
            fixture.remote.reserves.load(Ordering::SeqCst),
            1,
            "a timeout resumes from the durable offset without a re-reservation"
        );
        assert_eq!(
            fixture.remote.durable.load(Ordering::SeqCst),
            bytes.len() as u64,
            "the server's durable offset is authoritative"
        );
        assert_eq!(
            fixture.remote.complete_requests.load(Ordering::SeqCst),
            2,
            "the completion is retried after a timeout"
        );
        assert_eq!(
            fixture.remote.completes.load(Ordering::SeqCst),
            1,
            "only the successful completion commits the blob"
        );
        assert_eq!(fixture.remote.publishes.load(Ordering::SeqCst), 1);
        let (state, _) = fixture.outbox_state();
        assert_eq!(state, "accepted");
        assert_eq!(harness_count(&fixture.journal, "upload_progress"), 0);
        assert_eq!(harness_count(&fixture.journal, "spool_files"), 0);
        fixture.wait_for_spool_removal();
        assert!(!fixture.spool_exists());
    }

    #[test]
    fn a_second_expiry_fails_the_send_and_releases_the_spool_copy() {
        let bytes: Vec<u8> = (0..(1024 * 1024 + 5))
            .map(|index| (index * 3) as u8)
            .collect();
        let mut fixture = UploadFixture::new(&bytes, 2, 0);
        fixture.settle();

        let (state, result) = fixture.outbox_state();
        assert_eq!(state, "failed");
        assert_eq!(result.as_deref(), Some("upload_expired"));
        assert_eq!(
            fixture.remote.reserves.load(Ordering::SeqCst),
            2,
            "only one reset is attempted"
        );
        assert_eq!(fixture.remote.publishes.load(Ordering::SeqCst), 0);
        assert_eq!(harness_count(&fixture.journal, "upload_progress"), 0);
        assert_eq!(harness_count(&fixture.journal, "spool_files"), 0);
        fixture.wait_for_spool_removal();
        assert!(
            !fixture.spool_exists(),
            "a failed send deletes the spool copy (S5-R4)"
        );
    }

    #[test]
    fn an_expired_outbox_row_fails_the_upload_instead_of_resetting_it() {
        let bytes: Vec<u8> = (0..64).map(|index| index as u8).collect();
        let mut fixture = UploadFixture::new(&bytes, 1, 0);
        fixture
            .journal
            .connection()
            .execute(
                "UPDATE outbox SET expires_at = '2000-01-01T00:00:00Z'
                 WHERE operation_id = ?1",
                rusqlite::params![&fixture.operation_id],
            )
            .expect("expire the queue row");
        fixture.settle();

        let (state, result) = fixture.outbox_state();
        assert_eq!(state, "failed");
        assert_eq!(result.as_deref(), Some("upload_expired"));
        assert_eq!(
            fixture.remote.reserves.load(Ordering::SeqCst),
            1,
            "an expired outbox row is never re-reserved"
        );
        assert_eq!(harness_count(&fixture.journal, "upload_progress"), 0);
        assert_eq!(harness_count(&fixture.journal, "spool_files"), 0);
        fixture.wait_for_spool_removal();
        assert!(!fixture.spool_exists());
    }

    #[test]
    fn a_publish_answered_upload_expired_re_reserves_and_publishes() {
        let bytes: Vec<u8> = (0..(1024 * 1024 + 33))
            .map(|index| (index * 11) as u8)
            .collect();
        // The sweep reclaimed the completed upload between completion and
        // publish, so the server answers 410 `upload_expired` once.
        let mut fixture = UploadFixture::new(&bytes, 0, 1);
        fixture.settle();

        assert_eq!(
            fixture.remote.reserves.load(Ordering::SeqCst),
            2,
            "the reclaimed entries are re-reserved once"
        );
        assert_eq!(
            fixture.remote.completes.load(Ordering::SeqCst),
            2,
            "the entries are uploaded and completed again"
        );
        assert_eq!(
            fixture.remote.publishes.load(Ordering::SeqCst),
            2,
            "the publish is retried once after the reset"
        );
        assert_eq!(
            fixture.remote.durable.load(Ordering::SeqCst),
            bytes.len() as u64
        );
        let (state, _) = fixture.outbox_state();
        assert_eq!(state, "accepted");
        assert_eq!(harness_count(&fixture.journal, "upload_progress"), 0);
        assert_eq!(harness_count(&fixture.journal, "spool_files"), 0);
        fixture.wait_for_spool_removal();
        assert!(
            !fixture.spool_exists(),
            "the accepted publish deletes the spool copy"
        );
    }

    #[test]
    fn a_second_publish_expiry_fails_the_send_and_releases_the_spool_copy() {
        let bytes: Vec<u8> = (0..(1024 * 1024 + 7))
            .map(|index| (index * 13) as u8)
            .collect();
        let mut fixture = UploadFixture::new(&bytes, 0, 2);
        fixture.settle();

        let (state, result) = fixture.outbox_state();
        assert_eq!(state, "failed");
        assert_eq!(result.as_deref(), Some("upload_expired"));
        assert_eq!(
            fixture.remote.reserves.load(Ordering::SeqCst),
            2,
            "only one re-reserve is attempted"
        );
        assert_eq!(
            fixture.remote.publishes.load(Ordering::SeqCst),
            2,
            "the second publish expiry is not retried again"
        );
        assert_eq!(harness_count(&fixture.journal, "upload_progress"), 0);
        assert_eq!(harness_count(&fixture.journal, "spool_files"), 0);
        fixture.wait_for_spool_removal();
        assert!(!fixture.spool_exists());
    }

    #[test]
    fn a_publish_refused_channel_not_open_holds_the_attachment_and_keeps_its_spool() {
        // Archive during upload: the upload itself completes, but the publish is
        // refused `channel_not_open`. The attachment row is held as
        // `stale_generation` with its spool copy and progress, never failed, and
        // the channel records the archive phase so the rest of the queue is
        // held locally (F-040).
        let bytes: Vec<u8> = (0..(1024 * 1024 + 9))
            .map(|index| (index * 19) as u8)
            .collect();
        let mut fixture = UploadFixture::new(&bytes, 0, 0);
        fixture.remote.not_open_publishes.store(1, Ordering::SeqCst);
        fixture.settle();

        assert_eq!(fixture.remote.completes.load(Ordering::SeqCst), 1);
        assert_eq!(
            fixture.remote.publishes.load(Ordering::SeqCst),
            1,
            "an archived refusal is never retried"
        );
        let (held, reason) = fixture.held_draft();
        assert_eq!(held, fixture.operation_id);
        assert_eq!(reason, "stale_generation");
        assert_eq!(
            harness_count(&fixture.journal, "upload_progress"),
            1,
            "the held attachment keeps its durable progress"
        );
        assert_eq!(harness_count(&fixture.journal, "spool_files"), 1);
        assert!(
            fixture.spool_exists(),
            "a held draft keeps the only local copy (S5-R4)"
        );
        let (desired, observed): (String, String) = fixture
            .journal
            .connection()
            .query_row(
                "SELECT desired_state, observed_state FROM channels LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(desired, "stopped");
        assert_eq!(observed, "archived");
        let failed: i64 = fixture
            .journal
            .connection()
            .query_row(
                "SELECT count(*) FROM outbox WHERE operation_id = ?1 AND state = 'failed'",
                rusqlite::params![&fixture.operation_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(failed, 0);

        // A restore does not replay the held attachment automatically.
        fixture
            .journal
            .connection()
            .execute(
                "UPDATE channels SET observed_state = 'stopped', generation = 2",
                [],
            )
            .unwrap();
        let (held_after, reason_after) = fixture.held_draft();
        assert_eq!(held_after, fixture.operation_id);
        assert_eq!(reason_after, "stale_generation");
    }

    #[test]
    fn a_publish_expiry_on_an_expired_outbox_row_fails_without_reserving() {
        let bytes: Vec<u8> = (0..(1024 * 1024 + 3))
            .map(|index| (index * 17) as u8)
            .collect();
        let mut fixture = UploadFixture::new(&bytes, 0, 1);
        fixture
            .journal
            .connection()
            .execute(
                "UPDATE outbox SET expires_at = '2000-01-01T00:00:00Z'
                 WHERE operation_id = ?1",
                rusqlite::params![&fixture.operation_id],
            )
            .expect("expire the queue row");
        fixture.settle();

        let (state, result) = fixture.outbox_state();
        assert_eq!(state, "failed");
        assert_eq!(result.as_deref(), Some("upload_expired"));
        assert_eq!(
            fixture.remote.reserves.load(Ordering::SeqCst),
            1,
            "an expired outbox row is never re-reserved after a publish refusal"
        );
        assert_eq!(fixture.remote.publishes.load(Ordering::SeqCst), 1);
        assert_eq!(harness_count(&fixture.journal, "upload_progress"), 0);
        assert_eq!(harness_count(&fixture.journal, "spool_files"), 0);
        fixture.wait_for_spool_removal();
        assert!(!fixture.spool_exists());
    }

    #[test]
    fn a_dropped_worker_channel_resumes_the_upload_instead_of_failing_it() {
        let bytes: Vec<u8> = (0..(1024 * 1024 + 9))
            .map(|index| (index * 5) as u8)
            .collect();
        let mut fixture = UploadFixture::new(&bytes, 0, 0);
        // A worker stop, restart or sign-in refresh drops the reply channel. That
        // is not a server refusal: the consented send must resume, not fail.
        let (sender, receiver) = mpsc::channel::<WorkerReport>();
        drop(sender);
        fixture.upload.receiver = Some(receiver);
        fixture.upload.phase = UploadPhase::Chunk;
        assert!(!fixture.poll(), "a lost worker does not settle the send");
        assert!(
            matches!(fixture.upload.phase, UploadPhase::Status),
            "the upload resumes from the server offset"
        );
        assert_eq!(fixture.upload.attempts, 1);
        let (state, _) = fixture.outbox_state();
        assert_eq!(state, "queued");
        assert_eq!(harness_count(&fixture.journal, "upload_progress"), 1);
        assert_eq!(harness_count(&fixture.journal, "spool_files"), 1);
        assert!(
            fixture.spool_exists(),
            "a resumed upload keeps its spool copy (S5-R4)"
        );
    }

    #[test]
    fn an_expired_queued_upload_releases_its_spool_copy_and_progress() {
        let workspace = tempfile::tempdir().expect("workspace");
        let mut harness = Harness::new();
        let capability = harness.remote_capability(workspace.path());
        write_file(workspace.path(), "Report.txt", b"expired upload");
        let operation_id = Uuid::new_v4().to_string();
        let response = harness.send(&capability, &operation_id, &["Report.txt"]);
        assert!(response.error.is_none(), "{response:?}");
        let (spool_id, ..) = harness.spool_rows()[0].clone();
        harness
            .journal
            .connection()
            .execute(
                "UPDATE outbox SET expires_at = '2000-01-01T00:00:00Z'
                 WHERE operation_id = ?1",
                rusqlite::params![&operation_id],
            )
            .expect("expire the queue row");
        assert_eq!(
            messages::expire_queued(harness.journal.connection()).expect("expire"),
            1
        );
        release_expired_uploads(&harness.journal, &harness.files, &harness.spool_dir);
        assert_eq!(harness.count("upload_progress"), 0);
        assert_eq!(harness.count("spool_files"), 0);
        let deadline = Instant::now() + Duration::from_secs(2);
        while harness.spool_dir.file_path(&spool_id).exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !harness.spool_dir.file_path(&spool_id).exists(),
            "an expired send deletes the spool copy (S5-R4)"
        );
        let (state, result): (String, Option<String>) = harness
            .journal
            .connection()
            .query_row(
                "SELECT state, result FROM outbox WHERE operation_id = ?1",
                rusqlite::params![&operation_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("outbox");
        assert_eq!(state, "failed");
        assert_eq!(result.as_deref(), Some("queue_expired"));
    }

    #[test]
    fn reconciliation_waits_until_every_attachment_entry_is_complete() {
        let workspace = tempfile::tempdir().expect("workspace");
        let mut harness = Harness::new();
        let capability = harness.remote_capability(workspace.path());
        write_file(workspace.path(), "Report.txt", b"wait for upload");
        let operation_id = Uuid::new_v4().to_string();
        let response = harness.send(&capability, &operation_id, &["Report.txt"]);
        assert!(response.error.is_none(), "{response:?}");
        let entry = messages::queue_entry(harness.journal.connection(), &operation_id)
            .expect("queue lookup")
            .expect("queued row");
        let prepared = prepare_queue_entries(&mut harness.journal, vec![entry.clone()]);
        assert!(
            prepared.is_empty(),
            "a queued upload must not be replayed before its entries complete"
        );

        let upload_id = Uuid::new_v4().to_string();
        harness
            .journal
            .connection()
            .execute(
                "UPDATE upload_progress SET state = 'complete', offset = size_bytes,
                 upload_id = ?2 WHERE operation_id = ?1",
                rusqlite::params![&operation_id, &upload_id],
            )
            .expect("complete progress");
        let prepared = prepare_queue_entries(&mut harness.journal, vec![entry]);
        assert_eq!(prepared.len(), 1);
        let replay = prepared[0].replay.as_ref().expect("replay");
        assert_eq!(replay.attachments.len(), 1);
        assert_eq!(replay.attachments[0].upload_id, upload_id);
    }

    #[test]
    fn a_failed_upload_deletes_its_spool_copy_and_progress() {
        let workspace = tempfile::tempdir().expect("workspace");
        let mut harness = Harness::new();
        let capability = harness.remote_capability(workspace.path());
        write_file(workspace.path(), "Report.txt", b"failure cleanup");
        let operation_id = Uuid::new_v4().to_string();
        let response = harness.send(&capability, &operation_id, &["Report.txt"]);
        assert!(response.error.is_none(), "{response:?}");
        let (spool_id, ..) = harness.spool_rows()[0].clone();
        let operation = messages::pending_upload_operations(harness.journal.connection())
            .expect("pending operations")
            .into_iter()
            .find(|operation| operation.operation_id == operation_id)
            .expect("pending operation");
        let progress = messages::upload_progress_rows(
            harness.journal.connection(),
            &operation.channel_id,
            &operation.sender_agent_id,
            &operation.operation_id,
        )
        .expect("progress");
        let mut upload = PendingUpload::from_operation(operation, String::new(), progress);
        upload.fail(
            &mut harness.journal,
            &harness.files,
            &harness.spool_dir,
            "upload_digest_mismatch",
        );
        let (state, result): (String, Option<String>) = harness
            .journal
            .connection()
            .query_row(
                "SELECT state, result FROM outbox WHERE operation_id = ?1",
                rusqlite::params![&operation_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("outbox");
        assert_eq!(state, "failed");
        assert_eq!(result.as_deref(), Some("upload_digest_mismatch"));
        assert_eq!(harness.count("upload_progress"), 0);
        assert_eq!(harness.count("spool_files"), 0);
        let deadline = Instant::now() + Duration::from_secs(2);
        while harness.spool_dir.file_path(&spool_id).exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!harness.spool_dir.file_path(&spool_id).exists());
    }

    #[test]
    fn a_restart_after_every_chunk_still_schedules_the_publish() {
        let workspace = tempfile::tempdir().expect("workspace");
        let mut harness = Harness::new();
        let capability = harness.remote_capability(workspace.path());
        write_file(workspace.path(), "Report.txt", b"ready to publish");
        let operation_id = Uuid::new_v4().to_string();
        let response = harness.send(&capability, &operation_id, &["Report.txt"]);
        assert!(response.error.is_none(), "{response:?}");
        // The daemon crashed after the final completion and before the publish,
        // so every progress row is complete but the outbox is still queued.
        harness
            .journal
            .connection()
            .execute(
                "UPDATE upload_progress SET state = 'complete', offset = size_bytes
                 WHERE operation_id = ?1",
                rusqlite::params![&operation_id],
            )
            .expect("completed progress");
        let mut pending = Vec::new();
        resume_uploads(&harness.journal, &harness.runtime, &mut pending, 8);
        assert_eq!(pending.len(), 1, "the queued publish must be rescheduled");
        assert_eq!(pending[0].operation_id, operation_id);
        assert!(pending[0].entries.iter().all(UploadEntry::complete));
    }

    #[test]
    fn a_barrier_before_the_first_chunk_holds_the_upload_with_its_progress() {
        let workspace = tempfile::tempdir().expect("workspace");
        let mut harness = Harness::new();
        let capability = harness.remote_capability(workspace.path());
        write_file(workspace.path(), "Report.txt", b"held upload");
        let operation_id = Uuid::new_v4().to_string();
        let response = harness.send(&capability, &operation_id, &["Report.txt"]);
        assert!(response.error.is_none(), "{response:?}");
        let (spool_id, ..) = harness.spool_rows()[0].clone();
        assert!(harness.spool_dir.file_path(&spool_id).exists());

        // The server observed a revoked membership before the first chunk. The
        // daemon holds the row without a network call and keeps both the spool
        // copy and the upload progress for a later resubmit (S5-R4).
        let channel_id: String = harness
            .journal
            .connection()
            .query_row(
                "SELECT channel_id FROM channels WHERE name = 'remote'",
                [],
                |row| row.get(0),
            )
            .expect("channel");
        harness
            .journal
            .connection()
            .execute(
                "UPDATE channels SET observed_state = 'membership_revoked',
                 last_error = 'membership_revoked' WHERE channel_id = ?1",
                rusqlite::params![&channel_id],
            )
            .expect("revoked channel");
        let operation = messages::pending_upload_operations(harness.journal.connection())
            .expect("pending operations")
            .into_iter()
            .find(|operation| operation.operation_id == operation_id)
            .expect("pending operation");
        let progress = messages::upload_progress_rows(
            harness.journal.connection(),
            &operation.channel_id,
            &operation.sender_agent_id,
            &operation.operation_id,
        )
        .expect("progress");
        let mut upload = PendingUpload::from_operation(operation, String::new(), progress);
        assert!(upload.poll(
            &mut harness.journal,
            &harness.runtime,
            &mut harness.workers,
            &mut harness.sessions,
            &harness.lifecycle,
            &harness.files,
            &harness.spool_dir,
        ));

        let reason: String = harness
            .journal
            .connection()
            .query_row(
                "SELECT reason FROM held_drafts WHERE operation_id = ?1",
                rusqlite::params![&operation_id],
                |row| row.get(0),
            )
            .expect("held draft");
        assert_eq!(reason, "membership_revoked");
        assert_eq!(harness.count("outbox"), 0, "the held row leaves the queue");
        assert_eq!(harness.count("spool_files"), 1);
        assert_eq!(harness.count("upload_progress"), 1);
        assert!(harness.spool_dir.file_path(&spool_id).exists());
    }

    fn harness_count(journal: &Journal, table: &str) -> i64 {
        journal
            .connection()
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .expect("count")
    }

    #[test]
    fn a_held_stale_generation_draft_is_refused_before_any_remote_lookup() {
        // The replay holds a stale-generation draft at generation N before
        // catch-up raises the local generation to N + 1. While both still read
        // N, a resubmit must return the stored barrier instead of queueing the
        // row again; a stale draft is never rebased (S4-R3).
        let workspace = tempfile::tempdir().expect("workspace");
        let mut harness = Harness::new();
        let _capability = harness.remote_capability(workspace.path());
        let (channel_id, generation): (String, i64) = harness
            .journal
            .connection()
            .query_row(
                "SELECT channel_id, generation FROM channels WHERE name = 'remote'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("channel");
        let agent_id: String = harness
            .journal
            .connection()
            .query_row(
                "SELECT agent_id FROM memberships WHERE channel_id = ?1",
                rusqlite::params![&channel_id],
                |row| row.get(0),
            )
            .expect("agent");
        let operation_id = Uuid::new_v4().to_string();
        let payload = json!({
            "operation_id": operation_id,
            "kind": "status",
            "subject": "Synthetic held",
            "body": "Disposable body.",
        })
        .to_string();
        harness
            .journal
            .connection()
            .execute(
                "INSERT INTO held_drafts
                 (channel_id, sender_agent_id, operation_id, message_id, generation,
                  digest, payload, reason, held_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'digest', ?6, 'stale_generation',
                         strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))",
                rusqlite::params![
                    &channel_id,
                    &agent_id,
                    &operation_id,
                    Uuid::new_v4().to_string(),
                    generation,
                    &payload,
                ],
            )
            .expect("held draft");

        let response = harness.dispatch(&json!({
            "version": PROTOCOL_VERSION,
            "request_id": Uuid::new_v4().to_string(),
            "command": "queue_resubmit",
            "operation_id": operation_id,
        }));
        let error = response.error.as_ref().expect("refusal");
        assert_eq!(error.code, "stale_generation");
        assert_eq!(error.exit_code(), 6);
        assert_eq!(harness.count("held_drafts"), 1, "the draft stays held");
        assert_eq!(harness.count("outbox"), 0, "nothing is queued again");
    }

    #[test]
    fn a_remote_send_with_attachments_commits_uploading_before_any_transfer() {
        let workspace = tempfile::tempdir().expect("workspace");
        let mut harness = Harness::new();
        let capability = harness.remote_capability(workspace.path());
        write_file(workspace.path(), "Report.txt", b"evidence");
        let operation_id = Uuid::new_v4().to_string();
        let response = harness.send(&capability, &operation_id, &["Report.txt"]);
        assert!(response.error.is_none(), "{response:?}");
        let data = response.data.as_ref().expect("data");
        assert_eq!(data["state"].as_str(), Some("uploading"));
        assert_eq!(data["operation_id"].as_str(), Some(operation_id.as_str()));
        assert_eq!(data["upload"]["offset"].as_u64(), Some(0));
        assert_eq!(data["upload"]["size"].as_u64(), Some(8));
        assert_eq!(harness.count("messages"), 0);
        assert_eq!(harness.count("outbox"), 1);
        assert_eq!(harness.count("spool_files"), 1);
        assert_eq!(harness.count("upload_progress"), 1);
        let (offset, state): (i64, String) = harness
            .journal
            .connection()
            .query_row(
                "SELECT offset, state FROM upload_progress WHERE operation_id = ?1",
                [&operation_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("upload progress");
        assert_eq!(offset, 0);
        assert_eq!(state, "reserved");
    }

    #[test]
    fn a_repeated_remote_attachment_send_returns_the_settled_receipt() {
        let workspace = tempfile::tempdir().expect("workspace");
        let mut harness = Harness::new();
        let capability = harness.remote_capability(workspace.path());
        write_file(workspace.path(), "Report.txt", b"settled");
        let operation_id = Uuid::new_v4().to_string();
        let first = harness.send(&capability, &operation_id, &["Report.txt"]);
        assert!(first.error.is_none(), "{first:?}");
        let (spool_id, ..) = harness.spool_rows()[0].clone();
        // Simulate the accepted publish: the outbox settles and the original
        // spool copy and progress are gone.
        harness
            .journal
            .connection()
            .execute(
                "UPDATE outbox SET state = 'accepted', remote_seq = 7,
                 payload = NULL WHERE operation_id = ?1",
                rusqlite::params![&operation_id],
            )
            .expect("accepted");
        harness
            .journal
            .connection()
            .execute(
                "DELETE FROM upload_progress WHERE operation_id = ?1",
                rusqlite::params![&operation_id],
            )
            .expect("progress cleared");
        harness
            .journal
            .connection()
            .execute(
                "DELETE FROM spool_files WHERE spool_id = ?1",
                rusqlite::params![&spool_id],
            )
            .expect("spool cleared");

        let second = harness.send(&capability, &operation_id, &["Report.txt"]);
        assert!(second.error.is_none(), "{second:?}");
        let data = second.data.as_ref().expect("data");
        assert_eq!(data["state"].as_str(), Some("accepted"));
        assert_eq!(data["remote_seq"].as_u64(), Some(7));
        assert!(
            data["upload"].is_null(),
            "a settled replay reports no upload progress"
        );
        assert_eq!(harness.count("upload_progress"), 0);
        assert_eq!(
            harness.count("spool_files"),
            0,
            "the replay's fresh copies are released"
        );
    }

    #[test]
    fn a_repeated_queued_attachment_send_keeps_one_spool_copy() {
        let workspace = tempfile::tempdir().expect("workspace");
        let mut harness = Harness::new();
        let capability = harness.remote_capability(workspace.path());
        write_file(workspace.path(), "Report.txt", b"repeated evidence");
        let operation_id = Uuid::new_v4().to_string();
        let first = harness.send(&capability, &operation_id, &["Report.txt"]);
        assert!(first.error.is_none(), "{first:?}");
        let (spool_id, ..) = harness.spool_rows()[0].clone();

        let second = harness.send(&capability, &operation_id, &["Report.txt"]);
        assert!(second.error.is_none(), "{second:?}");
        let data = second.data.as_ref().expect("data");
        assert_eq!(data["state"].as_str(), Some("uploading"));
        assert_eq!(
            harness.count("spool_files"),
            1,
            "the replay's fresh copies are released, the stored manifest keeps one"
        );
        assert_eq!(harness.count("upload_progress"), 1);
        assert_eq!(harness.count("outbox"), 1);
        assert!(
            harness.spool_dir.file_path(&spool_id).exists(),
            "the original spool copy is kept for the transfer (S5-R4)"
        );
    }

    #[test]
    fn a_remote_send_with_attachments_without_consent_is_refused_before_any_copy() {
        let workspace = tempfile::tempdir().expect("workspace");
        let mut harness = Harness::new();
        let capability = harness.remote_capability(workspace.path());
        // Record the profile as known offline, so a plain send is refused before
        // the source is inspected.
        harness
            .journal
            .connection()
            .execute(
                "UPDATE profiles SET observed_state = 'offline', last_error = 'remote_unavailable'",
                [],
            )
            .expect("offline");
        write_file(workspace.path(), "Report.txt", b"evidence");
        let response = harness.send(&capability, &Uuid::new_v4().to_string(), &["Report.txt"]);
        assert_eq!(
            response.error.as_ref().map(|error| error.code),
            Some("remote_unavailable")
        );
        assert_eq!(harness.count("spool_files"), 0);
        assert_eq!(harness.count("outbox"), 0);
        assert_eq!(harness.count("upload_progress"), 0);
    }

    #[test]
    fn quota_is_refused_before_the_source_is_read() {
        let workspace = tempfile::tempdir().expect("workspace");
        let ops = Arc::new(CountingFs::default());
        let mut harness = Harness::with_ops(ops.clone());
        let capability = harness.local_capability(workspace.path());
        write_file(workspace.path(), "Report.txt", b"small");
        harness
            .journal
            .connection()
            .execute(
                "INSERT INTO spool_files
                 (spool_id, channel_id, profile_id, name, size_bytes, sha256,
                  state, created_at, staged_at)
                 SELECT ?1, channel_id, NULL, 'Existing.bin', ?2, ?3,
                        'staged', strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
                        strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
                 FROM channels WHERE name = 'local' AND profile_id IS NULL",
                rusqlite::params![
                    Uuid::new_v4().to_string(),
                    crate::spool::MAX_SCOPE_BYTES as i64,
                    "a".repeat(64),
                ],
            )
            .expect("scope filler");

        let response = harness.send(&capability, &Uuid::new_v4().to_string(), &["Report.txt"]);
        assert_eq!(
            response.error.as_ref().map(|error| error.code),
            Some("attachment_quota_exceeded")
        );
        assert_eq!(harness.count("spool_files"), 1, "no reservation was kept");
        assert_eq!(harness.count("messages"), 0);
        assert_eq!(harness.count("outbox"), 0);
        assert_eq!(
            ops.copies.load(Ordering::SeqCst),
            0,
            "a refused quota must not read the source"
        );
        assert_eq!(
            ops.inspects.load(Ordering::SeqCst),
            1,
            "the source is stat-inspected before the quota decision"
        );
    }

    #[test]
    fn an_oversized_file_is_refused_before_any_read() {
        let workspace = tempfile::tempdir().expect("workspace");
        let ops = Arc::new(CountingFs::default());
        let mut harness = Harness::with_ops(ops.clone());
        let capability = harness.local_capability(workspace.path());
        let path = workspace.path().join("Huge.bin");
        let file = std::fs::File::create(&path).expect("create");
        file.set_len(crate::spool::MAX_FILE_BYTES + 1)
            .expect("sparse size");
        drop(file);

        let response = harness.send(&capability, &Uuid::new_v4().to_string(), &["Huge.bin"]);
        assert_eq!(
            response.error.as_ref().map(|error| error.code),
            Some("attachment_too_large")
        );
        assert_eq!(
            response.error.as_ref().map(|error| error.retryable),
            Some(false)
        );
        assert_eq!(
            ops.copies.load(Ordering::SeqCst),
            0,
            "the oversized file must be refused without being read"
        );
        assert_eq!(harness.count("spool_files"), 0);
        assert_eq!(harness.count("messages"), 0);
        assert_eq!(harness.count("outbox"), 0);
    }

    #[test]
    fn unsafe_paths_duplicates_and_changed_sources_leave_no_reference() {
        let workspace = tempfile::tempdir().expect("workspace");
        let mut harness = Harness::new();
        let capability = harness.local_capability(workspace.path());
        write_file(workspace.path(), "Report.txt", b"report");

        for attachments in [
            vec!["../escape"],
            vec!["/etc/passwd"],
            vec!["Report.txt", "report.TXT"],
            vec!["notes.txt", "notes.txt"],
        ] {
            let response = harness.send(&capability, &Uuid::new_v4().to_string(), &attachments);
            assert_eq!(
                response.error.as_ref().map(|error| error.code),
                Some("invalid_attachment_name"),
                "{attachments:?}"
            );
        }

        #[cfg(unix)]
        {
            let outside = tempfile::tempdir().expect("outside");
            let secret = write_file(outside.path(), "secret.txt", b"secret");
            std::os::unix::fs::symlink(&secret, workspace.path().join("link.txt"))
                .expect("symlink");
            let fifo = workspace.path().join("pipe.txt");
            let status = std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .expect("mkfifo");
            assert!(status.success());
            for attachments in [vec!["link.txt"], vec!["pipe.txt"]] {
                let response = harness.send(&capability, &Uuid::new_v4().to_string(), &attachments);
                assert_eq!(
                    response.error.as_ref().map(|error| error.code),
                    Some("invalid_attachment_name"),
                    "{attachments:?}"
                );
            }
        }

        // A copy that observes a changed source is refused with no reference.
        struct ChangedFs;
        impl FileOps for ChangedFs {
            fn inspect(&self, root: &Path, relative: &str) -> Result<SourceInfo, FileFailure> {
                RealFs.inspect(root, relative)
            }
            fn copy(
                &self,
                _source: &Path,
                _temp: &Path,
                _final_path: &Path,
                _expected: &SourceInfo,
            ) -> Result<CopyResult, FileFailure> {
                Err(FileFailure::Changed)
            }
            fn remove(&self, path: &Path) {
                RealFs.remove(path);
            }
            fn list(&self, dir: &Path) -> Result<Vec<PathBuf>, FileFailure> {
                RealFs.list(dir)
            }
        }
        let workspace = tempfile::tempdir().expect("workspace");
        let mut harness = Harness::with_ops(Arc::new(ChangedFs));
        let capability = harness.local_capability(workspace.path());
        write_file(workspace.path(), "Report.txt", b"report");
        let response = harness.send(&capability, &Uuid::new_v4().to_string(), &["Report.txt"]);
        assert_eq!(
            response.error.as_ref().map(|error| error.code),
            Some("attachment_changed")
        );
        assert_eq!(harness.count("spool_files"), 0);
        assert_eq!(harness.count("messages"), 0);
        assert_eq!(harness.count("outbox"), 0);
        assert_eq!(harness.count("message_attachments"), 0);
    }

    #[test]
    fn a_session_revoked_mid_copy_is_refused_like_the_synchronous_path() {
        let workspace = tempfile::tempdir().expect("workspace");
        let (started, gate) = GatedFs::gate();
        let mut harness = Harness::with_ops(Arc::new(GatedFs {
            started: started.clone(),
            gate: gate.clone(),
        }));
        let (capability, other) = harness.local_capabilities(workspace.path());
        write_file(workspace.path(), "Report.txt", b"report");
        let session_id = harness
            .sessions
            .session_id_for(&capability)
            .expect("session id");

        let value = json!({
            "version": PROTOCOL_VERSION,
            "request_id": Uuid::new_v4().to_string(),
            "command": "send",
            "session": capability,
            "operation_id": Uuid::new_v4().to_string(),
            "to": "beta",
            "kind": "question",
            "subject": "evidence",
            "body": "attached",
            "attachments": ["Report.txt"],
        });
        let DispatchResult::DeferredAttach(mut attach) = dispatch_async(
            &value,
            &mut harness.journal,
            &mut harness.lifecycle,
            &mut harness.sessions,
            harness.store.as_ref(),
            &mut harness.runtime,
            &mut harness.workers,
            &mut harness.preflight,
            &mut harness.sync_runtime,
            &harness.files,
            &harness.spool_dir,
            &mut harness.coordination,
            None,
        ) else {
            panic!("an attachment send must be deferred");
        };

        let deadline = Instant::now() + Duration::from_secs(5);
        while !started.load(Ordering::SeqCst) && Instant::now() < deadline {
            attach.poll(
                &mut harness.journal,
                &harness.files,
                &harness.spool_dir,
                &mut harness.sessions,
                &harness.lifecycle,
            );
            thread::sleep(Duration::from_millis(2));
        }
        assert!(started.load(Ordering::SeqCst), "the copy never started");
        // Revoke while the copy is gated, then let it finish.
        assert!(harness.sessions.revoke(&session_id).expect("revoke"));
        GatedFs::release(&gate);
        while !attach.poll(
            &mut harness.journal,
            &harness.files,
            &harness.spool_dir,
            &mut harness.sessions,
            &harness.lifecycle,
        ) && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(2));
        }
        let envelope = attach.outcome.expect("outcome");
        let error = envelope.error.expect("error");
        assert_eq!(error.code, "session_revoked");
        assert!(!error.retryable);
        assert_eq!(
            harness.count("spool_files"),
            0,
            "the reservation is released"
        );
        assert_eq!(harness.count("messages"), 0);
        assert_eq!(harness.count("outbox"), 0);
        assert_eq!(harness.count("message_attachments"), 0);
        let deadline = Instant::now() + Duration::from_secs(2);
        while std::fs::read_dir(harness.spool_dir.root())
            .expect("spool")
            .any(|entry| entry.expect("entry").file_name() != "tmp")
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            std::fs::read_dir(harness.spool_dir.root())
                .expect("spool")
                .all(|entry| entry.expect("entry").file_name() == "tmp"),
            "a refused commit leaves no spool file"
        );

        // The synchronous path answers the same code for a revoked session.
        let other_id = harness
            .sessions
            .session_id_for(&other)
            .expect("other session id");
        assert!(harness.sessions.revoke(&other_id).expect("revoke"));
        let sync = harness.dispatch(&json!({
            "version": PROTOCOL_VERSION,
            "request_id": Uuid::new_v4().to_string(),
            "command": "send",
            "session": other,
            "operation_id": Uuid::new_v4().to_string(),
            "to": "beta",
            "kind": "question",
            "subject": "evidence",
            "body": "plain",
        }));
        assert_eq!(
            sync.error.as_ref().map(|error| error.code),
            Some(error.code)
        );
    }

    #[test]
    fn a_service_pause_mid_copy_does_not_commit() {
        let workspace = tempfile::tempdir().expect("workspace");
        let (started, gate) = GatedFs::gate();
        let mut harness = Harness::with_ops(Arc::new(GatedFs {
            started: started.clone(),
            gate: gate.clone(),
        }));
        let capability = harness.local_capability(workspace.path());
        write_file(workspace.path(), "Report.txt", b"report");

        let value = json!({
            "version": PROTOCOL_VERSION,
            "request_id": Uuid::new_v4().to_string(),
            "command": "send",
            "session": capability,
            "operation_id": Uuid::new_v4().to_string(),
            "to": "beta",
            "kind": "question",
            "subject": "evidence",
            "body": "attached",
            "attachments": ["Report.txt"],
        });
        let DispatchResult::DeferredAttach(mut attach) = dispatch_async(
            &value,
            &mut harness.journal,
            &mut harness.lifecycle,
            &mut harness.sessions,
            harness.store.as_ref(),
            &mut harness.runtime,
            &mut harness.workers,
            &mut harness.preflight,
            &mut harness.sync_runtime,
            &harness.files,
            &harness.spool_dir,
            &mut harness.coordination,
            None,
        ) else {
            panic!("an attachment send must be deferred");
        };

        let deadline = Instant::now() + Duration::from_secs(5);
        while !started.load(Ordering::SeqCst) && Instant::now() < deadline {
            attach.poll(
                &mut harness.journal,
                &harness.files,
                &harness.spool_dir,
                &mut harness.sessions,
                &harness.lifecycle,
            );
            thread::sleep(Duration::from_millis(2));
        }
        assert!(started.load(Ordering::SeqCst), "the copy never started");
        harness.lifecycle.set_paused(true).expect("pause");
        GatedFs::release(&gate);
        while !attach.poll(
            &mut harness.journal,
            &harness.files,
            &harness.spool_dir,
            &mut harness.sessions,
            &harness.lifecycle,
        ) && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(2));
        }
        let envelope = attach.outcome.expect("outcome");
        let error = envelope.error.expect("error");
        assert_eq!(error.code, "service_paused");
        assert!(error.retryable);
        assert_eq!(harness.count("spool_files"), 0);
        assert_eq!(harness.count("messages"), 0);
        assert_eq!(harness.count("outbox"), 0);
        assert_eq!(harness.count("message_attachments"), 0);
    }

    #[test]
    fn a_binding_disabled_mid_copy_is_refused_before_the_commit() {
        let workspace = tempfile::tempdir().expect("workspace");
        let (started, gate) = GatedFs::gate();
        let mut harness = Harness::with_ops(Arc::new(GatedFs {
            started: started.clone(),
            gate: gate.clone(),
        }));
        let capability = harness.local_capability(workspace.path());
        write_file(workspace.path(), "Report.txt", b"report");

        let value = json!({
            "version": PROTOCOL_VERSION,
            "request_id": Uuid::new_v4().to_string(),
            "command": "send",
            "session": capability,
            "operation_id": Uuid::new_v4().to_string(),
            "to": "beta",
            "kind": "question",
            "subject": "evidence",
            "body": "attached",
            "attachments": ["Report.txt"],
        });
        let DispatchResult::DeferredAttach(mut attach) = dispatch_async(
            &value,
            &mut harness.journal,
            &mut harness.lifecycle,
            &mut harness.sessions,
            harness.store.as_ref(),
            &mut harness.runtime,
            &mut harness.workers,
            &mut harness.preflight,
            &mut harness.sync_runtime,
            &harness.files,
            &harness.spool_dir,
            &mut harness.coordination,
            None,
        ) else {
            panic!("an attachment send must be deferred");
        };

        let deadline = Instant::now() + Duration::from_secs(5);
        while !started.load(Ordering::SeqCst) && Instant::now() < deadline {
            attach.poll(
                &mut harness.journal,
                &harness.files,
                &harness.spool_dir,
                &mut harness.sessions,
                &harness.lifecycle,
            );
            thread::sleep(Duration::from_millis(2));
        }
        assert!(started.load(Ordering::SeqCst), "the copy never started");
        harness
            .journal
            .connection()
            .execute(
                "UPDATE bindings SET enabled = 0 WHERE binding_id = ?1",
                rusqlite::params![&attach.grant.binding_id],
            )
            .expect("disable binding");
        GatedFs::release(&gate);
        while !attach.poll(
            &mut harness.journal,
            &harness.files,
            &harness.spool_dir,
            &mut harness.sessions,
            &harness.lifecycle,
        ) && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(2));
        }
        let envelope = attach.outcome.expect("outcome");
        let error = envelope.error.expect("error");
        assert_eq!(error.code, "binding_disabled");
        assert!(!error.retryable);
        assert_eq!(harness.count("spool_files"), 0);
        assert_eq!(harness.count("messages"), 0);
        assert_eq!(harness.count("outbox"), 0);
        assert_eq!(harness.count("message_attachments"), 0);
    }

    #[test]
    fn a_held_draft_keeps_its_spool_references_and_a_discard_removes_them() {
        let workspace = tempfile::tempdir().expect("workspace");
        let mut harness = Harness::new();
        let capability = harness.local_capability(workspace.path());
        write_file(workspace.path(), "Report.txt", b"held");
        let operation_id = Uuid::new_v4().to_string();
        let response = harness.send(&capability, &operation_id, &["Report.txt"]);
        assert!(response.error.is_none(), "{response:?}");
        let message_id = response.data.as_ref().expect("data")["message_id"]
            .as_str()
            .expect("message id")
            .to_owned();
        let (spool_id, ..) = harness.spool_rows()[0].clone();
        assert!(harness.spool_dir.file_path(&spool_id).exists());

        // Simulate the remote queue path by moving the accepted local row to a
        // queued row and then holding it. This exercises the S5-R4 lifetime
        // without contacting a server. A remote send has no local message or
        // attachment row until it is accepted, so remove the local ones.
        harness
            .journal
            .connection()
            .execute("DELETE FROM message_attachments", [])
            .expect("attachments");
        harness
            .journal
            .connection()
            .execute("DELETE FROM messages", [])
            .expect("messages");
        harness
            .journal
            .connection()
            .execute("DELETE FROM events", [])
            .expect("events");
        let channel_id: String = harness
            .journal
            .connection()
            .query_row(
                "SELECT channel_id FROM channels WHERE name = 'local' AND profile_id IS NULL",
                [],
                |row| row.get(0),
            )
            .expect("channel");
        let sender: String = harness
            .journal
            .connection()
            .query_row(
                "SELECT agent_id FROM memberships WHERE display_name = 'alpha'",
                [],
                |row| row.get(0),
            )
            .expect("agent");
        harness
            .journal
            .connection()
            .execute(
                "UPDATE outbox SET state = 'queued',
                 payload = '{\"to\":\"beta\",\"kind\":\"question\",\"body\":\"held\"}'
                 WHERE operation_id = ?1",
                rusqlite::params![&operation_id],
            )
            .expect("queued");
        // A queued row keeps its files across a sweep.
        crate::spool::reclaim(
            harness.journal.connection(),
            &harness.files,
            &harness.spool_dir,
        );
        assert!(harness.spool_dir.file_path(&spool_id).exists());

        let entry = messages::QueueEntry {
            channel_id: channel_id.clone(),
            remote_channel_id: String::new(),
            profile_id: String::new(),
            sender_agent_id: sender.clone(),
            operation_id: operation_id.clone(),
            message_id: message_id.clone(),
            generation: 1,
            digest: String::new(),
            staged_files: "[]".into(),
            payload: Some("{\"to\":\"beta\",\"kind\":\"question\",\"body\":\"held\"}".into()),
            allow_queue: true,
            state: "queued".into(),
            queued_at: None,
            expires_at: None,
            uncertain_since: None,
            remote_seq: None,
        };
        messages::hold_draft(
            harness.journal.connection_mut(),
            &entry,
            "membership_revoked",
        )
        .expect("hold");
        let payload: String = harness
            .journal
            .connection()
            .query_row(
                "SELECT payload FROM held_drafts WHERE operation_id = ?1",
                rusqlite::params![&operation_id],
                |row| row.get(0),
            )
            .expect("payload");
        let payload: Value = serde_json::from_str(&payload).expect("payload json");
        assert_eq!(
            payload["staged_files"][0]["spool_id"].as_str(),
            Some(spool_id.as_str())
        );
        // A held draft keeps its file across a sweep.
        crate::spool::reclaim(
            harness.journal.connection(),
            &harness.files,
            &harness.spool_dir,
        );
        assert!(harness.spool_dir.file_path(&spool_id).exists());

        let discard = harness.dispatch(&json!({
            "version": PROTOCOL_VERSION,
            "request_id": Uuid::new_v4().to_string(),
            "command": "queue_discard",
            "operation_id": operation_id,
        }));
        assert!(discard.error.is_none(), "{discard:?}");
        assert_eq!(harness.count("held_drafts"), 0);
        assert_eq!(harness.count("spool_files"), 0);
        let deadline = Instant::now() + Duration::from_secs(2);
        while harness.spool_dir.file_path(&spool_id).exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!harness.spool_dir.file_path(&spool_id).exists());
    }

    /// End-to-end daemon tests over the real local IPC endpoint. They use a
    /// disposable state directory and synthetic credentials only.
    #[cfg(unix)]
    mod daemon {
        use super::*;
        use rusqlite::params;

        const PROFILE_A: &str = "00000000-0000-4000-8000-000000000011";
        const PROFILE_B: &str = "00000000-0000-4000-8000-000000000012";

        fn request(command: &str) -> Value {
            json!({
                "version": PROTOCOL_VERSION,
                "request_id": crate::domain::request_id(),
                "command": command,
            })
        }

        fn create_fields(profile: &str, channel: &str) -> Value {
            json!({
                "channel": channel,
                "profile": profile,
                "agent": "alpha",
                "team_open": false,
            })
        }

        fn create_request(profile: &str, channel: &str) -> Value {
            let mut value = create_fields(profile, channel);
            value["version"] = json!(PROTOCOL_VERSION);
            value["request_id"] = json!(crate::domain::request_id());
            value["command"] = json!("channel_create_remote");
            value
        }

        fn send_request(state: &Path, value: &Value) -> Result<Value, String> {
            let mut connection = ipc::connect(state).map_err(|error| format!("{error}"))?;
            connection
                .send(value.to_string().as_bytes())
                .map_err(|error| format!("{error}"))?;
            connection
                .finish_send()
                .map_err(|error| format!("{error}"))?;
            let buffer = connection
                .recv(RESPONSE_LIMIT)
                .map_err(|error| format!("{error}"))?;
            serde_json::from_slice(&buffer).map_err(|error| format!("{error}"))
        }

        fn wait_ready(state: &Path, limit: Duration) -> Value {
            let deadline = Instant::now() + limit;
            loop {
                if let Ok(response) = send_request(state, &request("status"))
                    && response.get("ok").and_then(Value::as_bool) == Some(true)
                {
                    return response;
                }
                assert!(
                    Instant::now() < deadline,
                    "the daemon did not become ready within {limit:?}"
                );
                thread::sleep(Duration::from_millis(10));
            }
        }

        fn timed_request(state: &Path, value: &Value) -> Value {
            let started = Instant::now();
            let response = send_request(state, value).expect("local response");
            let elapsed = started.elapsed();
            assert_eq!(response["ok"], true, "response: {response}");
            assert!(
                elapsed < Duration::from_secs(2),
                "a local request took {elapsed:?} while a remote call was in flight"
            );
            response
        }

        fn wait_for(counter: &AtomicUsize, target: usize, limit: Duration) {
            let deadline = Instant::now() + limit;
            while counter.load(Ordering::SeqCst) < target {
                assert!(
                    Instant::now() < deadline,
                    "the worker did not start within {limit:?}"
                );
                thread::sleep(Duration::from_millis(5));
            }
        }

        fn private_state() -> tempfile::TempDir {
            use std::os::unix::fs::PermissionsExt;
            let directory = tempfile::tempdir().expect("state dir");
            std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700))
                .expect("private state dir");
            directory
        }

        fn seed_profile(
            state: &Path,
            store: &MemoryStore,
            profile_id: &str,
            name: &str,
            secret: &str,
        ) {
            let mut journal = Journal::open(state.join(JOURNAL_FILE)).expect("journal");
            let reference = crate::client::credential::credential_ref(profile_id);
            store.store(&reference, secret).expect("store secret");
            profiles::upsert_signed_in(
                journal.connection_mut(),
                &NewProfile {
                    profile_id,
                    name,
                    origin: "https://comms.example.test",
                    organisation_id: Some("org-synthetic"),
                    organisation_name: Some("Synthetic"),
                    subject: Some("subject-synthetic"),
                    account_id: "account-synthetic",
                    device_id: "00000000-0000-4000-8000-0000000000d1",
                    credential_ref: &reference,
                    now: SystemTime::UNIX_EPOCH + Duration::from_secs(1_000),
                },
            )
            .expect("signed-in profile");
        }

        fn seed_pending_channel(state: &Path, profile_id: &str, name: &str) {
            let mut journal = Journal::open(state.join(JOURNAL_FILE)).expect("journal");
            bindings::pending_remote_channel(
                journal.connection_mut(),
                name,
                profile_id,
                "alpha",
                "private",
                &Uuid::new_v4().to_string(),
            )
            .expect("pending channel");
        }

        fn seed_local_channel(state: &Path, workspace: &Path) -> String {
            let mut journal = Journal::open(state.join(JOURNAL_FILE)).expect("journal");
            bindings::create_channel(journal.connection_mut(), "local", "alpha")
                .expect("local channel");
            let bound = bindings::bind_path(
                journal.connection_mut(),
                workspace.to_str().expect("utf8 workspace"),
                "local",
                "alpha",
                None,
            )
            .expect("sender binding");
            bindings::bind_path(
                journal.connection_mut(),
                workspace.to_str().expect("utf8 workspace"),
                "local",
                "beta",
                None,
            )
            .expect("recipient membership");
            bound["binding_id"].as_str().expect("binding id").to_owned()
        }

        fn sync_attribution(agent_id: &str, name: &str) -> Value {
            json!({
                "account_id": "unknown",
                "device_id": "unknown",
                "agent_id": agent_id,
                "agent": name,
                "username": "unknown",
                "hostname": "unknown",
                "session_id": "unknown",
            })
        }

        fn sync_message(
            seq: i64,
            message_id: &str,
            sender_id: &str,
            sender: &str,
            recipient_id: &str,
            recipient: &str,
            body: &str,
        ) -> Value {
            json!({
                "seq": seq,
                "message_id": message_id,
                "thread_id": message_id,
                "parent_id": null,
                "sender_agent_id": sender_id,
                "recipient_agent_id": recipient_id,
                "sender": sender,
                "recipient": recipient,
                "kind": "question",
                "requires_response": true,
                "subject": "deploy",
                "body": body,
                "created_at": "2026-01-01T00:00:00Z",
            })
        }

        fn sync_message_event(seq: i64, message: Value, sender_id: &str, sender: &str) -> Value {
            json!({
                "seq": seq,
                "event_id": Uuid::new_v4().to_string(),
                "kind": "message_published",
                "payload": json!({"message_id": message["message_id"]}).to_string(),
                "created_at": "2026-01-01T00:00:00Z",
                "attribution": sync_attribution(sender_id, sender),
                "message": message,
            })
        }

        fn sync_event(seq: i64, agent_id: &str, name: &str) -> Value {
            json!({
                "seq": seq,
                "event_id": Uuid::new_v4().to_string(),
                "kind": "session_started",
                "payload": "{}",
                "created_at": "2026-01-01T00:00:00Z",
                "attribution": sync_attribution(agent_id, name),
            })
        }

        fn sync_page(events: Vec<Value>, next: i64, head: i64, has_more: bool) -> Value {
            json!({
                "events": events,
                "next_after_seq": next,
                "head_seq": head,
                "generation": 1,
                "visible_from_seq": 1,
                "has_more": has_more,
            })
        }

        fn sync_snapshot_page(head: i64, messages: Vec<Value>, next: i64, has_more: bool) -> Value {
            json!({
                "channel_id": "00000000-0000-4000-8000-0000000000c1",
                "phase": "open",
                "generation": 1,
                "snapshot_head": head,
                "visible_from_seq": 1,
                "messages": messages,
                "next_after_seq": next,
                "has_more": has_more,
            })
        }

        struct SyncRemote {
            events: Mutex<std::collections::VecDeque<Value>>,
            snapshots: Mutex<std::collections::VecDeque<Value>>,
            snapshot_calls: AtomicUsize,
            block_after_first_snapshot: bool,
            strict: bool,
            fetch_log: Mutex<Vec<String>>,
        }

        impl SyncRemote {
            fn log(&self) -> Vec<String> {
                self.fetch_log
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .clone()
            }

            fn new(
                events: Vec<Value>,
                snapshots: Vec<Value>,
                block_after_first_snapshot: bool,
                strict: bool,
            ) -> Self {
                Self {
                    events: Mutex::new(events.into()),
                    snapshots: Mutex::new(snapshots.into()),
                    snapshot_calls: AtomicUsize::new(0),
                    block_after_first_snapshot,
                    strict,
                    fetch_log: Mutex::new(Vec::new()),
                }
            }
        }

        impl RemoteApi for SyncRemote {
            fn refresh(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
                Ok(refresh_response())
            }
            fn create_channel(
                &self,
                _: &str,
                _: &str,
                _: &Value,
            ) -> Result<HttpResponse, ClientError> {
                panic!("the sync test does not create channels")
            }
            fn list_channels(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
                panic!("the sync test does not list channels")
            }
            fn channel_roster(
                &self,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                panic!("the sync test does not read rosters")
            }
            fn join_preview(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                panic!("the sync test does not preview")
            }
            fn redeem(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                panic!("the sync test does not redeem")
            }
            fn fetch_events(
                &self,
                _: &str,
                _: &str,
                channel_id: &str,
                after_seq: i64,
            ) -> Result<HttpResponse, ClientError> {
                let popped = self
                    .events
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .pop_front();
                self.fetch_log
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .push(format!(
                        "fetch_events channel={channel_id} after={after_seq} popped={}",
                        popped.is_some()
                    ));
                let body = popped.unwrap_or_else(|| {
                    assert!(
                        !self.strict,
                        "the strict sync test ran out of event pages (after_seq {after_seq}); log={:?}",
                        self.fetch_log.lock().unwrap_or_else(|poison| poison.into_inner())
                    );
                    sync_page(Vec::new(), after_seq, after_seq, false)
                });
                Ok(HttpResponse {
                    status: 200,
                    retry_after: None,
                    body,
                })
            }
            fn fetch_snapshot(
                &self,
                _: &str,
                _: &str,
                channel_id: &str,
                snapshot_head: Option<i64>,
                after_seq: i64,
                _generation: Option<i64>,
            ) -> Result<HttpResponse, ClientError> {
                self.fetch_log
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .push(format!(
                        "fetch_snapshot channel={channel_id} head={snapshot_head:?} after={after_seq}"
                    ));
                let call = self.snapshot_calls.fetch_add(1, Ordering::SeqCst);
                if self.block_after_first_snapshot && call >= 1 {
                    // Hold the second page so the test can stop the daemon
                    // after the first page is committed.
                    thread::sleep(Duration::from_secs(30));
                }
                let body = self
                    .snapshots
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .pop_front()
                    .unwrap_or_else(|| {
                        assert!(
                            !self.strict,
                            "the strict sync test ran out of snapshot pages"
                        );
                        sync_snapshot_page(
                            snapshot_head.unwrap_or(after_seq),
                            Vec::new(),
                            after_seq,
                            false,
                        )
                    });
                Ok(HttpResponse {
                    status: 200,
                    retry_after: None,
                    body,
                })
            }
        }

        fn sync_cursor(
            state: &Path,
            channel_id: &str,
        ) -> (i64, Option<i64>, String, Option<String>) {
            let journal = Journal::open(state.join(JOURNAL_FILE)).expect("journal");
            journal
                .connection()
                .query_row(
                    "SELECT last_seq, snapshot_head, state, last_error
                     FROM sync_cursors WHERE channel_id = ?1",
                    params![channel_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .expect("cursor")
        }

        fn wait_for_sync(
            state: &Path,
            channel_id: &str,
            predicate: impl Fn(i64, Option<i64>, &str) -> bool,
            limit: Duration,
        ) {
            let deadline = Instant::now() + limit;
            loop {
                let (last_seq, head, state_name, _) = sync_cursor(state, channel_id);
                if predicate(last_seq, head, &state_name) {
                    return;
                }
                assert!(
                    Instant::now() < deadline,
                    "the cursor did not reach the expected state: {last_seq}, {head:?}, {state_name}"
                );
                thread::sleep(Duration::from_millis(10));
            }
        }

        fn seed_sync_channel(state: &Path) -> (String, String) {
            let mut journal = Journal::open(state.join(JOURNAL_FILE)).expect("journal");
            let remote_channel_id = "00000000-0000-4000-8000-0000000000c1";
            let agent_id = "00000000-0000-4000-8000-0000000000a1";
            let channel_id = bindings::adopt_remote_channel(
                journal.connection_mut(),
                PROFILE_A,
                remote_channel_id,
                "remote",
                1,
                1,
                Some((agent_id, "infra")),
            )
            .expect("remote channel");
            bindings::set_channel_state(
                journal.connection(),
                "remote",
                Some("engineering"),
                "running",
            )
            .expect("running");
            journal
                .connection()
                .execute(
                    "INSERT INTO outbox
                     (channel_id, sender_agent_id, operation_id, message_id, generation,
                      digest, staged_files, state, remote_seq, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, 1, 'digest', '[]', 'accepted', 2,
                             '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                    params![
                        channel_id,
                        agent_id,
                        Uuid::new_v4().to_string(),
                        Uuid::new_v4().to_string()
                    ],
                )
                .expect("outbox receipt");
            (channel_id, agent_id.to_owned())
        }

        #[test]
        fn sync_catch_up_refuses_a_gap_ignores_a_duplicate_and_resumes_a_snapshot() {
            let directory = tempfile::tempdir().expect("state dir");
            let state = directory.path().to_path_buf();
            let store = Arc::new(MemoryStore::new());
            seed_profile(
                &state,
                store.as_ref(),
                PROFILE_A,
                "engineering",
                "pqr_SYNTHETIC",
            );
            let (channel_id, agent_id) = seed_sync_channel(&state);
            let peer_id = "00000000-0000-4000-8000-0000000000b1";
            let message_one = sync_message(
                1,
                "00000000-0000-4000-8000-000000000101",
                peer_id,
                "builder",
                &agent_id,
                "infra",
                "first",
            );
            let message_three = sync_message(
                3,
                "00000000-0000-4000-8000-000000000103",
                peer_id,
                "builder",
                &agent_id,
                "infra",
                "third",
            );
            let message_five = sync_message(
                5,
                "00000000-0000-4000-8000-000000000105",
                peer_id,
                "builder",
                &agent_id,
                "infra",
                "recovered",
            );

            // The first page starts at 2 (a gap); the second refetches from the
            // unchanged cursor. The third advances, and the fourth is a stale
            // duplicate that must not advance anything.
            let events = vec![
                sync_page(vec![sync_event(2, peer_id, "builder")], 2, 5, false),
                sync_page(
                    vec![sync_message_event(
                        1,
                        message_one.clone(),
                        peer_id,
                        "builder",
                    )],
                    1,
                    5,
                    true,
                ),
                sync_page(
                    vec![
                        sync_event(2, peer_id, "builder"),
                        sync_message_event(3, message_three.clone(), peer_id, "builder"),
                        sync_event(4, peer_id, "builder"),
                    ],
                    4,
                    5,
                    true,
                ),
                sync_page(
                    vec![
                        sync_message_event(3, message_three.clone(), peer_id, "builder"),
                        sync_event(4, peer_id, "builder"),
                    ],
                    4,
                    5,
                    false,
                ),
            ];
            // Snapshot repair rebuilds from the start and fills the missing
            // seq 5. The first page is committed, then the worker blocks so the
            // test can stop the daemon mid-snapshot.
            let snapshots = vec![
                sync_snapshot_page(5, vec![message_one.clone()], 1, true),
                sync_snapshot_page(
                    5,
                    vec![message_three.clone(), message_five.clone()],
                    5,
                    false,
                ),
            ];
            let remote_impl = Arc::new(SyncRemote::new(events, snapshots.clone(), true, true));
            let remote: Arc<dyn RemoteApi> = remote_impl.clone();
            let auth_http: Arc<dyn AuthHttp> = Arc::new(RecordingAuthHttp::default());
            let daemon = start_daemon(state.clone(), store.clone(), auth_http, remote);
            wait_ready(&state, Duration::from_secs(3));
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let (last_seq, head, state_name, _) = sync_cursor(&state, &channel_id);
                if last_seq == 4 && state_name == "idle" {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "the cursor did not reach 4/idle: {last_seq}, {head:?}, {state_name}; log={:?}",
                    remote_impl.log()
                );
                thread::sleep(Duration::from_millis(10));
            }

            let (last_seq, head, state_name, _) = sync_cursor(&state, &channel_id);
            assert_eq!(last_seq, 4);
            assert_eq!(head, None);
            assert_eq!(state_name, "idle");

            // Two inbox rows from seq 1 and 3; the duplicate added nothing.
            let journal = Journal::open(state.join(JOURNAL_FILE)).expect("journal");
            let inbox: i64 = journal
                .connection()
                .query_row(
                    "SELECT count(*) FROM messages
                     WHERE channel_id = ?1 AND recipient_agent_id = ?2",
                    params![channel_id, agent_id],
                    |row| row.get(0),
                )
                .expect("inbox count");
            assert_eq!(inbox, 2, "the duplicate page did not duplicate the inbox");
            drop(journal);

            // Operator repair resets the cursor and rebuilds from the snapshot.
            let repair = send_request(&state, &{
                let mut value = request("sync_repair");
                value["channel"] = json!("remote");
                value["profile"] = json!("engineering");
                value
            })
            .expect("repair response");
            assert_eq!(repair["ok"], true, "repair: {repair}");

            wait_for_sync(
                &state,
                &channel_id,
                |last_seq, head, state_name| {
                    last_seq == 1 && head == Some(5) && state_name == "snapshot"
                },
                Duration::from_secs(5),
            );

            stop_daemon(daemon);

            // Restart with the remaining snapshot page. The daemon resumes the
            // same pinned head and replays the tail.
            let remote: Arc<dyn RemoteApi> = Arc::new(SyncRemote::new(
                Vec::new(),
                vec![sync_snapshot_page(
                    5,
                    vec![message_three.clone(), message_five.clone()],
                    5,
                    false,
                )],
                false,
                false,
            ));
            let auth_http: Arc<dyn AuthHttp> = Arc::new(RecordingAuthHttp::default());
            let daemon = start_daemon(state.clone(), store, auth_http, remote);
            wait_ready(&state, Duration::from_secs(3));
            wait_for_sync(
                &state,
                &channel_id,
                |last_seq, head, state_name| {
                    last_seq == 5 && head.is_none() && state_name == "idle"
                },
                Duration::from_secs(5),
            );

            let journal = Journal::open(state.join(JOURNAL_FILE)).expect("journal");
            let inbox: i64 = journal
                .connection()
                .query_row(
                    "SELECT count(*) FROM messages
                     WHERE channel_id = ?1 AND recipient_agent_id = ?2",
                    params![channel_id, agent_id],
                    |row| row.get(0),
                )
                .expect("inbox count");
            assert_eq!(inbox, 3, "exactly one inbox row per message");
            let receipt: (String, Option<i64>) = journal
                .connection()
                .query_row(
                    "SELECT state, remote_seq FROM outbox WHERE channel_id = ?1",
                    params![channel_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .expect("receipt");
            assert_eq!(receipt, ("accepted".to_owned(), Some(2)));
            drop(journal);
            stop_daemon(daemon);
        }

        /// A synthetic remote that refuses catch-up reads with 409 so the
        /// refusal backoff and bound can be exercised without a network.
        struct RefusingRemote {
            event_calls: AtomicUsize,
            snapshot_calls: AtomicUsize,
            refuse_events: bool,
            refuse_snapshot: bool,
        }

        impl RefusingRemote {
            fn new(refuse_events: bool, refuse_snapshot: bool) -> Self {
                Self {
                    event_calls: AtomicUsize::new(0),
                    snapshot_calls: AtomicUsize::new(0),
                    refuse_events,
                    refuse_snapshot,
                }
            }

            fn conflict() -> HttpResponse {
                HttpResponse {
                    retry_after: None,
                    status: 409,
                    body: json!({
                        "error": {
                            "code": "stale_generation",
                            "retryable": false,
                            "description": "synthetic conflict",
                        }
                    }),
                }
            }
        }

        impl RemoteApi for RefusingRemote {
            fn refresh(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
                Ok(refresh_response())
            }
            fn create_channel(
                &self,
                _: &str,
                _: &str,
                _: &Value,
            ) -> Result<HttpResponse, ClientError> {
                panic!("the refusing test does not create channels")
            }
            fn list_channels(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
                panic!("the refusing test does not list channels")
            }
            fn channel_roster(
                &self,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                panic!("the refusing test does not read rosters")
            }
            fn join_preview(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                panic!("the refusing test does not preview")
            }
            fn redeem(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                panic!("the refusing test does not redeem")
            }
            fn fetch_events(
                &self,
                _: &str,
                _: &str,
                _: &str,
                after_seq: i64,
            ) -> Result<HttpResponse, ClientError> {
                self.event_calls.fetch_add(1, Ordering::SeqCst);
                if self.refuse_events {
                    return Ok(Self::conflict());
                }
                Ok(HttpResponse {
                    retry_after: None,
                    status: 200,
                    body: sync_page(Vec::new(), after_seq, after_seq, false),
                })
            }
            fn fetch_snapshot(
                &self,
                _: &str,
                _: &str,
                _: &str,
                snapshot_head: Option<i64>,
                after_seq: i64,
                _generation: Option<i64>,
            ) -> Result<HttpResponse, ClientError> {
                self.snapshot_calls.fetch_add(1, Ordering::SeqCst);
                if self.refuse_snapshot {
                    return Ok(Self::conflict());
                }
                Ok(HttpResponse {
                    retry_after: None,
                    status: 200,
                    body: sync_snapshot_page(
                        snapshot_head.unwrap_or(after_seq),
                        Vec::new(),
                        after_seq,
                        false,
                    ),
                })
            }
        }

        #[test]
        fn a_repeated_snapshot_conflict_is_bounded_and_blocks() {
            let directory = tempfile::tempdir().expect("state dir");
            let state = directory.path().to_path_buf();
            let store = Arc::new(MemoryStore::new());
            seed_profile(
                &state,
                store.as_ref(),
                PROFILE_A,
                "engineering",
                "pqr_SYNTHETIC",
            );
            let (channel_id, _) = seed_sync_channel(&state);
            let remote_impl = Arc::new(RefusingRemote::new(false, true));
            let remote: Arc<dyn RemoteApi> = remote_impl.clone();
            let daemon = start_daemon(
                state.clone(),
                store,
                Arc::new(RecordingAuthHttp::default()),
                remote,
            );
            wait_ready(&state, Duration::from_secs(3));
            let repair = send_request(&state, &{
                let mut value = request("sync_repair");
                value["channel"] = json!("remote");
                value["profile"] = json!("engineering");
                value
            })
            .expect("repair response");
            assert_eq!(repair["ok"], true, "repair: {repair}");
            wait_for_sync(
                &state,
                &channel_id,
                |_, _, state_name| state_name == "blocked",
                Duration::from_secs(10),
            );
            let (_, _, state_name, last_error) = sync_cursor(&state, &channel_id);
            assert_eq!(state_name, "blocked");
            assert_eq!(last_error.as_deref(), Some("stale_generation"));
            let calls = remote_impl.snapshot_calls.load(Ordering::SeqCst);
            assert!(
                calls <= sync::MAX_CONSECUTIVE_REFUSALS as usize + 1,
                "a repeated conflict makes a bounded number of requests: {calls}"
            );
            stop_daemon(daemon);
        }

        #[test]
        fn an_events_conflict_does_not_spin() {
            let directory = tempfile::tempdir().expect("state dir");
            let state = directory.path().to_path_buf();
            let store = Arc::new(MemoryStore::new());
            seed_profile(
                &state,
                store.as_ref(),
                PROFILE_A,
                "engineering",
                "pqr_SYNTHETIC",
            );
            let (channel_id, _) = seed_sync_channel(&state);
            let remote_impl = Arc::new(RefusingRemote::new(true, false));
            let remote: Arc<dyn RemoteApi> = remote_impl.clone();
            let daemon = start_daemon(
                state.clone(),
                store,
                Arc::new(RecordingAuthHttp::default()),
                remote,
            );
            wait_ready(&state, Duration::from_secs(3));
            wait_for_sync(
                &state,
                &channel_id,
                |_, _, state_name| state_name == "blocked",
                Duration::from_secs(10),
            );
            let (_, _, state_name, last_error) = sync_cursor(&state, &channel_id);
            assert_eq!(state_name, "blocked");
            assert_eq!(last_error.as_deref(), Some("stale_generation"));
            let calls = remote_impl.event_calls.load(Ordering::SeqCst);
            assert!(
                calls <= sync::MAX_CONSECUTIVE_REFUSALS as usize + 1,
                "an events conflict does not cause a tight loop: {calls}"
            );
            stop_daemon(daemon);
        }

        #[cfg(target_os = "linux")]
        fn launch_session(state: &Path, binding_id: &str) -> String {
            let mut value = request("session_launch");
            value["binding_id"] = json!(binding_id);
            value["ttl_seconds"] = json!(60);
            let response = timed_request(state, &value);
            response["data"]["capability"]
                .as_str()
                .expect("capability")
                .to_owned()
        }

        #[cfg(target_os = "linux")]
        fn send_value(capability: &str) -> Value {
            json!({
                "version": PROTOCOL_VERSION,
                "request_id": crate::domain::request_id(),
                "command": "send",
                "session": capability,
                "operation_id": Uuid::new_v4().to_string(),
                "to": "beta",
                "kind": "question",
                "subject": "synthetic",
                "body": "hello",
            })
        }

        fn refresh_response() -> HttpResponse {
            HttpResponse {
                retry_after: None,
                status: 200,
                body: json!({
                    "account": {
                        "account_id": "account-synthetic",
                        "username": "synthetic-user",
                        "subject": "subject-synthetic",
                        "issuer": "https://id.example.test",
                    },
                    "device": {
                        "device_id": "device-synthetic",
                        "hostname_label": "synthetic-host",
                    },
                    "access_token": "pqa_SYNTHETICACCESS",
                    "access_expires_at": "2026-01-01T00:15:00Z",
                    "refresh_secret": "pqr_SYNTHETICROTATED",
                    "refresh_expires_at": "2026-02-01T00:00:00Z",
                    "organisation_id": "org-synthetic",
                    "organisation": {"org_id": "org-synthetic", "name": "Synthetic"},
                }),
            }
        }

        fn created_response() -> HttpResponse {
            HttpResponse {
                retry_after: None,
                status: 201,
                body: json!({
                    "channel_id": Uuid::new_v4().to_string(),
                    "agent_id": Uuid::new_v4().to_string(),
                    "agent": "alpha",
                    "generation": 1,
                    "visible_from_seq": 1,
                    "replayed": false,
                }),
            }
        }

        struct BlockingRefresh {
            started: Arc<AtomicUsize>,
        }

        impl RemoteApi for BlockingRefresh {
            fn refresh(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
                self.started.fetch_add(1, Ordering::SeqCst);
                // A black-holed origin: the call never completes during the
                // test. Readiness and local requests must not wait for it.
                thread::sleep(Duration::from_secs(60));
                Ok(refresh_response())
            }
            fn create_channel(
                &self,
                _: &str,
                _: &str,
                _: &Value,
            ) -> Result<HttpResponse, ClientError> {
                panic!("the black-hole test must block before creating")
            }
            fn list_channels(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
                panic!("the black-hole test must block before listing")
            }
            fn channel_roster(
                &self,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                panic!("the black-hole test must block before reading a roster")
            }
            fn join_preview(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                panic!("the black-hole test must block before previewing")
            }
            fn redeem(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                panic!("the black-hole test must block before redeeming")
            }
        }

        struct BlockingCreate {
            started: Arc<AtomicUsize>,
        }

        impl RemoteApi for BlockingCreate {
            fn refresh(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
                Ok(refresh_response())
            }
            fn create_channel(
                &self,
                _: &str,
                _: &str,
                _: &Value,
            ) -> Result<HttpResponse, ClientError> {
                self.started.fetch_add(1, Ordering::SeqCst);
                thread::sleep(Duration::from_secs(60));
                Ok(created_response())
            }
            fn list_channels(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
                panic!("the create test does not list")
            }
            fn channel_roster(
                &self,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                panic!("the create test does not read a roster")
            }
            fn join_preview(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                panic!("the create test does not preview")
            }
            fn redeem(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                panic!("the create test does not redeem")
            }
        }

        /// A remote create that takes a few seconds to answer, like a real
        /// droplet after TLS setup and one token refresh.
        struct SlowCreate {
            started: Arc<AtomicUsize>,
            delay: Duration,
        }

        impl RemoteApi for SlowCreate {
            fn refresh(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
                Ok(refresh_response())
            }
            fn create_channel(
                &self,
                _: &str,
                _: &str,
                _: &Value,
            ) -> Result<HttpResponse, ClientError> {
                self.started.fetch_add(1, Ordering::SeqCst);
                thread::sleep(self.delay);
                Ok(created_response())
            }
            fn list_channels(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
                panic!("the slow create test does not list")
            }
            fn channel_roster(
                &self,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                panic!("the slow create test does not read a roster")
            }
            fn join_preview(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                panic!("the slow create test does not preview")
            }
            fn redeem(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                panic!("the slow create test does not redeem")
            }
        }

        struct BlockingJoinPreview {
            started: Arc<AtomicUsize>,
        }

        impl RemoteApi for BlockingJoinPreview {
            fn refresh(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
                Ok(refresh_response())
            }
            fn create_channel(
                &self,
                _: &str,
                _: &str,
                _: &Value,
            ) -> Result<HttpResponse, ClientError> {
                panic!("the join test does not create")
            }
            fn list_channels(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
                panic!("the join test does not list")
            }
            fn channel_roster(
                &self,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                panic!("the join test does not read a roster")
            }
            fn join_preview(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                self.started.fetch_add(1, Ordering::SeqCst);
                thread::sleep(Duration::from_secs(60));
                panic!("the black-holed preview must never return")
            }
            fn redeem(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                panic!("the join test must block before redeeming")
            }
        }

        struct UnavailableRemote;

        impl RemoteApi for UnavailableRemote {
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
        }

        struct PanicRemote;

        impl RemoteApi for PanicRemote {
            fn refresh(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
                Ok(refresh_response())
            }
            fn create_channel(
                &self,
                _: &str,
                _: &str,
                body: &Value,
            ) -> Result<HttpResponse, ClientError> {
                if body.get("name").and_then(Value::as_str) == Some("boom") {
                    panic!("synthetic worker panic");
                }
                Ok(created_response())
            }
            fn list_channels(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
                panic!("the panic test does not list")
            }
            fn channel_roster(
                &self,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                panic!("the panic test does not read a roster")
            }
            fn join_preview(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                panic!("the panic test does not preview")
            }
            fn redeem(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                panic!("the panic test does not redeem")
            }
        }

        struct RunningDaemon {
            state: PathBuf,
            handle: thread::JoinHandle<Result<(), ServiceError>>,
        }

        fn start_daemon(
            state: PathBuf,
            store: Arc<MemoryStore>,
            auth_http: Arc<dyn AuthHttp>,
            remote: Arc<dyn RemoteApi>,
        ) -> RunningDaemon {
            start_daemon_with(state, store, auth_http, remote, Arc::new(NoStream))
        }

        fn start_daemon_with(
            state: PathBuf,
            store: Arc<MemoryStore>,
            auth_http: Arc<dyn AuthHttp>,
            remote: Arc<dyn RemoteApi>,
            stream: Arc<dyn StreamClient>,
        ) -> RunningDaemon {
            start_daemon_tuned(
                state,
                store,
                auth_http,
                remote,
                stream,
                DaemonTuning::default(),
            )
        }

        /// A short poll scale for the F-025 recovery test, so the fallback runs
        /// within the test's deadline. Production uses the documented intervals.
        fn start_daemon_fast(
            state: PathBuf,
            store: Arc<MemoryStore>,
            auth_http: Arc<dyn AuthHttp>,
            remote: Arc<dyn RemoteApi>,
            stream: Arc<dyn StreamClient>,
        ) -> RunningDaemon {
            start_daemon_tuned(
                state,
                store,
                auth_http,
                remote,
                stream,
                DaemonTuning {
                    poll_scale: 0.01,
                    ..DaemonTuning::default()
                },
            )
        }

        fn start_daemon_tuned(
            state: PathBuf,
            store: Arc<MemoryStore>,
            auth_http: Arc<dyn AuthHttp>,
            remote: Arc<dyn RemoteApi>,
            stream: Arc<dyn StreamClient>,
            tuning: DaemonTuning,
        ) -> RunningDaemon {
            let lifecycle = Lifecycle::load(&state).expect("lifecycle");
            let store: Arc<dyn CredentialStore> = store;
            let daemon_state = state.clone();
            let handle = thread::spawn(move || {
                run_daemon(
                    daemon_state,
                    lifecycle,
                    false,
                    store,
                    auth_http,
                    remote,
                    stream,
                    tuning,
                    false,
                )
            });
            RunningDaemon { state, handle }
        }

        fn stop_daemon(daemon: RunningDaemon) {
            let response = send_request(&daemon.state, &request("stop")).expect("stop response");
            assert_eq!(response["ok"], true, "stop response: {response}");
            daemon
                .handle
                .join()
                .expect("daemon thread")
                .expect("daemon exit");
        }

        fn local_responsiveness(
            remote: Arc<dyn RemoteApi>,
            started: Arc<AtomicUsize>,
            remote_request: Value,
        ) {
            let directory = tempfile::tempdir().expect("state dir");
            let workspace = tempfile::tempdir().expect("workspace");
            let state = directory.path().to_path_buf();
            let store = Arc::new(MemoryStore::new());
            seed_profile(
                &state,
                store.as_ref(),
                PROFILE_A,
                "engineering",
                "pqr_SYNTHETIC",
            );
            let binding_id = seed_local_channel(&state, workspace.path());
            let auth_http: Arc<dyn AuthHttp> = Arc::new(RecordingAuthHttp::default());
            let daemon = start_daemon(state.clone(), store, auth_http, remote);
            wait_ready(&state, Duration::from_secs(3));

            let remote_thread = {
                let state = state.clone();
                thread::spawn(move || {
                    // This helper deliberately uses the default 2 s IPC budget
                    // so the test does not wait for the worker; the production
                    // CLI uses the longer deferred budget, covered separately.
                    let _ = send_request(&state, &remote_request);
                })
            };
            wait_for(&started, 1, Duration::from_secs(2));

            let status = timed_request(&state, &request("status"));
            assert_eq!(status["data"]["state"], "running");

            #[cfg(target_os = "linux")]
            {
                let mut start = request("channel_start");
                start["channel"] = json!("local");
                timed_request(&state, &start);
                let capability = launch_session(&state, &binding_id);
                let send = timed_request(&state, &send_value(&capability));
                assert!(
                    send["data"]["message_id"]
                        .as_str()
                        .is_some_and(|id| Uuid::parse_str(id).is_ok()),
                    "send response: {send}"
                );
            }
            #[cfg(not(target_os = "linux"))]
            let _ = &binding_id;

            stop_daemon(daemon);
            let _ = remote_thread.join();
        }

        #[test]
        fn daemon_ready_with_black_hole_origin() {
            let directory = tempfile::tempdir().expect("state dir");
            let state = directory.path().to_path_buf();
            let store = Arc::new(MemoryStore::new());
            seed_profile(
                &state,
                store.as_ref(),
                PROFILE_A,
                "engineering",
                "pqr_SYNTHETIC",
            );
            // A provisioning row makes startup reconciliation replay a remote
            // create, which the black-holed origin never answers.
            seed_pending_channel(&state, PROFILE_A, "waiting");
            let started = Arc::new(AtomicUsize::new(0));
            let remote: Arc<dyn RemoteApi> = Arc::new(BlockingRefresh {
                started: started.clone(),
            });
            let auth_http: Arc<dyn AuthHttp> = Arc::new(RecordingAuthHttp::default());
            let daemon = start_daemon(state.clone(), store, auth_http, remote);

            let response = wait_ready(&state, Duration::from_secs(3));
            assert_eq!(response["data"]["state"], "running");
            // Readiness happened before reconciliation started; the origin is
            // now blocked and the local service still answers.
            wait_for(&started, 1, Duration::from_secs(2));
            let status = timed_request(&state, &request("status"));
            assert_eq!(status["data"]["state"], "running");
            stop_daemon(daemon);
        }

        #[test]
        fn local_status_and_send_responsive_during_remote_create() {
            let started = Arc::new(AtomicUsize::new(0));
            let remote: Arc<dyn RemoteApi> = Arc::new(BlockingCreate {
                started: started.clone(),
            });
            let mut value = create_request("engineering", "pending");
            value["team_open"] = json!(false);
            local_responsiveness(remote, started, value);
        }

        #[test]
        fn local_status_and_send_responsive_during_remote_join() {
            let started = Arc::new(AtomicUsize::new(0));
            let remote: Arc<dyn RemoteApi> = Arc::new(BlockingJoinPreview {
                started: started.clone(),
            });
            let secret = "A".repeat(43);
            let invitation = format!(
                "postquay://https://comms.example.test/join/{}#{secret}",
                Uuid::new_v4()
            );
            let mut value = request("channel_join");
            value["profile"] = json!("engineering");
            value["invitation"] = json!(invitation);
            local_responsiveness(remote, started, value);
        }

        #[test]
        fn remote_create_answered_after_three_seconds_succeeds_at_the_client() {
            let directory = private_state();
            let state = directory.path().to_path_buf();
            let store = Arc::new(MemoryStore::new());
            seed_profile(
                &state,
                store.as_ref(),
                PROFILE_A,
                "engineering",
                "pqr_SYNTHETIC",
            );
            let started = Arc::new(AtomicUsize::new(0));
            let remote: Arc<dyn RemoteApi> = Arc::new(SlowCreate {
                started: started.clone(),
                delay: Duration::from_secs(3),
            });
            let auth_http: Arc<dyn AuthHttp> = Arc::new(RecordingAuthHttp::default());
            let daemon = start_daemon(state.clone(), store, auth_http, remote);
            wait_ready(&state, Duration::from_secs(3));

            let requested = Instant::now();
            let response = request_at(
                &state,
                "channel_create_remote",
                create_fields("engineering", "slow"),
                false,
            )
            .expect("slow remote create response");
            let elapsed = requested.elapsed();
            assert_eq!(response["ok"], true, "response: {response}");
            assert!(
                elapsed >= Duration::from_secs(3),
                "the remote create was not slow: {elapsed:?}"
            );
            assert!(
                elapsed < ipc::DEFERRED_READ_TIMEOUT,
                "the client exceeded its deferred budget: {elapsed:?}"
            );
            assert!(
                response["data"]["remote_channel_id"]
                    .as_str()
                    .is_some_and(|id| Uuid::parse_str(id).is_ok()),
                "response: {response}"
            );
            assert_eq!(response["data"]["observed"], "stopped");
            stop_daemon(daemon);
        }

        #[test]
        fn local_status_keeps_the_two_second_budget_while_a_remote_create_waits() {
            let directory = private_state();
            let state = directory.path().to_path_buf();
            let store = Arc::new(MemoryStore::new());
            seed_profile(
                &state,
                store.as_ref(),
                PROFILE_A,
                "engineering",
                "pqr_SYNTHETIC",
            );
            let started = Arc::new(AtomicUsize::new(0));
            let remote: Arc<dyn RemoteApi> = Arc::new(BlockingCreate {
                started: started.clone(),
            });
            let auth_http: Arc<dyn AuthHttp> = Arc::new(RecordingAuthHttp::default());
            let daemon = start_daemon(state.clone(), store, auth_http, remote);
            wait_ready(&state, Duration::from_secs(3));

            let remote_thread = {
                let state = state.clone();
                thread::spawn(move || {
                    // The production client waits longer than the daemon's
                    // deferral bound, so this command stays pending.
                    request_at(
                        &state,
                        "channel_create_remote",
                        create_fields("engineering", "pending"),
                        false,
                    )
                })
            };
            wait_for(&started, 1, Duration::from_secs(2));

            let requested = Instant::now();
            let status = request_at(&state, "status", json!({}), false).expect("status response");
            let elapsed = requested.elapsed();
            assert_eq!(status["data"]["state"], "running");
            assert!(
                elapsed < ipc::IO_TIMEOUT,
                "a local status took {elapsed:?} while a remote create was pending"
            );

            stop_daemon(daemon);
            let pending = remote_thread.join().expect("remote thread");
            assert!(
                pending.is_err(),
                "a stopped daemon must not answer the pending remote command"
            );
        }

        #[test]
        fn only_worker_answered_commands_use_the_longer_client_budget() {
            assert_eq!(client_read_timeout("status"), ipc::IO_TIMEOUT);
            assert_eq!(client_read_timeout("channel_create"), ipc::IO_TIMEOUT);
            assert_eq!(client_read_timeout("profile_list"), ipc::IO_TIMEOUT);
            assert_eq!(client_read_timeout("queue_list"), ipc::IO_TIMEOUT);
            assert_eq!(client_read_timeout("queue_discard"), ipc::IO_TIMEOUT);
            assert_eq!(client_read_timeout("history_apply"), ipc::IO_TIMEOUT);
            for command in [
                "history_preview",
                "history_retrieve",
                "history_trim",
                "history_cancel",
                "channel_create_remote",
                "channel_join_preview",
                "channel_join",
                "channel_account_leave",
                "channel_list",
                "channel_lifecycle_preview",
                "channel_archive",
                "channel_restore",
                "channel_purge",
                "channel_purge_approve",
                "channel_status",
                "job_status",
                "profile_logout",
                "send",
                "reply",
                "receipt",
                "queue_resubmit",
                "transition_preview",
                "transition",
                "coordination",
                "coordination_grant",
                "agent_transition_preview",
                "agent_transition_apply",
                "agent_coordination",
                "agent_transition",
                "coordination_duty_create",
                "coordination_override",
            ] {
                let budget = client_read_timeout(command);
                assert_eq!(budget, ipc::DEFERRED_READ_TIMEOUT, "{command}");
                assert!(
                    budget > WORKER_RESULT_TIMEOUT,
                    "{command}: {budget:?} must exceed {WORKER_RESULT_TIMEOUT:?}"
                );
            }
        }

        #[test]
        fn a_client_timeout_is_reported_as_a_deferred_remote_outcome() {
            let directory = private_state();
            let state = directory.path().to_path_buf();
            let store = Arc::new(MemoryStore::new());
            seed_profile(
                &state,
                store.as_ref(),
                PROFILE_A,
                "engineering",
                "pqr_SYNTHETIC",
            );
            let started = Arc::new(AtomicUsize::new(0));
            let remote: Arc<dyn RemoteApi> = Arc::new(SlowCreate {
                started: started.clone(),
                delay: Duration::from_secs(3),
            });
            let auth_http: Arc<dyn AuthHttp> = Arc::new(RecordingAuthHttp::default());
            let daemon = start_daemon(state.clone(), store, auth_http, remote);
            wait_ready(&state, Duration::from_secs(3));

            let error = request_at_with(
                &state,
                "channel_create_remote",
                create_fields("engineering", "slow"),
                false,
                Duration::from_millis(100),
            )
            .expect_err("the short client budget must time out");
            assert!(
                matches!(&error, ServiceError::ClientTimeout(command) if command == "channel_create_remote"),
                "unexpected error: {error}"
            );
            let body = ErrorBody::remote_pending("channel_create_remote");
            assert_eq!(body.code, "remote_unavailable");
            assert_eq!(body.exit_code(), 4);
            assert!(body.retryable, "a retry is idempotent for create");
            assert!(
                body.description.contains("complete in the background"),
                "{}",
                body.description
            );
            assert!(
                body.description.contains("postquay channel list --all"),
                "{}",
                body.description
            );

            stop_daemon(daemon);
        }

        #[test]
        fn transport_failure_keeps_provisioning_row_and_operation_id() {
            let directory = tempfile::tempdir().expect("state dir");
            let state = directory.path().to_path_buf();
            let store = Arc::new(MemoryStore::new());
            seed_profile(
                &state,
                store.as_ref(),
                PROFILE_A,
                "engineering",
                "pqr_SYNTHETIC",
            );
            let remote: Arc<dyn RemoteApi> = Arc::new(UnavailableRemote);
            let auth_http: Arc<dyn AuthHttp> = Arc::new(RecordingAuthHttp::default());
            let daemon = start_daemon(state.clone(), store, auth_http, remote);
            wait_ready(&state, Duration::from_secs(3));

            let first = send_request(&state, &create_request("engineering", "pending"))
                .expect("first response");
            assert_eq!(first["ok"], false, "response: {first}");
            assert_eq!(first["error"]["code"], "service_unavailable");
            assert_eq!(first["error"]["retryable"], true);

            let (channel_id, operation_id) = pending_channel_row(&state);
            assert!(operation_id.is_some(), "the operation id must be kept");

            // A retry reuses the same local row and operation ID, so a server
            // that accepted the first request can replay it idempotently.
            let second = send_request(&state, &create_request("engineering", "pending"))
                .expect("retry response");
            assert_eq!(second["ok"], false, "response: {second}");
            assert_eq!(second["error"]["code"], "service_unavailable");
            let (retry_channel_id, retry_operation_id) = pending_channel_row(&state);
            assert_eq!(channel_id, retry_channel_id);
            assert_eq!(operation_id, retry_operation_id);

            stop_daemon(daemon);
        }

        fn pending_channel_row(state: &Path) -> (String, Option<String>) {
            let journal = Journal::open(state.join(JOURNAL_FILE)).expect("journal");
            journal
                .connection()
                .query_row(
                    "SELECT channel_id, remote_operation_id FROM channels
                     WHERE profile_id = ?1 AND name = 'pending'
                       AND remote_channel_id IS NULL
                       AND observed_state = 'provisioning'",
                    rusqlite::params![PROFILE_A],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .expect("provisioning row")
        }

        #[cfg(target_os = "linux")]
        fn seed_remote_channel(state: &Path, workspace: &Path, profile_id: &str) -> String {
            let mut journal = Journal::open(state.join(JOURNAL_FILE)).expect("journal");
            let remote_channel_id = Uuid::new_v4().to_string();
            let agent_id = Uuid::new_v4().to_string();
            bindings::adopt_remote_channel(
                journal.connection_mut(),
                profile_id,
                &remote_channel_id,
                "remote",
                1,
                1,
                Some((&agent_id, "alpha")),
            )
            .expect("remote channel");
            bindings::set_channel_state(
                journal.connection(),
                "remote",
                Some("engineering"),
                "running",
            )
            .expect("running");
            let bound = bindings::bind_path(
                journal.connection_mut(),
                workspace.to_str().expect("utf8 workspace"),
                "remote",
                "alpha",
                Some("engineering"),
            )
            .expect("remote binding");
            bound["binding_id"].as_str().expect("binding id").to_owned()
        }

        #[cfg(target_os = "linux")]
        #[derive(Default)]
        struct PublishingRemote {
            sessions: AtomicUsize,
            publishes: AtomicUsize,
        }

        #[cfg(target_os = "linux")]
        impl RemoteApi for PublishingRemote {
            fn refresh(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
                Ok(refresh_response())
            }
            fn create_channel(
                &self,
                _: &str,
                _: &str,
                _: &Value,
            ) -> Result<HttpResponse, ClientError> {
                panic!("unused")
            }
            fn list_channels(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
                panic!("unused")
            }
            fn channel_roster(
                &self,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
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
            fn redeem(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                panic!("unused")
            }
            fn create_session(
                &self,
                _: &str,
                _: &str,
                _: &Value,
            ) -> Result<HttpResponse, ClientError> {
                self.sessions.fetch_add(1, Ordering::SeqCst);
                Ok(HttpResponse {
                    retry_after: None,
                    status: 201,
                    body: json!({"session_id": Uuid::new_v4().to_string()}),
                })
            }
            fn publish_message(
                &self,
                _: &str,
                _: &str,
                _: &str,
                body: &Value,
            ) -> Result<HttpResponse, ClientError> {
                self.publishes.fetch_add(1, Ordering::SeqCst);
                Ok(HttpResponse {
                    retry_after: None,
                    status: 201,
                    body: json!({
                        "message_id": body["message_id"],
                        "seq": 7,
                        "replayed": false,
                    }),
                })
            }
            fn fetch_operation(
                &self,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                panic!("a successful publish needs no receipt lookup")
            }
            fn fetch_events(
                &self,
                _: &str,
                _: &str,
                _: &str,
                after_seq: i64,
            ) -> Result<HttpResponse, ClientError> {
                Ok(HttpResponse {
                    retry_after: None,
                    status: 200,
                    body: sync_page(Vec::new(), after_seq, after_seq, false),
                })
            }
        }

        #[cfg(target_os = "linux")]
        #[derive(Default)]
        struct DroppingRemote {
            publishes: AtomicUsize,
            fetches: AtomicUsize,
        }

        #[cfg(target_os = "linux")]
        impl RemoteApi for DroppingRemote {
            fn refresh(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
                Ok(refresh_response())
            }
            fn create_channel(
                &self,
                _: &str,
                _: &str,
                _: &Value,
            ) -> Result<HttpResponse, ClientError> {
                panic!("unused")
            }
            fn list_channels(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
                panic!("unused")
            }
            fn channel_roster(
                &self,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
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
            fn redeem(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                panic!("unused")
            }
            fn create_session(
                &self,
                _: &str,
                _: &str,
                _: &Value,
            ) -> Result<HttpResponse, ClientError> {
                Ok(HttpResponse {
                    retry_after: None,
                    status: 201,
                    body: json!({"session_id": Uuid::new_v4().to_string()}),
                })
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
            fn fetch_operation(
                &self,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                self.fetches.fetch_add(1, Ordering::SeqCst);
                Ok(HttpResponse {
                    retry_after: None,
                    status: 404,
                    body: json!({"error": {"code": "not_found"}}),
                })
            }
            fn fetch_events(
                &self,
                _: &str,
                _: &str,
                _: &str,
                after_seq: i64,
            ) -> Result<HttpResponse, ClientError> {
                Ok(HttpResponse {
                    retry_after: None,
                    status: 200,
                    body: sync_page(Vec::new(), after_seq, after_seq, false),
                })
            }
        }

        #[cfg(target_os = "linux")]
        fn outbox_row(state: &Path) -> (String, Option<i64>) {
            let journal = Journal::open(state.join(JOURNAL_FILE)).expect("journal");
            journal
                .connection()
                .query_row(
                    "SELECT state, remote_seq FROM outbox ORDER BY created_at DESC LIMIT 1",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .expect("outbox row")
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn remote_send_defers_then_marks_the_outbox_accepted() {
            let directory = tempfile::tempdir().expect("state dir");
            let workspace = tempfile::tempdir().expect("workspace");
            let state = directory.path().to_path_buf();
            let store = Arc::new(MemoryStore::new());
            seed_profile(
                &state,
                store.as_ref(),
                PROFILE_A,
                "engineering",
                "pqr_SYNTHETIC",
            );
            let binding_id = seed_remote_channel(&state, workspace.path(), PROFILE_A);
            let remote = Arc::new(PublishingRemote::default());
            let auth_http: Arc<dyn AuthHttp> = Arc::new(RecordingAuthHttp::default());
            let daemon = start_daemon(state.clone(), store, auth_http, remote.clone());
            wait_ready(&state, Duration::from_secs(3));

            let capability = launch_session(&state, &binding_id);
            let send = send_request(&state, &send_value(&capability)).expect("send response");
            assert_eq!(send["ok"], true, "response: {send}");
            assert_eq!(send["data"]["state"].as_str(), Some("accepted"));
            assert_eq!(send["data"]["remote_seq"].as_i64(), Some(7));
            assert!(
                send["data"]["message_id"]
                    .as_str()
                    .is_some_and(|id| Uuid::parse_str(id).is_ok())
            );
            assert_eq!(remote.sessions.load(Ordering::SeqCst), 1);
            assert_eq!(remote.publishes.load(Ordering::SeqCst), 1);
            assert_eq!(outbox_row(&state), ("accepted".to_owned(), Some(7)));

            stop_daemon(daemon);
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn an_exhausted_remote_send_stays_uncertain_with_exit_seven() {
            let directory = tempfile::tempdir().expect("state dir");
            let workspace = tempfile::tempdir().expect("workspace");
            let state = directory.path().to_path_buf();
            let store = Arc::new(MemoryStore::new());
            seed_profile(
                &state,
                store.as_ref(),
                PROFILE_A,
                "engineering",
                "pqr_SYNTHETIC",
            );
            let binding_id = seed_remote_channel(&state, workspace.path(), PROFILE_A);
            let remote = Arc::new(DroppingRemote::default());
            let auth_http: Arc<dyn AuthHttp> = Arc::new(RecordingAuthHttp::default());
            let daemon = start_daemon(state.clone(), store, auth_http, remote.clone());
            wait_ready(&state, Duration::from_secs(3));

            let capability = launch_session(&state, &binding_id);
            let send = send_request(&state, &send_value(&capability)).expect("send response");
            assert_eq!(send["ok"], false, "response: {send}");
            assert_eq!(send["error"]["code"].as_str(), Some("uncertain_outcome"));
            assert_eq!(remote.publishes.load(Ordering::SeqCst), 3);
            assert_eq!(remote.fetches.load(Ordering::SeqCst), 1);
            assert_eq!(outbox_row(&state), ("uncertain".to_owned(), None));

            stop_daemon(daemon);
        }

        #[cfg(target_os = "linux")]
        #[derive(Clone, Copy, Debug)]
        enum PublishFault {
            /// The receipt lookup gets a 401 and the refresh after it fails.
            LookupUnauthorized,
            /// The receipt lookup gets a coded 500.
            LookupServerError,
            /// Both re-posts get an unparseable 502.
            RepostBadGateway,
        }

        #[cfg(target_os = "linux")]
        struct FaultyPublishRemote {
            fault: PublishFault,
            publishes: AtomicUsize,
            fetches: AtomicUsize,
            refreshes: AtomicUsize,
        }

        #[cfg(target_os = "linux")]
        impl RemoteApi for FaultyPublishRemote {
            fn refresh(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
                let call = self.refreshes.fetch_add(1, Ordering::SeqCst);
                match self.fault {
                    PublishFault::LookupUnauthorized if call > 0 => {
                        Err(ClientError::ServiceUnavailable)
                    }
                    _ => Ok(refresh_response()),
                }
            }
            fn create_channel(
                &self,
                _: &str,
                _: &str,
                _: &Value,
            ) -> Result<HttpResponse, ClientError> {
                panic!("unused")
            }
            fn list_channels(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
                panic!("unused")
            }
            fn channel_roster(
                &self,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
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
            fn redeem(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                panic!("unused")
            }
            fn create_session(
                &self,
                _: &str,
                _: &str,
                _: &Value,
            ) -> Result<HttpResponse, ClientError> {
                Ok(HttpResponse {
                    retry_after: None,
                    status: 201,
                    body: json!({"session_id": Uuid::new_v4().to_string()}),
                })
            }
            fn publish_message(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &Value,
            ) -> Result<HttpResponse, ClientError> {
                let call = self.publishes.fetch_add(1, Ordering::SeqCst);
                match self.fault {
                    PublishFault::LookupUnauthorized | PublishFault::LookupServerError => {
                        Err(ClientError::ServiceUnavailable)
                    }
                    PublishFault::RepostBadGateway if call == 0 => {
                        Err(ClientError::ServiceUnavailable)
                    }
                    PublishFault::RepostBadGateway => Ok(HttpResponse {
                        retry_after: None,
                        status: 502,
                        body: json!({}),
                    }),
                }
            }
            fn fetch_operation(
                &self,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                self.fetches.fetch_add(1, Ordering::SeqCst);
                match self.fault {
                    PublishFault::LookupUnauthorized => Ok(HttpResponse {
                        retry_after: None,
                        status: 401,
                        body: json!({"error": {"code": "invalid_token"}}),
                    }),
                    PublishFault::LookupServerError => Ok(HttpResponse {
                        retry_after: None,
                        status: 500,
                        body: json!({"error": {"code": "internal_error"}}),
                    }),
                    PublishFault::RepostBadGateway => Ok(HttpResponse {
                        retry_after: None,
                        status: 404,
                        body: json!({"error": {"code": "not_found"}}),
                    }),
                }
            }
            fn fetch_events(
                &self,
                _: &str,
                _: &str,
                _: &str,
                after_seq: i64,
            ) -> Result<HttpResponse, ClientError> {
                Ok(HttpResponse {
                    retry_after: None,
                    status: 200,
                    body: sync_page(Vec::new(), after_seq, after_seq, false),
                })
            }
        }

        #[cfg(target_os = "linux")]
        struct PanicOnPublish;

        #[cfg(target_os = "linux")]
        impl RemoteApi for PanicOnPublish {
            fn refresh(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
                Ok(refresh_response())
            }
            fn create_channel(
                &self,
                _: &str,
                _: &str,
                _: &Value,
            ) -> Result<HttpResponse, ClientError> {
                panic!("unused")
            }
            fn list_channels(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
                panic!("unused")
            }
            fn channel_roster(
                &self,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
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
            fn redeem(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                panic!("unused")
            }
            fn create_session(
                &self,
                _: &str,
                _: &str,
                _: &Value,
            ) -> Result<HttpResponse, ClientError> {
                Ok(HttpResponse {
                    retry_after: None,
                    status: 201,
                    body: json!({"session_id": Uuid::new_v4().to_string()}),
                })
            }
            fn publish_message(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &Value,
            ) -> Result<HttpResponse, ClientError> {
                panic!("synthetic publish panic")
            }
            fn fetch_operation(
                &self,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<HttpResponse, ClientError> {
                panic!("a panic needs no receipt lookup")
            }
            fn fetch_events(
                &self,
                _: &str,
                _: &str,
                _: &str,
                after_seq: i64,
            ) -> Result<HttpResponse, ClientError> {
                Ok(HttpResponse {
                    retry_after: None,
                    status: 200,
                    body: sync_page(Vec::new(), after_seq, after_seq, false),
                })
            }
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn publish_failures_that_may_have_committed_leave_the_row_uncertain() {
            for fault in [
                PublishFault::LookupUnauthorized,
                PublishFault::LookupServerError,
                PublishFault::RepostBadGateway,
            ] {
                let directory = tempfile::tempdir().expect("state dir");
                let workspace = tempfile::tempdir().expect("workspace");
                let state = directory.path().to_path_buf();
                let store = Arc::new(MemoryStore::new());
                seed_profile(
                    &state,
                    store.as_ref(),
                    PROFILE_A,
                    "engineering",
                    "pqr_SYNTHETIC",
                );
                let binding_id = seed_remote_channel(&state, workspace.path(), PROFILE_A);
                let remote = Arc::new(FaultyPublishRemote {
                    fault,
                    publishes: AtomicUsize::new(0),
                    fetches: AtomicUsize::new(0),
                    refreshes: AtomicUsize::new(0),
                });
                let auth_http: Arc<dyn AuthHttp> = Arc::new(RecordingAuthHttp::default());
                let daemon = start_daemon(state.clone(), store, auth_http, remote.clone());
                wait_ready(&state, Duration::from_secs(3));

                let capability = launch_session(&state, &binding_id);
                let send = send_request(&state, &send_value(&capability)).expect("send response");
                assert_eq!(send["ok"], false, "{fault:?}: {send}");
                assert_eq!(
                    send["error"]["code"].as_str(),
                    Some("uncertain_outcome"),
                    "{fault:?}: a send that may have committed is never failed"
                );
                assert_eq!(
                    outbox_row(&state),
                    ("uncertain".to_owned(), None),
                    "{fault:?}"
                );
                assert_eq!(remote.fetches.load(Ordering::SeqCst), 1, "{fault:?}");
                let expected_publishes = match fault {
                    PublishFault::RepostBadGateway => 3,
                    _ => 1,
                };
                assert_eq!(
                    remote.publishes.load(Ordering::SeqCst),
                    expected_publishes,
                    "{fault:?}"
                );

                stop_daemon(daemon);
            }
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn a_publish_panic_records_uncertain_and_exits_seven() {
            let directory = tempfile::tempdir().expect("state dir");
            let workspace = tempfile::tempdir().expect("workspace");
            let state = directory.path().to_path_buf();
            let store = Arc::new(MemoryStore::new());
            seed_profile(
                &state,
                store.as_ref(),
                PROFILE_A,
                "engineering",
                "pqr_SYNTHETIC",
            );
            let binding_id = seed_remote_channel(&state, workspace.path(), PROFILE_A);
            let auth_http: Arc<dyn AuthHttp> = Arc::new(RecordingAuthHttp::default());
            let daemon = start_daemon(state.clone(), store, auth_http, Arc::new(PanicOnPublish));
            wait_ready(&state, Duration::from_secs(3));

            let capability = launch_session(&state, &binding_id);
            let send = send_request(&state, &send_value(&capability)).expect("panic response");
            assert_eq!(send["ok"], false, "response: {send}");
            assert_eq!(send["error"]["code"].as_str(), Some("uncertain_outcome"));
            assert_eq!(outbox_row(&state), ("uncertain".to_owned(), None));

            stop_daemon(daemon);
        }

        #[test]
        fn worker_panic_pauses_only_its_profile() {
            let directory = tempfile::tempdir().expect("state dir");
            let state = directory.path().to_path_buf();
            let store = Arc::new(MemoryStore::new());
            seed_profile(&state, store.as_ref(), PROFILE_A, "alpha", "pqr_ALPHA");
            seed_profile(&state, store.as_ref(), PROFILE_B, "beta", "pqr_BETA");
            let remote: Arc<dyn RemoteApi> = Arc::new(PanicRemote);
            let auth_http: Arc<dyn AuthHttp> = Arc::new(RecordingAuthHttp::default());
            let daemon = start_daemon(state.clone(), store, auth_http, remote);
            wait_ready(&state, Duration::from_secs(3));

            let failed =
                send_request(&state, &create_request("alpha", "boom")).expect("panic response");
            assert_eq!(failed["ok"], false, "response: {failed}");
            assert_eq!(failed["error"]["code"], "reauth_required");

            // The other profile's worker still completes a remote create.
            let ok = send_request(&state, &create_request("beta", "fine"))
                .expect("other profile response");
            assert_eq!(ok["ok"], true, "response: {ok}");

            let list = send_request(&state, &request("profile_list")).expect("profile list");
            let values = list["data"]["profiles"].as_array().expect("profile array");
            let alpha = values
                .iter()
                .find(|value| value["name"] == "alpha")
                .expect("alpha profile");
            assert_eq!(alpha["observed_state"], "reauth_required");
            let beta = values
                .iter()
                .find(|value| value["name"] == "beta")
                .expect("beta profile");
            assert_eq!(beta["observed_state"], "connected");

            stop_daemon(daemon);
        }

        /// Two remote channels for one profile, both running with a binding.
        fn seed_two_remote_channels(
            state: &Path,
            workspace: &Path,
            profile_id: &str,
            remote_ids: &[String; 2],
        ) -> Vec<String> {
            let mut journal = Journal::open(state.join(JOURNAL_FILE)).expect("journal");
            let mut local_ids = Vec::new();
            for (index, (name, remote_id)) in
                ["alpha", "beta"].iter().zip(remote_ids.iter()).enumerate()
            {
                let agent_id = Uuid::new_v4().to_string();
                let channel_id = bindings::adopt_remote_channel(
                    journal.connection_mut(),
                    profile_id,
                    remote_id,
                    name,
                    1,
                    1,
                    Some((&agent_id, name)),
                )
                .expect("remote channel");
                local_ids.push(channel_id);
                bindings::set_channel_state(
                    journal.connection(),
                    name,
                    Some("engineering"),
                    "running",
                )
                .expect("running");
                let root = workspace.join(format!("root-{index}"));
                std::fs::create_dir_all(&root).expect("workspace root");
                bindings::bind_path(
                    journal.connection_mut(),
                    root.to_str().expect("utf8 root"),
                    name,
                    name,
                    Some("engineering"),
                )
                .expect("binding");
            }
            local_ids
        }

        /// A remote that serves one `status` event per committed head. The
        /// test raises the heads after the first fetch to model a commit whose
        /// hint was dropped.
        struct PollingRemote {
            heads: Arc<Mutex<HashMap<String, i64>>>,
            fetches: Arc<AtomicUsize>,
        }

        fn page_json(head: i64, after_seq: i64) -> Value {
            let mut events = Vec::new();
            let mut seq = after_seq + 1;
            while seq <= head {
                events.push(json!({
                    "seq": seq,
                    "event_id": Uuid::new_v4().to_string(),
                    "kind": "status",
                    "payload": "{}",
                    "created_at": "2026-01-01T00:00:00Z",
                    "attribution": {
                        "account_id": "account-synthetic",
                        "device_id": "device-synthetic",
                        "agent_id": "00000000-0000-4000-8000-0000000000a1",
                        "agent": "alpha",
                        "username": "synthetic",
                        "hostname": "host",
                        "session_id": "session-synthetic",
                    },
                }));
                seq += 1;
            }
            json!({
                "events": events,
                "next_after_seq": head.max(after_seq),
                "head_seq": head,
                "generation": 1,
                "visible_from_seq": 1,
                "has_more": false,
            })
        }

        impl RemoteApi for PollingRemote {
            fn refresh(&self, _: &str, _: &str) -> Result<HttpResponse, ClientError> {
                Ok(refresh_response())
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
            fn fetch_events(
                &self,
                _origin: &str,
                _token: &str,
                channel_id: &str,
                after_seq: i64,
            ) -> Result<HttpResponse, ClientError> {
                self.fetches.fetch_add(1, Ordering::SeqCst);
                let head = self
                    .heads
                    .lock()
                    .expect("heads lock")
                    .get(channel_id)
                    .copied()
                    .unwrap_or(0);
                Ok(HttpResponse {
                    status: 200,
                    retry_after: None,
                    body: page_json(head, after_seq),
                })
            }
            fn fetch_snapshot(
                &self,
                _origin: &str,
                _token: &str,
                channel_id: &str,
                _snapshot_head: Option<i64>,
                after_seq: i64,
                _generation: Option<i64>,
            ) -> Result<HttpResponse, ClientError> {
                let head = self
                    .heads
                    .lock()
                    .expect("heads lock")
                    .get(channel_id)
                    .copied()
                    .unwrap_or(0);
                Ok(HttpResponse {
                    status: 200,
                    retry_after: None,
                    body: json!({
                        "channel_id": channel_id,
                        "phase": "open",
                        "generation": 1,
                        "snapshot_head": head,
                        "visible_from_seq": 1,
                        "messages": [],
                        "next_after_seq": head.max(after_seq),
                        "has_more": false,
                    }),
                })
            }
        }

        /// A transport that sends `ready`, then closes without ever delivering
        /// the hint for the committed event. The polling fallback must recover
        /// it.
        struct DroppingTransport {
            ready: Vec<(String, i64)>,
            polls: usize,
        }

        impl crate::client::ws::StreamTransport for DroppingTransport {
            fn poll(
                &mut self,
            ) -> Result<Option<crate::client::ws::StreamFrame>, crate::client::ws::StreamError>
            {
                self.polls += 1;
                if self.polls == 1 {
                    let channels = self
                        .ready
                        .iter()
                        .map(|(channel_id, head_seq)| crate::client::ws::ReadyChannel {
                            channel_id: channel_id.clone(),
                            head_seq: *head_seq,
                        })
                        .collect();
                    return Ok(Some(crate::client::ws::StreamFrame::Ready(channels)));
                }
                Err(crate::client::ws::StreamError::transport(
                    ClientError::ServiceUnavailable,
                ))
            }
            fn ping(&mut self) -> Result<(), crate::client::ws::StreamError> {
                Ok(())
            }
            fn close(&mut self) {}
            fn last_activity(&self) -> Instant {
                Instant::now()
            }
        }

        struct DroppingStream {
            ready: Vec<(String, i64)>,
        }

        impl crate::client::ws::StreamClient for DroppingStream {
            fn connect(
                &self,
                _origin: &str,
                _access_token: &str,
            ) -> Result<Box<dyn crate::client::ws::StreamTransport>, crate::client::ws::StreamError>
            {
                Ok(Box::new(DroppingTransport {
                    ready: self.ready.clone(),
                    polls: 0,
                }))
            }
        }

        #[test]
        fn a_dropped_hint_and_closed_socket_are_recovered_by_the_next_poll() {
            use std::sync::atomic::AtomicUsize;

            let directory = tempfile::tempdir().expect("state dir");
            let workspace = tempfile::tempdir().expect("workspace");
            let state = directory.path().to_path_buf();
            let store = Arc::new(MemoryStore::new());
            seed_profile(
                &state,
                store.as_ref(),
                PROFILE_A,
                "engineering",
                "pqr_ALPHA",
            );
            let remote_ids = [Uuid::new_v4().to_string(), Uuid::new_v4().to_string()];
            let local_ids =
                seed_two_remote_channels(&state, workspace.path(), PROFILE_A, &remote_ids);
            let heads = Arc::new(Mutex::new(HashMap::from([
                (remote_ids[0].clone(), 0),
                (remote_ids[1].clone(), 0),
            ])));
            let fetches = Arc::new(AtomicUsize::new(0));
            let remote: Arc<dyn RemoteApi> = Arc::new(PollingRemote {
                heads: Arc::clone(&heads),
                fetches: Arc::clone(&fetches),
            });
            let stream: Arc<dyn StreamClient> = Arc::new(DroppingStream {
                ready: vec![(remote_ids[0].clone(), 0), (remote_ids[1].clone(), 0)],
            });
            let auth_http: Arc<dyn AuthHttp> = Arc::new(RecordingAuthHttp::default());
            let daemon = start_daemon_fast(state.clone(), store, auth_http, remote, stream);
            wait_ready(&state, Duration::from_secs(3));

            // The initial catch-up and the ready-driven fetch both see head 0.
            let deadline = Instant::now() + Duration::from_secs(3);
            while fetches.load(Ordering::SeqCst) < 4 {
                assert!(Instant::now() < deadline, "the initial fetches did not run");
                thread::sleep(Duration::from_millis(10));
            }

            // Two commits happen, but the socket closes without a hint. Only
            // the polling fallback can recover them.
            {
                let mut heads = heads.lock().expect("heads lock");
                heads.insert(remote_ids[0].clone(), 1);
                heads.insert(remote_ids[1].clone(), 1);
            }

            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let response = send_request(&state, &request("sync_status")).expect("status");
                let channels = response["data"]["channels"]
                    .as_array()
                    .expect("channel array");
                let recovered = channels.iter().all(|channel| {
                    channel["last_seq"].as_i64() == Some(1)
                        && channel["lag"].as_i64() == Some(0)
                        && matches!(
                            channel["stream"].as_str(),
                            Some("polling" | "reconnecting" | "connected")
                        )
                });
                if recovered && channels.len() == 2 {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "the polling fallback did not recover both channels: {response}"
                );
                thread::sleep(Duration::from_millis(20));
            }

            // Both channels progressed; no channel starved another.
            let response = send_request(&state, &request("sync_status")).expect("status");
            let channels = response["data"]["channels"].as_array().expect("channels");
            let ids: Vec<&str> = channels
                .iter()
                .filter_map(|channel| channel["channel_id"].as_str())
                .collect();
            assert_eq!(ids.len(), 2);
            for id in &local_ids {
                assert!(ids.contains(&id.as_str()), "missing channel {id}");
            }

            stop_daemon(daemon);
        }

        /// A stream connector that reports a lapsed credential, grant or
        /// membership at the upgrade.
        #[cfg(target_os = "linux")]
        struct AuthFailingStream {
            connects: AtomicUsize,
        }

        #[cfg(target_os = "linux")]
        impl crate::client::ws::StreamClient for AuthFailingStream {
            fn connect(
                &self,
                _origin: &str,
                _access_token: &str,
            ) -> Result<Box<dyn crate::client::ws::StreamTransport>, crate::client::ws::StreamError>
            {
                self.connects.fetch_add(1, Ordering::SeqCst);
                Err(crate::client::ws::StreamError::auth(
                    ClientError::InvalidToken,
                    "membership_lapsed",
                ))
            }
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn a_lapsed_stream_pauses_only_its_profile_and_does_not_reconnect() {
            use std::sync::atomic::AtomicUsize;

            let directory = tempfile::tempdir().expect("state dir");
            let workspace = tempfile::tempdir().expect("workspace");
            let state = directory.path().to_path_buf();
            let store = Arc::new(MemoryStore::new());
            seed_profile(
                &state,
                store.as_ref(),
                PROFILE_A,
                "engineering",
                "pqr_ALPHA",
            );
            seed_remote_channel(&state, workspace.path(), PROFILE_A);
            let remote: Arc<dyn RemoteApi> = Arc::new(PollingRemote {
                heads: Arc::new(Mutex::new(HashMap::new())),
                fetches: Arc::new(AtomicUsize::new(0)),
            });
            let stream = Arc::new(AuthFailingStream {
                connects: AtomicUsize::new(0),
            });
            let auth_http: Arc<dyn AuthHttp> = Arc::new(RecordingAuthHttp::default());
            let daemon = start_daemon_with(state.clone(), store, auth_http, remote, stream.clone());
            wait_ready(&state, Duration::from_secs(3));

            // The lapsed socket marks only this profile reauth_required through
            // the existing observed-state path, with no hint involved.
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                let response = send_request(&state, &request("profile_list")).expect("profiles");
                let profiles = response["data"]["profiles"].as_array().expect("profiles");
                let alpha = profiles
                    .iter()
                    .find(|value| value["name"] == "engineering")
                    .expect("engineering profile");
                if alpha["observed_state"].as_str() == Some("reauth_required") {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "the lapsed stream did not pause its profile: {response}"
                );
                thread::sleep(Duration::from_millis(20));
            }

            let response = send_request(&state, &request("sync_status")).expect("status");
            let channels = response["data"]["channels"].as_array().expect("channels");
            assert_eq!(channels.len(), 1);
            assert_eq!(channels[0]["stream"].as_str(), Some("polling"));

            // No reconnect on the ordinary backoff while the profile is paused.
            thread::sleep(Duration::from_millis(400));
            assert_eq!(
                stream.connects.load(Ordering::SeqCst),
                1,
                "a lapsed stream must not reconnect"
            );

            stop_daemon(daemon);
        }
    }

    #[test]
    fn a_local_attachment_command_rehashes_the_spool_file_and_reports_state() {
        let workspace = tempfile::tempdir().expect("workspace");
        let mut harness = Harness::new();
        let (capability, recipient) = harness.local_capabilities(workspace.path());
        let bytes = b"evidence bytes";
        write_file(workspace.path(), "Evidence.txt", bytes);
        let sent = harness.send(&capability, &Uuid::new_v4().to_string(), &["Evidence.txt"]);
        assert!(sent.error.is_none(), "{sent:?}");
        let message_id = sent.data.as_ref().expect("data")["message_id"]
            .as_str()
            .expect("message id")
            .to_owned();

        let reference = harness.attachment(&recipient, &message_id, 1);
        assert!(reference.error.is_none(), "{reference:?}");
        let data = reference.data.as_ref().expect("data");
        assert_eq!(data["state"].as_str(), Some("verified"));
        assert_eq!(data["file_id"].as_i64(), Some(1));
        assert_eq!(data["name"].as_str(), Some("Evidence.txt"));
        assert!(data["path"].as_str().is_some());

        // A changed spool file is recorded corrupt and never returned as
        // verified; restoring the bytes lets an explicit retry verify it again.
        let spool_id = harness.spool_rows()[0].0.clone();
        let path = harness.spool_dir.file_path(&spool_id);
        let mut corrupt = std::fs::read(&path).expect("read spool");
        corrupt[0] ^= 0xff;
        std::fs::write(&path, &corrupt).expect("corrupt spool");
        let refused = harness.attachment(&recipient, &message_id, 1);
        assert_eq!(
            refused.error.as_ref().map(|error| error.code),
            Some("attachment_not_verified")
        );
        assert_eq!(harness.attachment_state(1), "corrupt");
        assert_eq!(
            harness
                .journal
                .connection()
                .query_row(
                    "SELECT error FROM message_attachments WHERE attachment_index = 1",
                    [],
                    |row| row.get::<_, String>(0),
                )
                .expect("error"),
            crate::attachments::DIGEST_MISMATCH
        );

        std::fs::write(&path, bytes).expect("restore spool");
        let retried = harness.attachment(&recipient, &message_id, 1);
        assert!(retried.error.is_none(), "{retried:?}");
        assert_eq!(
            retried.data.as_ref().expect("data")["state"].as_str(),
            Some("verified")
        );
        assert_eq!(harness.attachment_state(1), "verified");
        assert_eq!(
            harness
                .attachment(&recipient, &message_id, 2)
                .error
                .as_ref()
                .map(|error| error.code),
            Some("attachment_not_found")
        );
    }

    #[test]
    fn a_local_resolution_refuses_unverified_evidence_and_accepts_restored_bytes() {
        let workspace = tempfile::tempdir().expect("workspace");
        let mut harness = Harness::new();
        let (capability, recipient) = harness.local_capabilities(workspace.path());
        write_file(workspace.path(), "Evidence.txt", b"evidence bytes");
        let sent = harness.send(&capability, &Uuid::new_v4().to_string(), &["Evidence.txt"]);
        assert!(sent.error.is_none(), "{sent:?}");
        let root_id = sent.data.as_ref().expect("data")["message_id"]
            .as_str()
            .expect("root")
            .to_owned();
        let answered = harness.reply(&recipient, &Uuid::new_v4().to_string(), &root_id, &[]);
        assert!(answered.error.is_none(), "{answered:?}");
        let answer_id = answered.data.as_ref().expect("data")["message_id"]
            .as_str()
            .expect("answer")
            .to_owned();

        // A file ID outside the manifest is invalid payload.
        let invalid = harness.resolve(
            &capability,
            &answer_id,
            json!([{"message_id": root_id, "file_id": 99}]),
        );
        assert_eq!(
            invalid.error.as_ref().map(|error| error.code),
            Some("invalid_payload")
        );

        // A corrupt spool file refuses evidence_unverified before any commit.
        let spool_id = harness.spool_rows()[0].0.clone();
        let path = harness.spool_dir.file_path(&spool_id);
        let mut corrupt = std::fs::read(&path).expect("read spool");
        corrupt[0] ^= 0xff;
        std::fs::write(&path, &corrupt).expect("corrupt spool");
        let refused = harness.resolve(
            &capability,
            &answer_id,
            json!([{"message_id": root_id, "file_id": 1}]),
        );
        assert_eq!(
            refused.error.as_ref().map(|error| error.code),
            Some("evidence_unverified")
        );
        assert_eq!(harness.count("messages"), 2, "no resolution was written");

        // Restoring the bytes lets the same evidence commit.
        std::fs::write(&path, b"evidence bytes").expect("restore spool");
        let resolved = harness.resolve(
            &capability,
            &answer_id,
            json!([{"message_id": root_id, "file_id": 1}]),
        );
        assert!(resolved.error.is_none(), "{resolved:?}");
        let data = resolved.data.as_ref().expect("data");
        assert_eq!(data["kind"].as_str(), Some("resolution"));
        assert_eq!(harness.count("messages"), 3);

        // The resolution event carries the explicit evidence and verification
        // time; no schema column was added.
        let payload: String = harness
            .journal
            .connection()
            .query_row(
                "SELECT payload FROM events WHERE kind = 'message_published'
                 ORDER BY sequence DESC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .expect("resolution event");
        assert!(payload.contains("evidence"), "{payload}");
        assert!(payload.contains("evidence_verified_at"), "{payload}");
        assert!(payload.contains(&root_id), "{payload}");
    }

    #[test]
    fn a_remote_download_outcome_settles_the_attachment_state() {
        let (mut journal, profile_id, channel_id, agent_id) = queue_environment();
        let remote_channel_id = Uuid::new_v4().to_string();
        let message_id = Uuid::new_v4().to_string();
        let blob_id = Uuid::new_v4().to_string();
        let sha256 = "a".repeat(64);
        journal
            .connection()
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  kind, requires_response, subject, body, created_at)
                 VALUES (?1, ?2, ?2, NULL, ?3, 'question', 1, 'subject', 'q',
                         strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))",
                rusqlite::params![&channel_id, &message_id, &agent_id],
            )
            .expect("message");
        journal
            .connection()
            .execute(
                "INSERT INTO message_attachments
                 (channel_id, message_id, attachment_index, origin, name, size_bytes,
                  sha256, blob_id, verification_state, created_at)
                 VALUES (?1, ?2, 1, 'remote', 'Evidence.bin', 4, ?3, ?4, 'remote',
                         strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))",
                rusqlite::params![&channel_id, &message_id, &sha256, &blob_id],
            )
            .expect("remote attachment");
        let context = bindings::Context {
            channel_id: channel_id.clone(),
            channel: "cleanroom".into(),
            generation: 1,
            agent_id: agent_id.clone(),
            agent: "infra".into(),
            binding: "cleanroom".into(),
            desired: "running".into(),
            root: "/synthetic/workspace".into(),
            profile: Some("engineering".into()),
            profile_id: Some(profile_id.clone()),
            remote_channel_id: Some(remote_channel_id),
            organisation_id: Some("org-synthetic".into()),
            connection: Some("online".into()),
        };
        let grant = Grant {
            session_id: Uuid::new_v4().to_string(),
            instance_id: Uuid::new_v4().to_string(),
            binding_id: Uuid::new_v4().to_string(),
            channel_id: channel_id.clone(),
            channel: "cleanroom".into(),
            generation: 1,
            agent_id: agent_id.clone(),
            agent: "infra".into(),
            account_id: "account-synthetic".into(),
            username: "synthetic".into(),
            hostname: "host-synthetic".into(),
            device_id: "00000000-0000-4000-8000-0000000000d1".into(),
            root: "/synthetic/workspace".into(),
            actions: vec!["attachment".into()],
            expires_at: Instant::now() + Duration::from_secs(60),
            issued_at_millis: 0,
            expires_at_epoch: 0,
            revoked_at: None,
        };
        let mut hydration = PendingHydration {
            request_id: Uuid::new_v4().to_string(),
            connection: None,
            deadline: Instant::now() + Duration::from_secs(60),
            timed_out: false,
            context,
            grant,
            channel_id: channel_id.clone(),
            message_id: message_id.clone(),
            attachment_index: 1,
            receiver: None,
            outcome: None,
        };
        let report = |outcome| WorkerReport {
            outcome: WorkerOutcome::AttachmentDownloaded {
                channel_id: channel_id.clone(),
                message_id: message_id.clone(),
                attachment_index: 1,
                outcome,
            },
            status: WorkerStatus::Connected,
            last_sync: None,
        };
        let state = |journal: &Journal| -> String {
            journal
                .connection()
                .query_row(
                    "SELECT verification_state FROM message_attachments
                     WHERE channel_id = ?1 AND message_id = ?2 AND attachment_index = 1",
                    rusqlite::params![&channel_id, &message_id],
                    |row| row.get(0),
                )
                .expect("attachment state")
        };
        let recorded_error = |journal: &Journal| -> Option<String> {
            journal
                .connection()
                .query_row(
                    "SELECT error FROM message_attachments
                     WHERE channel_id = ?1 AND message_id = ?2 AND attachment_index = 1",
                    rusqlite::params![&channel_id, &message_id],
                    |row| row.get(0),
                )
                .expect("attachment error")
        };

        // A verified download records the cache reference and the state.
        let files = test_files();
        let cache_path = PathBuf::from("/synthetic/cache/attachments/1");
        hydration.apply(
            &mut journal,
            &files,
            report(DownloadOutcome::Verified {
                size_bytes: 4,
                sha256: sha256.clone(),
                path: cache_path.clone(),
            }),
        );
        assert_eq!(state(&journal), "verified");
        assert_eq!(recorded_error(&journal), None);
        let verified = hydration.outcome.as_ref().expect("verified envelope");
        assert!(verified.error.is_none(), "{verified:?}");
        let data = verified.data.as_ref().expect("verified data");
        assert_eq!(data["state"].as_str(), Some("verified"));
        assert_eq!(
            data["path"].as_str(),
            Some(cache_path.to_string_lossy().as_ref())
        );
        assert_eq!(data["file_id"].as_i64(), Some(1));

        // A mismatch records `corrupt` with its error and returns no path.
        let quarantine = PathBuf::from("/synthetic/cache/quarantine/1.nonce");
        hydration.outcome = None;
        hydration.apply(
            &mut journal,
            &files,
            report(DownloadOutcome::Corrupt {
                error: crate::attachments::DIGEST_MISMATCH.to_owned(),
                path: Some(quarantine.clone()),
            }),
        );
        assert_eq!(state(&journal), "corrupt");
        assert_eq!(
            recorded_error(&journal).as_deref(),
            Some(crate::attachments::DIGEST_MISMATCH)
        );
        let corrupt = hydration.outcome.as_ref().expect("corrupt envelope");
        assert_eq!(
            corrupt.error.as_ref().map(|error| error.code),
            Some("attachment_not_verified")
        );
        assert!(corrupt.data.is_none(), "a corrupt row never returns a path");

        // A transport failure is retryable and never claims `verified`.
        hydration.outcome = None;
        hydration.apply(&mut journal, &files, report(DownloadOutcome::Failed));
        assert_eq!(state(&journal), "corrupt");
        assert_eq!(recorded_error(&journal).as_deref(), Some("download_failed"));
        let failed = hydration.outcome.as_ref().expect("failed envelope");
        assert_eq!(
            failed.error.as_ref().map(|error| error.code),
            Some("remote_unavailable")
        );
        assert!(failed.error.as_ref().is_some_and(|error| error.retryable));
    }

    #[test]
    fn a_detached_channel_discards_a_hydration_result_and_removes_the_cache_file() {
        let directory = tempfile::tempdir().expect("cache");
        let (mut journal, _profile_id, channel_id, agent_id) = queue_environment();
        let timestamp = "2026-01-01T00:00:00Z";
        journal
            .connection()
            .execute(
                "UPDATE channels
                 SET desired_state = 'stopped', observed_state = 'detached',
                     detached_at = ?2, cache_cleared_at = ?2
                 WHERE channel_id = ?1",
                rusqlite::params![channel_id, timestamp],
            )
            .unwrap();
        let message_id = Uuid::new_v4().to_string();
        journal
            .connection()
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  kind, requires_response, subject, body, created_at)
                 VALUES (?1, ?2, ?2, NULL, ?3, 'question', 1, 'subject', 'q', ?4)",
                rusqlite::params![&channel_id, &message_id, &agent_id, timestamp],
            )
            .unwrap();
        journal
            .connection()
            .execute(
                "INSERT INTO message_attachments
                 (channel_id, message_id, attachment_index, origin, name, size_bytes,
                  sha256, blob_id, verification_state, created_at)
                 VALUES (?1, ?2, 1, 'remote', 'Evidence.bin', 4, ?3, ?4, 'hydrating', ?5)",
                rusqlite::params![
                    &channel_id,
                    &message_id,
                    "a".repeat(64),
                    Uuid::new_v4().to_string(),
                    timestamp
                ],
            )
            .unwrap();
        let cache = directory
            .path()
            .join("cache")
            .join("attachments")
            .join(&channel_id)
            .join(&message_id)
            .join("1");
        std::fs::create_dir_all(cache.parent().expect("parent")).expect("cache dir");
        std::fs::write(&cache, b"bytes").expect("cache file");
        let files = test_files();
        let mut hydration = pending_hydration(&channel_id, &agent_id, &message_id, 1);
        hydration.apply(
            &mut journal,
            &files,
            WorkerReport {
                outcome: WorkerOutcome::AttachmentDownloaded {
                    channel_id: channel_id.clone(),
                    message_id: message_id.clone(),
                    attachment_index: 1,
                    outcome: DownloadOutcome::Verified {
                        size_bytes: 4,
                        sha256: "a".repeat(64),
                        path: cache.clone(),
                    },
                },
                status: WorkerStatus::Connected,
                last_sync: None,
            },
        );
        assert_eq!(
            hydration
                .outcome
                .as_ref()
                .and_then(|envelope| envelope.error.as_ref())
                .map(|error| error.code),
            Some("channel_detached")
        );
        let (state, cache_path): (String, Option<String>) = journal
            .connection()
            .query_row(
                "SELECT verification_state, cache_path FROM message_attachments
                 WHERE channel_id = ?1 AND message_id = ?2 AND attachment_index = 1",
                rusqlite::params![&channel_id, &message_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(state, "remote", "the optimistic hydrating state is reset");
        assert_eq!(cache_path, None, "no verified cache reference is stored");
        wait_for_file_removal(&cache);

        // A `--remove-cache` detach already deleted the row: a corrupt result
        // still removes its quarantined file and writes no row.
        journal
            .connection()
            .execute(
                "DELETE FROM message_attachments WHERE channel_id = ?1",
                rusqlite::params![&channel_id],
            )
            .unwrap();
        let quarantine = directory
            .path()
            .join("cache")
            .join("quarantine")
            .join(&channel_id)
            .join(&message_id)
            .join("1.nonce");
        std::fs::create_dir_all(quarantine.parent().expect("parent")).expect("quarantine dir");
        std::fs::write(&quarantine, b"bad").expect("quarantine file");
        hydration.outcome = None;
        hydration.apply(
            &mut journal,
            &files,
            WorkerReport {
                outcome: WorkerOutcome::AttachmentDownloaded {
                    channel_id: channel_id.clone(),
                    message_id: message_id.clone(),
                    attachment_index: 1,
                    outcome: DownloadOutcome::Corrupt {
                        error: crate::attachments::DIGEST_MISMATCH.to_owned(),
                        path: Some(quarantine.clone()),
                    },
                },
                status: WorkerStatus::Connected,
                last_sync: None,
            },
        );
        assert_eq!(
            hydration
                .outcome
                .as_ref()
                .and_then(|envelope| envelope.error.as_ref())
                .map(|error| error.code),
            Some("channel_detached")
        );
        wait_for_file_removal(&quarantine);
        let rows: i64 = journal
            .connection()
            .query_row(
                "SELECT count(*) FROM message_attachments WHERE channel_id = ?1",
                rusqlite::params![&channel_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(rows, 0, "a detached cache removal is not repopulated");
    }

    #[test]
    fn a_remote_attachment_hydration_settles_a_failure_and_quarantines_a_changed_cache() {
        let workspace = tempfile::tempdir().expect("workspace");
        let mut harness = Harness::new();
        let capability = harness.remote_capability(workspace.path());
        let channel_id: String = harness
            .journal
            .connection()
            .query_row(
                "SELECT channel_id FROM channels WHERE name = 'remote'",
                [],
                |row| row.get(0),
            )
            .expect("remote channel id");
        let agent_id: String = harness
            .journal
            .connection()
            .query_row(
                "SELECT agent_id FROM memberships
                 WHERE channel_id = ?1 AND origin = 'remote_self'",
                rusqlite::params![&channel_id],
                |row| row.get(0),
            )
            .expect("remote agent");
        let message_id = Uuid::new_v4().to_string();
        let blob_id = Uuid::new_v4().to_string();
        let good = b"good";
        let good_sha = format!("{:x}", Sha256::digest(good));
        harness
            .journal
            .connection()
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  kind, requires_response, subject, body, created_at)
                 VALUES (?1, ?2, ?2, NULL, ?3, 'question', 1, 'subject', 'q',
                         strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))",
                rusqlite::params![&channel_id, &message_id, &agent_id],
            )
            .expect("message");
        harness
            .journal
            .connection()
            .execute(
                "INSERT INTO message_attachments
                 (channel_id, message_id, attachment_index, origin, name, size_bytes,
                  sha256, blob_id, verification_state, created_at)
                 VALUES (?1, ?2, 1, 'remote', 'Evidence.bin', 4, ?3, ?4, 'remote',
                         strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))",
                rusqlite::params![&channel_id, &message_id, &good_sha, &blob_id],
            )
            .expect("remote attachment");

        // The synthetic remote has no download route, so the worker fails after
        // its retries: the row is recorded `corrupt` with `download_failed` and
        // the command reports retryable `remote_unavailable`.
        let failed = harness.attachment(&capability, &message_id, 1);
        assert_eq!(
            failed.error.as_ref().map(|error| error.code),
            Some("remote_unavailable")
        );
        assert_eq!(harness.attachment_state(1), "corrupt");
        assert_eq!(
            harness
                .journal
                .connection()
                .query_row(
                    "SELECT error FROM message_attachments WHERE attachment_index = 1",
                    [],
                    |row| row.get::<_, String>(0),
                )
                .expect("recorded error"),
            "download_failed"
        );

        // A verified cache file that changed is moved into quarantine before the
        // row is recorded corrupt, and never returned as a reference.
        let cache =
            crate::attachments::cache_file(harness.state.path(), &channel_id, &message_id, 1);
        std::fs::create_dir_all(cache.parent().expect("cache parent")).expect("cache dir");
        std::fs::write(&cache, good).expect("cache bytes");
        crate::attachments::mark_verified(
            harness.journal.connection(),
            &channel_id,
            &message_id,
            1,
            Some(cache.to_string_lossy().as_ref()),
        )
        .expect("verified");
        std::fs::write(&cache, b"bad!").expect("changed cache");

        let refused = harness.attachment(&capability, &message_id, 1);
        assert_eq!(
            refused.error.as_ref().map(|error| error.code),
            Some("attachment_not_verified")
        );
        assert_eq!(harness.attachment_state(1), "corrupt");
        assert!(
            !cache.exists(),
            "the changed file left the valid cache path"
        );
        let quarantine: String = harness
            .journal
            .connection()
            .query_row(
                "SELECT cache_path FROM message_attachments WHERE attachment_index = 1",
                [],
                |row| row.get(0),
            )
            .expect("quarantine path");
        assert!(
            quarantine.contains("quarantine"),
            "a changed cache file is quarantined: {quarantine}"
        );
        assert_eq!(std::fs::read(&quarantine).unwrap(), b"bad!");
    }

    #[test]
    fn a_second_attachment_call_while_hydrating_reports_progress_not_a_new_download() {
        let workspace = tempfile::tempdir().expect("workspace");
        let mut harness = Harness::new();
        let capability = harness.remote_capability(workspace.path());
        let channel_id: String = harness
            .journal
            .connection()
            .query_row(
                "SELECT channel_id FROM channels WHERE name = 'remote'",
                [],
                |row| row.get(0),
            )
            .expect("remote channel id");
        let agent_id: String = harness
            .journal
            .connection()
            .query_row(
                "SELECT agent_id FROM memberships
                 WHERE channel_id = ?1 AND origin = 'remote_self'",
                rusqlite::params![&channel_id],
                |row| row.get(0),
            )
            .expect("remote agent");
        let message_id = Uuid::new_v4().to_string();
        harness
            .journal
            .connection()
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  kind, requires_response, subject, body, created_at)
                 VALUES (?1, ?2, ?2, NULL, ?3, 'question', 1, 'subject', 'q',
                         strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))",
                rusqlite::params![&channel_id, &message_id, &agent_id],
            )
            .expect("message");
        harness
            .journal
            .connection()
            .execute(
                "INSERT INTO message_attachments
                 (channel_id, message_id, attachment_index, origin, name, size_bytes,
                  sha256, blob_id, verification_state, download_offset, created_at)
                 VALUES (?1, ?2, 1, 'remote', 'Evidence.bin', 100, ?3, ?4, 'hydrating', 42,
                         strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))",
                rusqlite::params![
                    &channel_id,
                    &message_id,
                    "a".repeat(64),
                    Uuid::new_v4().to_string()
                ],
            )
            .expect("hydrating attachment");

        // The first call would have timed out at the CLI's 80 s budget while the
        // daemon kept hydrating. A later call reports the durable progress and
        // never starts a second download (the synthetic remote has no download
        // route, so a new job would answer retryable remote_unavailable).
        for _ in 0..2 {
            let envelope = harness.attachment(&capability, &message_id, 1);
            assert!(envelope.error.is_none(), "{envelope:?}");
            let data = envelope.data.as_ref().expect("data");
            assert_eq!(data["state"].as_str(), Some("hydrating"));
            assert_eq!(data["offset"].as_u64(), Some(42));
            assert!(
                data.get("path").is_none(),
                "a hydrating row never carries a path"
            );
        }
        assert_eq!(harness.attachment_state(1), "hydrating");
        let offset: i64 = harness
            .journal
            .connection()
            .query_row(
                "SELECT download_offset FROM message_attachments WHERE attachment_index = 1",
                [],
                |row| row.get(0),
            )
            .expect("download offset");
        assert_eq!(offset, 42);
    }

    #[test]
    fn a_remote_attachment_must_be_verified_before_it_is_cited_as_evidence() {
        let workspace = tempfile::tempdir().expect("workspace");
        let mut harness = Harness::new();
        let (capability, recipient) = harness.local_capabilities(workspace.path());
        let sent = harness.send(&capability, &Uuid::new_v4().to_string(), &[]);
        assert!(sent.error.is_none(), "{sent:?}");
        let root_id = sent.data.as_ref().expect("data")["message_id"]
            .as_str()
            .expect("root")
            .to_owned();
        let answered = harness.reply(&recipient, &Uuid::new_v4().to_string(), &root_id, &[]);
        assert!(answered.error.is_none(), "{answered:?}");
        let answer_id = answered.data.as_ref().expect("data")["message_id"]
            .as_str()
            .expect("answer")
            .to_owned();
        let channel_id: String = harness
            .journal
            .connection()
            .query_row(
                "SELECT channel_id FROM channels WHERE name = 'local'",
                [],
                |row| row.get(0),
            )
            .expect("channel id");
        let good = b"remote evidence";
        let sha256 = format!("{:x}", Sha256::digest(good));
        harness
            .journal
            .connection()
            .execute(
                "INSERT INTO message_attachments
                 (channel_id, message_id, attachment_index, origin, name, size_bytes,
                  sha256, blob_id, verification_state, created_at)
                 VALUES (?1, ?2, 1, 'remote', 'Remote.bin', ?3, ?4, ?5, 'remote',
                         strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))",
                rusqlite::params![
                    &channel_id,
                    &root_id,
                    good.len() as i64,
                    &sha256,
                    Uuid::new_v4().to_string()
                ],
            )
            .expect("remote attachment");

        // A remote row that was never hydrated is refused before any commit.
        let refused = harness.resolve(
            &capability,
            &answer_id,
            json!([{"message_id": root_id, "file_id": 1}]),
        );
        assert_eq!(
            refused.error.as_ref().map(|error| error.code),
            Some("evidence_unverified")
        );
        assert_eq!(harness.count("messages"), 2, "no resolution was written");

        // Once hydrated and hash-checked locally it is valid evidence.
        let cache = crate::attachments::cache_file(harness.state.path(), &channel_id, &root_id, 1);
        std::fs::create_dir_all(cache.parent().expect("cache parent")).expect("cache dir");
        std::fs::write(&cache, good).expect("cache bytes");
        crate::attachments::mark_verified(
            harness.journal.connection(),
            &channel_id,
            &root_id,
            1,
            Some(cache.to_string_lossy().as_ref()),
        )
        .expect("verified");
        let resolved = harness.resolve(
            &capability,
            &answer_id,
            json!([{"message_id": root_id, "file_id": 1}]),
        );
        assert!(resolved.error.is_none(), "{resolved:?}");
        assert_eq!(harness.count("messages"), 3);
        let payload: String = harness
            .journal
            .connection()
            .query_row(
                "SELECT payload FROM events WHERE kind = 'message_published'
                 ORDER BY sequence DESC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .expect("resolution event");
        assert!(payload.contains("evidence_verified_at"), "{payload}");
        assert!(payload.contains(&root_id), "{payload}");
    }
    #[test]
    fn a_detached_channel_discards_an_in_flight_sync_page_with_or_without_cache_removal() {
        fn run(cache_cleared: bool, last_seq: i64, state: &str) {
            let (mut journal, _profile_id, channel_id, agent_id) = queue_environment();
            let timestamp = "2026-01-01T00:00:00Z";
            journal
                .connection()
                .execute(
                    "UPDATE channels
                     SET desired_state = 'stopped', observed_state = 'detached',
                         detached_at = ?2,
                         cache_cleared_at = CASE WHEN ?3 = 1 THEN ?2 ELSE NULL END
                     WHERE channel_id = ?1",
                    rusqlite::params![channel_id, timestamp, cache_cleared as i64],
                )
                .unwrap();
            journal
                .connection()
                .execute(
                    "INSERT INTO sync_cursors
                     (channel_id, device_id, last_seq, snapshot_head, snapshot_generation,
                      state, last_error, updated_at)
                     VALUES (?1, ?2, ?3, NULL, NULL, ?4, NULL, ?5)",
                    rusqlite::params![
                        channel_id,
                        "00000000-0000-4000-8000-0000000000d1",
                        last_seq,
                        state,
                        timestamp
                    ],
                )
                .unwrap();
            let message_id = Uuid::new_v4().to_string();
            let body = json!({
                "events": [{
                    "seq": last_seq + 1,
                    "event_id": Uuid::new_v4().to_string(),
                    "kind": "message_published",
                    "payload": {},
                    "created_at": timestamp,
                    "attribution": {
                        "account_id": "unknown",
                        "device_id": "unknown",
                        "agent_id": agent_id.clone(),
                        "agent": "infra",
                        "username": "unknown",
                        "hostname": "unknown",
                        "session_id": "unknown"
                    },
                    "message": {
                        "seq": last_seq + 1,
                        "message_id": message_id.clone(),
                        "thread_id": message_id.clone(),
                        "parent_id": null,
                        "sender_agent_id": agent_id.clone(),
                        "recipient_agent_id": null,
                        "sender": "infra",
                        "recipient": null,
                        "kind": "status",
                        "requires_response": false,
                        "subject": "detached",
                        "body": "must not be stored",
                        "created_at": timestamp,
                        "attribution": {
                            "account_id": "unknown",
                            "device_id": "unknown",
                            "agent_id": agent_id,
                            "agent": "infra",
                            "username": "unknown",
                            "hostname": "unknown",
                            "session_id": "unknown"
                        }
                    }
                }],
                "next_after_seq": last_seq + 1,
                "head_seq": last_seq + 1,
                "generation": 1,
                "visible_from_seq": 1,
                "has_more": false
            })
            .to_string();
            let page = crate::workers::RemotePage {
                status: 200,
                body,
                retry_after: None,
            };
            let mut runtime = SyncRuntime::default();
            let mut coordination = snapshot::CoordinationCache::default();
            apply_events_page(
                &mut journal,
                &mut runtime,
                &mut coordination,
                &channel_id,
                "00000000-0000-4000-8000-0000000000d1",
                &page,
                timestamp,
                false,
                None,
            )
            .unwrap();
            let (stored_last, stored_state, snapshot_head): (i64, String, Option<i64>) = journal
                .connection()
                .query_row(
                    "SELECT last_seq, state, snapshot_head FROM sync_cursors
                     WHERE channel_id = ?1",
                    rusqlite::params![channel_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .unwrap();
            assert_eq!(stored_last, last_seq, "the cursor stays put");
            assert_eq!(stored_state, state);
            assert_eq!(snapshot_head, None);
            let events: i64 = journal
                .connection()
                .query_row(
                    "SELECT count(*) FROM events WHERE channel_id = ?1",
                    rusqlite::params![channel_id],
                    |row| row.get(0),
                )
                .unwrap();
            let messages: i64 = journal
                .connection()
                .query_row(
                    "SELECT count(*) FROM messages WHERE channel_id = ?1",
                    rusqlite::params![channel_id],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(events, 0, "no event row after a detach");
            assert_eq!(messages, 0, "no inbox row after a detach");
            assert!(!runtime.has_hint(&channel_id), "the hint is dropped");
        }

        run(false, 5, "idle");
        run(true, 2, "snapshot");
    }

    #[test]
    fn detaching_a_running_channel_queues_the_same_lease_release_and_session_end_as_stop() {
        let workspace = tempfile::tempdir().expect("workspace");
        let mut harness = Harness::new();
        let _capability = harness.remote_capability(workspace.path());
        let channel_id: String = harness
            .journal
            .connection()
            .query_row(
                "SELECT channel_id FROM channels WHERE name = 'remote'",
                [],
                |row| row.get(0),
            )
            .expect("remote channel id");
        let agent_id: String = harness
            .journal
            .connection()
            .query_row(
                "SELECT agent_id FROM memberships
                 WHERE channel_id = ?1 AND origin = 'remote_self'",
                rusqlite::params![&channel_id],
                |row| row.get(0),
            )
            .expect("remote agent");
        let expected_lease = Uuid::new_v4().to_string();
        crate::claims::record_grant(
            harness.journal.connection(),
            &expected_lease,
            &channel_id,
            &Uuid::new_v4().to_string(),
            1,
            &agent_id,
            &Uuid::new_v4().to_string(),
            "00000000-0000-4000-8000-0000000000d1",
            "2026-01-01T00:10:00Z",
        )
        .expect("claim lease");
        let request = json!({
            "version": PROTOCOL_VERSION,
            "request_id": Uuid::new_v4().to_string(),
            "command": "channel_detach",
            "channel": "remote",
            "profile": "engineering",
        });
        let DispatchResult::ReplyThenBackground(envelope, false, background) = dispatch_async(
            &request,
            &mut harness.journal,
            &mut harness.lifecycle,
            &mut harness.sessions,
            harness.store.as_ref(),
            &mut harness.runtime,
            &mut harness.workers,
            &mut harness.preflight,
            &mut harness.sync_runtime,
            &harness.files,
            &harness.spool_dir,
            &mut harness.coordination,
            None,
        ) else {
            panic!("a detach answers first and cleans up in the background");
        };
        assert!(envelope.error.is_none(), "{envelope:?}");
        assert_eq!(background.len(), 2, "one release and one session end");
        match &background[0].kind {
            DeferredKind::ReleaseLease { lease_id, .. } => {
                assert_eq!(lease_id, &expected_lease)
            }
            _ => panic!("the detach must release the active claim like a stop"),
        }
        match &background[1].kind {
            DeferredKind::Session => {}
            _ => panic!("the detach must end the remote session like a stop"),
        }
        let (desired, observed, detached_at): (String, String, Option<String>) = harness
            .journal
            .connection()
            .query_row(
                "SELECT desired_state, observed_state, detached_at
                 FROM channels WHERE channel_id = ?1",
                rusqlite::params![&channel_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("channel state");
        assert_eq!(desired, "stopped");
        assert_eq!(observed, "detached");
        assert!(detached_at.is_some());

        // An offline profile skips both best-effort steps but still detaches
        // immediately; the reply never waits on the network.
        let workspace = tempfile::tempdir().expect("workspace");
        let mut harness = Harness::new();
        let _capability = harness.remote_capability(workspace.path());
        harness
            .journal
            .connection()
            .execute(
                "UPDATE profiles SET desired_state = 'signed_out',
                     observed_state = 'signed_out'",
                [],
            )
            .expect("signed out profile");
        let request = json!({
            "version": PROTOCOL_VERSION,
            "request_id": Uuid::new_v4().to_string(),
            "command": "channel_detach",
            "channel": "remote",
            "profile": "engineering",
        });
        let DispatchResult::ReplyThenBackground(envelope, false, background) = dispatch_async(
            &request,
            &mut harness.journal,
            &mut harness.lifecycle,
            &mut harness.sessions,
            harness.store.as_ref(),
            &mut harness.runtime,
            &mut harness.workers,
            &mut harness.preflight,
            &mut harness.sync_runtime,
            &harness.files,
            &harness.spool_dir,
            &mut harness.coordination,
            None,
        ) else {
            panic!("a detach answers first");
        };
        assert!(envelope.error.is_none(), "{envelope:?}");
        assert!(background.is_empty(), "an offline profile skips cleanup");
        assert_eq!(
            harness
                .journal
                .connection()
                .query_row(
                    "SELECT observed_state FROM channels WHERE name = 'remote'",
                    [],
                    |row| row.get::<_, String>(0),
                )
                .expect("channel state"),
            "detached"
        );
    }

    #[test]
    fn channel_detach_refuses_keep_held_with_discard_pending_before_any_work() {
        let workspace = tempfile::tempdir().expect("workspace");
        let mut harness = Harness::new();
        let _capability = harness.remote_capability(workspace.path());
        let channel_id: String = harness
            .journal
            .connection()
            .query_row(
                "SELECT channel_id FROM channels WHERE name = 'remote'",
                [],
                |row| row.get(0),
            )
            .expect("remote channel id");
        let bindings_before: i64 = harness
            .journal
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM bindings WHERE channel_id = ?1",
                rusqlite::params![&channel_id],
                |row| row.get(0),
            )
            .expect("bindings");
        let request = json!({
            "version": PROTOCOL_VERSION,
            "request_id": Uuid::new_v4().to_string(),
            "command": "channel_detach",
            "channel": "remote",
            "profile": "engineering",
            "keep_held": true,
            "discard_pending": true,
        });
        let envelope = harness.dispatch(&request);
        let error = envelope.error.expect("the pair is refused");
        assert_eq!(error.code, "invalid_request");
        assert_eq!(error.exit_code(), 2);
        assert_eq!(
            harness
                .journal
                .connection()
                .query_row(
                    "SELECT COUNT(*) FROM bindings WHERE channel_id = ?1",
                    rusqlite::params![&channel_id],
                    |row| row.get::<_, i64>(0),
                )
                .expect("bindings after"),
            bindings_before,
            "the refused detach leaves every binding in place"
        );
        let (detached_at, desired): (Option<String>, String) = harness
            .journal
            .connection()
            .query_row(
                "SELECT detached_at, desired_state FROM channels WHERE channel_id = ?1",
                rusqlite::params![&channel_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("channel row");
        assert!(detached_at.is_none(), "the channel is not marked detached");
        assert_eq!(desired, "running", "the refused detach changes no state");
    }

    #[test]
    fn operator_coordination_is_forbidden_for_an_agent_session() {
        let mut harness = Harness::new();
        for command in [
            "coordination",
            "transition",
            "transition_preview",
            "coordination_grant",
        ] {
            let response = harness.dispatch(&json!({
                "version": PROTOCOL_VERSION,
                "request_id": Uuid::new_v4().to_string(),
                "command": command,
                "session": "not-a-capability",
                "profile": "eng",
                "channel": "remote",
            }));
            assert_eq!(
                response.error.as_ref().map(|error| error.code),
                Some("operator_forbidden"),
                "{command}: {response:?}"
            );
        }
    }

    #[test]
    fn a_tombstone_only_proves_a_purge_and_a_404_holds_replay() {
        let workspace = tempfile::tempdir().expect("workspace");
        let mut harness = Harness::new();
        let _capability = harness.remote_capability(workspace.path());
        let channel_id: String = harness
            .journal
            .connection()
            .query_row(
                "SELECT channel_id FROM channels WHERE name = 'remote'",
                [],
                |row| row.get(0),
            )
            .expect("channel");
        let device_id = "00000000-0000-4000-8000-0000000000d1";

        // A 200 with `present` is a live channel: no purge, replay may proceed.
        let present = crate::workers::RemotePage {
            status: 200,
            body: json!({
                "channel_id": channel_id,
                "generation": 1,
                "purged_at": null,
                "outcome": "present"
            })
            .to_string(),
            retry_after: None,
        };
        assert_eq!(
            apply_tombstone(
                &mut harness.journal,
                &mut harness.sync_runtime,
                &channel_id,
                device_id,
                &present,
            )
            .expect("present"),
            "present"
        );
        assert!(harness.sync_runtime.purge_checked(&channel_id));
        assert!(!harness.sync_runtime.purge_held(&channel_id));

        // A bare 404 is never proof of a purge: the channel is held as
        // `membership_revoked` and no cleanup runs.
        let missing = crate::workers::RemotePage {
            status: 404,
            body: json!({"error": {"code": "not_found"}}).to_string(),
            retry_after: None,
        };
        assert_eq!(
            apply_tombstone(
                &mut harness.journal,
                &mut harness.sync_runtime,
                &channel_id,
                device_id,
                &missing,
            )
            .expect("missing"),
            "membership_revoked"
        );
        let (last_error, observed, desired): (Option<String>, String, String) = harness
            .journal
            .connection()
            .query_row(
                "SELECT last_error, observed_state, desired_state
                 FROM channels WHERE channel_id = ?1",
                rusqlite::params![channel_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("channel row");
        assert_eq!(last_error.as_deref(), Some("membership_revoked"));
        assert_eq!(observed, "membership_revoked");
        assert_eq!(desired, "stopped", "a 404 stops syncing");
        let bindings: i64 = harness
            .journal
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM bindings WHERE channel_id = ?1",
                rusqlite::params![channel_id],
                |row| row.get(0),
            )
            .expect("bindings");
        assert_eq!(bindings, 1, "a 404 performs no cleanup");
        assert!(harness.sync_runtime.purge_held(&channel_id));

        // Only a 200 `removed` tombstone proves the purge: it stops and
        // unbinds the channel and records the durable `channel_purged` marker.
        let removed = crate::workers::RemotePage {
            status: 200,
            body: json!({
                "channel_id": channel_id,
                "generation": 2,
                "purged_at": "2026-01-01T00:00:00Z",
                "outcome": "removed"
            })
            .to_string(),
            retry_after: None,
        };
        assert_eq!(
            apply_tombstone(
                &mut harness.journal,
                &mut harness.sync_runtime,
                &channel_id,
                device_id,
                &removed,
            )
            .expect("removed"),
            "purged"
        );
        let (desired, observed, last_error): (String, String, Option<String>) = harness
            .journal
            .connection()
            .query_row(
                "SELECT desired_state, observed_state, last_error
                 FROM channels WHERE channel_id = ?1",
                rusqlite::params![channel_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("channel row");
        assert_eq!(desired, "stopped");
        assert_eq!(observed, "purged");
        assert_eq!(last_error.as_deref(), Some("channel_purged"));
        let bindings: i64 = harness
            .journal
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM bindings WHERE channel_id = ?1",
                rusqlite::params![channel_id],
                |row| row.get(0),
            )
            .expect("bindings");
        assert_eq!(bindings, 0, "the purge deletes every binding");
        // The purge frees the display name by renaming the row to a tombstone
        // name that is not a valid new channel name.
        let renamed: String = harness
            .journal
            .connection()
            .query_row(
                "SELECT name FROM channels WHERE channel_id = ?1",
                rusqlite::params![channel_id],
                |row| row.get(0),
            )
            .expect("renamed row");
        assert!(renamed.starts_with("remote~purged-"), "{renamed}");
        // The marker is durable: the channel can never restart or reattach.
        let error = bindings::set_channel_state(
            harness.journal.connection(),
            &renamed,
            Some("engineering"),
            "running",
        )
        .expect_err("a purged channel cannot restart");
        assert_eq!(error.code, "channel_purged");
        assert_eq!(error.exit_code(), 3);
        // A confirmed purge leaves every process-local purge queue.
        assert!(!harness.sync_runtime.purge_checked(&channel_id));
        assert!(!harness.sync_runtime.purge_held(&channel_id));
        assert!(!harness.sync_runtime.purge_due.contains(&channel_id));
    }

    #[test]
    fn a_purged_channel_frees_its_name_for_a_new_remote_channel() {
        let workspace = tempfile::tempdir().expect("workspace");
        let mut harness = Harness::new();
        let _capability = harness.remote_capability(workspace.path());
        let (profile_id, old_channel_id): (String, String) = harness
            .journal
            .connection()
            .query_row(
                "SELECT c.profile_id, c.channel_id FROM channels c
                 WHERE c.name = 'remote'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("remote channel");
        let agent_id: String = harness
            .journal
            .connection()
            .query_row(
                "SELECT agent_id FROM memberships WHERE channel_id = ?1 LIMIT 1",
                rusqlite::params![&old_channel_id],
                |row| row.get(0),
            )
            .expect("agent");
        // Local history and one queued row that the purge must quarantine.
        harness
            .journal
            .connection()
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, sender_agent_id, kind,
                  subject, body, created_at)
                 VALUES (?1, ?2, ?2, ?3, 'status', 'kept', 'kept history',
                         '2026-01-01T00:00:00Z')",
                rusqlite::params![&old_channel_id, Uuid::new_v4().to_string(), &agent_id],
            )
            .expect("message");
        let operation_id = Uuid::new_v4().to_string();
        harness
            .journal
            .connection()
            .execute(
                "INSERT INTO outbox
                 (channel_id, sender_agent_id, operation_id, message_id, generation,
                  digest, staged_files, state, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 1, 'digest', '[]', 'queued',
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                rusqlite::params![
                    &old_channel_id,
                    &agent_id,
                    &operation_id,
                    Uuid::new_v4().to_string()
                ],
            )
            .expect("queued row");
        let device_id = "00000000-0000-4000-8000-0000000000d1";
        let removed = crate::workers::RemotePage {
            status: 200,
            body: json!({
                "channel_id": old_channel_id,
                "generation": 2,
                "purged_at": "2026-01-01T00:00:00Z",
                "outcome": "removed"
            })
            .to_string(),
            retry_after: None,
        };
        assert_eq!(
            apply_tombstone(
                &mut harness.journal,
                &mut harness.sync_runtime,
                &old_channel_id,
                device_id,
                &removed,
            )
            .expect("removed"),
            "purged"
        );
        let (old_name, observed): (String, String) = harness
            .journal
            .connection()
            .query_row(
                "SELECT name, observed_state FROM channels WHERE channel_id = ?1",
                rusqlite::params![&old_channel_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("purged row");
        assert_ne!(
            old_name, "remote",
            "the purged row must free its display name"
        );
        assert!(old_name.starts_with("remote~purged-"), "{old_name}");
        assert_eq!(observed, "purged");
        let kept: i64 = harness
            .journal
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM messages
                 WHERE channel_id = ?1 AND body = 'kept history'",
                rusqlite::params![&old_channel_id],
                |row| row.get(0),
            )
            .expect("history");
        assert_eq!(
            kept, 1,
            "local history stays readable under the renamed row"
        );

        // A new remote channel reusing the name is adopted with a fresh ID.
        let new_remote_id = Uuid::new_v4().to_string();
        let new_agent_id = Uuid::new_v4().to_string();
        let new_channel_id = bindings::adopt_remote_channel(
            harness.journal.connection_mut(),
            &profile_id,
            &new_remote_id,
            "remote",
            1,
            1,
            Some((&new_agent_id, "alpha")),
        )
        .expect("a purged row must not block the same-name adopt");
        assert_ne!(new_channel_id, old_channel_id);
        let resolved_new =
            bindings::resolve_channel(harness.journal.connection(), "remote", Some("engineering"))
                .expect("the freed name resolves the new channel");
        assert_eq!(resolved_new.channel_id, new_channel_id);
        let resolved_old =
            bindings::resolve_channel(harness.journal.connection(), &old_name, Some("engineering"))
                .expect("the renamed purged row stays findable by name");
        assert_eq!(resolved_old.channel_id, old_channel_id);
        assert_eq!(resolved_old.observed, "purged");
        let new_messages: i64 = harness
            .journal
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE channel_id = ?1",
                rusqlite::params![&new_channel_id],
                |row| row.get(0),
            )
            .expect("new history");
        assert_eq!(
            new_messages, 0,
            "nothing from the old channel enters the new one"
        );

        // Inspection by the renamed name finds the quarantined row.
        let response = harness.dispatch(&json!({
            "version": PROTOCOL_VERSION,
            "request_id": Uuid::new_v4().to_string(),
            "command": "queue_list",
            "channel": old_name,
            "profile": "engineering",
        }));
        assert!(response.error.is_none(), "{response:?}");
        let quarantined = response.data.as_ref().expect("data")["quarantined"]
            .as_array()
            .expect("quarantined rows");
        assert_eq!(quarantined.len(), 1, "{response:?}");
        assert_eq!(quarantined[0]["reason"].as_str(), Some("channel_purged"));

        // A tombstone name longer than the old 32-character bound is still a
        // lookup name, never a valid new channel name.
        let long_name = "abcdefghijklmnopqrstuvwxyz123456";
        let long_channel_id = bindings::adopt_remote_channel(
            harness.journal.connection_mut(),
            &profile_id,
            &Uuid::new_v4().to_string(),
            long_name,
            1,
            1,
            None,
        )
        .expect("long channel");
        bindings::apply_purged(harness.journal.connection_mut(), &long_channel_id, 2)
            .expect("purge the long channel");
        let long_purged: String = harness
            .journal
            .connection()
            .query_row(
                "SELECT name FROM channels WHERE channel_id = ?1",
                rusqlite::params![&long_channel_id],
                |row| row.get(0),
            )
            .expect("long purged name");
        assert_eq!(long_purged.len(), 48);
        let response = harness.dispatch(&json!({
            "version": PROTOCOL_VERSION,
            "request_id": Uuid::new_v4().to_string(),
            "command": "queue_list",
            "channel": long_purged,
            "profile": "engineering",
        }));
        assert!(response.error.is_none(), "{response:?}");
    }

    #[test]
    fn an_inconclusive_tombstone_answer_never_stops_or_cleans_up() {
        let workspace = tempfile::tempdir().expect("workspace");
        let mut harness = Harness::new();
        let _capability = harness.remote_capability(workspace.path());
        let channel_id: String = harness
            .journal
            .connection()
            .query_row(
                "SELECT channel_id FROM channels WHERE name = 'remote'",
                [],
                |row| row.get(0),
            )
            .expect("channel");
        let agent_id: String = harness
            .journal
            .connection()
            .query_row(
                "SELECT agent_id FROM memberships WHERE channel_id = ?1 LIMIT 1",
                rusqlite::params![channel_id],
                |row| row.get(0),
            )
            .expect("agent");
        let device_id = "00000000-0000-4000-8000-0000000000d1";
        harness
            .journal
            .connection()
            .execute(
                "INSERT INTO outbox
                 (channel_id, sender_agent_id, operation_id, message_id, generation,
                  digest, staged_files, state, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 1, 'digest', '[]', 'queued',
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                rusqlite::params![
                    channel_id,
                    agent_id,
                    "00000000-0000-4000-8000-0000000000f1",
                    "00000000-0000-4000-8000-0000000000e1"
                ],
            )
            .unwrap();
        harness
            .journal
            .connection()
            .execute(
                "INSERT INTO held_drafts
                 (channel_id, sender_agent_id, operation_id, message_id, generation,
                  digest, payload, reason, held_at)
                 VALUES (?1, ?2, ?3, ?4, 1, 'digest', '{}', 'stale_generation',
                         '2026-01-01T00:00:00Z')",
                rusqlite::params![
                    channel_id,
                    agent_id,
                    "00000000-0000-4000-8000-0000000000f2",
                    "00000000-0000-4000-8000-0000000000e2"
                ],
            )
            .unwrap();
        for status in [401_u16, 403, 500] {
            let page = crate::workers::RemotePage {
                status,
                body: json!({"error": {"code": "inconclusive"}}).to_string(),
                retry_after: None,
            };
            assert_eq!(
                apply_tombstone(
                    &mut harness.journal,
                    &mut harness.sync_runtime,
                    &channel_id,
                    device_id,
                    &page,
                )
                .expect("inconclusive"),
                "inconclusive",
                "status {status} never proves a purge"
            );
            let (desired, observed): (String, String) = harness
                .journal
                .connection()
                .query_row(
                    "SELECT desired_state, observed_state FROM channels WHERE channel_id = ?1",
                    rusqlite::params![channel_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .expect("channel row");
            assert_eq!(desired, "running", "status {status} stops nothing");
            assert_ne!(observed, "purged");
            assert!(!harness.sync_runtime.purge_checked(&channel_id));
            assert!(!harness.sync_runtime.purge_held(&channel_id));
            assert!(harness.sync_runtime.purge_due.contains(&channel_id));
        }
        let bindings: i64 = harness
            .journal
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM bindings WHERE channel_id = ?1",
                rusqlite::params![channel_id],
                |row| row.get(0),
            )
            .expect("bindings");
        assert_eq!(bindings, 1, "an inconclusive answer performs no cleanup");
        let queued: i64 = harness
            .journal
            .connection()
            .query_row("SELECT COUNT(*) FROM outbox", [], |row| row.get(0))
            .expect("outbox");
        assert_eq!(queued, 1, "queued rows stay queued");
        let held: i64 = harness
            .journal
            .connection()
            .query_row("SELECT COUNT(*) FROM held_drafts", [], |row| row.get(0))
            .expect("held");
        assert_eq!(held, 1, "held drafts stay held");
    }

    #[test]
    fn a_regression_quarantines_rows_and_rebuilds_without_skipping_a_reused_sequence() {
        let workspace = tempfile::tempdir().expect("workspace");
        let mut harness = Harness::new();
        let _capability = harness.remote_capability(workspace.path());
        let channel_id: String = harness
            .journal
            .connection()
            .query_row(
                "SELECT channel_id FROM channels WHERE name = 'remote'",
                [],
                |row| row.get(0),
            )
            .expect("channel");
        let agent_id: String = harness
            .journal
            .connection()
            .query_row(
                "SELECT agent_id FROM memberships WHERE channel_id = ?1 LIMIT 1",
                rusqlite::params![channel_id],
                |row| row.get(0),
            )
            .expect("agent");
        let device_id = "00000000-0000-4000-8000-0000000000d1";
        let timestamp = "2026-01-01T00:00:00Z";
        // The device had synced to head 5 at generation 2.
        harness
            .journal
            .connection()
            .execute(
                "UPDATE channels SET generation = 2 WHERE channel_id = ?1",
                rusqlite::params![channel_id],
            )
            .unwrap();
        for seq in 1..=5 {
            harness
                .journal
                .connection()
                .execute(
                    "INSERT INTO events
                     (channel_id, sequence, event_id, kind, actor_agent_id, generation,
                      created_at, payload)
                     VALUES (?1, ?2, ?3, 'session_started', ?4, 2, ?5, '{}')",
                    rusqlite::params![
                        channel_id,
                        seq,
                        Uuid::new_v4().to_string(),
                        agent_id,
                        timestamp
                    ],
                )
                .unwrap();
        }
        harness
            .journal
            .connection()
            .execute(
                "INSERT INTO sync_cursors
                 (channel_id, device_id, last_seq, state, last_error, updated_at)
                 VALUES (?1, ?2, 5, 'idle', NULL, ?3)",
                rusqlite::params![channel_id, device_id, timestamp],
            )
            .unwrap();
        harness
            .journal
            .connection()
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, sender_agent_id, kind, subject,
                  body, created_at)
                 VALUES (?1, ?2, ?2, ?3, 'status', 'kept', 'local history', ?4)",
                rusqlite::params![
                    channel_id,
                    "00000000-0000-4000-8000-0000000000e9",
                    agent_id,
                    timestamp
                ],
            )
            .unwrap();
        for (operation_id, message_id, state) in [
            (
                "00000000-0000-4000-8000-0000000000f1",
                "00000000-0000-4000-8000-0000000000e1",
                "queued",
            ),
            (
                "00000000-0000-4000-8000-0000000000f2",
                "00000000-0000-4000-8000-0000000000e2",
                "uncertain",
            ),
        ] {
            harness
                .journal
                .connection()
                .execute(
                    "INSERT INTO outbox
                     (channel_id, sender_agent_id, operation_id, message_id, generation,
                      digest, staged_files, state, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, 2, 'digest', '[]', ?5, ?6, ?6)",
                    rusqlite::params![
                        channel_id,
                        agent_id,
                        operation_id,
                        message_id,
                        state,
                        timestamp
                    ],
                )
                .unwrap();
        }
        harness
            .journal
            .connection()
            .execute(
                "INSERT INTO held_drafts
                 (channel_id, sender_agent_id, operation_id, message_id, generation,
                  digest, payload, reason, held_at)
                 VALUES (?1, ?2, ?3, ?4, 2, 'digest', '{}', 'stale_generation', ?5)",
                rusqlite::params![
                    channel_id,
                    agent_id,
                    "00000000-0000-4000-8000-0000000000f3",
                    "00000000-0000-4000-8000-0000000000e3",
                    timestamp
                ],
            )
            .unwrap();

        // The restored server is at head 3, generation 1.
        let regression = crate::workers::RemotePage {
            status: 200,
            body: json!({
                "events": [],
                "next_after_seq": 3,
                "head_seq": 3,
                "generation": 1,
                "visible_from_seq": 1,
                "has_more": false
            })
            .to_string(),
            retry_after: None,
        };
        apply_events_page(
            &mut harness.journal,
            &mut harness.sync_runtime,
            &mut harness.coordination,
            &channel_id,
            device_id,
            &regression,
            timestamp,
            false,
            None,
        )
        .expect("regression page");
        let quarantined: i64 = harness
            .journal
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM sync_quarantine WHERE channel_id = ?1",
                rusqlite::params![channel_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(quarantined, 3, "queued, uncertain and held rows are moved");
        let outbox: i64 = harness
            .journal
            .connection()
            .query_row("SELECT COUNT(*) FROM outbox", [], |row| row.get(0))
            .unwrap();
        let held: i64 = harness
            .journal
            .connection()
            .query_row("SELECT COUNT(*) FROM held_drafts", [], |row| row.get(0))
            .unwrap();
        assert_eq!((outbox, held), (0, 0));
        let events: i64 = harness
            .journal
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM events WHERE channel_id = ?1",
                rusqlite::params![channel_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(events, 3, "events above the restored head are deleted");
        let (last_seq, state): (i64, String) = harness
            .journal
            .connection()
            .query_row(
                "SELECT last_seq, state FROM sync_cursors
                 WHERE channel_id = ?1 AND device_id = ?2",
                rusqlite::params![channel_id, device_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(last_seq, 0);
        assert_eq!(state, "snapshot");
        assert!(
            harness.sync_runtime.more.contains(&channel_id),
            "the snapshot rebuild is scheduled"
        );
        let generation: i64 = harness
            .journal
            .connection()
            .query_row(
                "SELECT generation FROM channels WHERE channel_id = ?1",
                rusqlite::params![channel_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(generation, 1, "the restored generation is adopted");

        // The restored server appends a new message at sequence 4, a number
        // this device had already passed. The snapshot rebuild delivers it once.
        let new_message_id = "00000000-0000-4000-8000-000000000104";
        let peer_id = "00000000-0000-4000-8000-0000000000b1";
        let snapshot = crate::workers::RemotePage {
            status: 200,
            body: json!({
                "channel_id": channel_id,
                "phase": "open",
                "generation": 1,
                "snapshot_head": 4,
                "visible_from_seq": 1,
                "messages": [{
                    "seq": 4,
                    "message_id": new_message_id,
                    "thread_id": new_message_id,
                    "parent_id": null,
                    "sender_agent_id": peer_id,
                    "recipient_agent_id": null,
                    "sender": "builder",
                    "recipient": null,
                    "kind": "status",
                    "requires_response": false,
                    "subject": "after restore",
                    "body": "delivered once",
                    "created_at": timestamp,
                    "attribution": {
                        "account_id": "unknown",
                        "device_id": "unknown",
                        "agent_id": peer_id,
                        "agent": "builder",
                        "username": "unknown",
                        "hostname": "unknown",
                        "session_id": "unknown"
                    }
                }],
                "next_after_seq": 4,
                "has_more": false
            })
            .to_string(),
            retry_after: None,
        };
        apply_snapshot_page(
            &mut harness.journal,
            &mut harness.sync_runtime,
            &mut harness.coordination,
            &channel_id,
            device_id,
            &snapshot,
            timestamp,
        )
        .expect("snapshot rebuild");
        // A later empty events page at the same head is a duplicate, not a
        // second delivery.
        let tail = crate::workers::RemotePage {
            status: 200,
            body: json!({
                "events": [],
                "next_after_seq": 4,
                "head_seq": 4,
                "generation": 1,
                "visible_from_seq": 1,
                "has_more": false
            })
            .to_string(),
            retry_after: None,
        };
        apply_events_page(
            &mut harness.journal,
            &mut harness.sync_runtime,
            &mut harness.coordination,
            &channel_id,
            device_id,
            &tail,
            timestamp,
            false,
            None,
        )
        .expect("tail");
        let delivered: i64 = harness
            .journal
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE message_id = ?1",
                rusqlite::params![new_message_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(delivered, 1, "the reused sequence is delivered once");
        let kept: i64 = harness
            .journal
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE message_id = ?1",
                rusqlite::params!["00000000-0000-4000-8000-0000000000e9"],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(kept, 1, "local accepted messages are kept");
        let cursor: (i64, String) = harness
            .journal
            .connection()
            .query_row(
                "SELECT last_seq, state FROM sync_cursors
                 WHERE channel_id = ?1 AND device_id = ?2",
                rusqlite::params![channel_id, device_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(cursor, (4, "idle".to_owned()));
    }

    #[test]
    fn operator_lifecycle_commands_refuse_an_agent_session() {
        let mut harness = Harness::new();
        for command in [
            "channel_detach",
            "channel_reattach",
            "channel_account_leave",
            "channel_purge",
            "channel_purge_approve",
        ] {
            let response = harness.dispatch(&json!({
                "version": PROTOCOL_VERSION,
                "request_id": Uuid::new_v4().to_string(),
                "command": command,
                "session": "not-a-capability",
                "profile": "eng",
                "channel": "remote",
            }));
            assert_eq!(
                response.error.as_ref().map(|error| error.code),
                Some("operator_forbidden"),
                "{command}: {response:?}"
            );
        }
    }

    #[test]
    fn purge_commands_refuse_a_local_channel_without_writing() {
        let mut harness = Harness::new();
        let profile_id = Uuid::new_v4().to_string();
        let channel_id = Uuid::new_v4().to_string();
        harness
            .journal
            .connection()
            .execute(
                "INSERT INTO profiles
                 (profile_id, name, origin, account_id, device_id, desired_state,
                  observed_state, created_at, updated_at)
                 VALUES (?1, 'eng', 'https://comms.example.test', 'account-synthetic',
                         '00000000-0000-4000-8000-0000000000d1', 'signed_in', 'connected',
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                rusqlite::params![&profile_id],
            )
            .expect("profile");
        harness
            .journal
            .connection()
            .execute(
                "INSERT INTO channels
                 (channel_id, generation, name, desired_state, observed_state,
                  policy_revision, created_at, updated_at)
                 VALUES (?1, 1, 'local', 'running', 'running', 0,
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                rusqlite::params![&channel_id],
            )
            .expect("local channel");
        for (command, extra) in [
            (
                "channel_purge",
                json!({"ticket": Uuid::new_v4().to_string(),
                       "confirm": "PURGE local 00000000"}),
            ),
            (
                "channel_purge_approve",
                json!({"ticket": Uuid::new_v4().to_string()}),
            ),
        ] {
            let mut body = json!({
                "version": PROTOCOL_VERSION,
                "request_id": Uuid::new_v4().to_string(),
                "command": command,
                "profile": "eng",
                "channel": "local",
            });
            if let (Some(target), Some(extra)) = (body.as_object_mut(), extra.as_object()) {
                for (key, value) in extra {
                    target.insert(key.clone(), value.clone());
                }
            }
            let response = harness.dispatch(&body);
            assert_eq!(
                response.error.as_ref().map(|error| error.code),
                Some("unsupported"),
                "{command}: {response:?}"
            );
        }
        let outbox: i64 = harness
            .journal
            .connection()
            .query_row("SELECT count(*) FROM outbox", [], |row| row.get(0))
            .expect("outbox count");
        assert_eq!(outbox, 0, "a refused purge writes no queue row");
    }

    #[test]
    fn a_purged_channel_is_refused_locally_before_any_remote_call() {
        let mut harness = Harness::new();
        let profile_id = Uuid::new_v4().to_string();
        crate::profiles::upsert_signed_in(
            harness.journal.connection_mut(),
            &NewProfile {
                profile_id: &profile_id,
                name: "eng",
                origin: "https://comms.example.test",
                organisation_id: Some("org-synthetic"),
                organisation_name: Some("Synthetic"),
                subject: Some("subject-synthetic"),
                account_id: "account-synthetic",
                device_id: "00000000-0000-4000-8000-0000000000d1",
                credential_ref: "synthetic",
                now: SystemTime::UNIX_EPOCH + Duration::from_secs(1_000),
            },
        )
        .expect("profile");
        let channel_id = bindings::adopt_remote_channel(
            harness.journal.connection_mut(),
            &profile_id,
            "00000000-0000-4000-8000-0000000000c1",
            "remote",
            1,
            1,
            Some(("00000000-0000-4000-8000-0000000000a2", "alpha")),
        )
        .expect("remote channel");
        harness
            .journal
            .connection()
            .execute(
                "UPDATE channels SET observed_state = 'purged', desired_state = 'stopped'
                 WHERE channel_id = ?1",
                rusqlite::params![&channel_id],
            )
            .expect("purged");
        for (command, extra) in [
            ("channel_status", json!({})),
            ("channel_lifecycle_preview", json!({"action": "archive"})),
            (
                "channel_purge",
                json!({"ticket": Uuid::new_v4().to_string(),
                       "confirm": "PURGE remote 00000000"}),
            ),
            (
                "channel_purge_approve",
                json!({"ticket": Uuid::new_v4().to_string()}),
            ),
        ] {
            let mut body = json!({
                "version": PROTOCOL_VERSION,
                "request_id": Uuid::new_v4().to_string(),
                "command": command,
                "profile": "eng",
                "channel": "remote",
            });
            if let (Some(target), Some(extra)) = (body.as_object_mut(), extra.as_object()) {
                for (key, value) in extra {
                    target.insert(key.clone(), value.clone());
                }
            }
            let response = harness.dispatch(&body);
            assert_eq!(
                response.error.as_ref().map(|error| error.code),
                Some("channel_purged"),
                "{command}: {response:?}"
            );
        }
    }

    #[test]
    fn operator_coordination_on_a_local_channel_is_unsupported_and_writes_nothing() {
        let mut harness = Harness::new();
        let profile_id = Uuid::new_v4().to_string();
        let channel_id = Uuid::new_v4().to_string();
        harness
            .journal
            .connection()
            .execute(
                "INSERT INTO profiles
                 (profile_id, name, origin, account_id, device_id, desired_state,
                  observed_state, created_at, updated_at)
                 VALUES (?1, 'eng', 'https://comms.example.test', 'account-synthetic',
                         '00000000-0000-4000-8000-0000000000d1', 'signed_in', 'connected',
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                rusqlite::params![&profile_id],
            )
            .expect("profile");
        harness
            .journal
            .connection()
            .execute(
                "INSERT INTO channels
                 (channel_id, generation, name, desired_state, observed_state,
                  policy_revision, created_at, updated_at)
                 VALUES (?1, 1, 'local', 'running', 'running', 0,
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                rusqlite::params![&channel_id],
            )
            .expect("local channel");
        let before: i64 = harness
            .journal
            .connection()
            .query_row("SELECT count(*) FROM channels", [], |row| row.get(0))
            .expect("count");
        let response = harness.dispatch(&json!({
            "version": PROTOCOL_VERSION,
            "request_id": Uuid::new_v4().to_string(),
            "command": "coordination",
            "profile": "eng",
            "channel": "local",
        }));
        assert_eq!(
            response.error.as_ref().map(|error| error.code),
            Some("unsupported"),
            "{response:?}"
        );
        let after: i64 = harness
            .journal
            .connection()
            .query_row("SELECT count(*) FROM channels", [], |row| row.get(0))
            .expect("count");
        assert_eq!(before, after, "a refused read writes nothing");
    }

    #[test]
    fn an_operator_transition_preview_refuses_the_override_action() {
        let mut harness = Harness::new();
        let response = harness.dispatch(&json!({
            "version": PROTOCOL_VERSION,
            "request_id": Uuid::new_v4().to_string(),
            "command": "transition_preview",
            "profile": "eng",
            "channel": "remote",
            "action": "override",
        }));
        assert_eq!(
            response.error.as_ref().map(|error| error.code),
            Some("operator_forbidden"),
            "{response:?}"
        );
    }
    #[test]
    fn local_preview_then_apply_is_a_content_free_synchronous_trim() {
        let mut harness = Harness::new();
        let profile_id = Uuid::new_v4().to_string();
        let channel_id = Uuid::new_v4().to_string();
        let agent_id = Uuid::new_v4().to_string();
        let message_id = Uuid::new_v4().to_string();
        let now = "2020-01-01T00:00:00Z";
        {
            let connection = harness.journal.connection_mut();
            connection
                .execute(
                    "INSERT INTO profiles
                     (profile_id, name, origin, account_id, device_id, desired_state,
                      observed_state, created_at, updated_at)
                     VALUES (?1, 'pilot', 'https://example.test', 'account', 'device',
                             'signed_in', 'connected', ?2, ?2)",
                    rusqlite::params![profile_id, now],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO channels
                     (channel_id, generation, name, desired_state, observed_state,
                      created_at, updated_at, profile_id, remote_channel_id)
                     VALUES (?1, 1, 'pilot', 'running', 'connected', ?2, ?2, ?3, ?4)",
                    rusqlite::params![channel_id, now, profile_id, "remote-channel"],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO agents (agent_id, display_name, created_at)
                     VALUES (?1, 'infra', ?2)",
                    rusqlite::params![agent_id, now],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO memberships
                     (channel_id, agent_id, display_name, joined_at, origin)
                     VALUES (?1, ?2, 'infra', ?3, 'remote_self')",
                    rusqlite::params![channel_id, agent_id, now],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO events
                     (channel_id, sequence, event_id, kind, actor_agent_id, generation,
                      created_at, payload)
                     VALUES (?1, 1, ?2, 'message_published', ?3, 1, ?4, ?5)",
                    rusqlite::params![
                        channel_id,
                        Uuid::new_v4().to_string(),
                        agent_id,
                        now,
                        serde_json::json!({"message_id": message_id}).to_string()
                    ],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO messages
                     (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                      kind, requires_response, subject, body, created_at)
                     VALUES (?1, ?2, ?2, NULL, ?3, 'status', 0, 'subject', 'body', ?4)",
                    rusqlite::params![channel_id, message_id, agent_id, now],
                )
                .unwrap();
            let cache = harness
                .state
                .path()
                .join("cache")
                .join("attachments")
                .join(&channel_id)
                .join(&message_id)
                .join("1");
            std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
            std::fs::write(&cache, b"cached").unwrap();
            connection
                .execute(
                    "INSERT INTO message_attachments
                     (channel_id, message_id, attachment_index, origin, name, size_bytes,
                      sha256, blob_id, cache_path, verification_state, created_at)
                     VALUES (?1, ?2, 1, 'remote', 'evidence.bin', 100, ?3, ?4, ?5,
                             'verified', ?6)",
                    rusqlite::params![
                        channel_id,
                        message_id,
                        "a".repeat(64),
                        Uuid::new_v4().to_string(),
                        cache.to_string_lossy(),
                        now
                    ],
                )
                .unwrap();
        }
        let preview = harness.dispatch(&json!({
            "version": PROTOCOL_VERSION,
            "request_id": Uuid::new_v4().to_string(),
            "command": "history_preview",
            "channel": "pilot",
            "scope": "local",
            "before": "2030-01-01T00:00:00Z",
        }));
        assert!(preview.error.is_none(), "{preview:?}");
        let preview_data = preview.data.as_ref().expect("preview data");
        let preview_id = preview_data["preview_id"]
            .as_str()
            .expect("preview id")
            .to_owned();
        let applied = harness.dispatch(&json!({
            "version": PROTOCOL_VERSION,
            "request_id": Uuid::new_v4().to_string(),
            "command": "history_apply",
            "preview_id": preview_id,
        }));
        assert!(applied.error.is_none(), "{applied:?}");
        let applied_data = applied.data.as_ref().expect("apply data");
        let counts = &applied_data["counts"];
        assert_eq!(counts["threads"].as_i64(), Some(1));
        assert_eq!(counts["messages"].as_i64(), Some(1));
        assert_eq!(counts["attachments"].as_i64(), Some(1));
        assert_eq!(counts["files"].as_i64(), Some(1));
        assert_eq!(counts["bytes"].as_u64(), Some(100));
        assert_eq!(applied_data["state"].as_str(), Some("completed"));
        assert_eq!(applied_data["cache_bytes_remaining"].as_u64(), Some(0));
        let connection = harness.journal.connection();
        let (body, subject, evicted): (String, String, Option<String>) = connection
            .query_row(
                "SELECT body, subject, evicted_at FROM messages WHERE message_id = ?1",
                rusqlite::params![message_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(body, "");
        assert_eq!(subject, "");
        assert!(evicted.is_some());
        let attachments: i64 = connection
            .query_row(
                "SELECT count(*) FROM message_attachments WHERE channel_id = ?1",
                rusqlite::params![channel_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(attachments, 0);
        // The same ticket is consumed.
        let again = harness.dispatch(&json!({
            "version": PROTOCOL_VERSION,
            "request_id": Uuid::new_v4().to_string(),
            "command": "history_apply",
            "preview_id": preview_id,
        }));
        assert!(again.error.is_some());
        assert_eq!(
            again.error.as_ref().map(|error| error.code),
            Some("stale_preview")
        );
    }

    #[test]
    fn a_due_local_policy_runs_one_scheduled_trim_and_records_it() {
        let mut harness = Harness::new();
        let state_path = harness.state.path().to_path_buf();
        let _capability = harness.remote_capability(&state_path);
        let channel_id: String = harness
            .journal
            .connection()
            .query_row(
                "SELECT channel_id FROM channels WHERE name = 'remote'",
                [],
                |row| row.get(0),
            )
            .expect("channel");
        let agent_id: String = harness
            .journal
            .connection()
            .query_row(
                "SELECT agent_id FROM memberships WHERE channel_id = ?1 LIMIT 1",
                rusqlite::params![channel_id],
                |row| row.get(0),
            )
            .expect("agent");
        let message_id = Uuid::new_v4().to_string();
        {
            let connection = harness.journal.connection();
            connection
                .execute(
                    "INSERT INTO events
                     (channel_id, sequence, event_id, kind, actor_agent_id, generation,
                      created_at, payload)
                     VALUES (?1, 1, ?2, 'message_published', ?3, 1,
                             '2020-01-01T00:00:00Z', ?4)",
                    rusqlite::params![
                        channel_id,
                        Uuid::new_v4().to_string(),
                        agent_id,
                        json!({"message_id": message_id}).to_string()
                    ],
                )
                .expect("event");
            connection
                .execute(
                    "INSERT INTO messages
                     (channel_id, message_id, thread_id, sender_agent_id, kind, subject,
                      body, created_at)
                     VALUES (?1, ?2, ?2, ?3, 'status', 'kept', 'synthetic body',
                             '2020-01-01T00:00:00Z')",
                    rusqlite::params![channel_id, message_id, agent_id],
                )
                .expect("message");
            crate::retention::local_policy_set(
                connection,
                &channel_id,
                true,
                86_400,
                3_600,
                100,
                536_870_912,
                SystemTime::now(),
            )
            .expect("enable");
            connection
                .execute(
                    "UPDATE retention_policies SET next_due_at = '2020-01-01T00:00:00Z'
                     WHERE channel_id = ?1",
                    rusqlite::params![channel_id],
                )
                .expect("due slot");
        }
        run_local_policy_due_at(
            &mut harness.journal,
            harness.files.as_ref(),
            SystemTime::now(),
        )
        .expect("policy run");

        let connection = harness.journal.connection();
        let (body, evicted): (String, Option<String>) = connection
            .query_row(
                "SELECT body, evicted_at FROM messages WHERE message_id = ?1",
                rusqlite::params![message_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("message");
        assert_eq!(body, "");
        assert!(
            evicted.is_some(),
            "the scheduled local trim evicted content"
        );
        let (trim_id, trigger, state): (String, String, String) = connection
            .query_row(
                "SELECT trim_id, trigger, state FROM local_trims
                 WHERE channel_id = ?1 ORDER BY created_at DESC LIMIT 1",
                rusqlite::params![channel_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("local trim");
        assert_eq!(trigger, "schedule");
        assert_eq!(state, "completed");
        let (last, pause, last_trim, report): (
            Option<String>,
            Option<String>,
            Option<String>,
            String,
        ) = connection
            .query_row(
                "SELECT last_outcome, pause_reason, last_trim_id, last_report_json
                     FROM retention_policies WHERE channel_id = ?1",
                rusqlite::params![channel_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("policy");
        assert_eq!(last.as_deref(), Some("completed"));
        assert_eq!(pause, None);
        assert_eq!(last_trim.as_deref(), Some(trim_id.as_str()));
        assert!(
            report.contains("\"threads\":1"),
            "the policy report carries the trim result: {report}"
        );
        let audits: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM retention_policy_audit
                 WHERE channel_id = ?1 AND action = 'policy_run'",
                rusqlite::params![channel_id],
                |row| row.get(0),
            )
            .expect("audit");
        assert_eq!(audits, 1);
    }
}
