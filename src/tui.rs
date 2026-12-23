//! Live daemon-backed operator terminal.
//!
//! The live view is separate from the offline demo. It reads bounded operator
//! snapshots over the local IPC connection in a worker thread so keyboard input
//! stays responsive, and applies explicit keyboard actions to the running
//! service. Selection is kept by immutable channel and thread IDs. Untrusted
//! text is sanitised before rendering. A stale snapshot is retained on
//! disconnect, mutations are gated while state is uncertain, and the worker
//! retries until the service returns.

use crate::service;
use crate::ui;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use serde_json::Value;
use std::cell::Cell;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::time::{Duration, Instant};

const REFRESH_INTERVAL: Duration = Duration::from_secs(2);
const POLL_INTERVAL: Duration = Duration::from_millis(100);
pub const MIN_WIDTH: u16 = 60;
pub const MIN_HEIGHT: u16 = 16;
const MAX_FIELD: usize = 240;
const MAX_BODY: usize = 2000;
const MAX_FORM_FIELD: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub channel_count: usize,
    pub channels_truncated: bool,
    pub profiles: Vec<ProfileView>,
    pub channels: Vec<ChannelView>,
    pub paused: bool,
    pub manual_stop: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileView {
    pub id: String,
    pub name: String,
    pub connection: String,
    pub organisation: Option<String>,
    pub observed: String,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelView {
    pub id: String,
    pub name: String,
    pub profile: Option<String>,
    pub profile_id: Option<String>,
    pub remote_channel_id: Option<String>,
    pub connection: String,
    /// `connected`, `reconnecting` or `polling`, kept distinct from the
    /// profile connection and the agent roster status.
    pub stream: String,
    pub visible_from_seq: i64,
    pub generation: i64,
    pub desired: String,
    pub observed: String,
    pub binding_count: usize,
    pub bindings_truncated: bool,
    pub bindings: Vec<BindingView>,
    pub roster: Vec<RosterView>,
    pub thread_count: usize,
    pub message_count: usize,
    pub truncated: bool,
    pub threads: Vec<ThreadView>,
    pub sync_state: String,
    pub last_seq: i64,
    pub lag: Option<i64>,
    pub queued: usize,
    pub uncertain: usize,
    pub held: usize,
    /// Age of the oldest waiting item, in seconds.
    pub oldest_age: Option<i64>,
    pub held_drafts: Vec<HeldDraftView>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldDraftView {
    pub operation_id: String,
    pub message_id: String,
    pub reason: String,
    pub age: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RosterView {
    pub agent_id: String,
    pub agent: String,
    pub kind: String,
    pub account_id: String,
    pub username: String,
    pub hostname: String,
    pub device_id: String,
    pub session_id: Option<String>,
    pub tool: Option<String>,
    pub status: String,
    pub last_seen: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindingView {
    pub id: String,
    pub agent: String,
    pub root: String,
    pub root_truncated: bool,
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadView {
    pub id: String,
    pub subject: String,
    pub participants: Vec<String>,
    pub message_count: usize,
    /// Derived from the thread's messages; never a stored column.
    pub state: String,
    /// The root question's sender agent, shown as `requester @agent`.
    pub requester: Option<String>,
    pub messages: Vec<MessageView>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageView {
    pub id: String,
    pub parent_id: Option<String>,
    pub sender: String,
    pub recipient: Option<String>,
    pub kind: String,
    pub subject: String,
    pub body: String,
    pub body_truncated: bool,
    pub requires_response: bool,
    pub created_at: String,
    pub attachments: Vec<AttachmentView>,
    pub attribution: Option<AttributionView>,
}

/// One local attachment shown with a message. The portable name, size and
/// verification state are displayed; the digest and cache path stay in the JSON
/// response. The state comes from the journal, never from the message body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentView {
    pub file_id: i64,
    pub name: String,
    pub size_bytes: u64,
    pub state: String,
    pub error: Option<String>,
}

impl AttachmentView {
    fn from_value(value: &Value) -> Option<Self> {
        Some(Self {
            file_id: value.get("file_id")?.as_i64()?,
            name: sanitize(value.get("name")?.as_str()?, MAX_FIELD),
            size_bytes: value.get("size_bytes")?.as_u64()?,
            state: sanitize(value.get("state")?.as_str()?, MAX_FIELD),
            error: value
                .get("error")
                .and_then(Value::as_str)
                .map(|error| sanitize(error, MAX_FIELD)),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttributionView {
    pub agent: String,
    pub account_id: String,
    pub username: String,
    pub hostname: String,
    pub device_id: String,
    pub session_id: String,
}

impl AttributionView {
    fn from_value(value: &Value) -> Option<Self> {
        let attribution = value.get("attribution")?;
        Some(Self {
            agent: sanitize(attribution.get("agent")?.as_str()?, 32),
            account_id: sanitize(attribution.get("account_id")?.as_str()?, 64),
            username: sanitize(attribution.get("username")?.as_str()?, 32),
            hostname: sanitize(attribution.get("hostname")?.as_str()?, 64),
            device_id: sanitize(attribution.get("device_id")?.as_str()?, 64),
            session_id: sanitize(attribution.get("session_id")?.as_str()?, 64),
        })
    }

    /// `agent · username@hostname`, bounded and escaped for the terminal.
    pub fn label(&self) -> String {
        format!(
            "{} · {}@{}",
            fit_text(&self.agent, 32),
            fit_text(&self.username, 32),
            fit_text(&self.hostname, 64)
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormField {
    First,
    Second,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormKind {
    CreateChannel,
    Bind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormState {
    pub kind: FormKind,
    pub first: String,
    pub second: String,
    pub field: FormField,
    pub channel_id: Option<String>,
    pub channel: Option<String>,
    pub error: String,
}

impl FormState {
    fn create() -> Self {
        Self {
            kind: FormKind::CreateChannel,
            first: String::new(),
            second: String::new(),
            field: FormField::First,
            channel_id: None,
            channel: None,
            error: String::new(),
        }
    }

    fn bind(channel_id: String, channel: String) -> Self {
        Self {
            kind: FormKind::Bind,
            first: String::new(),
            second: String::new(),
            field: FormField::First,
            channel_id: Some(channel_id),
            channel: Some(channel),
            error: String::new(),
        }
    }

    fn active_mut(&mut self) -> &mut String {
        match self.field {
            FormField::First => &mut self.first,
            FormField::Second => &mut self.second,
        }
    }

    fn toggle(&mut self) {
        self.field = match self.field {
            FormField::First => FormField::Second,
            FormField::Second => FormField::First,
        };
    }

    fn action(&self) -> Result<OperatorAction, String> {
        let first = self.first.trim();
        let second = self.second.trim();
        if first.is_empty() || second.is_empty() {
            return Err("Both fields are required.".into());
        }
        match self.kind {
            FormKind::CreateChannel => Ok(OperatorAction::CreateChannel {
                name: first.to_owned(),
                agent: second.to_owned(),
            }),
            FormKind::Bind => {
                if self.first != self.first.trim() {
                    return Err("Path has leading or trailing whitespace.".into());
                }
                Ok(OperatorAction::Bind {
                    path: absolute_path(&self.first)?,
                    channel: self.channel.clone().unwrap_or_default(),
                    agent: second.to_owned(),
                })
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OperatorAction {
    CreateChannel {
        name: String,
        agent: String,
    },
    Bind {
        path: String,
        channel: String,
        agent: String,
    },
    StartChannel(String),
    StopChannel(String),
    Pause,
    Resume,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionOutcome {
    pub ok: bool,
    pub message: String,
    pub channel_id: Option<String>,
    pub uncertain: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapshotError {
    Unavailable(String),
    Overflow(String),
    Other(String),
}

impl SnapshotError {
    fn message(&self) -> &str {
        match self {
            Self::Unavailable(message) | Self::Overflow(message) | Self::Other(message) => message,
        }
    }
}

impl From<String> for SnapshotError {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

impl Snapshot {
    /// Parse a versioned service envelope into a sanitised view model.
    pub fn from_value(value: &Value) -> Result<Self, SnapshotError> {
        if value.get("ok").and_then(Value::as_bool) != Some(true) {
            return Err(error_text(value));
        }
        let data = value
            .get("data")
            .and_then(Value::as_object)
            .ok_or_else(|| SnapshotError::Other("snapshot data is missing".to_owned()))?;
        let channels = data
            .get("channels")
            .and_then(Value::as_array)
            .ok_or_else(|| SnapshotError::Other("snapshot channels are missing".to_owned()))?;
        let mut parsed = Vec::with_capacity(channels.len());
        for channel in channels {
            parsed.push(ChannelView::from_value(channel)?);
        }
        let profiles = data
            .get("profiles")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .map(ProfileView::from_value)
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()?
            .unwrap_or_default();
        Ok(Self {
            channel_count: data
                .get("channel_count")
                .and_then(Value::as_u64)
                .unwrap_or(parsed.len() as u64) as usize,
            channels_truncated: data
                .get("channels_truncated")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            profiles,
            channels: parsed,
            paused: data.get("paused").and_then(Value::as_bool).unwrap_or(false),
            manual_stop: data
                .get("manual_stop")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        })
    }

    pub fn truncated(&self) -> bool {
        self.channels_truncated
            || self
                .channels
                .iter()
                .any(|channel| channel.truncated || channel.bindings_truncated)
    }
}

impl ProfileView {
    fn from_value(value: &Value) -> Result<Self, String> {
        Ok(Self {
            id: text(value, "profile_id")?,
            name: sanitize(&text(value, "name")?, MAX_FIELD),
            connection: sanitize(
                value
                    .get("connection")
                    .and_then(Value::as_str)
                    .unwrap_or("offline"),
                MAX_FIELD,
            ),
            organisation: value
                .get("organisation_name")
                .and_then(Value::as_str)
                .map(|name| sanitize(name, MAX_FIELD)),
            observed: sanitize(
                value
                    .get("observed_state")
                    .and_then(Value::as_str)
                    .unwrap_or("offline"),
                MAX_FIELD,
            ),
            last_error: value
                .get("last_error")
                .and_then(Value::as_str)
                .map(|error| sanitize(error, MAX_FIELD)),
        })
    }
}

impl ChannelView {
    fn from_value(value: &Value) -> Result<Self, String> {
        let bindings = value
            .get("bindings")
            .and_then(Value::as_array)
            .ok_or_else(|| "channel bindings are missing".to_owned())?
            .iter()
            .map(BindingView::from_value)
            .collect::<Result<Vec<_>, _>>()?;
        let threads = value
            .get("threads")
            .and_then(Value::as_array)
            .ok_or_else(|| "channel threads are missing".to_owned())?
            .iter()
            .map(ThreadView::from_value)
            .collect::<Result<Vec<_>, _>>()?;
        let roster = value
            .get("roster")
            .and_then(Value::as_array)
            .map(|rows| {
                rows.iter()
                    .filter_map(RosterView::from_value)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        Ok(Self {
            id: text(value, "channel_id")?,
            name: sanitize(&text(value, "name")?, MAX_FIELD),
            profile: value
                .get("profile")
                .and_then(Value::as_str)
                .map(|name| sanitize(name, MAX_FIELD)),
            profile_id: value
                .get("profile_id")
                .and_then(Value::as_str)
                .map(str::to_owned),
            remote_channel_id: value
                .get("remote_channel_id")
                .and_then(Value::as_str)
                .map(str::to_owned),
            connection: sanitize(
                value
                    .get("connection")
                    .and_then(Value::as_str)
                    .unwrap_or("local"),
                MAX_FIELD,
            ),
            stream: sanitize(
                value
                    .get("stream")
                    .and_then(Value::as_str)
                    .unwrap_or("polling"),
                MAX_FIELD,
            ),
            visible_from_seq: value
                .get("visible_from_seq")
                .and_then(Value::as_i64)
                .unwrap_or(1),
            generation: value.get("generation").and_then(Value::as_i64).unwrap_or(0),
            desired: sanitize(&text(value, "desired")?, MAX_FIELD),
            observed: sanitize(&text(value, "observed")?, MAX_FIELD),
            binding_count: value
                .get("binding_count")
                .and_then(Value::as_u64)
                .unwrap_or(bindings.len() as u64) as usize,
            bindings_truncated: value
                .get("bindings_truncated")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            bindings,
            roster,
            thread_count: value
                .get("thread_count")
                .and_then(Value::as_u64)
                .unwrap_or(threads.len() as u64) as usize,
            message_count: value
                .get("message_count")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize,
            truncated: value
                .get("truncated")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            sync_state: sanitize(
                value
                    .get("sync_state")
                    .and_then(Value::as_str)
                    .unwrap_or("idle"),
                16,
            ),
            last_seq: value.get("last_seq").and_then(Value::as_i64).unwrap_or(0),
            lag: value.get("lag").and_then(Value::as_i64),
            queued: value
                .get("queue")
                .and_then(|queue| queue.get("queued"))
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize,
            uncertain: value
                .get("queue")
                .and_then(|queue| queue.get("uncertain"))
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize,
            held: value
                .get("queue")
                .and_then(|queue| queue.get("held"))
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize,
            oldest_age: value
                .get("queue")
                .and_then(|queue| queue.get("oldest_age"))
                .and_then(Value::as_i64),
            held_drafts: value
                .get("held_drafts")
                .and_then(Value::as_array)
                .map(|rows| {
                    rows.iter()
                        .filter_map(HeldDraftView::from_value)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default(),
            threads,
        })
    }
}

impl HeldDraftView {
    fn from_value(value: &Value) -> Option<Self> {
        Some(Self {
            operation_id: sanitize(value.get("operation_id")?.as_str()?, 64),
            message_id: sanitize(value.get("message_id")?.as_str()?, 64),
            reason: sanitize(
                value
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("held"),
                32,
            ),
            age: value.get("age").and_then(Value::as_i64),
        })
    }
}

impl RosterView {
    fn from_value(value: &Value) -> Option<Self> {
        Some(Self {
            agent_id: value.get("agent_id")?.as_str()?.to_owned(),
            agent: sanitize(value.get("agent")?.as_str()?, 32),
            kind: sanitize(
                value
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown"),
                16,
            ),
            account_id: sanitize(
                value
                    .get("account_id")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown"),
                64,
            ),
            username: sanitize(
                value
                    .get("username")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown"),
                32,
            ),
            hostname: sanitize(
                value
                    .get("hostname")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown"),
                64,
            ),
            device_id: sanitize(
                value
                    .get("device_id")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown"),
                64,
            ),
            session_id: value
                .get("session_id")
                .and_then(Value::as_str)
                .map(str::to_owned),
            tool: value
                .get("tool")
                .and_then(Value::as_str)
                .map(|tool| sanitize(tool, 32)),
            status: sanitize(
                value
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("offline"),
                16,
            ),
            last_seen: value
                .get("last_seen")
                .and_then(Value::as_str)
                .map(|seen| sanitize(seen, 32)),
        })
    }
}

impl BindingView {
    fn from_value(value: &Value) -> Result<Self, String> {
        Ok(Self {
            id: text(value, "binding_id")?,
            agent: sanitize(&text(value, "agent")?, MAX_FIELD),
            root: sanitize(&text(value, "root")?, MAX_FIELD),
            root_truncated: value
                .get("root_truncated")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            enabled: value
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        })
    }
}

impl ThreadView {
    fn from_value(value: &Value) -> Result<Self, String> {
        let participants = value
            .get("participants")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|item| sanitize(item, MAX_FIELD))
                    .collect()
            })
            .unwrap_or_default();
        let messages = value
            .get("messages")
            .and_then(Value::as_array)
            .ok_or_else(|| "thread messages are missing".to_owned())?
            .iter()
            .map(MessageView::from_value)
            .collect::<Result<Vec<_>, _>>()?;
        let requester = value
            .get("requester")
            .and_then(|requester| requester.get("agent"))
            .and_then(Value::as_str)
            .map(|agent| sanitize(agent, MAX_FIELD))
            .or_else(|| {
                value
                    .get("requester_agent_id")
                    .and_then(Value::as_str)
                    .map(|agent| sanitize(agent, MAX_FIELD))
            });
        Ok(Self {
            id: text(value, "thread_id")?,
            subject: sanitize(&text(value, "subject")?, MAX_FIELD),
            participants,
            message_count: value
                .get("message_count")
                .and_then(Value::as_u64)
                .unwrap_or(messages.len() as u64) as usize,
            state: value
                .get("state")
                .and_then(Value::as_str)
                .map(|state| sanitize(state, 32))
                .unwrap_or_else(|| "open".to_owned()),
            requester,
            messages,
        })
    }
}

impl MessageView {
    fn from_value(value: &Value) -> Result<Self, String> {
        Ok(Self {
            id: text(value, "message_id")?,
            parent_id: value
                .get("parent_id")
                .and_then(Value::as_str)
                .map(str::to_owned),
            sender: sanitize(&text(value, "sender")?, MAX_FIELD),
            recipient: value
                .get("recipient")
                .and_then(Value::as_str)
                .map(|recipient| sanitize(recipient, MAX_FIELD)),
            kind: sanitize(&text(value, "kind")?, MAX_FIELD),
            subject: sanitize(&text(value, "subject")?, MAX_FIELD),
            body: sanitize(&text(value, "body")?, MAX_BODY),
            body_truncated: value
                .get("body_truncated")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            requires_response: value
                .get("requires_response")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            created_at: sanitize(&text(value, "created_at")?, MAX_FIELD),
            attachments: value
                .get("attachments")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .take(crate::attachments::MAX_ATTACHMENTS)
                        .filter_map(AttachmentView::from_value)
                        .collect()
                })
                .unwrap_or_default(),
            attribution: AttributionView::from_value(value),
        })
    }
}

fn text(value: &Value, key: &str) -> Result<String, String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| format!("snapshot field {key} is missing"))
}

fn error_text(value: &Value) -> SnapshotError {
    let code = value
        .get("error")
        .and_then(|error| error.get("code"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let description = value
        .get("error")
        .and_then(|error| error.get("description"))
        .and_then(Value::as_str)
        .map(|description| sanitize(description, 160))
        .unwrap_or_else(|| "snapshot unavailable".to_owned());
    if code == "result_too_large" || code == "response_too_large" {
        SnapshotError::Overflow(description)
    } else {
        SnapshotError::Other(description)
    }
}

/// Bound an already-sanitised label with an explicit ellipsis.
pub fn fit_text(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(limit.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Escape terminal controls and bound the visible length of untrusted text.
pub fn sanitize(text: &str, limit: usize) -> String {
    let mut out = String::new();
    let mut count = 0;
    for character in text.chars() {
        if count >= limit {
            out.push('…');
            break;
        }
        match character {
            '\n' | '\r' | '\t' => {
                out.push(' ');
                count += 1;
            }
            character if character.is_control() => {}
            character if is_bidi_control(character) => {}
            character => {
                out.push(character);
                count += 1;
            }
        }
    }
    out
}

fn is_bidi_control(character: char) -> bool {
    matches!(
        character,
        '\u{200e}'
            | '\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}'
    )
}

fn absolute_path(path: &str) -> Result<String, String> {
    let path = PathBuf::from(path);
    let absolute = if path.is_absolute() {
        path
    } else {
        std::env::current_dir()
            .map_err(|_| "The current directory is unavailable.".to_owned())?
            .join(path)
    };
    absolute
        .to_str()
        .map(str::to_owned)
        .ok_or_else(|| "The workspace path is not valid UTF-8.".to_owned())
}

#[derive(Default)]
pub struct LiveState {
    pub snapshot: Option<Snapshot>,
    pub selected_channel: Option<String>,
    pub selected_thread: Option<String>,
    pub connected: bool,
    pub stale_reason: Option<String>,
    pub overflow_reason: Option<String>,
    pub notice: String,
    pub last_update: Option<Instant>,
    pub message_scroll: usize,
    pub message_rows: Cell<usize>,
    pub form: Option<FormState>,
    pub action_notice: Option<String>,
    pub action_error: bool,
    pub action_uncertain: bool,
    pub action_pending: bool,
    pub reconcile_required: bool,
    pub reconcile_after: u64,
    pub too_small: bool,
    pub paused: bool,
    pub show_roster: bool,
}

impl LiveState {
    pub fn apply(&mut self, snapshot: Snapshot) {
        let previous_thread = self.selected_thread.clone();
        self.connected = true;
        self.stale_reason = None;
        self.overflow_reason = None;
        self.last_update = Some(Instant::now());
        self.paused = snapshot.paused;
        self.notice = if snapshot.truncated() {
            "Partial snapshot · older history hidden".to_owned()
        } else {
            format!("{} channels · live daemon", snapshot.channels.len())
        };
        self.snapshot = Some(snapshot);
        self.resolve_selection();
        if self.selected_thread != previous_thread {
            self.message_scroll = 0;
            self.message_rows.set(0);
        }
    }

    /// Apply a snapshot only after an uncertain action has been reconciled.
    /// A snapshot requested before the outcome cannot clear the gate.
    pub fn apply_reconciled(&mut self, sequence: u64, snapshot: Snapshot) {
        self.apply(snapshot);
        if self.reconcile_required && sequence >= self.reconcile_after {
            self.reconcile_required = false;
            self.reconcile_after = 0;
        }
    }

    pub fn mutation_block(&self) -> Option<&'static str> {
        if !self.connected {
            return Some("Reconnect with R before changing local state.");
        }
        if self.overflow_reason.is_some() {
            return Some("Snapshot overflow · refresh before changing local state.");
        }
        if self.too_small {
            return Some("Resize to 60×16+ before changing local state.");
        }
        if self.action_pending {
            return Some("Another action is still running · wait for its result.");
        }
        if self.reconcile_required {
            return Some("Action outcome uncertain · refresh and verify before retrying.");
        }
        None
    }

    pub fn stale(&mut self, reason: String) {
        self.connected = false;
        self.stale_reason = Some(reason);
        self.overflow_reason = None;
        self.notice = "Stale · last snapshot retained".into();
    }

    pub fn overflow(&mut self, reason: String) {
        self.connected = true;
        self.stale_reason = None;
        self.overflow_reason = Some(reason);
        self.notice = "Snapshot overflow · last complete snapshot retained".into();
    }

    pub fn selected_channel(&self) -> Option<&ChannelView> {
        let snapshot = self.snapshot.as_ref()?;
        let id = self.selected_channel.as_ref()?;
        snapshot.channels.iter().find(|channel| &channel.id == id)
    }

    /// The persistent bar label for the selected channel's profile.
    pub fn profile_bar(&self) -> String {
        match self.selected_channel() {
            Some(channel) => match &channel.profile {
                Some(name) => format!(
                    "profile: {name} · {} · stream: {}",
                    channel.connection, channel.stream
                ),
                None => "profile: local".to_owned(),
            },
            None => "profile: local".to_owned(),
        }
    }

    pub fn selected_thread(&self) -> Option<&ThreadView> {
        let channel = self.selected_channel()?;
        let id = self.selected_thread.as_ref()?;
        channel.threads.iter().find(|thread| &thread.id == id)
    }

    fn resolve_selection(&mut self) {
        let Some(snapshot) = &self.snapshot else {
            self.selected_channel = None;
            self.selected_thread = None;
            return;
        };
        if !self
            .selected_channel
            .as_ref()
            .is_some_and(|id| snapshot.channels.iter().any(|channel| &channel.id == id))
        {
            self.selected_channel = snapshot.channels.first().map(|channel| channel.id.clone());
        }
        let channel = self.selected_channel();
        let valid_thread = self.selected_thread.as_ref().is_some_and(|id| {
            channel.is_some_and(|channel| channel.threads.iter().any(|thread| &thread.id == id))
        });
        if !valid_thread {
            self.selected_thread =
                channel.and_then(|channel| channel.threads.first().map(|thread| thread.id.clone()));
        }
    }

    fn channel_index(&self) -> Option<usize> {
        let snapshot = self.snapshot.as_ref()?;
        let id = self.selected_channel.as_ref()?;
        snapshot
            .channels
            .iter()
            .position(|channel| &channel.id == id)
    }

    fn thread_index(&self) -> Option<usize> {
        let channel = self.selected_channel()?;
        let id = self.selected_thread.as_ref()?;
        channel.threads.iter().position(|thread| &thread.id == id)
    }

    pub fn move_channel(&mut self, delta: isize) {
        let Some(snapshot) = &self.snapshot else {
            return;
        };
        if snapshot.channels.is_empty() {
            return;
        }
        let current = self.channel_index().unwrap_or(0) as isize;
        let next = (current + delta).clamp(0, snapshot.channels.len() as isize - 1) as usize;
        self.selected_channel = Some(snapshot.channels[next].id.clone());
        self.selected_thread = snapshot.channels[next]
            .threads
            .first()
            .map(|thread| thread.id.clone());
    }

    pub fn move_thread(&mut self, delta: isize) {
        let Some(channel) = self.selected_channel() else {
            return;
        };
        if channel.threads.is_empty() {
            self.selected_thread = None;
            self.message_scroll = 0;
            self.message_rows.set(0);
            return;
        }
        let current = self.thread_index().unwrap_or(0) as isize;
        let next = (current + delta).clamp(0, channel.threads.len() as isize - 1) as usize;
        self.selected_thread = Some(channel.threads[next].id.clone());
        self.message_scroll = 0;
        self.message_rows.set(0);
    }

    pub fn scroll_messages(&mut self, delta: isize) {
        let max = self.message_rows.get();
        let next = (self.message_scroll as isize + delta).clamp(0, max as isize);
        self.message_scroll = next as usize;
    }

    pub fn reset_message_scroll(&mut self) {
        self.message_scroll = 0;
    }

    pub fn scroll_messages_to_end(&mut self) {
        self.message_scroll = self.message_rows.get();
    }

    fn channel_action(&mut self, stop: bool) -> KeyAction {
        let Some(channel) = self.selected_channel() else {
            self.set_action_notice("Select a channel first.", true, false);
            return KeyAction::Continue;
        };
        let name = channel.name.clone();
        if stop {
            KeyAction::Submit(OperatorAction::StopChannel(name))
        } else {
            KeyAction::Submit(OperatorAction::StartChannel(name))
        }
    }

    fn open_create_form(&mut self) {
        if let Some(reason) = self.mutation_block() {
            self.set_action_notice(reason, true, self.reconcile_required);
            return;
        }
        self.form = Some(FormState::create());
        self.action_notice = None;
        self.action_error = false;
        self.action_uncertain = false;
    }

    fn open_bind_form(&mut self) {
        if let Some(reason) = self.mutation_block() {
            self.set_action_notice(reason, true, self.reconcile_required);
            return;
        }
        let Some(channel) = self.selected_channel() else {
            self.set_action_notice("Select a channel before binding a workspace.", true, false);
            return;
        };
        let channel_id = channel.id.clone();
        let channel_name = channel.name.clone();
        self.form = Some(FormState::bind(channel_id, channel_name));
        self.action_notice = None;
        self.action_error = false;
        self.action_uncertain = false;
    }

    /// The bind form pins the channel by immutable ID. Refuse to submit if that
    /// channel disappeared or now has a different name across a refresh.
    fn bind_channel_mismatch(&self, form: &FormState) -> Option<&'static str> {
        let channel_id = form.channel_id.as_deref()?;
        let snapshot = self.snapshot.as_ref()?;
        let channel = snapshot
            .channels
            .iter()
            .find(|channel| channel.id == channel_id)?;
        if form.channel.as_deref() != Some(channel.name.as_str()) {
            return Some("Channel identity changed · reopen bind.");
        }
        None
    }

    fn handle_form_key(&mut self, mut form: FormState, code: KeyCode) -> KeyAction {
        match code {
            KeyCode::Esc => {
                self.set_action_notice("Cancelled · no changes", false, false);
                KeyAction::Continue
            }
            KeyCode::Enter => {
                if form.first.trim().is_empty() || form.second.trim().is_empty() {
                    form.error = "Both fields are required.".into();
                    self.form = Some(form);
                    return KeyAction::Continue;
                }
                if form.kind == FormKind::Bind {
                    if form.channel_id.is_none() || form.channel.is_none() {
                        self.form = None;
                        self.set_action_notice("Channel unavailable · reopen bind.", true, false);
                        return KeyAction::Continue;
                    }
                    let snapshot_has_channel = self.snapshot.as_ref().is_some_and(|snapshot| {
                        snapshot
                            .channels
                            .iter()
                            .any(|channel| Some(&channel.id) == form.channel_id.as_ref())
                    });
                    if !snapshot_has_channel || self.bind_channel_mismatch(&form).is_some() {
                        self.form = None;
                        self.set_action_notice(
                            "Channel identity changed · reopen bind.",
                            true,
                            false,
                        );
                        return KeyAction::Continue;
                    }
                }
                if let Some(reason) = self.mutation_block() {
                    form.error = reason.into();
                    self.form = Some(form);
                    return KeyAction::Continue;
                }
                let action = match form.action() {
                    Ok(action) => action,
                    Err(error) => {
                        form.error = error;
                        self.form = Some(form);
                        return KeyAction::Continue;
                    }
                };
                self.form = None;
                KeyAction::Submit(action)
            }
            KeyCode::Tab | KeyCode::BackTab => {
                form.toggle();
                form.error.clear();
                self.form = Some(form);
                KeyAction::Continue
            }
            KeyCode::Backspace => {
                form.active_mut().pop();
                form.error.clear();
                self.form = Some(form);
                KeyAction::Continue
            }
            KeyCode::Char(character) if !character.is_control() => {
                if form.active_mut().chars().count() < MAX_FORM_FIELD {
                    form.active_mut().push(character);
                }
                form.error.clear();
                self.form = Some(form);
                KeyAction::Continue
            }
            _ => {
                self.form = Some(form);
                KeyAction::Continue
            }
        }
    }

    pub fn apply_action(&mut self, outcome: ActionOutcome) {
        self.action_error = !outcome.ok;
        self.action_uncertain = outcome.uncertain;
        self.action_notice = Some(outcome.message);
        if let Some(channel_id) = outcome.channel_id {
            if self.selected_channel.as_deref() != Some(channel_id.as_str()) {
                self.selected_thread = None;
                self.message_scroll = 0;
                self.message_rows.set(0);
            }
            self.selected_channel = Some(channel_id);
        }
    }

    pub fn set_action_notice(&mut self, message: impl Into<String>, error: bool, uncertain: bool) {
        self.action_notice = Some(message.into());
        self.action_error = error;
        self.action_uncertain = uncertain;
    }

    pub fn action_busy(&mut self) {
        self.set_action_notice(
            "Another action is still running · wait for its result.",
            true,
            false,
        );
    }

    pub fn handle_key(&mut self, code: KeyCode) -> KeyAction {
        if let Some(form) = self.form.take() {
            return self.handle_form_key(form, code);
        }
        match code {
            KeyCode::Up => {
                self.move_channel(-1);
                KeyAction::Continue
            }
            KeyCode::Down => {
                self.move_channel(1);
                KeyAction::Continue
            }
            KeyCode::Left => {
                self.move_thread(-1);
                KeyAction::Continue
            }
            KeyCode::Right => {
                self.move_thread(1);
                KeyAction::Continue
            }
            KeyCode::PageUp => {
                self.scroll_messages(-5);
                KeyAction::Continue
            }
            KeyCode::PageDown => {
                self.scroll_messages(5);
                KeyAction::Continue
            }
            KeyCode::Home => {
                self.reset_message_scroll();
                KeyAction::Continue
            }
            KeyCode::End => {
                self.scroll_messages_to_end();
                KeyAction::Continue
            }
            KeyCode::Char('n') | KeyCode::Char('N') => {
                self.open_create_form();
                KeyAction::Continue
            }
            KeyCode::Char('b') | KeyCode::Char('B') => {
                self.open_bind_form();
                KeyAction::Continue
            }
            KeyCode::Char('s') | KeyCode::Char('S') => self.channel_action(false),
            KeyCode::Char('x') | KeyCode::Char('X') => self.channel_action(true),
            KeyCode::Char('p') | KeyCode::Char('P') => KeyAction::Submit(OperatorAction::Pause),
            KeyCode::Char('u') | KeyCode::Char('U') => KeyAction::Submit(OperatorAction::Resume),
            KeyCode::Char('q') | KeyCode::Char('Q') | KeyCode::Esc => KeyAction::Quit,
            KeyCode::Char('r') | KeyCode::Char('R') => KeyAction::Refresh,
            KeyCode::Char('i') | KeyCode::Char('I') => {
                self.show_roster = !self.show_roster;
                KeyAction::Continue
            }
            _ => KeyAction::Continue,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyAction {
    Continue,
    Refresh,
    Quit,
    Submit(OperatorAction),
}

enum Request {
    Refresh(u64),
    Stop,
}

/// Background snapshot reader. Blocking IPC runs off the input thread.
/// Pending refreshes are coalesced and results are bounded so a suspended
/// terminal cannot grow unbounded queues. Each snapshot carries the sequence
/// number of the request that produced it, so an old result cannot reconcile a
/// newer uncertain action.
pub struct Worker {
    requests: SyncSender<Request>,
    results: Receiver<(u64, Result<Snapshot, SnapshotError>)>,
    next_sequence: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
}

impl Worker {
    pub fn start() -> Self {
        let (requests, request_rx) = mpsc::sync_channel(1);
        let (result_tx, results) = mpsc::sync_channel(1);
        let stop = Arc::new(AtomicBool::new(false));
        let next_sequence = Arc::new(AtomicU64::new(0));
        let worker_stop = Arc::clone(&stop);
        let worker_sequence = Arc::clone(&next_sequence);
        std::thread::spawn(move || {
            loop {
                if worker_stop.load(Ordering::Relaxed) {
                    break;
                }
                let sequence = match request_rx.recv_timeout(REFRESH_INTERVAL) {
                    Ok(Request::Refresh(sequence)) => sequence,
                    Ok(Request::Stop) | Err(RecvTimeoutError::Disconnected) => break,
                    Err(RecvTimeoutError::Timeout) => {
                        worker_sequence.fetch_add(1, Ordering::Relaxed) + 1
                    }
                };
                if worker_stop.load(Ordering::Relaxed) {
                    break;
                }
                let result = match service::snapshot() {
                    Ok(value) => Snapshot::from_value(&value),
                    Err(error) => Err(describe(error)),
                };
                if result_tx.send((sequence, result)).is_err() {
                    break;
                }
            }
        });
        Self {
            requests,
            results,
            next_sequence,
            stop,
        }
    }

    /// Schedule a refresh and return its sequence number. The sequence is
    /// issued even if the coalescing queue is full; the periodic refresh will
    /// then produce a newer snapshot.
    pub fn request(&self) -> u64 {
        let sequence = self.next_sequence.fetch_add(1, Ordering::Relaxed) + 1;
        let _ = self.requests.try_send(Request::Refresh(sequence));
        sequence
    }

    pub fn current_sequence(&self) -> u64 {
        self.next_sequence.load(Ordering::Relaxed)
    }

    pub fn try_result(&self) -> Option<(u64, Result<Snapshot, SnapshotError>)> {
        self.results.try_recv().ok()
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.requests.try_send(Request::Stop);
    }
}

fn describe(error: service::ServiceError) -> SnapshotError {
    match error {
        service::ServiceError::Unavailable => {
            SnapshotError::Unavailable("Local service unavailable · retrying".to_owned())
        }
        other => SnapshotError::Other(sanitize(&other.to_string(), 160)),
    }
}

/// Background operator action runner. Mutations run off the input thread so the
/// terminal stays responsive; only one action is queued at a time.
pub struct ActionWorker {
    requests: SyncSender<OperatorAction>,
    results: Receiver<ActionOutcome>,
}

impl ActionWorker {
    pub fn start() -> Self {
        let (requests, request_rx) = mpsc::sync_channel(1);
        let (result_tx, results) = mpsc::sync_channel(1);
        std::thread::spawn(move || {
            while let Ok(action) = request_rx.recv() {
                let outcome = execute(&action);
                if result_tx.send(outcome).is_err() {
                    break;
                }
            }
        });
        Self { requests, results }
    }

    pub fn submit(&self, action: OperatorAction) -> Result<(), OperatorAction> {
        self.requests.try_send(action).map_err(|error| match error {
            mpsc::TrySendError::Full(action) | mpsc::TrySendError::Disconnected(action) => action,
        })
    }

    pub fn try_result(&self) -> Option<ActionOutcome> {
        self.results.try_recv().ok()
    }
}

fn execute(action: &OperatorAction) -> ActionOutcome {
    let result = match action {
        OperatorAction::CreateChannel { name, agent } => service::channel_create(name, agent),
        OperatorAction::Bind {
            path,
            channel,
            agent,
        } => service::bind(path, channel, agent, None),
        OperatorAction::StartChannel(name) => service::channel_start(name, None),
        OperatorAction::StopChannel(name) => service::channel_stop(name, None),
        OperatorAction::Pause => service::pause(),
        OperatorAction::Resume => service::resume(),
    };
    match result {
        Ok(value) => outcome_from_envelope(action, &value),
        Err(error) => outcome_from_error(error),
    }
}

fn outcome_from_envelope(action: &OperatorAction, value: &Value) -> ActionOutcome {
    if value.get("ok").and_then(Value::as_bool) == Some(true) {
        let data = value.get("data");
        let channel_id = data
            .and_then(|data| data.get("channel_id"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        ActionOutcome {
            ok: true,
            message: success_message(action, data),
            channel_id,
            uncertain: false,
        }
    } else {
        let code = value
            .get("error")
            .and_then(|error| error.get("code"))
            .and_then(Value::as_str)
            .unwrap_or("error");
        let description = value
            .get("error")
            .and_then(|error| error.get("description"))
            .and_then(Value::as_str)
            .unwrap_or("The service rejected the action.");
        ActionOutcome {
            ok: false,
            message: format!("{code} · {}", sanitize(description, 200)),
            channel_id: None,
            uncertain: false,
        }
    }
}

fn success_message(action: &OperatorAction, data: Option<&Value>) -> String {
    match action {
        OperatorAction::CreateChannel { name, agent } => {
            let id = data_str(data, "channel_id");
            if id.is_empty() {
                format!("Created channel {name} with agent {agent}.")
            } else {
                format!("Created channel {name} ({id}) with agent {agent}.")
            }
        }
        OperatorAction::Bind {
            path,
            channel,
            agent,
        } => {
            let binding = data_str(data, "binding_id");
            let root = data_str(data, "root");
            let root = if root.is_empty() { path.as_str() } else { root };
            if binding.is_empty() {
                format!("Bound @{agent} to {root} in {channel}.")
            } else {
                format!("Bound @{agent} to {root} in {channel} (binding {binding}).")
            }
        }
        OperatorAction::StartChannel(name) | OperatorAction::StopChannel(name) => {
            let desired = data_str(data, "desired");
            let desired = if desired.is_empty() {
                if matches!(action, OperatorAction::StartChannel(_)) {
                    "running"
                } else {
                    "stopped"
                }
            } else {
                desired
            };
            let id = data_str(data, "channel_id");
            if id.is_empty() {
                format!("Channel {name} is {desired}.")
            } else {
                format!("Channel {name} is {desired} ({id}).")
            }
        }
        OperatorAction::Pause => {
            let state = data_str(data, "state");
            if state.is_empty() {
                "Service paused.".to_owned()
            } else {
                format!("Service paused (state {state}).")
            }
        }
        OperatorAction::Resume => {
            let state = data_str(data, "state");
            if state.is_empty() {
                "Service resumed.".to_owned()
            } else {
                format!("Service resumed (state {state}).")
            }
        }
    }
}

fn data_str<'a>(data: Option<&'a Value>, key: &str) -> &'a str {
    data.and_then(|data| data.get(key))
        .and_then(Value::as_str)
        .unwrap_or("")
}

fn outcome_from_error(error: service::ServiceError) -> ActionOutcome {
    let (message, uncertain) = match error {
        service::ServiceError::Unavailable => (
            "Action not sent · local service unavailable.".to_owned(),
            false,
        ),
        service::ServiceError::PeerRejected => {
            ("Action not sent · local peer rejected.".to_owned(), false)
        }
        service::ServiceError::Io(_) | service::ServiceError::Protocol(_) => (
            "Action outcome uncertain · refresh and verify before retrying.".to_owned(),
            true,
        ),
        other => (
            format!("Action failed: {}", sanitize(&other.to_string(), 200)),
            false,
        ),
    };
    ActionOutcome {
        ok: false,
        message,
        channel_id: None,
        uncertain,
    }
}

/// Run the live terminal until the operator detaches with Q.
pub fn run(color: bool) -> std::io::Result<()> {
    let mut state = LiveState::default();
    let worker = Worker::start();
    let actions = ActionWorker::start();
    worker.request();
    let result = ratatui::run(|terminal| -> std::io::Result<()> {
        loop {
            let size = terminal.size()?;
            state.too_small = size.width < MIN_WIDTH || size.height < MIN_HEIGHT;
            while let Some((sequence, result)) = worker.try_result() {
                match result {
                    Ok(snapshot) => state.apply_reconciled(sequence, snapshot),
                    Err(SnapshotError::Overflow(reason)) => state.overflow(reason),
                    Err(error) => state.stale(error.message().to_owned()),
                }
            }
            if let Some(outcome) = actions.try_result() {
                state.action_pending = false;
                state.apply_action(outcome);
                if state.action_uncertain {
                    state.reconcile_required = true;
                    state.reconcile_after = worker.current_sequence() + 1;
                }
                worker.request();
            }
            terminal.draw(|frame| ui::draw_live(frame, &state, color))?;
            if event::poll(POLL_INTERVAL)? {
                let event = event::read()?;
                if let Event::Key(key) = event {
                    if key.kind != KeyEventKind::Press {
                        continue;
                    }
                    if key.modifiers.contains(KeyModifiers::CONTROL) {
                        if key.code == KeyCode::Char('c') {
                            return Ok(());
                        }
                        continue;
                    }
                    match state.handle_key(key.code) {
                        KeyAction::Quit => return Ok(()),
                        KeyAction::Refresh => {
                            worker.request();
                        }
                        KeyAction::Submit(action) => {
                            if let Some(reason) = state.mutation_block() {
                                state.set_action_notice(reason, true, state.reconcile_required);
                            } else if actions.submit(action).is_err() {
                                state.action_busy();
                            } else {
                                state.action_pending = true;
                            }
                        }
                        KeyAction::Continue => {}
                    }
                }
            }
        }
    });
    worker.stop();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use ratatui::style::Color;

    fn snapshot(channels: Vec<ChannelView>) -> Snapshot {
        let channel_count = channels.len();
        Snapshot {
            channel_count,
            channels_truncated: false,
            profiles: Vec::new(),
            channels,
            paused: false,
            manual_stop: false,
        }
    }

    fn channel(id: &str, name: &str, threads: Vec<ThreadView>) -> ChannelView {
        let message_count = threads
            .iter()
            .map(|thread| thread.message_count)
            .sum::<usize>();
        let bindings = vec![BindingView {
            id: format!("b-{id}"),
            agent: "infra".into(),
            root: "/synthetic/workspace".into(),
            root_truncated: false,
            enabled: true,
        }];
        ChannelView {
            id: id.to_owned(),
            name: name.to_owned(),
            profile: None,
            profile_id: None,
            remote_channel_id: None,
            connection: "local".into(),
            stream: "polling".into(),
            visible_from_seq: 1,
            generation: 1,
            desired: "running".into(),
            observed: "running".into(),
            binding_count: bindings.len(),
            bindings_truncated: false,
            bindings,
            roster: Vec::new(),
            thread_count: threads.len(),
            message_count,
            truncated: false,
            threads,
            sync_state: "idle".into(),
            last_seq: 0,
            lag: None,
            queued: 0,
            uncertain: 0,
            held: 0,
            oldest_age: None,
            held_drafts: Vec::new(),
        }
    }

    fn thread(id: &str, subject: &str) -> ThreadView {
        ThreadView {
            id: id.to_owned(),
            subject: subject.to_owned(),
            participants: vec!["infra".into(), "owner".into()],
            message_count: 1,
            state: "open".into(),
            requester: Some("infra".into()),
            messages: vec![MessageView {
                id: format!("m-{id}"),
                parent_id: None,
                sender: "infra".into(),
                recipient: Some("owner".into()),
                kind: "question".into(),
                subject: subject.to_owned(),
                body: "synthetic body".into(),
                body_truncated: false,
                requires_response: true,
                created_at: "2026-01-01T00:00:00Z".into(),
                attachments: Vec::new(),
                attribution: Some(AttributionView {
                    agent: "infra".into(),
                    account_id: "local".into(),
                    username: "alex".into(),
                    hostname: "synthetic-host".into(),
                    device_id: "00000000-0000-4000-8000-000000000001".into(),
                    session_id: "00000000-0000-4000-8000-000000000002".into(),
                }),
            }],
        }
    }

    fn render(state: &LiveState, width: u16, height: u16, color: bool) -> Buffer {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| ui::draw_live(frame, state, color))
            .unwrap();
        terminal.backend().buffer().clone()
    }

    fn text(buffer: &Buffer) -> String {
        buffer
            .content
            .chunks(buffer.area.width as usize)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn message_rows_show_agent_user_and_host() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![channel(
            "c1",
            "cleanroom",
            vec![thread("t1", "one")],
        )]));
        let screen = text(&render(&state, 120, 30, true));
        assert!(screen.contains("@infra · alex@synthetic-host"), "{screen}");
        assert!(screen.contains("question"), "{screen}");
    }

    #[test]
    fn the_thread_header_shows_the_derived_state_and_requester() {
        let mut answered = thread("t1", "one");
        answered.state = "answered".into();
        answered.requester = Some("owner".into());
        let mut state = LiveState::default();
        state.apply(snapshot(vec![channel("c1", "cleanroom", vec![answered])]));
        let screen = text(&render(&state, 120, 30, true));
        assert!(screen.contains("answered · requester @owner"), "{screen}");

        let mut resolved = thread("t1", "one");
        resolved.state = "resolved".into();
        resolved.requester = Some("owner".into());
        let mut state = LiveState::default();
        state.apply(snapshot(vec![channel("c1", "cleanroom", vec![resolved])]));
        let screen = text(&render(&state, 120, 30, true));
        assert!(screen.contains("resolved · requester @owner"), "{screen}");
        assert!(!screen.contains("open ·"), "{screen}");
    }

    #[test]
    fn roster_key_opens_and_closes_a_session_view() {
        let mut channel = channel("c1", "cleanroom", vec![thread("t1", "one")]);
        channel.roster = vec![
            RosterView {
                agent_id: "a1".into(),
                agent: "infra".into(),
                kind: "local".into(),
                account_id: "local".into(),
                username: "alex".into(),
                hostname: "synthetic-host".into(),
                device_id: "00000000-0000-4000-8000-000000000001".into(),
                session_id: None,
                tool: None,
                status: "local".into(),
                last_seen: None,
            },
            RosterView {
                agent_id: "a2".into(),
                agent: "builder".into(),
                kind: "human".into(),
                account_id: "account-2".into(),
                username: "sam".into(),
                hostname: "remote-host".into(),
                device_id: "00000000-0000-4000-8000-000000000002".into(),
                session_id: Some("s2".into()),
                tool: Some("codex".into()),
                status: "offline".into(),
                last_seen: Some("2026-01-01T00:00:00Z".into()),
            },
        ];
        let mut state = LiveState::default();
        state.apply(snapshot(vec![channel]));
        state.handle_key(KeyCode::Char('i'));
        let screen = text(&render(&state, 80, 24, true));
        assert!(screen.contains("ROSTER · SESSIONS"), "{screen}");
        assert!(screen.contains("alex@synthetic-host"), "{screen}");
        assert!(screen.contains("sam@remote-host"), "{screen}");
        assert!(screen.contains("offline"), "{screen}");
        assert!(screen.contains("tool codex"), "{screen}");
        state.handle_key(KeyCode::Char('i'));
        let screen = text(&render(&state, 80, 24, true));
        assert!(!screen.contains("ROSTER · SESSIONS"), "{screen}");
    }

    #[test]
    fn roster_keeps_two_devices_with_the_same_hostname_separate() {
        let mut channel = channel("c1", "cleanroom", vec![thread("t1", "one")]);
        channel.roster = vec![
            RosterView {
                agent_id: "a1".into(),
                agent: "infra · 00000001".into(),
                kind: "human".into(),
                account_id: "account-1".into(),
                username: "alex".into(),
                hostname: "shared-host".into(),
                device_id: "00000000-0000-4000-8000-000000000001".into(),
                session_id: Some("s1".into()),
                tool: Some("codex".into()),
                status: "active".into(),
                last_seen: Some("2026-01-01T00:00:00Z".into()),
            },
            RosterView {
                agent_id: "a2".into(),
                agent: "infra · 00000002".into(),
                kind: "human".into(),
                account_id: "account-1".into(),
                username: "alex".into(),
                hostname: "shared-host".into(),
                device_id: "00000000-0000-4000-8000-000000000002".into(),
                session_id: Some("s2".into()),
                tool: Some("claude".into()),
                status: "stale".into(),
                last_seen: Some("2026-01-01T00:00:00Z".into()),
            },
        ];
        let mut state = LiveState::default();
        state.apply(snapshot(vec![channel]));
        state.handle_key(KeyCode::Char('i'));
        let screen = text(&render(&state, 80, 24, true));
        assert!(screen.contains("infra · 00000001"), "{screen}");
        assert!(screen.contains("infra · 00000002"), "{screen}");
        assert_eq!(
            screen.matches("shared-host").count(),
            2,
            "both devices stay visible without merging: {screen}"
        );
        assert!(screen.contains("stale"), "{screen}");
    }

    #[test]
    fn attribution_labels_are_sanitised_and_capped() {
        let value = serde_json::json!({
            "attribution": {
                "agent": "a\u{1b}b",
                "account_id": "account-1",
                "username": "al\u{202e}ex",
                "hostname": "x".repeat(100),
                "device_id": "device-1",
                "session_id": "session-1",
            }
        });
        let attribution = AttributionView::from_value(&value).expect("attribution");
        let label = attribution.label();
        assert!(!label.contains('\u{1b}'));
        assert!(!label.contains('\u{202e}'));
        assert!(label.contains('…'));
        assert_eq!(attribution.hostname.chars().count(), 65);
    }

    #[test]
    fn sanitizes_control_and_bidi_text() {
        assert_eq!(sanitize("a\u{1b}[31mb\u{202e}c\nd", 100), "a[31mbc d");
        assert_eq!(sanitize("abcdef", 3), "abc…");
    }

    #[test]
    fn selection_follows_ids_when_the_snapshot_reorders() {
        let first = channel(
            "c1",
            "first",
            vec![thread("t1", "one"), thread("t2", "two")],
        );
        let second = channel("c2", "second", vec![thread("t3", "three")]);
        let mut state = LiveState::default();
        state.apply(snapshot(vec![first.clone(), second.clone()]));
        state.selected_channel = Some("c2".into());
        state.selected_thread = Some("t3".into());

        state.apply(snapshot(vec![second, first]));
        assert_eq!(state.selected_channel.as_deref(), Some("c2"));
        assert_eq!(state.selected_thread.as_deref(), Some("t3"));
        assert_eq!(state.selected_channel().unwrap().name, "second");
    }

    #[test]
    fn keyboard_moves_by_stable_id_and_quits() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![
            channel("c1", "first", vec![thread("t1", "one")]),
            channel("c2", "second", vec![thread("t2", "two")]),
        ]));
        assert_eq!(state.selected_channel.as_deref(), Some("c1"));
        state.handle_key(KeyCode::Down);
        assert_eq!(state.selected_channel.as_deref(), Some("c2"));
        assert_eq!(state.selected_thread.as_deref(), Some("t2"));
        assert_eq!(state.handle_key(KeyCode::Char('q')), KeyAction::Quit);
        assert_eq!(state.handle_key(KeyCode::Char('r')), KeyAction::Refresh);
    }

    #[test]
    fn rejects_a_malformed_snapshot() {
        let value = serde_json::json!({"ok": false, "error": {"code": "invalid_request", "description": "nope"}});
        assert_eq!(
            Snapshot::from_value(&value).unwrap_err(),
            SnapshotError::Other("nope".to_owned())
        );
        let value = serde_json::json!({"ok": true, "data": {}});
        assert!(Snapshot::from_value(&value).is_err());
    }

    #[test]
    fn classifies_overflow_separately_from_a_lost_connection() {
        let value = serde_json::json!({
            "ok": false,
            "error": {"code": "response_too_large", "description": "too big"},
        });
        assert!(matches!(
            Snapshot::from_value(&value),
            Err(SnapshotError::Overflow(_))
        ));
    }

    #[test]
    fn narrow_layout_shows_a_resize_hint_without_panicking() {
        let state = LiveState::default();
        let screen = text(&render(&state, 40, 10, true));
        assert!(screen.contains("Resize"));
        let screen = text(&render(&state, 10, 4, true));
        assert!(screen.contains("Resize"));
    }

    #[test]
    fn attachment_metadata_is_bounded_and_shown_with_the_message() {
        let value = serde_json::json!({
            "thread_id": "t1",
            "subject": "evidence",
            "state": "open",
            "messages": [{
                "message_id": "m1",
                "sender": "infra",
                "kind": "answer",
                "subject": "",
                "body": "see attached",
                "requires_response": false,
                "created_at": "2026-01-01T00:00:00Z",
                "attachments": [
                    {"file_id": 1, "name": "Report.txt", "size_bytes": 2048,
                     "sha256": "a", "state": "verified"},
                    {"file_id": 2, "name": "bad\u{7}name", "size_bytes": 1,
                     "sha256": "b", "state": "corrupt", "error": "digest_mismatch"}
                ],
            }],
        });
        let parsed = ThreadView::from_value(&value).expect("thread");
        assert_eq!(parsed.messages[0].attachments.len(), 2);
        assert_eq!(parsed.messages[0].attachments[0].file_id, 1);
        assert_eq!(parsed.messages[0].attachments[0].name, "Report.txt");
        assert_eq!(parsed.messages[0].attachments[0].size_bytes, 2048);
        assert_eq!(parsed.messages[0].attachments[0].state, "verified");
        assert_eq!(parsed.messages[0].attachments[1].state, "corrupt");
        assert_eq!(
            parsed.messages[0].attachments[1].error.as_deref(),
            Some("digest_mismatch")
        );
        assert!(!parsed.messages[0].attachments[1].name.contains('\u{7}'));

        let mut state = LiveState::default();
        state.apply(snapshot(vec![channel("c1", "cleanroom", vec![parsed])]));
        let screen = text(&render(&state, 100, 30, true));
        assert!(
            screen.contains("[file 1] Report.txt (2 KiB, verified)"),
            "{screen}"
        );
        assert!(
            screen.contains("[file 2] badname (1 B, corrupt) · digest_mismatch"),
            "{screen}"
        );
    }

    #[test]
    fn no_color_clears_every_cell_style() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![channel(
            "c1",
            "cleanroom",
            vec![thread("t1", "Confirm the staging window")],
        )]));
        let buffer = render(&state, 100, 30, false);
        assert!(
            buffer
                .content
                .iter()
                .all(|cell| cell.fg == Color::Reset && cell.bg == Color::Reset)
        );
        let screen = text(&buffer);
        assert!(screen.contains("cleanroom"));
        assert!(screen.contains("Confirm the staging window"));
    }

    #[test]
    fn stale_state_retains_the_last_snapshot() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![channel("c1", "cleanroom", vec![])]));
        state.stale("Local service unavailable · retrying".into());
        let screen = text(&render(&state, 100, 30, true));
        assert!(screen.contains("STALE"));
        assert!(screen.contains("cleanroom"));
    }

    #[test]
    fn profiles_group_channels_and_the_bar_names_the_selected_profile() {
        let mut local = channel("c1", "local", vec![]);
        local.connection = "local".into();
        let mut remote = channel("c2", "pilot", vec![]);
        remote.profile = Some("eng".into());
        remote.profile_id = Some("p1".into());
        remote.remote_channel_id = Some("r1".into());
        remote.connection = "online".into();
        let mut state = LiveState::default();
        state.apply(Snapshot {
            channel_count: 2,
            channels_truncated: false,
            profiles: vec![ProfileView {
                id: "p1".into(),
                name: "eng".into(),
                connection: "online".into(),
                organisation: Some("Engineering".into()),
                observed: "connected".into(),
                last_error: None,
            }],
            channels: vec![local, remote],
            paused: false,
            manual_stop: false,
        });
        state.selected_channel = Some("c2".into());
        let screen = text(&render(&state, 100, 30, true));
        assert!(screen.contains("LOCAL"), "{screen}");
        assert!(screen.contains("PROFILE  eng"), "{screen}");
        assert!(
            screen.contains("profile: eng · online · stream: polling"),
            "{screen}"
        );
        assert_eq!(
            state.profile_bar(),
            "profile: eng · online · stream: polling"
        );

        state.selected_channel = Some("c1".into());
        assert_eq!(state.profile_bar(), "profile: local");
    }

    #[test]
    fn the_stream_label_is_distinct_from_the_profile_and_roster_status() {
        let mut remote = channel("c1", "pilot", vec![]);
        remote.profile = Some("eng".into());
        remote.profile_id = Some("p1".into());
        remote.connection = "online".into();
        remote.stream = "reconnecting".into();
        let mut state = LiveState::default();
        state.apply(Snapshot {
            channel_count: 1,
            channels_truncated: false,
            profiles: vec![ProfileView {
                id: "p1".into(),
                name: "eng".into(),
                connection: "online".into(),
                organisation: Some("Engineering".into()),
                observed: "connected".into(),
                last_error: None,
            }],
            channels: vec![remote],
            paused: false,
            manual_stop: false,
        });
        state.selected_channel = Some("c1".into());
        let screen = text(&render(&state, 100, 24, true));
        assert!(
            screen.contains("profile: eng · online · stream: reconnecting"),
            "{screen}"
        );
        assert!(
            !screen.contains("stream: online"),
            "the stream label is never conflated with the connection"
        );
    }

    #[test]
    fn empty_lists_report_zero_counts() {
        let mut state = LiveState::default();
        state.apply(Snapshot {
            channel_count: 0,
            channels_truncated: false,
            profiles: Vec::new(),
            channels: vec![],
            paused: false,
            manual_stop: false,
        });
        let screen = text(&render(&state, 100, 30, true));
        assert!(screen.contains("CHANNELS  0/0"));

        state.apply(snapshot(vec![channel("c1", "empty", vec![])]));
        let screen = text(&render(&state, 100, 30, true));
        assert!(screen.contains("THREADS  0/0"));
        assert!(screen.contains("MESSAGES  0/0"));
    }

    #[test]
    fn dropped_thread_previews_retain_the_thread_count() {
        let mut channel = channel("c1", "cleanroom", vec![]);
        channel.thread_count = 95;
        channel.message_count = 95;
        channel.truncated = true;
        let mut state = LiveState::default();
        state.apply(snapshot(vec![channel]));
        let screen = text(&render(&state, 100, 30, true));
        assert!(screen.contains("THREADS  0/95"), "{screen}");
        assert!(screen.contains("History truncated"), "{screen}");
    }

    #[test]
    fn small_terminal_keeps_the_selected_thread_visible() {
        let threads = (0..20)
            .map(|index| thread(&format!("t{index}"), &format!("subject-{index:02}")))
            .collect();
        let mut state = LiveState::default();
        state.apply(snapshot(vec![channel("c1", "cleanroom", threads)]));
        state.move_thread(19);
        let screen = text(&render(&state, 80, 24, true));
        assert!(screen.contains("subject-19"), "{screen}");
        assert_eq!(state.selected_thread.as_deref(), Some("t19"));
    }

    #[test]
    fn messages_scroll_and_the_reading_position_survives_refresh() {
        let mut thread = thread("t1", "long discussion");
        thread.messages = (0..10)
            .map(|index| MessageView {
                id: format!("m{index}"),
                parent_id: None,
                sender: "infra".into(),
                recipient: Some("owner".into()),
                kind: "answer".into(),
                subject: String::new(),
                body: format!("message-body-{index:02}"),
                body_truncated: false,
                requires_response: false,
                created_at: "2026-01-01T00:00:00Z".into(),
                attachments: Vec::new(),
                attribution: None,
            })
            .collect();
        thread.message_count = 10;
        let channel = channel("c1", "cleanroom", vec![thread]);
        let mut state = LiveState::default();
        state.apply(snapshot(vec![channel.clone()]));
        assert!(!text(&render(&state, 80, 24, true)).contains("message-body-03"));

        state.scroll_messages(12);
        let screen = text(&render(&state, 80, 24, true));
        assert!(screen.contains("message-body-03"), "{screen}");
        assert_eq!(state.message_scroll, 12);

        state.apply(snapshot(vec![channel]));
        assert_eq!(state.message_scroll, 12);
    }

    #[test]
    fn end_reaches_the_final_marker_after_word_wrapping() {
        let word = "abcdefghijklmnopqrstuvwx";
        let mut thread = thread("t1", "wrapped discussion");
        thread.messages = (0..8)
            .map(|index| {
                let body = if index == 7 {
                    format!("{word} {word} {word} final-marker")
                } else {
                    format!("{word} {word} {word} {word}")
                };
                MessageView {
                    id: format!("m{index}"),
                    parent_id: None,
                    sender: "infra".into(),
                    recipient: Some("owner".into()),
                    kind: "answer".into(),
                    subject: String::new(),
                    body,
                    body_truncated: false,
                    requires_response: false,
                    created_at: "2026-01-01T00:00:00Z".into(),
                    attachments: Vec::new(),
                    attribution: None,
                }
            })
            .collect();
        thread.message_count = 8;
        let mut state = LiveState::default();
        state.apply(snapshot(vec![channel("c1", "cleanroom", vec![thread])]));
        let screen = text(&render(&state, 80, 24, true));
        assert!(!screen.contains("final-marker"), "{screen}");

        state.handle_key(KeyCode::End);
        let screen = text(&render(&state, 80, 24, true));
        assert!(screen.contains("final-marker"), "{screen}");
    }

    #[test]
    fn truncation_is_distinct_from_a_lost_connection() {
        let mut channel = channel("c1", "cleanroom", vec![thread("t1", "one")]);
        channel.truncated = true;
        channel.message_count = 50;
        channel.threads[0].message_count = 50;
        let mut state = LiveState::default();
        state.apply(Snapshot {
            channel_count: 1,
            channels_truncated: false,
            profiles: Vec::new(),
            channels: vec![channel],
            paused: false,
            manual_stop: false,
        });
        let screen = text(&render(&state, 100, 30, true));
        assert!(screen.contains("Partial"), "{screen}");
        assert!(screen.contains("truncated"), "{screen}");
        assert!(!screen.contains("STALE"), "{screen}");
    }

    #[test]
    fn overflow_is_distinct_from_stale() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![channel("c1", "cleanroom", vec![])]));
        state.overflow("Snapshot exceeds the response limit".into());
        let screen = text(&render(&state, 100, 30, true));
        assert!(screen.contains("Partial"), "{screen}");
        assert!(!screen.contains("STALE"), "{screen}");

        state.stale("Local service unavailable".into());
        let screen = text(&render(&state, 100, 30, true));
        assert!(screen.contains("STALE"), "{screen}");
        assert!(!screen.contains("Partial"), "{screen}");
    }

    #[test]
    fn create_and_bind_forms_return_the_pinned_action() {
        let mut create = FormState::create();
        create.first = "new-channel".into();
        create.second = "infra".into();
        assert_eq!(
            create.action().unwrap(),
            OperatorAction::CreateChannel {
                name: "new-channel".into(),
                agent: "infra".into(),
            }
        );

        let mut bind = FormState::bind("c1".into(), "alpha".into());
        bind.first = "/tmp/workspace".into();
        bind.second = "owner".into();
        assert_eq!(
            bind.action().unwrap(),
            OperatorAction::Bind {
                path: "/tmp/workspace".into(),
                channel: "alpha".into(),
                agent: "owner".into(),
            }
        );
    }

    #[test]
    fn bind_paths_preserve_exact_text_and_reject_ambiguous_whitespace() {
        let mut bind = FormState::bind("c1".into(), "alpha".into());
        bind.first = " /tmp/workspace".into();
        bind.second = "owner".into();
        assert_eq!(
            bind.action().unwrap_err(),
            "Path has leading or trailing whitespace."
        );

        bind.first = "/tmp/workspace ".into();
        assert_eq!(
            bind.action().unwrap_err(),
            "Path has leading or trailing whitespace."
        );

        bind.first = "/tmp/workspace".into();
        assert_eq!(bind.action().unwrap().clone(), {
            OperatorAction::Bind {
                path: "/tmp/workspace".into(),
                channel: "alpha".into(),
                agent: "owner".into(),
            }
        });
    }

    #[test]
    fn bind_form_refuses_a_channel_that_disappeared_or_changed_name() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![channel("c1", "alpha", vec![])]));
        assert_eq!(state.handle_key(KeyCode::Char('b')), KeyAction::Continue);
        let form = state.form.take().expect("bind form");
        assert_eq!(form.channel_id.as_deref(), Some("c1"));
        assert_eq!(form.channel.as_deref(), Some("alpha"));
        state.form = Some(form);
        state.handle_key(KeyCode::Char('x'));
        assert_eq!(state.handle_key(KeyCode::Enter), KeyAction::Continue);
        assert!(state.form.as_ref().unwrap().error.contains("Both fields"));

        state.form = Some(FormState::bind("c1".into(), "alpha".into()));
        state.form.as_mut().unwrap().first = "/tmp/workspace".into();
        state.form.as_mut().unwrap().second = "owner".into();
        state.apply(snapshot(vec![channel("c2", "alpha", vec![])]));
        assert_eq!(state.handle_key(KeyCode::Enter), KeyAction::Continue);
        assert!(state.form.is_none());
        assert!(
            state
                .action_notice
                .as_deref()
                .unwrap_or("")
                .contains("identity changed")
        );
    }

    #[test]
    fn mutations_are_gated_while_pending_stale_overflowing_or_too_small() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![channel("c1", "alpha", vec![])]));
        assert!(state.mutation_block().is_none());

        state.action_pending = true;
        assert!(state.mutation_block().unwrap().contains("still running"));
        state.action_pending = false;

        state.too_small = true;
        assert!(state.mutation_block().unwrap().contains("Resize"));
        state.too_small = false;

        state.stale("Local service unavailable".into());
        assert!(state.mutation_block().unwrap().contains("Reconnect"));
        state.apply(snapshot(vec![channel("c1", "alpha", vec![])]));

        state.overflow("Snapshot exceeds the response limit".into());
        assert!(state.mutation_block().unwrap().contains("overflow"));
        state.apply(snapshot(vec![channel("c1", "alpha", vec![])]));
        assert!(state.mutation_block().is_none());
    }

    #[test]
    fn an_old_snapshot_cannot_reconcile_an_uncertain_outcome() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![channel("c1", "alpha", vec![])]));
        state.apply_action(ActionOutcome {
            ok: false,
            message: "Action outcome uncertain · refresh and verify before retrying.".into(),
            channel_id: None,
            uncertain: true,
        });
        state.reconcile_required = true;
        state.reconcile_after = 8;

        state.apply_reconciled(7, snapshot(vec![channel("c1", "alpha", vec![])]));
        assert!(state.reconcile_required);
        assert!(state.mutation_block().unwrap().contains("uncertain"));

        state.apply_reconciled(8, snapshot(vec![channel("c1", "alpha", vec![])]));
        assert!(!state.reconcile_required);
        assert!(state.mutation_block().is_none());
    }

    #[test]
    fn narrow_live_legend_keeps_pause_and_resume_visible() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![channel("c1", "alpha", vec![])]));
        let screen = text(&render(&state, 80, 24, true));
        assert!(screen.contains("P Pause"), "{screen}");
        assert!(screen.contains("U Resume"), "{screen}");
        assert!(screen.contains("Q Detach"), "{screen}");
    }

    #[test]
    fn form_cancellation_returns_no_action() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![channel("c1", "cleanroom", vec![])]));
        assert_eq!(state.handle_key(KeyCode::Char('n')), KeyAction::Continue);
        assert!(state.form.is_some());
        state.handle_key(KeyCode::Char('x'));
        assert_eq!(state.handle_key(KeyCode::Esc), KeyAction::Continue);
        assert!(state.form.is_none());
        assert!(
            state
                .action_notice
                .as_deref()
                .unwrap_or("")
                .contains("Cancelled")
        );
    }

    #[test]
    fn create_form_submits_by_keyboard_only() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![channel("c1", "cleanroom", vec![])]));
        state.handle_key(KeyCode::Char('n'));
        for character in "new-channel".chars() {
            state.handle_key(KeyCode::Char(character));
        }
        state.handle_key(KeyCode::Tab);
        for character in "infra".chars() {
            state.handle_key(KeyCode::Char(character));
        }
        assert_eq!(
            state.handle_key(KeyCode::Enter),
            KeyAction::Submit(OperatorAction::CreateChannel {
                name: "new-channel".into(),
                agent: "infra".into(),
            })
        );
        assert!(state.form.is_none());
    }

    #[test]
    fn demo_only_keys_do_not_change_live_state() {
        let mut state = LiveState::default();
        let initial = snapshot(vec![channel("c1", "cleanroom", vec![])]);
        state.apply(initial.clone());
        for key in [
            KeyCode::Char('o'),
            KeyCode::Char('j'),
            KeyCode::Char('l'),
            KeyCode::Char('h'),
            KeyCode::Char('v'),
        ] {
            assert_eq!(state.handle_key(key), KeyAction::Continue);
            assert!(state.form.is_none());
        }
        assert_eq!(state.snapshot, Some(initial));
    }

    #[test]
    fn action_results_pin_selection_and_keep_the_reading_position() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![
            channel("c1", "alpha", vec![thread("t1", "one")]),
            channel("c2", "beta", vec![thread("t2", "two")]),
        ]));
        state.selected_channel = Some("c2".into());
        state.selected_thread = Some("t2".into());
        state.apply_action(ActionOutcome {
            ok: true,
            message: "Channel beta is running (c2).".into(),
            channel_id: Some("c2".into()),
            uncertain: false,
        });
        assert_eq!(state.selected_channel.as_deref(), Some("c2"));
        assert_eq!(state.selected_thread.as_deref(), Some("t2"));
        assert!(
            state
                .action_notice
                .as_deref()
                .unwrap_or("")
                .contains("beta")
        );

        state.apply_action(ActionOutcome {
            ok: true,
            message: "Created channel gamma (c3).".into(),
            channel_id: Some("c3".into()),
            uncertain: false,
        });
        assert_eq!(state.selected_channel.as_deref(), Some("c3"));
        assert_eq!(state.selected_thread, None);
    }

    #[test]
    fn paused_and_uncertain_states_are_visible() {
        let mut paused = snapshot(vec![channel("c1", "cleanroom", vec![])]);
        paused.paused = true;
        let mut state = LiveState::default();
        state.apply(paused);
        let screen = text(&render(&state, 100, 30, true));
        assert!(screen.contains("PAUSED"), "{screen}");

        state.set_action_notice(
            "Action outcome uncertain · refresh and verify before retrying.",
            true,
            true,
        );
        let screen = text(&render(&state, 100, 30, true));
        assert!(screen.contains("uncertain"), "{screen}");
        assert!(state.action_uncertain);
        assert!(state.action_error);
    }

    #[test]
    fn queue_counts_and_held_drafts_show_full_ids_and_reasons() {
        let mut channel = channel("c1", "cleanroom", vec![thread("t1", "one")]);
        channel.queued = 2;
        channel.uncertain = 1;
        channel.held = 1;
        channel.oldest_age = Some(3700);
        channel.held_drafts = vec![HeldDraftView {
            operation_id: "00000000-0000-4000-8000-0000000000f1".into(),
            message_id: "00000000-0000-4000-8000-0000000000e1".into(),
            reason: "stale_generation".into(),
            age: Some(3700),
        }];
        let mut state = LiveState::default();
        state.apply(snapshot(vec![channel]));
        let screen = text(&render(&state, 120, 30, true));
        assert!(screen.contains("2 queued"), "{screen}");
        assert!(screen.contains("1 uncertain"), "{screen}");
        assert!(screen.contains("1 held"), "{screen}");
        assert!(screen.contains("1h"), "{screen}");
        assert!(screen.contains("stale_generation"), "{screen}");
        assert!(
            screen.contains("00000000-0000-4000-8000-0000000000f1"),
            "{screen}"
        );
        assert!(
            screen.contains("00000000-0000-4000-8000-0000000000e1"),
            "{screen}"
        );

        // Untrusted reason text is sanitised before rendering.
        let dirty = HeldDraftView::from_value(&serde_json::json!({
            "operation_id": "00000000-0000-4000-8000-0000000000f1",
            "message_id": "00000000-0000-4000-8000-0000000000e1",
            "reason": "stale\u{1b}[31mgeneration",
            "age": 1,
        }))
        .expect("draft");
        assert!(!dirty.reason.contains('\u{1b}'), "{:?}", dirty.reason);
    }

    #[test]
    fn an_uncertain_action_keeps_the_mutation_gate_closed_until_reconciled() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![channel("c1", "cleanroom", vec![])]));
        state.set_action_notice("Action outcome uncertain", true, true);
        state.reconcile_required = true;
        state.reconcile_after = 2;
        assert!(state.mutation_block().is_some());
        state.apply_reconciled(1, snapshot(vec![channel("c1", "cleanroom", vec![])]));
        assert!(
            state.mutation_block().is_some(),
            "an older snapshot cannot clear the gate"
        );
        state.apply_reconciled(2, snapshot(vec![channel("c1", "cleanroom", vec![])]));
        assert!(state.mutation_block().is_none());
    }
}
