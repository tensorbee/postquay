//! Private self-hosted server (`postquay serve --config PATH`).
//!
//! The server owns a separate SQLite database with ordered per-channel events.
//! One dedicated thread owns the write connection; requests are queued on a
//! bounded channel and readers open separate read-only connections. F-019 adds
//! the auth routes and opaque credentials; F-020 pins an organisation on every
//! credential, bootstraps the configured administrators, and enforces tenant
//! isolation on every tenant route. TLS termination and channel data routes
//! arrive in later stories; no TLS is claimed here.

pub mod account_leave;
pub(crate) mod action_approvals;
mod action_signer;
pub mod agents;
pub mod approvals;
pub mod auth;
pub mod check;
pub mod claims;
pub mod config;
mod content_policy;
pub mod context;
pub mod coordination;
mod coordinator_conversation;
pub mod db;
mod decisions;
pub mod duties;
pub mod error;
pub mod events;
mod fleet;
pub(crate) mod fleet_audit;
mod fleet_cockpit;
pub mod fs;
mod github_bridge;
pub mod http;
pub(crate) mod init;
pub mod invitations;
pub mod lifecycle;
pub mod limiter;
pub mod membership;
pub mod messages;
pub mod migrate;
pub mod people;
mod project_broker;
pub mod purge;
pub mod retention;
pub(crate) mod reviews;
pub mod roster;
pub mod routes;
pub mod sessions;
mod shared_task_retention;
mod shared_task_updates;
pub mod shared_tasks;
pub mod shutdown;
pub mod stream;
pub mod sync;
pub mod tenancy;
pub mod transitions;
pub mod uploads;
pub mod web;
pub mod work;

use crate::domain::{self, Envelope, ErrorBody};
use crate::server::auth::config::AuthConfig;
use crate::server::auth::{AccessTokenReader, DbAccessTokenReader};
use crate::server::db::WriterClient;
use std::collections::HashMap;
use std::future::IntoFuture;
use std::io::Write;
use std::net::SocketAddr;
use std::path::Path;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::SystemTime;
use tokio::sync::Notify;

/// Injected time source. Production uses `SystemClock`; tests use a fixed
/// clock. There is no environment-gated test clock.
pub trait Clock: Send + Sync {
    fn now(&self) -> SystemTime;
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Readiness {
    Starting,
    Ready,
    ShuttingDown,
}

impl Readiness {
    fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::Ready,
            2 => Self::ShuttingDown,
            _ => Self::Starting,
        }
    }
}

/// An ID as the tables keep it. The parser also knows spellings without hyphens,
/// in braces and as a URN, which would fail only when they are stored.
pub(crate) fn is_uuid(value: &str) -> bool {
    value.len() == 36 && uuid::Uuid::parse_str(value).is_ok()
}

/// Runtime authentication dependencies. The clock is shared with server state
/// so credential expiry uses the injected time source.
pub struct AuthRuntime {
    pub config: AuthConfig,
    pub writer: WriterClient,
    pub reader: Arc<dyn AccessTokenReader>,
    pub database: std::path::PathBuf,
    /// Read-only tenant queries (organisation, member, channel and roster
    /// reads) borrow a connection here.
    pub readers: db::Readers,
    /// The lifecycle settings needed by read-only policy estimates.
    pub lifecycle: crate::server::config::LifecycleConfig,
    /// The configured address people use. Without one, the address given at
    /// setup is read from the database; see `AuthRuntime::public_origin`.
    pub public_origin: Option<String>,
}

impl AuthRuntime {
    /// The address used in links. The configuration wins over the one saved at
    /// setup, which another process may have written since this one started.
    pub async fn public_origin(&self) -> Option<String> {
        if self.public_origin.is_some() {
            return self.public_origin.clone();
        }
        self.read(people::public_origin).await.ok().flatten()
    }

    /// Run one read on its own read-only connection off the async threads.
    pub async fn read<T: Send + 'static>(
        &self,
        work: impl FnOnce(&rusqlite::Connection) -> Result<T, error::AuthError> + Send + 'static,
    ) -> Result<T, error::AuthError> {
        let readers = self.readers.clone();
        tokio::task::spawn_blocking(move || {
            let connection = readers.get().map_err(|_| error::AuthError::Internal)?;
            work(&connection)
        })
        .await
        .map_err(|_| error::AuthError::Internal)?
    }

    pub fn lifetimes(&self) -> people::Lifetimes {
        people::Lifetimes {
            access: self.config.access_token_ttl,
            refresh: self.config.refresh_token_ttl,
        }
    }
}

/// Per-channel count of open download streams. It is process state, never
/// persisted. The count is the honest stand-in for OS-level open handles,
/// which a process cannot reliably observe (S7-R2 decision 16).
#[derive(Default)]
pub struct DownloadTracker {
    counts: Mutex<HashMap<String, u64>>,
}

