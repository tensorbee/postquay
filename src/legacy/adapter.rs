//! The legacy share adapter runtime and journal helpers (F-054).
//!
//! `LegacyRuntime` is one supervisor thread, like `WakeSupervisor`. It owns
//! every share file operation: attach validation, the role lock, stale
//! temporary cleanup, the poll scan, manifest verification, spool copies and
//! atomic publication. The service thread sends commands and applies the
//! events in short journal transactions; it never reads or writes share
//! content (S5-R3). The runtime never opens the journal.
//!
//! Only the adapter writes to a share, and only inside its own role directory
//! (S10-R3). A missing mount or a changed channel ID freezes writes; the
//! poller keeps probing read-only so a restored share resumes without an
//! operator command. Nothing here creates a substitute local directory.

use crate::attachments::{self, ManifestEntry};
use crate::contract::BODY_BYTES;
use crate::domain::ErrorBody;
use crate::file_io::SourceInfo;
use crate::ipc;
use crate::legacy::protocol::{self, Manifest, ManifestFile};
use crate::legacy::share::{self, MAX_CHANNEL_BYTES, MAX_MANIFEST_BYTES};
use crate::legacy::writer;
use crate::spool;
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};
use uuid::Uuid;

/// The two documented v1 roles.
pub const ROLE_OWNER: &str = "OWNER";
pub const ROLE_INFRA: &str = "INFRA";
pub const MIN_POLL_INTERVAL_MS: u64 = 250;
pub const MAX_POLL_INTERVAL_MS: u64 = 60_000;
/// The most new peer messages one scan returns.
pub const MAX_SCAN_MESSAGES: usize = 100;
/// The longest backoff between re-verification attempts of a message whose
/// parent or thread root is not local yet (F-054 review).
pub const MAX_RETRY_DELAY: Duration = Duration::from_secs(60);
/// The documented verbs a legacy channel supports.
pub const CAPABILITIES: &[&str] = &[
    "inbox",
    "thread",
    "send",
    "reply",
    "resolve",
    "receipt",
    "attachment",
    "wait",
];
/// The documented verbs a legacy channel refuses.
pub const UNSUPPORTED: &[&str] = &[
    "claim",
    "renew",
    "release",
    "effect",
    "coordination",
    "transition",
    "transition-preview",
    "history",
    "purge",
    "leave",
    "archive",
    "restore",
];

pub const STATE_RETIRED: &str = "retired";

pub const FREEZE_MISSING_MOUNT: &str = "missing_mount";
pub const FREEZE_CHANNEL_MISMATCH: &str = "channel_mismatch";
pub const FREEZE_CUTOVER: &str = "cutover";
pub const FREEZE_WRITER_CONFLICT: &str = "writer_conflict";

/// Why a channel cannot run whose start failed with `code`.
pub fn freeze_reason(code: &str) -> &'static str {
    match code {
        "legacy_writer_conflict" => FREEZE_WRITER_CONFLICT,
        "legacy_channel_mismatch" | "legacy_channel_invalid" => FREEZE_CHANNEL_MISMATCH,
        _ => FREEZE_MISSING_MOUNT,
    }
}

/// A bounded supervisor tick. Commands are drained on every pass.
const TICK: Duration = Duration::from_millis(50);
const IDLE: Duration = Duration::from_secs(3600);
/// How often a share that could not be opened is tried again.
const REOPEN: Duration = Duration::from_secs(5);
/// The control-command reply budget on the service thread.
const CONTROL_TIMEOUT: Duration = Duration::from_secs(2);
/// How often the events are read while a command waits for its answer.
const ANSWER_TICK: Duration = Duration::from_millis(5);
const COPY_CHUNK: usize = 64 * 1024;
const MAX_PROCESSED_IDS: usize = 10_000;

/// The two distinct local agents mapped to OWNER and INFRA.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoleMap {
    pub owner: String,
    pub infra: String,
}

impl RoleMap {
    pub fn agent_for(&self, role: &str) -> Option<&str> {
        match role {
            ROLE_OWNER => Some(self.owner.as_str()),
            ROLE_INFRA => Some(self.infra.as_str()),
            _ => None,
        }
    }

    pub fn role_for_name(&self, name: &str) -> Option<&'static str> {
        if name == self.owner {
            Some(ROLE_OWNER)
        } else if name == self.infra {
            Some(ROLE_INFRA)
        } else {
            None
        }
    }

    pub fn to_json(&self) -> String {
        json!({"OWNER": self.owner, "INFRA": self.infra}).to_string()
    }

    pub fn parse_json(text: &str) -> Option<Self> {
        let value: Value = serde_json::from_str(text).ok()?;
        let owner = value.get("OWNER")?.as_str()?.to_owned();
        let infra = value.get("INFRA")?.as_str()?.to_owned();
        if owner == infra
            || !crate::names::is_valid_short_name(&owner)
            || !crate::names::is_valid_short_name(&infra)
        {
            return None;
        }
        Some(Self { owner, infra })
    }

    /// Parse the CLI `OWNER=AGENT,INFRA=AGENT` shape. Exactly both roles, two
    /// distinct valid short names.
    pub fn parse_cli(text: &str) -> Result<Self, ErrorBody> {
        let mut owner = None;
        let mut infra = None;
        for entry in text.split(',') {
            let Some((role, name)) = entry.split_once('=') else {
                return Err(ErrorBody::legacy_role_map_conflict());
            };
            if !crate::names::is_valid_short_name(name) {
                return Err(ErrorBody::legacy_role_map_conflict());
            }
            match role {
                ROLE_OWNER => {
                    if owner.replace(name).is_some() {
                        return Err(ErrorBody::legacy_role_map_conflict());
                    }
                }
                ROLE_INFRA => {
                    if infra.replace(name).is_some() {
                        return Err(ErrorBody::legacy_role_map_conflict());
                    }
                }
                _ => return Err(ErrorBody::legacy_role_map_conflict()),
            }
        }
        let (Some(owner), Some(infra)) = (owner, infra) else {
            return Err(ErrorBody::legacy_role_map_conflict());
        };
        if owner == infra {
            return Err(ErrorBody::legacy_role_map_conflict());
        }
        Ok(Self {
            owner: owner.to_owned(),
            infra: infra.to_owned(),
        })
    }
}

/// One stored attachment row.
#[derive(Clone, Debug)]
pub struct AttachmentRow {
    pub channel_id: String,
    pub channel: String,
    pub share_root: PathBuf,
    pub role: String,
    pub role_map: RoleMap,
    pub legacy_channel_id: String,
    pub protocol_version: i64,
    pub poll_interval_ms: u64,
    pub state: String,
    pub freeze_reason: Option<String>,
}

/// The canonical share details returned by attach validation.
#[derive(Clone, Debug)]
pub struct AttachInfo {
    pub share_root: PathBuf,
    pub channel_id: String,
    pub poll_interval_ms: u64,
}

/// One validated peer message ready for the service to ingest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IngestRecord {
    pub message_id: String,
    pub thread_id: String,
    pub parent_id: Option<String>,
    pub kind: String,
    pub subject: String,
    pub body: String,
    pub requires_response: bool,
    pub created_at: String,
    pub sender_role: String,
    pub recipient_role: String,
    pub share_manifest_digest: String,
    pub attachment_manifest_digest: Option<String>,
    pub attachments: Vec<IngestAttachment>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IngestAttachment {
    pub index: u32,
    pub name: String,
    pub size_bytes: u64,
    pub sha256: String,
    /// The verified regular-file source. The service reserves quota and submits
    /// the copy on the file pool; the runtime never copies ingest bytes.
    pub source: SourceInfo,
}

/// One local message queued for publication.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(test, derive(Default))]
pub struct PublishJob {
    pub channel_id: String,
    pub message_id: String,
    pub thread_id: String,
    pub parent_id: Option<String>,
    pub kind: String,
    pub subject: String,
    pub body: String,
    pub requires_response: bool,
    pub created_at: String,
    pub sender_role: String,
    pub recipient_role: String,
    pub attachments: Vec<PublishAttachment>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublishAttachment {
    pub name: String,
    pub path: PathBuf,
    pub size_bytes: u64,
    pub sha256: String,
}

/// One supervisor event applied by the service thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    Scanned {
        channel_id: String,
        at: String,
    },
    Ingested {
        channel_id: String,
        records: Vec<IngestRecord>,
    },
    Problem {
        channel_id: String,
        code: &'static str,
        role: Option<&'static str>,
        relative_dir: Option<String>,
    },
    Published {
        channel_id: String,
        message_id: String,
    },
    PublishFailed {
        channel_id: String,
        message_id: String,
        class: &'static str,
        permanent: bool,
    },
    Frozen {
        channel_id: String,
        reason: &'static str,
        code: &'static str,
    },
    Resumed {
        channel_id: String,
    },
}

impl Event {
    pub fn channel_id(&self) -> &str {
        match self {
            Self::Scanned { channel_id, .. }
            | Self::Ingested { channel_id, .. }
            | Self::Problem { channel_id, .. }
            | Self::Published { channel_id, .. }
            | Self::PublishFailed { channel_id, .. }
            | Self::Frozen { channel_id, .. }
            | Self::Resumed { channel_id } => channel_id,
        }
    }
}

/// One start request built from the stored attachment row.
#[derive(Clone, Debug)]
pub struct StartRequest {
    pub channel_id: String,
    pub share_root: PathBuf,
    pub role: String,
    pub role_map: RoleMap,
    pub legacy_channel_id: String,
    pub poll_interval_ms: u64,
    /// The legacy message IDs already in `legacy_ingest`.
    pub known: Vec<String>,
}

impl StartRequest {
    pub fn read(connection: &Connection, row: &AttachmentRow) -> Result<Self, ErrorBody> {
        Ok(Self {
            channel_id: row.channel_id.clone(),
            share_root: row.share_root.clone(),
            role: row.role.clone(),
            role_map: row.role_map.clone(),
            legacy_channel_id: row.legacy_channel_id.clone(),
            poll_interval_ms: row.poll_interval_ms,
            known: known_ingest_ids(connection, &row.channel_id)?,
        })
    }

    /// The same for a channel that reads and writes its share, and else nothing.
    pub fn if_running(
        connection: &Connection,
        row: &AttachmentRow,
    ) -> Result<Option<Self>, ErrorBody> {
        if row.state == STATE_RETIRED
            || row.freeze_reason.as_deref() == Some(FREEZE_CUTOVER)
            || !crate::wake::channel_running(connection, &row.channel_id)?
        {
            return Ok(None);
        }
        Self::read(connection, row).map(Some)
    }
}

enum Command {
    Attach {
        share: PathBuf,
        role: String,
        reply: SyncSender<Result<AttachInfo, ErrorBody>>,
    },
    Start {
        request: StartRequest,
        reply: SyncSender<Result<(), ErrorBody>>,
    },
    /// Start as soon as the share can be opened. `Resumed` says that it was.
    StartWhenReady(StartRequest),
    Stop {
        channel_id: String,
        /// The caller waits no longer and was told that nothing was stopped.
        given_up: Arc<AtomicBool>,
        reply: SyncSender<Result<(), ErrorBody>>,
    },
    Reconcile {
        channel_id: String,
        jobs: Vec<PublishJob>,
    },
    Refused {
        channel_id: String,
        message_id: String,
        code: &'static str,
    },
    Retry {
        channel_id: String,
        message_ids: Vec<String>,
    },
    /// A message was ingested (or an earlier batch advanced the thread), so
    /// waiting replies are eligible for an immediate re-check.
    Progress {
        channel_id: String,
        completed: Vec<String>,
    },
    Shutdown,
}

struct Adapter {
    channel_id: String,
    share_root: PathBuf,
    role: String,
    peer_role: &'static str,
    legacy_channel_id: String,
    poll_interval: Duration,
    _lock: writer::RoleLock,
    seen: HashSet<String>,
    /// Names removed from `seen` for a backed-off re-verification.
    deferred: HashMap<String, Instant>,
    /// How many times each deferred name has been retried.
    retry_attempts: HashMap<String, u32>,
    last_problem: HashMap<String, &'static str>,
    /// Messages in `seen` that the service refused.
    refused: HashMap<String, &'static str>,
    /// The last reported count of non-UTF-8 peer entries, so a problem is
    /// reported once per change and never once per scan.
    invalid_names_reported: usize,
    publishes: VecDeque<PublishJob>,
    processed: Vec<String>,
    last_scan: Instant,
    frozen: Option<&'static str>,
    next_publish_attempt: Instant,
}

/// The supervisor handle held by the service.
pub struct LegacyRuntime {
    commands: Sender<Command>,
    events: Option<Receiver<Event>>,
    /// Events that were read while the service waited for an answer.
    kept: RefCell<VecDeque<Event>>,
    /// Channels whose waiting messages could not be read for the thread.
    missed: RefCell<HashSet<String>>,
    /// How many commands wait for the thread. It then leaves a long job for later.
    waiting: Arc<AtomicUsize>,
    handle: Option<thread::JoinHandle<()>>,
}

impl LegacyRuntime {
    /// Start the supervisor thread. It owns share reads and writes only; the
    /// service thread owns quota reservation and spool copies on the file pool.
    pub fn start() -> Self {
        let (command_tx, command_rx) = mpsc::channel::<Command>();
        let (event_tx, event_rx) = mpsc::sync_channel::<Event>(256);
        let waiting = Arc::new(AtomicUsize::new(0));
        let asked = Arc::clone(&waiting);
        let handle = thread::Builder::new()
            .name("postquay-legacy".into())
            .spawn(move || run(command_rx, event_tx, &asked))
            .expect("legacy supervisor thread");
        Self {
            commands: command_tx,
            events: Some(event_rx),
            kept: RefCell::default(),
            missed: RefCell::default(),
            waiting,
            handle: Some(handle),
        }
    }

    /// Hand over a command and wait for its answer. The thread may itself wait for
    /// room for its events, so they are read meanwhile.
    fn ask<T>(
        &self,
        command: Command,
        answer: &Receiver<Result<T, ErrorBody>>,
    ) -> Result<T, ErrorBody> {
        self.waiting.fetch_add(1, Ordering::SeqCst);
        let deadline = Instant::now() + CONTROL_TIMEOUT;
        let mut answered = Err(legacy_unavailable());
        if self.commands.send(command).is_ok() {
            loop {
                match answer.recv_timeout(ANSWER_TICK) {
                    Ok(result) => {
                        answered = result;
                        break;
                    }
                    Err(RecvTimeoutError::Timeout) if Instant::now() < deadline => {
                        if let Some(events) = &self.events {
                            self.kept.borrow_mut().extend(events.try_iter());
                        }
                    }
                    Err(_) => break,
                }
            }
        }
        self.waiting.fetch_sub(1, Ordering::SeqCst);
        answered
    }

    pub fn attach(&self, share: &Path, role: &str) -> Result<AttachInfo, ErrorBody> {
        let (reply, answer) = mpsc::sync_channel(1);
        let command = Command::Attach {
            share: share.to_path_buf(),
            role: role.to_owned(),
            reply,
        };
        self.ask(command, &answer)
    }

    pub fn start_channel(&self, request: StartRequest) -> Result<(), ErrorBody> {
        let (reply, answer) = mpsc::sync_channel(1);
        let channel_id = request.channel_id.clone();
        let started = self.ask(Command::Start { request, reply }, &answer);
        if started
            .as_ref()
            .is_err_and(|error| error.code == "service_busy")
        {
            // The caller takes the channel for stopped. A start that comes late
            // must not hold its folder.
            let (reply, _) = mpsc::sync_channel(1);
            let _ = self.commands.send(Command::Stop {
                channel_id,
                given_up: Arc::default(),
                reply,
            });
        }
        started
    }

