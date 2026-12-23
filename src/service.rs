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
use crate::file_io::{CopyResult, FileFailure, FileOps, FilePool, RealFs, SourceInfo};
use crate::ipc::{self, Connection, JOURNAL_FILE, PROTOCOL_VERSION, REQUEST_LIMIT, RESPONSE_LIMIT};
use crate::journal::Journal;
use crate::lifecycle::{Lifecycle, LifecycleError, Preferences};
use crate::messages;
use crate::profiles::{self, ProfileRow, ProfileRuntime, RuntimeProfile};
use crate::session::{self, Grant, Sessions};
use crate::snapshot;
use crate::spool::{self, Spool};
use crate::supervisor::{self, SupervisorError};
use crate::sync::{self, SyncRuntime};
use crate::workers::{
    PublishRequest, QueueOutcome, QueueReconcileEntry, ReconcileOutcome, ReplayOutcome,
    SESSION_HEARTBEAT, WORKER_POLL, WORKER_RESULT_TIMEOUT, WorkerEvent, WorkerFailure,
    WorkerIdentity, WorkerOutcome, WorkerRegistry, WorkerReport, WorkerRequest, WorkerStatus,
};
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
    let files = FilePool::start(
        crate::file_io::FILE_THREADS,
        crate::file_io::FILE_QUEUE,
        tuning.files.clone(),
    )?;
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
    let mut profiles =
        ProfileRuntime::restore(journal.connection_mut(), store.as_ref(), SystemTime::now())
            .map_err(|error| {
                ServiceError::Protocol(format!("profile restore failed: {}", error.code()))
            })?;
    let (event_tx, event_rx) = mpsc::channel::<WorkerEvent>();
    let mut workers = WorkerRegistry::new(store.clone(), auth_http, remote, stream, event_tx);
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
    // Expire consented rows that passed their deadline before any replay, then
    // reconcile queued and uncertain rows once the ready line is out. This is
    // bounded per profile and never delays startup.
    let _ = messages::expire_queued(journal.connection());
    if let Ok(profiles_with_queue) = messages::profiles_with_queue(journal.connection()) {
        sync_runtime.reconcile_due.extend(profiles_with_queue);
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
    );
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
) -> Result<(), ServiceError> {
    let mut last_heartbeat = Instant::now();
    let mut pending_attachments: Vec<PendingAttach> = Vec::new();
    loop {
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
                );
                if let Some(mut connection) = entry.connection {
                    let _ = connection.send(limit_response(envelope).to_string().as_bytes());
                    let _ = connection.flush();
                }
            } else if Instant::now() >= pending[index].deadline {
                let entry = pending.remove(index);
                if let DeferredKind::Sync { channel_id, .. } = &entry.deferred.kind {
                    // A timed-out catch-up job releases the single-flight slot;
                    // the next tick retries from the persisted cursor.
                    sync_runtime.finish(channel_id);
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

pub fn channel_list() -> Result<Value, ServiceError> {
    request_with("channel_list", json!({}), false)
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

pub fn inbox(session: &str) -> Result<Value, ServiceError> {
    request_with("inbox", json!({"session": session}), false)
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
        "channel_create_remote"
        | "channel_join_preview"
        | "channel_join"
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
    },
    Receipt {
        channel_id: String,
        agent_id: String,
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
                            context_with_session(&self.context, &self.grant),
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

enum DispatchResult {
    Reply(Envelope, bool),
    Deferred(Box<DeferredRemote>),
    /// A local attachment send: the file pool copies while the accept loop
    /// keeps answering other requests.
    DeferredAttach(Box<PendingAttach>),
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
            failure(
                request_id,
                ErrorBody::new(
                    "unsupported_protocol",
                    false,
                    "Only protocol version 1 is supported.",
                ),
            ),
            false,
        );
    }

    let command = match value.get("command").and_then(Value::as_str) {
        Some(command) => command,
        None => return DispatchResult::Reply(failure(request_id, invalid_request()), false),
    };

    let agent_command = matches!(
        command,
        "context" | "send" | "reply" | "resolve" | "inbox" | "thread" | "receipt"
    );
    if !agent_command && value.get("session").is_some() {
        return DispatchResult::Reply(failure(request_id, ErrorBody::operator_forbidden()), false);
    }
    let session_token = value
        .get("session")
        .and_then(Value::as_str)
        .map(str::to_owned);
    if agent_command && session_token.is_none() {
        return DispatchResult::Reply(failure(request_id, ErrorBody::session_required()), false);
    }
    let session_token = session_token.unwrap_or_default();

    if let Some(result) = remote_command(command, value, &request_id, journal, profiles, workers) {
        return result;
    }

    let mut pending_result: Option<DispatchResult> = None;
    let (envelope, stop) = match command {
        "queue_list" => {
            let result = (|| {
                reject_fields(
                    value,
                    &["version", "request_id", "command", "channel", "profile"],
                )?;
                let channel = optional_text(value, "channel", 32)?;
                if let Some(channel) = &channel
                    && !crate::names::is_valid_short_name(channel)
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
                let changed = sessions.revoke(session_id)?;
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
                let mut snapshot = snapshot::snapshot(journal.connection(), profiles, &state)?;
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
                    if let Some(channel_id) = data.get("channel_id").and_then(Value::as_str)
                        && let Some(deferred) =
                            session_background(journal, profiles, workers, channel_id, false)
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
                let channel = optional_text(value, "channel", 32)?;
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
                let channel = optional_text(value, "channel", 32)?;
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
                // uncertain rows after expiring overdue consented work.
                let _ = messages::expire_queued(journal.connection());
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
                Ok(context_with_session(&context, &grant))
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
                if profile_id.is_some() && !paths.is_empty() {
                    return Err(attachments::unsupported_remote());
                }
                Ok((context, grant, fields, profile_id, paths, names))
            })();
            match parsed {
                Err(error) => {
                    pending_result = Some(DispatchResult::Reply(failure(request_id, error), false));
                    (success(domain::request_id(), Value::Null), false)
                }
                Ok((context, grant, fields, None, paths, names)) if !paths.is_empty() => {
                    pending_result = Some(start_attachment(
                        request_id,
                        context,
                        grant,
                        AttachCommand::Send,
                        fields,
                        paths,
                        names,
                        files,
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
                                context_with_session(&context, &grant),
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
                if profile_id.is_some() && !paths.is_empty() {
                    return Err(attachments::unsupported_remote());
                }
                Ok((context, grant, fields, profile_id, paths, names))
            })();
            match parsed {
                Err(error) => {
                    pending_result = Some(DispatchResult::Reply(failure(request_id, error), false));
                    (success(domain::request_id(), Value::Null), false)
                }
                Ok((context, grant, fields, None, paths, names)) if !paths.is_empty() => {
                    pending_result = Some(start_attachment(
                        request_id,
                        context,
                        grant,
                        AttachCommand::Reply,
                        fields,
                        paths,
                        names,
                        files,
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
                                context_with_session(&context, &grant),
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
                    match messages::resolve(
                        journal.connection_mut(),
                        &context,
                        &message_attribution(&grant),
                        &fields,
                    ) {
                        Ok(data) => (
                            Envelope::success(
                                request_id,
                                context_with_session(&context, &grant),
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
                        match messages::resolve_remote(journal.connection_mut(), &context, &fields)
                        {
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
        "inbox" => {
            let result = (|| {
                reject_fields(value, &["version", "request_id", "command", "session"])?;
                let (context, grant) =
                    authorize_session(sessions, &session_token, journal, "inbox")?;
                // F-024 ingest stores remote messages in the local journal, so
                // the inbox is readable even while the profile is offline.
                let data = messages::inbox(journal.connection(), &context)?;
                Ok((context_with_session(&context, &grant), data))
            })();
            context_command(request_id, result)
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
                Ok((context_with_session(&context, &grant), data))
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
                Ok((context, grant, operation_id, _, _)) => {
                    match messages::receipt(journal.connection(), &context, &operation_id) {
                        Ok(data) => (
                            Envelope::success(
                                request_id,
                                context_with_session(&context, &grant),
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
    match pending_result {
        Some(result) => result,
        None => DispatchResult::Reply(envelope, stop),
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
) -> Option<DispatchResult> {
    match command {
        "channel_create_remote" => Some(channel_create_remote_command(
            value, request_id, journal, profiles, workers,
        )),
        "channel_join_preview" => Some(channel_join_preview_command(
            value, request_id, journal, profiles, workers,
        )),
        "channel_join" => Some(channel_join_command(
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
    ) {
        DispatchResult::Reply(envelope, stop) => (envelope, stop),
        DispatchResult::Deferred(deferred) => {
            let mut deferred = *deferred;
            let deadline = Instant::now() + WORKER_RESULT_TIMEOUT;
            while !deferred.poll() && Instant::now() < deadline {
                thread::sleep(WORKER_POLL);
            }
            let envelope =
                resolve_deferred(deferred, journal, profiles, workers, store, sync_runtime);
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
        DispatchResult::ReplyThenBackground(envelope, stop, background) => {
            for deferred in background {
                let mut deferred = deferred;
                let deadline = Instant::now() + WORKER_RESULT_TIMEOUT;
                while !deferred.poll() && Instant::now() < deadline {
                    thread::sleep(WORKER_POLL);
                }
                let _ = resolve_deferred(deferred, journal, profiles, workers, store, sync_runtime);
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
}

fn remote_failure_body(failure: &WorkerFailure, class: RemoteFailureClass) -> ErrorBody {
    match failure {
        WorkerFailure::Unavailable => match class {
            RemoteFailureClass::Command => ErrorBody::new(
                "service_unavailable",
                true,
                "The remote service is unreachable; retry when it is available.",
            ),
            RemoteFailureClass::Reconcile => ErrorBody::remote_unavailable(),
        },
        WorkerFailure::ReauthRequired | WorkerFailure::MissingSecret => {
            ErrorBody::reauth_required()
        }
        WorkerFailure::GrantRevoked => ErrorBody::grant_revoked(),
        WorkerFailure::Locked => credential_store_unavailable(),
        WorkerFailure::Remote(code) => ErrorBody::invite_error(code),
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
fn resolve_deferred(
    mut deferred: DeferredRemote,
    journal: &mut Journal,
    profiles: &mut ProfileRuntime,
    workers: &mut WorkerRegistry,
    store: &dyn CredentialStore,
    sync_runtime: &mut SyncRuntime,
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
                        match messages::queue_entry(journal.connection(), &operation_id) {
                            Ok(Some(entry)) => {
                                if let Err(error) =
                                    messages::hold_draft(journal.connection_mut(), &entry, reason)
                                {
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
                    if let Err(error) = messages::resubmit_commit(
                        journal.connection_mut(),
                        &source,
                        &new_operation_id,
                    ) {
                        return failure(request_id, error);
                    }
                    sync_runtime.reconcile_due.insert(source.profile_id.clone());
                    success(
                        request_id,
                        json!({
                            "operation_id": new_operation_id,
                            "message_id": source.message_id,
                            "state": "queued",
                            "replayed": false,
                        }),
                    )
                }
                WorkerOutcome::Failed(worker_failure) => {
                    if let Some((reason, _)) = crate::workers::held_reason(&worker_failure) {
                        if !source.held {
                            match messages::queue_entry(journal.connection(), &source.operation_id)
                            {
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
                    &channel_id,
                    &device_id,
                    &page,
                    &last_sync,
                ),
                WorkerOutcome::SnapshotPage {
                    channel_id: _remote_channel_id,
                    page,
                } => apply_snapshot_page(
                    journal,
                    sync_runtime,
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
        // consented rows whose deadline passed while the profile was away.
        let _ = messages::expire_queued(journal.connection());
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
        Ok(data) => Envelope::success(request_id, context_with_session(context, grant), data),
        Err(error) => failure(request_id, error),
    }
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

/// Submit a background start or end of the profile's server agent session.
/// The local `channel start|stop` answer is never delayed by this job.
fn session_background(
    journal: &Journal,
    profiles: &ProfileRuntime,
    workers: &mut WorkerRegistry,
    channel_id: &str,
    start: bool,
) -> Option<DeferredRemote> {
    let (profile_id, remote_channel_id, agent_id) =
        bindings::remote_session_target(journal.connection(), channel_id).ok()??;
    let row = profiles::find_by_id(journal.connection(), &profile_id).ok()??;
    if row.desired_state != profiles::SIGNED_IN {
        return None;
    }
    if let Some(entry) = profiles.by_id(&profile_id)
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
            channel_id: remote_channel_id,
            agent_id,
        }
    } else {
        WorkerRequest::EndSession {
            channel_id: remote_channel_id,
        }
    };
    let receiver = workers.submit(&profile_id, request)?;
    Some(DeferredRemote {
        request_id: domain::request_id(),
        kind: DeferredKind::Session,
        replies: vec![PendingReply {
            profile_id,
            receiver,
            report: None,
        }],
    })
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

/// Apply one raw events page on the journal thread. The worker owns the
/// network call; the cursor, event, message and inbox row commit here.
fn apply_events_page(
    journal: &mut Journal,
    sync_runtime: &mut SyncRuntime,
    channel_id: &str,
    device_id: &str,
    page: &crate::workers::RemotePage,
    last_sync: &str,
) -> Result<(), ErrorBody> {
    let value: Value = serde_json::from_str(&page.body).map_err(|_| invalid_remote_response())?;
    match page.status {
        200 => {
            let parsed = sync::parse_events_page(&value)?;
            sync_runtime.record_head(channel_id, parsed.head_seq, last_sync.to_owned());
            sync_runtime.clear_refusal(channel_id);
            match sync::ingest_events(journal.connection_mut(), channel_id, device_id, &parsed)? {
                sync::IngestResult::Advanced { has_more } => {
                    sync_runtime.clear_gap(channel_id);
                    if has_more {
                        sync_runtime.continue_with(channel_id);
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
    channel_id: &str,
    device_id: &str,
    page: &crate::workers::RemotePage,
    last_sync: &str,
) -> Result<(), ErrorBody> {
    let value: Value = serde_json::from_str(&page.body).map_err(|_| invalid_remote_response())?;
    match page.status {
        200 => {
            let parsed = sync::parse_snapshot_page(&value)?;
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
            WorkerEvent::Hint { profile_id, hint } => sync_runtime.note_hint(
                &profile_id,
                &hint.channel_id,
                hint.head_seq,
                hint.generation,
            ),
            WorkerEvent::Ready {
                profile_id,
                channels,
            } => {
                let channels: Vec<(String, i64)> = channels
                    .into_iter()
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
fn queue_request(entry: messages::QueueEntry) -> QueueReconcileEntry {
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
                let mut prepared_entry = queue_request(entry);
                prepared_entry.replay = None;
                prepared.push(prepared_entry);
            }
            Ok(None) => prepared.push(queue_request(entry)),
            Err(_) => continue,
        }
    }
    prepared
}

/// Submit one reconciliation pass per profile in `reconcile_due`. The due flag
/// is cleared before submission so a failed submit waits for the next trigger
/// instead of spinning. A paused profile is skipped until re-login. Barriers are
/// applied before any worker sees a row.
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
            continue;
        }
        let prepared = prepare_queue_entries(journal, entries);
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
                ..
            } => {
                let Some(entry) = messages::queue_entry(journal.connection(), operation_id)? else {
                    continue;
                };
                messages::hold_draft(journal.connection_mut(), &entry, reason)?;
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

fn context_with_session(context: &bindings::Context, grant: &session::Grant) -> Value {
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
    }
    value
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
#[allow(clippy::too_many_arguments)]
fn start_attachment(
    request_id: String,
    context: bindings::Context,
    grant: Grant,
    command: AttachCommand,
    fields: Map<String, Value>,
    paths: Vec<String>,
    names: Vec<String>,
    files: &FilePool,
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
    }))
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
    use std::sync::atomic::{AtomicUsize, Ordering};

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
        let inbox = messages::inbox(journal.connection(), &remote).expect("inbox");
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
            let _ = resolve_deferred(
                job,
                &mut journal,
                &mut profiles,
                &mut workers,
                store.as_ref(),
                &mut sync_runtime,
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
            let _ = resolve_deferred(
                job,
                &mut journal,
                &mut profiles,
                &mut workers,
                store.as_ref(),
                &mut sync_runtime,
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
        files: FilePool,
        state: tempfile::TempDir,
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
            let workers =
                WorkerRegistry::new(store.clone(), auth_http, remote, Arc::new(NoStream), events);
            let spool_dir = Spool::open(state.path()).expect("spool");
            let files = FilePool::start(2, 8, ops).expect("file pool");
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
        assert_eq!(shown[0]["name"].as_str(), Some("Report.txt"));
        assert_eq!(shown[0]["origin"].as_str(), Some("local"));
        assert_eq!(shown[0]["size_bytes"].as_u64(), Some(2048));
        assert_eq!(shown[0]["sha256"].as_str(), Some(expected_report.as_str()));
        assert_eq!(shown[0]["verification_state"].as_str(), Some("verified"));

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

    #[test]
    fn a_remote_send_with_attachments_is_refused_before_any_spool_write() {
        let workspace = tempfile::tempdir().expect("workspace");
        let mut harness = Harness::new();
        let capability = harness.remote_capability(workspace.path());
        let response = harness.send(&capability, &Uuid::new_v4().to_string(), &["Report.txt"]);
        assert_eq!(
            response.error.as_ref().map(|error| error.code),
            Some("unsupported_remote")
        );
        assert_eq!(
            response.error.as_ref().map(|error| error.retryable),
            Some(false)
        );
        assert_eq!(harness.count("spool_files"), 0);
        assert_eq!(harness.count("messages"), 0);
        assert_eq!(harness.count("outbox"), 0);
        assert!(
            std::fs::read_dir(harness.spool_dir.root())
                .expect("spool")
                .all(|entry| entry.expect("entry").file_name().to_string_lossy() == "tmp")
        );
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
            for command in [
                "channel_create_remote",
                "channel_join_preview",
                "channel_join",
                "channel_list",
                "profile_logout",
                "send",
                "reply",
                "receipt",
                "queue_resubmit",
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
}