impl DownloadTracker {
    pub fn begin(self: &Arc<Self>, channel_id: &str) -> DownloadGuard {
        if let Ok(mut counts) = self.counts.lock() {
            *counts.entry(channel_id.to_owned()).or_insert(0) += 1;
        }
        DownloadGuard {
            tracker: Arc::clone(self),
            channel_id: channel_id.to_owned(),
        }
    }

    pub fn count(&self, channel_id: &str) -> u64 {
        self.counts
            .lock()
            .ok()
            .and_then(|counts| counts.get(channel_id).copied())
            .unwrap_or(0)
    }
}

pub struct DownloadGuard {
    tracker: Arc<DownloadTracker>,
    channel_id: String,
}

impl Drop for DownloadGuard {
    fn drop(&mut self) {
        if let Ok(mut counts) = self.tracker.counts.lock()
            && let Some(count) = counts.get_mut(&self.channel_id)
        {
            *count = count.saturating_sub(1);
            if *count == 0 {
                counts.remove(&self.channel_id);
            }
        }
    }
}

/// Shared state for the HTTP handlers and the writer.
#[derive(Clone)]
pub struct AppState {
    pub(crate) restore_epoch: uuid::Uuid,
    github_bridge: Arc<[Arc<github_bridge::Source>]>,
    inner: Arc<StateInner>,
}

struct StateInner {
    readiness: AtomicU8,
    writer_up: Arc<AtomicBool>,
    listen: SocketAddr,
    schema_version: i64,
    clock: Arc<dyn Clock>,
    auth: RwLock<Option<Arc<AuthRuntime>>>,
    /// Bounded, content-free change hints shared by the writer and every
    /// WebSocket subscriber. It is process state and is never persisted.
    stream: Arc<stream::StreamHub>,
    /// One mutex per upload serialises the stage file work for that upload
    /// (S5-R1); two chunks at one offset can never interleave.
    upload_locks: Arc<uploads::UploadLocks>,
    /// Open download streams per channel for the purge drain and report.
    downloads: Arc<DownloadTracker>,
    /// Wakes the purge worker after a request or at startup.
    purge_notify: Arc<Notify>,
    /// Wakes the trim worker after a committed trim request or at startup.
    trim_notify: Arc<Notify>,
    /// Wrong codes and keys per source address.
    limiter: limiter::Limiter,
    sign_in_starts: limiter::Limiter,
    instruction_key: ring::hmac::Key,
    /// Checks passwords, a few at a time.
    passwords: web::passwords::Gate,
    /// Present only while the server waits to be set up in a browser.
    setup: Mutex<Option<web::SetupCode>>,
    /// Bulk upload refusal threshold as a percentage of disk used (default 85).
    disk_refuse_percent: std::sync::atomic::AtomicU64,
}

impl AppState {
    pub fn new(listen: SocketAddr, schema_version: i64, clock: Arc<dyn Clock>) -> Self {
        Self {
            restore_epoch: uuid::Uuid::nil(),
            github_bridge: Arc::from([]),
            inner: Arc::new(StateInner {
                readiness: AtomicU8::new(Readiness::Starting as u8),
                writer_up: Arc::new(AtomicBool::new(false)),
                listen,
                schema_version,
                clock,
                auth: RwLock::new(None),
                stream: Arc::new(stream::StreamHub::new()),
                upload_locks: Arc::new(uploads::UploadLocks::new()),
                downloads: Arc::new(DownloadTracker::default()),
                purge_notify: Arc::new(Notify::new()),
                trim_notify: Arc::new(Notify::new()),
                limiter: limiter::Limiter::default(),
                sign_in_starts: limiter::Limiter::starts(),
                instruction_key: ring::hmac::Key::generate(
                    ring::hmac::HMAC_SHA256,
                    &ring::rand::SystemRandom::new(),
                )
                .expect("system randomness for instruction previews"),

                passwords: web::passwords::Gate::default(),
                setup: Mutex::new(None),
                disk_refuse_percent: std::sync::atomic::AtomicU64::new(
                    uploads::DISK_REFUSE_PERCENT,
                ),
            }),
        }
    }

    pub(crate) fn instruction_key(&self) -> ring::hmac::Key {
        self.inner.instruction_key.clone()
    }

    pub fn set_disk_refuse_percent(&self, percent: u64) {
        self.inner
            .disk_refuse_percent
            .store(percent, Ordering::Relaxed);
    }

    pub fn disk_refuse_percent(&self) -> u64 {
        self.inner.disk_refuse_percent.load(Ordering::Relaxed)
    }