    /// For a channel that should run while its share cannot be opened.
    pub fn start_when_ready(&self, request: StartRequest) {
        let _ = self.commands.send(Command::StartWhenReady(request));
    }

    /// Stop the channel's reading and writing. After an error it still runs.
    pub fn stop_channel(&self, channel_id: &str) -> Result<(), ErrorBody> {
        let (reply, answer) = mpsc::sync_channel(1);
        let given_up = Arc::new(AtomicBool::new(false));
        let command = Command::Stop {
            channel_id: channel_id.to_owned(),
            given_up: Arc::clone(&given_up),
            reply,
        };
        let stopped = self.ask(command, &answer);
        given_up.store(stopped.is_err(), Ordering::SeqCst);
        stopped
    }

    pub fn reconcile(&self, channel_id: &str, jobs: Vec<PublishJob>) {
        let _ = self.commands.send(Command::Reconcile {
            channel_id: channel_id.to_owned(),
            jobs,
        });
    }

    pub fn missed(&self, channel_id: &str) {
        self.missed.borrow_mut().insert(channel_id.to_owned());
    }

    pub fn take_missed(&self) -> HashSet<String> {
        self.missed.take()
    }

    /// One that has read these events, and what it is asked to try again.
    #[cfg(test)]
    pub fn with_events(events: Vec<Event>) -> (Self, impl Fn() -> Vec<String>) {
        let (commands, received) = mpsc::channel();
        let runtime = Self {
            commands,
            events: None,
            kept: RefCell::new(events.into()),
            missed: RefCell::default(),
            waiting: Arc::default(),
            handle: None,
        };
        let retried = move || {
            let ids = received.try_iter().filter_map(|command| match command {
                Command::Retry { message_ids, .. } => Some(message_ids),
                _ => None,
            });
            ids.flatten().collect()
        };
        (runtime, retried)
    }

    /// The service refused this message for good. The adapter tells it again with
    /// its own problems.
    pub fn refused(&self, channel_id: &str, message_id: &str, code: &'static str) {
        let _ = self.commands.send(Command::Refused {
            channel_id: channel_id.to_owned(),
            message_id: message_id.to_owned(),
            code,
        });
    }

    /// One that agrees to every stop, and what it is asked in the end.
    #[cfg(test)]
    pub fn recording() -> (Self, impl FnOnce() -> Vec<String>) {
        let (mut runtime, _) = Self::with_events(Vec::new());
        let (commands, received) = mpsc::channel();
        let recorder = thread::spawn(move || {
            let mut asked = Vec::new();
            for command in received {
                asked.push(match command {
                    Command::Stop { reply, .. } => {
                        let _ = reply.send(Ok(()));
                        "stop".to_owned()
                    }
                    Command::StartWhenReady(request) => format!("start {}", request.channel_id),
                    Command::Refused {
                        message_id, code, ..
                    } => format!("{code} {message_id}"),
                    Command::Shutdown => break,
                    _ => "other".to_owned(),
                });
            }
            asked
        });
        let end = commands.clone();
        let asked = move || {
            let _ = end.send(Command::Shutdown);
            recorder.join().expect("recorder")
        };
        runtime.commands = commands;
        (runtime, asked)
    }

    pub fn retry(&self, channel_id: &str, message_ids: Vec<String>) {
        if message_ids.is_empty() {
            return;
        }
        let _ = self.commands.send(Command::Retry {
            channel_id: channel_id.to_owned(),
            message_ids,
        });
    }

    /// A message was ingested: waiting replies may be re-checked immediately.
    pub fn progress(&self, channel_id: &str, completed: Vec<String>) {
        let _ = self.commands.send(Command::Progress {
            channel_id: channel_id.to_owned(),
            completed,
        });
    }

    pub fn try_event(&self) -> Option<Event> {
        let kept = self.kept.borrow_mut().pop_front();
        kept.or_else(|| self.events.as_ref()?.try_recv().ok())
    }

    /// These could not be written. They come first the next time.
    pub fn keep(&self, events: Vec<Event>) {
        self.kept.borrow_mut().extend(events);
    }

    pub fn shutdown(&mut self) {
        self.waiting.fetch_add(1, Ordering::SeqCst);
        let _ = self.commands.send(Command::Shutdown);
        // Nobody reads them any more, and a full line would hold the thread. What
        // was not recorded is found on the share at the next start.
        self.events = None;
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for LegacyRuntime {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn legacy_unavailable() -> ErrorBody {
    ErrorBody::new(
        "service_busy",
        true,
        "The legacy adapter did not answer in time; retry.",
    )
}

fn unknown_channel() -> ErrorBody {
    ErrorBody::new("unknown_channel", false, "The channel does not exist.")
}

fn invalid_parent() -> ErrorBody {
    ErrorBody::new(
        "invalid_parent",
        false,
        "The parent must be an addressed question in this channel.",
    )
}

fn run(commands: Receiver<Command>, events: SyncSender<Event>, waiting: &AtomicUsize) {
    let mut adapters: HashMap<String, Adapter> = HashMap::new();
    let mut later: HashMap<String, (StartRequest, Instant)> = HashMap::new();
    loop {
        loop {
            match commands.try_recv() {
                Ok(Command::Shutdown) | Err(TryRecvError::Disconnected) => {
                    adapters.clear();
                    return;
                }
                Ok(command) => handle_command(command, &mut adapters, &mut later, &events),
                Err(TryRecvError::Empty) => break,
            }
        }
        let now = Instant::now();
        for adapter in adapters.values_mut() {
            // A command comes first. What is left here is due again at once.
            if waiting.load(Ordering::SeqCst) > 0 {
                break;
            }
            if now.duration_since(adapter.last_scan) >= adapter.poll_interval
                && scan(adapter, &events, waiting)
            {
                adapter.last_scan = now;
            }
            if adapter.frozen.is_none()
                && now >= adapter.next_publish_attempt
                && process_publishes(adapter, &events, waiting)
            {
                adapter.next_publish_attempt = now + adapter.poll_interval;
            }
        }
        let mut opened = Vec::new();
        for (channel_id, (request, next)) in &mut later {
            if waiting.load(Ordering::SeqCst) > 0 {
                break;
            }
            if now >= *next {
                *next = now + REOPEN;
                if start_adapter(request.clone(), &mut adapters).is_ok() {
                    opened.push(channel_id.clone());
                }
            }
        }
        for channel_id in opened {
            later.remove(&channel_id);
            let _ = events.send(Event::Resumed { channel_id });
        }
        // With no folder attached there is nothing to do until a command comes.
        let wait = match (adapters.is_empty(), later.is_empty()) {
            (false, _) => TICK,
            (true, false) => REOPEN,
            (true, true) => IDLE,
        };
        match commands.recv_timeout(wait) {
            Ok(Command::Shutdown) | Err(RecvTimeoutError::Disconnected) => {
                adapters.clear();
                return;
            }
            Ok(command) => handle_command(command, &mut adapters, &mut later, &events),
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

fn handle_command(
    command: Command,
    adapters: &mut HashMap<String, Adapter>,
    later: &mut HashMap<String, (StartRequest, Instant)>,
    events: &SyncSender<Event>,
) {
    match command {
        Command::Attach { share, role, reply } => {
            let _ = reply.send(attach_share(&share, &role));
        }
        Command::StartWhenReady(request) => {
            let next = Instant::now() + REOPEN;
            later.insert(request.channel_id.clone(), (request, next));
        }
        Command::Start { request, reply } => {
            // The caller takes a channel that cannot start for stopped.
            later.remove(&request.channel_id);
            let result = start_adapter(request, adapters);
            let _ = reply.send(result);
        }
        Command::Stop {
            channel_id,
            given_up,
            reply,
        } => {
            if !given_up.load(Ordering::SeqCst) {
                adapters.remove(&channel_id);
                later.remove(&channel_id);
            }
            let _ = reply.send(Ok(()));
        }
        Command::Reconcile { channel_id, jobs } => {
            if let Some(adapter) = adapters.get_mut(&channel_id) {
                for job in jobs {
                    if !adapter
                        .publishes
                        .iter()
                        .any(|queued| queued.message_id == job.message_id)
                    {
                        adapter.publishes.push_back(job);
                    }
                }
            }
        }
        Command::Retry {
            channel_id,
            message_ids,
        } => {
            if let Some(adapter) = adapters.get_mut(&channel_id) {
                let now = Instant::now();
                for message_id in message_ids {
                    adapter.seen.remove(&message_id);
                    adapter.last_problem.remove(&message_id);
                    let attempts = adapter
                        .retry_attempts
                        .get(&message_id)
                        .copied()
                        .unwrap_or(0)
                        .saturating_add(1);
                    adapter.retry_attempts.insert(message_id.clone(), attempts);
                    let delay = retry_delay(adapter.poll_interval, attempts);
                    adapter.deferred.insert(message_id, now + delay);
                }
            }
        }
        Command::Refused {
            channel_id,
            message_id,
            code,
        } => {
            if let Some(adapter) = adapters.get_mut(&channel_id) {
                adapter.refused.insert(message_id, code);
            }
        }
        Command::Progress {
            channel_id,
            completed,
        } => {
            if let Some(adapter) = adapters.get_mut(&channel_id) {
                let now = Instant::now();
                for message_id in completed {
                    adapter.deferred.remove(&message_id);
                    adapter.retry_attempts.remove(&message_id);
                }
                // A newly ingested peer message may be the missing parent of a
                // waiting reply: re-check every deferred name on the next scan.
                for deadline in adapter.deferred.values_mut() {
                    *deadline = now;
                }
            }
        }
        Command::Shutdown => {}
    }
    let _ = events;
}

/// A growing, capped re-verification delay for a message waiting on its parent.
fn retry_delay(poll_interval: Duration, attempts: u32) -> Duration {
    let base = poll_interval.max(Duration::from_millis(MIN_POLL_INTERVAL_MS));
    let factor = 1u32 << attempts.min(16);
    base.saturating_mul(factor).min(MAX_RETRY_DELAY)
}

fn start_adapter(
    request: StartRequest,
    adapters: &mut HashMap<String, Adapter>,
) -> Result<(), ErrorBody> {
    // It holds the lock of its role itself, so a second start would refuse it.
    // One that ran into trouble gives the lock back and begins again.
    match adapters.get(&request.channel_id) {
        Some(running) if running.frozen.is_none() => return Ok(()),
        Some(_) => drop(adapters.remove(&request.channel_id)),
        None => {}
    }
    let share_root = match fs::symlink_metadata(&request.share_root) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(ErrorBody::legacy_share_unavailable());
            }
            request.share_root.clone()
        }
        Err(_) => return Err(ErrorBody::legacy_share_unavailable()),
    };
    let channel = read_channel(&share_root)?;
    if channel.channel_id != request.legacy_channel_id {
        return Err(ErrorBody::legacy_channel_mismatch());
    }
    let role_dir = check_role_dir(&share_root, &request.role)?;
    let lock = writer::lock_role(&role_dir).map_err(|failure| match failure {
        writer::LockFailure::Conflict => ErrorBody::legacy_writer_conflict(),
        writer::LockFailure::Invalid => ErrorBody::invalid_request(),
        writer::LockFailure::Io => ErrorBody::legacy_share_unavailable(),
    })?;
    let _ = writer::remove_stale_temps(&role_dir);
    let processed = writer::read_state(&role_dir);
    if request.role_map.owner.is_empty() || request.role_map.infra.is_empty() {
        return Err(ErrorBody::legacy_role_map_conflict());
    }
    let peer_role = peer_role(&request.role).ok_or_else(ErrorBody::legacy_role_map_conflict)?;
    let poll_interval = Duration::from_millis(clamp_poll(request.poll_interval_ms));
    let mut seen: HashSet<String> = request.known.into_iter().collect();
    seen.extend(processed.iter().cloned());
    adapters.insert(
        request.channel_id.clone(),
        Adapter {
            channel_id: request.channel_id,
            share_root,
            role: request.role,
            peer_role,
            legacy_channel_id: request.legacy_channel_id,
            poll_interval,
            _lock: lock,
            seen,
            deferred: HashMap::new(),
            retry_attempts: HashMap::new(),
            last_problem: HashMap::new(),
            refused: HashMap::new(),
            invalid_names_reported: 0,
            publishes: VecDeque::new(),
            processed,
            last_scan: Instant::now() - poll_interval,
            frozen: None,
            next_publish_attempt: Instant::now(),
        },
    );
    Ok(())
}

/// Validate a share for attach. It canonicalises the root, refuses a symlink or
/// a `..` path and reads the descriptor and role directory read-only. It never
/// takes the role lock, removes a temporary or creates anything in the share
/// (S10-R10): only a started adapter writes.
pub fn attach_share(share: &Path, role: &str) -> Result<AttachInfo, ErrorBody> {
    if !matches!(role, ROLE_OWNER | ROLE_INFRA) {
        return Err(ErrorBody::legacy_channel_invalid());
    }
    let share_root = canonical_share(share)?;
    let channel = read_channel(&share_root)?;
    if !channel.roles.iter().any(|name| name == role) {
        return Err(ErrorBody::legacy_channel_invalid());
    }
    check_role_dir(&share_root, role)?;
    Ok(AttachInfo {
        share_root,
        channel_id: channel.channel_id,
        poll_interval_ms: clamp_poll(channel.poll_interval_ms),
    })
}

fn canonical_share(share: &Path) -> Result<PathBuf, ErrorBody> {
    // The service runs in a folder of its own, not where the command was typed.
    if !share.is_absolute() {
        return Err(ErrorBody::invalid_request());
    }
    if share
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(ErrorBody::invalid_request());
    }
    let metadata = match fs::symlink_metadata(share) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(ErrorBody::legacy_share_unavailable());
        }
        Err(_) => return Err(ErrorBody::legacy_share_unavailable()),
    };
    if metadata.file_type().is_symlink() {
        return Err(ErrorBody::invalid_request());
    }
    if !metadata.is_dir() {
        return Err(ErrorBody::invalid_request());
    }
    let canonical = fs::canonicalize(share).map_err(|_| ErrorBody::legacy_share_unavailable())?;
    ipc::refuse_reparse(&canonical, "legacy share").map_err(|_| ErrorBody::invalid_request())?;
    Ok(canonical)
}

fn read_channel(share_root: &Path) -> Result<protocol::Channel, ErrorBody> {
    let path = share_root.join("channel.json");
    if share::is_reparse(&path) {
        return Err(ErrorBody::legacy_channel_invalid());
    }
    let bytes = share::read_file(&path, MAX_CHANNEL_BYTES)
        .map_err(|_| ErrorBody::legacy_channel_invalid())?;
    protocol::parse_channel(&bytes)
}

fn check_role_dir(share_root: &Path, role: &str) -> Result<PathBuf, ErrorBody> {
    let path = share_root.join(role);
    if share::is_reparse(&path) {
        return Err(ErrorBody::invalid_request());
    }
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.is_dir() => Ok(path),
        _ => Err(ErrorBody::legacy_channel_invalid()),
    }
}

fn clamp_poll(value: u64) -> u64 {
    value.clamp(MIN_POLL_INTERVAL_MS, MAX_POLL_INTERVAL_MS)
}

