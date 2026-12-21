//! Read-only daemon-backed live terminal.
//!
//! The live view is separate from the offline demo. It reads bounded operator
//! snapshots over the local IPC connection in a worker thread so keyboard input
//! stays responsive. Selection is kept by immutable channel and thread IDs.
//! Untrusted text is sanitised before rendering. A stale snapshot is retained
//! on disconnect and the worker retries until the service returns.

use crate::service;
use crate::ui;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use serde_json::Value;
use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::time::{Duration, Instant};

const REFRESH_INTERVAL: Duration = Duration::from_secs(2);
const POLL_INTERVAL: Duration = Duration::from_millis(100);
const MAX_FIELD: usize = 240;
const MAX_BODY: usize = 2000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub channel_count: usize,
    pub channels_truncated: bool,
    pub channels: Vec<ChannelView>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelView {
    pub id: String,
    pub name: String,
    pub generation: i64,
    pub desired: String,
    pub observed: String,
    pub binding_count: usize,
    pub bindings_truncated: bool,
    pub bindings: Vec<BindingView>,
    pub thread_count: usize,
    pub message_count: usize,
    pub truncated: bool,
    pub threads: Vec<ThreadView>,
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
        Ok(Self {
            channel_count: data
                .get("channel_count")
                .and_then(Value::as_u64)
                .unwrap_or(parsed.len() as u64) as usize,
            channels_truncated: data
                .get("channels_truncated")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            channels: parsed,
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
        Ok(Self {
            id: text(value, "channel_id")?,
            name: sanitize(&text(value, "name")?, MAX_FIELD),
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
            threads,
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
        Ok(Self {
            id: text(value, "thread_id")?,
            subject: sanitize(&text(value, "subject")?, MAX_FIELD),
            participants,
            message_count: value
                .get("message_count")
                .and_then(Value::as_u64)
                .unwrap_or(messages.len() as u64) as usize,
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
}

impl LiveState {
    pub fn apply(&mut self, snapshot: Snapshot) {
        let previous_thread = self.selected_thread.clone();
        self.connected = true;
        self.stale_reason = None;
        self.overflow_reason = None;
        self.last_update = Some(Instant::now());
        self.notice = if snapshot.truncated() {
            "Partial snapshot · older history hidden".to_owned()
        } else {
            format!("{} channels · read-only", snapshot.channels.len())
        };
        self.snapshot = Some(snapshot);
        self.resolve_selection();
        if self.selected_thread != previous_thread {
            self.message_scroll = 0;
            self.message_rows.set(0);
        }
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

    pub fn handle_key(&mut self, code: KeyCode) -> KeyAction {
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
            KeyCode::Char('q') | KeyCode::Char('Q') | KeyCode::Esc => KeyAction::Quit,
            KeyCode::Char('r') | KeyCode::Char('R') => KeyAction::Refresh,
            _ => KeyAction::Continue,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyAction {
    Continue,
    Refresh,
    Quit,
}

enum Request {
    Refresh,
    Stop,
}

/// Background snapshot reader. Blocking IPC runs off the input thread.
/// Pending refreshes are coalesced and results are bounded so a suspended
/// terminal cannot grow unbounded queues.
pub struct Worker {
    requests: SyncSender<Request>,
    results: Receiver<Result<Snapshot, SnapshotError>>,
    stop: Arc<AtomicBool>,
}

impl Worker {
    pub fn start() -> Self {
        let (requests, request_rx) = mpsc::sync_channel(1);
        let (result_tx, results) = mpsc::sync_channel(1);
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        std::thread::spawn(move || {
            loop {
                if worker_stop.load(Ordering::Relaxed) {
                    break;
                }
                match request_rx.recv_timeout(REFRESH_INTERVAL) {
                    Ok(Request::Stop) | Err(RecvTimeoutError::Disconnected) => break,
                    Ok(Request::Refresh) | Err(RecvTimeoutError::Timeout) => {}
                }
                if worker_stop.load(Ordering::Relaxed) {
                    break;
                }
                let result = match service::snapshot() {
                    Ok(value) => Snapshot::from_value(&value),
                    Err(error) => Err(describe(error)),
                };
                if result_tx.send(result).is_err() {
                    break;
                }
            }
        });
        Self {
            requests,
            results,
            stop,
        }
    }

    pub fn request(&self) {
        let _ = self.requests.try_send(Request::Refresh);
    }

    pub fn try_result(&self) -> Option<Result<Snapshot, SnapshotError>> {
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

/// Run the live terminal until the operator detaches with Q.
pub fn run(color: bool) -> std::io::Result<()> {
    let mut state = LiveState::default();
    let worker = Worker::start();
    worker.request();
    let result = ratatui::run(|terminal| -> std::io::Result<()> {
        loop {
            while let Some(result) = worker.try_result() {
                match result {
                    Ok(snapshot) => state.apply(snapshot),
                    Err(SnapshotError::Overflow(reason)) => state.overflow(reason),
                    Err(error) => state.stale(error.message().to_owned()),
                }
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
                        KeyAction::Refresh => worker.request(),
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
            channels,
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
            generation: 1,
            desired: "running".into(),
            observed: "running".into(),
            binding_count: bindings.len(),
            bindings_truncated: false,
            bindings,
            thread_count: threads.len(),
            message_count,
            truncated: false,
            threads,
        }
    }

    fn thread(id: &str, subject: &str) -> ThreadView {
        ThreadView {
            id: id.to_owned(),
            subject: subject.to_owned(),
            participants: vec!["infra".into(), "owner".into()],
            message_count: 1,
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
    fn empty_lists_report_zero_counts() {
        let mut state = LiveState::default();
        state.apply(Snapshot {
            channel_count: 0,
            channels_truncated: false,
            channels: vec![],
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
            channels: vec![channel],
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
}