    /// Attach the authentication runtime after the writer and database are up.
    pub fn set_auth(&self, auth: AuthRuntime) {
        if let Ok(mut slot) = self.inner.auth.write() {
            *slot = Some(Arc::new(auth));
        }
    }

    pub fn auth(&self) -> Option<Arc<AuthRuntime>> {
        self.inner
            .auth
            .read()
            .ok()
            .and_then(|slot| slot.as_ref().map(Arc::clone))
    }

    pub fn set_ready(&self) {
        self.inner
            .readiness
            .store(Readiness::Ready as u8, Ordering::SeqCst);
    }

    pub fn set_shutting_down(&self) {
        self.inner
            .readiness
            .store(Readiness::ShuttingDown as u8, Ordering::SeqCst);
    }

    /// Ready only when the writer is up and the server has not begun shutting
    /// down. A writer panic or exit makes readiness fail closed; a full write
    /// queue is reported per request as a retryable `queue_full`.
    pub fn readiness(&self) -> Readiness {
        let state = Readiness::from_u8(self.inner.readiness.load(Ordering::SeqCst));
        match state {
            Readiness::ShuttingDown => Readiness::ShuttingDown,
            Readiness::Ready if self.inner.writer_up.load(Ordering::SeqCst) => Readiness::Ready,
            _ => Readiness::Starting,
        }
    }

    pub fn writer_up(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.inner.writer_up)
    }

    pub fn clock(&self) -> Arc<dyn Clock> {
        Arc::clone(&self.inner.clock)
    }

    /// The process-wide bounded hint broadcaster.
    pub fn stream(&self) -> Arc<stream::StreamHub> {
        Arc::clone(&self.inner.stream)
    }

    pub fn listen(&self) -> SocketAddr {
        self.inner.listen
    }

    /// The per-upload stage locks shared by every chunk request.
    pub fn upload_locks(&self) -> Arc<uploads::UploadLocks> {
        Arc::clone(&self.inner.upload_locks)
    }

    /// The per-channel open download stream counter.
    pub fn downloads(&self) -> Arc<DownloadTracker> {
        Arc::clone(&self.inner.downloads)
    }

    /// Wake the purge worker after a committed purge request.
    pub fn purge_notify(&self) -> Arc<Notify> {
        Arc::clone(&self.inner.purge_notify)
    }

    /// Wake the trim worker after a committed trim request or at startup.
    pub fn trim_notify(&self) -> Arc<Notify> {
        Arc::clone(&self.inner.trim_notify)
    }

    /// Counts the sign-in pages each address opens.
    pub fn sign_in_starts(&self) -> &limiter::Limiter {
        &self.inner.sign_in_starts
    }

    pub fn limiter(&self) -> &limiter::Limiter {
        &self.inner.limiter
    }

    pub fn passwords(&self) -> &web::passwords::Gate {
        &self.inner.passwords
    }

    pub fn set_setup_code(&self, code: web::SetupCode) {
        *self.setup() = Some(code);
    }

    pub(crate) fn check_setup_code(&self, code: &str) -> bool {
        self.setup()
            .as_ref()
            .is_some_and(|setup| setup.matches(code))
    }

    pub(crate) fn clear_setup_code(&self) {
        *self.setup() = None;
    }

    fn setup(&self) -> std::sync::MutexGuard<'_, Option<web::SetupCode>> {
        self.inner
            .setup
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn schema_version(&self) -> i64 {
        self.inner.schema_version
    }
}

#[derive(Debug)]
pub struct ServeError {
    pub code: &'static str,
    pub retryable: bool,
    pub description: &'static str,
    pub usage: bool,
}

impl ServeError {
    fn usage(code: &'static str, description: &'static str) -> Self {
        Self {
            code,
            retryable: false,
            description,
            usage: true,
        }
    }

    fn runtime(code: &'static str, description: &'static str) -> Self {
        Self {
            code,
            retryable: false,
            description,
            usage: false,
        }
    }
}

/// Entry point for `postquay serve --config PATH`. Prints exactly one JSON
/// readiness line on success, or the structured error envelope on failure.
pub fn serve(config_path: Option<&str>) -> ExitCode {
    let config = config::load_or_default(config_path.map(Path::new))
        .map_err(|error| ServeError::usage(error.code(), error.description()));
    finish_serve(config.and_then(|config| serve_result(config, None)))
}

pub(crate) fn serve_init(options: init::InitOptions) -> ExitCode {
    let config = init::prepare(&options);
    finish_serve(config.and_then(|config| serve_result(config, options.operator)))
}

fn finish_serve(result: Result<(), ServeError>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let envelope = Envelope::failure(
                domain::request_id(),
                ErrorBody::new(error.code, error.retryable, error.description),
            );
            println!("{envelope}");
            ExitCode::from(if error.usage { 2 } else { 1 })
        }
    }
}