fn peer_role(role: &str) -> Option<&'static str> {
    match role {
        ROLE_OWNER => Some(ROLE_INFRA),
        ROLE_INFRA => Some(ROLE_OWNER),
        _ => None,
    }
}

/// Probe the share read-only. `Err((reason, code))` freezes writes.
fn probe(adapter: &Adapter) -> Result<(), (&'static str, &'static str)> {
    let metadata = match fs::symlink_metadata(&adapter.share_root) {
        Ok(metadata) => metadata,
        Err(_) => return Err((FREEZE_MISSING_MOUNT, "legacy_share_unavailable")),
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err((FREEZE_MISSING_MOUNT, "legacy_share_unavailable"));
    }
    let channel = match read_channel(&adapter.share_root) {
        Ok(channel) => channel,
        Err(_) => return Err((FREEZE_CHANNEL_MISMATCH, "legacy_channel_invalid")),
    };
    if channel.channel_id != adapter.legacy_channel_id {
        return Err((FREEZE_CHANNEL_MISMATCH, "legacy_channel_mismatch"));
    }
    if check_role_dir(&adapter.share_root, &adapter.role).is_err() {
        return Err((FREEZE_MISSING_MOUNT, "legacy_share_unavailable"));
    }
    Ok(())
}

fn freeze(
    adapter: &mut Adapter,
    reason: &'static str,
    code: &'static str,
    events: &SyncSender<Event>,
) {
    if adapter.frozen == Some(reason) {
        return;
    }
    adapter.frozen = Some(reason);
    let _ = events.send(Event::Frozen {
        channel_id: adapter.channel_id.clone(),
        reason,
        code,
    });
}

/// The service shows the last problem of a channel, and forgets it with the next
/// thing that went well. One that is still there is told again.
fn tell_problems_again(adapter: &mut Adapter) {
    adapter.last_problem.clear();
    adapter.invalid_names_reported = 0;
}

/// Tell what is wrong with a message of the peer, unless that was said last.
fn tell_problem(
    adapter: &mut Adapter,
    events: &SyncSender<Event>,
    name: String,
    code: &'static str,
) {
    if adapter.last_problem.insert(name.clone(), code) != Some(code) {
        let _ = events.send(Event::Problem {
            channel_id: adapter.channel_id.clone(),
            code,
            role: Some(adapter.peer_role),
            relative_dir: Some(format!("{}/{}", adapter.peer_role, name)),
        });
    }
}

/// Look for new messages of the peer. It answers false when it left some of them
/// for a command that waits; the ones it read are told.
fn scan(adapter: &mut Adapter, events: &SyncSender<Event>, waiting: &AtomicUsize) -> bool {
    if adapter.frozen.is_some() {
        if probe(adapter).is_ok() {
            adapter.frozen = None;
            adapter.next_publish_attempt = Instant::now();
            tell_problems_again(adapter);
            let _ = events.send(Event::Resumed {
                channel_id: adapter.channel_id.clone(),
            });
        }
        return true;
    }
    if let Err((reason, code)) = probe(adapter) {
        freeze(adapter, reason, code, events);
        return true;
    }
    let peer_dir = adapter.share_root.join(adapter.peer_role);
    let listing = match share::list_dir(&peer_dir) {
        Ok(listing) => {
            // No message has an empty name.
            adapter.last_problem.remove("");
            listing
        }
        Err(error) => {
            let code = match error.kind() {
                std::io::ErrorKind::NotFound => "missing_role_dir",
                _ => "unreadable_role_dir",
            };
            if adapter.last_problem.insert(String::new(), code) != Some(code) {
                let _ = events.send(Event::Problem {
                    channel_id: adapter.channel_id.clone(),
                    code,
                    role: Some(adapter.peer_role),
                    relative_dir: None,
                });
            }
            return true;
        }
    };
    if listing.invalid > 0 {
        if adapter.invalid_names_reported != listing.invalid {
            adapter.invalid_names_reported = listing.invalid;
            // Content-free: a count and the peer role only, never name bytes.
            let _ = events.send(Event::Problem {
                channel_id: adapter.channel_id.clone(),
                code: "invalid_name",
                role: Some(adapter.peer_role),
                relative_dir: None,
            });
        }
    } else {
        adapter.invalid_names_reported = 0;
    }
    let now = Instant::now();
    let mut records = Vec::new();
    let mut complete = true;
    for name in listing.names {
        if name == writer::LOCK_FILE || name == writer::STATE_FILE || share::is_temporary(&name) {
            continue;
        }
        if adapter.seen.contains(&name) {
            if let Some(code) = adapter.refused.get(&name).copied() {
                tell_problem(adapter, events, name, code);
            }
            continue;
        }
        if adapter
            .deferred
            .get(&name)
            .is_some_and(|deadline| now < *deadline)
        {
            continue;
        }
        if records.len() >= MAX_SCAN_MESSAGES {
            break;
        }
        if waiting.load(Ordering::SeqCst) > 0 {
            complete = false;
            break;
        }
        let dir = peer_dir.join(&name);
        match verify_message(adapter, &dir, &name) {
            Ok(record) => {
                adapter.seen.insert(name.clone());
                adapter.deferred.remove(&name);
                adapter.last_problem.remove(&name);
                records.push(record);
            }
            Err(code) => {
                tell_problem(adapter, events, name, code);
            }
        }
    }
    if !records.is_empty() {
        records.sort_by(|left, right| {
            left.created_at
                .cmp(&right.created_at)
                .then_with(|| left.message_id.cmp(&right.message_id))
        });
        tell_problems_again(adapter);
        let _ = events.send(Event::Ingested {
            channel_id: adapter.channel_id.clone(),
            records,
        });
    }
    if complete {
        let _ = events.send(Event::Scanned {
            channel_id: adapter.channel_id.clone(),
            at: crate::server::events::rfc3339_utc(std::time::SystemTime::now()),
        });
    }
    complete
}

/// Check the attachment subset against the F-028 per-file, per-message and byte
/// bounds before quota is reserved or any byte is copied.
fn check_attachment_bounds(files: &[ManifestFile]) -> Result<(), &'static str> {
    if files.len() > spool::MAX_MESSAGE_FILES {
        return Err("attachment_quota_exceeded");
    }
    let mut total = 0u64;
    for file in files {
        if file.size_bytes > spool::MAX_FILE_BYTES {
            return Err("attachment_too_large");
        }
        total = total.saturating_add(file.size_bytes);
    }
    if total > spool::MAX_MESSAGE_BYTES {
        return Err("attachment_quota_exceeded");
    }
    Ok(())
}

fn verify_message(adapter: &Adapter, dir: &Path, name: &str) -> Result<IngestRecord, &'static str> {
    if share::is_reparse(dir) {
        return Err("symlink_refused");
    }
    match fs::symlink_metadata(dir) {
        Ok(metadata) if metadata.is_dir() => {}
        _ => return Err("unexpected_entry"),
    }
    let message_path = dir.join("message.json");
    if share::is_reparse(&message_path) {
        return Err("symlink_refused");
    }
    let message_bytes = share::read_regular(&message_path, MAX_CHANNEL_BYTES)
        .map_err(|_| "unreadable_message_json")?;
    let message = protocol::parse_message(&message_bytes)?;
    if message.message_id != name {
        return Err("id_mismatch");
    }
    if message.sender_role != adapter.peer_role {
        return Err("invalid_sender_role");
    }
    if message.recipient_role != adapter.role {
        return Err("invalid_recipient_role");
    }
    if matches!(message.body_file.as_str(), "message.json" | "manifest.json") {
        return Err("invalid_body_file");
    }

    let manifest_path = dir.join("manifest.json");
    if share::is_reparse(&manifest_path) {
        return Err("symlink_refused");
    }
    let manifest_bytes = share::read_regular(&manifest_path, MAX_MANIFEST_BYTES)
        .map_err(|_| "unreadable_manifest")?;
    let manifest: Manifest = protocol::parse_manifest(&manifest_bytes)?;

    let mut actual = Vec::new();
    let listing = share::list_dir(dir).map_err(|_| "unreadable_message_dir")?;
    if listing.invalid > 0 {
        return Err("invalid_name");
    }
    for entry in listing.names {
        if entry == "manifest.json" {
            continue;
        }
        let path = dir.join(&entry);
        if share::is_reparse(&path) {
            return Err("symlink_refused");
        }
        match fs::metadata(&path) {
            Ok(metadata) if metadata.is_file() => actual.push(entry),
            _ => return Err("unexpected_entry"),
        }
    }
    for entry in &actual {
        if !manifest.files.iter().any(|file| &file.name == entry) {
            return Err("missing_entry");
        }
    }
    for file in &manifest.files {
        if !actual.iter().any(|entry| entry == &file.name) {
            return Err("missing_file");
        }
    }
    let entries = manifest.entries();
    if attachments::manifest_digest(&entries) != manifest.manifest_digest {
        return Err("manifest_digest_mismatch");
    }
    let message_entry = manifest
        .files
        .iter()
        .find(|file| file.name == "message.json")
        .ok_or("missing_file")?;
    if message_entry.size_bytes != message_bytes.len() as u64
        || message_entry.sha256 != hex_sha(&message_bytes)
    {
        return Err("digest_mismatch");
    }

    // Bound the attachment subset before reading a body or reserving quota. A
    // peer manifest naming a huge or numerous file set is refused here, so the
    // service never copies a byte for it (F-054 review).
    let attachment_files: Vec<ManifestFile> = manifest
        .files
        .iter()
        .filter(|file| file.name != "message.json" && file.name != message.body_file)
        .cloned()
        .collect();
    check_attachment_bounds(&attachment_files)?;

    let body_path = share::join(dir, &message.body_file);
    if share::is_reparse(&body_path) {
        return Err("symlink_refused");
    }
    let body_bytes =
        share::read_regular(&body_path, BODY_BYTES as u64).map_err(|_| "unreadable_body")?;
    let body_entry = manifest
        .files
        .iter()
        .find(|file| file.name == message.body_file)
        .ok_or("missing_file")?;
    if body_entry.size_bytes != body_bytes.len() as u64 || body_entry.sha256 != hex_sha(&body_bytes)
    {
        return Err("digest_mismatch");
    }
    let body = String::from_utf8(body_bytes).map_err(|_| "invalid_body_encoding")?;

    let canonical_dir = fs::canonicalize(dir).map_err(|_| "unreadable_message_dir")?;
    let mut attachments_out = Vec::new();
    let mut subset_entries = Vec::new();
    for (offset, file) in attachment_files.iter().enumerate() {
        let path = dir.join(&file.name);
        if share::is_reparse(&path) {
            return Err("symlink_refused");
        }
        let metadata = fs::symlink_metadata(&path).map_err(|_| "unreadable_file")?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err("unexpected_entry");
        }
        if metadata.len() != file.size_bytes {
            return Err("size_mismatch");
        }
        let canonical = fs::canonicalize(&path).map_err(|_| "unreadable_file")?;
        if !canonical.starts_with(&canonical_dir) {
            return Err("unexpected_entry");
        }
        let index = offset as u32 + 1;
        subset_entries.push(ManifestEntry::new(
            String::new(),
            index,
            file.name.clone(),
            file.size_bytes,
            file.sha256.clone(),
        ));
        attachments_out.push(IngestAttachment {
            index,
            name: file.name.clone(),
            size_bytes: file.size_bytes,
            sha256: file.sha256.clone(),
            source: SourceInfo {
                canonical,
                size: metadata.len(),
                mtime: metadata.modified().ok(),
            },
        });
    }
    let attachment_manifest_digest = if subset_entries.is_empty() {
        None
    } else {
        Some(attachments::manifest_digest(&subset_entries))
    };
    Ok(IngestRecord {
        message_id: message.message_id,
        thread_id: message.thread_id,
        parent_id: message.parent_id,
        kind: message.kind,
        subject: message.subject,
        body,
        requires_response: message.requires_response,
        created_at: message.created_at,
        sender_role: message.sender_role,
        recipient_role: message.recipient_role,
        share_manifest_digest: manifest.manifest_digest,
        attachment_manifest_digest,
        attachments: attachments_out,
    })
}

fn copy_verified(
    source: &Path,
    temp: &Path,
    final_path: &Path,
    expected_size: u64,
    expected_sha256: &str,
) -> Result<(), &'static str> {
    match fs::symlink_metadata(source) {
        Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => {}
        Ok(_) => return Err("symlink_refused"),
        Err(_) => return Err("unreadable_file"),
    }
    let mut input = File::open(source).map_err(|_| "unreadable_file")?;
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut output = options.open(temp).map_err(|_| "io_error")?;
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    let mut buffer = [0u8; COPY_CHUNK];
    loop {
        let read = input.read(&mut buffer).map_err(|_| "io_error")?;
        if read == 0 {
            break;
        }
        total = total.saturating_add(read as u64);
        if total > expected_size {
            let _ = fs::remove_file(temp);
            return Err("size_mismatch");
        }
        hasher.update(&buffer[..read]);
        output.write_all(&buffer[..read]).map_err(|_| "io_error")?;
    }
    if total != expected_size {
        let _ = fs::remove_file(temp);
        return Err("size_mismatch");
    }
    let sha256 = format!("{:x}", hasher.finalize());
    if sha256 != expected_sha256 {
        let _ = fs::remove_file(temp);
        return Err("digest_mismatch");
    }
    output.flush().map_err(|_| "io_error")?;
    output.sync_all().map_err(|_| "io_error")?;
    drop(output);
    if fs::rename(temp, final_path).is_err() {
        let _ = fs::remove_file(temp);
        return Err("io_error");
    }
    if let Some(parent) = final_path.parent()
        && writer::fsync_dir(parent).is_err()
    {
        return Err("io_error");
    }
    Ok(())
}

/// Write what waits for the share. It answers false when it left some of it for a
/// command that waits.
fn process_publishes(
    adapter: &mut Adapter,
    events: &SyncSender<Event>,
    waiting: &AtomicUsize,
) -> bool {
    while let Some(job) = adapter.publishes.front().cloned() {
        if waiting.load(Ordering::SeqCst) > 0 {
            return false;
        }
        tell_problems_again(adapter);
        match publish_one(adapter, &job) {
            Ok(()) => {
                adapter.publishes.pop_front();
                if !adapter.processed.contains(&job.message_id) {
                    adapter.processed.push(job.message_id.clone());
                    if adapter.processed.len() > MAX_PROCESSED_IDS {
                        adapter.processed.remove(0);
                    }
                }
                let now = crate::server::events::rfc3339_utc(std::time::SystemTime::now());
                let _ = writer::write_state(
                    &adapter.share_root.join(&adapter.role),
                    &adapter.processed,
                    &now,
                );
                let told = events.send(Event::Published {
                    channel_id: adapter.channel_id.clone(),
                    message_id: job.message_id,
                });
                if told.is_err() {
                    return true;
                }
            }
            Err(PublishFailure::Collision) => {
                adapter.publishes.pop_front();
                let told = events.send(Event::PublishFailed {
                    channel_id: adapter.channel_id.clone(),
                    message_id: job.message_id,
                    class: "id_collision",
                    permanent: true,
                });
                if told.is_err() {
                    return true;
                }
            }
            Err(PublishFailure::Permanent(class)) => {
                adapter.publishes.pop_front();
                let told = events.send(Event::PublishFailed {
                    channel_id: adapter.channel_id.clone(),
                    message_id: job.message_id,
                    class,
                    permanent: true,
                });
                if told.is_err() {
                    return true;
                }
            }
            Err(PublishFailure::Transient(class)) => {
                let _ = events.send(Event::PublishFailed {
                    channel_id: adapter.channel_id.clone(),
                    message_id: job.message_id,
                    class,
                    permanent: false,
                });
                break;
            }
        }
    }
    true
}

enum PublishFailure {
    Collision,
    Permanent(&'static str),
    Transient(&'static str),
}

fn publish_one(adapter: &Adapter, job: &PublishJob) -> Result<(), PublishFailure> {
    let role_dir = adapter.share_root.join(&adapter.role);
    let temp =
        writer::create_temporary(&role_dir).map_err(|_| PublishFailure::Transient("io_error"))?;
    let result = build_publication(adapter, job, &temp);
    match result {
        Ok(()) => {}
        Err(failure) => {
            let _ = fs::remove_dir_all(&temp);
            return Err(failure);
        }
    }
    let target = role_dir.join(&job.message_id);
    match writer::publish_directory(&temp, &target) {
        Ok(()) => Ok(()),
        Err(writer::PublishFailure::Collision) => {
            // The service may have ended after the folder was published and
            // before that was written down.
            let own = same_manifest(&temp, &target);
            let _ = fs::remove_dir_all(&temp);
            if own {
                Ok(())
            } else {
                Err(PublishFailure::Collision)
            }
        }
        Err(writer::PublishFailure::Io) => {
            let _ = fs::remove_dir_all(&temp);
            Err(PublishFailure::Transient("io_error"))
        }
    }
}

/// Whether both folders hold the same message. The manifest has the checksum of
/// every file.
fn same_manifest(built: &Path, found: &Path) -> bool {
    let read = |folder: &Path| {
        let path = folder.join("manifest.json");
        if share::is_reparse(folder) || share::is_reparse(&path) {
            return None;
        }
        share::read_regular(&path, MAX_MANIFEST_BYTES).ok()
    };
    read(built).is_some_and(|manifest| read(found) == Some(manifest))
}

/// Whether the older client keeps something of its own in a file of this name,
/// next to the attachments of a message.
pub(crate) fn is_protocol_file(name: &str) -> bool {
    ["message.json", "body.txt", "manifest.json"]
        .iter()
        .any(|reserved| name.eq_ignore_ascii_case(reserved))
}

fn build_publication(
    adapter: &Adapter,
    job: &PublishJob,
    temp: &Path,
) -> Result<(), PublishFailure> {
    for attachment in &job.attachments {
        if is_protocol_file(&attachment.name) {
            return Err(PublishFailure::Permanent("attachment_name_collision"));
        }
    }
    let message = json!({
        "message_id": job.message_id,
        "thread_id": job.thread_id,
        "parent_id": job.parent_id,
        "sender_role": job.sender_role,
        "recipient_role": job.recipient_role,
        "kind": job.kind,
        "subject": job.subject,
        "requires_response": job.requires_response,
        "created_at": job.created_at,
        "body_file": "body.txt",
    })
    .to_string();
    writer::write_file_synced(&temp.join("message.json"), message.as_bytes())
        .map_err(|_| PublishFailure::Transient("io_error"))?;
    writer::write_file_synced(&temp.join("body.txt"), job.body.as_bytes())
        .map_err(|_| PublishFailure::Transient("io_error"))?;
    let mut files = vec![
        (
            "message.json".to_owned(),
            message.len() as u64,
            hex_sha(message.as_bytes()),
        ),
        (
            "body.txt".to_owned(),
            job.body.len() as u64,
            hex_sha(job.body.as_bytes()),
        ),
    ];
    for attachment in &job.attachments {
        copy_verified(
            &attachment.path,
            &temp.join(format!(".copy-{}", Uuid::new_v4())),
            &temp.join(&attachment.name),
            attachment.size_bytes,
            &attachment.sha256,
        )
        .map_err(|code| match code {
            "digest_mismatch" | "size_mismatch" => PublishFailure::Permanent(code),
            "unreadable_file" => PublishFailure::Permanent("missing_attachment"),
            _ => PublishFailure::Transient("io_error"),
        })?;
        files.push((
            attachment.name.clone(),
            attachment.size_bytes,
            attachment.sha256.clone(),
        ));
    }
    let entries: Vec<ManifestEntry> = files
        .iter()
        .enumerate()
        .map(|(offset, (name, size_bytes, sha256))| {
            ManifestEntry::new(
                String::new(),
                (offset + 1) as u32,
                name.clone(),
                *size_bytes,
                sha256.clone(),
            )
        })
        .collect();
    let manifest = json!({
        "files": files
            .iter()
            .map(|(name, size_bytes, sha256)| json!({
                "name": name,
                "size_bytes": size_bytes,
                "sha256": sha256,
            }))
            .collect::<Vec<_>>(),
        "manifest_digest": attachments::manifest_digest(&entries),
    })
    .to_string();
    writer::write_file_synced(&temp.join("manifest.json"), manifest.as_bytes())
        .map_err(|_| PublishFailure::Transient("io_error"))?;
    let _ = adapter;
    Ok(())
}

fn hex_sha(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// True when the channel has a legacy attachment row.
pub fn is_attached(connection: &Connection, channel_id: &str) -> Result<bool, ErrorBody> {
    connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM legacy_attachments WHERE channel_id = ?1)",
            params![channel_id],
            |row| row.get(0),
        )
        .map_err(|_| crate::bindings::journal_error())
}

/// True while the share is another copy of the channel's history. After a
/// cutover it is out of use, and may be gone.
pub fn share_in_use(connection: &Connection, channel_id: &str) -> Result<bool, ErrorBody> {
    connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM legacy_attachments
                           WHERE channel_id = ?1 AND state <> 'retired')",
            params![channel_id],
            |row| row.get(0),
        )
        .map_err(|_| crate::bindings::journal_error())
}

/// The messages the attached share holds too: read from it, imported from it or
/// already published to it. Any other message exists only on this device, also
/// one from a share the channel was attached to before.
pub fn messages_on_share(
    connection: &Connection,
    channel_id: &str,
) -> Result<HashSet<String>, ErrorBody> {
    connection
        .prepare(
            "WITH share AS (SELECT legacy_channel_id AS id FROM legacy_attachments
                            WHERE channel_id = ?1)
             SELECT message_id FROM legacy_ingest
                   WHERE channel_id = ?1 AND share_channel_id = (SELECT id FROM share)
             UNION SELECT i.message_id FROM legacy_import_messages i
                   JOIN legacy_import_batches b ON b.batch_id = i.batch_id
                   WHERE i.channel_id = ?1 AND b.legacy_channel_id = (SELECT id FROM share)
             UNION SELECT message_id FROM legacy_publish
                   WHERE channel_id = ?1 AND state = 'published'
                     AND share_channel_id = (SELECT id FROM share)",
        )
        .and_then(|mut statement| {
            statement
                .query_map(params![channel_id], |row| row.get(0))?
                .collect()
        })
        .map_err(|_| crate::bindings::journal_error())
}

/// True when any channel on this device has a legacy attachment row.
pub fn any_attachment(connection: &Connection) -> Result<bool, ErrorBody> {
    connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM legacy_attachments)",
            [],
            |row| row.get(0),
        )
        .map_err(|_| crate::bindings::journal_error())
}

/// Read one attachment row, if present.
pub fn attachment(
    connection: &Connection,
    channel_id: &str,
) -> Result<Option<AttachmentRow>, ErrorBody> {
    let row = connection
        .query_row(
            "SELECT a.channel_id, c.name, a.share_root, a.role, a.role_map_json,
                    a.legacy_channel_id, a.protocol_version, a.poll_interval_ms,
                    a.state, a.freeze_reason
             FROM legacy_attachments a
             JOIN channels c ON c.channel_id = a.channel_id
             WHERE a.channel_id = ?1",
            params![channel_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, i64>(6)?,
                    row.get::<_, i64>(7)?,
                    row.get::<_, String>(8)?,
                    row.get::<_, Option<String>>(9)?,
                ))
            },
        )
        .optional()
        .map_err(|_| crate::bindings::journal_error())?;
    let Some((
        channel_id,
        channel,
        share_root,
        role,
        role_map_json,
        legacy_channel_id,
        protocol_version,
        poll_interval_ms,
        state,
        freeze_reason,
    )) = row
    else {
        return Ok(None);
    };
    let role_map =
        RoleMap::parse_json(&role_map_json).ok_or_else(ErrorBody::legacy_role_map_conflict)?;
    Ok(Some(AttachmentRow {
        channel_id,
        channel,
        share_root: PathBuf::from(share_root),
        role,
        role_map,
        legacy_channel_id,
        protocol_version,
        poll_interval_ms: poll_interval_ms.max(0) as u64,
        state,
        freeze_reason,
    }))
}

/// The capability block for one channel.
pub fn feature_value(connection: &Connection, channel_id: &str) -> Value {
    let row = attachment(connection, channel_id).ok().flatten();
    match row {
        Some(row) if row.state != STATE_RETIRED => json!({
            "enabled": true,
            "role": row.role,
            "protocol_version": 1,
            "capabilities": CAPABILITIES,
            "unsupported": UNSUPPORTED,
        }),
        _ => json!({"enabled": false}),
    }
}

/// Insert one pending publish row inside the caller's message transaction. With
/// no attachment the call is a no-op. An unmapped recipient, or a sender that is
/// not the agent of this device's role, is refused before the local message
/// commits, so the local and share views cannot diverge.
pub fn enqueue_publication(
    transaction: &Transaction<'_>,
    channel_id: &str,
    message_id: &str,
) -> Result<(), ErrorBody> {
    let Some(row) = attachment_on(transaction, channel_id)? else {
        return Ok(());
    };
    // After the cutover this is a plain local channel. Going back brings the
    // messages of that time into the queue.
    if row.state == STATE_RETIRED {
        return Ok(());
    }
    let (kind, parent_id, sender_agent_id, recipient_agent_id): (
        String,
        Option<String>,
        String,
        Option<String>,
    ) = transaction
        .query_row(
            "SELECT kind, parent_id, sender_agent_id, recipient_agent_id FROM messages
             WHERE channel_id = ?1 AND message_id = ?2",
            params![channel_id, message_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()
        .map_err(|_| crate::bindings::journal_error())?
        .ok_or_else(crate::bindings::journal_error)?;
    // This device writes only the folder of its own role. A message of the other
    // one in there makes the whole share invalid for its readers.
    if role_for_agent(transaction, channel_id, &row.role_map, &sender_agent_id)?
        != Some(row.role.as_str())
    {
        return Err(ErrorBody::legacy_role_map_conflict());
    }
    let _recipient_role = recipient_role_for(
        transaction,
        channel_id,
        &row.role_map,
        &kind,
        parent_id.as_deref(),
        &sender_agent_id,
        recipient_agent_id.as_deref(),
    )?;
    transaction
        .execute(
            "INSERT OR IGNORE INTO legacy_publish
             (channel_id, message_id, state, attempts, last_error, created_at, updated_at)
             SELECT channel_id, message_id, 'pending', 0, NULL, created_at,
                    strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             FROM messages WHERE channel_id = ?1 AND message_id = ?2",
            params![channel_id, message_id],
        )
        .map_err(|_| crate::bindings::journal_error())?;
    Ok(())
}

fn attachment_on(
    transaction: &Transaction<'_>,
    channel_id: &str,
) -> Result<Option<AttachmentRow>, ErrorBody> {
    let row = transaction
        .query_row(
            "SELECT a.channel_id, c.name, a.share_root, a.role, a.role_map_json,
                    a.legacy_channel_id, a.protocol_version, a.poll_interval_ms,
                    a.state, a.freeze_reason
             FROM legacy_attachments a
             JOIN channels c ON c.channel_id = a.channel_id
             WHERE a.channel_id = ?1",
            params![channel_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, i64>(6)?,
                    row.get::<_, i64>(7)?,
                    row.get::<_, String>(8)?,
                    row.get::<_, Option<String>>(9)?,
                ))
            },
        )
        .optional()
        .map_err(|_| crate::bindings::journal_error())?;
    let Some((
        channel_id,
        channel,
        share_root,
        role,
        role_map_json,
        legacy_channel_id,
        protocol_version,
        poll_interval_ms,
        state,
        freeze_reason,
    )) = row
    else {
        return Ok(None);
    };
    let role_map =
        RoleMap::parse_json(&role_map_json).ok_or_else(ErrorBody::legacy_role_map_conflict)?;
    Ok(Some(AttachmentRow {
        channel_id,
        channel,
        share_root: PathBuf::from(share_root),
        role,
        role_map,
        legacy_channel_id,
        protocol_version,
        poll_interval_ms: poll_interval_ms.max(0) as u64,
        state,
        freeze_reason,
    }))
}

/// The share of a stopped channel is neither read nor written.
pub fn set_idle(connection: &Connection, channel_id: &str) -> Result<(), ErrorBody> {
    connection
        .execute(
            "UPDATE legacy_attachments
             SET state = 'idle', updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             WHERE channel_id = ?1",
            [channel_id],
        )
        .map(|_| ())
        .map_err(|_| crate::bindings::journal_error())
}

fn role_for_agent(
    connection: &Connection,
    channel_id: &str,
    role_map: &RoleMap,
    agent_id: &str,
) -> Result<Option<&'static str>, ErrorBody> {
    let name: Option<String> = connection
        .query_row(
            "SELECT display_name FROM memberships
             WHERE channel_id = ?1 AND agent_id = ?2",
            params![channel_id, agent_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| crate::bindings::journal_error())?;
    Ok(name.and_then(|name| role_map.role_for_name(&name)))
}

/// Resolve the peer role a locally committed message is addressed to. A status
/// is a broadcast to the only peer role. A parented message is addressed to
/// the other party in its thread: the parent's sender role when that is not the
/// new sender, otherwise the parent's recipient role. A top-level message is
/// addressed to the role mapped to its recipient agent.
fn recipient_role_for(
    connection: &Connection,
    channel_id: &str,
    role_map: &RoleMap,
    kind: &str,
    parent_id: Option<&str>,
    sender_agent_id: &str,
    recipient_agent_id: Option<&str>,
) -> Result<&'static str, ErrorBody> {
    let sender_role = role_for_agent(connection, channel_id, role_map, sender_agent_id)?
        .ok_or_else(ErrorBody::legacy_role_map_conflict)?;
    if kind == crate::threads::STATUS {
        return peer_role(sender_role).ok_or_else(ErrorBody::legacy_role_map_conflict);
    }
    if let Some(parent_id) = parent_id {
        let parent: (String, Option<String>) = connection
            .query_row(
                "SELECT sender_agent_id, recipient_agent_id FROM messages
                 WHERE channel_id = ?1 AND message_id = ?2",
                params![channel_id, parent_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|_| crate::bindings::journal_error())?
            .ok_or_else(invalid_parent)?;
        let parent_sender_role = role_for_agent(connection, channel_id, role_map, &parent.0)?;
        if let Some(parent_sender_role) = parent_sender_role
            && parent_sender_role != sender_role
        {
            return Ok(parent_sender_role);
        }
        let parent_recipient_role = match parent.1.as_deref() {
            Some(agent_id) => role_for_agent(connection, channel_id, role_map, agent_id)?,
            None => None,
        };
        if let Some(parent_recipient_role) = parent_recipient_role
            && parent_recipient_role != sender_role
        {
            return Ok(parent_recipient_role);
        }
        return Err(ErrorBody::legacy_role_map_conflict());
    }
    let Some(recipient_agent_id) = recipient_agent_id else {
        return Err(ErrorBody::legacy_role_map_conflict());
    };
    let recipient_role = role_for_agent(connection, channel_id, role_map, recipient_agent_id)?
        .ok_or_else(ErrorBody::legacy_role_map_conflict)?;
    if recipient_role == sender_role {
        return Err(ErrorBody::legacy_role_map_conflict());
    }
    Ok(recipient_role)
}