/// Entry point for `postquay serve --config PATH --check-config`. Prints one
/// read-only JSON report and never binds, locks, migrates or creates anything.
pub fn check_config(config_path: &str) -> ExitCode {
    check::run(config_path)
}

fn serve_result(
    config: config::ValidatedConfig,
    operator: Option<init::InitialOperator>,
) -> Result<(), ServeError> {
    init_logging(config.log_level);

    fs::prepare_data_dir(&config.data_dir)
        .map_err(|error| ServeError::runtime(error.code(), error.description()))?;
    // Hold the single-writer lock for the whole process lifetime. A second
    // instance fails here before it binds, opens or migrates the database.
    let _data_lock = fs::DataDirLock::acquire(&config.data_dir)
        .map_err(|error| ServeError::runtime(error.code(), error.description()))?;
    let database = config.data_dir.join(fs::DATABASE_FILE);
    fs::verify_database_path(&database)
        .map_err(|error| ServeError::runtime(error.code(), error.description()))?;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|_| {
            ServeError::runtime(
                "writer_start_failed",
                "The server runtime could not be started.",
            )
        })?;
    runtime.block_on(serve_async(config, database, operator))
}

/// Apply a restored server's pending deletion records before it serves any
/// read or accepts any write (F-042, S7-R9). The records are applied in order;
/// a leftover row or file is `deletions_invalid` and the server never becomes
/// ready. On success the pending log is renamed to the applied log, mode 0600.
fn reconcile_pending_deletions(
    connection: &mut rusqlite::Connection,
    data_dir: &Path,
) -> Result<usize, crate::backup::BackupError> {
    let pending = data_dir.join(crate::backup::PENDING_DELETIONS_FILE);
    match std::fs::symlink_metadata(&pending) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => return Err(crate::backup::BackupError::deletions_invalid()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(_) => return Err(crate::backup::BackupError::deletions_invalid()),
    }
    let records = crate::backup::load_deletion_records(&pending)?;
    // Every record is checked before the first one deletes anything.
    for record in &records {
        purge::check_deletion(connection, record)
            .map_err(|_| crate::backup::BackupError::deletions_invalid())?;
    }
    for record in &records {
        purge::reconcile_deletion(connection, data_dir, record)
            .map_err(|_| crate::backup::BackupError::deletions_invalid())?;
    }
    let applied = data_dir.join(crate::backup::APPLIED_DELETIONS_FILE);
    std::fs::rename(&pending, &applied)
        .map_err(|_| crate::backup::BackupError::deletions_invalid())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&applied, std::fs::Permissions::from_mode(fs::DATABASE_MODE))
            .map_err(|_| crate::backup::BackupError::deletions_invalid())?;
    }
    Ok(records.len())
}

fn init_logging(level: tracing::Level) {
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .with_max_level(level)
        .with_target(false)
        .try_init();
}

/// Tell the person starting a new server how to set it up. The link is a
/// secret, so it is shown only on a terminal and never reaches a log file.
fn announce_setup(state: &AppState, public_origin: Option<&str>) {
    use std::io::IsTerminal;
    if !std::io::stderr().is_terminal() {
        tracing::info!("this server is not set up yet; run `postquay server setup`");
        return;
    }
    let setup = web::SetupCode::new();
    let address = public_origin.map_or_else(|| web::local_address(state.listen()), str::to_owned);
    eprintln!(
        "\nThis server is not set up yet. Open this link within an hour:\n\n  {address}/setup#{}\n",
        setup.code()
    );
    state.set_setup_code(setup);
}

/// The least time the writer gets to finish. `TimeoutStopSec` in
/// `deploy/postquay.service` leaves room for it after the drain limit.
const WRITER_STOP: std::time::Duration = std::time::Duration::from_secs(2);