/// `None` for a message that has no place in the share. That it could not be read
/// says nothing about that.
fn unless_unmapped(
    role: Result<&'static str, ErrorBody>,
) -> Result<Option<&'static str>, ErrorBody> {
    match role {
        Ok(role) => Ok(Some(role)),
        Err(error) if matches!(error.code, "legacy_role_map_conflict" | "invalid_parent") => {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// Recompute the legacy manifest digest the writer published for one journal
/// message, from the journal fields and the role map (S10-R8). The reconstruction
/// uses the same `message.json` shape, body bytes and ordered attachment list as
/// `build_publication`, so the digest is comparable with a verified share
/// manifest. `None` means the message or one of its roles cannot be resolved, so
/// the caller treats the evidence as absent.
#[allow(clippy::type_complexity)]
pub fn published_manifest_digest(
    connection: &Connection,
    channel_id: &str,
    message_id: &str,
    role_map: &RoleMap,
) -> Result<Option<String>, ErrorBody> {
    let row: Option<(
        String,
        Option<String>,
        String,
        String,
        String,
        i64,
        String,
        String,
        Option<String>,
    )> = connection
        .query_row(
            "SELECT thread_id, parent_id, kind, subject, body, requires_response,
                    created_at, sender_agent_id, recipient_agent_id
             FROM messages WHERE channel_id = ?1 AND message_id = ?2",
            params![channel_id, message_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                    row.get(8)?,
                ))
            },
        )
        .optional()
        .map_err(|_| crate::bindings::journal_error())?;
    let Some((
        thread_id,
        parent_id,
        kind,
        subject,
        body,
        requires_response,
        created_at,
        sender_agent_id,
        recipient_agent_id,
    )) = row
    else {
        return Ok(None);
    };
    let Some(sender_role) = role_for_agent(connection, channel_id, role_map, &sender_agent_id)?
    else {
        return Ok(None);
    };
    let Some(recipient_role) = unless_unmapped(recipient_role_for(
        connection,
        channel_id,
        role_map,
        &kind,
        parent_id.as_deref(),
        &sender_agent_id,
        recipient_agent_id.as_deref(),
    ))?
    else {
        return Ok(None);
    };
    let message_json = json!({
        "message_id": message_id,
        "thread_id": thread_id,
        "parent_id": parent_id,
        "sender_role": sender_role,
        "recipient_role": recipient_role,
        "kind": kind,
        "subject": subject,
        "requires_response": requires_response != 0,
        "created_at": created_at,
        "body_file": "body.txt",
    })
    .to_string();
    let mut files: Vec<(String, u64, String)> = vec![
        (
            "message.json".to_owned(),
            message_json.len() as u64,
            hex_sha(message_json.as_bytes()),
        ),
        (
            "body.txt".to_owned(),
            body.len() as u64,
            hex_sha(body.as_bytes()),
        ),
    ];
    let mut statement = connection
        .prepare(
            "SELECT name, size_bytes, sha256 FROM message_attachments
             WHERE channel_id = ?1 AND message_id = ?2 AND spool_id IS NOT NULL
             ORDER BY attachment_index",
        )
        .map_err(|_| crate::bindings::journal_error())?;
    let rows = statement
        .query_map(params![channel_id, message_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .map_err(|_| crate::bindings::journal_error())?;
    for row in rows {
        let (name, size_bytes, sha256) = row.map_err(|_| crate::bindings::journal_error())?;
        files.push((name, size_bytes.max(0) as u64, sha256));
    }
    let entries: Vec<ManifestEntry> = files
        .iter()
        .enumerate()
        .map(|(offset, (name, size_bytes, sha256))| {
            ManifestEntry::new(
                String::new(),
                (offset + 1) as u32,
                name.clone(),
                *size_bytes,
                sha256.clone(),
            )
        })
        .collect();
    Ok(Some(attachments::manifest_digest(&entries)))
}

/// True when the journal already holds this share message with matching legacy
/// evidence: a live ingest row, an import provenance row with the same digest and
/// timestamp, or a published local message whose recomputed digest matches
/// (S10-R8). A message present without such evidence is a real collision.
fn existing_matches(
    connection: &Connection,
    channel_id: &str,
    role_map: &RoleMap,
    message_id: &str,
    share_digest: &str,
    created_at: &str,
) -> Result<bool, ErrorBody> {
    if let Some(Some(existing)) = ingest_digest(connection, channel_id, message_id)?
        && existing == share_digest
    {
        return Ok(true);
    }
    let import: Option<(Option<String>, String)> = connection
        .query_row(
            "SELECT manifest_digest, legacy_created_at FROM legacy_import_messages
             WHERE channel_id = ?1 AND legacy_message_id = ?2",
            params![channel_id, message_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| crate::bindings::journal_error())?;
    if let Some((Some(digest), legacy_created_at)) = import
        && digest == share_digest
        && legacy_created_at == created_at
    {
        return Ok(true);
    }
    let published: i64 = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM legacy_publish
             WHERE channel_id = ?1 AND message_id = ?2 AND state = 'published')",
            params![channel_id, message_id],
            |row| row.get(0),
        )
        .map_err(|_| crate::bindings::journal_error())?;
    if published != 0
        && let Some(digest) =
            published_manifest_digest(connection, channel_id, message_id, role_map)?
        && digest == share_digest
    {
        return Ok(true);
    }
    Ok(false)
}

/// Record that a message could not be written to the share. One that a detach
/// closed in the meantime stays closed, and one that is held stays held.
pub fn publish_failed(
    connection: &Connection,
    channel_id: &str,
    message_id: &str,
    class: &str,
    permanent: bool,
) -> Result<(), ErrorBody> {
    connection
        .execute(
            "UPDATE legacy_publish
             SET state = CASE WHEN ?4 THEN 'failed' ELSE state END,
                 attempts = attempts + 1, last_error = ?3,
                 updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             WHERE channel_id = ?1 AND message_id = ?2 AND state IN ('pending','held')",
            params![channel_id, message_id, class, permanent],
        )
        .map_err(|_| crate::bindings::journal_error())?;
    Ok(())
}

/// The pending publish jobs for one channel, with spool paths. All of them at
/// start and after a freeze resumes, so no committed message is lost from the
/// share, or `only` the one that was just committed.
pub fn pending_publish_jobs(
    connection: &Connection,
    channel_id: &str,
    spool_root: &Path,
    only: Option<&str>,
) -> Result<Vec<PublishJob>, ErrorBody> {
    let Some(att) = attachment(connection, channel_id)? else {
        return Ok(Vec::new());
    };
    let one = if only.is_some() { "=" } else { "IS NOT" };
    let mut statement = connection
        .prepare(&format!(
            "SELECT p.message_id, m.thread_id, m.parent_id, m.kind, m.subject, m.body,
                    m.requires_response, m.created_at, m.sender_agent_id, m.recipient_agent_id
             FROM legacy_publish p
             JOIN messages m ON m.channel_id = p.channel_id AND m.message_id = p.message_id
             WHERE p.channel_id = ?1 AND p.message_id {one} ?2
               AND p.state IN ('pending','held')
             ORDER BY p.rowid"
        ))
        .map_err(|_| crate::bindings::journal_error())?;
    let rows = statement
        .query_map(params![channel_id, only], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, String>(8)?,
                row.get::<_, Option<String>>(9)?,
            ))
        })
        .map_err(|_| crate::bindings::journal_error())?;
    let mut jobs = Vec::new();
    for row in rows {
        let (
            message_id,
            thread_id,
            parent_id,
            kind,
            subject,
            body,
            requires_response,
            created_at,
            sender_agent_id,
            recipient_agent_id,
        ) = row.map_err(|_| crate::bindings::journal_error())?;
        let sender_role = role_for_agent(connection, channel_id, &att.role_map, &sender_agent_id)?;
        if sender_role != Some(att.role.as_str()) {
            continue;
        }
        let Some(recipient_role) = unless_unmapped(recipient_role_for(
            connection,
            channel_id,
            &att.role_map,
            &kind,
            parent_id.as_deref(),
            &sender_agent_id,
            recipient_agent_id.as_deref(),
        ))?
        else {
            continue;
        };
        let attachments = publish_attachments(connection, channel_id, &message_id, spool_root)?;
        jobs.push(PublishJob {
            channel_id: channel_id.to_owned(),
            message_id,
            thread_id,
            parent_id,
            kind,
            subject,
            body,
            requires_response: requires_response != 0,
            created_at,
            sender_role: att.role.clone(),
            recipient_role: recipient_role.to_owned(),
            attachments,
        });
    }
    Ok(jobs)
}

fn publish_attachments(
    connection: &Connection,
    channel_id: &str,
    message_id: &str,
    spool_root: &Path,
) -> Result<Vec<PublishAttachment>, ErrorBody> {
    let mut statement = connection
        .prepare(
            "SELECT name, size_bytes, sha256, spool_id
             FROM message_attachments
             WHERE channel_id = ?1 AND message_id = ?2 AND spool_id IS NOT NULL
             ORDER BY attachment_index",
        )
        .map_err(|_| crate::bindings::journal_error())?;
    let rows = statement
        .query_map(params![channel_id, message_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })
        .map_err(|_| crate::bindings::journal_error())?;
    let mut attachments = Vec::new();
    for row in rows {
        let (name, size_bytes, sha256, spool_id) =
            row.map_err(|_| crate::bindings::journal_error())?;
        attachments.push(PublishAttachment {
            name,
            path: spool_root.join(spool_id),
            size_bytes: size_bytes.max(0) as u64,
            sha256,
        });
    }
    Ok(attachments)
}

/// The result of applying one ingested record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IngestOutcome {
    Applied {
        inserted: bool,
        recipient_agent_id: Option<String>,
    },
    /// The parent or thread root is not local yet; ask the runtime to retry.
    Retry,
}

/// The pre-copy classification of a verified peer message. It lets the service
/// avoid reserving quota or copying bytes for a message that will not insert.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IngestPreflight {
    Ready,
    Retry,
    Duplicate,
    Conflict,
}

fn message_exists(
    connection: &Connection,
    channel_id: &str,
    message_id: &str,
) -> Result<bool, ErrorBody> {
    connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM messages
             WHERE channel_id = ?1 AND message_id = ?2)",
            params![channel_id, message_id],
            |row| row.get(0),
        )
        .map_err(|_| crate::bindings::journal_error())
}

fn ingest_digest(
    connection: &Connection,
    channel_id: &str,
    message_id: &str,
) -> Result<Option<Option<String>>, ErrorBody> {
    connection
        .query_row(
            "SELECT manifest_digest FROM legacy_ingest
             WHERE channel_id = ?1 AND legacy_message_id = ?2",
            params![channel_id, message_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .map_err(|_| crate::bindings::journal_error())
}

/// Classify a verified message before any quota reservation or copy. A message
/// whose ID collides with an existing row but has no matching legacy evidence is
/// a conflict and is never overwritten (S10-R6, S10-R8).
pub fn preflight_ingest(
    connection: &Connection,
    channel_id: &str,
    role_map: &RoleMap,
    record: &IngestRecord,
) -> Result<IngestPreflight, ErrorBody> {
    if let Some(parent_id) = record.parent_id.as_deref()
        && !message_exists(connection, channel_id, parent_id)?
    {
        return Ok(IngestPreflight::Retry);
    }
    if record.thread_id != record.message_id
        && !message_exists(connection, channel_id, &record.thread_id)?
    {
        return Ok(IngestPreflight::Retry);
    }
    if message_exists(connection, channel_id, &record.message_id)? {
        return Ok(
            if existing_matches(
                connection,
                channel_id,
                role_map,
                &record.message_id,
                &record.share_manifest_digest,
                &record.created_at,
            )? {
                IngestPreflight::Duplicate
            } else {
                IngestPreflight::Conflict
            },
        );
    }
    Ok(IngestPreflight::Ready)
}

/// Apply one verified peer message in one short transaction. The message keeps
/// its original ID, thread, parent, timestamps and kind; attribution is legacy
/// provenance (`actor_agent_name = sender_role`, everything else `legacy`), so
/// an ingested message is never attributed to this device or session (S10-R5).
/// The caller has reserved `spool_ids` and copied the bytes on the file pool;
/// this transaction stages those rows, inserts the message and references them.
/// A duplicate message gets no second event and no duplicate attachment rows; a
/// colliding ID with a different digest is refused and nothing is overwritten.
pub fn apply_ingest(
    connection: &mut Connection,
    channel_id: &str,
    role_map: &RoleMap,
    record: &IngestRecord,
    spool_ids: &[String],
) -> Result<IngestOutcome, ErrorBody> {
    let transaction = connection
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|_| crate::bindings::journal_error())?;
    let Some(sender_name) = role_map.agent_for(&record.sender_role) else {
        return Err(ErrorBody::legacy_role_map_conflict());
    };
    let sender_agent_id = ensure_membership(&transaction, channel_id, sender_name)?;
    let recipient_agent_id = match role_map.agent_for(&record.recipient_role) {
        Some(name) => Some(ensure_membership(&transaction, channel_id, name)?),
        None => None,
    };
    if let Some(parent_id) = record.parent_id.as_deref()
        && !message_exists(&transaction, channel_id, parent_id)?
    {
        return Ok(IngestOutcome::Retry);
    }
    if record.thread_id != record.message_id
        && !message_exists(&transaction, channel_id, &record.thread_id)?
    {
        return Ok(IngestOutcome::Retry);
    }
    // A colliding ID is never overwritten. Matching legacy evidence is a
    // duplicate; anything else is a reported conflict and no ingest row is
    // written (S10-R6, S10-R8).
    if message_exists(&transaction, channel_id, &record.message_id)? {
        if existing_matches(
            &transaction,
            channel_id,
            role_map,
            &record.message_id,
            &record.share_manifest_digest,
            &record.created_at,
        )? {
            transaction
                .commit()
                .map_err(|_| crate::bindings::journal_error())?;
            return Ok(IngestOutcome::Applied {
                inserted: false,
                recipient_agent_id,
            });
        }
        return Err(ErrorBody::legacy_conflict("id_collision"));
    }
    let generation: i64 = transaction
        .query_row(
            "SELECT generation FROM channels WHERE channel_id = ?1",
            params![channel_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| crate::bindings::journal_error())?
        .ok_or_else(unknown_channel)?;
    // Stage the reserved rows before the message insert so a partial manifest
    // can never be committed. The rows were reserved by `spool::reserve`, so
    // the same quota accounting as a local send applies.
    let entries: Vec<ManifestEntry> = record
        .attachments
        .iter()
        .zip(spool_ids.iter())
        .map(|(attachment, spool_id)| {
            ManifestEntry::new(
                spool_id.clone(),
                attachment.index,
                attachment.name.clone(),
                attachment.size_bytes,
                attachment.sha256.clone(),
            )
        })
        .collect();
    if entries.len() != record.attachments.len() {
        return Err(crate::bindings::journal_error());
    }
    spool::stage_rows(&transaction, &entries, channel_id, None)
        .map_err(|_| crate::bindings::journal_error())?;
    let changed = transaction
        .execute(
            "INSERT OR IGNORE INTO messages
             (channel_id, message_id, thread_id, parent_id, sender_agent_id,
              recipient_agent_id, kind, requires_response, subject, body,
              manifest_digest, actor_agent_name, actor_account_id, actor_username,
              actor_device_id, actor_hostname, actor_session_id, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11,
                     ?12, 'legacy', 'legacy', 'legacy', 'legacy', 'legacy', ?13)",
            params![
                channel_id,
                &record.message_id,
                &record.thread_id,
                record.parent_id,
                &sender_agent_id,
                recipient_agent_id,
                &record.kind,
                record.requires_response as i64,
                &record.subject,
                &record.body,
                record.attachment_manifest_digest,
                &record.sender_role,
                &record.created_at,
            ],
        )
        .map_err(|_| crate::bindings::journal_error())?;
    if changed != 1 {
        // The immediate transaction makes this unreachable with one writer; if
        // it happens, roll back the staging and refuse rather than overwrite.
        return Err(ErrorBody::legacy_conflict("id_collision"));
    }
    let sequence: i64 = transaction
        .query_row(
            "SELECT COALESCE(MAX(sequence), 0) + 1 FROM events WHERE channel_id = ?1",
            params![channel_id],
            |row| row.get(0),
        )
        .map_err(|_| crate::bindings::journal_error())?;
    let payload = json!({
        "message_id": record.message_id,
        "thread_id": record.thread_id,
        "parent_id": record.parent_id,
        "kind": record.kind,
    })
    .to_string();
    transaction
        .execute(
            "INSERT INTO events
             (channel_id, sequence, event_id, kind, actor_agent_id, generation,
              created_at, payload)
             VALUES (?1, ?2, ?3, 'message_published', ?4, ?5,
                     strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), ?6)",
            params![
                channel_id,
                sequence,
                Uuid::new_v4().to_string(),
                &sender_agent_id,
                generation,
                payload,
            ],
        )
        .map_err(|_| crate::bindings::journal_error())?;
    for (attachment, spool_id) in record.attachments.iter().zip(spool_ids.iter()) {
        transaction
            .execute(
                "INSERT INTO message_attachments
                 (channel_id, message_id, attachment_index, origin, name, size_bytes,
                  sha256, spool_id, blob_id, cache_path, verification_state, error,
                  verified_at, created_at)
                 VALUES (?1, ?2, ?3, 'local', ?4, ?5, ?6, ?7, NULL, NULL,
                         'verified', NULL,
                         strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
                         strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))",
                params![
                    channel_id,
                    &record.message_id,
                    attachment.index as i64,
                    &attachment.name,
                    attachment.size_bytes as i64,
                    &attachment.sha256,
                    spool_id,
                ],
            )
            .map_err(|_| crate::bindings::journal_error())?;
    }
    transaction
        .execute(
            "INSERT OR IGNORE INTO legacy_ingest
             (channel_id, legacy_message_id, message_id, sender_role,
              manifest_digest, ingested_at, share_channel_id)
             VALUES (?1, ?2, ?2, ?3, ?4,
                     strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                     (SELECT legacy_channel_id FROM legacy_attachments
                      WHERE channel_id = ?1))",
            params![
                channel_id,
                &record.message_id,
                &record.sender_role,
                &record.share_manifest_digest,
            ],
        )
        .map_err(|_| crate::bindings::journal_error())?;
    transaction
        .commit()
        .map_err(|_| crate::bindings::journal_error())?;
    Ok(IngestOutcome::Applied {
        inserted: true,
        recipient_agent_id,
    })
}

pub fn ensure_membership(
    transaction: &Transaction<'_>,
    channel_id: &str,
    name: &str,
) -> Result<String, ErrorBody> {
    if let Some(agent_id) = transaction
        .query_row(
            "SELECT agent_id FROM memberships
             WHERE channel_id = ?1 AND display_name = ?2",
            params![channel_id, name],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|_| crate::bindings::journal_error())?
    {
        return Ok(agent_id);
    }
    let agent_id = Uuid::new_v4().to_string();
    transaction
        .execute(
            "INSERT INTO agents (agent_id, display_name, created_at)
             VALUES (?1, ?2, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))",
            params![&agent_id, name],
        )
        .map_err(|_| crate::bindings::journal_error())?;
    transaction
        .execute(
            "INSERT INTO memberships
             (channel_id, agent_id, display_name, joined_at, origin)
             VALUES (?1, ?2, ?3, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), 'local')",
            params![channel_id, &agent_id, name],
        )
        .map_err(|_| crate::bindings::journal_error())?;
    Ok(agent_id)
}

/// Every attachment row on this device, ordered by channel name.
pub fn all_attachments(connection: &Connection) -> Result<Vec<AttachmentRow>, ErrorBody> {
    let mut statement = connection
        .prepare(
            "SELECT a.channel_id, c.name, a.share_root, a.role, a.role_map_json,
                    a.legacy_channel_id, a.protocol_version, a.poll_interval_ms,
                    a.state, a.freeze_reason
             FROM legacy_attachments a
             JOIN channels c ON c.channel_id = a.channel_id
             ORDER BY c.name, a.channel_id",
        )
        .map_err(|_| crate::bindings::journal_error())?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, i64>(7)?,
                row.get::<_, String>(8)?,
                row.get::<_, Option<String>>(9)?,
            ))
        })
        .map_err(|_| crate::bindings::journal_error())?;
    let mut attachments = Vec::new();
    for row in rows {
        let (
            channel_id,
            channel,
            share_root,
            role,
            role_map_json,
            legacy_channel_id,
            protocol_version,
            poll_interval_ms,
            state,
            freeze_reason,
        ) = row.map_err(|_| crate::bindings::journal_error())?;
        let role_map =
            RoleMap::parse_json(&role_map_json).ok_or_else(ErrorBody::legacy_role_map_conflict)?;
        attachments.push(AttachmentRow {
            channel_id,
            channel,
            share_root: PathBuf::from(share_root),
            role,
            role_map,
            legacy_channel_id,
            protocol_version,
            poll_interval_ms: poll_interval_ms.max(0) as u64,
            state,
            freeze_reason,
        });
    }
    Ok(attachments)
}

/// Create any mapped membership that does not exist, inside the caller's
/// attach transaction. Existing memberships are left untouched.
pub fn ensure_role_memberships(
    transaction: &Transaction<'_>,
    channel_id: &str,
    role_map: &RoleMap,
) -> Result<(), ErrorBody> {
    ensure_membership(transaction, channel_id, &role_map.owner)?;
    ensure_membership(transaction, channel_id, &role_map.infra)?;
    Ok(())
}