async fn serve_async(
    config: config::ValidatedConfig,
    database: std::path::PathBuf,
    operator: Option<init::InitialOperator>,
) -> Result<(), ServeError> {
    let mut signals = shutdown::Signals::listen();
    // Bind first so an ephemeral port is known before migrations run.
    let listener = tokio::net::TcpListener::bind(config.listen)
        .await
        .map_err(|_| {
            ServeError::runtime("bind_failed", "The server listener could not be bound.")
        })?;
    let listen = listener.local_addr().map_err(|_| {
        ServeError::runtime(
            "bind_failed",
            "The bound listener address could not be read.",
        )
    })?;

    let mut connection = db::open_plain(&database).map_err(|_| {
        ServeError::runtime(
            "migration_failed",
            "The server database could not be opened.",
        )
    })?;
    let schema_version = migrate::run(&mut connection)
        .map_err(|error| ServeError::runtime(error.code(), error.description()))?;
    fs::secure_database(&database)
        .map_err(|error| ServeError::runtime(error.code(), error.description()))?;
    db::enable_wal(&connection).map_err(|_| {
        ServeError::runtime(
            "migration_failed",
            "The server database journal mode could not be enabled.",
        )
    })?;

    // Bootstrap runs after migration 003 and before readiness, in one
    // transaction, and only restores an administrator when the organisation
    // has no active human admin.
    let clock = Arc::new(SystemClock);
    tenancy::bootstrap(&mut connection, &config.organisations, clock.now())
        .map_err(|error| ServeError::runtime(error.code(), error.description()))?;

    // A restored server applies every pending deletion record before it serves
    // a read or accepts a write (F-042, S7-R9). A leftover row or file stops
    // startup with `deletions_invalid` instead of serving purged content.
    let override_path = config.data_dir.join(crate::backup::DELETIONS_OVERRIDE_FILE);
    let deletions_unverified = match std::fs::symlink_metadata(override_path) {
        Ok(metadata) if metadata.is_file() && !fs::is_symlink_or_reparse(&metadata) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        _ => {
            return Err(ServeError::runtime(
                "deletions_invalid",
                "The restore provenance could not be read.",
            ));
        }
    };
    let deletions_applied = reconcile_pending_deletions(&mut connection, &config.data_dir)
        .map_err(|error| ServeError::runtime(error.code, error.description))?;

    let needs_setup = people::needs_setup(&connection)
        .map_err(|error| ServeError::runtime(error.code(), error.description()))?;
    let marker = config.data_dir.join(crate::backup::RESTORE_EPOCH_FILE);
    let invalid_epoch = || {
        ServeError::runtime(
            "restore_epoch_invalid",
            "The server restore marker could not be read.",
        )
    };
    let restore_epoch = match std::fs::symlink_metadata(&marker) {
        Ok(metadata)
            if metadata.is_file()
                && metadata.len() == 36
                && !fs::is_symlink_or_reparse(&metadata) =>
        {
            let value = std::fs::read_to_string(&marker).map_err(|_| invalid_epoch())?;
            uuid::Uuid::parse_str(&value).map_err(|_| invalid_epoch())?
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => uuid::Uuid::nil(),
        _ => return Err(invalid_epoch()),
    };
    let configured = if let Some(operator) = operator.filter(|_| needs_setup) {
        let address = config
            .public_origin
            .clone()
            .unwrap_or_else(|| web::local_address(listen));
        let outcome = people::setup(
            &mut connection,
            &people::SetupInput {
                organisation: operator.organisation,
                person: operator.name,
                public_origin: config.public_origin.clone(),
            },
            clock.now(),
        )
        .map_err(|error| ServeError::runtime(error.code(), error.description()))?;
        Some((address, outcome.code))
    } else {
        None
    };
    let mut state = AppState::new(listen, schema_version, clock.clone());
    state.restore_epoch = restore_epoch;
    state.github_bridge = github_bridge::load(&config.github_bridge)
        .map_err(|error| ServeError::runtime(error.code(), error.description()))?
        .into();
    state.set_disk_refuse_percent(config.disk_refuse_percent);
    let writer = db::Writer::start(
        connection,
        db::WRITER_QUEUE_CAPACITY,
        state.writer_up(),
        state.clock(),
        config.lifecycle.clone(),
        Some(state.stream()),
    )
    .map_err(|error| ServeError::runtime(error.code(), error.description()))?;
    let readers = db::Readers::new(database.clone());
    state.set_auth(AuthRuntime {
        config: config.auth.clone(),
        writer: writer.client(),
        reader: Arc::new(DbAccessTokenReader::new(readers.clone())),
        database: database.clone(),
        readers: readers.clone(),
        public_origin: config.public_origin.clone(),
        lifecycle: config.lifecycle.clone(),
    });
    // Work that goes on without a request. Each step can be repeated after an
    // interruption, so a stop does not wait for it.
    let mut background = tokio::task::JoinSet::new();
    for source in state.github_bridge.iter().cloned() {
        background.spawn(github_bridge::worker(state.clone(), source));
    }
    // Resume every non-completed purge job before readiness. The worker lists
    // jobs on a read connection and never blocks startup on a draining wait.
    {
        let worker_state = state.clone();
        let worker_database = database.clone();
        let worker_data = config.data_dir.clone();
        background.spawn(async move {
            purge::worker(worker_state, worker_database, worker_data).await;
        });
        state.purge_notify().notify_one();
    }
    // Resume every non-completed trim job (including a resumable failure) from
    // its checkpoint before readiness (F-046).
    {
        let worker_state = state.clone();
        let worker_database = database.clone();
        let worker_data = config.data_dir.clone();
        background.spawn(async move {
            retention::worker(worker_state, worker_database, worker_data).await;
        });
        state.trim_notify().notify_one();
    }
    // Evaluate every due standing retention policy at start and then hourly
    // (F-048). A created job wakes the trim worker.
    {
        let policy_state = state.clone();
        let policy_database = database.clone();
        background.spawn(async move {
            retention::policy_scheduler(policy_state, policy_database).await;
        });
    }
    {
        let coordinator_writer = writer.client();
        background.spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(5));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                interval.tick().await;
                if let Ok(Err(_)) = coordinator_writer.run(fleet::expire_due).await {
                    tracing::warn!("fleet coordinator expiry could not be applied");
                }
            }
        });
    }
    state.set_ready();
    if state.readiness() != Readiness::Ready {
        return Err(ServeError::runtime(
            "writer_start_failed",
            "The server writer stopped before readiness.",
        ));
    }

    tracing::info!(
        listen = %state.listen(),
        schema_version = state.schema_version(),
        "server ready"
    );
    {
        let mut stdout = std::io::stdout().lock();
        writeln!(
            stdout,
            "{{\"ready\":true,\"listen\":\"{}\",\"schema_version\":{},\"deletions_applied\":{},\"deletions_unverified\":{}}}",
            state.listen(),
            state.schema_version(),
            deletions_applied,
            deletions_unverified
        )
        .map_err(|_| {
            ServeError::runtime(
                "writer_start_failed",
                "The readiness line could not be written.",
            )
        })?;
        stdout.flush().map_err(|_| {
            ServeError::runtime(
                "writer_start_failed",
                "The readiness line could not be written.",
            )
        })?;
    }

    if let Some((address, code)) = configured {
        eprintln!("First operator join link: {address}/join/{}", code.as_str());
    } else if needs_setup {
        announce_setup(&state, config.public_origin.as_deref());
    }

    // The maintenance sweep runs immediately at start and then hourly. It
    // expires due reservations, removes unreferenced stage files and reclaims
    // unreferenced blobs after the 24 h grace unless an unexpired maintenance
    // lease blocks reclamation (S5-R6). The lease decision is read before the
    // writer plan, so the same decision gates the reclaim state change and the
    // file deletion (F-030). A failed sweep is retried next tick.
    {
        let sweep_client = writer.client();
        let sweep_dir = config.data_dir.clone();
        let sweep_clock = state.clock();
        let sweep_locks = state.upload_locks();
        let sweep_readers = state.auth().map(|auth| auth.readers.clone());
        background.spawn(async move {
            loop {
                let now = sweep_clock.now();
                let lease_seconds = crate::server::sessions::epoch_seconds(now);
                let lease_dir = sweep_dir.clone();
                let (block_blobs, lease_ids) = match tokio::task::spawn_blocking(move || {
                    uploads::active_leases(&lease_dir, lease_seconds).map(uploads::lease_ids_of)
                })
                .await
                {
                    Ok(Ok(ids)) => (!ids.is_empty(), ids),
                    // A lease read that could not complete fails closed for
                    // blob reclamation this tick; stage cleanup still runs. A
                    // transient read failure must never delete bytes a backup
                    // might be reading.
                    Ok(Err(_)) | Err(_) => {
                        tracing::warn!(
                            "maintenance lease read failed; skipping blob reclamation this interval"
                        );
                        (true, Vec::new())
                    }
                };
                match sweep_client.try_sweep_uploads(now, block_blobs) {
                    Ok(receiver) => match receiver.await {
                        Ok(Ok(plan)) => {
                            // File deletion and the checkpoint run outside the
                            // writer on a blocking task (S5-R6).
                            let directory = sweep_dir.clone();
                            let locks = Arc::clone(&sweep_locks);
                            let readers = sweep_readers.clone();
                            match tokio::task::spawn_blocking(move || {
                                uploads::apply_sweep(
                                    plan,
                                    &directory,
                                    block_blobs,
                                    &lease_ids,
                                    &locks,
                                    readers.as_ref(),
                                )
                            })
                            .await
                            {
                                Ok(Ok(report)) => tracing::info!(
                                    expired_uploads = report.expired_uploads,
                                    removed_stage_files = report.removed_stage_files,
                                    reclaimed_blobs = report.reclaimed_blobs,
                                    skipped_blobs = report.skipped_blobs,
                                    "attachment maintenance sweep completed"
                                ),
                                _ => tracing::warn!(
                                    "attachment maintenance sweep could not apply; retrying next interval"
                                ),
                            }
                        }
                        Ok(Err(_)) => tracing::warn!(
                            "attachment maintenance sweep failed; retrying next interval"
                        ),
                        Err(_) => tracing::warn!("attachment maintenance sweep writer stopped"),
                    },
                    Err(_) => tracing::warn!(
                        "attachment maintenance sweep could not be queued; retrying next interval"
                    ),
                }
                tokio::time::sleep(std::time::Duration::from_secs(
                    uploads::SWEEP_INTERVAL_SECONDS,
                ))
                .await;
            }
        });
    }

    let app = http::router(state.clone());
    let notify = Arc::new(Notify::new());
    let shutdown_notify = Arc::clone(&notify);
    let server = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        shutdown_notify.notified().await;
    })
    .into_future();
    let mut server_task = tokio::spawn(server);

    let mut completed = None;
    let mut shutdown_started = None;
    // Without its writer the server can only refuse. It ends instead, so that
    // systemd starts it again.
    let mut writer_ended = false;
    let signal = tokio::select! {
        signal = signals.recv() => Some(signal.as_str()),
        () = writer.ended() => {
            writer_ended = true;
            Some("writer ended")
        }
        result = &mut server_task => {
            completed = Some(result);
            None
        }
    };

    let drain_error = match signal {
        Some(signal) => {
            let started = std::time::Instant::now();
            shutdown_started = Some(started);
            tracing::info!(signal, "shutdown requested");
            state.set_shutting_down();
            state.stream().stop();
            notify.notify_one();
            match tokio::time::timeout(config.shutdown_timeout, &mut server_task).await {
                Ok(Ok(Ok(()))) => None,
                Ok(Ok(Err(_))) => Some(ServeError::runtime(
                    "internal_error",
                    "The server listener failed.",
                )),
                Ok(Err(_)) => Some(ServeError::runtime(
                    "internal_error",
                    "The server task did not complete.",
                )),
                Err(_) => Some(ServeError::runtime(
                    "shutdown_timeout",
                    "The server did not drain within the shutdown timeout.",
                )),
            }
        }
        None => {
            // The server stopped on its own, before a shutdown signal.
            match completed {
                Some(Ok(Ok(()))) => Some(ServeError::runtime(
                    "internal_error",
                    "The server stopped without a shutdown signal.",
                )),
                _ => Some(ServeError::runtime(
                    "internal_error",
                    "The server listener failed.",
                )),
            }
        }
    };

    let remaining = match shutdown_started {
        Some(started) => config.shutdown_timeout.saturating_sub(started.elapsed()),
        None => config.shutdown_timeout,
    };
    background.shutdown().await;
    // The sockets only have to send their goodbye. One that cannot take it must
    // not hold up the stop.
    let goodbye = std::time::Instant::now();
    while state.stream().any_open() && goodbye.elapsed() < std::time::Duration::from_millis(500) {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    readers.close();
    // A download that used up all the time does not take the writer's.
    let remaining = remaining.max(WRITER_STOP);
    let writer_result = tokio::task::spawn_blocking(move || writer.shutdown(remaining)).await;
    let writer_error = match writer_result {
        Ok(Ok(())) => None,
        _ => Some(ServeError::runtime(
            "shutdown_timeout",
            "The writer did not stop within the shutdown timeout.",
        )),
    };

    let ended = writer_ended.then(|| {
        ServeError::runtime(
            "writer_down",
            "The thread that writes to the database ended by itself.",
        )
    });
    let outcome = ended.or(drain_error).or(writer_error);
    if let Some(error) = &outcome {
        tracing::error!(
            code = error.code,
            description = error.description,
            "server shutdown failed"
        );
    }
    outcome.map_or(Ok(()), Err)
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::Clock;
    use rusqlite::{Connection, params};
    use std::path::PathBuf;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};
    use uuid::Uuid;

    /// Fixed clock for deterministic timestamps in tests.
    pub struct FixedClock(SystemTime);

    impl FixedClock {
        pub fn at(seconds: u64) -> Self {
            Self(UNIX_EPOCH + Duration::from_secs(seconds))
        }
    }

    impl Clock for FixedClock {
        fn now(&self) -> SystemTime {
            self.0
        }
    }

    /// Migrated in-memory database with foreign keys enabled.
    pub fn migrated_connection() -> Connection {
        let mut connection = Connection::open_in_memory().expect("open in-memory database");
        connection
            .pragma_update(None, "foreign_keys", "ON")
            .expect("foreign keys");
        super::migrate::run(&mut connection).expect("migrate");
        connection
    }

    /// File-backed migrated database opened with the writer pragmas.
    pub fn temp_database() -> (tempfile::TempDir, PathBuf, Connection) {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join(super::fs::DATABASE_FILE);
        let mut connection = super::db::open_writer(&path).expect("open writer");
        super::migrate::run(&mut connection).expect("migrate");
        (directory, path, connection)
    }

    /// Connect one synthetic computer for an existing member through a one-use
    /// invite, as a real one connects.
    pub fn connect(
        connection: &mut Connection,
        org_id: &str,
        account_id: &str,
        device_id: Option<String>,
        now: SystemTime,
    ) -> Result<super::auth::tokens::IssuedCredentials, super::error::AuthError> {
        use super::people::{self, DeviceInput, InvitePurpose, Lifetimes};
        let transaction = connection.transaction().expect("transaction");
        let code = people::create_invite(
            &transaction,
            org_id,
            account_id,
            InvitePurpose::Computer,
            None,
            now,
        )?;
        transaction.commit().expect("commit");
        people::redeem_invite(
            connection,
            &code,
            &DeviceInput {
                requested_device_id: device_id,
                hostname_label: "synthetic-host".to_owned(),
                platform: Some("linux".to_owned()),
            },
            Lifetimes {
                access: Duration::from_secs(900),
                refresh: Duration::from_secs(2_592_000),
            },
            now,
        )
    }

    /// Insert one synthetic organisation and channel. Returns the channel ID.
    pub fn fixture_channel(connection: &Connection) -> String {
        let organisation = Uuid::new_v4().to_string();
        let channel = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO organisations (org_id, name, created_at) VALUES (?1, 'Synthetic', ?2)",
                params![organisation, "2026-01-01T00:00:00Z"],
            )
            .expect("organisation");
        connection
            .execute(
                "INSERT INTO channels (channel_id, org_id, created_at) VALUES (?1, ?2, ?3)",
                params![channel, organisation, "2026-01-01T00:00:00Z"],
            )
            .expect("channel");
        channel
    }

    /// Insert an event directly, bypassing the append helper.
    pub fn insert_event(
        connection: &Connection,
        channel: &str,
        seq: i64,
    ) -> rusqlite::Result<usize> {
        connection.execute(
            "INSERT INTO events (channel_id, seq, event_id, kind, payload, created_at)
             VALUES (?1, ?2, ?3, 'direct', '{}', '2026-01-01T00:00:00Z')",
            params![channel, seq, Uuid::new_v4().to_string()],
        )
    }

    pub fn event_count(connection: &Connection, channel: &str) -> i64 {
        connection
            .query_row(
                "SELECT count(*) FROM events WHERE channel_id = ?1",
                [channel],
                |row| row.get(0),
            )
            .expect("event count")
    }

    pub fn head(connection: &Connection, channel: &str) -> i64 {
        connection
            .query_row(
                "SELECT head_seq FROM channels WHERE channel_id = ?1",
                [channel],
                |row| row.get(0),
            )
            .expect("channel head")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    fn state() -> AppState {
        AppState::new(
            "127.0.0.1:0".parse().expect("address"),
            migrate::SCHEMA_VERSION,
            Arc::new(test_support::FixedClock::at(0)),
        )
    }

    #[test]
    fn an_id_is_taken_only_as_the_tables_keep_it() {
        let id = "00000000-0000-4000-8000-0000000000a1";
        assert!(is_uuid(id));
        for other in [
            id.replace('-', ""),
            format!("{{{id}}}"),
            format!("urn:uuid:{id}"),
            String::new(),
        ] {
            assert!(!is_uuid(&other), "{other}");
        }
    }

    #[test]
    fn readiness_transitions_fail_closed() {
        let state = state();
        assert_eq!(state.readiness(), Readiness::Starting);

        state.set_ready();
        assert_eq!(state.readiness(), Readiness::Starting, "writer is not up");

        state.writer_up().store(true, Ordering::SeqCst);
        assert_eq!(state.readiness(), Readiness::Ready);

        state.writer_up().store(false, Ordering::SeqCst);
        assert_eq!(state.readiness(), Readiness::Starting, "writer went down");

        state.writer_up().store(true, Ordering::SeqCst);
        state.set_shutting_down();
        assert_eq!(state.readiness(), Readiness::ShuttingDown);
    }

    #[test]
    fn state_exposes_the_bound_address_and_schema_version() {
        let state = state();
        assert_eq!(state.listen().to_string(), "127.0.0.1:0");
        assert_eq!(state.schema_version(), migrate::SCHEMA_VERSION);
    }

    #[test]
    fn download_streams_are_counted_per_channel_and_released_on_drop() {
        let state = state();
        assert_eq!(state.downloads().count("channel-a"), 0);
        let first = state.downloads().begin("channel-a");
        let second = state.downloads().begin("channel-a");
        let other = state.downloads().begin("channel-b");
        assert_eq!(state.downloads().count("channel-a"), 2);
        assert_eq!(state.downloads().count("channel-b"), 1);
        drop(first);
        assert_eq!(state.downloads().count("channel-a"), 1);
        drop(second);
        assert_eq!(state.downloads().count("channel-a"), 0);
        drop(other);
        assert_eq!(state.downloads().count("channel-b"), 0);
    }
}