/// The content-free operator status of one attachment or all of them (F-054).
/// It reports IDs, role, state words, counts and the operator-facing share
/// root; it never reads a body or a subject.
pub fn status_value(connection: &Connection, channel: Option<&str>) -> Result<Value, ErrorBody> {
    let rows = match channel {
        Some(name) => {
            let resolved = crate::bindings::resolve_legacy_channel(connection, name)?;
            match attachment(connection, &resolved.channel_id)? {
                Some(row) => vec![row],
                None => return Err(ErrorBody::legacy_conflict("not_attached")),
            }
        }
        None => all_attachments(connection)?,
    };
    let mut values = Vec::new();
    for row in rows {
        let counts: (i64, i64, i64, i64, i64) = connection
            .query_row(
                "SELECT
                     (SELECT count(*) FROM legacy_publish
                      WHERE channel_id = ?1 AND state = 'pending'),
                     (SELECT count(*) FROM legacy_publish
                      WHERE channel_id = ?1 AND state = 'published'),
                     (SELECT count(*) FROM legacy_publish
                      WHERE channel_id = ?1 AND state = 'failed'),
                     (SELECT count(*) FROM legacy_publish
                      WHERE channel_id = ?1 AND state = 'held'),
                     (SELECT count(*) FROM legacy_ingest
                      WHERE channel_id = ?1)",
                params![row.channel_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .map_err(|_| crate::bindings::journal_error())?;
        let times: (Option<String>, Option<String>, Option<String>) = connection
            .query_row(
                "SELECT last_scan_at, last_publish_at, last_error
                 FROM legacy_attachments WHERE channel_id = ?1",
                params![row.channel_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .map_err(|_| crate::bindings::journal_error())?;
        values.push(json!({
            "channel_id": row.channel_id,
            "channel": row.channel,
            "role": row.role,
            "protocol_version": row.protocol_version,
            "state": row.state,
            "freeze_reason": row.freeze_reason,
            "last_scan_at": times.0,
            "last_publish_at": times.1,
            "last_error": times.2,
            "counts": {
                "pending": counts.0,
                "published": counts.1,
                "failed": counts.2,
                "held": counts.3,
                "ingested": counts.4,
            },
            "share_root": row.share_root.display().to_string(),
        }));
    }
    let count = values.len();
    Ok(json!({"attachments": values, "count": count}))
}

/// The legacy message IDs already in the ingest dedup map.
pub fn known_ingest_ids(
    connection: &Connection,
    channel_id: &str,
) -> Result<Vec<String>, ErrorBody> {
    let mut statement = connection
        .prepare(
            "SELECT legacy_message_id FROM legacy_ingest
             WHERE channel_id = ?1 ORDER BY legacy_message_id",
        )
        .map_err(|_| crate::bindings::journal_error())?;
    let rows = statement
        .query_map(params![channel_id], |row| row.get::<_, String>(0))
        .map_err(|_| crate::bindings::journal_error())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|_| crate::bindings::journal_error())
}

/// True when a pending or held publication would lose its body to a local trim.
pub fn has_pending_publication(
    connection: &Connection,
    channel_id: &str,
) -> Result<bool, ErrorBody> {
    connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM legacy_publish p
             JOIN legacy_attachments a ON a.channel_id = p.channel_id
             WHERE p.channel_id = ?1 AND p.state IN ('pending','held')
               AND a.state <> 'retired')",
            params![channel_id],
            |row| row.get(0),
        )
        .map_err(|_| crate::bindings::journal_error())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::Journal;
    use rusqlite::params;
    use tempfile::TempDir;

    const CHANNEL: &str = "11111111-1111-4111-8111-111111111111";
    const OWNER_AGENT: &str = "22222222-2222-4222-8222-222222222222";
    const INFRA_AGENT: &str = "33333333-3333-4333-8333-333333333333";
    const MESSAGE: &str = "44444444-4444-4444-8444-444444444444";

    fn journal() -> (TempDir, Journal) {
        let temp = TempDir::new().expect("temp");
        let journal = Journal::open(temp.path().join("journal.sqlite")).expect("journal");
        journal
            .connection()
            .execute(
                "INSERT INTO channels
                 (channel_id, generation, name, desired_state, observed_state,
                  policy_revision, created_at, updated_at)
                 VALUES (?1, 1, 'cleanroom', 'stopped', 'stopped', 0,
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![CHANNEL],
            )
            .expect("channel");
        for (agent, name) in [(OWNER_AGENT, "owner"), (INFRA_AGENT, "infra")] {
            journal
                .connection()
                .execute(
                    "INSERT INTO agents (agent_id, display_name, created_at)
                     VALUES (?1, ?2, '2026-01-01T00:00:00Z')",
                    params![agent, name],
                )
                .expect("agent");
            journal
                .connection()
                .execute(
                    "INSERT INTO memberships
                     (channel_id, agent_id, display_name, joined_at, origin)
                     VALUES (?1, ?2, ?3, '2026-01-01T00:00:00Z', 'local')",
                    params![CHANNEL, agent, name],
                )
                .expect("membership");
        }
        (temp, journal)
    }

    fn attach(journal: &Journal) {
        let map = RoleMap {
            owner: "owner".into(),
            infra: "infra".into(),
        };
        journal
            .connection()
            .execute(
                "INSERT INTO legacy_attachments
                 (channel_id, share_root, role, role_map_json, legacy_channel_id,
                  protocol_version, poll_interval_ms, state, freeze_reason,
                  attached_at, updated_at)
                 VALUES (?1, '/synthetic/share', 'OWNER', ?2, ?3, 1, 1000,
                         'idle', NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![
                    CHANNEL,
                    map.to_json(),
                    "55555555-5555-4555-8555-555555555555"
                ],
            )
            .expect("attachment");
    }

    fn insert_message(journal: &Journal, kind: &str, parent_id: Option<&str>) {
        let thread_id = parent_id.unwrap_or(MESSAGE);
        journal
            .connection()
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  recipient_agent_id, kind, requires_response, subject, body, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1, 'synthetic', 'synthetic', ?8)",
                params![
                    CHANNEL,
                    MESSAGE,
                    thread_id,
                    parent_id,
                    OWNER_AGENT,
                    INFRA_AGENT,
                    kind,
                    "2026-01-02T03:04:05.678Z",
                ],
            )
            .expect("message");
    }

    fn map() -> RoleMap {
        RoleMap {
            owner: "owner".into(),
            infra: "infra".into(),
        }
    }

    fn ingest_record(
        message_id: &str,
        thread_id: &str,
        parent_id: Option<&str>,
        body: &str,
        digest: &str,
        attachments: Vec<IngestAttachment>,
    ) -> IngestRecord {
        IngestRecord {
            message_id: message_id.to_owned(),
            thread_id: thread_id.to_owned(),
            parent_id: parent_id.map(str::to_owned),
            kind: "question".to_owned(),
            subject: "synthetic".to_owned(),
            body: body.to_owned(),
            requires_response: false,
            created_at: "2026-01-02T03:04:05.678Z".to_owned(),
            sender_role: "OWNER".to_owned(),
            recipient_role: "INFRA".to_owned(),
            share_manifest_digest: digest.to_owned(),
            attachment_manifest_digest: None,
            attachments,
        }
    }

    fn manifest_file(name: &str, size_bytes: u64) -> ManifestFile {
        ManifestFile {
            name: name.to_owned(),
            size_bytes,
            sha256: "a".repeat(64),
        }
    }

    #[test]
    fn preflight_reports_an_id_collision_and_never_overwrites() {
        let (_temp, mut journal) = journal();
        attach(&journal);
        insert_message(&journal, "question", None);
        let record = ingest_record(
            MESSAGE,
            MESSAGE,
            None,
            "peer body",
            &"a".repeat(64),
            Vec::new(),
        );
        assert_eq!(
            preflight_ingest(journal.connection(), CHANNEL, &map(), &record).expect("preflight"),
            IngestPreflight::Conflict
        );
        let error = apply_ingest(journal.connection_mut(), CHANNEL, &map(), &record, &[])
            .expect_err("refused");
        assert_eq!(error.code, "legacy_conflict");
        assert_eq!(error.details.expect("details")["reason"], "id_collision");
        let body: String = journal
            .connection()
            .query_row(
                "SELECT body FROM messages WHERE channel_id = ?1 AND message_id = ?2",
                params![CHANNEL, MESSAGE],
                |row| row.get(0),
            )
            .expect("body");
        assert_eq!(body, "synthetic", "the existing message is not overwritten");
        let ingest: i64 = journal
            .connection()
            .query_row(
                "SELECT count(*) FROM legacy_ingest WHERE channel_id = ?1",
                params![CHANNEL],
                |row| row.get(0),
            )
            .expect("ingest");
        assert_eq!(ingest, 0, "a conflict writes no ingest row");
    }

    #[test]
    fn preflight_treats_a_matching_ingest_row_as_a_duplicate() {
        let (_temp, mut journal) = journal();
        attach(&journal);
        insert_message(&journal, "question", None);
        let digest = "a".repeat(64);
        journal
            .connection()
            .execute(
                "INSERT INTO legacy_ingest
                 (channel_id, legacy_message_id, message_id, sender_role,
                  manifest_digest, ingested_at)
                 VALUES (?1, ?2, ?2, 'OWNER', ?3, '2026-01-02T03:04:05.678Z')",
                params![CHANNEL, MESSAGE, digest],
            )
            .expect("ingest row");
        let record = ingest_record(MESSAGE, MESSAGE, None, "peer body", &digest, Vec::new());
        assert_eq!(
            preflight_ingest(journal.connection(), CHANNEL, &map(), &record).expect("preflight"),
            IngestPreflight::Duplicate
        );
        let outcome = apply_ingest(journal.connection_mut(), CHANNEL, &map(), &record, &[])
            .expect("duplicate");
        assert_eq!(
            outcome,
            IngestOutcome::Applied {
                inserted: false,
                recipient_agent_id: Some(INFRA_AGENT.to_owned()),
            }
        );
        let ingest: i64 = journal
            .connection()
            .query_row(
                "SELECT count(*) FROM legacy_ingest WHERE channel_id = ?1",
                params![CHANNEL],
                |row| row.get(0),
            )
            .expect("ingest");
        assert_eq!(ingest, 1);
    }

    #[test]
    fn a_different_manifest_digest_on_an_existing_message_is_a_conflict() {
        let (_temp, mut journal) = journal();
        attach(&journal);
        insert_message(&journal, "question", None);
        journal
            .connection()
            .execute(
                "INSERT INTO legacy_ingest
                 (channel_id, legacy_message_id, message_id, sender_role,
                  manifest_digest, ingested_at)
                 VALUES (?1, ?2, ?2, 'OWNER', ?3, '2026-01-02T03:04:05.678Z')",
                params![CHANNEL, MESSAGE, "b".repeat(64)],
            )
            .expect("ingest row");
        let record = ingest_record(
            MESSAGE,
            MESSAGE,
            None,
            "peer body",
            &"a".repeat(64),
            Vec::new(),
        );
        assert_eq!(
            preflight_ingest(journal.connection(), CHANNEL, &map(), &record).expect("preflight"),
            IngestPreflight::Conflict
        );
        let error = apply_ingest(journal.connection_mut(), CHANNEL, &map(), &record, &[])
            .expect_err("refused");
        assert_eq!(error.code, "legacy_conflict");
    }

    #[test]
    fn attachment_bounds_refuse_before_any_copy() {
        let too_many: Vec<ManifestFile> = (0..spool::MAX_MESSAGE_FILES + 1)
            .map(|index| manifest_file(&format!("{index}.bin"), 1))
            .collect();
        assert_eq!(
            check_attachment_bounds(&too_many),
            Err("attachment_quota_exceeded")
        );
        assert_eq!(
            check_attachment_bounds(&[manifest_file("huge.bin", spool::MAX_FILE_BYTES + 1)]),
            Err("attachment_too_large")
        );
        let too_large: Vec<ManifestFile> = (0..3)
            .map(|index| manifest_file(&format!("{index}.bin"), 200 * 1024 * 1024))
            .collect();
        assert_eq!(
            check_attachment_bounds(&too_large),
            Err("attachment_quota_exceeded")
        );
        let allowed: Vec<ManifestFile> = (0..spool::MAX_MESSAGE_FILES)
            .map(|index| manifest_file(&format!("{index}.bin"), 1))
            .collect();
        assert_eq!(check_attachment_bounds(&allowed), Ok(()));
    }

    #[test]
    fn retry_delay_grows_and_is_capped() {
        let base = Duration::from_millis(250);
        assert_eq!(retry_delay(base, 1), Duration::from_millis(500));
        assert_eq!(retry_delay(base, 2), Duration::from_millis(1000));
        assert_eq!(retry_delay(base, 4), Duration::from_millis(4000));
        assert_eq!(retry_delay(base, 16), MAX_RETRY_DELAY);
        assert_eq!(
            retry_delay(Duration::from_secs(10), 1),
            Duration::from_secs(20)
        );
        assert_eq!(retry_delay(Duration::from_secs(10), 16), MAX_RETRY_DELAY);
    }

    #[test]
    fn apply_ingest_stages_reserved_rows_and_references_them() {
        let (_temp, mut journal) = journal();
        attach(&journal);
        let spool_id = "88888888-8888-4888-8888-888888888888";
        journal
            .connection()
            .execute(
                "INSERT INTO spool_files
                 (spool_id, channel_id, profile_id, name, size_bytes, sha256,
                  state, created_at, staged_at)
                 VALUES (?1, ?2, NULL, 'synthetic.bin', 3, ?3, 'pending',
                         '2026-01-01T00:00:00Z', NULL)",
                params![spool_id, CHANNEL, "a".repeat(64)],
            )
            .expect("reserved row");
        let attachment = IngestAttachment {
            index: 1,
            name: "synthetic.bin".to_owned(),
            size_bytes: 3,
            sha256: "a".repeat(64),
            source: SourceInfo {
                canonical: PathBuf::from("/synthetic/synthetic.bin"),
                size: 3,
                mtime: None,
            },
        };
        let record = ingest_record(
            MESSAGE,
            MESSAGE,
            None,
            "synthetic",
            &"b".repeat(64),
            vec![attachment],
        );
        let outcome = apply_ingest(
            journal.connection_mut(),
            CHANNEL,
            &map(),
            &record,
            &[spool_id.to_owned()],
        )
        .expect("applied");
        assert_eq!(
            outcome,
            IngestOutcome::Applied {
                inserted: true,
                recipient_agent_id: Some(INFRA_AGENT.to_owned()),
            }
        );
        let (state, referenced): (String, Option<String>) = journal
            .connection()
            .query_row(
                "SELECT s.state, ma.spool_id
                 FROM spool_files s
                 LEFT JOIN message_attachments ma ON ma.spool_id = s.spool_id
                 WHERE s.spool_id = ?1",
                params![spool_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("staged");
        assert_eq!(state, "staged");
        assert_eq!(referenced.as_deref(), Some(spool_id));
    }

    #[test]
    fn enqueue_is_a_noop_without_an_attachment() {
        let (_temp, mut journal) = journal();
        insert_message(&journal, "question", None);
        let transaction = journal.connection_mut().transaction().expect("tx");
        enqueue_publication(&transaction, CHANNEL, MESSAGE).expect("no-op");
        transaction.commit().expect("commit");
        let count: i64 = journal
            .connection()
            .query_row("SELECT count(*) FROM legacy_publish", [], |row| row.get(0))
            .expect("count");
        assert_eq!(count, 0);
    }

    #[test]
    fn enqueue_inserts_one_pending_row_inside_the_transaction() {
        let (_temp, mut journal) = journal();
        attach(&journal);
        insert_message(&journal, "question", None);
        let transaction = journal.connection_mut().transaction().expect("tx");
        enqueue_publication(&transaction, CHANNEL, MESSAGE).expect("enqueue");
        transaction.commit().expect("commit");
        let row: (String, i64) = journal
            .connection()
            .query_row(
                "SELECT state, attempts FROM legacy_publish WHERE channel_id = ?1 AND message_id = ?2",
                params![CHANNEL, MESSAGE],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("row");
        assert_eq!(row, ("pending".to_owned(), 0));
    }

    #[test]
    fn a_reply_uses_the_parent_sender_role() {
        let (_temp, mut journal) = journal();
        attach(&journal);
        // The parent is a peer message ingested as infra.
        journal
            .connection()
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  recipient_agent_id, kind, requires_response, subject, body, created_at)
                 VALUES (?1, ?2, ?2, NULL, ?3, ?4, 'question', 1, 'synthetic', 'synthetic', ?5)",
                params![
                    CHANNEL,
                    MESSAGE,
                    INFRA_AGENT,
                    OWNER_AGENT,
                    "2026-01-02T03:04:05.678Z"
                ],
            )
            .expect("parent");
        let reply = "66666666-6666-4666-8666-666666666666";
        journal
            .connection()
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  recipient_agent_id, kind, requires_response, subject, body, created_at)
                 VALUES (?1, ?2, ?3, ?2, ?4, ?5, 'answer', 0, '', 'synthetic', ?6)",
                params![
                    CHANNEL,
                    reply,
                    MESSAGE,
                    OWNER_AGENT,
                    INFRA_AGENT,
                    "2026-01-02T03:05:06.789Z"
                ],
            )
            .expect("reply");
        let transaction = journal.connection_mut().transaction().expect("tx");
        enqueue_publication(&transaction, CHANNEL, reply).expect("enqueue");
        transaction.commit().expect("commit");
        let att = attachment(journal.connection(), CHANNEL)
            .expect("attachment")
            .expect("row");
        assert_eq!(att.role, "OWNER");
        assert_eq!(
            recipient_role_for(
                journal.connection(),
                CHANNEL,
                &att.role_map,
                "answer",
                Some(MESSAGE),
                OWNER_AGENT,
                Some(INFRA_AGENT)
            )
            .expect("role"),
            "INFRA"
        );
    }

    #[test]
    fn an_unmapped_recipient_is_refused_before_the_message_commits() {
        let (_temp, mut journal) = journal();
        attach(&journal);
        let stranger = "77777777-7777-4777-8777-777777777777";
        journal
            .connection()
            .execute(
                "INSERT INTO agents (agent_id, display_name, created_at)
                 VALUES (?1, 'stranger', '2026-01-01T00:00:00Z')",
                params![stranger],
            )
            .expect("agent");
        journal
            .connection()
            .execute(
                "INSERT INTO memberships
                 (channel_id, agent_id, display_name, joined_at, origin)
                 VALUES (?1, ?2, 'stranger', '2026-01-01T00:00:00Z', 'local')",
                params![CHANNEL, stranger],
            )
            .expect("membership");
        insert_message(&journal, "question", None);
        journal
            .connection()
            .execute(
                "UPDATE messages SET recipient_agent_id = ?2 WHERE channel_id = ?1 AND message_id = ?3",
                params![CHANNEL, stranger, MESSAGE],
            )
            .expect("recipient");
        let transaction = journal.connection_mut().transaction().expect("tx");
        let error = enqueue_publication(&transaction, CHANNEL, MESSAGE).expect_err("refused");
        assert_eq!(error.code, "legacy_role_map_conflict");
        drop(transaction);
        let count: i64 = journal
            .connection()
            .query_row("SELECT count(*) FROM legacy_publish", [], |row| row.get(0))
            .expect("count");
        assert_eq!(count, 0, "a refused enqueue writes no publish row");
    }

    /// After the cutover the old roles bind nobody, and nothing waits for a
    /// share that is no longer written.
    #[test]
    fn a_retired_attachment_takes_any_agent_and_queues_nothing() {
        let (_temp, mut journal) = journal();
        attach(&journal);
        insert_message(&journal, "question", None);
        let transaction = journal.connection_mut().transaction().expect("tx");
        enqueue_publication(&transaction, CHANNEL, MESSAGE).expect("queued");
        transaction.commit().expect("commit");
        assert!(has_pending_publication(journal.connection(), CHANNEL).expect("pending"));
        journal
            .connection()
            .execute("UPDATE legacy_attachments SET state = 'retired'", [])
            .expect("retired");
        assert!(!has_pending_publication(journal.connection(), CHANNEL).expect("none"));
        journal
            .connection()
            .execute_batch(
                "DELETE FROM legacy_publish;
                 INSERT INTO agents (agent_id, display_name, created_at)
                 VALUES ('55555555-5555-4555-8555-555555555555', 'third', '2026');
                 INSERT INTO memberships (channel_id, agent_id, display_name, joined_at, origin)
                 SELECT channel_id, '55555555-5555-4555-8555-555555555555', 'third', '2026',
                        'local' FROM channels;
                 UPDATE messages SET sender_agent_id = '55555555-5555-4555-8555-555555555555';",
            )
            .expect("another agent");
        let transaction = journal.connection_mut().transaction().expect("tx");
        enqueue_publication(&transaction, CHANNEL, MESSAGE).expect("a plain local message");
        transaction.commit().expect("commit");
        let count: i64 = journal
            .connection()
            .query_row("SELECT count(*) FROM legacy_publish", [], |row| row.get(0))
            .expect("count");
        assert_eq!(count, 0);

        // Going back: what the share can hold is published after all.
        for (sender, since, expected) in [
            ("55555555-5555-4555-8555-555555555555", "2000", 0),
            // The other role writes its own folder.
            (INFRA_AGENT, "2000", 0),
            (OWNER_AGENT, "2099-01-01T00:00:00.000Z", 0),
            (OWNER_AGENT, "2000-01-01T00:00:00.000Z", 1),
        ] {
            let transaction = journal.connection_mut().transaction().expect("tx");
            transaction
                .execute("UPDATE legacy_attachments SET state = 'idle'", [])
                .expect("idle");
            transaction
                .execute("UPDATE messages SET sender_agent_id = ?1", [sender])
                .expect("sender");
            crate::legacy::cutover::queue_messages_since(&transaction, CHANNEL, since)
                .expect("queued");
            let count: i64 = transaction
                .query_row("SELECT count(*) FROM legacy_publish", [], |row| row.get(0))
                .expect("count");
            assert_eq!(count, expected, "{sender} {since}");
        }
    }

    /// The service has stopped reading, and more is told than the line holds.
    #[test]
    fn the_thread_ends_although_nobody_reads_its_events() {
        let (commands, _commands) = mpsc::channel();
        let (events, receiver) = mpsc::sync_channel(1);
        let handle = thread::spawn(move || {
            let event = || Event::Resumed {
                channel_id: CHANNEL.to_owned(),
            };
            while events.send(event()).is_ok() {}
        });
        let mut runtime = LegacyRuntime {
            commands,
            events: Some(receiver),
            kept: RefCell::default(),
            missed: RefCell::default(),
            waiting: Arc::default(),
            handle: Some(handle),
        };
        let (ended, end) = mpsc::channel();
        thread::spawn(move || {
            runtime.shutdown();
            let _ = ended.send(());
        });
        assert!(end.recv_timeout(Duration::from_secs(10)).is_ok());
    }

    /// `src` exists where the tests run, as a folder can exist where the service
    /// runs. It is not the one that was meant.
    #[test]
    fn a_relative_share_is_refused() {
        let share = Path::new("src");
        assert!(share.is_dir());
        let attached = attach_share(share, ROLE_INFRA).map(|_| ());
        assert_eq!(attached.expect_err("refused").code, "invalid_request");
        let scanned = crate::legacy::import::scan_share(share).map(|_| ());
        assert_eq!(scanned.expect_err("refused").code, "invalid_request");
    }

    /// The line for events is full, so the thread cannot take a command before
    /// somebody reads them. The service does, and loses none.
    #[test]
    fn a_command_is_answered_although_the_event_line_is_full() {
        let (command_tx, commands) = mpsc::channel();
        let (events, receiver) = mpsc::sync_channel(1);
        let handle = thread::spawn(move || {
            for _ in 0..5 {
                let _ = events.send(Event::Resumed {
                    channel_id: CHANNEL.to_owned(),
                });
            }
            run(commands, events, &AtomicUsize::new(0));
        });
        let mut runtime = LegacyRuntime {
            commands: command_tx,
            events: Some(receiver),
            kept: RefCell::default(),
            missed: RefCell::default(),
            waiting: Arc::default(),
            handle: Some(handle),
        };
        runtime.stop_channel(CHANNEL).expect("answered");
        let mut told = 0;
        while runtime.try_event().is_some() {
            told += 1;
        }
        assert_eq!(told, 5);
        runtime.shutdown();
    }

    /// Nobody answers in time: the command counts as not done, and must not be
    /// done later.
    #[test]
    fn a_stop_that_was_given_up_stops_nothing_later() {
        let (command_tx, commands) = mpsc::channel();
        let (_events, receiver) = mpsc::sync_channel(1);
        let runtime = LegacyRuntime {
            commands: command_tx,
            events: Some(receiver),
            kept: RefCell::default(),
            missed: RefCell::default(),
            waiting: Arc::default(),
            handle: None,
        };
        let refused = runtime.stop_channel(CHANNEL).expect_err("no answer");
        assert_eq!(refused.code, "service_busy");
        let Ok(Command::Stop { given_up, .. }) = commands.try_recv() else {
            panic!("a stop was sent");
        };
        assert!(given_up.load(Ordering::SeqCst));
    }

    /// This device writes the folder of its own role only.
    #[test]
    fn a_message_of_the_other_role_is_not_for_this_share() {
        let (_temp, mut journal) = journal();
        attach(&journal);
        insert_message(&journal, "status", None);
        let of = |sender: &str, journal: &Journal| {
            let sql = "UPDATE messages SET recipient_agent_id = NULL, sender_agent_id = ?1";
            journal.connection().execute(sql, [sender]).expect("sender");
        };
        let queue = |journal: &mut Journal| {
            let transaction = journal.connection_mut().transaction().expect("tx");
            let queued = enqueue_publication(&transaction, CHANNEL, MESSAGE);
            transaction.commit().expect("commit");
            queued
        };
        let jobs = |journal: &Journal| {
            pending_publish_jobs(journal.connection(), CHANNEL, Path::new("/synthetic"), None)
                .expect("jobs")
                .len()
        };
        of(INFRA_AGENT, &journal);
        let refused = queue(&mut journal).expect_err("the other role");
        assert_eq!(refused.code, "legacy_role_map_conflict");
        of(OWNER_AGENT, &journal);
        queue(&mut journal).expect("the own role");
        assert_eq!(jobs(&journal), 1);
        // The channel was attached as the other role when this was queued.
        of(INFRA_AGENT, &journal);
        assert_eq!(jobs(&journal), 0);
    }

    #[test]
    fn a_peer_folder_that_cannot_be_read_is_reported_once() {
        let folder = tempfile::tempdir().expect("share");
        let share = fs::canonicalize(folder.path()).expect("its real path");
        let channel = json!({
            "protocol_version": 1, "channel_id": CHANNEL, "title": "synthetic",
            "roles": ["OWNER", "INFRA"], "created_at": "2026-01-01T00:00:00.000Z",
            "poll_interval_ms": 1000,
        });
        fs::write(share.join("channel.json"), channel.to_string()).expect("channel");
        fs::create_dir(share.join("INFRA")).expect("role");
        let mut adapter = test_adapter(&share, "INFRA", "OWNER");
        let (events, receiver) = mpsc::sync_channel(8);
        let mut round = || {
            assert!(scan(&mut adapter, &events, &AtomicUsize::new(0)));
            let mut told = Vec::new();
            while let Ok(event) = receiver.try_recv() {
                told.push(match event {
                    Event::Problem { code, .. } => code,
                    Event::Scanned { .. } => "scanned",
                    _ => "other",
                });
            }
            told
        };
        let peer = share.join("OWNER");
        assert_eq!(round(), ["missing_role_dir"]);
        assert_eq!(round(), [""; 0]);
        fs::write(&peer, b"").expect("not a folder");
        assert_eq!(round(), ["unreadable_role_dir"]);
        fs::remove_file(&peer).expect("removed");
        fs::create_dir(&peer).expect("the folder");
        assert_eq!(round(), ["scanned"]);
        fs::remove_dir(&peer).expect("removed");
        fs::write(&peer, b"").expect("not a folder again");
        assert_eq!(round(), ["unreadable_role_dir"]);
        assert_eq!(round(), [""; 0]);
        // What became of an own message takes its place, so it is told again.
        adapter.publishes.push_back(PublishJob {
            message_id: MESSAGE.to_owned(),
            ..PublishJob::default()
        });
        assert!(process_publishes(
            &mut adapter,
            &events,
            &AtomicUsize::new(0)
        ));
        assert!(receiver.try_iter().count() > 0);
        assert!(scan(&mut adapter, &events, &AtomicUsize::new(0)));
        assert!(matches!(
            receiver.try_recv(),
            Ok(Event::Problem {
                code: "unreadable_role_dir",
                ..
            })
        ));
        // One that the service refused is not read again, and is told again too.
        fs::remove_file(&peer).expect("removed");
        fs::create_dir(&peer).expect("the folder");
        fs::create_dir(peer.join(MESSAGE)).expect("a message");
        adapter.seen.insert(MESSAGE.to_owned());
        let channel_id = adapter.channel_id.clone();
        let mut adapters = HashMap::from([(channel_id.clone(), adapter)]);
        let refused = Command::Refused {
            channel_id: channel_id.clone(),
            message_id: MESSAGE.to_owned(),
            code: "digest_mismatch",
        };
        handle_command(refused, &mut adapters, &mut HashMap::new(), &events);
        let adapter = adapters.get_mut(&channel_id).expect("adapter");
        for expected in [1, 0, 1] {
            if expected == 1 {
                tell_problems_again(adapter);
            }
            assert!(scan(adapter, &events, &AtomicUsize::new(0)));
            let told = receiver.try_iter().filter(|event| {
                matches!(
                    event,
                    Event::Problem {
                        code: "digest_mismatch",
                        ..
                    }
                )
            });
            assert_eq!(told.count(), expected);
        }
    }

    fn test_adapter(share: &Path, role: &str, peer_role: &'static str) -> Adapter {
        let lock = writer::lock_role(&share.join(role));
        Adapter {
            channel_id: CHANNEL.to_owned(),
            share_root: share.to_path_buf(),
            role: role.to_owned(),
            peer_role,
            legacy_channel_id: CHANNEL.to_owned(),
            poll_interval: Duration::from_millis(MIN_POLL_INTERVAL_MS),
            _lock: lock.unwrap_or_else(|_| panic!("lock")),
            seen: HashSet::new(),
            deferred: HashMap::new(),
            retry_attempts: HashMap::new(),
            last_problem: HashMap::new(),
            refused: HashMap::new(),
            invalid_names_reported: 0,
            publishes: VecDeque::new(),
            processed: Vec::new(),
            last_scan: Instant::now(),
            frozen: None,
            next_publish_attempt: Instant::now(),
        }
    }

    /// Somebody waits, so the thread leaves its work for later and says so.
    #[test]
    fn long_work_makes_room_for_a_command() {
        let share = tempfile::tempdir().expect("share");
        for role in ["owner", "infra"] {
            std::fs::create_dir(share.path().join(role)).expect("role");
        }
        let mut adapter = test_adapter(share.path(), "infra", "owner");
        adapter.publishes.push_back(PublishJob {
            message_id: MESSAGE.to_owned(),
            ..PublishJob::default()
        });
        let (events, receiver) = mpsc::sync_channel(8);
        let waiting = AtomicUsize::new(1);
        assert!(!process_publishes(&mut adapter, &events, &waiting));
        assert_eq!(adapter.publishes.len(), 1, "nothing is lost");
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn a_status_is_addressed_to_the_peer_role() {
        let (_temp, mut journal) = journal();
        attach(&journal);
        insert_message(&journal, "status", None);
        journal
            .connection()
            .execute(
                "UPDATE messages SET recipient_agent_id = NULL WHERE channel_id = ?1 AND message_id = ?2",
                params![CHANNEL, MESSAGE],
            )
            .expect("status");
        let transaction = journal.connection_mut().transaction().expect("tx");
        enqueue_publication(&transaction, CHANNEL, MESSAGE).expect("enqueue");
        transaction.commit().expect("commit");
        let att = attachment(journal.connection(), CHANNEL)
            .expect("attachment")
            .expect("row");
        assert_eq!(
            recipient_role_for(
                journal.connection(),
                CHANNEL,
                &att.role_map,
                "status",
                None,
                OWNER_AGENT,
                None
            )
            .expect("role"),
            "INFRA"
        );
    }

    #[test]
    fn a_status_from_either_role_goes_to_the_other() {
        let (_temp, journal) = journal();
        attach(&journal);
        let map = attachment(journal.connection(), CHANNEL)
            .expect("attachment")
            .expect("row")
            .role_map;
        for (sender, recipient) in [(OWNER_AGENT, "INFRA"), (INFRA_AGENT, "OWNER")] {
            let role = recipient_role_for(
                journal.connection(),
                CHANNEL,
                &map,
                "status",
                None,
                sender,
                None,
            );
            assert_eq!(role.expect("role"), recipient);
        }
    }

    #[test]
    fn the_cli_map_requires_two_distinct_roles() {
        let map = RoleMap::parse_cli("OWNER=owner,INFRA=infra").expect("map");
        assert_eq!(map.owner, "owner");
        assert_eq!(map.infra, "infra");
        for text in [
            "OWNER=owner,INFRA=owner",
            "OWNER=owner",
            "OWNER=owner,INFRA=infra,OWNER=other",
            "OWNER=Owner,INFRA=infra",
            "OWNER=owner,AGENT=infra",
            "",
        ] {
            assert_eq!(
                RoleMap::parse_cli(text).expect_err("refused").code,
                "legacy_role_map_conflict",
                "{text:?}"
            );
        }
    }

    #[test]
    fn feature_value_reports_the_documented_block() {
        let (_temp, journal) = journal();
        assert_eq!(
            feature_value(journal.connection(), CHANNEL),
            json!({"enabled": false})
        );
        attach(&journal);
        let value = feature_value(journal.connection(), CHANNEL);
        assert_eq!(value["enabled"], true);
        assert_eq!(value["role"], "OWNER");
        assert_eq!(value["protocol_version"], 1);
        assert_eq!(value["capabilities"], json!(CAPABILITIES));
        assert_eq!(value["unsupported"], json!(UNSUPPORTED));
        journal
            .connection()
            .execute(
                "UPDATE legacy_attachments SET state = 'retired' WHERE channel_id = ?1",
                params![CHANNEL],
            )
            .expect("retired");
        assert_eq!(
            feature_value(journal.connection(), CHANNEL),
            json!({"enabled": false})
        );
    }

    #[test]
    fn status_is_content_free_and_counts_rows() {
        let (_temp, mut journal) = journal();
        attach(&journal);
        insert_message(&journal, "question", None);
        journal
            .connection()
            .execute(
                "UPDATE messages SET subject = 'synthetic-secret-subject', body = 'synthetic-secret-body'
                 WHERE channel_id = ?1 AND message_id = ?2",
                params![CHANNEL, MESSAGE],
            )
            .expect("content");
        let transaction = journal.connection_mut().transaction().expect("tx");
        enqueue_publication(&transaction, CHANNEL, MESSAGE).expect("enqueue");
        transaction.commit().expect("commit");
        let value = status_value(journal.connection(), Some("cleanroom")).expect("status");
        let text = value.to_string();
        assert!(!text.contains("synthetic-secret-body"));
        assert!(!text.contains("synthetic-secret-subject"));
        assert_eq!(value["count"], 1);
        assert_eq!(value["attachments"][0]["role"], "OWNER");
        assert_eq!(value["attachments"][0]["counts"]["pending"], 1);
        assert_eq!(value["attachments"][0]["counts"]["published"], 0);
        assert_eq!(value["attachments"][0]["counts"]["ingested"], 0);
        assert_eq!(value["attachments"][0]["state"], "idle");
    }

    /// The news of a failure may come after a detach closed the message.
    #[test]
    fn a_late_failure_does_not_open_a_closed_publication() {
        let (_temp, mut journal) = journal();
        attach(&journal);
        insert_message(&journal, "question", None);
        let transaction = journal.connection_mut().transaction().expect("tx");
        enqueue_publication(&transaction, CHANNEL, MESSAGE).expect("enqueue");
        transaction.commit().expect("commit");
        let connection = journal.connection();
        for (before, permanent, after) in [
            ("pending", false, "pending"),
            ("held", false, "held"),
            ("failed", false, "failed"),
            ("published", true, "published"),
            ("pending", true, "failed"),
        ] {
            connection
                .execute("UPDATE legacy_publish SET state = ?1", [before])
                .expect("state");
            publish_failed(connection, CHANNEL, MESSAGE, "io_error", permanent).expect("failed");
            let state: String = connection
                .query_row("SELECT state FROM legacy_publish", [], |row| row.get(0))
                .expect("state");
            assert_eq!(state, after, "{before}");
        }
    }

    #[test]
    fn pending_publish_jobs_carry_the_role_and_spool_paths() {
        let (temp, mut journal) = journal();
        attach(&journal);
        insert_message(&journal, "question", None);
        let spool_id = "88888888-8888-4888-8888-888888888888";
        journal
            .connection()
            .execute(
                "INSERT INTO spool_files
                 (spool_id, channel_id, profile_id, name, size_bytes, sha256, state,
                  created_at, staged_at)
                 VALUES (?1, ?2, NULL, 'synthetic.bin', 3, ?3, 'staged',
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![spool_id, CHANNEL, "a".repeat(64)],
            )
            .expect("spool");
        journal
            .connection()
            .execute(
                "INSERT INTO message_attachments
                 (channel_id, message_id, attachment_index, origin, name, size_bytes,
                  sha256, spool_id, blob_id, cache_path, verification_state, error,
                  verified_at, created_at)
                 VALUES (?1, ?2, 1, 'local', 'synthetic.bin', 3, ?3, ?4, NULL, NULL,
                         'verified', NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![CHANNEL, MESSAGE, "a".repeat(64), spool_id],
            )
            .expect("attachment");
        let transaction = journal.connection_mut().transaction().expect("tx");
        enqueue_publication(&transaction, CHANNEL, MESSAGE).expect("enqueue");
        transaction.commit().expect("commit");
        let jobs = |only| {
            pending_publish_jobs(journal.connection(), CHANNEL, temp.path(), only).expect("jobs")
        };
        assert_eq!(jobs(Some(MESSAGE)).len(), 1);
        assert_eq!(jobs(Some(CHANNEL)).len(), 0, "another message");
        let jobs = jobs(None);
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].sender_role, "OWNER");
        assert_eq!(jobs[0].recipient_role, "INFRA");
        assert_eq!(jobs[0].attachments.len(), 1);
        assert_eq!(jobs[0].attachments[0].path, temp.path().join(spool_id));
        // A role that cannot be read is no role that is missing.
        let connection = journal.connection();
        connection
            .execute(
                "UPDATE memberships SET display_name = CAST(x'ff' AS TEXT) WHERE agent_id = ?1",
                [INFRA_AGENT],
            )
            .expect("no text");
        assert!(pending_publish_jobs(connection, CHANNEL, temp.path(), None).is_err());
        let roles = attachment(connection, CHANNEL)
            .expect("read")
            .expect("share")
            .role_map;
        assert!(published_manifest_digest(connection, CHANNEL, MESSAGE, &roles).is_err());
    }
}
