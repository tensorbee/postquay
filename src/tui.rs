//! Live daemon-backed operator terminal.
//!
//! The live view is separate from the offline demo. It reads bounded operator
//! snapshots over the local IPC connection in a worker thread so keyboard input
//! stays responsive, and applies explicit keyboard actions to the running
//! service. Selection is kept by immutable channel and thread IDs. Untrusted
//! text is sanitised before rendering. A stale snapshot is retained on
//! disconnect, mutations are gated while state is uncertain, and the worker
//! retries until the service returns.

use crate::domain::{self, Envelope, ErrorBody};
use crate::service::{self, ServiceError};
use crate::snapshot::COORDINATION_STALE_AFTER;
use crate::terminal;
use crate::ui;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use serde_json::{Value, json};
use std::cell::Cell;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::time::{Duration, Instant};
use uuid::Uuid;

const REFRESH_INTERVAL: Duration = Duration::from_secs(2);
const POLL_INTERVAL: Duration = Duration::from_millis(100);
/// The smallest layout that shows the channels, forms and confirmations. Below
/// it only a resize hint is drawn, so nothing may be changed there either.
pub const SUPPORTED_WIDTH: u16 = 64;
pub const SUPPORTED_HEIGHT: u16 = 20;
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
    /// All agents, also those that the list leaves out.
    pub roster_count: usize,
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
    /// Spool bytes still kept for queued and staged uploads on this channel.
    pub spool_bytes: u64,
    /// Quarantined rows kept for authorised disposition after a purge or
    /// regression (F-042).
    pub quarantined: usize,
    /// A durable local detach marker (F-039).
    pub detached: bool,
    pub detached_at: Option<String>,
    pub cache_cleared_at: Option<String>,
    pub held_drafts: Vec<HeldDraftView>,
    /// The bounded coordination block, `None` for a local channel.
    pub coordination: Option<CoordBlockView>,
    /// The bounded per-channel wake block (F-051). `None` when the snapshot
    /// dropped it to fit the wire budget.
    pub wake: Option<WakeBlockView>,
}

/// The bounded per-channel wake block carried by the snapshot (F-051). IDs,
/// integers, state words and timestamps only: it never carries a launcher, a
/// body, a subject or a label.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WakeBlockView {
    pub bindings: Vec<WakeBindingView>,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WakeBindingView {
    pub binding_id: String,
    pub agent_id: String,
    pub host: Option<String>,
    pub mode: String,
    pub enabled: bool,
    pub configured: bool,
    pub verified: bool,
    pub awaiting_session: bool,
    pub coalesce_seconds: i64,
    pub rate_limit_per_hour: i64,
    pub max_runtime_seconds: i64,
    pub received: i64,
    pub notified: i64,
    pub wake_requested: i64,
    pub session_started: i64,
    pub claimed: i64,
    pub handled: i64,
    pub failures: Vec<WakeFailureView>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WakeFailureView {
    pub message_id: String,
    pub failure_class: String,
    pub at: String,
}

/// The bounded per-channel coordination block carried by the snapshot (F-038).
/// It shows the cached holder and revision, the staleness flag and counts; it
/// never carries a reason, body, handover text or uncertain-effect reference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoordBlockView {
    pub holder_agent_id: Option<String>,
    pub holder_agent_name: Option<String>,
    pub revision: i64,
    pub self_request: i64,
    pub stale: bool,
    pub pending_proposals_count: usize,
    pub assignments_count: usize,
    pub duties_count: usize,
    pub reconcile_required_count: usize,
    pub uncertain_effects: Vec<UncertainView>,
    pub last_transition: Option<(String, String)>,
}

impl CoordBlockView {
    fn from_value(value: &Value) -> Option<Self> {
        Some(Self {
            holder_agent_id: value
                .get("holder_agent_id")
                .and_then(Value::as_str)
                .map(str::to_owned),
            holder_agent_name: value
                .get("holder_agent_name")
                .and_then(Value::as_str)
                .map(|name| sanitize(name, 32)),
            revision: value.get("revision").and_then(Value::as_i64).unwrap_or(0),
            self_request: value
                .get("self_request")
                .and_then(Value::as_i64)
                .unwrap_or(1),
            stale: value.get("stale").and_then(Value::as_bool).unwrap_or(true),
            pending_proposals_count: value
                .get("pending_proposals_count")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize,
            assignments_count: value
                .get("assignments_count")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize,
            duties_count: value
                .get("duties_count")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize,
            reconcile_required_count: value
                .get("reconcile_required_count")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize,
            uncertain_effects: value
                .get("uncertain_effects")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .take(8)
                        .filter_map(|item| {
                            Some(UncertainView {
                                effect_id: item.get("effect_id")?.as_str()?.to_owned(),
                                work_id: item.get("work_id")?.as_str()?.to_owned(),
                                phase: sanitize(
                                    item.get("phase")
                                        .and_then(Value::as_str)
                                        .unwrap_or("uncertain"),
                                    16,
                                ),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default(),
            last_transition: value
                .get("last_transition")
                .filter(|last| !last.is_null())
                .and_then(|last| {
                    Some((
                        last.get("operation_id")?.as_str()?.to_owned(),
                        sanitize(last.get("kind")?.as_str()?, 16),
                    ))
                }),
        })
    }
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
    pub profile: Option<String>,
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
            profile: None,
            error: String::new(),
        }
    }

    fn bind(channel_id: String, channel: String, profile: Option<String>) -> Self {
        Self {
            kind: FormKind::Bind,
            first: String::new(),
            second: String::new(),
            field: FormField::First,
            channel_id: Some(channel_id),
            channel: Some(channel),
            profile,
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
                    profile: self.profile.clone(),
                })
            }
        }
    }
}

/// The server policy action chosen by the History form (F-048). Keeping this a
/// small enum avoids growing every `KeyAction` for one short state word.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryPolicyAction {
    Grant,
    Update,
    Revoke,
}

impl HistoryPolicyAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Grant => "grant",
            Self::Update => "update",
            Self::Revoke => "revoke",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum OperatorAction {
    CreateChannel {
        name: String,
        agent: String,
    },
    Bind {
        path: String,
        channel: String,
        agent: String,
        profile: Option<String>,
    },
    StartChannel {
        name: String,
        profile: Option<String>,
    },
    StopChannel {
        name: String,
        profile: Option<String>,
    },
    Pause,
    Resume,
    /// Read the coordination view for one remote channel (F-038).
    CoordinationRead {
        channel: String,
        profile: String,
    },
    /// Preview a transfer or proposal action from the terminal (F-038).
    TransitionPreview {
        channel: String,
        profile: String,
        body: Value,
    },
    /// Apply a transfer or proposal preview (F-038).
    TransitionApply {
        channel: String,
        profile: String,
        body: Value,
    },
    /// Preview the operator's own departure (F-038).
    LeavePreview {
        channel: String,
        profile: String,
        successor: Option<String>,
    },
    /// Apply the departure preview with the typed confirmation already given.
    Leave {
        channel: String,
        profile: String,
        preview_id: String,
        proposal_id: Option<String>,
    },
    /// Preview an invitation without consuming it (F-038).
    JoinPreview {
        profile: String,
        invitation: String,
    },
    /// Redeem the previewed invitation (F-038).
    Join {
        profile: String,
        invitation: String,
    },
    /// Read the latest transfer or leave receipt (F-038).
    Receipt {
        channel: String,
        profile: String,
        operation_id: String,
    },
    /// Disable one binding's host wake from the W view (F-051). The typed
    /// DISABLE confirmation is given before this action is submitted.
    WakeDisable {
        binding_id: String,
    },
    /// Accept, decline or cancel one proposal from the handover view (F-038).
    ProposalRespond {
        channel: String,
        profile: String,
        proposal_id: String,
        action: String,
    },
    /// Fill a vacant coordinator role by an admin grant (F-038).
    CoordinationGrant {
        channel: String,
        profile: String,
        target_agent_id: String,
    },
    /// Read the channel lifecycle status (F-043).
    LifecycleStatus {
        channel: String,
        profile: String,
    },
    /// Mint one archive, restore or purge preview ticket (F-043).
    LifecyclePreview {
        channel: String,
        profile: String,
        action: String,
    },
    /// Apply one lifecycle preview with the typed server phrase (F-043).
    LifecycleAction {
        channel: String,
        profile: String,
        action: String,
        ticket: String,
        confirm: String,
    },
    /// Read one purge job's durable status (F-043).
    JobStatus {
        profile: String,
        job_id: String,
    },
    /// Preview retention eligibility for one channel (F-044).
    HistoryPreview {
        channel: String,
        profile: String,
        scope: String,
    },
    /// Apply one unexpired local preview (F-045).
    HistoryApply {
        preview_id: String,
    },
    /// Apply one unexpired server preview with the exact phrase (F-046).
    HistoryTrim {
        channel_id: String,
        channel: String,
        profile: String,
        preview_id: String,
        confirm: String,
    },
    /// Enable, update or disable one local or server policy (F-048).
    HistoryPolicy {
        channel: String,
        profile: Option<String>,
        scope: String,
        action: HistoryPolicyAction,
        enabled: bool,
        older_than_seconds: Option<u64>,
        interval_seconds: Option<u64>,
        max_batch_threads: Option<i64>,
        max_batch_bytes: Option<i64>,
        expires_in_seconds: Option<i64>,
        confirm: Option<String>,
    },
    /// Read one local or server policy and its estimate (F-048).
    HistoryPolicyStatus {
        channel: String,
        profile: Option<String>,
        scope: String,
    },
    /// Cancel one trim job (F-046/F-048).
    HistoryCancel {
        profile: String,
        job_id: String,
    },
    /// Read the local update state for Settings -> Updates (F-062).
    UpdateStatus,
    /// Run `self update --check` after an explicit operator request (F-062).
    UpdateCheck,
    /// Install the checked release after the typed UPDATE phrase (F-062).
    UpdateApply {
        version: String,
    },
    /// Preview the previous release before the typed ROLLBACK phrase (F-062).
    RollbackPreview,
    /// Restore the previous verified release after the typed phrase (F-062).
    RollbackApply,
    /// Detach one remote channel locally and persistently (F-039/F-043).
    Detach {
        channel: String,
        profile: String,
    },
}

impl OperatorAction {
    fn exchanges_the_program(&self) -> bool {
        matches!(self, Self::UpdateApply { .. } | Self::RollbackApply)
    }

    /// A preview first finishes an update that was cut off.
    fn may_exchange_the_program(&self) -> bool {
        self.exchanges_the_program() || matches!(self, Self::RollbackPreview)
    }

    fn changes_something(&self) -> bool {
        self.is_mutation() || self.exchanges_the_program()
    }

    /// A mutation changes server or journal state and is gated on a fresh
    /// snapshot; reads and previews are not.
    pub fn is_mutation(&self) -> bool {
        matches!(
            self,
            Self::CreateChannel { .. }
                | Self::Bind { .. }
                | Self::StartChannel { .. }
                | Self::StopChannel { .. }
                | Self::Pause
                | Self::Resume
                | Self::TransitionApply { .. }
                | Self::Leave { .. }
                | Self::Join { .. }
                | Self::CoordinationGrant { .. }
                | Self::ProposalRespond { .. }
                | Self::LifecycleAction { .. }
                | Self::HistoryTrim { .. }
                | Self::HistoryPolicy { .. }
                | Self::HistoryApply { .. }
                | Self::HistoryCancel { .. }
                | Self::WakeDisable { .. }
                | Self::Detach { .. }
        )
    }
}

/// The approval is for exactly this preview, so the trim is sent again with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrimApproval {
    pub channel_id: String,
    pub channel: String,
    pub profile: String,
    pub preview_id: String,
    pub phrase: String,
    pub url: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ActionOutcome {
    pub ok: bool,
    pub message: String,
    pub channel_id: Option<String>,
    pub uncertain: bool,
    /// The bounded response data, when a view needs structured state.
    pub data: Option<Value>,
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

/// The active pane on a one-pane layout below 86 columns. `Tab` switches it;
/// selection stays pinned by immutable IDs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Pane {
    List,
    #[default]
    Detail,
}

/// The live coordination views (F-038). Each is a mode of the operator terminal
/// and never an agent session: the daemon resolves the profile's own agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LiveView {
    #[default]
    Channels,
    Coordinator,
    Handover,
    Transfer,
    Join,
    Departure,
    Detach,
    /// The channel lifecycle screen opened with Y (F-043).
    Lifecycle,
    /// The retention preview screen opened with Z (F-044).
    History,
    /// The content-free wake activity view opened with W (F-051).
    Wake,
    /// Settings -> Updates opened with `,` (F-062).
    Updates,
}

/// One bounded coordination read, parsed from the operator IPC response. IDs,
/// integers, state words and bounded labels only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoordinationView {
    pub channel_id: String,
    pub channel: String,
    pub profile: String,
    pub self_agent_id: Option<String>,
    pub holder_agent_id: Option<String>,
    pub holder_agent_name: Option<String>,
    pub revision: i64,
    pub self_request: i64,
    pub lease_fencing: Option<i64>,
    pub lease_expires_at: Option<String>,
    pub eligible: Vec<EligibleView>,
    pub assignments: Vec<AssignmentView>,
    pub duties: Vec<DutyView>,
    pub proposals: Vec<ProposalView>,
    pub receipts: Vec<ReceiptView>,
    pub uncertain_effects: Vec<UncertainView>,
    /// How many of each list the server left out.
    pub omitted: OmittedView,
    pub can_request: bool,
    pub can_release: bool,
    pub can_grant: bool,
    pub can_accept: bool,
    pub fetched_at: Instant,
}

/// What did not fit into the server's answer, counted for each list.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OmittedView {
    pub eligible: usize,
    pub assignments: usize,
    pub duties: usize,
    pub proposals: usize,
    /// Those of every agent of this person, not only of the one shown.
    pub receipts: usize,
    pub uncertain_effects: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EligibleView {
    pub agent_id: String,
    pub agent_name: String,
    pub session_status: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssignmentView {
    pub work_id: String,
    pub holder_agent_id: Option<String>,
    pub revision: i64,
    pub reconcile_required: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DutyView {
    pub duty_id: String,
    pub name: String,
    pub holder_agent_id: Option<String>,
    pub revision: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProposalView {
    pub proposal_id: String,
    pub action: String,
    pub target_agent_id: Option<String>,
    pub include_coordinator: bool,
    pub item_count: usize,
    pub state: String,
    pub approved: Vec<String>,
    pub expires_at: String,
    pub reconcile_required: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiptView {
    pub event_id: String,
    pub revision: i64,
    pub notice: String,
    pub delivered_at: Option<String>,
    pub acknowledged_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UncertainView {
    pub effect_id: String,
    pub work_id: String,
    pub phase: String,
}

impl CoordinationView {
    fn from_value(value: &Value) -> Option<Self> {
        let channel_id = value.get("local_channel_id")?.as_str()?.to_owned();
        let channel = value.get("channel")?.as_str()?.to_owned();
        let profile = value.get("profile")?.as_str()?.to_owned();
        let coordinator = value.get("coordinator")?;
        let eligible = value
            .get("eligible_members")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        Some(EligibleView {
                            agent_id: item.get("agent_id")?.as_str()?.to_owned(),
                            agent_name: sanitize(
                                item.get("agent_name")
                                    .and_then(Value::as_str)
                                    .unwrap_or("unknown"),
                                32,
                            ),
                            session_status: sanitize(
                                item.get("session_status")
                                    .and_then(Value::as_str)
                                    .unwrap_or("unknown"),
                                16,
                            ),
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let holder_agent_id = coordinator
            .get("holder_agent_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let holder_agent_name = holder_agent_id.as_ref().and_then(|holder| {
            eligible
                .iter()
                .find(|member| &member.agent_id == holder)
                .map(|member| member.agent_name.clone())
        });
        let assignments = value
            .get("assignments")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        Some(AssignmentView {
                            work_id: item.get("work_id")?.as_str()?.to_owned(),
                            holder_agent_id: item
                                .get("holder_agent_id")
                                .and_then(Value::as_str)
                                .map(str::to_owned),
                            revision: item.get("revision")?.as_i64()?,
                            reconcile_required: item
                                .get("reconcile_required")
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let duties = value
            .get("duties")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        Some(DutyView {
                            duty_id: item.get("duty_id")?.as_str()?.to_owned(),
                            name: sanitize(
                                item.get("name").and_then(Value::as_str).unwrap_or("duty"),
                                32,
                            ),
                            holder_agent_id: item
                                .get("holder_agent_id")
                                .and_then(Value::as_str)
                                .map(str::to_owned),
                            revision: item.get("revision").and_then(Value::as_i64).unwrap_or(0),
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let proposals = value
            .get("pending_proposals")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        Some(ProposalView {
                            proposal_id: item.get("proposal_id")?.as_str()?.to_owned(),
                            action: sanitize(
                                item.get("action")
                                    .and_then(Value::as_str)
                                    .unwrap_or("unknown"),
                                16,
                            ),
                            target_agent_id: item
                                .get("target_agent_id")
                                .and_then(Value::as_str)
                                .map(str::to_owned),
                            include_coordinator: item
                                .get("include_coordinator")
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                            item_count: item.get("item_count").and_then(Value::as_u64).unwrap_or(0)
                                as usize,
                            state: sanitize(
                                item.get("state")
                                    .and_then(Value::as_str)
                                    .unwrap_or("unknown"),
                                16,
                            ),
                            approved: item
                                .get("approved")
                                .and_then(Value::as_array)
                                .map(|sides| {
                                    sides
                                        .iter()
                                        .filter_map(Value::as_str)
                                        .map(|side| sanitize(side, 16))
                                        .collect()
                                })
                                .unwrap_or_default(),
                            expires_at: sanitize(
                                item.get("expires_at").and_then(Value::as_str).unwrap_or(""),
                                32,
                            ),
                            reconcile_required: item
                                .get("reconcile_required")
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let receipts = value
            .get("receipts")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter(|item| {
                        crate::workers::receipt_is_for(
                            item,
                            value.get("self_agent_id").and_then(Value::as_str),
                        )
                    })
                    .filter_map(|item| {
                        Some(ReceiptView {
                            event_id: item.get("event_id")?.as_str()?.to_owned(),
                            revision: item.get("revision")?.as_i64()?,
                            notice: sanitize(
                                item.get("notice")
                                    .and_then(Value::as_str)
                                    .unwrap_or("change"),
                                16,
                            ),
                            delivered_at: item
                                .get("delivered_at")
                                .and_then(Value::as_str)
                                .map(|text| sanitize(text, 32)),
                            acknowledged_at: item
                                .get("acknowledged_at")
                                .and_then(Value::as_str)
                                .map(|text| sanitize(text, 32)),
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let uncertain_effects = value
            .get("uncertain_effects")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        Some(UncertainView {
                            effect_id: item.get("effect_id")?.as_str()?.to_owned(),
                            work_id: item.get("work_id")?.as_str()?.to_owned(),
                            phase: sanitize(
                                item.get("phase")
                                    .and_then(Value::as_str)
                                    .unwrap_or("uncertain"),
                                16,
                            ),
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let permissions = value.get("permissions");
        let permission = |name: &str| {
            permissions
                .and_then(|permissions| permissions.get(name))
                .and_then(Value::as_bool)
                .unwrap_or(false)
        };
        let omitted = |list: &str| value["omitted"][list].as_u64().unwrap_or(0) as usize;
        let lease = value.get("lease").filter(|lease| !lease.is_null());
        Some(Self {
            channel_id,
            channel: sanitize(&channel, MAX_FIELD),
            profile: sanitize(&profile, MAX_FIELD),
            self_agent_id: value
                .get("self_agent_id")
                .and_then(Value::as_str)
                .map(str::to_owned),
            holder_agent_id,
            holder_agent_name,
            revision: coordinator
                .get("revision")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            self_request: coordinator
                .get("self_request")
                .and_then(Value::as_i64)
                .unwrap_or(1),
            lease_fencing: lease
                .and_then(|lease| lease.get("fencing"))
                .and_then(Value::as_i64),
            lease_expires_at: lease
                .and_then(|lease| lease.get("expires_at"))
                .and_then(Value::as_str)
                .map(|text| sanitize(text, 32)),
            eligible,
            assignments,
            duties,
            proposals,
            receipts,
            uncertain_effects,
            omitted: OmittedView {
                eligible: omitted("eligible_members"),
                assignments: omitted("assignments"),
                duties: omitted("duties"),
                proposals: omitted("pending_proposals"),
                receipts: omitted("receipts"),
                uncertain_effects: omitted("uncertain_effects"),
            },
            can_request: permission("can_request"),
            can_release: permission("can_release"),
            can_grant: permission("can_grant"),
            can_accept: permission("can_accept"),
            fetched_at: Instant::now(),
        })
    }

    pub fn holder_label(&self) -> String {
        match (&self.holder_agent_id, &self.holder_agent_name) {
            (Some(id), Some(name)) => format!("@{name} ({id})"),
            (Some(id), None) => format!("@{id}"),
            _ => "vacant".to_owned(),
        }
    }

    pub fn is_self(&self, agent_id: &str) -> bool {
        self.self_agent_id.as_deref() == Some(agent_id)
    }
}

/// One expiring transfer preview, parsed for the confirmation dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewView {
    /// Who leaves, in the preview of a departure.
    pub agent_id: Option<String>,
    pub preview_id: String,
    pub action: String,
    pub expires_at: String,
    pub items: Vec<PreviewItem>,
    pub unassigned: Vec<String>,
    /// The lists above may be cut short; these are not.
    pub item_count: usize,
    pub unassigned_count: usize,
    pub coordinator_disposition: Option<String>,
    pub required_approvals: Vec<String>,
    pub warnings: Vec<String>,
    pub proposal_id: Option<String>,
    pub successor_agent_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewItem {
    pub kind: String,
    pub id: String,
    pub revision: i64,
    pub current_holder_agent_id: Option<String>,
}

impl PreviewView {
    fn from_value(value: &Value) -> Option<Self> {
        let preview_id = value.get("preview_id")?.as_str()?.to_owned();
        let items = value
            .get("items")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        Some(PreviewItem {
                            kind: sanitize(
                                item.get("kind").and_then(Value::as_str).unwrap_or("item"),
                                16,
                            ),
                            id: item.get("id")?.as_str()?.to_owned(),
                            revision: item.get("revision").and_then(Value::as_i64).unwrap_or(0),
                            current_holder_agent_id: item
                                .get("current_holder_agent_id")
                                .and_then(Value::as_str)
                                .map(str::to_owned),
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let unassigned: Vec<String> = value
            .get("will_be_unassigned")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let coordinator = value.get("coordinator").filter(|value| !value.is_null());
        Some(Self {
            agent_id: value
                .get("agent_id")
                .and_then(Value::as_str)
                .map(str::to_owned),
            preview_id,
            action: sanitize(
                value
                    .get("action")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown"),
                16,
            ),
            expires_at: sanitize(
                value
                    .get("expires_at")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                32,
            ),
            item_count: ["work_count", "duty_count"]
                .iter()
                .filter_map(|key| value.get("impact")?.get(key)?.as_u64())
                .sum::<u64>()
                .try_into()
                .map_or(items.len(), |count: usize| {
                    let role = items.iter().filter(|item| item.kind == "coordinator");
                    items.len().max(count + role.count())
                }),
            unassigned_count: value
                .get("unassigned_count")
                .and_then(Value::as_u64)
                .map_or(unassigned.len(), |count| count as usize),
            items,
            unassigned,
            coordinator_disposition: coordinator
                .and_then(|coordinator| coordinator.get("disposition"))
                .and_then(Value::as_str)
                .map(|disposition| sanitize(disposition, 16)),
            required_approvals: value
                .get("required_approvals")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(|side| sanitize(side, 16))
                        .collect()
                })
                .unwrap_or_default(),
            warnings: value
                .get("warnings")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(|warning| sanitize(warning, 48))
                        .collect()
                })
                .unwrap_or_default(),
            proposal_id: value
                .get("proposal_id")
                .and_then(Value::as_str)
                .map(str::to_owned),
            successor_agent_id: coordinator
                .and_then(|coordinator| coordinator.get("successor_agent_id"))
                .and_then(Value::as_str)
                .map(str::to_owned),
        })
    }
}

/// One bounded invitation preview: never carries the secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinPreviewView {
    pub origin: String,
    pub organisation: String,
    pub channel: String,
    pub channel_id: String,
    pub offered_agent: String,
    pub inviter: String,
    pub history: String,
    pub expires_at: String,
}

impl JoinPreviewView {
    /// Reads the reply of `service::join_preview_body`. Nobody is asked to join
    /// a channel, or as an agent, that is not named (WT58-001).
    fn from_value(value: &Value) -> Option<Self> {
        let text = |key: &str| value.get(key).and_then(Value::as_str);
        Some(Self {
            origin: sanitize(text("origin")?, 96),
            organisation: sanitize(text("organisation_name").unwrap_or("unknown"), 48),
            channel: sanitize(text("channel")?, 48),
            channel_id: sanitize(text("channel_id").unwrap_or("unknown"), 36),
            offered_agent: sanitize(text("agent")?, 32),
            inviter: sanitize(text("inviter_account_id").unwrap_or("unknown"), 64),
            history: sanitize(text("history_policy").unwrap_or("unknown"), 16),
            expires_at: sanitize(text("expires_at").unwrap_or("unknown"), 32),
        })
    }
}

/// One local-only detach preview. It never contacts the server and never writes
/// the journal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetachView {
    pub channel_id: String,
    pub channel: String,
    pub profile: String,
    pub queued: usize,
    pub uncertain: usize,
    pub held: usize,
    pub spool_bytes: u64,
}

/// One last-seen device in a lifecycle read (F-043). `unconfirmed` means the
/// device was last seen before the archive time; it never claims a live state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LifecycleDeviceView {
    pub device_id: String,
    pub last_seen_at: String,
    pub unconfirmed: bool,
}

/// The content-free local pending block merged into a lifecycle read.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LifecycleLocalView {
    pub queued: usize,
    pub uncertain: usize,
    pub held: usize,
    pub spool_bytes: u64,
    pub barriers: Vec<String>,
}

impl LifecycleLocalView {
    fn from_value(value: Option<&Value>) -> Self {
        let Some(value) = value else {
            return Self::default();
        };
        Self {
            queued: value.get("queued").and_then(Value::as_u64).unwrap_or(0) as usize,
            uncertain: value.get("uncertain").and_then(Value::as_u64).unwrap_or(0) as usize,
            held: value.get("held").and_then(Value::as_u64).unwrap_or(0) as usize,
            spool_bytes: value
                .get("spool_bytes")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            barriers: value
                .get("barriers")
                .and_then(Value::as_array)
                .map(|rows| {
                    rows.iter()
                        .filter_map(Value::as_str)
                        .map(|reason| sanitize(reason, 32))
                        .collect()
                })
                .unwrap_or_default(),
        }
    }
}

/// The server-known impact of a lifecycle preview (F-040/F-043). Counts,
/// timestamps, state words and bounded IDs only; never a body, subject, path,
/// invitation secret or token.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LifecycleImpactView {
    pub participants: i64,
    pub agents: i64,
    pub messages: i64,
    pub bytes: i64,
    pub uploads_in_progress: i64,
    pub active_claims: i64,
    pub active_leases: i64,
    pub pending_invitations: i64,
    pub devices: Vec<LifecycleDeviceView>,
    pub earliest_purge_at: Option<String>,
    pub legal_hold: bool,
    pub retention_until: Option<String>,
    pub second_approver_required: bool,
    pub backup_expiry: Option<String>,
    pub backup_expiry_known: bool,
    pub backup_in_progress: bool,
    pub open_streams: i64,
}

impl LifecycleImpactView {
    fn from_value(value: Option<&Value>) -> Self {
        let Some(value) = value else {
            return Self::default();
        };
        let devices = value
            .get("devices")
            .and_then(Value::as_array)
            .map(|rows| {
                rows.iter()
                    .filter_map(|row| {
                        Some(LifecycleDeviceView {
                            device_id: sanitize(row.get("device_id")?.as_str()?, 64),
                            last_seen_at: sanitize(row.get("last_seen_at")?.as_str()?, 32),
                            unconfirmed: row
                                .get("unconfirmed")
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        Self {
            participants: int(value, "participants"),
            agents: int(value, "agents"),
            messages: int(value, "messages"),
            bytes: int(value, "bytes"),
            uploads_in_progress: int(value, "uploads_in_progress"),
            active_claims: int(value, "active_claims"),
            active_leases: int(value, "active_leases"),
            pending_invitations: int(value, "pending_invitations"),
            devices,
            earliest_purge_at: value
                .get("earliest_purge_at")
                .and_then(Value::as_str)
                .map(|text| sanitize(text, 32)),
            legal_hold: value
                .get("legal_hold")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            retention_until: value
                .get("retention_until")
                .and_then(Value::as_str)
                .map(|text| sanitize(text, 32)),
            second_approver_required: value
                .get("second_approver_required")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            backup_expiry: value
                .get("backup_expiry")
                .and_then(Value::as_str)
                .map(|text| sanitize(text, 32)),
            backup_expiry_known: value
                .get("backup_expiry_known")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            backup_in_progress: value
                .get("backup_in_progress")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            open_streams: int(value, "open_streams"),
        }
    }

    pub fn unconfirmed(&self) -> usize {
        self.devices
            .iter()
            .filter(|device| device.unconfirmed)
            .count()
    }
}

/// One minted preview ticket waiting for the typed phrase.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LifecyclePreviewView {
    pub action: String,
    pub phase: String,
    pub ticket_id: String,
    pub phrase: String,
    pub expires_at: String,
    pub preview_revision: i64,
    pub impact: LifecycleImpactView,
    pub local: LifecycleLocalView,
}

impl LifecyclePreviewView {
    fn from_value(value: &Value) -> Option<Self> {
        Some(Self {
            action: sanitize(value.get("action")?.as_str()?, 16),
            phase: sanitize(
                value
                    .get("phase")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown"),
                16,
            ),
            ticket_id: sanitize(value.get("ticket_id")?.as_str()?, 64),
            phrase: sanitize(value.get("phrase")?.as_str()?, 128),
            expires_at: sanitize(
                value
                    .get("expires_at")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                32,
            ),
            preview_revision: value
                .get("preview_revision")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            impact: LifecycleImpactView::from_value(value.get("impact")),
            local: LifecycleLocalView::from_value(value.get("local")),
        })
    }
}

/// One retention preview for the History screen (F-044). Counts, reasons,
/// timestamps and the ticket only; never a body, subject, name, path or token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryPreviewView {
    pub scope: String,
    pub channel: String,
    pub cutoff: String,
    pub cutoff_local: Option<String>,
    pub high_water_seq: i64,
    pub empty: bool,
    pub threads: i64,
    pub messages: i64,
    pub attachments: i64,
    pub bytes: u64,
    pub estimated_delay_seconds: i64,
    pub reasons: Vec<(String, i64)>,
    pub devices: Vec<HistoryDeviceView>,
    pub legal_hold: bool,
    pub held_backups: i64,
    pub backup_expiry_known: bool,
    pub preview_id: Option<String>,
    pub expires_at: Option<String>,
    pub phrase: Option<String>,
    pub retention_revision: i64,
    pub last_job_id: Option<String>,
    pub fetched_at: Instant,
    pub local: LifecycleLocalView,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryDeviceView {
    pub device_id: String,
    pub last_seen_at: String,
    pub unconfirmed: bool,
}

/// The result of one local apply (F-045). Counts, state and storage figures
/// only; never a body, subject, name or path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryApplyView {
    pub state: String,
    pub threads: i64,
    pub messages: i64,
    pub attachments: i64,
    pub files: i64,
    pub bytes: u64,
    pub cache_bytes_remaining: u64,
    pub sqlite_free_pages: i64,
    pub wal_bytes: i64,
}

/// One standing retention policy and its on-demand estimate (F-048). Scope,
/// state words, integers and timestamps only; never a body, subject, name, path
/// or token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryPolicyView {
    pub scope: String,
    /// The server or local channel name the policy read reported. The server
    /// phrase uses the server's short name, which may differ from the local
    /// binding name.
    pub channel: Option<String>,
    pub enabled: bool,
    pub older_than_seconds: i64,
    pub interval_seconds: i64,
    pub max_batch_threads: i64,
    pub max_batch_bytes: i64,
    pub granted_at: Option<String>,
    pub expires_at: Option<String>,
    pub revoked_at: Option<String>,
    pub next_due_at: Option<String>,
    pub last_run_at: Option<String>,
    pub last_outcome: Option<String>,
    pub pause_reason: Option<String>,
    pub last_trim_id: Option<String>,
    pub last_job_id: Option<String>,
    /// The last content-free job report, used for the residual line.
    pub last_report: Option<Value>,
    pub estimate_threads: i64,
    pub estimate_messages: i64,
    pub estimate_attachments: i64,
    pub estimate_bytes: u64,
    pub fetched_at: Instant,
}

/// What a person decides about a policy, without its runs and estimates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyTerms {
    enabled: bool,
    limits: [i64; 4],
    granted_at: Option<String>,
    expires_at: Option<String>,
    revoked_at: Option<String>,
    pause_reason: Option<String>,
}

impl HistoryPolicyView {
    fn terms(&self) -> PolicyTerms {
        PolicyTerms {
            enabled: self.enabled,
            limits: [
                self.older_than_seconds,
                self.interval_seconds,
                self.max_batch_threads,
                self.max_batch_bytes,
            ],
            granted_at: self.granted_at.clone(),
            expires_at: self.expires_at.clone(),
            revoked_at: self.revoked_at.clone(),
            pause_reason: self.pause_reason.clone(),
        }
    }

    fn from_value(value: &Value) -> Option<Self> {
        let estimate = value.get("estimate");
        let text = |key: &str, max: usize| {
            value
                .get(key)
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
                .map(|text| sanitize(text, max))
        };
        Some(Self {
            scope: sanitize(
                value
                    .get("scope")
                    .and_then(Value::as_str)
                    .unwrap_or("local"),
                8,
            ),
            channel: text("channel", 64),
            enabled: value
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            older_than_seconds: value
                .get("min_age_seconds")
                .and_then(Value::as_i64)
                .or_else(|| value.get("older_than_seconds").and_then(Value::as_i64))
                .unwrap_or(0),
            interval_seconds: value
                .get("interval_seconds")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            max_batch_threads: value
                .get("max_batch_threads")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            max_batch_bytes: value
                .get("max_batch_bytes")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            granted_at: text("granted_at", 32),
            expires_at: text("expires_at", 32),
            revoked_at: text("revoked_at", 32),
            next_due_at: text("next_due_at", 32),
            last_run_at: text("last_run_at", 32),
            last_outcome: text("last_outcome", 16),
            pause_reason: text("pause_reason", 32),
            last_trim_id: text("last_trim_id", 64),
            last_job_id: text("last_job_id", 64),
            last_report: value.get("last_report").cloned(),
            estimate_threads: estimate
                .and_then(|estimate| estimate.get("threads"))
                .and_then(Value::as_i64)
                .unwrap_or(0),
            estimate_messages: estimate
                .and_then(|estimate| estimate.get("messages"))
                .and_then(Value::as_i64)
                .unwrap_or(0),
            estimate_attachments: estimate
                .and_then(|estimate| estimate.get("attachments"))
                .and_then(Value::as_i64)
                .unwrap_or(0),
            estimate_bytes: estimate
                .and_then(|estimate| estimate.get("bytes"))
                .and_then(Value::as_u64)
                .unwrap_or(0),
            fetched_at: Instant::now(),
        })
    }
}

impl HistoryApplyView {
    fn from_value(value: &Value) -> Option<Self> {
        let counts = value.get("counts");
        Some(Self {
            state: sanitize(value.get("state")?.as_str()?, 16),
            threads: counts
                .and_then(|counts| counts.get("threads"))
                .and_then(Value::as_i64)
                .unwrap_or(0),
            messages: counts
                .and_then(|counts| counts.get("messages"))
                .and_then(Value::as_i64)
                .unwrap_or(0),
            attachments: counts
                .and_then(|counts| counts.get("attachments"))
                .and_then(Value::as_i64)
                .unwrap_or(0),
            files: counts
                .and_then(|counts| counts.get("files"))
                .and_then(Value::as_i64)
                .unwrap_or(0),
            bytes: counts
                .and_then(|counts| counts.get("bytes"))
                .and_then(Value::as_u64)
                .unwrap_or(0),
            cache_bytes_remaining: value
                .get("cache_bytes_remaining")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            sqlite_free_pages: value
                .get("sqlite_free_pages")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            wal_bytes: value.get("wal_bytes").and_then(Value::as_i64).unwrap_or(0),
        })
    }
}

impl HistoryPreviewView {
    fn from_value(value: &Value) -> Option<Self> {
        let counts = value.get("counts");
        let reasons = value
            .get("reasons")
            .and_then(Value::as_object)
            .map(|reasons| {
                let mut rows: Vec<(String, i64)> = reasons
                    .iter()
                    .map(|(reason, count)| (sanitize(reason, 32), count.as_i64().unwrap_or(0)))
                    .collect();
                rows.sort_by(|left, right| left.0.cmp(&right.0));
                rows
            })
            .unwrap_or_default();
        let devices = value
            .get("devices")
            .and_then(Value::as_array)
            .map(|devices| {
                devices
                    .iter()
                    .filter_map(|device| {
                        Some(HistoryDeviceView {
                            device_id: sanitize(device.get("device_id")?.as_str()?, 64),
                            last_seen_at: sanitize(
                                device
                                    .get("last_seen_at")
                                    .and_then(Value::as_str)
                                    .unwrap_or("unknown"),
                                32,
                            ),
                            unconfirmed: device
                                .get("unconfirmed")
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        Some(Self {
            scope: sanitize(value.get("scope")?.as_str()?, 16),
            channel: sanitize(
                value
                    .get("channel")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown"),
                64,
            ),
            cutoff: sanitize(value.get("cutoff")?.as_str()?, 32),
            cutoff_local: value
                .get("cutoff_local")
                .and_then(Value::as_str)
                .map(|cutoff| sanitize(cutoff, 32)),
            high_water_seq: value
                .get("high_water_seq")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            empty: value.get("empty").and_then(Value::as_bool).unwrap_or(false),
            threads: counts
                .and_then(|counts| counts.get("threads"))
                .and_then(Value::as_i64)
                .unwrap_or(0),
            messages: counts
                .and_then(|counts| counts.get("messages"))
                .and_then(Value::as_i64)
                .unwrap_or(0),
            attachments: counts
                .and_then(|counts| counts.get("attachments"))
                .and_then(Value::as_i64)
                .unwrap_or(0),
            bytes: counts
                .and_then(|counts| counts.get("bytes"))
                .and_then(Value::as_u64)
                .unwrap_or(0),
            estimated_delay_seconds: value
                .get("estimated_delay_seconds")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            reasons,
            devices,
            legal_hold: value
                .get("legal_hold")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            held_backups: value
                .get("held_backups")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            backup_expiry_known: value
                .get("backup_expiry_known")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            preview_id: value
                .get("preview_id")
                .and_then(Value::as_str)
                .map(|id| sanitize(id, 64)),
            expires_at: value
                .get("expires_at")
                .and_then(Value::as_str)
                .map(|expires| sanitize(expires, 32)),
            phrase: value
                .get("phrase")
                .and_then(Value::as_str)
                .map(|phrase| sanitize(phrase, 128)),
            retention_revision: value
                .get("retention_revision")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            last_job_id: value
                .get("last_job_id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .map(|id| sanitize(id, 64)),
            fetched_at: Instant::now(),
            local: LifecycleLocalView::from_value(value.get("local")),
        })
    }
}

/// One latest purge job summary carried by `channel status` (F-043).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PurgeJobSummary {
    pub job_id: String,
    pub phase: String,
    pub outcome: Option<String>,
    pub error_class: Option<String>,
    pub completed_at: Option<String>,
}

/// The honest residual-retention report (F-041). Snapshots and off-host backups
/// stay `unknown`; unobserved numeric counts stay `None` rather than `0`
/// (3SM39-02).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ResidualView {
    pub live_rows: Option<i64>,
    pub staged_bytes: Option<i64>,
    pub payload_files: Option<i64>,
    pub open_file_handles: Option<i64>,
    pub held_backups: Option<i64>,
    pub sqlite_free_pages: Option<i64>,
    pub wal_bytes: Option<i64>,
    pub snapshots: String,
    pub off_host_backups: String,
}

impl ResidualView {
    fn from_value(value: Option<&Value>) -> Self {
        let Some(value) = value else {
            return Self::default();
        };
        let opt_int = |key: &str| value.get(key).and_then(Value::as_i64);
        Self {
            live_rows: opt_int("live_rows"),
            staged_bytes: opt_int("staged_bytes"),
            payload_files: opt_int("payload_files"),
            open_file_handles: opt_int("open_file_handles"),
            held_backups: value.get("held_backups").and_then(|held| {
                held.get("count")
                    .and_then(Value::as_i64)
                    .or_else(|| held.as_i64())
            }),
            sqlite_free_pages: opt_int("sqlite_free_pages"),
            wal_bytes: opt_int("wal_bytes"),
            snapshots: sanitize(
                value
                    .get("snapshots")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown"),
                16,
            ),
            off_host_backups: sanitize(
                value
                    .get("off_host_backups")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown"),
                16,
            ),
        }
    }
}

/// One `channel status` read (F-040/F-043). It shows the phase, generation,
/// deadlines, coordinator, last-seen and unconfirmed devices, pending
/// invitations, the latest purge job and residual retention.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LifecycleStatusView {
    pub channel_id: String,
    pub channel: String,
    pub profile: String,
    pub generation: i64,
    pub phase: String,
    pub archived_at: Option<String>,
    pub restore_deadline: Option<String>,
    pub preview_revision: i64,
    pub archived_generation: Option<i64>,
    pub coordinator_holder_id: Option<String>,
    pub coordinator_revision: i64,
    pub devices: Vec<LifecycleDeviceView>,
    pub unconfirmed_devices: usize,
    pub pending_invitations: i64,
    pub local: LifecycleLocalView,
    pub last_audit_action: Option<String>,
    pub last_audit_at: Option<String>,
    pub purge_job: Option<PurgeJobSummary>,
    pub residual: Option<ResidualView>,
    pub fetched_at: Instant,
}

impl LifecycleStatusView {
    fn from_value(value: &Value) -> Option<Self> {
        let devices = value
            .get("devices")
            .and_then(Value::as_array)
            .map(|rows| {
                rows.iter()
                    .filter_map(|row| {
                        Some(LifecycleDeviceView {
                            device_id: sanitize(row.get("device_id")?.as_str()?, 64),
                            last_seen_at: sanitize(row.get("last_seen_at")?.as_str()?, 32),
                            unconfirmed: row
                                .get("unconfirmed")
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let unconfirmed_devices = value
            .get("unconfirmed_devices")
            .and_then(Value::as_u64)
            .map(|count| count as usize)
            .unwrap_or_else(|| devices.iter().filter(|device| device.unconfirmed).count());
        let purge_job = value
            .get("purge_job")
            .filter(|job| !job.is_null())
            .and_then(|job| {
                Some(PurgeJobSummary {
                    job_id: sanitize(job.get("job_id")?.as_str()?, 64),
                    phase: sanitize(
                        job.get("phase")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown"),
                        16,
                    ),
                    outcome: job
                        .get("outcome")
                        .and_then(Value::as_str)
                        .map(|text| sanitize(text, 16)),
                    error_class: job
                        .get("error_class")
                        .and_then(Value::as_str)
                        .map(|text| sanitize(text, 32)),
                    completed_at: job
                        .get("completed_at")
                        .and_then(Value::as_str)
                        .map(|text| sanitize(text, 32)),
                })
            });
        Some(Self {
            channel_id: sanitize(value.get("channel_id")?.as_str()?, 64),
            channel: sanitize(value.get("channel")?.as_str()?, 64),
            profile: sanitize(
                value.get("profile").and_then(Value::as_str).unwrap_or(""),
                64,
            ),
            generation: value.get("generation").and_then(Value::as_i64).unwrap_or(0),
            phase: sanitize(
                value
                    .get("phase")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown"),
                16,
            ),
            archived_at: value
                .get("archived_at")
                .and_then(Value::as_str)
                .map(|text| sanitize(text, 32)),
            restore_deadline: value
                .get("restore_deadline")
                .and_then(Value::as_str)
                .map(|text| sanitize(text, 32)),
            preview_revision: value
                .get("preview_revision")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            archived_generation: value.get("archived_generation").and_then(Value::as_i64),
            coordinator_holder_id: value
                .pointer("/coordinator/holder_agent_id")
                .and_then(Value::as_str)
                .map(|text| sanitize(text, 64)),
            coordinator_revision: value
                .pointer("/coordinator/revision")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            devices,
            unconfirmed_devices,
            pending_invitations: int(value, "pending_invitations"),
            local: LifecycleLocalView::from_value(value.get("local")),
            last_audit_action: value
                .pointer("/last_audit/action")
                .and_then(Value::as_str)
                .map(|text| sanitize(text, 16)),
            last_audit_at: value
                .pointer("/last_audit/created_at")
                .and_then(Value::as_str)
                .map(|text| sanitize(text, 32)),
            purge_job,
            residual: value
                .get("residual")
                .filter(|residual| !residual.is_null())
                .map(|residual| ResidualView::from_value(Some(residual))),
            fetched_at: Instant::now(),
        })
    }
}

/// One `job status` read (F-041/F-043): phase, checkpoint, counts and the honest
/// residual report. It never carries a subject, body, path or token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobStatusView {
    pub job_id: String,
    pub phase: String,
    pub waiting_on: Option<String>,
    pub held_backups: i64,
    pub open_streams: i64,
    pub report: ResidualView,
    pub outcome: Option<String>,
    pub error_class: Option<String>,
    pub completed_at: Option<String>,
}

impl JobStatusView {
    fn from_value(value: &Value) -> Option<Self> {
        let checkpoint = value.get("checkpoint");
        Some(Self {
            job_id: sanitize(value.get("job_id")?.as_str()?, 64),
            phase: sanitize(
                value
                    .get("phase")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown"),
                16,
            ),
            waiting_on: checkpoint
                .and_then(|checkpoint| checkpoint.get("waiting_on"))
                .and_then(Value::as_str)
                .map(|text| sanitize(text, 16)),
            held_backups: checkpoint
                .and_then(|checkpoint| checkpoint.get("held_backups"))
                .and_then(Value::as_i64)
                .unwrap_or(0),
            open_streams: checkpoint
                .and_then(|checkpoint| checkpoint.get("open_streams"))
                .and_then(Value::as_i64)
                .unwrap_or(0),
            report: ResidualView::from_value(value.get("report")),
            outcome: value
                .get("outcome")
                .and_then(Value::as_str)
                .map(|text| sanitize(text, 16)),
            error_class: value
                .get("error_class")
                .and_then(Value::as_str)
                .map(|text| sanitize(text, 32)),
            completed_at: value
                .get("completed_at")
                .and_then(Value::as_str)
                .map(|text| sanitize(text, 32)),
        })
    }
}

fn int(value: &Value, key: &str) -> i64 {
    value.get(key).and_then(Value::as_i64).unwrap_or(0)
}

/// The keyboard-only form of a live coordination view. Untrusted text is
/// sanitised before rendering; a masked field is never rendered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoordForm {
    pub kind: CoordFormKind,
    pub fields: Vec<CoordField>,
    pub focus: usize,
    /// The channel ID the form is pinned to; a refresh cannot retarget it.
    pub channel_id: String,
    /// The channel name the IPC command needs.
    pub channel_name: String,
    pub profile: String,
    pub error: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoordFormKind {
    /// J: profile and a masked invitation.
    Join,
    /// C: an admin grant to one eligible member.
    Grant,
    /// T: the typed transfer confirmation.
    TransferConfirm {
        target_agent_id: String,
        work_ids: Vec<String>,
        duty_ids: Vec<String>,
        include_coordinator: bool,
    },
    /// H: the typed answer to one proposal.
    ProposalConfirm {
        proposal: ProposalView,
        action: String,
    },
    /// V: the typed departure confirmation.
    LeaveConfirm { proposal_id: Option<String> },
    /// L: the typed local detach confirmation.
    DetachConfirm,
    /// Y: the typed server phrase for archive, restore or purge (F-043).
    LifecycleConfirm {
        action: String,
        ticket_id: String,
        phrase: String,
    },
    /// J: the typed invitation confirmation after a preview.
    JoinConfirm,
    /// Z: the typed server trim phrase after a server preview (F-046).
    HistoryTrimConfirm { preview_id: String, phrase: String },
    /// Z: edit a local or server retention policy (F-048). `server_channel`
    /// is the server's short name used in the `POLICY` phrase; it is empty for
    /// a local policy.
    HistoryPolicy {
        server_channel: String,
        /// The channel's ID on the server, not the one this computer uses.
        server_channel_id: String,
        /// The policy that the fields were filled from.
        basis: Option<PolicyTerms>,
    },
    /// W: the typed DISABLE confirmation for one binding's host wake (F-051).
    WakeDisableConfirm { binding_id: String },
    /// Settings -> Updates: the typed UPDATE confirmation (F-062).
    UpdateConfirm,
    /// Settings -> Updates: the typed ROLLBACK confirmation (F-062).
    RollbackConfirm,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoordField {
    pub label: &'static str,
    pub value: String,
    pub masked: bool,
}

impl CoordForm {
    fn active_mut(&mut self) -> &mut String {
        &mut self.fields[self.focus].value
    }

    fn step(&mut self, back: bool) {
        let fields = self.fields.len();
        self.focus = (self.focus + if back { fields - 1 } else { 1 }) % fields;
    }

    /// The confirmation phrase a destructive step requires.
    fn phrase(&self) -> Option<String> {
        match &self.kind {
            CoordFormKind::Join => None,
            CoordFormKind::Grant => None,
            CoordFormKind::TransferConfirm { .. } => Some("TRANSFER".to_owned()),
            CoordFormKind::ProposalConfirm { action, .. } => Some(action.to_uppercase()),
            CoordFormKind::LeaveConfirm { .. } => Some("LEAVE".to_owned()),
            CoordFormKind::DetachConfirm => Some("DETACH".to_owned()),
            CoordFormKind::LifecycleConfirm { phrase, .. } => Some(phrase.clone()),
            CoordFormKind::JoinConfirm => Some("JOIN".to_owned()),
            CoordFormKind::HistoryTrimConfirm { phrase, .. } => Some(phrase.clone()),
            CoordFormKind::HistoryPolicy { .. } => None,
            CoordFormKind::WakeDisableConfirm { .. } => Some("DISABLE".to_owned()),
            CoordFormKind::UpdateConfirm => Some("UPDATE".to_owned()),
            CoordFormKind::RollbackConfirm => Some("ROLLBACK".to_owned()),
        }
    }

    /// The exact server policy phrase for the values currently in the form, or
    /// `None` for a local policy or an incomplete server form. The phrase uses
    /// the server's short channel name and the immutable ID prefix (S8-R3).
    pub fn history_policy_phrase(&self) -> Option<String> {
        let CoordFormKind::HistoryPolicy {
            server_channel,
            server_channel_id,
            ..
        } = &self.kind
        else {
            return None;
        };
        let scope = self.fields.first()?.value.trim().to_lowercase();
        if scope != "server" {
            return None;
        }
        let enabled = matches!(
            self.fields.get(1)?.value.trim().to_lowercase().as_str(),
            "yes" | "true" | "on"
        );
        let interval = self.fields.get(3)?.value.trim().to_lowercase();
        let id8 = server_channel_id.get(..8)?;
        if enabled && interval != "off" {
            let seconds = crate::retention::parse_age_seconds(self.fields.get(2)?.value.trim())?;
            if seconds < 86_400 || seconds % 86_400 != 0 {
                return None;
            }
            Some(format!(
                "POLICY {server_channel} {id8} {}",
                seconds / 86_400
            ))
        } else {
            Some(format!("POLICY {server_channel} {id8} REVOKE"))
        }
    }

    /// Render a field, masking a secret without revealing its length or value.
    pub fn display(&self, index: usize) -> String {
        let field = &self.fields[index];
        if field.masked {
            if field.value.is_empty() {
                String::new()
            } else {
                "•".repeat(field.value.chars().count().min(24))
            }
        } else {
            sanitize(&field.value, MAX_FIELD)
        }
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
            roster_count: value
                .get("roster_count")
                .and_then(Value::as_u64)
                .unwrap_or(roster.len() as u64) as usize,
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
            spool_bytes: value
                .get("queue")
                .and_then(|queue| queue.get("spool_bytes"))
                .and_then(Value::as_u64)
                .unwrap_or(0),
            quarantined: value
                .get("queue")
                .and_then(|queue| queue.get("quarantined"))
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize,
            detached: value
                .get("detached")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            detached_at: value
                .get("detached_at")
                .and_then(Value::as_str)
                .map(str::to_owned),
            cache_cleared_at: value
                .get("cache_cleared_at")
                .and_then(Value::as_str)
                .map(str::to_owned),
            held_drafts: value
                .get("held_drafts")
                .and_then(Value::as_array)
                .map(|rows| {
                    rows.iter()
                        .filter_map(HeldDraftView::from_value)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default(),
            coordination: value
                .get("coordination")
                .filter(|block| !block.is_null())
                .and_then(CoordBlockView::from_value),
            wake: value
                .get("wake")
                .filter(|block| !block.is_null())
                .and_then(WakeBlockView::from_value),
            threads,
        })
    }
}

impl WakeBlockView {
    fn from_value(value: &Value) -> Option<Self> {
        let bindings = value.get("bindings")?.as_array()?;
        Some(Self {
            bindings: bindings
                .iter()
                .filter_map(WakeBindingView::from_value)
                .collect(),
            truncated: value
                .get("truncated")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        })
    }
}

impl WakeBindingView {
    fn from_value(value: &Value) -> Option<Self> {
        let binding_id = value.get("binding_id")?.as_str()?.to_owned();
        let agent_id = value.get("agent_id")?.as_str()?.to_owned();
        let counts = value.get("counts");
        let count = |name: &str| {
            counts
                .and_then(|counts| counts.get(name))
                .and_then(Value::as_i64)
                .unwrap_or(0)
        };
        Some(Self {
            binding_id,
            agent_id,
            host: value
                .get("host")
                .and_then(Value::as_str)
                .map(|host| sanitize(host, 32)),
            mode: sanitize(
                value.get("mode").and_then(Value::as_str).unwrap_or("local"),
                16,
            ),
            enabled: value
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            configured: value
                .get("configured")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            verified: value
                .get("verified")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            awaiting_session: value
                .get("awaiting_session")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            coalesce_seconds: value
                .get("coalesce_seconds")
                .and_then(Value::as_i64)
                .unwrap_or(60),
            rate_limit_per_hour: value
                .get("rate_limit_per_hour")
                .and_then(Value::as_i64)
                .unwrap_or(6),
            max_runtime_seconds: value
                .get("max_runtime_seconds")
                .and_then(Value::as_i64)
                .unwrap_or(300),
            received: count("received"),
            notified: count("notified"),
            wake_requested: count("wake_requested"),
            session_started: count("session_started"),
            claimed: count("claimed"),
            handled: count("handled"),
            failures: value
                .get("failures")
                .and_then(Value::as_array)
                .map(|rows| {
                    rows.iter()
                        .filter_map(|row| {
                            Some(WakeFailureView {
                                message_id: row.get("message_id")?.as_str()?.to_owned(),
                                failure_class: sanitize(row.get("failure_class")?.as_str()?, 32),
                                at: sanitize(row.get("at")?.as_str()?, 32),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default(),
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
        let (body, cut) = match value.get("removed").and_then(Value::as_str) {
            Some("server_retirement") => ("(deleted on the server)".to_owned(), false),
            Some(_) => ("(removed from this computer)".to_owned(), false),
            None => sanitize_lines(&text(value, "body")?, MAX_BODY),
        };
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
            body,
            body_truncated: cut
                || value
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
            character if controls_the_screen(character) => {}
            character => {
                out.push(character);
                count += 1;
            }
        }
    }
    out
}

/// The same for a text of several lines, such as code. Also tells whether
/// something was left out at the end.
pub fn sanitize_lines(text: &str, limit: usize) -> (String, bool) {
    let cut = text.chars().nth(limit).is_some();
    let kept: String = text.chars().take(limit).collect();
    let lines: Vec<String> = kept
        .lines()
        .map(|line| sanitize(&line.replace('\t', "    "), usize::MAX))
        .collect();
    (lines.join("\n"), cut)
}

/// Whether a terminal may act on this character instead of showing it.
pub fn controls_the_screen(character: char) -> bool {
    character.is_control() || is_bidi_control(character)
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
    /// A change was sent and its result is still to come.
    pub action_pending: bool,
    /// Where the person was when that change was sent: the view and the channel.
    pub asked_from: Option<(LiveView, Option<String>)>,
    /// The notice tells what a change did, and no key was pressed since.
    pub change_told: bool,
    /// This process may be exchanging the program right now.
    pub update_running: bool,
    /// How far a view that is longer than the window was scrolled, and how far
    /// it can be.
    pub view_scroll: usize,
    /// The person scrolled, so the view no longer follows the marked entry.
    pub view_held: bool,
    /// The first row that was drawn last.
    pub view_at: Cell<usize>,
    pub view_rows: Cell<usize>,
    pub reconcile_required: bool,
    pub reconcile_after: u64,
    pub too_small: bool,
    pub paused: bool,
    pub show_roster: bool,
    /// How far the roster is scrolled, and how far it can be.
    pub roster_scroll: usize,
    pub roster_rows: Cell<usize>,
    /// The active pane on a one-pane layout below 86 columns (F-058).
    pub pane: Pane,
    /// The text-only key and phrase help overlay opened with `?` (F-058).
    pub show_help: bool,
    /// The active live coordination view (F-038).
    pub view: LiveView,
    pub coord: Option<CoordinationView>,
    pub coord_error: Option<String>,
    pub coord_loading: bool,
    pub preview: Option<PreviewView>,
    pub join_preview: Option<JoinPreviewView>,
    pub departure: Option<PreviewView>,
    pub detach: Option<DetachView>,
    /// The channel lifecycle read opened with Y (F-043).
    pub lifecycle: Option<LifecycleStatusView>,
    pub lifecycle_preview: Option<LifecyclePreviewView>,
    pub lifecycle_error: Option<String>,
    pub lifecycle_loading: bool,
    /// The latest purge job read, refreshed with R.
    pub lifecycle_job: Option<JobStatusView>,
    pub lifecycle_job_error: Option<String>,
    /// The channel a lifecycle read and its confirmation are pinned to.
    pub lifecycle_target: Option<(String, String, String)>,
    /// The retention preview opened with Z (F-044).
    pub history: Option<HistoryPreviewView>,
    pub history_error: Option<String>,
    pub history_loading: bool,
    /// The last local apply, opened with F (F-045).
    pub history_apply_result: Option<HistoryApplyView>,
    /// A trim that waits for its approval in the web app.
    pub trim_approval: Option<TrimApproval>,
    /// Set by F so the fresh local preview is applied once it returns.
    pub history_apply_after_preview: bool,
    /// The last requested scope (`local` or `server`), so R re-runs it.
    pub history_scope: String,
    /// Set by T so a fresh server preview opens the trim confirmation.
    pub history_trim_after_preview: bool,
    /// The latest standing policy read (F-048).
    pub history_policy: Option<HistoryPolicyView>,
    pub history_policy_error: Option<String>,
    pub history_policy_loading: bool,
    /// The channel a History preview, policy and its confirmation are pinned to.
    pub history_target: Option<(String, String, String)>,
    pub last_receipt: Option<ReceiptResultView>,
    pub coord_form: Option<CoordForm>,
    /// The selected row in a coordination list (eligible, proposal, item).
    pub selection: usize,
    /// Selected work and duty IDs, plus `coordinator`, for a transfer.
    pub transfer_selection: std::collections::BTreeSet<String>,
    pub transfer_target: usize,
    /// Channels hidden by a local detach for this run only.
    /// By ID, and whether a snapshot has shown since that it is gone.
    pub hidden_channels: std::collections::BTreeMap<String, bool>,
    /// A previewed invitation waiting for the typed confirmation.
    pub pending_join: Option<(String, String)>,
    /// The channel a departure preview and its confirmation are pinned to.
    pub departure_target: Option<(String, String, String)>,
    /// The channel a coordination view (`Coordinator`, `Handover`, `Transfer`,
    /// `Departure`) is pinned to so background snapshot shifts never retarget
    /// reads or mutations to a sibling channel (WT39-01).
    pub coord_target: Option<(String, String, String)>,
    /// The channel the `Wake` view is pinned to so background snapshot shifts
    /// never silently retarget it to a sibling channel (WT40-001).
    pub wake_target: Option<(String, String, String)>,
    /// The exact transfer scope sent for a preview, reused for the apply.
    pub pending_transfer: Option<PendingTransfer>,
    /// The successor the latest departure preview was asked for.
    pub departure_successor: Option<String>,
    /// A follow-up action to submit once the current one finishes.
    pub pending_action: Option<OperatorAction>,
    /// Settings -> Updates local state, checked release and rollback preview.
    pub update_status: Option<UpdateStatusView>,
    pub update_check: Option<UpdateCheckView>,
    pub update_preview: Option<RollbackPreviewView>,
    pub update_error: Option<String>,
    pub update_loading: bool,
}

/// The local update state shown by Settings -> Updates (F-062). It is a
/// bounded, content-free view of `updates/state.json` and the journal counts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateStatusView {
    pub managed: bool,
    pub current_release: Option<String>,
    pub current_seq: Option<u64>,
    pub previous_release: Option<String>,
    pub pending_phase: Option<String>,
    pub last_outcome: Option<String>,
    pub rollback_available: bool,
    pub queued: i64,
    pub held: i64,
    pub schema_version: Option<i64>,
}

impl UpdateStatusView {
    fn from_value(value: &Value) -> Option<Self> {
        Some(Self {
            managed: value
                .get("managed")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            current_release: value
                .get("current_release")
                .and_then(Value::as_str)
                .map(|value| sanitize(value, 64)),
            current_seq: value.get("current_release_seq").and_then(Value::as_u64),
            previous_release: value
                .get("previous_version")
                .and_then(Value::as_str)
                .map(|value| sanitize(value, 64)),
            pending_phase: value
                .get("pending_phase")
                .and_then(Value::as_str)
                .map(|value| sanitize(value, 32)),
            last_outcome: value
                .get("last_outcome")
                .and_then(Value::as_str)
                .map(|value| sanitize(value, 32)),
            rollback_available: value
                .get("rollback_available")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            queued: value.get("queued").and_then(Value::as_i64).unwrap_or(0),
            held: value.get("held").and_then(Value::as_i64).unwrap_or(0),
            schema_version: value.get("schema_version").and_then(Value::as_i64),
        })
    }
}

/// The checked release shown only after an explicit `U` check (F-062).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateCheckView {
    pub available_version: String,
    pub available_seq: u64,
    pub target: String,
    pub current: bool,
    pub downgrade: bool,
    pub replay: bool,
    pub expires_at: String,
    pub notes: String,
}

impl UpdateCheckView {
    fn from_value(value: &Value) -> Option<Self> {
        Some(Self {
            available_version: value
                .get("available_version")
                .and_then(Value::as_str)
                .map(|value| sanitize(value, 64))
                .unwrap_or_default(),
            available_seq: value
                .get("available_release_seq")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            target: value
                .get("target")
                .and_then(Value::as_str)
                .map(|value| sanitize(value, 40))
                .unwrap_or_default(),
            current: value
                .get("current")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            downgrade: value
                .get("downgrade")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            replay: value
                .get("replay")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            expires_at: value
                .get("expires_at")
                .and_then(Value::as_str)
                .map(|value| sanitize(value, 32))
                .unwrap_or_default(),
            notes: value
                .get("notes")
                .and_then(Value::as_str)
                .map(|value| sanitize(value, 200))
                .unwrap_or_default(),
        })
    }
}

/// The rollback impact preview shown before the typed ROLLBACK phrase (F-062).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RollbackPreviewView {
    pub current_version: String,
    pub previous_version: String,
    pub schema_version: i64,
    pub queued: i64,
    pub held: i64,
    pub newer_writes: bool,
    pub finished: bool,
}

impl RollbackPreviewView {
    fn from_value(value: &Value) -> Option<Self> {
        Some(Self {
            current_version: value
                .get("current_version")
                .and_then(Value::as_str)
                .map(|value| sanitize(value, 64))
                .unwrap_or_default(),
            previous_version: value
                .get("previous_version")
                .and_then(Value::as_str)
                .map(|value| sanitize(value, 64))
                .unwrap_or_default(),
            schema_version: value
                .get("schema_version")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            queued: value.get("queued").and_then(Value::as_i64).unwrap_or(0),
            held: value.get("held").and_then(Value::as_i64).unwrap_or(0),
            newer_writes: value
                .get("newer_writes")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            finished: value["finished"].as_bool() == Some(true),
        })
    }
}

/// The exact items and target a transfer preview was run for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingTransfer {
    pub target_agent_id: String,
    pub work_ids: Vec<String>,
    pub duty_ids: Vec<String>,
    pub include_coordinator: bool,
}

impl PendingTransfer {
    /// What the preview of this transfer asks the service.
    fn body(&self) -> Value {
        json!({
            "action": "offer",
            "target_agent_id": self.target_agent_id,
            "work_ids": self.work_ids,
            "duty_ids": self.duty_ids,
            "include_coordinator": self.include_coordinator,
        })
    }
}

/// The latest transfer or leave receipt read through the reused receipt command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiptResultView {
    pub operation_id: String,
    pub kind: String,
    pub revision: Option<i64>,
    pub state: Option<String>,
}

impl ReceiptResultView {
    fn from_value(value: &Value) -> Option<Self> {
        let operation_id = value.get("operation_id")?.as_str()?.to_owned();
        let kind = sanitize(
            value
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("receipt"),
            16,
        );
        let result = value.get("result");
        Some(Self {
            operation_id,
            kind,
            revision: result
                .and_then(|result| result.get("revision"))
                .and_then(Value::as_i64),
            state: result
                .and_then(|result| result.get("state"))
                .and_then(Value::as_str)
                .map(|state| sanitize(state, 16)),
        })
    }
}

impl LiveState {
    pub fn apply(&mut self, snapshot: Snapshot) {
        let previous_thread = self.selected_thread.clone();
        let previous_wake_binding = if self.view == LiveView::Wake {
            self.pinned_wake_channel()
                .and_then(|channel| channel.wake.as_ref())
                .and_then(|block| block.bindings.get(self.selection))
                .map(|binding| binding.binding_id.clone())
        } else {
            None
        };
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
        // A channel that was detached or left can come back from outside.
        self.hidden_channels.retain(|id, gone| {
            let here = snapshot.channels.iter().any(|channel| {
                channel.id == *id
                    && !channel.detached
                    && !matches!(channel.observed.as_str(), "membership_revoked" | "purged")
            });
            *gone |= !here;
            !(here && *gone)
        });
        self.snapshot = Some(snapshot);
        self.resolve_selection();
        if self.view == LiveView::Wake {
            let bindings = self
                .pinned_wake_channel()
                .and_then(|channel| channel.wake.as_ref())
                .map(|block| block.bindings.as_slice())
                .unwrap_or(&[]);
            if let Some(id) = previous_wake_binding.as_deref()
                && let Some(position) = bindings.iter().position(|binding| binding.binding_id == id)
            {
                self.selection = position;
            } else {
                self.selection = self.selection.min(bindings.len().saturating_sub(1));
            }
        }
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

    pub fn action_started(&mut self, action: &OperatorAction) {
        self.action_pending |= action.changes_something();
        if action.changes_something() {
            // The last notice asked for the confirmation that was just given.
            self.set_action_notice("Sent · waiting for the result.", false, false);
            self.asked_from = Some((self.view, self.selected_channel.clone()));
        }
        self.update_running |= action.may_exchange_the_program();
    }

    /// One result came. A read that ends says nothing about a change that was
    /// sent after it, and only one change runs at a time.
    pub fn action_ended(&mut self, action: &OperatorAction) {
        self.action_pending &= !action.changes_something();
        self.update_running &= !action.may_exchange_the_program();
    }

    /// Leaving would stop an update half-way, with the service switched off.
    fn quit(&mut self) -> KeyAction {
        if self.update_running {
            self.set_action_notice(
                "The update is still running · wait for its result before you leave.",
                true,
                false,
            );
            return KeyAction::Continue;
        }
        KeyAction::Quit
    }

    pub fn mutation_block(&self) -> Option<&'static str> {
        if !self.connected {
            return Some("Reconnect with R before changing local state.");
        }
        if self.overflow_reason.is_some() {
            return Some("Snapshot overflow · refresh before changing local state.");
        }
        self.update_block()
    }

    pub fn is_too_small(width: u16, height: u16) -> bool {
        width < SUPPORTED_WIDTH || height < SUPPORTED_HEIGHT
    }

    fn size_block(&self) -> Option<&'static str> {
        self.too_small
            .then_some("Resize to 64×20+ before changing local state.")
    }

    /// Updating and rolling back work without the local service.
    fn update_block(&self) -> Option<&'static str> {
        self.size_block().or_else(|| self.settling_block())
    }

    fn settling_block(&self) -> Option<&'static str> {
        if self.action_pending || self.update_running {
            return Some("Another action is still running · wait for its result.");
        }
        if self.reconcile_required {
            return Some("Action outcome uncertain · refresh and verify before retrying.");
        }
        None
    }

    /// Why this action may not start now. Updating and rolling back work without
    /// the local service, and a rollback may be the way to get it running again,
    /// so they need only a visible question and no action that has not settled.
    /// `RollbackPreview` finishes an interrupted update via
    /// `recover_pending_locked`, so it carries the same settling gate (WT40-002).
    fn block_for(&self, action: &OperatorAction) -> Option<&'static str> {
        match action {
            OperatorAction::UpdateApply { .. }
            | OperatorAction::RollbackPreview
            | OperatorAction::RollbackApply => self.update_block(),
            action if action.is_mutation() => self.mutation_block(),
            _ => None,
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
        if !self.selected_channel.as_ref().is_some_and(|id| {
            snapshot
                .channels
                .iter()
                .any(|channel| &channel.id == id && !self.hidden_channels.contains_key(&channel.id))
        }) {
            self.selected_channel = snapshot
                .channels
                .iter()
                .find(|channel| !self.hidden_channels.contains_key(&channel.id))
                .map(|channel| channel.id.clone());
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

    fn thread_index(&self) -> Option<usize> {
        let channel = self.selected_channel()?;
        let id = self.selected_thread.as_ref()?;
        channel.threads.iter().position(|thread| &thread.id == id)
    }

    pub fn move_channel(&mut self, delta: isize) {
        let Some(snapshot) = &self.snapshot else {
            return;
        };
        let visible: Vec<&ChannelView> = snapshot
            .channels
            .iter()
            .filter(|channel| !self.hidden_channels.contains_key(&channel.id))
            .collect();
        if visible.is_empty() {
            self.selected_channel = None;
            return;
        }
        let current = visible
            .iter()
            .position(|channel| Some(&channel.id) == self.selected_channel.as_ref())
            .unwrap_or(0) as isize;
        let next = (current + delta).clamp(0, visible.len() as isize - 1) as usize;
        let id = visible[next].id.clone();
        if self.selected_channel.as_ref() == Some(&id) {
            return;
        }
        self.selected_thread = visible[next]
            .threads
            .first()
            .map(|thread| thread.id.clone());
        self.selected_channel = Some(id);
        self.message_scroll = 0;
        self.message_rows.set(0);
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
        // Two profiles may each have a channel with this name.
        let name = channel.name.clone();
        let profile = channel.profile.clone();
        if stop {
            KeyAction::Submit(OperatorAction::StopChannel { name, profile })
        } else {
            KeyAction::Submit(OperatorAction::StartChannel { name, profile })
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
        let profile = channel.profile.clone();
        self.form = Some(FormState::bind(channel_id, channel_name, profile));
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

    /// Whether somebody still waits for this read or preview. One that arrives
    /// after its view was closed, or was opened for another channel, must not be
    /// shown or ask for a confirmation there, and must not start what was called
    /// off.
    fn awaits(&self, action: &OperatorAction) -> bool {
        let is_target = |target: &Option<(String, String, String)>, name: &str, owner: &str| {
            target.as_ref().is_some_and(|(id, channel, profile)| {
                channel == name
                    && profile == owner
                    && (id.is_empty() || self.pinned_channel_error(id, channel).is_none())
            })
        };
        match action {
            OperatorAction::JoinPreview {
                profile,
                invitation,
            } => {
                self.view == LiveView::Join
                    && self
                        .pending_join
                        .as_ref()
                        .is_some_and(|(owner, secret)| owner == profile && secret == invitation)
            }
            OperatorAction::LifecyclePreview {
                channel, profile, ..
            } => {
                self.view == LiveView::Lifecycle
                    && is_target(&self.lifecycle_target, channel, profile)
            }
            // A local preview is requested by immutable channel ID; a server
            // preview is also rejected if the pinned channel was renamed or
            // disappeared before the response arrived (WT42-001).
            OperatorAction::HistoryPreview {
                channel,
                profile,
                scope,
            } => {
                self.view == LiveView::History
                    && self.history_scope == *scope
                    && self
                        .history_target
                        .as_ref()
                        .is_some_and(|(id, name, owner)| {
                            if scope == "local" {
                                id == channel && owner == profile
                            } else {
                                name == channel
                                    && owner == profile
                                    && self.pinned_channel_error(id, name).is_none()
                            }
                        })
            }
            OperatorAction::UpdateCheck | OperatorAction::RollbackPreview => {
                self.view == LiveView::Updates
            }
            OperatorAction::CoordinationRead { channel, profile } => {
                let target = self.pinned_coord_target().or_else(|| {
                    self.selected_remote()
                        .map(|(ch, pr)| (String::new(), ch, pr))
                });
                matches!(
                    self.view,
                    LiveView::Coordinator
                        | LiveView::Handover
                        | LiveView::Transfer
                        | LiveView::Departure
                ) && is_target(&target, channel, profile)
            }
            // Only the preview of what is asked for now, so the confirmation
            // cannot name one recipient and send to another.
            OperatorAction::TransitionPreview {
                channel,
                profile,
                body,
            } => {
                self.view == LiveView::Transfer
                    && self
                        .pending_transfer
                        .as_ref()
                        .is_some_and(|pending| pending.body() == *body)
                    && self.coord.as_ref().is_some_and(|coord| {
                        coord.channel == *channel
                            && coord.profile == *profile
                            && self
                                .pinned_channel_error(&coord.channel_id, &coord.channel)
                                .is_none()
                    })
                    && self
                        .pinned_coord_target()
                        .as_ref()
                        .is_none_or(|(id, name, owner)| {
                            name == channel
                                && owner == profile
                                && self.pinned_channel_error(id, name).is_none()
                        })
            }
            OperatorAction::LeavePreview {
                channel,
                profile,
                successor,
            } => {
                self.view == LiveView::Departure
                    && self.departure_successor == *successor
                    && is_target(&self.departure_target, channel, profile)
            }
            OperatorAction::LifecycleStatus { channel, profile } => {
                self.view == LiveView::Lifecycle
                    && is_target(&self.lifecycle_target, channel, profile)
            }
            OperatorAction::JobStatus { job_id, .. } => {
                self.view == LiveView::Lifecycle
                    && self
                        .lifecycle
                        .as_ref()
                        .and_then(|status| status.purge_job.as_ref())
                        .is_some_and(|job| job.job_id == *job_id)
            }
            // A local policy is read by the ID of its channel. A server read
            // is also rejected if the pinned channel was renamed or disappeared
            // before the response arrived (WT41-001).
            OperatorAction::HistoryPolicyStatus {
                channel,
                profile,
                scope,
            } => {
                self.view == LiveView::History
                    && self.history_scope == *scope
                    && self
                        .history_target
                        .as_ref()
                        .is_some_and(|(id, name, owner)| match profile {
                            Some(profile) => {
                                name == channel
                                    && owner == profile
                                    && self.pinned_channel_error(id, name).is_none()
                            }
                            None => id == channel,
                        })
            }
            OperatorAction::UpdateStatus => self.view == LiveView::Updates,
            OperatorAction::Receipt {
                channel,
                profile,
                operation_id,
            } => {
                self.view == LiveView::Handover
                    && is_target(&self.pinned_coord_target(), channel, profile)
                    && self
                        .pinned_coordination_block()
                        .and_then(|block| block.last_transition.as_ref())
                        .is_some_and(|(operation, _)| operation == operation_id)
            }
            _ => true,
        }
    }

    /// Whether the person is still where the change was sent from. Its result
    /// moves nothing on any other screen.
    fn is_where_asked(&self, action: &OperatorAction) -> bool {
        let Some((view, channel)) = &self.asked_from else {
            return true;
        };
        *view == self.view
            && match view {
                // Another invitation may be typed or looked up by now.
                LiveView::Join => self.coord_form.is_none() && self.pending_join.is_none(),
                LiveView::Updates => true,
                _ => *channel == self.selected_channel,
            }
            && match action {
                OperatorAction::HistoryPolicy { scope, .. } => *scope == self.history_scope,
                _ => true,
            }
    }

    fn pinned_channel_mismatch(&self, action: &OperatorAction, outcome: &ActionOutcome) -> bool {
        let Some(actual) = outcome.channel_id.as_deref() else {
            return false;
        };
        match action {
            OperatorAction::HistoryPreview { .. } | OperatorAction::HistoryPolicyStatus { .. } => {
                self.history_target
                    .as_ref()
                    .is_some_and(|(id, _, _)| id != actual)
            }
            OperatorAction::LifecycleStatus { .. } | OperatorAction::LifecyclePreview { .. } => {
                self.lifecycle_target
                    .as_ref()
                    .is_some_and(|(id, _, _)| id != actual)
            }
            OperatorAction::CoordinationRead { .. } | OperatorAction::Receipt { .. } => self
                .pinned_coord_target()
                .as_ref()
                .is_some_and(|(id, _, _)| id != actual),
            OperatorAction::TransitionPreview { .. } => {
                self.coord
                    .as_ref()
                    .is_some_and(|coord| coord.channel_id != actual)
                    || self
                        .pinned_coord_target()
                        .as_ref()
                        .is_some_and(|(id, _, _)| id != actual)
            }
            OperatorAction::LeavePreview { .. } => self
                .departure_target
                .as_ref()
                .is_some_and(|(id, _, _)| id != actual),
            _ => false,
        }
    }

    fn pinned_error_for_dropped_read(&self, action: &OperatorAction) -> Option<&'static str> {
        let check_target = |target: &Option<(String, String, String)>, name: &str, owner: &str| {
            target.as_ref().and_then(|(id, channel, profile)| {
                (channel == name && profile == owner && !id.is_empty())
                    .then(|| self.pinned_channel_error(id, channel))
                    .flatten()
            })
        };
        match action {
            OperatorAction::HistoryPreview {
                channel,
                profile,
                scope,
            } if self.view == LiveView::History
                && self.history_scope == *scope
                && scope == "server" =>
            {
                check_target(&self.history_target, channel, profile)
            }
            OperatorAction::HistoryPolicyStatus {
                channel,
                profile: Some(profile),
                scope,
            } if self.view == LiveView::History && self.history_scope == *scope => {
                check_target(&self.history_target, channel, profile)
            }
            OperatorAction::LifecycleStatus { channel, profile }
            | OperatorAction::LifecyclePreview {
                channel, profile, ..
            } if self.view == LiveView::Lifecycle => {
                check_target(&self.lifecycle_target, channel, profile)
            }
            OperatorAction::CoordinationRead { channel, profile }
                if matches!(
                    self.view,
                    LiveView::Coordinator
                        | LiveView::Handover
                        | LiveView::Transfer
                        | LiveView::Departure
                ) =>
            {
                check_target(&self.pinned_coord_target(), channel, profile)
            }
            OperatorAction::TransitionPreview {
                channel,
                profile,
                body,
            } if self.view == LiveView::Transfer
                && self
                    .pending_transfer
                    .as_ref()
                    .is_some_and(|pending| pending.body() == *body) =>
            {
                check_target(&self.pinned_coord_target(), channel, profile).or_else(|| {
                    self.coord.as_ref().and_then(|coord| {
                        (coord.channel == *channel && coord.profile == *profile)
                            .then(|| self.pinned_channel_error(&coord.channel_id, &coord.channel))
                            .flatten()
                    })
                })
            }
            OperatorAction::LeavePreview {
                channel,
                profile,
                successor,
            } if self.view == LiveView::Departure && self.departure_successor == *successor => {
                check_target(&self.departure_target, channel, profile)
            }
            _ => None,
        }
    }

    fn clear_pinned_read_flags(&mut self, action: &OperatorAction) {
        match action {
            OperatorAction::HistoryPreview { .. } => {
                self.history_loading = false;
                self.history_apply_after_preview = false;
                self.history_trim_after_preview = false;
                if matches!(
                    self.pending_action,
                    Some(OperatorAction::HistoryPolicyStatus { .. })
                ) {
                    self.pending_action = None;
                    self.history_policy_loading = false;
                }
            }
            OperatorAction::HistoryPolicyStatus { .. } => {
                self.history_policy_loading = false;
            }
            OperatorAction::LifecycleStatus { .. } | OperatorAction::LifecyclePreview { .. } => {
                self.lifecycle_loading = false;
            }
            OperatorAction::CoordinationRead { .. } | OperatorAction::LeavePreview { .. } => {
                self.coord_loading = false;
            }
            OperatorAction::TransitionPreview { .. } => {
                self.coord_loading = false;
                self.pending_transfer = None;
            }
            _ => {}
        }
    }

    pub fn apply_action(&mut self, action: &OperatorAction, outcome: ActionOutcome) {
        if !self.awaits(action) {
            if let Some(reason) = self.pinned_error_for_dropped_read(action) {
                self.clear_pinned_read_flags(action);
                if matches!(action, OperatorAction::HistoryPolicyStatus { .. }) {
                    self.policy_form_says(reason);
                }
                self.set_action_notice(reason, true, false);
                return;
            }
            self.action_uncertain &= self.change_told;
            return;
        }
        // Even before a snapshot refresh arrives, reject a daemon read/preview
        // response whose resolved channel_id does not match the pinned view
        // target so a concurrent sibling rename can never auto-apply local
        // eviction or populate a confirmation modal for the wrong channel
        // (WT42-001, WT44-001).
        if self.pinned_channel_mismatch(action, &outcome) {
            let reason = "The selected channel changed; close and reopen this view.";
            self.clear_pinned_read_flags(action);
            if matches!(action, OperatorAction::HistoryPolicyStatus { .. }) {
                self.policy_form_says(reason);
            }
            self.set_action_notice(reason, true, false);
            return;
        }
        // A read that ends right after a change does not hide what became of it.
        // The views show a failed read themselves, except for a receipt.
        if self.change_told && !action.changes_something() {
            if !outcome.ok && matches!(action, OperatorAction::Receipt { .. }) {
                let told = self.action_notice.take().unwrap_or_default();
                self.action_notice = Some(format!("{told} · {}", outcome.message));
            }
        } else {
            self.action_error = !outcome.ok;
            self.action_uncertain = outcome.uncertain;
            self.action_notice = Some(outcome.message.clone());
        }
        self.change_told |= action.changes_something();
        if let OperatorAction::HistoryTrim {
            channel_id,
            channel,
            profile,
            preview_id,
            confirm,
        } = action
        {
            let error = outcome.data.as_ref().filter(|_| !outcome.ok);
            let error = |pointer: &str| {
                error
                    .and_then(|error| error.pointer(pointer))
                    .and_then(Value::as_str)
            };
            self.trim_approval =
                (error("/code") == Some("approval_required")).then(|| TrimApproval {
                    channel_id: channel_id.clone(),
                    channel: channel.clone(),
                    profile: profile.clone(),
                    preview_id: preview_id.clone(),
                    phrase: confirm.clone(),
                    url: sanitize(error("/details/approval_url").unwrap_or_default(), 300),
                });
        }
        // The list of channels is right on every screen.
        let mut gone = None;
        if outcome.ok
            && let Some(channel_id) = outcome.channel_id.clone()
        {
            match action {
                OperatorAction::Join { .. } => {
                    self.hidden_channels.remove(&channel_id);
                }
                // Another agent of this person may still be there.
                OperatorAction::Leave { .. }
                    if outcome
                        .data
                        .as_ref()
                        .is_some_and(|data| data["still_member"] == true) => {}
                OperatorAction::Leave { .. } | OperatorAction::Detach { .. } => {
                    gone = Some(channel_id);
                }
                _ => {}
            }
        }
        let here = self.is_where_asked(action);
        if let Some(channel_id) = gone {
            self.hide_channel(channel_id);
        }
        if action.changes_something() && !here {
            if matches!(action, OperatorAction::HistoryPolicy { .. }) {
                self.history_policy_loading = false;
            }
            return;
        }
        // A view stays with the channel it was opened for.
        if let Some(channel_id) = outcome.channel_id.clone()
            && !self.hidden_channels.contains_key(&channel_id)
            && matches!(self.view, LiveView::Channels | LiveView::Join)
        {
            if self.selected_channel.as_deref() != Some(channel_id.as_str()) {
                self.selected_thread = None;
                self.message_scroll = 0;
                self.message_rows.set(0);
            }
            self.selected_channel = Some(channel_id);
        }
        match action {
            OperatorAction::CoordinationRead { .. } => {
                self.coord_loading = false;
                if outcome.ok {
                    match outcome.data.as_ref().and_then(CoordinationView::from_value) {
                        Some(coord) => {
                            // An older preview would hide the list. One that waits
                            // for its confirmation is still needed.
                            if self.coord_form.is_none() {
                                self.departure = None;
                            }
                            let marked = self.marked_id();
                            let target = self.transfer_target_id();
                            self.coord = Some(coord);
                            self.coord_error = None;
                            self.selection = self.position_of(marked.as_deref());
                            self.keep_transfer(target);
                            if self.view == LiveView::Handover {
                                self.schedule_receipt_read();
                            }
                        }
                        None => {
                            self.coord = None;
                            self.coord_error =
                                Some("The coordination read returned no usable data.".to_owned());
                        }
                    }
                } else {
                    self.coord = None;
                    self.coord_error = Some(outcome.message.clone());
                }
            }
            OperatorAction::TransitionPreview { .. } | OperatorAction::LeavePreview { .. } => {
                self.coord_loading = false;
                self.coord_error = None;
                if outcome.ok {
                    match outcome.data.as_ref().and_then(PreviewView::from_value) {
                        Some(preview) if self.view == LiveView::Departure => {
                            let proposal_id = preview.proposal_id.clone();
                            self.departure = Some(preview);
                            self.open_leave_confirm(proposal_id);
                        }
                        Some(preview) if self.view == LiveView::Transfer => {
                            self.preview = Some(preview);
                            self.open_transfer_confirm();
                        }
                        Some(_) => {}
                        None => {
                            self.coord_error =
                                Some("The preview returned no usable data.".to_owned());
                        }
                    }
                } else {
                    self.coord_error = Some(outcome.message.clone());
                }
            }
            OperatorAction::TransitionApply { .. }
            | OperatorAction::CoordinationGrant { .. }
            | OperatorAction::ProposalRespond { .. } => {
                if outcome.ok {
                    // What was offered is not part of the next offer.
                    if matches!(action, OperatorAction::TransitionApply { .. }) {
                        self.transfer_selection.clear();
                    }
                    self.preview = None;
                    self.pending_transfer = None;
                    self.schedule_coordination_read();
                }
            }
            OperatorAction::Receipt { .. } => {
                if outcome.ok
                    && let Some(receipt) = outcome
                        .data
                        .as_ref()
                        .and_then(ReceiptResultView::from_value)
                {
                    self.last_receipt = Some(receipt);
                }
            }
            OperatorAction::JoinPreview { .. } => {
                if outcome.ok {
                    match outcome.data.as_ref().and_then(JoinPreviewView::from_value) {
                        Some(preview) => {
                            self.join_preview = Some(preview);
                            self.open_join_confirm();
                        }
                        None => self.join_again("The invitation preview returned no usable data."),
                    }
                } else {
                    self.join_again(&outcome.message);
                }
            }
            OperatorAction::Join { .. } => {
                self.clear_join();
                if outcome.ok {
                    self.view = LiveView::Channels;
                    self.show_help = false;
                } else {
                    self.join_again(&outcome.message);
                }
            }
            OperatorAction::Leave { .. } if outcome.ok => {
                self.departure = None;
                self.coord_form = None;
                self.view = LiveView::Channels;
                self.show_help = false;
            }
            OperatorAction::LifecycleStatus { .. } => {
                self.lifecycle_loading = false;
                if outcome.ok {
                    match outcome
                        .data
                        .as_ref()
                        .and_then(LifecycleStatusView::from_value)
                    {
                        Some(status) => {
                            self.lifecycle = Some(status);
                            self.lifecycle_error = None;
                            self.schedule_job_read();
                        }
                        None => {
                            self.lifecycle = None;
                            self.lifecycle_error =
                                Some("The lifecycle read returned no usable data.".to_owned());
                        }
                    }
                } else {
                    self.lifecycle = None;
                    self.lifecycle_error = Some(outcome.message.clone());
                }
            }
            OperatorAction::LifecyclePreview { .. } => {
                self.view_scroll = 0;
                self.view_held = false;
                self.lifecycle_loading = false;
                if outcome.ok {
                    match outcome
                        .data
                        .as_ref()
                        .and_then(LifecyclePreviewView::from_value)
                    {
                        Some(preview) => {
                            self.lifecycle_preview = Some(preview.clone());
                            self.open_lifecycle_confirm(preview);
                        }
                        None => {
                            self.lifecycle_error =
                                Some("The lifecycle preview returned no usable data.".to_owned());
                        }
                    }
                } else {
                    self.lifecycle_error = Some(outcome.message.clone());
                }
            }
            OperatorAction::LifecycleAction { .. } => {
                if outcome.ok {
                    self.lifecycle_preview = None;
                    if let Some(status) = self.lifecycle.as_mut() {
                        if let Some(phase) = outcome.data.as_ref().and_then(|data| {
                            data.get("state")
                                .or_else(|| data.get("phase"))
                                .and_then(Value::as_str)
                        }) {
                            status.phase = sanitize(phase, 16);
                        }
                        if let Some(generation) = outcome
                            .data
                            .as_ref()
                            .and_then(|data| data.get("generation"))
                            .and_then(Value::as_i64)
                        {
                            status.generation = generation;
                        }
                    }
                    self.pending_action = self
                        .lifecycle_target
                        .as_ref()
                        .filter(|(channel_id, channel, _)| {
                            self.pinned_channel_error(channel_id, channel).is_none()
                        })
                        .map(|(_, channel, profile)| OperatorAction::LifecycleStatus {
                            channel: channel.clone(),
                            profile: profile.clone(),
                        });
                    self.lifecycle_loading = self.pending_action.is_some();
                }
            }
            OperatorAction::HistoryPreview { .. } => {
                self.view_scroll = 0;
                self.view_held = false;
                self.history_loading = false;
                if outcome.ok {
                    match outcome
                        .data
                        .as_ref()
                        .and_then(HistoryPreviewView::from_value)
                    {
                        Some(preview) => {
                            let apply =
                                self.history_apply_after_preview && preview.scope == "local";
                            let trim = self.history_trim_after_preview
                                && preview.scope == "server"
                                && !preview.empty
                                && preview.preview_id.is_some();
                            let preview_id = preview.preview_id.clone();
                            self.history = Some(preview);
                            self.history_apply_result = None;
                            self.history_error = None;
                            if apply {
                                self.history_apply_after_preview = false;
                                if let Some(preview_id) = preview_id {
                                    // It takes the place of a waiting policy read.
                                    self.history_policy_loading = false;
                                    self.pending_action =
                                        Some(OperatorAction::HistoryApply { preview_id });
                                }
                            } else if self.history_apply_after_preview {
                                // A server ticket can never satisfy a local
                                // apply; never leave the flag set for a later
                                // unrelated preview.
                                self.history_apply_after_preview = false;
                            }
                            self.history_trim_after_preview = false;
                            if trim {
                                self.open_history_trim_confirm();
                            }
                        }
                        None => {
                            self.history = None;
                            self.history_error =
                                Some("The retention preview returned no usable data.".to_owned());
                            self.history_apply_after_preview = false;
                            self.history_trim_after_preview = false;
                        }
                    }
                } else {
                    self.history = None;
                    self.history_error = Some(outcome.message.clone());
                    self.history_apply_after_preview = false;
                    self.history_trim_after_preview = false;
                }
            }
            OperatorAction::HistoryApply { .. } => {
                // Meanwhile the preview of the server may have been asked for. What
                // is shown and still read then belongs to that one.
                let local = self.history_scope == "local";
                self.history_loading &= !local;
                if outcome.ok {
                    match outcome.data.as_ref().and_then(HistoryApplyView::from_value) {
                        Some(applied) => {
                            if local && let Some(preview) = self.history.as_mut() {
                                preview.threads = applied.threads;
                                preview.messages = applied.messages;
                                preview.attachments = applied.attachments;
                                preview.bytes = applied.bytes;
                                preview.empty = applied.state == "empty";
                                preview.preview_id = None;
                                preview.expires_at = None;
                            }
                            self.history_apply_result = Some(applied);
                            if local {
                                self.history_error = None;
                            }
                            if local {
                                self.schedule_history_policy_read("local");
                            }
                        }
                        None => {
                            self.history_error =
                                Some("The local apply returned no usable data.".to_owned());
                        }
                    }
                } else if local {
                    self.history_error = Some(outcome.message.clone());
                }
            }
            OperatorAction::HistoryTrim { .. } => {
                self.history_loading = false;
                if outcome.ok {
                    if let Some(preview) = self.history.as_mut() {
                        preview.preview_id = None;
                        preview.expires_at = None;
                    }
                    if self.history_policy.is_some() {
                        let scope = self.history_scope.clone();
                        self.schedule_history_policy_read(&scope);
                    }
                } else {
                    self.history_error = Some(outcome.message.clone());
                }
            }
            OperatorAction::HistoryPolicy { scope, .. } => {
                self.history_policy_loading = false;
                if outcome.ok {
                    match outcome
                        .data
                        .as_ref()
                        .and_then(HistoryPolicyView::from_value)
                    {
                        Some(mut policy) => {
                            policy.scope = scope.clone();
                            self.history_policy = Some(policy);
                            self.history_policy_error = None;
                            self.schedule_history_policy_read(scope);
                        }
                        None => {
                            self.history_policy_error =
                                Some("The policy change returned no usable data.".to_owned());
                        }
                    }
                } else {
                    self.history_policy_error = Some(outcome.message.clone());
                }
            }
            OperatorAction::HistoryPolicyStatus { scope, .. } => {
                self.history_policy_loading = false;
                if outcome.ok {
                    match outcome
                        .data
                        .as_ref()
                        .and_then(HistoryPolicyView::from_value)
                    {
                        Some(mut policy) => {
                            policy.scope = scope.clone();
                            self.history_policy = Some(policy);
                            self.history_policy_error = None;
                            self.policy_form_says(
                                "The policy was read again · press Enter to go on.",
                            );
                        }
                        None => {
                            self.history_policy_error =
                                Some("The policy read returned no usable data.".to_owned());
                        }
                    }
                } else {
                    self.history_policy_error = Some(outcome.message.clone());
                    self.policy_form_says(&outcome.message);
                }
            }
            OperatorAction::HistoryCancel { .. } => {
                if outcome.ok {
                    if self.history_policy.is_some() {
                        let scope = self.history_scope.clone();
                        self.schedule_history_policy_read(&scope);
                    }
                } else {
                    self.history_policy_error = Some(outcome.message.clone());
                }
            }
            OperatorAction::JobStatus { .. } => {
                self.lifecycle_job_error = None;
                if outcome.ok {
                    match outcome.data.as_ref().and_then(JobStatusView::from_value) {
                        Some(job) => self.lifecycle_job = Some(job),
                        None => {
                            self.lifecycle_job_error =
                                Some("The job read returned no usable data.".to_owned());
                        }
                    }
                } else {
                    self.lifecycle_job_error = Some(outcome.message.clone());
                }
            }
            OperatorAction::UpdateStatus => {
                self.update_loading = false;
                if outcome.ok {
                    match outcome.data.as_ref().and_then(UpdateStatusView::from_value) {
                        Some(status) => {
                            self.update_status = Some(status);
                            self.update_error = None;
                        }
                        None => {
                            self.update_status = None;
                            self.update_error =
                                Some("The update read returned no usable data.".to_owned());
                        }
                    }
                } else {
                    self.update_status = None;
                    self.update_error = Some(outcome.message.clone());
                }
            }
            OperatorAction::UpdateCheck => {
                self.update_loading = false;
                if outcome.ok {
                    match outcome.data.as_ref().and_then(UpdateCheckView::from_value) {
                        Some(check) => {
                            self.update_check = Some(check.clone());
                            self.update_error = None;
                            if check.current {
                                self.set_action_notice(
                                    "This release is current; no update is needed.",
                                    false,
                                    false,
                                );
                            } else if check.replay {
                                self.set_action_notice(
                                    "The checked release repeats a recorded sequence.",
                                    true,
                                    false,
                                );
                            } else if check.downgrade {
                                self.set_action_notice(
                                    "The offered release is older. Press B to go back to the previous one.",
                                    true,
                                    false,
                                );
                            } else {
                                self.open_update_confirm();
                            }
                        }
                        None => {
                            self.update_check = None;
                            self.update_error =
                                Some("The update check returned no usable data.".to_owned());
                        }
                    }
                } else {
                    self.update_check = None;
                    self.update_error = Some(outcome.message.clone());
                }
            }
            OperatorAction::UpdateApply { .. } => {
                self.update_loading = false;
                if outcome.ok {
                    self.update_check = None;
                    self.pending_action = Some(OperatorAction::UpdateStatus);
                } else {
                    self.update_error = Some(outcome.message.clone());
                }
            }
            OperatorAction::RollbackPreview => {
                self.update_loading = false;
                if outcome.ok {
                    match outcome
                        .data
                        .as_ref()
                        .and_then(RollbackPreviewView::from_value)
                    {
                        Some(preview) => {
                            self.update_preview = Some(preview.clone());
                            self.update_error = None;
                            if preview.finished {
                                // Another one would go forward again.
                                self.update_preview = None;
                                self.pending_action = Some(OperatorAction::UpdateStatus);
                                self.set_action_notice(
                                    "The rollback that was cut off is finished now.",
                                    false,
                                    false,
                                );
                            } else if preview.newer_writes {
                                self.set_action_notice(
                                    "The journal has newer writes; rollback is refused.",
                                    true,
                                    false,
                                );
                            } else {
                                self.open_rollback_confirm();
                            }
                        }
                        None => {
                            self.update_preview = None;
                            self.update_error =
                                Some("The rollback preview returned no usable data.".to_owned());
                        }
                    }
                } else {
                    self.update_preview = None;
                    self.update_error = Some(outcome.message.clone());
                }
            }
            OperatorAction::RollbackApply => {
                self.update_loading = false;
                if outcome.ok {
                    self.update_preview = None;
                    self.pending_action = Some(OperatorAction::UpdateStatus);
                } else {
                    self.update_error = Some(outcome.message.clone());
                }
            }
            OperatorAction::Detach { .. } if outcome.ok => {
                self.coord_form = None;
                self.view = LiveView::Channels;
                self.show_help = false;
                self.lifecycle = None;
                self.lifecycle_preview = None;
                self.lifecycle_job = None;
                self.detach = None;
            }
            _ => {}
        }
    }

    /// Take a channel that is gone off the screen at once.
    fn hide_channel(&mut self, channel_id: String) {
        if self.selected_channel.as_deref() == Some(channel_id.as_str()) {
            self.selected_channel = None;
            self.selected_thread = None;
        }
        self.hidden_channels.insert(channel_id, false);
    }

    fn schedule_coordination_read(&mut self) {
        if let Some((channel_id, channel, profile)) = self.pinned_coord_target()
            && self.pinned_channel_error(&channel_id, &channel).is_none()
        {
            self.coord_loading = true;
            self.pending_action = Some(OperatorAction::CoordinationRead { channel, profile });
        }
    }

    fn schedule_receipt_read(&mut self) {
        let Some((channel_id, channel, profile)) = self.pinned_coord_target() else {
            return;
        };
        if self.pinned_channel_error(&channel_id, &channel).is_some() {
            return;
        }
        let Some((operation_id, _)) = self
            .pinned_coordination_block()
            .and_then(|block| block.last_transition.clone())
        else {
            return;
        };
        if self
            .last_receipt
            .as_ref()
            .is_some_and(|receipt| receipt.operation_id == operation_id)
        {
            return;
        }
        self.pending_action = Some(OperatorAction::Receipt {
            channel,
            profile,
            operation_id,
        });
    }

    fn schedule_history_policy_read(&mut self, scope: &str) {
        let Some((channel_id, channel, profile)) = self.history_target.clone() else {
            return;
        };
        if self.pinned_channel_error(&channel_id, &channel).is_some() {
            return;
        }
        self.history_policy_loading = true;
        self.pending_action = Some(OperatorAction::HistoryPolicyStatus {
            channel: if scope == "server" {
                channel
            } else {
                channel_id
            },
            profile: (scope == "server").then_some(profile),
            scope: scope.to_owned(),
        });
    }

    pub fn set_action_notice(&mut self, message: impl Into<String>, error: bool, uncertain: bool) {
        self.action_notice = Some(message.into());
        self.action_error = error;
        self.action_uncertain = uncertain;
    }

    /// The action did not start, so no result will come for it. Its view must
    /// not wait for one.
    fn action_refused(&mut self, action: &OperatorAction, reason: &str) {
        self.set_action_notice(reason, true, self.reconcile_required);
        match action {
            OperatorAction::CoordinationRead { .. }
            | OperatorAction::LeavePreview { .. }
            | OperatorAction::TransitionPreview { .. } => {
                self.coord_loading = false;
            }
            OperatorAction::LifecycleStatus { .. } | OperatorAction::LifecyclePreview { .. } => {
                self.lifecycle_loading = false;
            }
            OperatorAction::HistoryPreview { .. } => {
                self.history_loading = false;
                // Whoever asks for the next preview may only want to look.
                self.history_apply_after_preview = false;
                self.history_trim_after_preview = false;
                if matches!(
                    self.pending_action,
                    Some(OperatorAction::HistoryPolicyStatus { .. })
                ) {
                    self.pending_action = None;
                    self.history_policy_loading = false;
                }
            }
            OperatorAction::HistoryPolicyStatus { .. } => {
                self.history_policy_loading = false;
                self.policy_form_says(reason);
            }
            OperatorAction::UpdateStatus
            | OperatorAction::UpdateCheck
            | OperatorAction::UpdateApply { .. }
            | OperatorAction::RollbackPreview
            | OperatorAction::RollbackApply => self.update_loading = false,
            OperatorAction::JoinPreview { .. } | OperatorAction::Join { .. } => {
                self.join_again(reason);
            }
            _ => {}
        }
    }

    /// Tell something in the open policy form, if there is one.
    fn policy_form_says(&mut self, text: &str) {
        if let Some(form) = self.coord_form.as_mut()
            && matches!(form.kind, CoordFormKind::HistoryPolicy { .. })
        {
            form.error = text.to_owned();
        }
    }

    /// The pinned `(channel_id, channel_name, profile)` for coordination views
    /// (`Coordinator`, `Handover`, `Transfer`, `Departure`), falling back to
    /// `departure_target` or `self.coord` only when opened directly in tests
    /// (WT39-01).
    fn pinned_coord_target(&self) -> Option<(String, String, String)> {
        if let Some(target) = self.coord_target.clone() {
            return Some(target);
        }
        if self.view == LiveView::Departure
            && let Some(target) = self.departure_target.clone()
        {
            return Some(target);
        }
        self.coord.as_ref().map(|coord| {
            (
                coord.channel_id.clone(),
                coord.channel.clone(),
                coord.profile.clone(),
            )
        })
    }

    /// Look up the snapshot coordination block for the pinned coordination view
    /// channel rather than the mutable `selected_channel()` cursor (WT39-01,
    /// WT40-003).
    pub fn pinned_coordination_block(&self) -> Option<&CoordBlockView> {
        let (channel_id, _, _) = self.pinned_coord_target()?;
        self.snapshot
            .as_ref()?
            .channels
            .iter()
            .find(|channel| channel.id == channel_id)?
            .coordination
            .as_ref()
    }

    /// The snapshot channel pinned by `LiveView::Wake`, falling back to
    /// `selected_channel()` only when a test opens `LiveView::Wake` directly
    /// without going through `open_wake_view` (WT40-001).
    pub fn pinned_wake_channel(&self) -> Option<&ChannelView> {
        if let Some((channel_id, _, _)) = &self.wake_target {
            return self
                .snapshot
                .as_ref()?
                .channels
                .iter()
                .find(|channel| &channel.id == channel_id);
        }
        self.selected_channel()
    }

    /// True when the view's coordination read is missing or older than 30 s.
    /// The daemon invalidates its cache on a catch-up change and the server
    /// refuses a superseded preview, so the operator must re-read before acting.
    pub fn coord_is_stale(&self) -> bool {
        self.coord
            .as_ref()
            .is_none_or(|coord| coord.fetched_at.elapsed() > COORDINATION_STALE_AFTER)
    }

    /// The mutation gate for a coordination action: the snapshot gate plus a
    /// fresh, pinned coordination read for the opened channel (WT39-01).
    pub fn coord_mutation_block(&self) -> Option<&'static str> {
        if let Some(reason) = self.mutation_block() {
            return Some(reason);
        }
        if let Some((channel_id, channel, _)) = self.pinned_coord_target()
            && let Some(reason) = self.pinned_channel_error(&channel_id, &channel)
        {
            return Some(reason);
        }
        if self.coord_is_stale() {
            return Some("Coordination is stale · press R in the view to re-read before changing.");
        }
        if let Some(coord) = self.coord.as_ref()
            && let Some(reason) = self.pinned_channel_error(&coord.channel_id, &coord.channel)
        {
            return Some(reason);
        }
        None
    }

    /// True when the lifecycle read is missing or older than 30 s. The server
    /// refuses a superseded ticket and a restart leaves the screen unread, so a
    /// stale read blocks mutations until the operator re-reads.
    pub fn lifecycle_is_stale(&self) -> bool {
        self.lifecycle
            .as_ref()
            .is_none_or(|status| status.fetched_at.elapsed() > COORDINATION_STALE_AFTER)
    }

    /// The mutation gate for a lifecycle action: the snapshot gate plus a fresh
    /// lifecycle read. A stale read still allows reads and R.
    pub fn lifecycle_mutation_block(&self) -> Option<&'static str> {
        if let Some(reason) = self.mutation_block() {
            return Some(reason);
        }
        if self.lifecycle_is_stale() {
            return Some("Lifecycle is STALE · press R to re-read before changing.");
        }
        None
    }

    /// True when the History preview is missing or older than 30 s.
    pub fn history_preview_is_stale(&self) -> bool {
        self.history
            .as_ref()
            .is_none_or(|preview| preview.fetched_at.elapsed() > COORDINATION_STALE_AFTER)
    }

    /// True when the policy read for one scope is missing, belongs to another
    /// scope or is older than 30 s.
    pub fn history_policy_scope_is_stale(&self, scope: &str) -> bool {
        self.history_policy.as_ref().is_none_or(|policy| {
            policy.scope != scope || policy.fetched_at.elapsed() > COORDINATION_STALE_AFTER
        })
    }

    /// True when the policy read for the current scope is missing, belongs to
    /// another scope or is older than 30 s.
    pub fn history_policy_is_stale(&self) -> bool {
        self.history_policy_scope_is_stale(&self.history_scope)
    }

    /// True when either History read is missing or stale. A stale read still
    /// allows previews and R; it blocks the matching mutation.
    pub fn history_is_stale(&self) -> bool {
        self.history_preview_is_stale() || self.history_policy_is_stale()
    }

    /// A trim uses the server preview ticket, so only that read must be fresh.
    pub fn history_trim_mutation_block(&self) -> Option<&'static str> {
        if let Some(reason) = self.mutation_block() {
            return Some(reason);
        }
        if self.history_preview_is_stale() {
            return Some("Preview is STALE · press R to re-read before trimming.");
        }
        None
    }

    /// A policy change must be based on a fresh policy read for the current
    /// scope; otherwise a stale form could overwrite a newer grant.
    pub fn history_policy_mutation_block(&self) -> Option<&'static str> {
        if let Some(reason) = self.mutation_block() {
            return Some(reason);
        }
        if self.history_policy_is_stale() {
            return Some("Policy is STALE · press R to re-read before changing.");
        }
        None
    }

    /// A cancellation may use either fresh read for the job ID.
    pub fn history_cancel_mutation_block(&self) -> Option<&'static str> {
        if let Some(reason) = self.mutation_block() {
            return Some(reason);
        }
        if self.history_preview_is_stale() && self.history_policy_is_stale() {
            return Some("History is STALE · press R to re-read before cancelling.");
        }
        None
    }

    fn schedule_job_read(&mut self) {
        let Some((_, _, profile)) = self.lifecycle_target.clone() else {
            return;
        };
        let Some(job_id) = self
            .lifecycle
            .as_ref()
            .and_then(|status| status.purge_job.as_ref())
            .map(|job| job.job_id.clone())
        else {
            return;
        };
        self.pending_action = Some(OperatorAction::JobStatus { profile, job_id });
    }

    fn open_coord_form(&mut self, form: CoordForm) {
        // Surface any newly opened modal visibly above the full-screen Help
        // overlay so asynchronous preview arrivals never trap keyboard focus
        // behind Help (WT51-001).
        self.show_help = false;
        self.coord_form = Some(form);
    }

    fn open_lifecycle_confirm(&mut self, preview: LifecyclePreviewView) {
        let Some((channel_id, channel, profile)) = self.lifecycle_target.clone() else {
            return;
        };
        self.open_coord_form(CoordForm {
            kind: CoordFormKind::LifecycleConfirm {
                action: preview.action,
                ticket_id: preview.ticket_id,
                phrase: preview.phrase,
            },
            fields: vec![CoordField {
                label: "Type the exact phrase",
                value: String::new(),
                masked: false,
            }],
            focus: 0,
            channel_id,
            channel_name: channel,
            profile,
            error: String::new(),
        });
    }

    /// The selected channel and profile when it is a remote channel.
    fn selected_remote(&self) -> Option<(String, String)> {
        let channel = self.selected_channel()?;
        let profile = channel.profile.clone()?;
        channel.remote_channel_id.as_ref()?;
        Some((channel.name.clone(), profile))
    }

    fn open_view(&mut self, view: LiveView) -> KeyAction {
        self.show_help = false;
        self.view_scroll = 0;
        self.view_held = false;
        match view {
            LiveView::Join => {
                let Some(profile) = self
                    .selected_channel()
                    .and_then(|channel| channel.profile.clone())
                    .or_else(|| {
                        self.snapshot
                            .as_ref()
                            .and_then(|snapshot| snapshot.profiles.first())
                            .map(|profile| profile.name.clone())
                    })
                else {
                    self.set_action_notice(
                        "Sign in to a profile before joining a channel.",
                        true,
                        false,
                    );
                    return KeyAction::Continue;
                };
                self.view = LiveView::Join;
                self.coord_form = Some(CoordForm {
                    kind: CoordFormKind::Join,
                    fields: vec![
                        CoordField {
                            label: "Profile",
                            value: profile,
                            masked: false,
                        },
                        CoordField {
                            label: "Invitation",
                            value: String::new(),
                            masked: true,
                        },
                    ],
                    focus: 1,
                    channel_id: String::new(),
                    channel_name: String::new(),
                    profile: String::new(),
                    error: String::new(),
                });
                self.action_notice = None;
                KeyAction::Continue
            }
            LiveView::Detach => {
                let Some((channel, profile)) = self.selected_remote() else {
                    self.set_action_notice(
                        "Detach is available only on remote profile channels.",
                        true,
                        false,
                    );
                    return KeyAction::Continue;
                };
                let Some(selected) = self.selected_channel() else {
                    self.set_action_notice("Select a channel first.", true, false);
                    return KeyAction::Continue;
                };
                let detach = DetachView {
                    channel_id: selected.id.clone(),
                    channel,
                    profile,
                    queued: selected.queued,
                    uncertain: selected.uncertain,
                    held: selected.held,
                    spool_bytes: selected.spool_bytes,
                };
                self.view = LiveView::Detach;
                self.detach = Some(detach);
                self.coord_form = None;
                self.action_notice = None;
                KeyAction::Continue
            }
            LiveView::Lifecycle => {
                let Some((channel, profile)) = self.selected_remote() else {
                    self.set_action_notice(
                        "Lifecycle is available only on remote profile channels.",
                        true,
                        false,
                    );
                    return KeyAction::Continue;
                };
                let channel_id = self
                    .selected_channel()
                    .map(|selected| selected.id.clone())
                    .unwrap_or_default();
                self.view = LiveView::Lifecycle;
                self.lifecycle = None;
                self.lifecycle_preview = None;
                self.lifecycle_error = None;
                self.lifecycle_job = None;
                self.lifecycle_job_error = None;
                self.lifecycle_loading = true;
                self.lifecycle_target = Some((channel_id, channel.clone(), profile.clone()));
                self.coord_form = None;
                self.action_notice = None;
                KeyAction::Submit(OperatorAction::LifecycleStatus { channel, profile })
            }
            LiveView::History => {
                let Some((channel, profile)) = self.selected_remote() else {
                    self.set_action_notice(
                        "History is available only on remote profile channels.",
                        true,
                        false,
                    );
                    return KeyAction::Continue;
                };
                self.view = LiveView::History;
                self.history = None;
                self.history_error = None;
                self.history_loading = true;
                self.history_apply_result = None;
                self.history_apply_after_preview = false;
                self.history_trim_after_preview = false;
                self.history_policy = None;
                self.history_policy_error = None;
                self.history_policy_loading = false;
                self.history_scope = "local".to_owned();
                self.history_target = self
                    .selected_channel()
                    .map(|selected| (selected.id.clone(), channel.clone(), profile.clone()));
                // Read the local policy alongside the preview so G has a fresh
                // row and the screen shows the schedule without an extra R.
                let local_target = self
                    .history_target
                    .as_ref()
                    .map(|(channel_id, _, _)| channel_id.clone())
                    .unwrap_or_else(|| channel.clone());
                if let Some((channel_id, _, _)) = self.history_target.clone() {
                    self.history_policy_loading = true;
                    self.pending_action = Some(OperatorAction::HistoryPolicyStatus {
                        channel: channel_id,
                        profile: None,
                        scope: "local".to_owned(),
                    });
                }
                self.coord_form = None;
                self.action_notice = None;
                KeyAction::Submit(OperatorAction::HistoryPreview {
                    channel: local_target,
                    profile,
                    scope: "local".to_owned(),
                })
            }
            LiveView::Updates => {
                self.view = LiveView::Updates;
                self.update_status = None;
                self.update_check = None;
                self.update_preview = None;
                self.update_error = None;
                self.update_loading = true;
                self.coord_form = None;
                self.action_notice = None;
                // An explicit local read only; no release host is contacted.
                KeyAction::Submit(OperatorAction::UpdateStatus)
            }
            _ => {
                let Some((channel, profile)) = self.selected_remote() else {
                    self.set_action_notice(
                        "Coordination is available only on remote profile channels.",
                        true,
                        false,
                    );
                    return KeyAction::Continue;
                };
                self.view = view;
                self.coord = None;
                self.coord_error = None;
                self.preview = None;
                self.departure = None;
                self.last_receipt = None;
                self.selection = 0;
                self.transfer_selection.clear();
                self.transfer_target = 0;
                self.coord_loading = true;
                self.action_notice = None;
                let channel_id = self
                    .selected_channel()
                    .map(|channel| channel.id.clone())
                    .unwrap_or_default();
                let target = (channel_id, channel.clone(), profile.clone());
                self.coord_target = Some(target.clone());
                if view == LiveView::Departure {
                    self.departure_target = Some(target);
                }
                // Departure needs this too: it lists who can take over.
                KeyAction::Submit(OperatorAction::CoordinationRead { channel, profile })
            }
        }
    }

    fn handle_view_key(&mut self, code: KeyCode) -> KeyAction {
        // The field may be closed for a moment while an invitation is pasted.
        // Its letters are no commands.
        if self.view == LiveView::Join && matches!(code, KeyCode::Char(_)) {
            return KeyAction::Continue;
        }
        if code == KeyCode::Char('?') {
            self.show_help = true;
            return KeyAction::Continue;
        }
        match code {
            KeyCode::Char('q') | KeyCode::Char('Q') => self.quit(),
            KeyCode::Esc => {
                self.view = LiveView::Channels;
                self.show_help = false;
                self.coord_form = None;
                self.preview = None;
                self.departure = None;
                self.departure_target = None;
                self.coord_target = None;
                self.wake_target = None;
                self.pending_transfer = None;
                self.detach = None;
                self.coord = None;
                self.coord_error = None;
                self.coord_loading = false;
                self.lifecycle = None;
                self.lifecycle_preview = None;
                self.lifecycle_job = None;
                self.lifecycle_target = None;
                self.history = None;
                self.history_error = None;
                self.history_policy = None;
                self.history_policy_error = None;
                self.history_policy_loading = false;
                self.history_target = None;
                self.history_loading = false;
                self.history_apply_after_preview = false;
                self.history_trim_after_preview = false;
                self.lifecycle_loading = false;
                self.pending_action = None;
                self.clear_join();
                self.update_status = None;
                self.update_check = None;
                self.update_preview = None;
                self.update_error = None;
                self.update_loading = false;
                self.view_scroll = 0;
                self.view_held = false;
                // What is not settled yet stays on the screen.
                if self.action_pending {
                    self.set_action_notice("Closed · the last action goes on.", false, false);
                } else if !self.reconcile_required {
                    self.set_action_notice("Closed", false, false);
                }
                KeyAction::Continue
            }
            KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown
                if matches!(self.view, LiveView::Lifecycle | LiveView::History) =>
            {
                let rows = self.view_scroll.min(self.view_rows.get());
                self.view_scroll = match code {
                    KeyCode::Up => rows.saturating_sub(1),
                    KeyCode::PageUp => rows.saturating_sub(10),
                    KeyCode::Down => rows + 1,
                    _ => rows + 10,
                }
                .min(self.view_rows.get());
                KeyAction::Continue
            }
            KeyCode::PageUp | KeyCode::PageDown => {
                let at = if self.view_held {
                    self.view_scroll.min(self.view_rows.get())
                } else {
                    self.view_at.get()
                };
                self.view_scroll = if code == KeyCode::PageUp {
                    at.saturating_sub(10)
                } else {
                    (at + 10).min(self.view_rows.get())
                };
                self.view_held = true;
                KeyAction::Continue
            }
            KeyCode::Up => {
                self.view_held = false;
                self.selection = self.selection.saturating_sub(1);
                KeyAction::Continue
            }
            KeyCode::Down => {
                self.view_held = false;
                let len = self.view_list_len();
                if self.selection + 1 < len {
                    self.selection += 1;
                }
                KeyAction::Continue
            }
            KeyCode::Char('u') | KeyCode::Char('U') if self.view == LiveView::Updates => {
                if self.update_loading {
                    self.set_action_notice("An update read is still running.", true, false);
                    return KeyAction::Continue;
                }
                self.update_loading = true;
                self.update_error = None;
                self.update_check = None;
                KeyAction::Submit(OperatorAction::UpdateCheck)
            }
            KeyCode::Char('b') | KeyCode::Char('B') if self.view == LiveView::Updates => {
                if self.update_loading {
                    self.set_action_notice("An update read is still running.", true, false);
                    return KeyAction::Continue;
                }
                self.update_loading = true;
                self.update_error = None;
                self.update_preview = None;
                KeyAction::Submit(OperatorAction::RollbackPreview)
            }
            KeyCode::Char('r') | KeyCode::Char('R') if self.view == LiveView::Updates => {
                self.update_loading = true;
                self.update_error = None;
                self.update_check = None;
                self.update_preview = None;
                KeyAction::Submit(OperatorAction::UpdateStatus)
            }
            KeyCode::Char('r') | KeyCode::Char('R') => match self.view {
                LiveView::Wake | LiveView::Detach => KeyAction::Refresh,
                LiveView::Lifecycle => {
                    let Some((channel_id, channel, profile)) = self.lifecycle_target.clone() else {
                        return KeyAction::Continue;
                    };
                    if let Some(reason) = self.pinned_channel_error(&channel_id, &channel) {
                        self.set_action_notice(reason, true, false);
                        return KeyAction::Continue;
                    }
                    self.lifecycle_loading = true;
                    self.lifecycle_error = None;
                    KeyAction::Submit(OperatorAction::LifecycleStatus { channel, profile })
                }
                LiveView::History => {
                    let scope = self.history_scope.clone();
                    let Some((channel_id, channel, profile)) = self.history_target.clone() else {
                        return KeyAction::Continue;
                    };
                    if let Some(reason) = self.pinned_channel_error(&channel_id, &channel) {
                        self.set_action_notice(reason, true, false);
                        return KeyAction::Continue;
                    }
                    self.history_policy_loading = true;
                    self.pending_action = Some(OperatorAction::HistoryPolicyStatus {
                        channel: if scope == "server" {
                            channel
                        } else {
                            channel_id
                        },
                        profile: (scope == "server").then_some(profile),
                        scope: scope.clone(),
                    });
                    self.preview_history(&scope)
                }
                LiveView::Coordinator
                | LiveView::Handover
                | LiveView::Transfer
                | LiveView::Departure => {
                    let Some((channel_id, channel, profile)) = self.pinned_coord_target() else {
                        return KeyAction::Continue;
                    };
                    if let Some(reason) = self.pinned_channel_error(&channel_id, &channel) {
                        self.set_action_notice(reason, true, false);
                        return KeyAction::Continue;
                    }
                    self.coord_loading = true;
                    KeyAction::Submit(OperatorAction::CoordinationRead { channel, profile })
                }
                _ => KeyAction::Continue,
            },
            KeyCode::Char('d') | KeyCode::Char('D') if self.view == LiveView::Wake => {
                self.open_wake_disable_confirm()
            }
            KeyCode::Char(' ') if self.view == LiveView::Transfer => {
                self.toggle_transfer_item();
                KeyAction::Continue
            }
            KeyCode::Char('t') | KeyCode::Char('T') if self.view == LiveView::Transfer => {
                let targets = self.transfer_targets().len();
                if targets > 0 {
                    self.transfer_target = (self.transfer_target + 1) % targets;
                }
                KeyAction::Continue
            }
            KeyCode::Char('a') | KeyCode::Char('A') if self.view == LiveView::Lifecycle => {
                self.preview_lifecycle("archive")
            }
            KeyCode::Char('o') | KeyCode::Char('O') if self.view == LiveView::Lifecycle => {
                self.preview_lifecycle("restore")
            }
            KeyCode::Char('p') | KeyCode::Char('P') if self.view == LiveView::Lifecycle => {
                self.preview_lifecycle("purge")
            }
            KeyCode::Char('l') | KeyCode::Char('L') if self.view == LiveView::History => {
                self.preview_history("local")
            }
            KeyCode::Char('s') | KeyCode::Char('S') if self.view == LiveView::History => {
                self.preview_history("server")
            }
            KeyCode::Char('f') | KeyCode::Char('F') if self.view == LiveView::History => {
                // It removes text as soon as the preview is there, so it must
                // have been pressed where the view can be read and while the
                // pinned channel is still intact (WT42-001).
                if let Some(reason) = self.size_block() {
                    self.set_action_notice(reason, true, false);
                    return KeyAction::Continue;
                }
                if let Some((channel_id, channel, _)) = self.history_target.clone()
                    && let Some(reason) = self.pinned_channel_error(&channel_id, &channel)
                {
                    self.history_apply_after_preview = false;
                    self.set_action_notice(reason, true, false);
                    return KeyAction::Continue;
                }
                // Apply the local preview in flight, or start a fresh local
                // preview and apply it once it returns. A second local preview
                // would replace the first ticket and make it stale, and a
                // server ticket is never valid for the local apply.
                if self.history_loading {
                    if self.history_scope == "local" {
                        self.history_apply_after_preview = true;
                    } else {
                        self.set_action_notice(
                            "Wait for the server preview to finish · F applies local space.",
                            true,
                            false,
                        );
                    }
                    KeyAction::Continue
                } else {
                    let action = self.preview_history("local");
                    if matches!(action, KeyAction::Submit(_)) {
                        self.history_apply_after_preview = true;
                    }
                    action
                }
            }
            KeyCode::Char('t') | KeyCode::Char('T') if self.view == LiveView::History => {
                self.preview_history_trim()
            }
            KeyCode::Char('g') | KeyCode::Char('G') if self.view == LiveView::History => {
                self.open_history_policy_form()
            }
            KeyCode::Char('c') | KeyCode::Char('C') if self.view == LiveView::History => {
                self.cancel_history_job()
            }
            KeyCode::Enter => self.enter_view(),
            KeyCode::Char('a') | KeyCode::Char('A') if self.view == LiveView::Handover => {
                self.proposal_response("accept")
            }
            KeyCode::Char('d') | KeyCode::Char('D') if self.view == LiveView::Handover => {
                self.proposal_response("decline")
            }
            KeyCode::Char('c') | KeyCode::Char('C') if self.view == LiveView::Handover => {
                self.proposal_response("cancel")
            }
            KeyCode::Char('i') | KeyCode::Char('I') if self.view == LiveView::Handover => {
                let Some((channel_id, channel, profile)) = self.pinned_coord_target() else {
                    self.set_action_notice(
                        "No transfer or departure receipt to read yet.",
                        true,
                        false,
                    );
                    return KeyAction::Continue;
                };
                if let Some(reason) = self.pinned_channel_error(&channel_id, &channel) {
                    self.set_action_notice(reason, true, false);
                    return KeyAction::Continue;
                }
                let operation = self
                    .pinned_coordination_block()
                    .and_then(|block| block.last_transition.clone())
                    .map(|(operation_id, _)| operation_id);
                match operation {
                    Some(operation_id) => KeyAction::Submit(OperatorAction::Receipt {
                        channel,
                        profile,
                        operation_id,
                    }),
                    None => {
                        self.set_action_notice(
                            "No transfer or departure receipt to read yet.",
                            true,
                            false,
                        );
                        KeyAction::Continue
                    }
                }
            }
            KeyCode::Char('e') | KeyCode::Char('E') if self.view == LiveView::Coordinator => {
                self.role_request()
            }
            KeyCode::Char('x') | KeyCode::Char('X') if self.view == LiveView::Coordinator => {
                self.role_release()
            }
            KeyCode::Char('g') | KeyCode::Char('G') if self.view == LiveView::Coordinator => {
                self.open_grant_form()
            }
            _ => KeyAction::Continue,
        }
    }

    fn view_list_len(&self) -> usize {
        match self.view {
            LiveView::Coordinator => self.coord.as_ref().map_or(0, |coord| coord.eligible.len()),
            LiveView::Handover => self.coord.as_ref().map_or(0, |coord| coord.proposals.len()),
            LiveView::Transfer => self
                .coord
                .as_ref()
                .map_or(0, |coord| coord.assignments.len() + coord.duties.len() + 1),
            // The first line is "no successor".
            LiveView::Departure => self
                .coord
                .as_ref()
                .map_or(0, |_| self.transfer_targets().len() + 1),
            LiveView::Wake => self
                .pinned_wake_channel()
                .and_then(|channel| channel.wake.as_ref())
                .map_or(0, |block| block.bindings.len()),
            LiveView::Updates => 0,
            _ => 0,
        }
    }

    /// What the mark stands on in a list that a new reading replaces.
    fn marked_id(&self) -> Option<String> {
        match self.view {
            LiveView::Handover => self
                .coord
                .as_ref()?
                .proposals
                .get(self.selection)
                .map(|proposal| proposal.proposal_id.clone()),
            LiveView::Departure => self.selected_successor(),
            LiveView::Coordinator => self.marked_member(),
            LiveView::Transfer => self.transfer_items().get(self.selection).cloned(),
            _ => None,
        }
    }

    fn position_of(&self, id: Option<&str>) -> usize {
        let Some(id) = id else { return 0 };
        match self.view {
            LiveView::Handover => self
                .coord
                .iter()
                .flat_map(|coord| &coord.proposals)
                .position(|proposal| proposal.proposal_id == id)
                .unwrap_or(0),
            // The first line is "no successor".
            LiveView::Departure => self
                .transfer_targets()
                .iter()
                .position(|member| member.agent_id == id)
                .map_or(0, |index| index + 1),
            LiveView::Coordinator => self
                .coord
                .iter()
                .flat_map(|coord| &coord.eligible)
                .position(|member| member.agent_id == id)
                .unwrap_or(0),
            LiveView::Transfer => self
                .transfer_items()
                .iter()
                .position(|item| item == id)
                .unwrap_or(0),
            _ => 0,
        }
    }

    /// The marked line of the coordinator view. It may be the own agent.
    fn marked_member(&self) -> Option<String> {
        let member = self.coord.as_ref()?.eligible.get(self.selection)?;
        Some(member.agent_id.clone())
    }

    fn selected_successor(&self) -> Option<String> {
        // The departure list leaves out the agent that is leaving.
        if self.view == LiveView::Departure {
            return self
                .transfer_targets()
                .get(self.selection.checked_sub(1)?)
                .map(|member| member.agent_id.clone());
        }
        let coord = self.coord.as_ref()?;
        coord
            .eligible
            .get(self.selection)
            .filter(|member| !coord.is_self(&member.agent_id))
            .map(|member| member.agent_id.clone())
    }

    /// The name of an agent of the shown channel, or its ID.
    pub fn agent_label(&self, agent_id: &str) -> String {
        self.coord
            .as_ref()
            .and_then(|coord| {
                coord
                    .eligible
                    .iter()
                    .find(|member| member.agent_id == agent_id)
            })
            .map_or_else(
                || sanitize(agent_id, 40),
                |member| format!("@{}", member.agent_name),
            )
    }

    pub fn transfer_targets(&self) -> Vec<EligibleView> {
        let Some(coord) = self.coord.as_ref() else {
            return Vec::new();
        };
        coord
            .eligible
            .iter()
            .filter(|member| !coord.is_self(&member.agent_id))
            .cloned()
            .collect()
    }

    /// The lines of the transfer view: work, duties and the role itself.
    fn transfer_items(&self) -> Vec<String> {
        let Some(coord) = self.coord.as_ref() else {
            return Vec::new();
        };
        let work = coord.assignments.iter().map(|work| work.work_id.clone());
        let duties = coord.duties.iter().map(|duty| duty.duty_id.clone());
        work.chain(duties)
            .chain(["coordinator".to_owned()])
            .collect()
    }

    fn transfer_target_id(&self) -> Option<String> {
        let target = self
            .transfer_targets()
            .into_iter()
            .nth(self.transfer_target);
        target.map(|member| member.agent_id)
    }

    /// Reading again keeps what was chosen, except what is no longer there.
    fn keep_transfer(&mut self, target: Option<String>) {
        let items = self.transfer_items();
        let chosen = self.transfer_selection.len();
        self.transfer_selection.retain(|item| items.contains(item));
        let mut gone = chosen > self.transfer_selection.len();
        let place = target.map(|target| {
            let targets = self.transfer_targets();
            targets.iter().position(|member| member.agent_id == target)
        });
        self.transfer_target = place.flatten().unwrap_or(0);
        gone |= place == Some(None) && !self.transfer_selection.is_empty();
        // After a transfer that is what was asked for, and its answer stays.
        if gone && self.view == LiveView::Transfer && !self.change_told {
            self.action_notice = Some(
                "Something you chose is no longer there. Check the list and the target.".into(),
            );
        }
    }

    fn toggle_transfer_item(&mut self) {
        let key = self.transfer_items().get(self.selection).cloned();
        if let Some(key) = key
            && !self.transfer_selection.remove(&key)
        {
            self.transfer_selection.insert(key);
        }
    }

    fn enter_view(&mut self) -> KeyAction {
        match self.view {
            LiveView::Coordinator => KeyAction::Continue,
            LiveView::Handover => KeyAction::Continue,
            LiveView::Transfer => self.transfer_preview(),
            LiveView::Departure => self.preview_leave(),
            LiveView::Detach => self.open_detach_confirm(),
            LiveView::Lifecycle => self.open_lifecycle_confirm_from_preview(),
            LiveView::History => KeyAction::Continue,
            LiveView::Wake => KeyAction::Continue,
            LiveView::Updates => KeyAction::Continue,
            LiveView::Join | LiveView::Channels => KeyAction::Continue,
        }
    }

    fn preview_lifecycle(&mut self, action: &str) -> KeyAction {
        if let Some(reason) = self.lifecycle_mutation_block() {
            self.set_action_notice(reason, true, self.reconcile_required);
            return KeyAction::Continue;
        }
        let Some(status) = self.lifecycle.as_ref() else {
            self.set_action_notice("Read the lifecycle with R first.", true, false);
            return KeyAction::Continue;
        };
        let phase = status.phase.as_str();
        let allowed = match action {
            "archive" => phase == "open",
            "restore" | "purge" => phase == "archived",
            _ => false,
        };
        if !allowed {
            self.set_action_notice(
                match action {
                    "archive" => "Archive needs an open channel.",
                    "restore" => "Restore needs an archived channel.",
                    "purge" => "Purge needs an archived channel after its restore deadline.",
                    _ => "That lifecycle action is not available.",
                },
                true,
                false,
            );
            return KeyAction::Continue;
        }
        let Some((channel_id, channel, profile)) = self.lifecycle_target.clone() else {
            return KeyAction::Continue;
        };
        if let Some(reason) = self.pinned_channel_error(&channel_id, &channel) {
            self.set_action_notice(reason, true, false);
            return KeyAction::Continue;
        }
        self.lifecycle_loading = true;
        self.lifecycle_error = None;
        KeyAction::Submit(OperatorAction::LifecyclePreview {
            channel,
            profile,
            action: action.to_owned(),
        })
    }

    fn preview_history(&mut self, scope: &str) -> KeyAction {
        if !matches!(scope, "local" | "server") {
            return KeyAction::Continue;
        }
        let Some((channel_id, channel, profile)) = self.history_target.clone() else {
            self.history_apply_after_preview = false;
            self.history_trim_after_preview = false;
            self.set_action_notice(
                "History is available only on remote profile channels.",
                true,
                false,
            );
            return KeyAction::Continue;
        };
        if let Some(reason) = self.pinned_channel_error(&channel_id, &channel) {
            self.history_apply_after_preview = false;
            self.history_trim_after_preview = false;
            self.set_action_notice(reason, true, false);
            return KeyAction::Continue;
        }
        self.history_scope = scope.to_owned();
        self.history_loading = true;
        self.history_error = None;
        // A scope switch must not leave the other scope's policy on screen or
        // prefill the policy form with the wrong row. Read it after the
        // preview; F and T replace this pending action with their apply step
        // and re-read the policy when that step settles.
        let target_channel = if scope == "server" {
            channel.clone()
        } else {
            channel_id.clone()
        };
        if self.history_policy_is_stale() {
            self.history_policy_loading = true;
            self.pending_action = Some(OperatorAction::HistoryPolicyStatus {
                channel: target_channel.clone(),
                profile: (scope == "server").then_some(profile.clone()),
                scope: scope.to_owned(),
            });
        }
        KeyAction::Submit(OperatorAction::HistoryPreview {
            channel: target_channel,
            profile,
            scope: scope.to_owned(),
        })
    }

    /// The trim of the open channel that only waits for its approval.
    pub fn waiting_trim(&self) -> Option<&TrimApproval> {
        let (channel_id, channel, profile) = self.history_target.as_ref()?;
        self.trim_approval.as_ref().filter(|trim| {
            trim.channel_id == *channel_id && trim.channel == *channel && trim.profile == *profile
        })
    }

    fn preview_history_trim(&mut self) -> KeyAction {
        if let Some(trim) = self.waiting_trim().cloned() {
            return self.open_trim_form(trim.preview_id, trim.phrase);
        }
        if self.history.is_some()
            && let Some(reason) = self.history_trim_mutation_block()
        {
            self.set_action_notice(reason, true, false);
            return KeyAction::Continue;
        }
        let Some(preview) = self.history.clone() else {
            self.history_trim_after_preview = true;
            return self.preview_history("server");
        };
        if preview.scope != "server" {
            self.history_trim_after_preview = true;
            return self.preview_history("server");
        }
        if preview.empty {
            self.set_action_notice(
                "No eligible server thread · no trim ticket was minted.",
                false,
                false,
            );
            return KeyAction::Continue;
        }
        let Some(preview_id) = preview.preview_id.clone() else {
            self.set_action_notice(
                "The server preview expired · preview again with S.",
                true,
                false,
            );
            return KeyAction::Continue;
        };
        let _ = preview_id;
        self.open_history_trim_confirm()
    }

    fn open_history_trim_confirm(&mut self) -> KeyAction {
        let Some(preview) = self.history.as_ref() else {
            self.set_action_notice("Preview server history with S first.", true, false);
            return KeyAction::Continue;
        };
        let Some(preview_id) = preview.preview_id.clone() else {
            self.set_action_notice(
                "The server preview expired · preview again with S.",
                true,
                false,
            );
            return KeyAction::Continue;
        };
        let phrase = preview.phrase.clone().unwrap_or_else(|| "TRIM".to_owned());
        self.open_trim_form(preview_id, phrase)
    }

    fn open_trim_form(&mut self, preview_id: String, phrase: String) -> KeyAction {
        let Some((channel_id, channel, profile)) = self.history_target.clone() else {
            return KeyAction::Continue;
        };
        self.open_coord_form(CoordForm {
            kind: CoordFormKind::HistoryTrimConfirm {
                preview_id,
                phrase: phrase.clone(),
            },
            fields: vec![CoordField {
                label: "Trim phrase",
                value: String::new(),
                masked: false,
            }],
            focus: 0,
            channel_id,
            channel_name: channel,
            profile,
            error: String::new(),
        });
        self.set_action_notice(
            format!("Type {phrase} exactly to trim server history."),
            false,
            false,
        );
        KeyAction::Continue
    }

    fn open_history_policy_form(&mut self) -> KeyAction {
        if let Some(reason) = self.history_policy_mutation_block() {
            self.set_action_notice(reason, true, false);
            return KeyAction::Continue;
        }
        let Some((channel_id, channel, profile)) = self.history_target.clone() else {
            self.set_action_notice(
                "Open History on a remote profile channel first.",
                true,
                false,
            );
            return KeyAction::Continue;
        };
        let policy = self
            .history_policy
            .as_ref()
            .filter(|policy| policy.scope == self.history_scope);
        let basis = policy.map(HistoryPolicyView::terms);
        let scope = self.history_scope.clone();
        let active = policy.is_some_and(|policy| {
            policy.enabled
                && policy.revoked_at.is_none()
                && (policy.granted_at.is_some() || policy.next_due_at.is_some())
        });
        let paused = policy.is_some_and(|policy| policy.pause_reason.is_some());
        let (enabled, older, interval, threads) = match policy {
            Some(policy) => (
                policy.enabled,
                crate::retention::age_text(policy.older_than_seconds.max(86_400)),
                match policy.interval_seconds {
                    86_400 => "daily".to_owned(),
                    604_800 => "weekly".to_owned(),
                    0 => "off".to_owned(),
                    other => crate::retention::age_text(other),
                },
                policy.max_batch_threads.max(1).to_string(),
            ),
            None => (
                false,
                "90d".to_owned(),
                "weekly".to_owned(),
                "100".to_owned(),
            ),
        };
        // An active server grant keeps its expiry unless the operator fills in
        // a new number; a blank field means "keep" for an update. A paused
        // policy is re-granted, so it needs a fresh expiry default.
        let expires = if scope == "server" && active && !paused {
            String::new()
        } else {
            "30".to_owned()
        };
        let server_channel = policy
            .and_then(|policy| policy.channel.clone())
            .unwrap_or_else(|| channel.clone());
        let server_channel_id = self
            .snapshot
            .iter()
            .flat_map(|snapshot| &snapshot.channels)
            .find(|known| known.id == channel_id)
            .and_then(|known| known.remote_channel_id.clone())
            .unwrap_or_default();
        self.coord_form = Some(CoordForm {
            kind: CoordFormKind::HistoryPolicy {
                server_channel,
                server_channel_id,
                basis,
            },
            fields: vec![
                CoordField {
                    label: "Scope (S or L chooses it before G)",
                    value: scope,
                    masked: false,
                },
                CoordField {
                    label: "Enabled (yes/no)",
                    value: if enabled { "yes" } else { "no" }.to_owned(),
                    masked: false,
                },
                CoordField {
                    label: "Older than (e.g. 90d)",
                    value: older,
                    masked: false,
                },
                CoordField {
                    label: "Interval (daily/weekly/off)",
                    value: interval,
                    masked: false,
                },
                CoordField {
                    label: "Max batch threads",
                    value: threads,
                    masked: false,
                },
                CoordField {
                    label: "Expires in days (server)",
                    value: expires,
                    masked: false,
                },
                CoordField {
                    label: "Policy phrase (server)",
                    value: String::new(),
                    masked: false,
                },
            ],
            focus: 1,
            channel_id,
            channel_name: channel,
            profile,
            error: String::new(),
        });
        KeyAction::Continue
    }

    fn cancel_history_job(&mut self) -> KeyAction {
        if let Some(reason) = self.history_cancel_mutation_block() {
            self.set_action_notice(reason, true, false);
            return KeyAction::Continue;
        }
        let job_id = self
            .history_policy
            .as_ref()
            .and_then(|policy| policy.last_job_id.clone())
            .or_else(|| {
                self.history
                    .as_ref()
                    .and_then(|preview| preview.last_job_id.clone())
            });
        let Some(job_id) = job_id else {
            self.set_action_notice(
                "No trim job to cancel · the last run has no active job.",
                false,
                false,
            );
            return KeyAction::Continue;
        };
        let Some((_, _, profile)) = self.history_target.clone() else {
            return KeyAction::Continue;
        };
        KeyAction::Submit(OperatorAction::HistoryCancel { profile, job_id })
    }

    fn open_lifecycle_confirm_from_preview(&mut self) -> KeyAction {
        let Some(preview) = self.lifecycle_preview.clone() else {
            self.set_action_notice("Run a lifecycle preview first.", true, false);
            return KeyAction::Continue;
        };
        if let Some(reason) = self.lifecycle_mutation_block() {
            self.set_action_notice(reason, true, self.reconcile_required);
            return KeyAction::Continue;
        }
        self.open_lifecycle_confirm(preview);
        KeyAction::Continue
    }

    fn role_request(&mut self) -> KeyAction {
        if let Some(reason) = self.coord_mutation_block() {
            self.set_action_notice(reason, true, self.reconcile_required);
            return KeyAction::Continue;
        }
        let Some(coord) = self.coord.as_ref() else {
            return KeyAction::Continue;
        };
        if !coord.can_request {
            self.set_action_notice(
                "A request is not available: the role is held or the channel requires an admin grant.",
                true,
                false,
            );
            return KeyAction::Continue;
        }
        KeyAction::Submit(OperatorAction::TransitionApply {
            channel: coord.channel.clone(),
            profile: coord.profile.clone(),
            body: json!({"action": "request"}),
        })
    }

    fn role_release(&mut self) -> KeyAction {
        if let Some(reason) = self.coord_mutation_block() {
            self.set_action_notice(reason, true, self.reconcile_required);
            return KeyAction::Continue;
        }
        let Some(coord) = self.coord.as_ref() else {
            return KeyAction::Continue;
        };
        if !coord.can_release {
            self.set_action_notice("Only the current holder can release the role.", true, false);
            return KeyAction::Continue;
        }
        KeyAction::Submit(OperatorAction::TransitionApply {
            channel: coord.channel.clone(),
            profile: coord.profile.clone(),
            body: json!({"action": "release"}),
        })
    }

    fn open_grant_form(&mut self) -> KeyAction {
        if let Some(reason) = self.coord_mutation_block() {
            self.set_action_notice(reason, true, self.reconcile_required);
            return KeyAction::Continue;
        }
        let Some(coord) = self.coord.as_ref() else {
            return KeyAction::Continue;
        };
        if !coord.can_grant {
            self.set_action_notice("Only a channel admin can grant a vacant role.", true, false);
            return KeyAction::Continue;
        }
        let target = self.marked_member().unwrap_or_default();
        self.coord_form = Some(CoordForm {
            kind: CoordFormKind::Grant,
            fields: vec![CoordField {
                label: "Target agent",
                value: target,
                masked: false,
            }],
            focus: 0,
            channel_id: coord.channel_id.clone(),
            channel_name: coord.channel.clone(),
            profile: coord.profile.clone(),
            error: String::new(),
        });
        KeyAction::Continue
    }

    fn transfer_preview(&mut self) -> KeyAction {
        if let Some(reason) = self.coord_mutation_block() {
            self.set_action_notice(reason, true, self.reconcile_required);
            return KeyAction::Continue;
        }
        let Some(coord) = self.coord.as_ref() else {
            return KeyAction::Continue;
        };
        let targets = self.transfer_targets();
        let Some(target) = targets.get(self.transfer_target) else {
            self.set_action_notice(
                "Another eligible member is needed before offering a transfer.",
                true,
                false,
            );
            return KeyAction::Continue;
        };
        let work_ids: Vec<String> = coord
            .assignments
            .iter()
            .filter(|assignment| self.transfer_selection.contains(&assignment.work_id))
            .map(|assignment| assignment.work_id.clone())
            .collect();
        let duty_ids: Vec<String> = coord
            .duties
            .iter()
            .filter(|duty| self.transfer_selection.contains(&duty.duty_id))
            .map(|duty| duty.duty_id.clone())
            .collect();
        let include_coordinator = self.transfer_selection.contains("coordinator");
        if work_ids.is_empty() && duty_ids.is_empty() && !include_coordinator {
            self.set_action_notice(
                "Select at least one work item, duty or the role.",
                true,
                false,
            );
            return KeyAction::Continue;
        }
        let pending = PendingTransfer {
            target_agent_id: target.agent_id.clone(),
            work_ids,
            duty_ids,
            include_coordinator,
        };
        let action = OperatorAction::TransitionPreview {
            channel: coord.channel.clone(),
            profile: coord.profile.clone(),
            body: pending.body(),
        };
        self.pending_transfer = Some(pending);
        self.coord_loading = true;
        KeyAction::Submit(action)
    }

    fn proposal_response(&mut self, action: &str) -> KeyAction {
        if let Some(reason) = self.coord_mutation_block() {
            self.set_action_notice(reason, true, self.reconcile_required);
            return KeyAction::Continue;
        }
        let Some(coord) = self.coord.as_ref() else {
            return KeyAction::Continue;
        };
        let Some(proposal) = coord.proposals.get(self.selection) else {
            self.set_action_notice("Select a proposal first.", true, false);
            return KeyAction::Continue;
        };
        // Whoever made a proposal can withdraw it, which only the server knows.
        if action == "accept" && !coord.can_accept {
            self.set_action_notice(
                "This proposal does not wait for this operator's agent.",
                true,
                false,
            );
            return KeyAction::Continue;
        }
        let label = match action {
            "accept" => "Type ACCEPT",
            "decline" => "Type DECLINE",
            _ => "Type CANCEL",
        };
        self.coord_form = Some(CoordForm {
            kind: CoordFormKind::ProposalConfirm {
                proposal: proposal.clone(),
                action: action.to_owned(),
            },
            fields: vec![CoordField {
                label,
                value: String::new(),
                masked: false,
            }],
            focus: 0,
            channel_id: coord.channel_id.clone(),
            channel_name: coord.channel.clone(),
            profile: coord.profile.clone(),
            error: String::new(),
        });
        KeyAction::Continue
    }

    fn preview_leave(&mut self) -> KeyAction {
        let Some((channel_id, channel, profile)) = self.departure_scope() else {
            return KeyAction::Continue;
        };
        if let Some(reason) = self.pinned_channel_error(&channel_id, &channel) {
            self.set_action_notice(reason, true, false);
            return KeyAction::Continue;
        }
        if self.departure_target.is_none() {
            self.departure_target = Some((channel_id, channel.clone(), profile.clone()));
        }
        let successor = self.selected_successor();
        self.departure_successor = successor.clone();
        self.coord_loading = true;
        KeyAction::Submit(OperatorAction::LeavePreview {
            channel,
            profile,
            successor,
        })
    }

    fn departure_scope(&self) -> Option<(String, String, String)> {
        if let Some(target) = self.departure_target.clone() {
            return Some(target);
        }
        self.pinned_coord_target()
    }

    fn open_leave_confirm(&mut self, proposal_id: Option<String>) {
        let Some(preview) = self.departure.as_ref() else {
            return;
        };
        let Some((channel_id, channel, profile)) = self.departure_target.clone() else {
            return;
        };
        let proposal_id = proposal_id.or_else(|| preview.proposal_id.clone());
        self.open_coord_form(CoordForm {
            kind: CoordFormKind::LeaveConfirm { proposal_id },
            fields: vec![CoordField {
                label: "Type LEAVE",
                value: String::new(),
                masked: false,
            }],
            focus: 0,
            channel_id,
            channel_name: channel,
            profile,
            error: String::new(),
        });
    }

    fn open_transfer_confirm(&mut self) {
        let Some(preview) = self.preview.as_ref() else {
            return;
        };
        let Some(pending) = self.pending_transfer.clone() else {
            return;
        };
        // Nobody could accept it, and a message cannot be added afterwards.
        if preview
            .warnings
            .iter()
            .any(|warning| warning == "handover_missing")
        {
            self.preview = None;
            self.pending_transfer = None;
            self.set_action_notice(
                "Not offered: work and duties need a handover message. Ask the agent that holds them to write one and make the offer.",
                true,
                false,
            );
            return;
        }
        self.open_coord_form(CoordForm {
            kind: CoordFormKind::TransferConfirm {
                target_agent_id: pending.target_agent_id,
                work_ids: pending.work_ids,
                duty_ids: pending.duty_ids,
                include_coordinator: pending.include_coordinator,
            },
            fields: vec![CoordField {
                label: "Type TRANSFER",
                value: String::new(),
                masked: false,
            }],
            focus: 0,
            channel_id: self
                .coord
                .as_ref()
                .map(|coord| coord.channel_id.clone())
                .unwrap_or_default(),
            channel_name: self
                .coord
                .as_ref()
                .map(|coord| coord.channel.clone())
                .unwrap_or_default(),
            profile: self
                .coord
                .as_ref()
                .map(|coord| coord.profile.clone())
                .unwrap_or_default(),
            error: String::new(),
        });
    }

    /// Drop the invitation and its preview. The invitation secret is held only
    /// while the J flow is in progress; every non-success exit clears it.
    fn clear_join(&mut self) {
        self.pending_join = None;
        self.join_preview = None;
    }

    /// An invitation did not work. The next one needs a field to go into, or its
    /// letters would be taken for commands.
    fn join_again(&mut self, reason: &str) {
        let told = (
            self.action_notice.clone(),
            self.action_error,
            self.action_uncertain,
        );
        self.clear_join();
        if self.view != LiveView::Join {
            return;
        }
        let _ = self.open_view(LiveView::Join);
        (self.action_notice, self.action_error, self.action_uncertain) = told;
        if let Some(form) = self.coord_form.as_mut() {
            form.error = reason.to_owned();
        }
    }

    fn open_join_confirm(&mut self) {
        if self.join_preview.is_none() {
            return;
        }
        let profile = self
            .pending_join
            .as_ref()
            .map(|(p, _)| p.clone())
            .unwrap_or_default();
        self.open_coord_form(CoordForm {
            kind: CoordFormKind::JoinConfirm,
            fields: vec![CoordField {
                label: "Type JOIN",
                value: String::new(),
                masked: false,
            }],
            focus: 0,
            channel_id: String::new(),
            channel_name: String::new(),
            profile,
            error: String::new(),
        });
    }

    fn open_wake_view(&mut self) -> KeyAction {
        let Some(channel) = self.selected_channel() else {
            self.set_action_notice("Select a channel first.", true, false);
            return KeyAction::Continue;
        };
        let available = channel
            .wake
            .as_ref()
            .is_some_and(|block| !block.bindings.is_empty());
        self.wake_target = Some((
            channel.id.clone(),
            channel.name.clone(),
            channel.profile.clone().unwrap_or_default(),
        ));
        self.view = LiveView::Wake;
        self.show_help = false;
        self.selection = 0;
        self.view_scroll = 0;
        self.view_held = false;
        self.action_notice = None;
        if !available {
            self.set_action_notice(
                "No wake block in this snapshot · press R to re-read.",
                false,
                false,
            );
        }
        KeyAction::Continue
    }

    fn open_wake_disable_confirm(&mut self) -> KeyAction {
        if let Some((channel_id, channel_name, _)) = self.wake_target.clone()
            && let Some(reason) = self.pinned_channel_error(&channel_id, &channel_name)
        {
            self.set_action_notice(reason, true, false);
            return KeyAction::Continue;
        }
        let Some(channel) = self.pinned_wake_channel() else {
            return KeyAction::Continue;
        };
        let Some(binding) = channel
            .wake
            .as_ref()
            .and_then(|block| block.bindings.get(self.selection))
        else {
            self.set_action_notice(
                "Select a binding first · press R to re-read the wake block.",
                true,
                false,
            );
            return KeyAction::Continue;
        };
        if !binding.enabled {
            self.set_action_notice("This binding is already local-only.", false, false);
            return KeyAction::Continue;
        }
        let (channel_id, channel_name, profile) = self.wake_target.clone().unwrap_or_else(|| {
            (
                channel.id.clone(),
                channel.name.clone(),
                channel.profile.clone().unwrap_or_default(),
            )
        });
        self.coord_form = Some(CoordForm {
            kind: CoordFormKind::WakeDisableConfirm {
                binding_id: binding.binding_id.clone(),
            },
            fields: vec![CoordField {
                label: "Type DISABLE",
                value: String::new(),
                masked: false,
            }],
            focus: 0,
            channel_id,
            channel_name,
            profile,
            error: String::new(),
        });
        KeyAction::Continue
    }

    fn open_detach_confirm(&mut self) -> KeyAction {
        let Some(detach) = self.detach.as_ref() else {
            return KeyAction::Continue;
        };
        self.coord_form = Some(CoordForm {
            kind: CoordFormKind::DetachConfirm,
            fields: vec![CoordField {
                label: "Type DETACH",
                value: String::new(),
                masked: false,
            }],
            focus: 0,
            channel_id: detach.channel_id.clone(),
            channel_name: detach.channel.clone(),
            profile: detach.profile.clone(),
            error: String::new(),
        });
        KeyAction::Continue
    }

    fn handle_coord_form_key(&mut self, mut form: CoordForm, code: KeyCode) -> KeyAction {
        match code {
            KeyCode::Esc => {
                if matches!(form.kind, CoordFormKind::Join | CoordFormKind::JoinConfirm) {
                    self.clear_join();
                    self.view = LiveView::Channels;
                }
                if matches!(form.kind, CoordFormKind::LeaveConfirm { .. }) {
                    self.departure = None;
                }
                self.coord_form = None;
                self.set_action_notice("Cancelled · no changes", false, false);
                KeyAction::Continue
            }
            KeyCode::Tab | KeyCode::BackTab => {
                form.step(code == KeyCode::BackTab);
                form.error.clear();
                self.coord_form = Some(form);
                KeyAction::Continue
            }
            KeyCode::Backspace | KeyCode::Char(_)
                if form.focus == 0 && matches!(form.kind, CoordFormKind::HistoryPolicy { .. }) =>
            {
                form.error =
                    "To change the scope press Esc, S for the server or L for this computer, then G."
                        .to_owned();
                self.coord_form = Some(form);
                KeyAction::Continue
            }
            KeyCode::Backspace => {
                form.active_mut().pop();
                form.error.clear();
                self.coord_form = Some(form);
                KeyAction::Continue
            }
            KeyCode::Char(character) if !character.is_control() => {
                if form.fields[form.focus].value.chars().count() < MAX_FORM_FIELD {
                    form.active_mut().push(character);
                }
                form.error.clear();
                self.coord_form = Some(form);
                KeyAction::Continue
            }
            KeyCode::Enter => self.submit_coord_form(form),
            _ => {
                self.coord_form = Some(form);
                KeyAction::Continue
            }
        }
    }

    /// The channel a confirmation was opened for is pinned by immutable ID.
    /// A refresh may reorder rows, rename a channel or remove it, but the form
    /// still submits that ID; a renamed or vanished target is refused here
    /// before any IPC command is sent, so a reordered list cannot retarget it.
    fn pinned_channel_error(&self, channel_id: &str, channel_name: &str) -> Option<&'static str> {
        if channel_id.is_empty() {
            return Some("The selected channel changed · reopen the view.");
        }
        let Some(snapshot) = self.snapshot.as_ref() else {
            return Some("The snapshot is unavailable · refresh before confirming.");
        };
        match snapshot
            .channels
            .iter()
            .find(|channel| channel.id == channel_id)
        {
            None => Some("The selected channel is no longer available · reopen the view."),
            Some(channel) if channel.name != channel_name => {
                // A confirmation opened from a server-returned coordination
                // block may carry the server's channel name while the local
                // binding uses a different local name. Allow that only when
                // `coord_target` does not prove the local channel itself was
                // renamed since the view opened (WT39-01).
                let local_renamed = self
                    .coord_target
                    .as_ref()
                    .is_some_and(|(id, local, _)| id == channel_id && channel.name != *local);
                let same_coord = !local_renamed
                    && self.coord.as_ref().is_some_and(|coord| {
                        coord.channel_id == channel_id && coord.channel == channel_name
                    });
                if same_coord {
                    None
                } else {
                    Some("Channel identity changed · reopen the view.")
                }
            }
            Some(_) => None,
        }
    }

    fn submit_coord_form(&mut self, mut form: CoordForm) -> KeyAction {
        if !form.channel_id.is_empty()
            && let Some(reason) = self.pinned_channel_error(&form.channel_id, &form.channel_name)
        {
            form.error = reason.to_owned();
            self.coord_form = Some(form);
            return KeyAction::Continue;
        }
        let phrase = form.phrase();
        if let Some(phrase) = phrase
            && form.fields.last().map(|field| field.value.trim()) != Some(phrase.as_str())
        {
            form.error = format!("Type {phrase} exactly to confirm.");
            self.coord_form = Some(form);
            return KeyAction::Continue;
        }
        match &form.kind {
            CoordFormKind::Join => {
                let profile = form.fields[0].value.trim().to_owned();
                let invitation = form.fields[1].value.clone();
                if profile.is_empty() || invitation.is_empty() {
                    form.error = "Both fields are required.".to_owned();
                    self.coord_form = Some(form);
                    return KeyAction::Continue;
                }
                self.coord_form = None;
                self.pending_join = Some((profile.clone(), invitation.clone()));
                KeyAction::Submit(OperatorAction::JoinPreview {
                    profile,
                    invitation,
                })
            }
            CoordFormKind::Grant => {
                if let Some(reason) = self.coord_mutation_block() {
                    form.error = reason.to_owned();
                    self.coord_form = Some(form);
                    return KeyAction::Continue;
                }
                let target = form.fields[0].value.trim().to_owned();
                if Uuid::parse_str(&target).is_err() {
                    form.error = "A target agent UUID is required.".to_owned();
                    self.coord_form = Some(form);
                    return KeyAction::Continue;
                }
                self.coord_form = None;
                KeyAction::Submit(OperatorAction::CoordinationGrant {
                    channel: form.channel_name.clone(),
                    profile: form.profile.clone(),
                    target_agent_id: target,
                })
            }
            CoordFormKind::TransferConfirm {
                target_agent_id,
                work_ids,
                duty_ids,
                include_coordinator,
            } => {
                if let Some(reason) = self.coord_mutation_block() {
                    form.error = reason.to_owned();
                    self.coord_form = Some(form);
                    return KeyAction::Continue;
                }
                let Some(preview) = self.preview.clone() else {
                    form.error = "The preview expired; run the preview again.".to_owned();
                    self.coord_form = Some(form);
                    return KeyAction::Continue;
                };
                self.coord_form = None;
                self.preview = None;
                let _ = (target_agent_id, work_ids, duty_ids, include_coordinator);
                KeyAction::Submit(OperatorAction::TransitionApply {
                    channel: form.channel_name.clone(),
                    profile: form.profile.clone(),
                    body: json!({
                        "preview_id": preview.preview_id,
                        "action": preview.action,
                    }),
                })
            }
            CoordFormKind::ProposalConfirm { proposal, action } => {
                if let Some(reason) = self.coord_mutation_block() {
                    form.error = reason.to_owned();
                    self.coord_form = Some(form);
                    return KeyAction::Continue;
                }
                self.coord_form = None;
                KeyAction::Submit(OperatorAction::ProposalRespond {
                    channel: form.channel_name.clone(),
                    profile: form.profile.clone(),
                    proposal_id: proposal.proposal_id.clone(),
                    action: action.clone(),
                })
            }
            CoordFormKind::LeaveConfirm { proposal_id } => {
                if let Some(reason) = self.coord_mutation_block() {
                    form.error = reason.to_owned();
                    self.coord_form = Some(form);
                    return KeyAction::Continue;
                }
                let Some(preview) = self.departure.clone() else {
                    form.error = "The departure preview expired; preview again.".to_owned();
                    self.coord_form = Some(form);
                    return KeyAction::Continue;
                };
                self.coord_form = None;
                self.departure = None;
                KeyAction::Submit(OperatorAction::Leave {
                    channel: form.channel_name.clone(),
                    profile: form.profile.clone(),
                    preview_id: preview.preview_id,
                    proposal_id: proposal_id.clone().or(preview.proposal_id),
                })
            }
            CoordFormKind::JoinConfirm => {
                if let Some(reason) = self.mutation_block() {
                    form.error = reason.to_owned();
                    self.coord_form = Some(form);
                    return KeyAction::Continue;
                }
                let Some((profile, invitation)) = self.pending_join.take() else {
                    form.error = "The invitation preview expired; preview again.".to_owned();
                    self.coord_form = Some(form);
                    return KeyAction::Continue;
                };
                self.coord_form = None;
                KeyAction::Submit(OperatorAction::Join {
                    profile,
                    invitation,
                })
            }
            CoordFormKind::DetachConfirm => {
                if let Some(reason) = self.mutation_block() {
                    form.error = reason.to_owned();
                    self.coord_form = Some(form);
                    return KeyAction::Continue;
                }
                let channel = form.channel_name.clone();
                let profile = if form.profile.is_empty() {
                    self.selected_channel()
                        .and_then(|c| c.profile.clone())
                        .unwrap_or_default()
                } else {
                    form.profile.clone()
                };
                if profile.is_empty() {
                    form.error = "The channel has no profile.".to_owned();
                    self.coord_form = Some(form);
                    return KeyAction::Continue;
                }
                self.coord_form = None;
                KeyAction::Submit(OperatorAction::Detach { channel, profile })
            }
            CoordFormKind::HistoryTrimConfirm { preview_id, phrase } => {
                // The approval keeps its preview valid, and the server checks
                // whether the channel changed since.
                let approved = self
                    .waiting_trim()
                    .is_some_and(|trim| trim.preview_id == *preview_id);
                let current = self
                    .history
                    .as_ref()
                    .and_then(|preview| preview.preview_id.as_ref())
                    == Some(preview_id);
                let refused = if approved {
                    self.mutation_block()
                } else if !current {
                    Some("The server preview changed; preview again with S.")
                } else {
                    self.history_trim_mutation_block()
                };
                if let Some(reason) = refused {
                    form.error = reason.to_owned();
                    self.coord_form = Some(form);
                    return KeyAction::Continue;
                }
                self.coord_form = None;
                KeyAction::Submit(OperatorAction::HistoryTrim {
                    channel_id: form.channel_id.clone(),
                    channel: form.channel_name.clone(),
                    profile: form.profile.clone(),
                    preview_id: preview_id.clone(),
                    confirm: phrase.clone(),
                })
            }
            CoordFormKind::HistoryPolicy { basis, .. } => {
                let kept_interval = basis.as_ref().map(|terms| terms.limits[1]);
                if let Some(reason) = self.mutation_block() {
                    form.error = reason.to_owned();
                    self.coord_form = Some(form);
                    return KeyAction::Continue;
                }
                let scope = form.fields[0].value.clone();
                if self.history_policy_scope_is_stale(&scope) {
                    // Filling in the form may take longer than a read is valid.
                    form.error = "Reading the policy again before it is changed…".to_owned();
                    let read = OperatorAction::HistoryPolicyStatus {
                        channel: if scope == "server" {
                            form.channel_name.clone()
                        } else {
                            form.channel_id.clone()
                        },
                        profile: (scope == "server").then(|| form.profile.clone()),
                        scope,
                    };
                    self.coord_form = Some(form);
                    if self.history_policy_loading {
                        return KeyAction::Continue;
                    }
                    self.history_policy_loading = true;
                    return KeyAction::Submit(read);
                }
                let now = self.history_policy.as_ref().map(HistoryPolicyView::terms);
                if *basis != now {
                    if let CoordFormKind::HistoryPolicy { basis, .. } = &mut form.kind {
                        *basis = now;
                    }
                    form.fields[6].value.clear();
                    form.error = "Somebody changed the policy meanwhile · check every field, then confirm again.".to_owned();
                    self.coord_form = Some(form);
                    return KeyAction::Continue;
                }
                let enabled_text = form.fields[1].value.trim().to_lowercase();
                let enabled = match enabled_text.as_str() {
                    "yes" | "true" | "on" => true,
                    "no" | "false" | "off" => false,
                    _ => {
                        form.error = "Enabled must be yes or no.".to_owned();
                        self.coord_form = Some(form);
                        return KeyAction::Continue;
                    }
                };
                let Some(older_than_seconds) =
                    crate::retention::parse_age_seconds(form.fields[2].value.trim())
                else {
                    form.error = "Older than must be a bounded age such as 90d.".to_owned();
                    self.coord_form = Some(form);
                    return KeyAction::Continue;
                };
                let whole = older_than_seconds % 86_400 == 0;
                if older_than_seconds < 86_400 || (scope == "server" && !whole) {
                    form.error = if scope == "server" {
                        "Older than must be a whole number of days.".to_owned()
                    } else {
                        "Older than must be at least one day.".to_owned()
                    };
                    self.coord_form = Some(form);
                    return KeyAction::Continue;
                }
                let interval = form.fields[3].value.trim().to_lowercase();
                let interval_seconds = match interval.as_str() {
                    "daily" => Some(86_400),
                    "weekly" => Some(604_800),
                    "off" => None,
                    // Set elsewhere, and kept as it is.
                    other
                        if kept_interval
                            .is_some_and(|kept| other == crate::retention::age_text(kept)) =>
                    {
                        kept_interval.and_then(|kept| u64::try_from(kept).ok())
                    }
                    _ => {
                        form.error = "Interval must be daily, weekly or off.".to_owned();
                        self.coord_form = Some(form);
                        return KeyAction::Continue;
                    }
                };
                let Some(max_batch_threads) = form.fields[4]
                    .value
                    .trim()
                    .parse::<i64>()
                    .ok()
                    .filter(|value| *value > 0)
                else {
                    form.error = "Max batch must be a positive thread count.".to_owned();
                    self.coord_form = Some(form);
                    return KeyAction::Continue;
                };
                let enabled = enabled && interval != "off";
                let active = scope == "server"
                    && self
                        .history_policy
                        .as_ref()
                        .filter(|policy| policy.scope == self.history_scope)
                        .is_some_and(|policy| {
                            policy.enabled
                                && policy.revoked_at.is_none()
                                && (policy.granted_at.is_some() || policy.next_due_at.is_some())
                        });
                let paused = scope == "server"
                    && self
                        .history_policy
                        .as_ref()
                        .filter(|policy| policy.scope == self.history_scope)
                        .is_some_and(|policy| policy.pause_reason.is_some());
                let mut expires_in_seconds = None;
                if scope == "server" {
                    if !enabled && !active {
                        form.error = "No active server policy to revoke · enable one to grant it."
                            .to_owned();
                        self.coord_form = Some(form);
                        return KeyAction::Continue;
                    }
                    let expected = form
                        .history_policy_phrase()
                        .unwrap_or_else(|| "POLICY".to_owned());
                    if form.fields[6].value.trim() != expected {
                        form.error = format!("Type {expected} exactly to confirm.");
                        self.coord_form = Some(form);
                        return KeyAction::Continue;
                    }
                    if enabled && !form.fields[5].value.trim().is_empty() {
                        let Some(days) = form.fields[5]
                            .value
                            .trim()
                            .parse::<i64>()
                            .ok()
                            .filter(|value| *value > 0)
                        else {
                            form.error =
                                "Expires in days must be a positive number or blank.".to_owned();
                            self.coord_form = Some(form);
                            return KeyAction::Continue;
                        };
                        expires_in_seconds = days.checked_mul(86_400);
                        if expires_in_seconds.is_none() {
                            form.error = "Expires in days is too large.".to_owned();
                            self.coord_form = Some(form);
                            return KeyAction::Continue;
                        }
                    }
                }
                let action = if enabled {
                    if active && !paused {
                        HistoryPolicyAction::Update
                    } else {
                        HistoryPolicyAction::Grant
                    }
                } else {
                    HistoryPolicyAction::Revoke
                };
                let confirm = form.fields[6].value.trim().to_owned();
                self.coord_form = None;
                KeyAction::Submit(OperatorAction::HistoryPolicy {
                    // Another channel here may have the same name.
                    channel: if scope == "server" {
                        form.channel_name.clone()
                    } else {
                        form.channel_id.clone()
                    },
                    profile: (scope == "server").then_some(form.profile.clone()),
                    scope,
                    action,
                    enabled,
                    older_than_seconds: Some(older_than_seconds),
                    interval_seconds,
                    max_batch_threads: Some(max_batch_threads),
                    max_batch_bytes: None,
                    expires_in_seconds,
                    confirm: (!confirm.is_empty()).then_some(confirm),
                })
            }
            CoordFormKind::UpdateConfirm => {
                if self.view != LiveView::Updates {
                    form.error = "Open Settings -> Updates with `,` first.".to_owned();
                    self.coord_form = Some(form);
                    return KeyAction::Continue;
                }
                let Some(check) = self.update_check.as_ref() else {
                    form.error = "The update check expired; press U again.".to_owned();
                    self.coord_form = Some(form);
                    return KeyAction::Continue;
                };
                if check.current {
                    form.error = "This release is already current.".to_owned();
                    self.coord_form = Some(form);
                    return KeyAction::Continue;
                }
                if let Some(reason) = self.update_block() {
                    form.error = reason.to_owned();
                    self.coord_form = Some(form);
                    return KeyAction::Continue;
                }
                let version = check.available_version.clone();
                self.coord_form = None;
                self.update_loading = true;
                KeyAction::Submit(OperatorAction::UpdateApply { version })
            }
            CoordFormKind::RollbackConfirm => {
                if self.view != LiveView::Updates {
                    form.error = "Open Settings -> Updates with `,` first.".to_owned();
                    self.coord_form = Some(form);
                    return KeyAction::Continue;
                }
                if self
                    .update_preview
                    .as_ref()
                    .is_some_and(|preview| preview.newer_writes)
                {
                    form.error =
                        "The journal has newer writes; rollback would lose them.".to_owned();
                    self.coord_form = Some(form);
                    return KeyAction::Continue;
                }
                if let Some(reason) = self.update_block() {
                    form.error = reason.to_owned();
                    self.coord_form = Some(form);
                    return KeyAction::Continue;
                }
                self.coord_form = None;
                self.update_loading = true;
                KeyAction::Submit(OperatorAction::RollbackApply)
            }
            CoordFormKind::WakeDisableConfirm { binding_id } => {
                if let Some(reason) = self.mutation_block() {
                    form.error = reason.to_owned();
                    self.coord_form = Some(form);
                    return KeyAction::Continue;
                }
                self.coord_form = None;
                KeyAction::Submit(OperatorAction::WakeDisable {
                    binding_id: binding_id.clone(),
                })
            }
            CoordFormKind::LifecycleConfirm {
                action,
                ticket_id,
                phrase,
            } => {
                if let Some(reason) = self.lifecycle_mutation_block() {
                    form.error = reason.to_owned();
                    self.coord_form = Some(form);
                    return KeyAction::Continue;
                }
                if form.fields.last().map(|field| field.value.trim()) != Some(phrase.as_str()) {
                    form.error = format!("Type {phrase} exactly to confirm.");
                    self.coord_form = Some(form);
                    return KeyAction::Continue;
                }
                let Some(preview) = self.lifecycle_preview.as_ref() else {
                    form.error = "The preview expired; run the preview again.".to_owned();
                    self.coord_form = Some(form);
                    return KeyAction::Continue;
                };
                if &preview.ticket_id != ticket_id {
                    form.error = "The preview changed; run the preview again.".to_owned();
                    self.coord_form = Some(form);
                    return KeyAction::Continue;
                }
                self.coord_form = None;
                KeyAction::Submit(OperatorAction::LifecycleAction {
                    channel: form.channel_name.clone(),
                    profile: form.profile.clone(),
                    action: action.clone(),
                    ticket: ticket_id.clone(),
                    confirm: phrase.clone(),
                })
            }
        }
    }

    fn open_update_confirm(&mut self) {
        self.open_coord_form(CoordForm {
            kind: CoordFormKind::UpdateConfirm,
            fields: vec![CoordField {
                label: "Type UPDATE",
                value: String::new(),
                masked: false,
            }],
            focus: 0,
            channel_id: String::new(),
            channel_name: String::new(),
            profile: String::new(),
            error: String::new(),
        });
    }

    fn open_rollback_confirm(&mut self) {
        self.open_coord_form(CoordForm {
            kind: CoordFormKind::RollbackConfirm,
            fields: vec![CoordField {
                label: "Type ROLLBACK",
                value: String::new(),
                masked: false,
            }],
            focus: 0,
            channel_id: String::new(),
            channel_name: String::new(),
            profile: String::new(),
            error: String::new(),
        });
    }

    pub fn handle_key(&mut self, code: KeyCode) -> KeyAction {
        self.change_told = false;
        // Match `draw_live`'s early return below 64x20: none of the overlays,
        // forms, or views are visible, so only `Q` (detach) and `R` (refresh)
        // stay active while hidden modals and views ignore input (WT52-001).
        if self.too_small {
            return match code {
                KeyCode::Char('q' | 'Q') => self.quit(),
                KeyCode::Char('r' | 'R') => KeyAction::Refresh,
                _ => KeyAction::Continue,
            };
        }
        // Match `draw_live`'s visual z-order: `draw_help` paints `Clear` over
        // `draw_form` and `draw_coord_form`, so an open Help overlay must
        // always own `?` and `Esc` before any modal behind it (WT51-001).
        if self.show_help {
            if matches!(code, KeyCode::Esc | KeyCode::Char('?')) {
                self.show_help = false;
            }
            return KeyAction::Continue;
        }
        if let Some(form) = self.form.take() {
            return self.handle_form_key(form, code);
        }
        if let Some(form) = self.coord_form.take() {
            return self.handle_coord_form_key(form, code);
        }
        // The roster covers the view, so no other key may act behind it.
        if self.show_roster {
            match code {
                KeyCode::Esc | KeyCode::Char('i' | 'I') => self.show_roster = false,
                KeyCode::Up => self.roster_scroll = self.roster_scroll.saturating_sub(1),
                KeyCode::Down => {
                    self.roster_scroll = (self.roster_scroll + 1).min(self.roster_rows.get());
                }
                _ => {}
            }
            return KeyAction::Continue;
        }
        if self.view != LiveView::Channels {
            return self.handle_view_key(code);
        }
        match code {
            KeyCode::Char('?') => {
                self.show_help = true;
                KeyAction::Continue
            }
            KeyCode::Enter => {
                self.pane = Pane::Detail;
                KeyAction::Continue
            }
            KeyCode::Tab | KeyCode::BackTab => {
                self.pane = match self.pane {
                    Pane::List => Pane::Detail,
                    Pane::Detail => Pane::List,
                };
                KeyAction::Continue
            }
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
            KeyCode::Char('c') | KeyCode::Char('C') => self.open_view(LiveView::Coordinator),
            KeyCode::Char('h') | KeyCode::Char('H') => self.open_view(LiveView::Handover),
            KeyCode::Char('t') | KeyCode::Char('T') => self.open_view(LiveView::Transfer),
            KeyCode::Char('j') | KeyCode::Char('J') => self.open_view(LiveView::Join),
            KeyCode::Char('v') | KeyCode::Char('V') => self.open_view(LiveView::Departure),
            KeyCode::Char('l') | KeyCode::Char('L') => self.open_view(LiveView::Detach),
            KeyCode::Char('z') | KeyCode::Char('Z') => self.open_view(LiveView::History),
            KeyCode::Char('w') | KeyCode::Char('W') => self.open_wake_view(),
            KeyCode::Char('y') | KeyCode::Char('Y') => self.open_view(LiveView::Lifecycle),
            KeyCode::Char(',') => self.open_view(LiveView::Updates),
            KeyCode::Char('q') | KeyCode::Char('Q') | KeyCode::Esc => self.quit(),
            KeyCode::Char('r') | KeyCode::Char('R') => KeyAction::Refresh,
            KeyCode::Char('i') | KeyCode::Char('I') => {
                self.show_roster = !self.show_roster;
                self.roster_scroll = 0;
                KeyAction::Continue
            }
            _ => KeyAction::Continue,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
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

/// Hand an action to the worker. A change needs a fresh, settled snapshot,
/// whether a key or an earlier result asked for it.
const BUSY: &str = "Another action is still running · try again when it has ended.";

fn submit_action(state: &mut LiveState, actions: &ActionWorker, action: OperatorAction) {
    let started = action.clone();
    if let Some(reason) = state.block_for(&action) {
        state.action_refused(&started, reason);
    } else if actions.submit(action).is_err() {
        state.action_refused(&started, BUSY);
    } else {
        state.action_started(&started);
    }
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
    results: Receiver<(OperatorAction, ActionOutcome)>,
}

impl ActionWorker {
    pub fn start() -> Self {
        let (requests, request_rx) = mpsc::sync_channel(1);
        let (result_tx, results) = mpsc::sync_channel(1);
        std::thread::spawn(move || {
            while let Ok(action) = request_rx.recv() {
                let outcome = execute(&action);
                if result_tx.send((action, outcome)).is_err() {
                    break;
                }
            }
        });
        Self { requests, results }
    }

    pub fn submit(&self, action: OperatorAction) -> Result<(), Box<OperatorAction>> {
        self.requests.try_send(action).map_err(|error| match error {
            mpsc::TrySendError::Full(action) | mpsc::TrySendError::Disconnected(action) => {
                Box::new(action)
            }
        })
    }

    pub fn try_result(&self) -> Option<(OperatorAction, ActionOutcome)> {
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
            profile,
        } => service::bind(path, channel, agent, profile.as_deref(), profile.is_none()),
        OperatorAction::StartChannel { name, profile } => {
            service::channel_start(name, profile.as_deref(), profile.is_none())
        }
        OperatorAction::StopChannel { name, profile } => {
            service::channel_stop(name, profile.as_deref(), profile.is_none())
        }
        OperatorAction::Pause => service::pause(),
        OperatorAction::Resume => service::resume(),
        OperatorAction::CoordinationRead { channel, profile } => {
            service::coordination_view(profile, channel)
        }
        OperatorAction::TransitionPreview {
            channel,
            profile,
            body,
        } => service::transition_preview_operator(profile, channel, body.clone()),
        OperatorAction::TransitionApply {
            channel,
            profile,
            body,
        } => service::transition_operator(profile, channel, body.clone()),
        OperatorAction::LeavePreview {
            channel,
            profile,
            successor,
        } => service::channel_leave_preview(profile, channel, successor.as_deref()),
        OperatorAction::Leave {
            channel,
            profile,
            preview_id,
            proposal_id,
        } => service::channel_leave(profile, channel, preview_id, proposal_id.as_deref()),
        OperatorAction::JoinPreview {
            profile,
            invitation,
        } => service::channel_join_preview(profile, invitation),
        OperatorAction::Join {
            profile,
            invitation,
        } => service::channel_join(profile, invitation),
        OperatorAction::Receipt {
            channel,
            profile,
            operation_id,
        } => service::receipt_operator(profile, channel, operation_id),
        OperatorAction::CoordinationGrant {
            channel,
            profile,
            target_agent_id,
        } => service::coordination_grant_operator(profile, channel, target_agent_id),
        OperatorAction::LifecycleStatus { channel, profile } => {
            service::channel_status(profile, channel)
        }
        OperatorAction::LifecyclePreview {
            channel,
            profile,
            action,
        } => service::channel_lifecycle_preview(profile, channel, action),
        OperatorAction::LifecycleAction {
            channel,
            profile,
            action,
            ticket,
            confirm,
        } => match action.as_str() {
            "archive" => service::channel_archive(profile, channel, ticket, confirm),
            "restore" => service::channel_restore(profile, channel, ticket, confirm),
            "purge" => service::channel_purge(profile, channel, ticket, confirm),
            _ => Err(service::ServiceError::PeerRejected),
        },
        OperatorAction::HistoryPreview {
            channel,
            profile,
            scope,
        } => service::history_preview(
            Some(profile),
            channel,
            scope,
            None,
            Some(90 * 86_400),
            false,
        ),
        OperatorAction::HistoryApply { preview_id } => service::history_apply(preview_id),
        OperatorAction::HistoryTrim {
            channel_id: _,
            channel,
            profile,
            preview_id,
            confirm,
        } => service::history_trim(profile, channel, preview_id, confirm),
        OperatorAction::HistoryPolicy {
            channel,
            profile,
            scope,
            action,
            enabled,
            older_than_seconds,
            interval_seconds,
            max_batch_threads,
            max_batch_bytes,
            expires_in_seconds,
            confirm,
        } => service::history_policy(
            profile.as_deref(),
            channel,
            scope,
            Some(*enabled),
            *older_than_seconds,
            *interval_seconds,
            *max_batch_threads,
            *max_batch_bytes,
            *expires_in_seconds,
            confirm.as_deref(),
            Some(action.as_str()),
        ),
        OperatorAction::HistoryPolicyStatus {
            channel,
            profile,
            scope: _,
        } => service::history_policy_status(profile.as_deref(), channel),
        OperatorAction::HistoryCancel { profile, job_id } => {
            service::history_cancel(Some(profile), job_id)
        }
        OperatorAction::JobStatus { profile, job_id } => service::job_status(Some(profile), job_id),
        OperatorAction::WakeDisable { binding_id } => {
            // The typed DISABLE confirmation was given in the terminal; the
            // service cancels pending wakes in the same short transaction.
            service::wake_configure(
                binding_id,
                false,
                true,
                None,
                None,
                &[],
                None,
                None,
                None,
                false,
            )
        }
        OperatorAction::UpdateStatus => {
            update_result(crate::self_update::update_status().map(|report| report.to_json()))
        }
        OperatorAction::UpdateCheck => update_result(
            crate::self_update::update_check(&crate::self_update::UpdateOptions::default())
                .map(|report| report.to_json()),
        ),
        // The release the person agreed to, also when a newer one came out since.
        OperatorAction::UpdateApply { version } => update_result(
            crate::self_update::update(&crate::self_update::UpdateOptions {
                version: Some(version.clone()),
                allow_downgrade: false,
            })
            .map(|report| report.to_json()),
        ),
        OperatorAction::RollbackPreview => {
            update_result(crate::self_update::rollback_preview().map(|report| report.to_json()))
        }
        OperatorAction::RollbackApply => {
            update_result(crate::self_update::rollback().map(|report| report.to_json()))
        }
        OperatorAction::Detach { channel, profile } => {
            // The terminal detach never settles pending work implicitly; the
            // CLI exposes the explicit keep, discard and export flags.
            service::channel_detach(profile, channel, false, false, None, false)
        }
        OperatorAction::ProposalRespond {
            channel,
            profile,
            proposal_id,
            action: response,
        } => {
            // The server applies a proposal through an expiring preview, exactly
            // as the agent CLI does. A failed preview leaves the proposal alone.
            let preview = service::transition_preview_operator(
                profile,
                channel,
                json!({"action": response, "proposal_id": proposal_id}),
            );
            return match preview {
                Ok(value) if value.get("ok").and_then(Value::as_bool) == Some(true) => {
                    let preview_id = value
                        .get("data")
                        .and_then(|data| data.get("preview_id"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    match service::transition_operator(
                        profile,
                        channel,
                        json!({
                            "preview_id": preview_id,
                            "action": response,
                            "proposal_id": proposal_id,
                        }),
                    ) {
                        Ok(value) => outcome_from_envelope(action, &value),
                        Err(error) => outcome_from_error(action, error),
                    }
                }
                Ok(value) => outcome_from_envelope(action, &value),
                Err(error) => outcome_from_error(action, error),
            };
        }
    };
    match result {
        Ok(value) => outcome_from_envelope(action, &value),
        Err(error) => outcome_from_error(action, error),
    }
}

/// Wrap an update result in the same versioned envelope the IPC commands use,
/// so the terminal renders a refusal exactly like the CLI.
fn update_result(result: Result<Value, ErrorBody>) -> Result<Value, ServiceError> {
    Ok(match result {
        Ok(data) => {
            Envelope::success(domain::request_id(), json!({"service": "operator"}), data).to_json()
        }
        Err(error) => Envelope::failure(domain::request_id(), error).to_json(),
    })
}

fn outcome_from_envelope(action: &OperatorAction, value: &Value) -> ActionOutcome {
    if value.get("ok").and_then(Value::as_bool) == Some(true) {
        let data = value.get("data");
        // A server has its own number for a channel, which nothing here knows.
        let key = match action {
            OperatorAction::Join { .. }
            | OperatorAction::JoinPreview { .. }
            | OperatorAction::CoordinationRead { .. } => "local_channel_id",
            _ => "channel_id",
        };
        let channel_id = data
            .and_then(|data| data.get(key))
            .and_then(Value::as_str)
            .map(str::to_owned);
        ActionOutcome {
            ok: true,
            message: success_message(action, data),
            channel_id,
            uncertain: false,
            data: data.cloned(),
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
        let detail = |pointer: &str| value.pointer(pointer).and_then(Value::as_str);
        let mut message = format!("{code} · {}", sanitize(description, 200));
        // Without these nobody could look the action up or approve it.
        if let Some(operation) = detail("/error/operation_id") {
            message.push_str(&format!(" · operation {}", sanitize(operation, 36)));
        }
        if let Some(url) = detail("/error/details/approval_url") {
            message.push_str(&format!(" · {}", sanitize(url, 300)));
        }
        ActionOutcome {
            ok: false,
            message,
            channel_id: None,
            // The server may have done it. Nothing else starts before a newer
            // reading.
            uncertain: code == "uncertain_outcome"
                || value
                    .pointer("/error/details/may_have_happened")
                    .and_then(Value::as_bool)
                    == Some(true),
            data: value.get("error").cloned(),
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
            ..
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
        OperatorAction::StartChannel { name, .. } | OperatorAction::StopChannel { name, .. } => {
            let desired = data_str(data, "desired");
            let desired = if desired.is_empty() {
                if matches!(action, OperatorAction::StartChannel { .. }) {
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
        OperatorAction::CoordinationRead { channel, .. } => {
            format!("Read coordination for {channel}.")
        }
        OperatorAction::TransitionPreview { body, .. } => {
            let action = body
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("offer");
            format!("Preview ready · type TRANSFER to confirm {action}.")
        }
        OperatorAction::TransitionApply { body, .. } => {
            let what = match body.get("action").and_then(Value::as_str) {
                Some("request") => "Request for the coordinator role",
                Some("release") => "Release of the coordinator role",
                _ => "Transfer",
            };
            if data_str(data, "state") == "pending" {
                format!("{what} sent · it waits for approval, see H.")
            } else {
                format!("{what} committed · the receipt is shown in H.")
            }
        }
        OperatorAction::LeavePreview { channel, .. } => {
            format!("Departure preview ready for {channel} · type LEAVE to confirm.")
        }
        OperatorAction::Leave { channel, .. } => format!("Left {channel}."),
        OperatorAction::JoinPreview { .. } => {
            "Invitation preview ready · type JOIN to confirm.".to_owned()
        }
        OperatorAction::Join { .. } => "Joined the channel.".to_owned(),
        OperatorAction::Receipt { .. } => "Receipt read.".to_owned(),
        OperatorAction::CoordinationGrant { .. } => "Coordinator role granted.".to_owned(),
        OperatorAction::ProposalRespond { action, .. } => {
            format!("Proposal {action} submitted.")
        }
        OperatorAction::LifecycleStatus { channel, .. } => {
            format!("Lifecycle read for {channel}.")
        }
        OperatorAction::LifecyclePreview { action, .. } => {
            format!("{action} preview ready · type the exact phrase to confirm.")
        }
        OperatorAction::LifecycleAction { action, .. } => {
            if action == "purge" {
                "Purge requested · the job progress is shown in Y.".to_owned()
            } else {
                format!("{action} committed.")
            }
        }
        OperatorAction::HistoryPreview { channel, scope, .. } => {
            let label = data
                .and_then(|data| data.get("channel"))
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .unwrap_or(channel);
            format!("{scope} retention preview ready for {label}.")
        }
        OperatorAction::HistoryApply { .. } => {
            let state = data_str(data, "state");
            let threads = data
                .and_then(|data| data.get("counts"))
                .and_then(|counts| counts.get("threads"))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let bytes = data
                .and_then(|data| data.get("counts"))
                .and_then(|counts| counts.get("bytes"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            if state == "empty" {
                "Local trim applied · nothing eligible.".to_owned()
            } else {
                format!("Local trim applied · {threads} threads · {bytes} bytes reclaimed.")
            }
        }
        OperatorAction::HistoryTrim { .. } => {
            let job = data_str(data, "job_id");
            if job.is_empty() {
                "Server trim committed.".to_owned()
            } else {
                format!("Server trim committed · job {job}.")
            }
        }
        OperatorAction::HistoryPolicy { scope, .. } => {
            let enabled = data
                .and_then(|data| data.get("enabled"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            format!(
                "{scope} retention policy {} · last outcome {}.",
                if enabled { "enabled" } else { "disabled" },
                data_str(data, "last_outcome")
            )
        }
        OperatorAction::HistoryPolicyStatus { scope, .. } => {
            format!("{scope} retention policy read.")
        }
        OperatorAction::HistoryCancel { job_id, .. } => {
            format!("Cancellation requested for job {job_id}.")
        }
        OperatorAction::JobStatus { job_id, .. } => format!("Job {job_id} read."),
        OperatorAction::WakeDisable { .. } => {
            "Host wake disabled · pending wakes cancelled.".to_owned()
        }
        OperatorAction::UpdateStatus => "Update state read.".to_owned(),
        OperatorAction::UpdateCheck => {
            let version = data_str(data, "available_version");
            format!("Checked release {version} · type UPDATE to install.")
        }
        OperatorAction::UpdateApply { .. } => {
            let outcome = data_str(data, "outcome");
            if outcome == "current" {
                "This release is current; no changes.".to_owned()
            } else {
                format!(
                    "Updated to {} · service {} · queued {} · held {}.",
                    data_str(data, "to_version"),
                    data_str(data, "service_state"),
                    data.and_then(|data| data.get("queued"))
                        .and_then(Value::as_i64)
                        .unwrap_or(0),
                    data.and_then(|data| data.get("held"))
                        .and_then(Value::as_i64)
                        .unwrap_or(0),
                )
            }
        }
        OperatorAction::RollbackPreview => "Rollback preview ready · type ROLLBACK.".to_owned(),
        OperatorAction::RollbackApply => {
            format!("Rolled back to {}.", data_str(data, "to_version"))
        }
        OperatorAction::Detach { channel, .. } => {
            format!("Detached {channel} locally · no server call.")
        }
    }
}

fn data_str<'a>(data: Option<&'a Value>, key: &str) -> &'a str {
    data.and_then(|data| data.get(key))
        .and_then(Value::as_str)
        .unwrap_or("")
}

fn outcome_from_error(action: &OperatorAction, error: service::ServiceError) -> ActionOutcome {
    let (message, uncertain) = match error {
        service::ServiceError::Unavailable => (
            "Action not sent · local service unavailable.".to_owned(),
            false,
        ),
        service::ServiceError::PeerRejected => {
            ("Action not sent · local peer rejected.".to_owned(), false)
        }
        // The service may have done it, or may still do it.
        service::ServiceError::Io(_)
        | service::ServiceError::Protocol(_)
        | service::ServiceError::ClientTimeout { .. }
        | service::ServiceError::Ended { .. }
            if action.changes_something() =>
        {
            (
                "Action outcome uncertain · refresh and verify before retrying.".to_owned(),
                true,
            )
        }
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
        data: None,
    }
}

/// Run the live terminal until the operator detaches with Q, presses Ctrl-C
/// (exit 0) or an outside signal asks it to stop (SIGTERM 143, SIGHUP 129).
pub fn run(
    render: ui::RenderOptions,
    alternate: bool,
    inline_query: bool,
) -> Result<terminal::RunOutcome, terminal::Error> {
    let mut state = LiveState::default();
    let worker = Worker::start();
    let actions = ActionWorker::start();
    worker.request();
    let result = terminal::run(
        alternate,
        inline_query,
        |terminal| -> std::io::Result<terminal::RunOutcome> {
            loop {
                if let Some(signal) = terminal::take_signal() {
                    return Ok(terminal::RunOutcome::Signal(signal));
                }
                let size = terminal.size()?;
                state.too_small = LiveState::is_too_small(size.width, size.height);
                while let Some((sequence, result)) = worker.try_result() {
                    match result {
                        Ok(snapshot) => state.apply_reconciled(sequence, snapshot),
                        Err(SnapshotError::Overflow(reason)) => state.overflow(reason),
                        Err(error) => state.stale(error.message().to_owned()),
                    }
                }
                if let Some((action, outcome)) = actions.try_result() {
                    state.action_ended(&action);
                    state.apply_action(&action, outcome);
                    if state.action_uncertain {
                        state.reconcile_required = true;
                        state.reconcile_after = worker.current_sequence() + 1;
                    }
                    worker.request();
                    if let Some(next) = state.pending_action.take() {
                        if let Some(reason) = state.pinned_error_for_dropped_read(&next) {
                            state.clear_pinned_read_flags(&next);
                            if matches!(next, OperatorAction::HistoryPolicyStatus { .. }) {
                                state.policy_form_says(reason);
                            }
                            state.set_action_notice(reason, true, false);
                        } else {
                            submit_action(&mut state, &actions, next);
                        }
                    }
                }
                terminal.draw(|frame| ui::draw_live(frame, &state, render))?;
                match event::poll(POLL_INTERVAL) {
                    Ok(false) => continue,
                    Ok(true) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(error),
                }
                let event = match event::read() {
                    Ok(event) => event,
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(error),
                };
                if let Event::Key(key) = event {
                    if key.kind != KeyEventKind::Press {
                        continue;
                    }
                    if key.modifiers.contains(KeyModifiers::CONTROL) {
                        if key.code == KeyCode::Char('c') {
                            return Ok(terminal::RunOutcome::Quit);
                        }
                        continue;
                    }
                    match state.handle_key(key.code) {
                        KeyAction::Quit => return Ok(terminal::RunOutcome::Quit),
                        KeyAction::Refresh => {
                            worker.request();
                        }
                        KeyAction::Submit(action) => submit_action(&mut state, &actions, action),
                        KeyAction::Continue => {}
                    }
                }
            }
        },
    );
    worker.stop();
    if state.update_running {
        eprintln!(
            "The update was interrupted. Run `postquay service start` to finish it and start the service."
        );
    }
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

    fn install() -> OperatorAction {
        OperatorAction::UpdateApply {
            version: "0.1.1".to_owned(),
        }
    }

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
            roster_count: 0,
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
            spool_bytes: 0,
            quarantined: 0,
            detached: false,
            detached_at: None,
            cache_cleared_at: None,
            held_drafts: Vec::new(),
            coordination: None,
            wake: None,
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
        render_with(state, width, height, ui::RenderOptions::colored(color))
    }

    fn render_with(
        state: &LiveState,
        width: u16,
        height: u16,
        options: ui::RenderOptions,
    ) -> Buffer {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| ui::draw_live(frame, state, options))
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
        assert!(screen.contains("message-body-04"), "{screen}");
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

        let mut bind = FormState::bind("c1".into(), "alpha".into(), None);
        bind.first = "/tmp/workspace".into();
        bind.second = "owner".into();
        assert_eq!(
            bind.action().unwrap(),
            OperatorAction::Bind {
                path: "/tmp/workspace".into(),
                channel: "alpha".into(),
                agent: "owner".into(),
                profile: None,
            }
        );
    }

    #[test]
    fn bind_paths_preserve_exact_text_and_reject_ambiguous_whitespace() {
        let mut bind = FormState::bind("c1".into(), "alpha".into(), None);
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
                profile: None,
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

        state.form = Some(FormState::bind("c1".into(), "alpha".into(), None));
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
        state.apply_action(
            &OperatorAction::Pause,
            ActionOutcome {
                ok: false,
                message: "Action outcome uncertain · refresh and verify before retrying.".into(),
                channel_id: None,
                uncertain: true,
                data: None,
            },
        );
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
        state.apply_action(
            &OperatorAction::StartChannel {
                name: "beta".into(),
                profile: None,
            },
            ActionOutcome {
                ok: true,
                message: "Channel beta is running (c2).".into(),
                channel_id: Some("c2".into()),
                uncertain: false,
                data: None,
            },
        );
        assert_eq!(state.selected_channel.as_deref(), Some("c2"));
        assert_eq!(state.selected_thread.as_deref(), Some("t2"));
        assert!(
            state
                .action_notice
                .as_deref()
                .unwrap_or("")
                .contains("beta")
        );

        state.apply_action(
            &OperatorAction::CreateChannel {
                name: "gamma".into(),
                agent: "alpha".into(),
            },
            ActionOutcome {
                ok: true,
                message: "Created channel gamma (c3).".into(),
                channel_id: Some("c3".into()),
                uncertain: false,
                data: None,
            },
        );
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
    fn remote_channel(stale: bool) -> ChannelView {
        let mut channel = channel("c1", "remote", vec![]);
        channel.profile = Some("ops".into());
        channel.profile_id = Some("00000000-0000-4000-8000-0000000000a1".into());
        channel.remote_channel_id = Some("00000000-0000-4000-8000-0000000000c1".into());
        channel.coordination = CoordBlockView::from_value(&serde_json::json!({
            "holder_agent_id": "00000000-0000-4000-8000-0000000000a2",
            "holder_agent_name": "builder",
            "revision": 2,
            "self_request": 1,
            "stale": stale,
            "pending_proposals_count": 0,
            "assignments_count": 1,
            "duties_count": 0,
            "reconcile_required_count": 0,
            "uncertain_effects": [],
            "last_transition": {"operation_id": "00000000-0000-4000-8000-0000000000f1",
                                "kind": "transfer"},
        }));
        channel
    }

    fn join_preview_value() -> Value {
        crate::service::join_preview_body(&crate::workers::RemotePreview {
            origin: "https://issuer.invalid".into(),
            org_id: "00000000-0000-4000-8000-0000000000e1".into(),
            org_name: "Synthetic".into(),
            channel_id: "00000000-0000-4000-8000-0000000000c2".into(),
            channel_name: "second".into(),
            display_name: Some("Second".into()),
            inviter_account_id: Some("00000000-0000-4000-8000-0000000000d1".into()),
            offered_agent: Some("builder".into()),
            history_policy: Some("from_join".into()),
            visible_from_seq: 3,
            expires_at: Some("2026-01-01T00:10:00Z".into()),
        })
    }

    fn join_preview_action(state: &mut LiveState, invitation: &str) -> OperatorAction {
        assert_eq!(state.handle_key(KeyCode::Char('j')), KeyAction::Continue);
        assert_eq!(state.view, LiveView::Join);
        for character in invitation.chars() {
            state.handle_key(KeyCode::Char(character));
        }
        match state.handle_key(KeyCode::Enter) {
            KeyAction::Submit(action @ OperatorAction::JoinPreview { .. }) => action,
            _ => panic!("the join form must submit a preview"),
        }
    }

    fn join_outcome(ok: bool, message: &str, data: Option<Value>) -> ActionOutcome {
        ActionOutcome {
            ok,
            message: message.into(),
            channel_id: None,
            uncertain: false,
            data,
        }
    }

    fn coordination_value() -> Value {
        serde_json::json!({
            "local_channel_id": "c1",
            "channel": "remote",
            "profile": "ops",
            "self_agent_id": "00000000-0000-4000-8000-0000000000a1",
            "coordinator": {
                "holder_agent_id": "00000000-0000-4000-8000-0000000000a2",
                "revision": 2,
                "self_request": 1,
            },
            "lease": {"fencing": 1, "expires_at": "2026-01-01T00:10:00Z"},
            "eligible_members": [
                {"agent_id": "00000000-0000-4000-8000-0000000000a1",
                 "agent_name": "infra", "session_status": "active"},
                {"agent_id": "00000000-0000-4000-8000-0000000000a2",
                 "agent_name": "builder", "session_status": "active"},
            ],
            "assignments": [{"work_id": "00000000-0000-4000-8000-0000000000b1",
                             "holder_agent_id": "00000000-0000-4000-8000-0000000000a2",
                             "revision": 1, "reconcile_required": false}],
            "duties": [],
            "pending_proposals": [],
            "receipts": [{"event_id": "00000000-0000-4000-8000-0000000000e1",
                          "revision": 2, "notice": "stand_down",
                          "delivered_at": null, "acknowledged_at": null}],
            "uncertain_effects": [{"effect_id": "00000000-0000-4000-8000-0000000000f2",
                                   "work_id": "00000000-0000-4000-8000-0000000000b1",
                                   "phase": "uncertain"}],
            "permissions": {"can_request": true, "can_release": false,
                            "can_grant": false, "can_accept": true},
        })
    }

    #[test]
    fn live_v_is_departure_and_l_is_detach() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![remote_channel(false)]));
        let action = state.handle_key(KeyCode::Char('v'));
        assert!(matches!(
            action,
            KeyAction::Submit(OperatorAction::CoordinationRead { .. })
        ));
        assert_eq!(state.view, LiveView::Departure);
        assert!(state.coord_loading);

        // The list of who can take over starts with nobody.
        state.coord = CoordinationView::from_value(&coordination_value());
        state.coord_loading = false;
        let targets = state.transfer_targets();
        assert_eq!(state.view_list_len(), targets.len() + 1);
        assert!(matches!(
            state.handle_key(KeyCode::Enter),
            KeyAction::Submit(OperatorAction::LeavePreview {
                successor: None,
                ..
            })
        ));
        state.handle_key(KeyCode::Down);
        match state.handle_key(KeyCode::Enter) {
            KeyAction::Submit(OperatorAction::LeavePreview { successor, .. }) => {
                assert_eq!(successor.as_deref(), Some(targets[0].agent_id.as_str()))
            }
            other => panic!("a departure preview was expected: {other:?}"),
        }

        assert_eq!(state.handle_key(KeyCode::Esc), KeyAction::Continue);
        assert_eq!(state.view, LiveView::Channels);

        let action = state.handle_key(KeyCode::Char('l'));
        assert_eq!(action, KeyAction::Continue);
        assert_eq!(state.view, LiveView::Detach);
        assert_eq!(
            state.detach.as_ref().map(|detach| detach.channel.as_str()),
            Some("remote")
        );
    }

    #[test]
    fn every_change_waits_for_a_settled_view() {
        let gated = [
            OperatorAction::HistoryApply {
                preview_id: "p".into(),
            },
            OperatorAction::WakeDisable {
                binding_id: "b".into(),
            },
        ];
        let mut state = LiveState::default();
        for action in &gated {
            assert!(state.block_for(action).is_some(), "offline: {action:?}");
        }
        // A rollback must work while the service is down, but not twice.
        assert!(state.block_for(&OperatorAction::RollbackApply).is_none());
        state.apply(snapshot(vec![remote_channel(false)]));
        for action in &gated {
            assert!(state.block_for(action).is_none(), "ready: {action:?}");
        }
        state.reconcile_required = true;
        for action in gated
            .iter()
            .chain([&install(), &OperatorAction::RollbackApply])
        {
            assert!(state.block_for(action).is_some(), "uncertain: {action:?}");
        }
    }

    #[test]
    fn channel_actions_name_the_profile_of_the_selected_channel() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![remote_channel(false)]));
        let expected = state.selected_channel().expect("channel").profile.clone();
        assert!(expected.is_some());
        for (key, stop) in [('s', false), ('x', true)] {
            let profile = match state.handle_key(KeyCode::Char(key)) {
                KeyAction::Submit(OperatorAction::StartChannel { profile, .. }) if !stop => profile,
                KeyAction::Submit(OperatorAction::StopChannel { profile, .. }) if stop => profile,
                other => panic!("{key} gave {other:?}"),
            };
            assert_eq!(profile, expected);
        }
        state.handle_key(KeyCode::Char('b'));
        assert_eq!(state.form.as_ref().expect("bind form").profile, expected);
    }

    #[test]
    fn the_open_roster_takes_every_key() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![remote_channel(false)]));
        state.handle_key(KeyCode::Char('i'));
        for key in [KeyCode::Char('x'), KeyCode::Char('z'), KeyCode::Char('q')] {
            assert_eq!(state.handle_key(key), KeyAction::Continue);
            assert!(state.show_roster);
            assert_eq!(state.view, LiveView::Channels);
        }
        assert_eq!(state.handle_key(KeyCode::Esc), KeyAction::Continue);
        assert!(!state.show_roster);
        assert_eq!(state.handle_key(KeyCode::Esc), KeyAction::Quit);
    }

    #[test]
    fn a_confirmation_shows_its_phrase_error_and_keys() {
        let state = LiveState {
            coord_form: Some(CoordForm {
                kind: CoordFormKind::LifecycleConfirm {
                    action: "purge".into(),
                    ticket_id: "t".into(),
                    phrase: "PURGE remote 00000000".into(),
                },
                fields: vec![CoordField {
                    label: "Phrase",
                    value: String::new(),
                    masked: false,
                }],
                focus: 0,
                channel_id: String::new(),
                channel_name: String::new(),
                profile: String::new(),
                error: "word ".repeat(30),
            }),
            ..LiveState::default()
        };
        let screen = text(&render(&state, 80, 24, true));
        assert!(screen.contains("PURGE remote 00000000"), "{screen}");
        assert_eq!(screen.matches("word").count(), 30, "{screen}");
        assert!(screen.contains("Esc cancel"), "{screen}");
    }

    #[test]
    fn demo_keys_change_nothing_in_live_mode() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![remote_channel(false)]));
        for code in [
            KeyCode::Char('a'),
            KeyCode::Char('g'),
            KeyCode::Char('A'),
            KeyCode::Char('G'),
            KeyCode::Char('k'),
        ] {
            assert_eq!(state.handle_key(code), KeyAction::Continue);
        }
        assert_eq!(state.view, LiveView::Channels);
        assert!(state.action_notice.is_none());
        assert!(state.pending_action.is_none());
        // There is no acknowledgement action in the live operator protocol.
        assert!(matches!(
            OperatorAction::Receipt {
                channel: "remote".into(),
                profile: "ops".into(),
                operation_id: "00000000-0000-4000-8000-0000000000f1".into(),
            },
            OperatorAction::Receipt { .. }
        ));
    }

    #[test]
    fn a_stale_coordination_read_blocks_mutations_but_not_reads() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![remote_channel(true)]));
        let mut coord = CoordinationView::from_value(&coordination_value()).expect("coord");
        coord.fetched_at = Instant::now()
            .checked_sub(COORDINATION_STALE_AFTER + Duration::from_secs(1))
            .expect("backdate");
        state.coord = Some(coord);
        assert!(state.coord_mutation_block().is_some());
        let action = state.handle_key(KeyCode::Char('c'));
        assert!(matches!(
            action,
            KeyAction::Submit(OperatorAction::CoordinationRead { .. })
        ));
        assert_eq!(state.view, LiveView::Coordinator);
        let action = state.handle_key(KeyCode::Char('e'));
        assert_eq!(action, KeyAction::Continue);
        assert!(
            state
                .action_notice
                .as_deref()
                .unwrap_or("")
                .contains("stale")
        );
    }

    /// Esc says that nothing changed, so nothing may change afterwards.
    #[test]
    fn a_preview_that_nobody_waits_for_starts_nothing() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![remote_channel(true)]));
        let KeyAction::Submit(opened) = state.handle_key(KeyCode::Char('z')) else {
            panic!("expected the history preview");
        };
        let outcome = |data: serde_json::Value| ActionOutcome {
            ok: true,
            message: "Ready.".into(),
            channel_id: None,
            uncertain: false,
            data: Some(data),
        };
        let eligible = serde_json::json!({
            "scope": "local", "cutoff": "2026-01-01T00:00:00Z",
            "preview_id": "00000000-0000-4000-8000-0000000000a1", "threads": 1, "messages": 1, "attachments": 0, "bytes": 1, "empty": false,
        });
        state.apply_action(&opened, outcome(eligible.clone()));
        state.pending_action = None;
        let KeyAction::Submit(preview) = state.handle_key(KeyCode::Char('f')) else {
            panic!("expected a fresh preview");
        };
        state.handle_key(KeyCode::Esc);
        assert_eq!(state.view, LiveView::Channels);
        state.apply_action(&preview, outcome(eligible));
        assert_eq!(state.pending_action, None);
        assert_eq!(state.action_notice.as_deref(), Some("Closed"));
        // Nothing asks for a confirmation on another screen either.
        let version = serde_json::json!({"available_version": "0.2.0", "current": false});
        state.apply_action(&OperatorAction::UpdateCheck, outcome(version.clone()));
        assert!(state.coord_form.is_none());
        state.view = LiveView::Updates;
        state.apply_action(&OperatorAction::UpdateCheck, outcome(version));
        assert!(state.coord_form.is_some());
        // Nobody can read the question in a window that is too small.
        state.too_small = true;
        for action in [install(), OperatorAction::RollbackApply] {
            assert!(state.block_for(&action).is_some());
        }
        state.coord_form.as_mut().expect("form").fields[0].value = "UPDATE".into();
        assert_eq!(state.handle_key(KeyCode::Enter), KeyAction::Continue);
        state.too_small = false;
        state.connected = false;
        assert!(state.block_for(&OperatorAction::RollbackApply).is_none());
    }

    /// The answer for one channel must not be shown, or be confirmed, as if it
    /// were about the channel whose view was opened after it.
    #[test]
    fn an_answer_for_another_channel_is_dropped() {
        let mut second = remote_channel(false);
        second.id = "c2".into();
        second.name = "beta".into();
        let mut state = LiveState::default();
        state.apply(snapshot(vec![remote_channel(false), second]));
        let outcome = |data: Value| ActionOutcome {
            ok: true,
            message: "Read.".into(),
            channel_id: Some("c1".into()),
            uncertain: false,
            data: Some(data),
        };
        let submitted = |action: KeyAction| match action {
            KeyAction::Submit(action) => action,
            other => panic!("a request was expected: {other:?}"),
        };
        let read = submitted(state.handle_key(KeyCode::Char('v')));
        state.apply_action(&read, outcome(coordination_value()));
        let leave = submitted(state.handle_key(KeyCode::Enter));
        state.handle_key(KeyCode::Esc);
        assert!(state.coord.is_none() && state.departure_target.is_none());
        state.apply_action(&read, outcome(coordination_value()));
        assert_eq!(state.action_notice.as_deref(), Some("Closed"));
        state.handle_key(KeyCode::Down);
        assert_eq!(state.selected_channel.as_deref(), Some("c2"));
        submitted(state.handle_key(KeyCode::Char('v')));
        for late in [&read, &leave] {
            state.apply_action(late, outcome(coordination_value()));
        }
        assert_eq!(state.selected_channel.as_deref(), Some("c2"));
        assert!(state.coord.is_none() && state.coord_form.is_none());
        assert!(state.coord_loading, "its own answer is still to come");

        state.handle_key(KeyCode::Esc);
        state.handle_key(KeyCode::Up);
        let lifecycle = submitted(state.handle_key(KeyCode::Char('y')));
        state.handle_key(KeyCode::Esc);
        state.apply_action(&lifecycle, outcome(lifecycle_status_value("active")));
        assert!(state.lifecycle.is_none());
        let job = OperatorAction::JobStatus {
            profile: "ops".into(),
            job_id: "00000000-0000-4000-8000-0000000000b9".into(),
        };
        for late in [&job, &OperatorAction::UpdateStatus] {
            state.apply_action(late, outcome(Value::Null));
        }
        assert_eq!(state.action_notice.as_deref(), Some("Closed"));

        // A local policy is not the policy of the server.
        state.handle_key(KeyCode::Char('z'));
        let policy = state.pending_action.take().expect("the local policy");
        assert!(state.awaits(&policy));
        state.history_loading = false;
        submitted(state.handle_key(KeyCode::Char('s')));
        assert!(!state.awaits(&policy));
        assert!(state.awaits(&state.pending_action.clone().expect("the server policy")));
    }

    fn answer(data: Value) -> ActionOutcome {
        ActionOutcome {
            ok: true,
            message: "Read.".into(),
            channel_id: None,
            uncertain: false,
            data: Some(data),
        }
    }

    /// Two actions can wait at once. The end of a read does not open the gate.
    #[test]
    fn a_change_waits_for_the_change_before_it() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![remote_channel(false)]));
        let read = OperatorAction::UpdateStatus;
        state.action_started(&read);
        state.action_started(&OperatorAction::Pause);
        assert!(state.block_for(&read).is_none());
        state.action_ended(&read);
        assert!(state.block_for(&OperatorAction::Resume).is_some());
        state.action_ended(&OperatorAction::Pause);
        assert!(state.block_for(&OperatorAction::Resume).is_none());
    }

    #[test]
    fn a_change_that_timed_out_is_uncertain() {
        let refusal = |details: Value| {
            serde_json::json!({"ok": false, "error": {"code": "service_unavailable",
                "description": "No answer.", "details": details}})
        };
        let late = refusal(serde_json::json!({"may_have_happened": true}));
        assert!(outcome_from_envelope(&OperatorAction::Pause, &late).uncertain);
        let never = refusal(serde_json::json!({}));
        assert!(!outcome_from_envelope(&OperatorAction::Pause, &never).uncertain);
        let silent = |command: &str| service::ServiceError::ClientTimeout {
            command: command.to_owned(),
            operation_id: None,
        };
        let ended = || service::ServiceError::Ended {
            command: "pause".to_owned(),
            operation_id: None,
        };
        for error in [silent("pause"), ended()] {
            assert!(outcome_from_error(&OperatorAction::Pause, error).uncertain);
        }
        // A preview may first finish an update that was cut off.
        let mut state = LiveState::default();
        state.action_started(&OperatorAction::RollbackPreview);
        assert!(matches!(state.quit(), KeyAction::Continue));
        state.action_ended(&OperatorAction::RollbackPreview);
        assert!(matches!(state.quit(), KeyAction::Quit));
        // What only reads has changed nothing.
        for error in [silent("status"), ended()] {
            let outcome = outcome_from_error(&OperatorAction::RollbackPreview, error);
            assert!(!outcome.uncertain, "{}", outcome.message);
        }
    }

    #[test]
    fn nobody_leaves_in_the_middle_of_an_update() {
        let mut state = LiveState::default();
        state.action_started(&install());
        for view in [LiveView::Updates, LiveView::Channels] {
            state.view = view;
            assert_eq!(state.handle_key(KeyCode::Char('q')), KeyAction::Continue);
            let notice = state.action_notice.clone().expect("reason");
            assert!(notice.contains("still running"), "{notice}");
        }
        state.action_ended(&install());
        assert_eq!(state.handle_key(KeyCode::Char('q')), KeyAction::Quit);
    }

    #[test]
    fn closing_a_view_says_nothing_about_a_change_that_is_not_settled() {
        let mut state = LiveState {
            view: LiveView::Lifecycle,
            ..LiveState::default()
        };
        state.action_started(&OperatorAction::Pause);
        state.handle_key(KeyCode::Esc);
        assert!(state.action_notice.as_ref().unwrap().contains("goes on"));
        state.action_ended(&OperatorAction::Pause);
        state.view = LiveView::Lifecycle;
        state.reconcile_required = true;
        state.set_action_notice("Nobody knows", true, true);
        state.handle_key(KeyCode::Esc);
        assert_eq!(state.action_notice.as_deref(), Some("Nobody knows"));
    }

    /// The window lies over the view, so it has to name what it is about.
    #[test]
    fn a_proposal_is_answered_by_name_and_keeps_its_mark() {
        let proposal = |id: &str| {
            serde_json::json!({"proposal_id": id, "action": "offer", "state": "pending",
                "target_agent_id": "00000000-0000-4000-8000-0000000000a2",
                "include_coordinator": true, "item_count": 3, "approved": [],
                "expires_at": "2099-01-01T00:00:00Z"})
        };
        let mut value = coordination_value();
        value["pending_proposals"] = serde_json::json!([proposal("p1"), proposal("p2")]);
        let mut state = LiveState::default();
        state.apply(snapshot(vec![remote_channel(false)]));
        let KeyAction::Submit(read) = state.handle_key(KeyCode::Char('h')) else {
            panic!("the view reads first");
        };
        state.apply_action(&read, answer(value.clone()));
        state.pending_action = None;
        state.handle_key(KeyCode::Down);
        // Another one was added above the marked one.
        value["pending_proposals"] =
            serde_json::json!([proposal("p0"), proposal("p1"), proposal("p2")]);
        value["permissions"]["can_accept"] = false.into();
        state.apply_action(&read, answer(value));
        assert_eq!(state.selection, 2);
        let screen = text(&render(&state, 120, 40, true));
        assert!(
            screen.contains("to @builder · 3 items and the coordinator role"),
            "{screen}"
        );

        assert_eq!(state.handle_key(KeyCode::Char('a')), KeyAction::Continue);
        assert!(
            state.coord_form.is_none(),
            "it does not wait for this agent"
        );
        // Whoever offered it can still take it back.
        assert_eq!(state.handle_key(KeyCode::Char('c')), KeyAction::Continue);
        let screen = text(&render(&state, 80, 24, true));
        for part in [
            "# remote",
            "@builder",
            "the coordinator role",
            "Type CANCEL",
        ] {
            assert!(screen.contains(part), "{part}: {screen}");
        }
        for key in "CANCEL".chars() {
            state.handle_key(KeyCode::Char(key));
        }
        assert!(matches!(
            state.handle_key(KeyCode::Enter),
            KeyAction::Submit(OperatorAction::ProposalRespond { proposal_id, action, .. })
                if proposal_id == "p2" && action == "cancel"
        ));
    }

    #[test]
    fn a_confirmation_names_what_it_changes() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![remote_channel(false)]));
        state.update_check = UpdateCheckView::from_value(
            &serde_json::json!({"available_version": "0.2.0", "current": false}),
        );
        state.open_update_confirm();
        let screen = text(&render(&state, 80, 24, true));
        assert!(screen.contains("0.2.0"), "{screen}");
        state.coord = CoordinationView::from_value(&coordination_value());
        state.departure_target = Some(("c1".into(), "remote".into(), "ops".into()));
        state.departure = Some(PreviewView {
            agent_id: Some("a1".into()),
            preview_id: String::new(),
            action: "leave".into(),
            expires_at: String::new(),
            items: Vec::new(),
            unassigned: Vec::new(),
            item_count: 5,
            unassigned_count: 4,
            coordinator_disposition: None,
            required_approvals: Vec::new(),
            warnings: vec!["synthetic_warning".into()],
            proposal_id: None,
            successor_agent_id: None,
        });
        state.open_leave_confirm(None);
        let screen = text(&render(&state, 80, 24, true));
        assert!(screen.contains("Leaves"), "{screen}");
        let parts = ["# remote", "ops", "nobody", "4 of 5 items", "a1"];
        for part in parts.into_iter().chain(["synthetic_warning"]) {
            assert!(screen.contains(part), "{part}: {screen}");
        }
    }

    /// Someone who confirms a deletion must be able to read all of it.
    #[test]
    fn a_long_view_scrolls_and_shows_the_preview_first() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![remote_channel(false)]));
        state.view = LiveView::Lifecycle;
        state.lifecycle = LifecycleStatusView::from_value(&lifecycle_status_value("archived"));
        state.lifecycle_preview =
            LifecyclePreviewView::from_value(&lifecycle_preview_value("purge", "archived"));
        let screen = text(&render(&state, 80, 24, true));
        assert!(screen.contains("second approver"), "{screen}");
        assert!(screen.contains("more rows"), "{screen}");
        assert!(!screen.contains("off-host"), "{screen}");
        for _ in 0..4 {
            state.handle_key(KeyCode::PageDown);
        }
        let screen = text(&render(&state, 80, 24, true));
        assert!(screen.contains("off-host"), "{screen}");
        state.handle_key(KeyCode::Up);
        assert_eq!(state.view_scroll + 1, state.view_rows.get());
    }

    /// The end of a long list, and what was found out before a change, matter.
    #[test]
    fn every_view_shows_all_of_its_rows() {
        let binding = |last: bool| {
            let failure = |id: &str| serde_json::json!({"message_id": id, "failure_class": "timeout", "at": "2026"});
            serde_json::json!({
                "binding_id": if last { "last" } else { "first" },
                "agent_id": "a1", "mode": "local", "enabled": true, "configured": true,
                "failures": (0..8).map(|n| failure(&format!("m{n}{}", if last { "z" } else { "y" })))
                    .collect::<Vec<_>>(),
            })
        };
        let mut channel = remote_channel(false);
        channel.wake = WakeBlockView::from_value(&serde_json::json!({
            "bindings": [binding(false), binding(false), binding(true)], "truncated": false,
        }));
        let mut state = LiveState::default();
        state.apply(snapshot(vec![channel]));
        state.view = LiveView::Wake;
        state.selection = 1;
        let screen = text(&render(&state, 80, 24, true));
        assert!(screen.contains("m7y"), "all of the marked one: {screen}");
        assert!(screen.contains("more rows"), "{screen}");
        for _ in 0..4 {
            state.handle_key(KeyCode::PageDown);
        }
        let screen = text(&render(&state, 80, 24, true));
        assert!(screen.contains("D disables"), "{screen}");
        for _ in 0..6 {
            state.handle_key(KeyCode::PageUp);
            let _ = render(&state, 80, 24, true);
        }
        let screen = text(&render(&state, 80, 24, true));
        assert!(screen.contains("binding first"), "{screen}");
        state.handle_key(KeyCode::Down);
        let screen = text(&render(&state, 80, 24, true));
        assert!(screen.contains("m7z"), "the marked one again: {screen}");
    }

    /// A view that closed by itself may have been scrolled.
    #[test]
    fn a_view_opens_at_its_beginning() {
        for key in ['l', 'w'] {
            let mut state = LiveState::default();
            state.apply(snapshot(vec![remote_channel(false)]));
            state.view_scroll = 7;
            state.view_held = true;
            state.handle_key(KeyCode::Char(key));
            assert_ne!(state.view, LiveView::Channels, "{key}");
            assert_eq!((state.view_scroll, state.view_held), (0, false), "{key}");
        }
    }

    #[test]
    fn the_updates_view_shows_all_of_its_rows() {
        let mut state = LiveState {
            view: LiveView::Updates,
            update_error: Some("synthetic ".repeat(200)),
            ..LiveState::default()
        };
        let screen = text(&render(&state, 64, 20, true));
        assert!(screen.contains("more rows"), "{screen}");
        assert!(!screen.contains("unless you press U"), "{screen}");
        for _ in 0..12 {
            state.handle_key(KeyCode::PageDown);
        }
        let screen = text(&render(&state, 64, 20, true));
        assert!(screen.contains("unless you press U"), "{screen}");
    }

    #[test]
    fn a_message_that_is_gone_is_not_shown_as_empty() {
        let mut value = serde_json::json!({
            "message_id": "m1", "sender": "a", "kind": "question", "subject": "",
            "body": "", "created_at": "2026",
        });
        for (removed, shown) in [
            ("server_retirement", "(deleted on the server)"),
            ("local_trim", "(removed from this computer)"),
        ] {
            value["removed"] = removed.into();
            assert_eq!(MessageView::from_value(&value).expect("view").body, shown);
        }
    }

    #[test]
    fn an_older_release_is_not_offered_as_an_update() {
        let mut state = LiveState {
            view: LiveView::Updates,
            ..LiveState::default()
        };
        let value = serde_json::json!({"ok": true, "data": {
            "available_version": "0.0.9", "current": false, "downgrade": true}});
        state.apply_action(
            &OperatorAction::UpdateCheck,
            outcome_from_envelope(&OperatorAction::UpdateCheck, &value),
        );
        assert!(state.coord_form.is_none());
        let screen = text(&render(&state, 80, 24, true));
        assert!(screen.contains("is older"), "{screen}");
    }

    #[test]
    fn the_end_of_a_long_notice_is_visible() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![remote_channel(false)]));
        state.set_action_notice(
            format!(
                "{}https://synthetic.test/END",
                "approval_required · ".repeat(6)
            ),
            true,
            false,
        );
        for (width, height) in [(80, 24), (64, 20)] {
            let screen = text(&render(&state, width, height, true));
            assert!(screen.contains("END"), "{screen}");
        }
    }

    #[test]
    fn every_key_bar_fits_into_a_narrow_window() {
        for view in [
            LiveView::Coordinator,
            LiveView::Handover,
            LiveView::Transfer,
            LiveView::Join,
            LiveView::Departure,
            LiveView::Detach,
            LiveView::Lifecycle,
            LiveView::History,
            LiveView::Wake,
            LiveView::Updates,
        ] {
            let state = LiveState {
                view,
                ..LiveState::default()
            };
            let screen = text(&render(&state, 64, 20, true));
            assert!(screen.contains("Esc Close"), "{screen}");
        }
    }

    #[test]
    fn a_message_keeps_its_lines() {
        let (body, cut) = sanitize_lines("fn main() {\n\tcall();\u{1b}[2J\r\n}", 100);
        assert_eq!(
            (body.as_str(), cut),
            ("fn main() {\n    call();[2J\n}", false)
        );
        assert!(sanitize_lines(&"x".repeat(11), 10).1);
        assert!(!sanitize_lines(&"x".repeat(10), 10).1);
    }

    /// The server's number of a channel is not the one used here.
    #[test]
    fn a_join_selects_the_channel_that_was_joined() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![remote_channel(false)]));
        state.hidden_channels.insert("c1".into(), false);
        let join = OperatorAction::Join {
            profile: "ops".into(),
            invitation: "synthetic".into(),
        };
        let value = serde_json::json!({"ok": true, "data": {"channel_id": "remote-id"}});
        assert_eq!(outcome_from_envelope(&join, &value).channel_id, None);
        let value = serde_json::json!({"ok": true,
            "data": {"channel_id": "remote-id", "local_channel_id": "c1"}});
        state.view = LiveView::Join;
        state.pending_join = Some(("ops".into(), "synthetic".into()));
        state.apply_action(&join, outcome_from_envelope(&join, &value));
        assert_eq!(state.selected_channel.as_deref(), Some("c1"));
        assert!(state.hidden_channels.is_empty());
    }

    #[test]
    fn the_read_after_a_change_does_not_hide_its_result() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![remote_channel(false)]));
        let KeyAction::Submit(read) = state.handle_key(KeyCode::Char('h')) else {
            panic!("the view reads first");
        };
        let change = OperatorAction::ProposalRespond {
            channel: "remote".into(),
            profile: "ops".into(),
            proposal_id: "p1".into(),
            action: "accept".into(),
        };
        let told = |message: &str| ActionOutcome {
            message: message.into(),
            ..answer(coordination_value())
        };
        state.apply_action(&change, told("accepted"));
        state.apply_action(&read, told("read"));
        assert_eq!(state.action_notice.as_deref(), Some("accepted"));
        state.handle_key(KeyCode::Char('r'));
        state.apply_action(&read, told("read"));
        assert_eq!(state.action_notice.as_deref(), Some("read"));
    }

    #[test]
    fn a_change_that_may_have_happened_stays_told_until_a_key() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![remote_channel(false)]));
        let KeyAction::Submit(read) = state.handle_key(KeyCode::Char('h')) else {
            panic!("the view reads first");
        };
        let change = OperatorAction::ProposalRespond {
            channel: "remote".into(),
            profile: "ops".into(),
            proposal_id: "p1".into(),
            action: "accept".into(),
        };
        let unsure = ActionOutcome {
            ok: false,
            uncertain: true,
            ..answer(Value::Null)
        };
        let unsure = ActionOutcome {
            message: "may have happened".into(),
            ..unsure
        };
        state.apply_action(&change, unsure);
        state.apply_action(&read, answer(coordination_value()));
        assert_eq!(state.action_notice.as_deref(), Some("may have happened"));
        assert!(state.action_error && state.action_uncertain);
        // The lost connection also ends the read. The view shows that itself.
        state.apply_action(&read, join_outcome(false, "no answer", None));
        assert_eq!(state.action_notice.as_deref(), Some("may have happened"));
        assert!(state.action_error && state.action_uncertain);
        assert_eq!(state.coord_error.as_deref(), Some("no answer"));
    }

    #[test]
    fn a_transfer_is_confirmed_only_with_its_own_preview() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![remote_channel(false)]));
        state.view = LiveView::Transfer;
        state.coord = CoordinationView::from_value(&coordination_value());
        let asked = |target: &str| PendingTransfer {
            target_agent_id: target.into(),
            work_ids: vec!["w1".into()],
            duty_ids: vec![],
            include_coordinator: false,
        };
        let preview = |target: &str| OperatorAction::TransitionPreview {
            channel: "remote".into(),
            profile: "ops".into(),
            body: asked(target).body(),
        };
        state.pending_transfer = Some(asked("b"));
        assert!(!state.awaits(&preview("a")), "the one asked before");
        assert!(state.awaits(&preview("b")));

        state.view = LiveView::Departure;
        state.departure_target = Some(("c1".into(), "remote".into(), "ops".into()));
        state.departure_successor = Some("b".into());
        let leave = |successor: &str| OperatorAction::LeavePreview {
            channel: "remote".into(),
            profile: "ops".into(),
            successor: Some(successor.into()),
        };
        assert!(!state.awaits(&leave("a")));
        assert!(state.awaits(&leave("b")));
    }

    /// Without a result nothing else would ever end the waiting.
    #[test]
    fn a_read_that_finds_no_room_leaves_its_view_usable() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![remote_channel(false)]));
        let (requests, _kept) = mpsc::sync_channel(0);
        let (_results, results) = mpsc::sync_channel(1);
        let busy = ActionWorker { requests, results };
        for key in [',', 'c', 'y', 'z'] {
            let KeyAction::Submit(action) = state.handle_key(KeyCode::Char(key)) else {
                panic!("{key} reads something");
            };
            submit_action(&mut state, &busy, action);
            assert_eq!(state.action_notice.as_deref(), Some(BUSY));
            if key == 'z' {
                // F removes something once its preview is there. This one never
                // comes, and the next may only be meant to look.
                let KeyAction::Submit(action) = state.handle_key(KeyCode::Char('f')) else {
                    panic!("F previews first");
                };
                assert!(state.history_apply_after_preview);
                submit_action(&mut state, &busy, action);
                assert!(!state.history_apply_after_preview);
            }
            let waits = [
                state.update_loading,
                state.coord_loading,
                state.lifecycle_loading,
                state.history_loading,
            ];
            assert_eq!(waits, [false; 4], "{key}");
            state.handle_key(KeyCode::Esc);
        }
        let action = join_preview_action(&mut state, "postquay://invite#secret");
        submit_action(&mut state, &busy, action);
        let form = state.coord_form.as_ref().expect("a field for the next one");
        assert_eq!(form.error, BUSY);
        assert!(state.pending_join.is_none());
    }

    #[test]
    fn a_policy_form_outlives_the_read_it_was_filled_from() {
        let mut state = history_state();
        state.history_scope = "local".into();
        let mut policy = HistoryPolicyView::from_value(&serde_json::json!({
            "scope": "local", "channel": "remote", "enabled": true,
            "older_than_seconds": 7_776_000, "interval_seconds": 604_800,
            "max_batch_threads": 100, "max_batch_bytes": 536_870_912,
            "estimate": {"threads": 0, "messages": 0, "attachments": 0,
                         "bytes": 0, "empty": true},
        }))
        .expect("policy");
        policy.fetched_at = Instant::now();
        state.history_policy = Some(policy.clone());
        state.history_policy_loading = false;
        assert_eq!(state.handle_key(KeyCode::Char('g')), KeyAction::Continue);
        let fields = |state: &LiveState| state.coord_form.as_ref().expect("form").fields.clone();
        let error = |state: &LiveState| state.coord_form.as_ref().expect("form").error.clone();

        // Shift+Tab goes to the field before.
        for (key, focus) in [
            (KeyCode::Tab, 2),
            (KeyCode::BackTab, 1),
            (KeyCode::BackTab, 0),
        ] {
            state.handle_key(key);
            assert_eq!(state.coord_form.as_ref().expect("form").focus, focus);
        }
        // The scope belongs to the policy that was read.
        state.coord_form.as_mut().expect("form").focus = 0;
        state.handle_key(KeyCode::Char('x'));
        assert_eq!(fields(&state)[0].value, "local");
        assert!(error(&state).contains("S for the server"));

        state.coord_form.as_mut().expect("form").fields[4].value = "7".into();
        let read = |state: &mut LiveState, policy: &HistoryPolicyView| {
            state.history_policy.as_mut().expect("policy").fetched_at =
                Instant::now() - COORDINATION_STALE_AFTER - Duration::from_secs(1);
            let KeyAction::Submit(read) = state.handle_key(KeyCode::Enter) else {
                panic!("the policy is read again: {}", error(state));
            };
            assert!(matches!(read, OperatorAction::HistoryPolicyStatus { .. }));
            assert_eq!(state.handle_key(KeyCode::Enter), KeyAction::Continue);
            state.history_policy = Some(HistoryPolicyView {
                fetched_at: Instant::now(),
                ..policy.clone()
            });
            state.history_policy_loading = false;
        };
        // Somebody else changed it.
        let changed = HistoryPolicyView {
            older_than_seconds: 86_400,
            ..policy
        };
        read(&mut state, &changed);
        assert_eq!(state.handle_key(KeyCode::Enter), KeyAction::Continue);
        assert!(error(&state).contains("changed the policy meanwhile"));
        // Nobody did.
        read(&mut state, &changed);
        assert_eq!(fields(&state)[4].value, "7", "what was typed stays");
        let KeyAction::Submit(action) = state.handle_key(KeyCode::Enter) else {
            panic!("the change is sent: {}", error(&state));
        };
        state.action_started(&action);
        let notice = state.action_notice.as_deref();
        assert_eq!(notice, Some("Sent · waiting for the result."));
    }

    /// Another channel on this computer may have the same name.
    #[test]
    fn a_local_policy_names_its_channel_by_id() {
        let mut state = history_state();
        state.history_scope = "local".into();
        let mut policy = HistoryPolicyView::from_value(&serde_json::json!({
            "scope": "local",
            "channel": "remote",
            "enabled": false,
            "older_than_seconds": 129_600,
            "interval_seconds": 3_600,
            "max_batch_threads": 100,
            "max_batch_bytes": 536_870_912,
            "estimate": {"threads": 0, "messages": 0, "attachments": 0,
                         "bytes": 0, "empty": true},
        }))
        .expect("policy");
        policy.fetched_at = Instant::now();
        state.history_policy = Some(policy);
        assert!(text(&render(&state, 120, 40, true)).contains("older than 36h"));
        assert_eq!(state.handle_key(KeyCode::Char('g')), KeyAction::Continue);
        let enabled = |state: &mut LiveState, interval: &str| {
            let form = state.coord_form.as_mut().expect("form");
            assert_eq!(form.fields[1].value, "no");
            form.fields[1].value = "yes".into();
            assert_eq!(form.fields[3].value, "1h");
            form.fields[3].value = interval.into();
        };
        let form = state.coord_form.clone();
        enabled(&mut state, "2h");
        assert_eq!(state.handle_key(KeyCode::Enter), KeyAction::Continue);
        assert!(state.coord_form.as_ref().unwrap().error.contains("daily"));
        state.coord_form = form;
        enabled(&mut state, "1h");
        let pinned = state.coord_form.as_ref().expect("form").channel_id.clone();
        match state.handle_key(KeyCode::Enter) {
            KeyAction::Submit(OperatorAction::HistoryPolicy {
                channel,
                profile,
                older_than_seconds,
                interval_seconds,
                ..
            }) => {
                // What this form does not offer stays as it is.
                assert_eq!(interval_seconds, Some(3_600));
                assert_eq!(older_than_seconds, Some(129_600));
                assert_eq!(channel, pinned);
                assert_ne!(channel, state.snapshot.as_ref().unwrap().channels[0].name);
                assert!(profile.is_none());
            }
            other => panic!("the form must submit: {other:?} {:?}", state.coord_form),
        }
    }

    #[test]
    fn a_channel_with_another_own_agent_stays_after_one_left() {
        for member in [true, false] {
            let mut state = LiveState::default();
            state.apply(snapshot(vec![remote_channel(false)]));
            let leave = OperatorAction::Leave {
                channel: "remote".into(),
                profile: "ops".into(),
                preview_id: "p1".into(),
                proposal_id: None,
            };
            let left = ActionOutcome {
                ok: true,
                message: "Left.".into(),
                channel_id: Some("c1".into()),
                uncertain: false,
                data: Some(serde_json::json!({"still_member": member})),
            };
            state.apply_action(&leave, left);
            assert_eq!(state.hidden_channels.is_empty(), member);
        }
    }

    #[test]
    fn a_channel_that_comes_back_is_shown_again() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![remote_channel(false)]));
        state.hide_channel("c1".into());
        // Read before the change was stored.
        state.apply(snapshot(vec![remote_channel(false)]));
        assert!(state.hidden_channels.contains_key("c1"));
        let mut gone = remote_channel(false);
        gone.detached = true;
        state.apply(snapshot(vec![gone]));
        assert!(state.hidden_channels.contains_key("c1"));
        state.apply(snapshot(vec![remote_channel(false)]));
        assert!(state.hidden_channels.is_empty());
        assert_eq!(state.selected_channel.as_deref(), Some("c1"));
    }

    #[test]
    fn a_role_is_not_reported_as_a_transfer() {
        let told = |action: &str, state: &str| {
            let action = OperatorAction::TransitionApply {
                channel: "remote".into(),
                profile: "ops".into(),
                body: serde_json::json!({"action": action}),
            };
            success_message(&action, Some(&serde_json::json!({"state": state})))
        };
        assert!(
            told("release", "committed").starts_with("Release of the coordinator role committed")
        );
        assert!(told("request", "pending").contains("waits for approval"));
        assert!(told("offer", "pending").starts_with("Transfer sent"));
    }

    /// What Space selects is the line that is marked, however long the list.
    #[test]
    fn a_long_transfer_list_selects_the_marked_line() {
        let id = |group: char, index: usize| format!("00000000-0000-4000-8000-{group}{index:011}");
        let mut value = coordination_value();
        value["assignments"] = (0..20)
            .map(|index| serde_json::json!({"work_id": id('a', index), "revision": 1}))
            .collect();
        value["duties"] = (0..10)
            .map(|index| {
                serde_json::json!({"duty_id": id('d', index), "name": format!("duty-{index}"),
                                   "revision": 1})
            })
            .collect();
        let mut state = LiveState::default();
        state.apply(snapshot(vec![remote_channel(false)]));
        state.view = LiveView::Transfer;
        state.coord = CoordinationView::from_value(&value);
        assert_eq!(state.view_list_len(), 31);
        for index in 0..31 {
            state.handle_key(KeyCode::Char(' '));
            let label = match index {
                0..20 => id('a', index),
                20..30 => format!("duty duty-{} ", index - 20),
                _ => "coordinator role".to_owned(),
            };
            for (width, height) in [(SUPPORTED_WIDTH, SUPPORTED_HEIGHT), (120, 34)] {
                let screen = text(&render(&state, width, height, true));
                assert!(
                    screen.contains(&format!("› [x] {label}")),
                    "{index}: {screen}"
                );
            }
            state.handle_key(KeyCode::Char(' '));
            state.handle_key(KeyCode::Down);
        }
    }

    #[test]
    fn reading_again_keeps_what_was_chosen_for_a_transfer() {
        let id = |group: char, index: usize| format!("00000000-0000-4000-8000-{group}{index:011}");
        let read = |work: &[usize], members: &[&str]| {
            let mut value = coordination_value();
            value["duties"] = serde_json::json!([]);
            value["assignments"] = work
                .iter()
                .map(|index| serde_json::json!({"work_id": id('a', *index), "revision": 1}))
                .collect();
            let member = value["eligible_members"][0].clone();
            value["eligible_members"] = members
                .iter()
                .map(|name| {
                    let mut member = member.clone();
                    member["agent_id"] = serde_json::json!(name);
                    member
                })
                .collect();
            value
        };
        let mut state = LiveState::default();
        state.apply(snapshot(vec![remote_channel(false)]));
        state.view = LiveView::Transfer;
        let answer = |state: &mut LiveState, value: serde_json::Value| {
            state.coord_loading = true;
            state.apply_action(
                &OperatorAction::CoordinationRead {
                    channel: "remote".into(),
                    profile: "ops".into(),
                },
                ActionOutcome {
                    ok: true,
                    message: String::new(),
                    channel_id: None,
                    uncertain: false,
                    data: Some(value),
                },
            );
        };
        answer(&mut state, read(&[1, 2, 3], &["one", "two", "three"]));
        for key in [KeyCode::Down, KeyCode::Char(' '), KeyCode::Char('t')] {
            state.handle_key(key);
        }
        let targets = state.transfer_targets();
        let target = targets[state.transfer_target].agent_id.clone();
        // A new line comes before the marked one, and the members change places.
        answer(&mut state, read(&[0, 1, 2, 3], &["three", "two", "one"]));
        assert_eq!(state.transfer_items()[state.selection], id('a', 2));
        assert!(state.transfer_selection.contains(&id('a', 2)));
        assert_eq!(state.transfer_target_id(), Some(target.clone()));
        assert_eq!(state.action_notice.as_deref(), Some(""));
        let left: Vec<&str> = ["one", "two", "three"]
            .into_iter()
            .filter(|name| *name != target)
            .collect();
        answer(&mut state, read(&[1, 2, 3], &left));
        let told = |state: &LiveState| state.action_notice.clone().unwrap_or_default();
        assert!(told(&state).contains("no longer there"), "another target");
        answer(&mut state, read(&[1, 3], &left));
        assert!(state.transfer_selection.is_empty());
        assert!(told(&state).contains("no longer there"));
        // What was given away is gone because of that.
        state.handle_key(KeyCode::Char(' '));
        assert_eq!(state.transfer_selection.len(), 1);
        state.change_told = true;
        state.action_notice = Some("Transfer committed".into());
        answer(&mut state, read(&[], &left));
        assert!(state.transfer_selection.is_empty());
        assert_eq!(told(&state), "Transfer committed");
    }

    #[test]
    fn another_channel_starts_at_its_first_message() {
        let mut state = LiveState::default();
        let channels = vec![channel("c1", "one", vec![]), channel("c2", "two", vec![])];
        state.apply(snapshot(channels));
        state.message_rows.set(40);
        state.message_scroll = 12;
        state.move_channel(-1);
        assert_eq!(state.message_scroll, 12, "the channel stayed the same");
        state.move_channel(1);
        assert_eq!((state.message_scroll, state.message_rows.get()), (0, 0));
    }

    /// A trim is bound to its preview, so it needs no reading of the policy.
    #[test]
    fn a_confirmed_trim_does_not_wait_for_the_policy() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![remote_channel(false)]));
        state.view = LiveView::History;
        state.history_scope = "server".into();
        state.history_target = Some(("c1".into(), "remote".into(), "ops".into()));
        state.history = HistoryPreviewView::from_value(&serde_json::json!({
            "scope": "server", "cutoff": "2026-01-01T00:00:00Z",
            "preview_id": "00000000-0000-4000-8000-0000000000a1", "threads": 1, "messages": 1, "attachments": 0, "bytes": 1, "empty": false,
            "phrase": "TRIM remote 00000000 1",
        }));
        assert!(state.history.is_some());
        assert!(state.history_policy.is_none());
        state.open_history_trim_confirm();
        let form = state.coord_form.as_mut().expect("the confirmation");
        let CoordFormKind::HistoryTrimConfirm { phrase, .. } = &form.kind else {
            panic!("a trim confirmation was expected");
        };
        form.fields[0].value = phrase.clone();
        assert!(matches!(
            state.handle_key(KeyCode::Enter),
            KeyAction::Submit(OperatorAction::HistoryTrim { .. })
        ));
    }

    fn history_state() -> LiveState {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![remote_channel(false)]));
        state.view = LiveView::History;
        state.history_scope = "server".into();
        state.history_target = Some(("c1".into(), "remote".into(), "ops".into()));
        state
    }

    /// The approval takes longer than a preview stays fresh.
    #[test]
    fn an_approved_trim_is_sent_again_with_the_same_preview() {
        let mut state = history_state();
        let action = OperatorAction::HistoryTrim {
            channel_id: "c1".into(),
            channel: "remote".into(),
            profile: "ops".into(),
            preview_id: "00000000-0000-4000-8000-0000000000a1".into(),
            confirm: "TRIM remote 1".into(),
        };
        let url = "https://comms.example.test/approve/a1";
        let asked = serde_json::json!({"ok": false, "error": {
            "code": "approval_required", "description": "Approve it first.",
            "details": {"approval_url": url},
        }});
        state.apply_action(&action, outcome_from_envelope(&action, &asked));
        assert!(state.action_notice.as_ref().unwrap().contains(url));
        assert!(text(&render(&state, 120, 34, true)).contains(url));
        // There is no fresh preview, and reading another one changes nothing.
        assert!(state.history_preview_is_stale());
        state.handle_key(KeyCode::Char('t'));
        let form = state.coord_form.as_mut().expect("the confirmation");
        form.fields[0].value = "TRIM remote 1".into();
        assert_eq!(
            state.handle_key(KeyCode::Enter),
            KeyAction::Submit(action.clone())
        );
        // The server refused it for good, so the next one starts afresh.
        let refused = serde_json::json!({"ok": false, "error": {
            "code": "stale_preview", "description": "It changed.",
        }});
        state.apply_action(&action, outcome_from_envelope(&action, &refused));
        assert!(state.waiting_trim().is_none());
    }

    #[test]
    fn a_change_the_server_may_have_made_blocks_the_next_one() {
        let action = OperatorAction::Pause;
        let answer = serde_json::json!({"ok": false, "error": {
            "code": "uncertain_outcome", "description": "Nobody knows.",
            "operation_id": "00000000-0000-4000-8000-0000000000b1",
        }});
        let outcome = outcome_from_envelope(&action, &answer);
        assert!(outcome.uncertain);
        assert!(outcome.message.contains("0000000000b1"));
        let answer = serde_json::json!({"ok": false, "error": {"code": "forbidden"}});
        assert!(!outcome_from_envelope(&action, &answer).uncertain);
    }

    #[test]
    fn a_hidden_view_does_not_arm_the_local_removal() {
        let mut state = history_state();
        state.history_scope = "local".into();
        state.history_loading = true;
        state.too_small = true;
        assert_eq!(state.handle_key(KeyCode::Char('f')), KeyAction::Continue);
        assert!(!state.history_apply_after_preview);
        state.too_small = false;
        state.handle_key(KeyCode::Char('f'));
        assert!(state.history_apply_after_preview);
    }

    #[test]
    fn a_receipt_is_shown_only_where_it_was_asked_for() {
        let mut state = history_state();
        state.view = LiveView::Handover;
        let action = OperatorAction::Receipt {
            channel: "another".into(),
            profile: "ops".into(),
            operation_id: "op-1".into(),
        };
        let answer = serde_json::json!({"ok": true, "data": {"operation_id": "op-1"}});
        state.apply_action(&action, outcome_from_envelope(&action, &answer));
        assert!(state.last_receipt.is_none());
    }

    #[test]
    fn a_long_roster_can_be_read_to_its_end() {
        let mut state = history_state();
        state.view = LiveView::Channels;
        let channel = &mut state.snapshot.as_mut().unwrap().channels[0];
        channel.roster = (0..30)
            .map(|index| RosterView {
                agent_id: format!("id-{index}"),
                account_id: "a1".into(),
                device_id: "d1".into(),
                session_id: None,
                agent: format!("agent-{index}"),
                username: "alex".into(),
                hostname: "synthetic".into(),
                kind: "session".into(),
                status: "active".into(),
                tool: None,
                last_seen: None,
            })
            .collect();
        state.show_roster = true;
        let screen = |state: &LiveState| text(&render(state, 64, 20, true));
        assert!(screen(&state).contains("agent-0 "));
        assert!(!screen(&state).contains("agent-29"));
        for _ in 0..80 {
            state.handle_key(KeyCode::Down);
        }
        let last = screen(&state);
        assert!(
            last.contains("agent-29") && last.contains("Bindings"),
            "{last}"
        );
        for _ in 0..80 {
            state.handle_key(KeyCode::Up);
        }
        assert!(screen(&state).contains("agent-0 "));
    }

    /// Where the forms are not drawn, nothing may be changed either.
    #[test]
    fn a_window_that_hides_the_view_blocks_changes() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![remote_channel(false)]));
        for (width, height) in [(64, 20), (63, 20), (64, 19), (80, 18), (62, 20)] {
            let hidden = text(&render(&state, width, height, true)).contains("Resize to 64x20+");
            assert_eq!(
                LiveState::is_too_small(width, height),
                hidden,
                "{width}x{height}"
            );
        }
        assert!(LiveState::is_too_small(80, 18));
    }

    #[test]
    fn a_server_policy_form_shows_the_exact_phrase_and_updates_an_existing_grant() {
        let mut state = LiveState::default();
        let mut channel = remote_channel(false);
        channel.id = "11111111-0000-4000-8000-0000000000c1".to_owned();
        channel.remote_channel_id = Some("00000000-0000-4000-8000-0000000000c1".to_owned());
        channel.name = "pilot".to_owned();
        state.apply(snapshot(vec![channel]));
        state.view = LiveView::History;
        state.history_scope = "server".to_owned();
        state.history_target = Some((
            "11111111-0000-4000-8000-0000000000c1".to_owned(),
            "pilot".to_owned(),
            "ops".to_owned(),
        ));
        let mut policy = HistoryPolicyView::from_value(&serde_json::json!({
            "scope": "server",
            "channel": "pilot",
            "enabled": true,
            "min_age_seconds": 7_776_000,
            "interval_seconds": 604_800,
            "max_batch_threads": 100,
            "max_batch_bytes": 536_870_912,
            "granted_at": "2026-01-01T00:00:00Z",
            "expires_at": "2026-02-01T00:00:00Z",
            "next_due_at": "2026-01-08T00:00:00Z",
            "last_report": {},
            "estimate": {"threads": 0, "messages": 0, "attachments": 0,
                         "bytes": 0, "empty": true},
        }))
        .expect("policy");
        policy.fetched_at = Instant::now();
        state.history_policy = Some(policy);

        assert_eq!(state.handle_key(KeyCode::Char('g')), KeyAction::Continue);
        let form = state.coord_form.as_ref().expect("policy form");
        assert_eq!(
            form.history_policy_phrase().as_deref(),
            Some("POLICY pilot 00000000 90")
        );
        state.coord_form.as_mut().expect("form").fields[6].value =
            "POLICY pilot 00000000 30".to_owned();
        assert_eq!(state.handle_key(KeyCode::Enter), KeyAction::Continue);
        assert!(
            state
                .coord_form
                .as_ref()
                .expect("form")
                .error
                .contains("POLICY pilot 00000000 90")
        );
        state.coord_form.as_mut().expect("form").fields[6].value =
            "POLICY pilot 00000000 90".to_owned();
        let action = state.handle_key(KeyCode::Enter);
        assert!(matches!(
            action,
            KeyAction::Submit(OperatorAction::HistoryPolicy {
                action: HistoryPolicyAction::Update,
                scope,
                ..
            }) if scope == "server"
        ));

        // A revoked row is a new grant, not an update that the server refuses.
        let mut revoked = HistoryPolicyView::from_value(&serde_json::json!({
            "scope": "server",
            "channel": "pilot",
            "enabled": false,
            "min_age_seconds": 7_776_000,
            "interval_seconds": 604_800,
            "max_batch_threads": 100,
            "max_batch_bytes": 536_870_912,
            "granted_at": "2026-01-01T00:00:00Z",
            "expires_at": "2026-02-01T00:00:00Z",
            "revoked_at": "2026-01-02T00:00:00Z",
            "next_due_at": "2026-01-08T00:00:00Z",
            "last_report": {},
            "estimate": {"threads": 0, "messages": 0, "attachments": 0,
                         "bytes": 0, "empty": true},
        }))
        .expect("revoked policy");
        revoked.fetched_at = Instant::now();
        state.history_policy = Some(revoked);
        assert_eq!(state.handle_key(KeyCode::Char('g')), KeyAction::Continue);
        state.coord_form.as_mut().expect("form").fields[1].value = "yes".to_owned();
        state.coord_form.as_mut().expect("form").fields[6].value =
            "POLICY pilot 00000000 90".to_owned();
        let action = state.handle_key(KeyCode::Enter);
        assert!(matches!(
            action,
            KeyAction::Submit(OperatorAction::HistoryPolicy {
                action: HistoryPolicyAction::Grant,
                scope,
                ..
            }) if scope == "server"
        ));

        // A paused policy is re-granted: an update would keep a revoked
        // grantor or an expired expiry and pause again on the next run.
        let mut paused = HistoryPolicyView::from_value(&serde_json::json!({
            "scope": "server",
            "channel": "pilot",
            "enabled": true,
            "min_age_seconds": 7_776_000,
            "interval_seconds": 604_800,
            "max_batch_threads": 100,
            "max_batch_bytes": 536_870_912,
            "granted_at": "2026-01-01T00:00:00Z",
            "expires_at": "2026-02-01T00:00:00Z",
            "next_due_at": "2026-01-08T00:00:00Z",
            "pause_reason": "operator_revoked",
            "last_report": {},
            "estimate": {"threads": 0, "messages": 0, "attachments": 0,
                         "bytes": 0, "empty": true},
        }))
        .expect("paused policy");
        paused.fetched_at = Instant::now();
        state.history_policy = Some(paused);
        assert_eq!(state.handle_key(KeyCode::Char('g')), KeyAction::Continue);
        assert_eq!(
            state.coord_form.as_ref().expect("form").fields[5].value,
            "30"
        );
        state.coord_form.as_mut().expect("form").fields[6].value =
            "POLICY pilot 00000000 90".to_owned();
        let action = state.handle_key(KeyCode::Enter);
        assert!(matches!(
            action,
            KeyAction::Submit(OperatorAction::HistoryPolicy {
                action: HistoryPolicyAction::Grant,
                scope,
                ..
            }) if scope == "server"
        ));
    }

    #[test]
    fn a_stale_history_read_blocks_mutations_but_not_previews_or_reads() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![remote_channel(false)]));
        state.view = LiveView::History;
        state.history_target = Some(("c1".to_owned(), "remote".to_owned(), "ops".to_owned()));
        let stale = Instant::now()
            .checked_sub(COORDINATION_STALE_AFTER + Duration::from_secs(1))
            .expect("backdate");
        state.history = Some(HistoryPreviewView {
            scope: "server".to_owned(),
            channel: "remote".to_owned(),
            cutoff: "2026-01-01T00:00:00Z".to_owned(),
            cutoff_local: None,
            high_water_seq: 3,
            empty: false,
            threads: 1,
            messages: 3,
            attachments: 0,
            bytes: 10,
            estimated_delay_seconds: 0,
            reasons: Vec::new(),
            devices: Vec::new(),
            legal_hold: false,
            held_backups: 0,
            backup_expiry_known: false,
            preview_id: Some("preview".to_owned()),
            expires_at: Some("2026-01-01T00:00:00Z".to_owned()),
            phrase: Some("TRIM pilot c1 1".to_owned()),
            retention_revision: 0,
            last_job_id: Some("job".to_owned()),
            fetched_at: stale,
            local: LifecycleLocalView::default(),
        });
        assert!(state.history_is_stale());
        assert!(state.history_trim_mutation_block().is_some());
        assert!(state.history_policy_mutation_block().is_some());
        // G is a policy mutation: the missing policy read refuses it.
        let action = state.handle_key(KeyCode::Char('g'));
        assert_eq!(action, KeyAction::Continue);
        assert!(
            state
                .action_notice
                .as_deref()
                .unwrap_or("")
                .contains("STALE")
        );
        // L is a read and still starts a fresh preview.
        let action = state.handle_key(KeyCode::Char('l'));
        assert!(matches!(
            action,
            KeyAction::Submit(OperatorAction::HistoryPreview { scope, .. }) if scope == "local"
        ));
        // A fresh preview alone does not clear the policy gate.
        state.history.as_mut().expect("preview").fetched_at = Instant::now();
        assert!(!state.history_preview_is_stale());
        assert!(state.history_policy_is_stale());
        assert!(state.history_is_stale());
        // A fresh policy read for the current local scope clears it.
        let mut policy = HistoryPolicyView::from_value(&serde_json::json!({
            "scope": "local",
            "channel": "pilot",
            "enabled": false,
            "older_than_seconds": 7_776_000,
            "interval_seconds": 604_800,
            "max_batch_threads": 100,
            "max_batch_bytes": 536_870_912,
            "estimate": {"threads": 0, "messages": 0, "attachments": 0,
                         "bytes": 0, "empty": true},
        }))
        .expect("policy");
        policy.fetched_at = Instant::now();
        state.history_policy = Some(policy);
        assert!(!state.history_is_stale());
        assert!(state.history_policy_mutation_block().is_none());
        assert!(state.history_trim_mutation_block().is_none());
    }

    #[test]
    fn a_masked_invitation_is_never_rendered() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![remote_channel(false)]));
        state.handle_key(KeyCode::Char('j'));
        assert_eq!(state.view, LiveView::Join);
        for character in "postquay://secret-value#abcdef".chars() {
            state.handle_key(KeyCode::Char(character));
        }
        let screen = text(&render(&state, 100, 30, true));
        assert!(!screen.contains("secret-value"), "{screen}");
        assert!(!screen.contains("abcdef"), "{screen}");
        assert!(screen.contains('•'), "{screen}");
    }

    #[test]
    fn a_masked_invitation_is_ascii_in_plain_mode() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![remote_channel(false)]));
        state.handle_key(KeyCode::Char('j'));
        state.handle_key(KeyCode::Char('p'));
        let options = ui::RenderOptions {
            plain: true,
            ..ui::RenderOptions::colored(true)
        };
        let screen = text(&render_with(&state, 100, 30, options));
        assert!(screen.is_ascii(), "{screen}");
    }

    /// Whoever waits for a slow server sees that the program does too.
    #[test]
    fn a_lookup_that_takes_time_is_seen() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![remote_channel(false)]));
        join_preview_action(&mut state, "postquay://invite#secret");
        let screen = text(&render(&state, 100, 30, true));
        assert!(screen.contains("Looking up the invitation"), "{screen}");
        assert!(!screen.contains("Paste an invitation"), "{screen}");

        let mut state = LiveState::default();
        state.apply(snapshot(vec![remote_channel(false)]));
        state.coord = CoordinationView::from_value(&coordination_value());
        state.view = LiveView::Transfer;
        state.handle_key(KeyCode::Char(' '));
        let KeyAction::Submit(action) = state.handle_key(KeyCode::Enter) else {
            panic!("the selection must ask for a preview");
        };
        assert!(state.coord_loading);
        state.action_refused(&action, BUSY);
        assert!(!state.coord_loading);

        // Nothing is read for a view whose read failed or never began.
        state.view = LiveView::Updates;
        let screen = text(&render(&state, 100, 30, true));
        assert!(screen.contains("No update state read yet"), "{screen}");
        state.update_loading = true;
        let screen = text(&render(&state, 100, 30, true));
        assert!(screen.contains("Reading local update state"), "{screen}");
    }

    /// What stays unsettled refuses a transfer, so none of it may be missing
    /// without a word.
    #[test]
    fn a_shortened_list_says_so() {
        let mut value = coordination_value();
        let effect = value["uncertain_effects"][0].clone();
        value["uncertain_effects"] = Value::Array(vec![effect; 12]);
        let receipt = value["receipts"][0].clone();
        value["receipts"] = Value::Array(vec![receipt; 9]);
        value["omitted"] = serde_json::json!({
            "uncertain_effects": 5, "receipts": 4, "eligible_members": 3,
            "assignments": 2, "duties": 6, "pending_proposals": 7,
        });
        let mut state = LiveState::default();
        state.apply(snapshot(vec![remote_channel(false)]));
        state.coord = CoordinationView::from_value(&value);
        let mut shown = |view| {
            state.view = view;
            text(&render(&state, 120, 60, true))
        };
        let screen = shown(LiveView::Handover);
        assert!(screen.contains("(read-only)  1-12 of 17"), "{screen}");
        assert_eq!(screen.matches("effect 0000").count(), 12, "{screen}");
        assert_eq!(screen.matches("stand_down").count(), 9, "{screen}");
        assert!(screen.contains("4 more for your agents"), "{screen}");
        assert!(screen.contains("Pending proposals  0 of 7"), "{screen}");
        let screen = shown(LiveView::Coordinator);
        assert!(screen.contains("Eligible members  1-2 of 5"), "{screen}");
        let screen = shown(LiveView::Transfer);
        assert!(screen.contains("transfer  1-2 of 10"), "{screen}");
        assert!(screen.contains("(+3 omitted)"), "{screen}");
        let screen = shown(LiveView::Departure);
        assert!(
            screen.contains("Who takes over your work  1-1 of 4"),
            "{screen}"
        );
        // Transfer and Departure previews also note items omitted past the 8-row cap.
        let mut preview = PreviewView {
            action: "transfer".into(),
            preview_id: "00000000-0000-4000-8000-000000000011".into(),
            expires_at: "2099-01-01T00:00:00Z".into(),
            agent_id: Some("a1".into()),
            successor_agent_id: Some("a2".into()),
            coordinator_disposition: Some("vacant".into()),
            item_count: 10,
            unassigned_count: 0,
            items: (0..9)
                .map(|i| PreviewItem {
                    kind: "duty".into(),
                    id: format!("item-{i}"),
                    revision: 1,
                    current_holder_agent_id: Some("a1".into()),
                })
                .collect(),
            unassigned: Vec::new(),
            required_approvals: Vec::new(),
            warnings: Vec::new(),
            proposal_id: None,
        };
        state.preview = Some(preview.clone());
        state.view = LiveView::Transfer;
        let screen = text(&render(&state, 120, 60, true));
        assert!(screen.contains("+2 more of 10 items"), "{screen}");
        preview.action = "leave".into();
        state.departure = Some(preview);
        state.view = LiveView::Departure;
        let screen = text(&render(&state, 120, 60, true));
        assert!(screen.contains("+2 more of 10 items"), "{screen}");
    }

    /// `live_messages` must pass outer width to `Paragraph::line_count` so
    /// borders and horizontal padding are not subtracted twice.
    #[test]
    fn a_failed_join_preview_drops_the_invitation() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![remote_channel(false)]));
        let action = join_preview_action(&mut state, "postquay://invite#secret");
        assert!(state.pending_join.is_some());
        state.apply_action(
            &action,
            join_outcome(false, "remote_unavailable · retry the preview", None),
        );
        assert!(state.pending_join.is_none());
        assert!(state.join_preview.is_none());
        assert!(state.action_error);
    }

    #[test]
    fn a_join_preview_without_usable_data_drops_the_invitation() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![remote_channel(false)]));
        let action = join_preview_action(&mut state, "postquay://invite#secret");
        state.apply_action(
            &action,
            join_outcome(true, "Preview ready", Some(serde_json::json!({}))),
        );
        assert!(state.pending_join.is_none());
        assert!(state.join_preview.is_none());
        assert!(
            state
                .coord_form
                .as_ref()
                .is_some_and(|form| form.error.contains("no usable data"))
        );
    }

    /// WT58-001: the value is the service's own reply, so a renamed field shows
    /// up here instead of as "unknown" on the screen.
    #[test]
    fn the_join_confirmation_names_what_is_joined() {
        let ready = |value: Value| {
            let mut state = LiveState::default();
            state.apply(snapshot(vec![remote_channel(false)]));
            let action = join_preview_action(&mut state, "postquay://invite#secret");
            state.apply_action(&action, join_outcome(true, "Preview ready", Some(value)));
            state
        };
        let state = ready(join_preview_value());
        let preview = state.join_preview.as_ref().expect("a preview");
        assert_eq!(preview.channel, "second");
        assert_eq!(preview.offered_agent, "builder");
        assert_eq!(preview.inviter, "00000000-0000-4000-8000-0000000000d1");
        assert_eq!(preview.history, "from_join");
        assert_eq!(preview.expires_at, "2026-01-01T00:10:00Z");
        for (width, height) in [(64, 20), (140, 40)] {
            let screen = text(&render(&state, width, height, true));
            for fact in [
                "https://issuer.invalid",
                "second",
                "00000000-0000-4000-8000-0000000000c2",
                "@builder",
                "00000000-0000-4000-8000-0000000000d1",
                "from_join",
                "2026-01-01T00:10:00Z",
                "Type JOIN",
            ] {
                assert!(
                    screen.contains(fact),
                    "{width}×{height} missed {fact}: {screen}"
                );
            }
        }

        // An older server sends no expiry; that is said and does not stop it.
        let mut older = join_preview_value();
        older["expires_at"] = Value::Null;
        let state = ready(older);
        let screen = text(&render(&state, 64, 20, true));
        assert!(
            screen
                .lines()
                .any(|line| line.contains("Expires") && line.contains("unknown")),
            "{screen}"
        );

        // Nobody confirms a channel or agent that is not named.
        for field in ["channel", "agent"] {
            let mut nameless = join_preview_value();
            nameless[field] = Value::Null;
            let state = ready(nameless);
            assert!(state.join_preview.is_none(), "{field}");
            assert!(state.pending_join.is_none(), "{field}");
        }
    }

    #[test]
    fn esc_on_the_join_confirmation_drops_the_invitation() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![remote_channel(false)]));
        let action = join_preview_action(&mut state, "postquay://invite#secret");
        state.apply_action(
            &action,
            join_outcome(true, "Preview ready", Some(join_preview_value())),
        );
        assert!(state.join_preview.is_some());
        assert!(state.pending_join.is_some());
        assert!(matches!(
            state.coord_form.as_ref().map(|form| &form.kind),
            Some(CoordFormKind::JoinConfirm)
        ));
        assert_eq!(state.handle_key(KeyCode::Esc), KeyAction::Continue);
        assert!(state.coord_form.is_none());
        assert!(state.pending_join.is_none());
        assert!(state.join_preview.is_none());
        assert_eq!(state.view, LiveView::Channels);
    }

    #[test]
    fn a_mutation_block_on_join_confirm_keeps_the_question_open() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![remote_channel(false)]));
        let action = join_preview_action(&mut state, "postquay://invite#secret");
        state.apply_action(
            &action,
            join_outcome(true, "Preview ready", Some(join_preview_value())),
        );
        state.action_pending = true;
        for character in "JOIN".chars() {
            state.handle_key(KeyCode::Char(character));
        }
        assert_eq!(state.handle_key(KeyCode::Enter), KeyAction::Continue);
        let form = state.coord_form.as_ref().expect("the question");
        assert!(form.error.contains("still running"), "{}", form.error);
        // The invitation pasted once more does not close the program.
        for character in "postquay://q".chars() {
            assert_eq!(
                state.handle_key(KeyCode::Char(character)),
                KeyAction::Continue
            );
        }
        state.coord_form = None;
        assert_eq!(state.handle_key(KeyCode::Char('q')), KeyAction::Continue);
        assert_eq!(state.view, LiveView::Join);
    }

    /// A change goes on after Esc. What becomes of it is told, and nothing else
    /// on the screen moves.
    #[test]
    fn a_change_that_ends_elsewhere_only_tells_its_result() {
        let mut other = remote_channel(false);
        other.id = "c2".into();
        other.name = "second".into();
        let channels = vec![remote_channel(false), other];
        let start = || {
            let mut state = LiveState::default();
            state.apply(snapshot(channels.clone()));
            state.selected_channel = Some("c1".into());
            state
        };
        let done = |channel_id: &str, data: Value| ActionOutcome {
            channel_id: Some(channel_id.into()),
            message: "Changed.".into(),
            ..answer(data)
        };
        let policy = OperatorAction::HistoryPolicy {
            channel: "remote".into(),
            profile: Some("ops".into()),
            scope: "server".into(),
            action: HistoryPolicyAction::Grant,
            enabled: true,
            older_than_seconds: None,
            interval_seconds: None,
            max_batch_threads: None,
            max_batch_bytes: None,
            expires_in_seconds: None,
            confirm: None,
        };
        let value = serde_json::json!({
            "scope": "server", "channel": "remote", "enabled": true,
            "older_than_seconds": 7_776_000, "interval_seconds": 604_800,
            "max_batch_threads": 100, "max_batch_bytes": 536_870_912,
            "estimate": {"threads": 0, "messages": 0, "attachments": 0,
                         "bytes": 0, "empty": true},
        });
        for moved in [false, true] {
            let mut state = start();
            state.handle_key(KeyCode::Char('z'));
            state.history_scope = "server".into();
            state.action_started(&policy);
            if moved {
                state.handle_key(KeyCode::Esc);
                state.handle_key(KeyCode::Down);
                assert_eq!(state.selected_channel.as_deref(), Some("c2"));
                state.handle_key(KeyCode::Char('z'));
            }
            state.apply_action(&policy, done("c1", value.clone()));
            assert_eq!(state.history_policy.is_none(), moved);
            assert_eq!(state.action_notice.as_deref(), Some("Changed."));
        }

        let stop = OperatorAction::StopChannel {
            name: "remote".into(),
            profile: Some("ops".into()),
        };
        let mut state = start();
        state.action_started(&stop);
        state.handle_key(KeyCode::Down);
        state.apply_action(&stop, done("c1", Value::Null));
        assert_eq!(state.selected_channel.as_deref(), Some("c2"));

        let leave = OperatorAction::Leave {
            channel: "remote".into(),
            profile: "ops".into(),
            preview_id: "p1".into(),
            proposal_id: None,
        };
        let mut state = start();
        state.view = LiveView::Departure;
        state.action_started(&leave);
        state.handle_key(KeyCode::Esc);
        state.handle_key(KeyCode::Down);
        state.handle_key(KeyCode::Char('z'));
        state.apply_action(&leave, done("c1", Value::Null));
        assert_eq!(state.view, LiveView::History);
        assert!(state.hidden_channels.contains_key("c1"));

        // An invitation that is being typed stays.
        let join = OperatorAction::Join {
            profile: "ops".into(),
            invitation: "postquay://invite#secret".into(),
        };
        let mut state = start();
        state.view = LiveView::Join;
        state.action_started(&join);
        state.handle_key(KeyCode::Esc);
        state.handle_key(KeyCode::Char('j'));
        state.apply_action(&join, done("c3", Value::Null));
        state.apply_action(&install(), done("c3", Value::Null));
        assert_eq!(state.view, LiveView::Join);
        assert!(state.coord_form.is_some());
    }

    #[test]
    fn the_successors_come_back_after_a_departure_was_called_off() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![remote_channel(false)]));
        let KeyAction::Submit(read) = state.handle_key(KeyCode::Char('v')) else {
            panic!("the view reads first");
        };
        state.apply_action(&read, answer(coordination_value()));
        let shows_list = |state: &LiveState| {
            text(&render(state, 100, 30, true)).contains("Who takes over your work")
        };
        assert!(shows_list(&state));
        let KeyAction::Submit(preview) = state.handle_key(KeyCode::Enter) else {
            panic!("Enter previews");
        };
        state.apply_action(
            &preview,
            answer(serde_json::json!({
                "preview_id": "00000000-0000-4000-8000-0000000000b1",
                "action": "leave", "expires_at": "2026-01-01T00:05:00Z",
                "items": [], "unassigned": [],
            })),
        );
        assert!(state.coord_form.is_some(), "it asks for LEAVE");
        assert!(!shows_list(&state));
        state.handle_key(KeyCode::Esc);
        assert!(shows_list(&state));
        // A refused preview is told above the list.
        let KeyAction::Submit(preview) = state.handle_key(KeyCode::Enter) else {
            panic!("Enter previews");
        };
        state.apply_action(&preview, join_outcome(false, "refused now", None));
        assert!(shows_list(&state));
        assert!(text(&render(&state, 100, 30, true)).contains("Preview failed"));
    }

    #[test]
    fn a_failed_join_drops_the_invitation_and_preview() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![remote_channel(false)]));
        let preview = join_preview_action(&mut state, "postquay://invite#secret");
        state.apply_action(
            &preview,
            join_outcome(true, "Preview ready", Some(join_preview_value())),
        );
        for character in "JOIN".chars() {
            state.handle_key(KeyCode::Char(character));
        }
        let action = match state.handle_key(KeyCode::Enter) {
            KeyAction::Submit(action @ OperatorAction::Join { .. }) => action,
            _ => panic!("the join confirmation must submit a join"),
        };
        assert!(
            state.pending_join.is_none(),
            "the confirmation takes the invitation"
        );
        assert!(state.join_preview.is_some());
        state.apply_action(
            &action,
            join_outcome(
                false,
                "invalid_invitation · the invitation was refused",
                None,
            ),
        );
        assert!(state.pending_join.is_none());
        assert!(state.join_preview.is_none());
        assert_eq!(state.view, LiveView::Join);
        // The next invitation goes into the field, not to the shortcuts.
        for character in "postquay://q".chars() {
            assert_eq!(
                state.handle_key(KeyCode::Char(character)),
                KeyAction::Continue
            );
        }
        let form = state.coord_form.as_ref().expect("an open field");
        assert_eq!(form.fields[1].value, "postquay://q");
    }

    #[test]
    fn leaving_the_join_view_drops_the_invitation() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![remote_channel(false)]));
        let _ = join_preview_action(&mut state, "postquay://invite#secret");
        assert!(state.pending_join.is_some());
        assert!(state.coord_form.is_none());
        assert_eq!(state.handle_key(KeyCode::Esc), KeyAction::Continue);
        assert_eq!(state.view, LiveView::Channels);
        assert!(state.pending_join.is_none());
        assert!(state.join_preview.is_none());
    }

    #[test]
    fn detach_requires_the_typed_phrase_and_hides_the_channel_after_the_durable_detach() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![
            remote_channel(false),
            channel("c2", "other", vec![]),
        ]));
        state.handle_key(KeyCode::Char('l'));
        assert_eq!(state.view, LiveView::Detach);
        assert_eq!(state.handle_key(KeyCode::Enter), KeyAction::Continue);
        assert!(state.coord_form.is_some());
        for character in "DETACH".chars() {
            state.handle_key(KeyCode::Char(character));
        }
        match state.handle_key(KeyCode::Enter) {
            KeyAction::Submit(OperatorAction::Detach { channel, profile }) => {
                assert_eq!(channel, "remote");
                assert_eq!(profile, "ops");
            }
            other => panic!("the typed detach must submit the durable detach: {other:?}"),
        }
        state.apply_action(
            &OperatorAction::Detach {
                channel: "remote".into(),
                profile: "ops".into(),
            },
            ActionOutcome {
                ok: true,
                message: "Detached remote locally".into(),
                channel_id: Some("c1".into()),
                uncertain: false,
                data: Some(serde_json::json!({"detached": true})),
            },
        );
        assert_eq!(state.view, LiveView::Channels);
        assert!(state.hidden_channels.contains_key("c1"));
        assert_eq!(state.selected_channel.as_deref(), None);
        state.action_notice = None;
        let screen = text(&render(&state, 100, 30, true));
        assert!(screen.contains("other"), "{screen}");
        assert!(!screen.contains("remote"), "{screen}");
    }

    #[test]
    fn a_channel_that_was_left_goes_and_the_notice_stays() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![
            remote_channel(false),
            channel("c2", "other", vec![]),
        ]));
        state.apply_action(
            &OperatorAction::Leave {
                channel: "remote".into(),
                profile: "ops".into(),
                preview_id: "preview".into(),
                proposal_id: None,
            },
            ActionOutcome {
                ok: true,
                message: "Left remote.".into(),
                channel_id: Some("c1".into()),
                uncertain: false,
                data: None,
            },
        );
        assert_eq!(state.selected_channel, None);
        assert!(
            state.pending_action.is_none(),
            "nothing asks about it again"
        );
        let screen = text(&render(&state, 100, 30, true));
        assert!(screen.contains("Left remote."), "{screen}");
    }

    /// Everything a window says is on it, however often its lines wrap.
    #[test]
    fn windows_and_the_channel_summary_make_room_for_wrapped_lines() {
        let mut crowded = remote_channel(false);
        crowded.bindings = vec![BindingView {
            id: "b1".into(),
            agent: "builder".into(),
            root: "/synthetic/workspace".into(),
            root_truncated: false,
            enabled: true,
        }];
        crowded.binding_count = 3;
        crowded.truncated = true;
        crowded.roster = (0..4)
            .map(|index| RosterView {
                agent_id: format!("agent-{index}"),
                agent: format!("agent-with-a-long-name-{index}"),
                kind: "agent".into(),
                account_id: "account".into(),
                username: "synthetic-person".into(),
                hostname: "a-computer-with-quite-a-long-name.example.test".into(),
                device_id: "device".into(),
                session_id: None,
                tool: Some("synthetic-tool".into()),
                status: "active".into(),
                last_seen: Some("2026-01-01T00:00:00Z".into()),
            })
            .collect();
        let mut state = LiveState::default();
        state.apply(snapshot(vec![crowded]));
        for (width, height) in [(110, 34), (150, 40)] {
            let screen = text(&render(&state, width, height, true));
            for shown in ["History truncated", "@builder", "+2 more bindings"] {
                assert!(screen.contains(shown), "{shown} at {width}: {screen}");
            }
        }
        state.show_roster = true;
        for width in [64, 100] {
            let screen = text(&render(&state, width, 24, true));
            assert!(screen.contains("name-3"), "{width}: {screen}");
            assert!(screen.contains("I or Esc close"), "{width}: {screen}");
        }
        state.show_roster = false;
        state.form = Some(FormState {
            kind: FormKind::Bind,
            first: "/synthetic".repeat(18),
            second: "builder".into(),
            field: FormField::First,
            channel_id: Some("c1".into()),
            channel: Some("remote".into()),
            profile: None,
            error: "This folder cannot be used because another agent is already set up in it."
                .into(),
        });
        let screen = text(&render(&state, 64, 24, true));
        assert!(screen.contains("Esc cancel"), "{screen}");
    }

    #[test]
    fn a_wrong_confirmation_phrase_does_not_detach() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![remote_channel(false)]));
        state.handle_key(KeyCode::Char('l'));
        state.handle_key(KeyCode::Enter);
        for character in "DETAC".chars() {
            state.handle_key(KeyCode::Char(character));
        }
        assert_eq!(state.handle_key(KeyCode::Enter), KeyAction::Continue);
        assert!(state.coord_form.is_some());
        assert!(state.hidden_channels.is_empty());
        assert!(
            state
                .coord_form
                .as_ref()
                .is_some_and(|form| form.error.contains("DETACH"))
        );
    }

    #[test]
    fn a_transfer_preview_opens_a_typed_confirmation_and_an_apply_re_reads() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![remote_channel(false)]));
        state.coord = CoordinationView::from_value(&coordination_value());
        state.view = LiveView::Transfer;
        state.selection = 0;
        state.handle_key(KeyCode::Char(' '));
        assert!(
            state
                .transfer_selection
                .contains("00000000-0000-4000-8000-0000000000b1")
        );
        let KeyAction::Submit(action @ OperatorAction::TransitionPreview { .. }) =
            state.handle_key(KeyCode::Enter)
        else {
            panic!("the selection must ask for a preview");
        };
        let preview_data = serde_json::json!({
                    "preview_id": "00000000-0000-4000-8000-0000000000d1",
                    "action": "offer",
                    "expires_at": "2026-01-01T00:10:00Z",
                    "items": [{"kind": "work", "id": "00000000-0000-4000-8000-0000000000b1",
                               "revision": 1,
                               "current_holder_agent_id": "00000000-0000-4000-8000-0000000000a2"}],
                    "will_be_unassigned": [],
                    "coordinator": {"disposition": "vacant"},
                    "required_approvals": ["target"],
                    "warnings": [],
        });
        state.apply_action(
            &action,
            ActionOutcome {
                ok: true,
                message: "Preview ready".into(),
                channel_id: Some("c1".into()),
                uncertain: false,
                data: Some(preview_data.clone()),
            },
        );
        assert!(state.coord_form.is_some());

        // Without a handover message nobody could accept it.
        let mut without = LiveState::default();
        without.apply(snapshot(vec![remote_channel(false)]));
        without.coord = CoordinationView::from_value(&coordination_value());
        without.view = LiveView::Transfer;
        without.handle_key(KeyCode::Char(' '));
        assert!(matches!(
            without.handle_key(KeyCode::Enter),
            KeyAction::Submit(_)
        ));
        let mut data = preview_data.clone();
        data["warnings"] = serde_json::json!(["handover_missing"]);
        without.apply_action(
            &action,
            ActionOutcome {
                ok: true,
                message: "Preview ready".into(),
                channel_id: Some("c1".into()),
                uncertain: false,
                data: Some(data),
            },
        );
        assert!(without.coord_form.is_none());
        let screen = text(&render(&without, 160, 34, true));
        assert!(screen.contains("Not offered"), "{screen}");

        // Who gets what is part of the question, however small the window.
        let target = &state.transfer_targets()[state.transfer_target];
        let small = text(&render(&state, SUPPORTED_WIDTH, SUPPORTED_HEIGHT, true));
        assert!(
            small.contains(&format!("To  @{}", target.agent_name)),
            "{small}"
        );
        assert!(small.contains("1 questions · 0 duties"), "{small}");
        let screen = text(&render(&state, 120, 34, true));
        assert!(screen.contains("TRANSFER"), "{screen}");
        assert!(
            screen.contains("00000000-0000-4000-8000-0000000000b1"),
            "{screen}"
        );

        assert_eq!(state.transfer_selection.len(), 1);
        state.apply_action(
            &OperatorAction::TransitionApply {
                channel: "remote".into(),
                profile: "ops".into(),
                body: serde_json::json!({}),
            },
            ActionOutcome {
                ok: true,
                message: "Transfer committed".into(),
                channel_id: Some("c1".into()),
                uncertain: false,
                data: Some(serde_json::json!({"revision": 3})),
            },
        );
        assert!(state.transfer_selection.is_empty(), "it was offered");
        assert!(matches!(
            state.pending_action,
            Some(OperatorAction::CoordinationRead { .. })
        ));
    }

    #[test]
    fn an_operator_forbidden_response_is_shown_without_mutating_the_view() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![remote_channel(false)]));
        state.view = LiveView::Coordinator;
        state.apply_action(
            &OperatorAction::CoordinationRead {
                channel: "remote".into(),
                profile: "ops".into(),
            },
            ActionOutcome {
                ok: false,
                message: "operator_forbidden · the operator command refused a session".into(),
                channel_id: None,
                uncertain: false,
                data: None,
            },
        );
        assert_eq!(state.view, LiveView::Coordinator);
        assert!(
            state
                .coord_error
                .as_deref()
                .unwrap_or("")
                .contains("operator_forbidden")
        );
        assert!(!state.coord_loading);
    }

    fn lifecycle_status_value(phase: &str) -> Value {
        serde_json::json!({
            "channel_id": "c1",
            "channel": "remote",
            "profile": "ops",
            "profile_id": "00000000-0000-4000-8000-0000000000a1",
            "generation": 2,
            "phase": phase,
            "archived_at": "2026-01-01T00:00:00Z",
            "restore_deadline": "2026-01-08T00:00:00Z",
            "preview_revision": 1,
            "archived_generation": 2,
            "coordinator": {
                "holder_agent_id": "00000000-0000-4000-8000-0000000000a2",
                "revision": 2,
            },
            "devices": [
                {"device_id": "00000000-0000-4000-8000-0000000000d1",
                 "last_seen_at": "2025-12-31T00:00:00Z", "unconfirmed": true},
                {"device_id": "00000000-0000-4000-8000-0000000000d2",
                 "last_seen_at": "2026-01-02T00:00:00Z", "unconfirmed": false},
            ],
            "unconfirmed_devices": 1,
            "pending_invitations": 1,
            "local": {"queued": 2, "uncertain": 0, "held": 1,
                      "spool_bytes": 4096, "barriers": ["stale_generation"]},
            "last_audit": {"action": "archive", "created_at": "2026-01-01T00:00:00Z"},
            "purge_job": {
                "job_id": "00000000-0000-4000-8000-0000000000f1",
                "phase": "draining",
                "outcome": null,
                "error_class": null,
                "completed_at": null,
            },
            "residual": {
                "live_rows": 0, "staged_bytes": 0, "payload_files": 0,
                "open_file_handles": 0, "held_backups": {"count": 1},
                "sqlite_free_pages": 12, "wal_bytes": 4096,
                "snapshots": "unknown", "off_host_backups": "unknown",
            },
        })
    }

    fn lifecycle_preview_value(action: &str, phase: &str) -> Value {
        serde_json::json!({
            "channel_id": "c1",
            "channel": "remote",
            "profile": "ops",
            "profile_id": "00000000-0000-4000-8000-0000000000a1",
            "action": action,
            "phase": phase,
            "generation": 2,
            "preview_revision": 2,
            "ticket_id": "00000000-0000-4000-8000-0000000000t1",
            "expires_at": "2026-01-01T00:05:00Z",
            "phrase": format!("{} remote c1", action.to_ascii_uppercase()),
            "impact": {
                "participants": 2, "agents": 2, "messages": 4, "bytes": 1024,
                "uploads_in_progress": 0, "active_claims": 0, "active_leases": 0,
                "pending_invitations": 1,
                "devices": [
                    {"device_id": "00000000-0000-4000-8000-0000000000d1",
                     "last_seen_at": "2025-12-31T00:00:00Z", "unconfirmed": true},
                ],
                "earliest_purge_at": "2026-01-08T00:00:00Z",
                "legal_hold": false,
                "retention_until": null,
                "second_approver_required": false,
                "backup_expiry": null,
                "backup_expiry_known": false,
                "backup_in_progress": false,
                "open_streams": 0,
            },
            "local": {"queued": 0, "uncertain": 0, "held": 0,
                      "spool_bytes": 0, "barriers": []},
        })
    }

    fn lifecycle_outcome(ok: bool, data: Option<Value>) -> ActionOutcome {
        ActionOutcome {
            ok,
            message: if ok {
                "Lifecycle read".into()
            } else {
                "remote_unavailable · offline".into()
            },
            channel_id: Some("c1".into()),
            uncertain: false,
            data,
        }
    }

    #[test]
    fn y_opens_the_lifecycle_screen_and_a_o_p_only_preview() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![remote_channel(false)]));
        assert_eq!(
            state.handle_key(KeyCode::Char('y')),
            KeyAction::Submit(OperatorAction::LifecycleStatus {
                channel: "remote".into(),
                profile: "ops".into(),
            })
        );
        assert_eq!(state.view, LiveView::Lifecycle);
        state.apply_action(
            &OperatorAction::LifecycleStatus {
                channel: "remote".into(),
                profile: "ops".into(),
            },
            lifecycle_outcome(true, Some(lifecycle_status_value("open"))),
        );
        let status = state.lifecycle.as_ref().expect("lifecycle read");
        assert_eq!(status.phase, "open");
        assert_eq!(status.unconfirmed_devices, 1);
        assert_eq!(status.pending_invitations, 1);
        assert_eq!(status.local.queued, 2);
        assert!(matches!(
            state.pending_action,
            Some(OperatorAction::JobStatus { .. })
        ));
        state.pending_action = None;
        let screen = text(&render(&state, 120, 40, true));
        assert!(screen.contains("Y · LIFECYCLE"), "{screen}");
        assert!(
            screen.contains("STALE") || screen.contains("Fresh"),
            "{screen}"
        );
        assert!(screen.contains("unconfirmed"), "{screen}");
        assert!(screen.contains("snapshots unknown"), "{screen}");
        assert!(screen.contains("off-host unknown"), "{screen}");

        // A previews archive; it never submits the action itself.
        match state.handle_key(KeyCode::Char('a')) {
            KeyAction::Submit(OperatorAction::LifecyclePreview { action, .. }) => {
                assert_eq!(action, "archive")
            }
            other => panic!("archive must preview first: {other:?}"),
        }
        state.apply_action(
            &OperatorAction::LifecyclePreview {
                channel: "remote".into(),
                profile: "ops".into(),
                action: "archive".into(),
            },
            lifecycle_outcome(true, Some(lifecycle_preview_value("archive", "open"))),
        );
        let preview = state.lifecycle_preview.as_ref().expect("preview");
        assert_eq!(preview.action, "archive");
        assert!(state.coord_form.is_some());
        let screen = text(&render(&state, 120, 40, true));
        assert!(screen.contains("ARCHIVE remote c1"), "{screen}");
        assert!(screen.contains("CONFIRM · ARCHIVE"), "{screen}");
        assert!(screen.contains("Phrase"), "{screen}");
    }

    #[test]
    fn z_opens_the_history_screen_and_renders_only_a_content_free_preview() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![remote_channel(false)]));
        assert_eq!(
            state.handle_key(KeyCode::Char('z')),
            KeyAction::Submit(OperatorAction::HistoryPreview {
                channel: "c1".into(),
                profile: "ops".into(),
                scope: "local".into(),
            })
        );
        assert_eq!(state.view, LiveView::History);
        assert!(state.history_loading);
        state.apply_action(
            &OperatorAction::HistoryPreview {
                channel: "c1".into(),
                profile: "ops".into(),
                scope: "local".into(),
            },
            ActionOutcome {
                ok: true,
                message: "local retention preview".into(),
                channel_id: Some("c1".into()),
                uncertain: false,
                data: Some(serde_json::json!({
                    "scope": "local",
                    "channel": "remote",
                    "cutoff": "2026-01-01T00:00:00Z",
                    "cutoff_local": "2026-01-01T01:00:00+01:00",
                    "high_water_seq": 9,
                    "empty": false,
                    "counts": {"threads": 2, "messages": 5, "attachments": 1, "bytes": 2048},
                    "reasons": {"open": 1, "recent_activity": 2, "active_claim": 0},
                    "estimated_delay_seconds": 1,
                    "devices": [
                        {"device_id": "00000000-0000-4000-8000-0000000000d1",
                         "last_seen_at": "2025-12-31T00:00:00Z", "unconfirmed": true}
                    ],
                    "legal_hold": false,
                    "held_backups": 0,
                    "backup_expiry": null,
                    "backup_expiry_known": false,
                    "preview_id": "00000000-0000-4000-8000-0000000000p1",
                    "expires_at": "2026-01-01T00:15:00Z",
                    "phrase": null,
                    "retention_revision": 0,
                    "local": {"queued": 2, "uncertain": 0, "held": 1,
                              "spool_bytes": 4096, "barriers": ["stale_generation"]},
                })),
            },
        );
        assert!(!state.history_loading);
        let preview = state.history.as_ref().expect("history preview");
        assert_eq!(preview.threads, 2);
        assert_eq!(preview.bytes, 2048);
        assert_eq!(
            preview
                .reasons
                .iter()
                .find(|(r, _)| r == "open")
                .map(|(_, c)| *c),
            Some(1)
        );
        assert_eq!(preview.devices.len(), 1);
        assert!(preview.devices[0].unconfirmed);
        let screen = text(&render(&state, 120, 40, true));
        assert!(screen.contains("Z · HISTORY"), "{screen}");
        assert!(screen.contains("Cutoff"), "{screen}");
        assert!(screen.contains("2026-01-01T00:00:00Z"), "{screen}");
        assert!(screen.contains("open 1"), "{screen}");
        assert!(screen.contains("recent_activity 2"), "{screen}");
        assert!(screen.contains("unconfirmed"), "{screen}");
        assert!(screen.contains("2 threads · 5 messages"), "{screen}");
        assert!(
            screen.contains("F removes the previewed text"),
            "the footer names what F does: {screen}"
        );

        // S previews the server scope without submitting an action.
        match state.handle_key(KeyCode::Char('s')) {
            KeyAction::Submit(OperatorAction::HistoryPreview { scope, .. }) => {
                assert_eq!(scope, "server")
            }
            other => panic!("server preview expected: {other:?}"),
        }
        // Esc closes and clears the preview.
        state.handle_key(KeyCode::Esc);
        assert_eq!(state.view, LiveView::Channels);
        assert!(state.history.is_none());
    }

    #[test]
    fn f_previews_then_applies_a_local_trim_without_rendering_content() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![remote_channel(false)]));
        assert!(matches!(
            state.handle_key(KeyCode::Char('z')),
            KeyAction::Submit(OperatorAction::HistoryPreview { .. })
        ));
        // F applies the preview already in flight instead of replacing its
        // ticket with a second preview.
        assert!(matches!(
            state.handle_key(KeyCode::Char('f')),
            KeyAction::Continue
        ));
        assert!(state.history_apply_after_preview);
        // Once the preview settles, F starts a fresh local preview.
        state.history_loading = false;
        match state.handle_key(KeyCode::Char('f')) {
            KeyAction::Submit(OperatorAction::HistoryPreview { scope, .. }) => {
                assert_eq!(scope, "local")
            }
            other => panic!("F must preview local first: {other:?}"),
        }
        assert!(state.history_apply_after_preview);
        state.history_loading = true;
        let preview_id = "00000000-0000-4000-8000-0000000000f1".to_owned();
        state.apply_action(
            &OperatorAction::HistoryPreview {
                channel: "c1".into(),
                profile: "ops".into(),
                scope: "local".into(),
            },
            ActionOutcome {
                ok: true,
                message: "local retention preview".into(),
                channel_id: Some("c1".into()),
                uncertain: false,
                data: Some(serde_json::json!({
                    "scope": "local",
                    "channel": "remote",
                    "cutoff": "2026-01-01T00:00:00Z",
                    "cutoff_local": null,
                    "high_water_seq": 9,
                    "empty": false,
                    "counts": {"threads": 2, "messages": 5, "attachments": 1, "bytes": 2048},
                    "reasons": {"open": 1, "recent_activity": 2},
                    "estimated_delay_seconds": 1,
                    "devices": [],
                    "legal_hold": false,
                    "held_backups": 0,
                    "backup_expiry": null,
                    "backup_expiry_known": false,
                    "preview_id": preview_id,
                    "expires_at": "2026-01-01T00:15:00Z",
                    "phrase": null,
                    "retention_revision": 0,
                    "local": {"queued": 0, "uncertain": 0, "held": 0,
                              "spool_bytes": 0, "barriers": []},
                })),
            },
        );
        assert!(!state.history_apply_after_preview);
        match state.pending_action.clone() {
            Some(OperatorAction::HistoryApply { preview_id: id }) => {
                assert_eq!(id, preview_id)
            }
            other => panic!("apply expected after preview: {other:?}"),
        }
        state.pending_action = None;
        state.apply_action(
            &OperatorAction::HistoryApply {
                preview_id: preview_id.clone(),
            },
            ActionOutcome {
                ok: true,
                message: "local trim applied".into(),
                channel_id: Some("c1".into()),
                uncertain: false,
                data: Some(serde_json::json!({
                    "scope": "local",
                    "channel": "remote",
                    "state": "completed",
                    "counts": {
                        "threads": 2, "messages": 5, "attachments": 1,
                        "files": 1, "bytes": 2048
                    },
                    "cache_bytes_remaining": 0,
                    "sqlite_free_pages": 12,
                    "wal_bytes": 4096,
                })),
            },
        );
        let applied = state.history_apply_result.as_ref().expect("apply result");
        assert_eq!(applied.state, "completed");
        assert_eq!(applied.bytes, 2048);
        assert_eq!(applied.files, 1);
        assert_eq!(applied.cache_bytes_remaining, 0);
        let screen = text(&render(&state, 120, 40, true));
        assert!(screen.contains("Applied"), "{screen}");
        assert!(screen.contains("2 threads"), "{screen}");
        assert!(screen.contains("Cache"), "{screen}");
        assert!(screen.contains("F previews local"), "{screen}");
        // No body, subject, attachment name or path is rendered.
        assert!(!screen.contains("synthetic body"), "{screen}");
        assert!(!screen.contains("evidence.bin"), "{screen}");
        assert!(!screen.contains("/cache/"), "{screen}");
    }

    /// What was asked for last is shown, also when a change ends after it.
    #[test]
    fn a_local_apply_leaves_the_server_view_alone() {
        for ok in [true, false] {
            let mut state = LiveState::default();
            state.apply(snapshot(vec![remote_channel(false)]));
            state.handle_key(KeyCode::Char('z'));
            state.history_scope = "local".to_owned();
            state.history_target = Some(("c1".into(), "remote".into(), "ops".into()));
            state.pending_action = None;
            state.preview_history("server");
            let server_policy = state.pending_action.clone();
            assert!(matches!(
                &server_policy,
                Some(OperatorAction::HistoryPolicyStatus { scope, .. }) if scope == "server"
            ));
            state.apply_action(
                &OperatorAction::HistoryApply {
                    preview_id: "00000000-0000-4000-8000-0000000000a1".into(),
                },
                ActionOutcome {
                    ok,
                    message: "local history apply".into(),
                    channel_id: Some("c1".into()),
                    uncertain: false,
                    data: Some(serde_json::json!({
                        "state": "completed",
                        "counts": {
                            "threads": 2, "messages": 5, "attachments": 1,
                            "files": 1, "bytes": 2048
                        },
                        "cache_bytes_remaining": 0,
                        "sqlite_free_pages": 12,
                        "wal_bytes": 4096,
                    })),
                },
            );
            assert_eq!(state.history_apply_result.is_some(), ok);
            assert_eq!(state.pending_action, server_policy);
            assert!(state.history_loading, "the preview is still on its way");
            assert!(state.history_error.is_none());
            assert!(state.action_notice.is_some(), "its end is told");
        }
    }

    #[test]
    fn f_never_applies_a_server_preview_ticket() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![remote_channel(false)]));
        assert!(matches!(
            state.handle_key(KeyCode::Char('z')),
            KeyAction::Submit(OperatorAction::HistoryPreview { .. })
        ));
        // Opening History also queues the local policy read; this test is about
        // the apply action, so clear that independent pending read.
        state.pending_action = None;
        // A server preview is in flight; F must not claim its ticket for a
        // local apply, because the daemon's local store does not hold it.
        state.history_loading = true;
        state.history_scope = "server".to_owned();
        assert!(matches!(
            state.handle_key(KeyCode::Char('f')),
            KeyAction::Continue
        ));
        assert!(!state.history_apply_after_preview);
        assert!(state.action_error);
        // Even a stale flag never turns a server result into an apply.
        state.history_apply_after_preview = true;
        state.apply_action(
            &OperatorAction::HistoryPreview {
                channel: "remote".into(),
                profile: "ops".into(),
                scope: "server".into(),
            },
            ActionOutcome {
                ok: true,
                message: "server retention preview".into(),
                channel_id: Some("c1".into()),
                uncertain: false,
                data: Some(serde_json::json!({
                    "scope": "server",
                    "channel": "remote",
                    "cutoff": "2026-01-01T00:00:00Z",
                    "counts": {"threads": 1, "messages": 2, "attachments": 0, "bytes": 0},
                    "preview_id": "00000000-0000-4000-8000-0000000000f2",
                    "phrase": "TRIM 00000000 1",
                })),
            },
        );
        assert!(!state.history_apply_after_preview);
        assert!(state.pending_action.is_none());
        assert_eq!(
            state.history.as_ref().map(|preview| preview.scope.as_str()),
            Some("server")
        );
    }

    #[test]
    fn a_stale_lifecycle_read_blocks_mutations_but_not_r() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![remote_channel(false)]));
        state.view = LiveView::Lifecycle;
        state.lifecycle_target = Some(("c1".into(), "remote".into(), "ops".into()));
        state.apply_action(
            &OperatorAction::LifecycleStatus {
                channel: "remote".into(),
                profile: "ops".into(),
            },
            lifecycle_outcome(true, Some(lifecycle_status_value("archived"))),
        );
        state.pending_action = None;
        if let Some(status) = state.lifecycle.as_mut() {
            status.fetched_at = Instant::now() - Duration::from_secs(31);
        }
        assert!(state.lifecycle_is_stale());
        assert!(state.lifecycle_mutation_block().is_some());
        assert_eq!(state.handle_key(KeyCode::Char('a')), KeyAction::Continue);
        assert!(
            state
                .action_notice
                .as_deref()
                .unwrap_or("")
                .contains("STALE")
        );
        assert!(state.lifecycle_preview.is_none());
        // A read is still allowed and clears the stale gate.
        assert_eq!(
            state.handle_key(KeyCode::Char('r')),
            KeyAction::Submit(OperatorAction::LifecycleStatus {
                channel: "remote".into(),
                profile: "ops".into(),
            })
        );
        let screen = text(&render(&state, 120, 40, true));
        assert!(screen.contains("STALE"), "{screen}");
    }

    #[test]
    fn a_lifecycle_action_needs_the_exact_phrase_and_never_auto_fills() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![remote_channel(false)]));
        state.view = LiveView::Lifecycle;
        state.lifecycle_target = Some(("c1".into(), "remote".into(), "ops".into()));
        state.apply_action(
            &OperatorAction::LifecycleStatus {
                channel: "remote".into(),
                profile: "ops".into(),
            },
            lifecycle_outcome(true, Some(lifecycle_status_value("archived"))),
        );
        state.pending_action = None;
        state.apply_action(
            &OperatorAction::LifecyclePreview {
                channel: "remote".into(),
                profile: "ops".into(),
                action: "purge".into(),
            },
            lifecycle_outcome(true, Some(lifecycle_preview_value("purge", "archived"))),
        );
        // The form starts empty; Enter with an empty field is refused.
        assert_eq!(state.handle_key(KeyCode::Enter), KeyAction::Continue);
        let form = state.coord_form.as_ref().expect("confirmation form");
        assert_eq!(form.fields[0].value, "");
        assert!(form.error.contains("Type PURGE remote c1"));
        // A wrong phrase is refused.
        for character in "PURGE remote nope".chars() {
            state.handle_key(KeyCode::Char(character));
        }
        assert_eq!(state.handle_key(KeyCode::Enter), KeyAction::Continue);
        assert!(
            state
                .coord_form
                .as_ref()
                .expect("form")
                .error
                .contains("exactly")
        );
        // The exact phrase submits the server action.
        state.coord_form.as_mut().expect("form").fields[0].value = "PURGE remote c1".into();
        match state.handle_key(KeyCode::Enter) {
            KeyAction::Submit(OperatorAction::LifecycleAction {
                action,
                ticket,
                confirm,
                ..
            }) => {
                assert_eq!(action, "purge");
                assert_eq!(ticket, "00000000-0000-4000-8000-0000000000t1");
                assert_eq!(confirm, "PURGE remote c1");
            }
            other => panic!("the exact phrase must submit the action: {other:?}"),
        }
        state.apply_action(
            &OperatorAction::LifecycleAction {
                channel: "remote".into(),
                profile: "ops".into(),
                action: "purge".into(),
                ticket: "00000000-0000-4000-8000-0000000000t1".into(),
                confirm: "PURGE remote c1".into(),
            },
            lifecycle_outcome(
                true,
                Some(serde_json::json!({
                    "state": "purging",
                    "job_id": "00000000-0000-4000-8000-0000000000f1",
                    "generation": 3,
                    "phase": "requested",
                })),
            ),
        );
        assert!(state.lifecycle_preview.is_none());
        assert_eq!(
            state.lifecycle.as_ref().map(|status| status.phase.as_str()),
            Some("purging")
        );
        assert!(matches!(
            state.pending_action,
            Some(OperatorAction::LifecycleStatus { .. })
        ));
    }

    #[test]
    fn live_detach_is_persistent_and_demo_keys_are_no_ops() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![remote_channel(false)]));
        // The demo's archive, restore and advance keys do nothing in the live
        // channel list; P remains pause, never purge. R is the live refresh.
        for key in ['d', 'g', 'k', 'A'] {
            assert_eq!(state.handle_key(KeyCode::Char(key)), KeyAction::Continue);
        }
        assert_eq!(state.handle_key(KeyCode::Char('r')), KeyAction::Refresh);
        assert_eq!(
            state.handle_key(KeyCode::Char('p')),
            KeyAction::Submit(OperatorAction::Pause)
        );
        assert!(state.lifecycle.is_none());
        assert!(state.lifecycle_preview.is_none());

        assert_eq!(state.handle_key(KeyCode::Char('l')), KeyAction::Continue);
        assert_eq!(state.view, LiveView::Detach);
        assert_eq!(state.handle_key(KeyCode::Enter), KeyAction::Continue);
        assert!(state.coord_form.is_some());
        for character in "DETACH".chars() {
            state.handle_key(KeyCode::Char(character));
        }
        match state.handle_key(KeyCode::Enter) {
            KeyAction::Submit(OperatorAction::Detach { channel, profile }) => {
                assert_eq!(channel, "remote");
                assert_eq!(profile, "ops");
            }
            other => panic!("the typed detach must submit the durable detach: {other:?}"),
        }
        state.apply_action(
            &OperatorAction::Detach {
                channel: "remote".into(),
                profile: "ops".into(),
            },
            ActionOutcome {
                ok: true,
                message: "Detached remote locally".into(),
                channel_id: Some("c1".into()),
                uncertain: false,
                data: Some(serde_json::json!({"detached": true})),
            },
        );
        assert_eq!(state.view, LiveView::Channels);
        assert!(state.hidden_channels.contains_key("c1"));
    }

    #[test]
    fn help_overlay_is_text_only_and_suppresses_global_keys_in_forms() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![channel(
            "c1",
            "cleanroom",
            vec![thread("t1", "one")],
        )]));
        assert_eq!(state.handle_key(KeyCode::Char('?')), KeyAction::Continue);
        assert!(state.show_help);
        // Q is a global shortcut; it stays suppressed while help is open.
        assert_eq!(state.handle_key(KeyCode::Char('q')), KeyAction::Continue);
        assert!(state.show_help);
        let screen = text(&render(&state, 64, 20, true));
        for needle in [
            "POSTQUAY HELP",
            "TRANSFER",
            "LEAVE",
            "DETACH",
            "ARCHIVE <name> <id8>",
            "TRIM <name> <id8> <count>",
        ] {
            assert!(
                screen.contains(needle),
                "help missing {needle:?}:\n{screen}"
            );
        }
        // The last line is there in the smallest window, whatever the view.
        for view in [
            LiveView::Channels,
            LiveView::Coordinator,
            LiveView::Handover,
            LiveView::Transfer,
            LiveView::Join,
            LiveView::Departure,
            LiveView::Detach,
            LiveView::Lifecycle,
            LiveView::History,
            LiveView::Wake,
            LiveView::Updates,
        ] {
            state.view = view;
            let screen = text(&render(&state, 64, 20, true));
            for line in ["path or token is shown", "inside a form"] {
                assert!(screen.contains(line), "{view:?} {line}: {screen}");
            }
        }
        state.view = LiveView::Channels;
        assert!(
            !screen.contains("synthetic body"),
            "the help overlay rendered content:\n{screen}"
        );
        assert_eq!(state.handle_key(KeyCode::Esc), KeyAction::Continue);
        assert!(!state.show_help);

        // `?` inside a form is a typed character, never the help key.
        assert_eq!(state.handle_key(KeyCode::Char('n')), KeyAction::Continue);
        assert!(state.form.is_some());
        assert_eq!(state.handle_key(KeyCode::Char('?')), KeyAction::Continue);
        assert!(!state.show_help);
        assert_eq!(state.form.as_ref().expect("form").first, "?");
        assert_eq!(state.handle_key(KeyCode::Esc), KeyAction::Continue);
        assert!(state.form.is_none());
    }

    #[test]
    fn confirmation_pinned_across_refresh() {
        let cleanroom = channel("c1", "cleanroom", vec![thread("t1", "one")]);
        let other = channel("c2", "other", vec![]);
        let mut state = LiveState::default();
        state.apply(snapshot(vec![cleanroom.clone(), other.clone()]));

        let form = || CoordForm {
            kind: CoordFormKind::DetachConfirm,
            fields: vec![CoordField {
                label: "Type DETACH",
                value: "DETACH".to_owned(),
                masked: false,
            }],
            focus: 0,
            channel_id: "c1".to_owned(),
            channel_name: "cleanroom".to_owned(),
            profile: "ops".to_owned(),
            error: String::new(),
        };
        state.coord_form = Some(form());

        // A refresh reorders rows and renames the pinned channel. The form
        // keeps its immutable ID, its typed phrase and its original name.
        let mut renamed = cleanroom.clone();
        renamed.name = "renamed".to_owned();
        state.apply(snapshot(vec![other.clone(), renamed.clone()]));
        let pinned = state.coord_form.as_ref().expect("form");
        assert_eq!(pinned.channel_id, "c1");
        assert_eq!(pinned.channel_name, "cleanroom");
        assert_eq!(pinned.fields[0].value, "DETACH");
        assert_eq!(state.handle_key(KeyCode::Enter), KeyAction::Continue);
        assert!(
            state
                .coord_form
                .as_ref()
                .expect("form")
                .error
                .contains("identity changed"),
            "a renamed target was not refused"
        );

        // A vanished target is refused before any IPC command is sent.
        state.apply(snapshot(vec![other.clone()]));
        state.coord_form = Some(form());
        assert_eq!(state.handle_key(KeyCode::Enter), KeyAction::Continue);
        assert!(
            state
                .coord_form
                .as_ref()
                .expect("form")
                .error
                .contains("no longer available"),
            "a vanished target was not refused"
        );

        // The unchanged channel still submits its pinned immutable ID.
        state.apply(snapshot(vec![cleanroom.clone()]));
        state.coord_form = Some(form());
        match state.handle_key(KeyCode::Enter) {
            KeyAction::Submit(OperatorAction::Detach { channel, profile }) => {
                assert_eq!(channel, "cleanroom");
                assert_eq!(profile, "ops");
            }
            other => panic!("the pinned confirmation did not submit: {other:?}"),
        }
    }

    /// The own agent is in the list too, and the list is read again all the time.
    #[test]
    fn the_role_is_offered_to_the_marked_agent_and_no_other() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![remote_channel(false)]));
        state.view = LiveView::Coordinator;
        let mut coord = CoordinationView::from_value(&coordination_value()).expect("view");
        coord.can_grant = true;
        let member = |id: &str, name: &str| EligibleView {
            agent_id: id.to_owned(),
            agent_name: name.to_owned(),
            session_status: "active".to_owned(),
        };
        let mine = "00000000-0000-4000-8000-0000000000a2";
        coord.self_agent_id = Some(mine.to_owned());
        coord.eligible = vec![
            member("00000000-0000-4000-8000-0000000000a1", "api"),
            member(mine, "web"),
        ];
        state.coord = Some(coord);
        state.selection = 1;
        let marked = state.marked_id();
        assert_eq!(state.position_of(marked.as_deref()), 1);
        state.open_grant_form();
        let form = state.coord_form.as_ref().expect("form");
        assert_eq!(form.fields[0].value, mine);
        let screen = text(&render_with(&state, 100, 30, ui::RenderOptions::plain()));
        assert!(screen.contains("@web"), "{screen}");
    }

    #[test]
    fn a_server_named_confirmation_stays_pinned_to_the_local_id() {
        let mut channel = remote_channel(false);
        channel.name = "local-binding".to_owned();
        let mut state = LiveState::default();
        state.apply(snapshot(vec![channel]));
        state.coord = CoordinationView::from_value(&coordination_value());
        state.coord_form = Some(CoordForm {
            kind: CoordFormKind::Grant,
            fields: vec![CoordField {
                label: "Target agent",
                value: "00000000-0000-4000-8000-0000000000a1".to_owned(),
                masked: false,
            }],
            focus: 0,
            channel_id: "c1".to_owned(),
            channel_name: "remote".to_owned(),
            profile: "ops".to_owned(),
            error: String::new(),
        });
        match state.handle_key(KeyCode::Enter) {
            KeyAction::Submit(OperatorAction::CoordinationGrant {
                channel, profile, ..
            }) => {
                assert_eq!(channel, "remote");
                assert_eq!(profile, "ops");
            }
            other => panic!("the server-named confirmation did not submit: {other:?}"),
        }
    }

    #[test]
    fn plain_mode_and_one_pane_layout_keep_widths_and_key_bars_distinct() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![channel(
            "c1",
            "東京e\u{301}",
            vec![thread("t1", "one")],
        )]));

        let compact = text(&render_with(&state, 64, 20, ui::RenderOptions::plain()));
        assert!(compact.contains("東"), "{compact}");
        assert!(compact.contains("京"), "{compact}");
        for glyph in ['┌', '┐', '└', '┘', '│', '─', '▸', '▏'] {
            assert!(
                !compact.contains(glyph),
                "plain mode kept box glyph {glyph:?}"
            );
        }
        let compact_bar = compact
            .lines()
            .find(|line| line.contains("Q Detach"))
            .expect("compact action bar");
        assert!(compact_bar.contains("Tab Pane"), "{compact_bar}");
        assert!(
            !compact.contains("^v Channel"),
            "the compact bar was not compact:\n{compact}"
        );

        let narrow = text(&render_with(&state, 80, 24, ui::RenderOptions::plain()));
        assert!(narrow.contains("Tab Pane"), "{narrow}");
        assert!(
            !narrow.contains("^v Channel"),
            "the 80x24 bar was not compact:\n{narrow}"
        );

        let full = text(&render_with(&state, 100, 30, ui::RenderOptions::plain()));
        assert!(full.contains("^v Channel"), "{full}");
        assert!(full.contains("U Resume"), "{full}");
        assert!(full.contains("Q Detach"), "{full}");
    }

    /// Two wide characters and a combined one take five cells.
    #[test]
    fn what_follows_a_wide_name_stays_in_its_column() {
        let draw = |name: &str| {
            let mut state = LiveState::default();
            state.apply(snapshot(vec![channel("c1", name, vec![])]));
            render_with(&state, 100, 30, ui::RenderOptions::plain())
        };
        let wide = draw("東京e\u{301}");
        let plain = draw("abcde");
        let mut found = 0;
        for y in 0..30 {
            let row: Vec<&str> = (0..100).map(|x| plain[(x, y)].symbol()).collect();
            let Some(at) = row.windows(5).position(|cells| cells.concat() == "abcde") else {
                continue;
            };
            found += 1;
            assert_eq!(wide[(at as u16, y)].symbol(), "東");
            assert_eq!(wide[(at as u16 + 4, y)].symbol(), "e\u{301}");
            for x in at as u16 + 5..100 {
                assert_eq!(wide[(x, y)].symbol(), plain[(x, y)].symbol(), "{x} {y}");
            }
        }
        assert!(found > 0);
    }

    #[test]
    fn settings_updates_reads_locally_and_never_starts_a_background_check() {
        let mut state = LiveState::default();
        let action = state.open_view(LiveView::Updates);
        assert_eq!(state.view, LiveView::Updates);
        assert!(
            matches!(action, KeyAction::Submit(OperatorAction::UpdateStatus)),
            "opening Settings -> Updates must only read local state"
        );
        assert!(state.update_check.is_none());
        assert!(state.update_preview.is_none());
        assert!(state.update_loading);

        state.update_status = Some(UpdateStatusView {
            managed: false,
            current_release: None,
            current_seq: None,
            previous_release: None,
            pending_phase: None,
            last_outcome: None,
            rollback_available: false,
            queued: 0,
            held: 0,
            schema_version: Some(19),
        });
        state.update_loading = false;
        let screen = text(&render(&state, 120, 30, true));
        assert!(screen.contains("SETTINGS · UPDATES"), "{screen}");
        assert!(screen.contains("Unmanaged source build"), "{screen}");
        assert!(
            screen.contains("No release host is contacted unless you press U."),
            "{screen}"
        );
        assert!(screen.contains("schema 19"), "{screen}");
    }

    #[test]
    fn updates_and_rollback_require_the_typed_phrase_and_a_fresh_check() {
        let mut state = LiveState {
            view: LiveView::Updates,
            ..LiveState::default()
        };

        let mut form = CoordForm {
            kind: CoordFormKind::UpdateConfirm,
            fields: vec![CoordField {
                label: "Type UPDATE",
                value: String::new(),
                masked: false,
            }],
            focus: 0,
            channel_id: String::new(),
            channel_name: String::new(),
            profile: String::new(),
            error: String::new(),
        };
        let action = state.submit_coord_form(form.clone());
        assert!(matches!(action, KeyAction::Continue));
        assert!(
            state
                .coord_form
                .as_ref()
                .is_some_and(|form| form.error.contains("UPDATE")),
            "a missing check must keep the form open"
        );

        state.update_check = Some(UpdateCheckView {
            available_version: "0.1.1".into(),
            available_seq: 2,
            target: env!("POSTQUAY_TARGET").into(),
            current: false,
            downgrade: false,
            replay: false,
            expires_at: "2099-01-01T00:00:00Z".into(),
            notes: String::new(),
        });
        form.fields[0].value = "update".into();
        let action = state.submit_coord_form(form.clone());
        assert!(matches!(action, KeyAction::Continue));
        assert!(
            state
                .coord_form
                .as_ref()
                .is_some_and(|form| form.error.contains("exactly")),
            "the phrase must match exactly"
        );
        form.fields[0].value = "UPDATE".into();
        let action = state.submit_coord_form(form);
        assert!(
            matches!(action, KeyAction::Submit(OperatorAction::UpdateApply { version })
                if version == "0.1.1"),
            "the typed phrase submits exactly one update"
        );
        assert!(state.coord_form.is_none());

        state.update_preview = Some(RollbackPreviewView {
            current_version: "0.1.1".into(),
            previous_version: "0.1.0".into(),
            schema_version: 19,
            queued: 1,
            held: 0,
            newer_writes: true,
            finished: false,
        });
        let rollback = CoordForm {
            kind: CoordFormKind::RollbackConfirm,
            fields: vec![CoordField {
                label: "Type ROLLBACK",
                value: "ROLLBACK".into(),
                masked: false,
            }],
            focus: 0,
            channel_id: String::new(),
            channel_name: String::new(),
            profile: String::new(),
            error: String::new(),
        };
        let action = state.submit_coord_form(rollback.clone());
        assert!(matches!(action, KeyAction::Continue));
        assert!(
            state
                .coord_form
                .as_ref()
                .is_some_and(|form| form.error.contains("newer writes")),
            "newer writes must block the rollback"
        );

        state.update_preview = Some(RollbackPreviewView {
            newer_writes: false,
            ..rollback_preview_value()
        });
        let action = state.submit_coord_form(rollback);
        assert!(
            matches!(action, KeyAction::Submit(OperatorAction::RollbackApply)),
            "an unchanged journal allows one rollback"
        );
    }

    fn rollback_preview_value() -> RollbackPreviewView {
        RollbackPreviewView {
            current_version: "0.1.1".into(),
            previous_version: "0.1.0".into(),
            schema_version: 19,
            queued: 1,
            held: 0,
            newer_writes: false,
            finished: false,
        }
    }

    #[test]
    fn an_unmanaged_settings_read_reports_the_install_requirement() {
        let value = json!({
            "managed": false,
            "queued": 0,
            "held": 0,
            "schema_version": 19,
        });
        let status = UpdateStatusView::from_value(&value).expect("status");
        assert!(!status.managed);
        assert_eq!(status.schema_version, Some(19));
        let check = UpdateCheckView::from_value(&json!({
            "available_version": "0.1.1",
            "available_release_seq": 2,
            "target": env!("POSTQUAY_TARGET"),
            "current": false,
            "downgrade": false,
            "replay": false,
            "expires_at": "2099-01-01T00:00:00Z",
            "notes": "",
        }))
        .expect("check");
        assert_eq!(check.available_seq, 2);
    }

    #[test]
    fn detach_r_never_fires_coordination_rpc_and_pinned_views_do_not_query_sibling() {
        let make_channel = |id: &str, name: &str| {
            json!({
                "channel_id": id,
                "name": name,
                "profile": "ops",
                "profile_id": "p1",
                "remote_channel_id": format!("rem-{id}"),
                "connection": "online",
                "generation": 1,
                "desired": "running",
                "observed": "running",
                "binding_count": 0,
                "bindings": [],
                "thread_count": 0,
                "message_count": 0,
                "threads": [],
                "roster_count": 0,
                "roster": [],
                "queue": {"queued": 0, "uncertain": 0, "held": 0, "spool_bytes": 0, "quarantined": 0},
                "held_drafts": [],
                "detached": false,
            })
        };
        let snap_ab = Snapshot::from_value(&json!({
            "ok": true,
            "data": {
                "channel_count": 2,
                "profiles": [{"profile_id": "p1", "name": "ops", "connection": "online", "origin": "http://127.0.0.1:8080"}],
                "channels": [make_channel("ch-a", "alpha"), make_channel("ch-b", "beta")],
            }
        }))
        .unwrap();
        let snap_b = Snapshot::from_value(&json!({
            "ok": true,
            "data": {
                "channel_count": 1,
                "profiles": [{"profile_id": "p1", "name": "ops", "connection": "online", "origin": "http://127.0.0.1:8080"}],
                "channels": [make_channel("ch-b", "beta")],
            }
        }))
        .unwrap();

        // WT38-02: Pressing 'r'/'R' in LiveView::Detach must NEVER fire a remote
        // CoordinationRead RPC or set coord_loading = true.
        let mut state = LiveState::default();
        state.apply(snap_ab.clone());
        let _ = state.open_view(LiveView::Detach);
        assert_eq!(state.view, LiveView::Detach);
        for key in [KeyCode::Char('r'), KeyCode::Char('R')] {
            let act = state.handle_key(key);
            assert!(
                !matches!(
                    act,
                    KeyAction::Submit(OperatorAction::CoordinationRead { .. })
                ),
                "Detach R must never submit CoordinationRead"
            );
            assert!(!state.coord_loading);
        }

        // WT38-03: Lifecycle and History views must use their pinned target
        // rather than selected_remote() when the pinned channel disappears.
        let mut lc_state = LiveState::default();
        lc_state.apply(snap_ab.clone());
        let _ = lc_state.open_view(LiveView::Lifecycle);
        lc_state.lifecycle_loading = false;
        lc_state.apply(snap_b.clone());
        let act_r = lc_state.handle_key(KeyCode::Char('r'));
        assert!(matches!(act_r, KeyAction::Continue));
        assert!(!lc_state.lifecycle_loading);
        let act_a = lc_state.handle_key(KeyCode::Char('a'));
        assert!(matches!(act_a, KeyAction::Continue));
        assert!(!lc_state.lifecycle_loading);

        let mut h_state = LiveState::default();
        h_state.apply(snap_ab.clone());
        let _ = h_state.open_view(LiveView::History);
        h_state.history_loading = false;
        h_state.history_policy_loading = false;
        h_state.apply(snap_b.clone());
        let act_hr = h_state.handle_key(KeyCode::Char('r'));
        assert!(matches!(act_hr, KeyAction::Continue));
        assert!(!h_state.history_loading);
        let act_hs = h_state.handle_key(KeyCode::Char('s'));
        assert!(matches!(act_hs, KeyAction::Continue));
        assert!(!h_state.history_loading);

        // WT39-01: Coordinator, Handover, Transfer, and Departure must stay
        // pinned to the opened channel and refuse R, I, Enter (Departure), and
        // E/X (Coordinator) when the pinned channel disappears or is renamed.
        for view in [
            LiveView::Coordinator,
            LiveView::Handover,
            LiveView::Transfer,
            LiveView::Departure,
        ] {
            let mut c_state = LiveState::default();
            c_state.apply(snap_ab.clone());
            let _ = c_state.open_view(view);
            c_state.coord_loading = false;
            c_state.apply(snap_b.clone());
            let act = c_state.handle_key(KeyCode::Char('r'));
            assert_eq!(act, KeyAction::Continue, "R must refuse in {view:?}");
            assert!(!c_state.coord_loading);
        }

        // Departure Enter with self.coord == None must never retarget beta or
        // overwrite departure_target.
        let mut dep_state = LiveState::default();
        dep_state.apply(snap_ab.clone());
        let _ = dep_state.open_view(LiveView::Departure);
        dep_state.coord_loading = false;
        dep_state.apply(snap_b.clone());
        assert_eq!(dep_state.handle_key(KeyCode::Enter), KeyAction::Continue);
        assert_eq!(
            dep_state
                .departure_target
                .as_ref()
                .map(|(id, name, _)| (id.as_str(), name.as_str())),
            Some(("ch-a", "alpha"))
        );

        // Handover I must refuse when alpha disappeared (even if beta has a last_transition).
        let mut ho_state = LiveState::default();
        ho_state.apply(snap_ab.clone());
        let _ = ho_state.open_view(LiveView::Handover);
        ho_state.coord_loading = false;
        ho_state.apply(snap_b);
        assert_eq!(ho_state.handle_key(KeyCode::Char('i')), KeyAction::Continue);

        // Coordinator E and X must refuse when alpha is renamed to alpha-old.
        let snap_renamed = Snapshot::from_value(&json!({
            "ok": true,
            "data": {
                "channel_count": 1,
                "profiles": [{"profile_id": "p1", "name": "ops", "connection": "online", "origin": "http://127.0.0.1:8080"}],
                "channels": [make_channel("ch-a", "alpha-old")],
            }
        }))
        .unwrap();
        let mut coord_state = LiveState::default();
        coord_state.apply(snap_ab);
        let _ = coord_state.open_view(LiveView::Coordinator);
        coord_state.coord_loading = false;
        coord_state.coord = Some(CoordinationView {
            channel_id: "ch-a".to_owned(),
            channel: "alpha".to_owned(),
            profile: "ops".to_owned(),
            self_agent_id: None,
            holder_agent_id: None,
            holder_agent_name: None,
            revision: 1,
            self_request: 0,
            lease_fencing: None,
            lease_expires_at: None,
            eligible: Vec::new(),
            assignments: Vec::new(),
            duties: Vec::new(),
            proposals: Vec::new(),
            receipts: Vec::new(),
            uncertain_effects: Vec::new(),
            omitted: OmittedView::default(),
            can_request: true,
            can_release: true,
            can_grant: true,
            can_accept: false,
            fetched_at: Instant::now(),
        });
        coord_state.apply(snap_renamed);
        assert_eq!(
            coord_state.handle_key(KeyCode::Char('e')),
            KeyAction::Continue
        );
        assert_eq!(
            coord_state.handle_key(KeyCode::Char('x')),
            KeyAction::Continue
        );
    }

    #[test]
    fn cycle40_wake_pinning_rollback_preview_gate_and_handover_render() {
        let make_wake_channel = |id: &str, name: &str, binding_id: &str, op_id: &str| {
            json!({
                "channel_id": id,
                "name": name,
                "profile": "ops",
                "profile_id": "p1",
                "remote_channel_id": format!("rem-{id}"),
                "connection": "online",
                "generation": 1,
                "desired": "running",
                "observed": "running",
                "binding_count": 0,
                "bindings": [],
                "thread_count": 0,
                "message_count": 0,
                "threads": [],
                "roster_count": 0,
                "roster": [],
                "queue": {"queued": 0, "uncertain": 0, "held": 0, "spool_bytes": 0, "quarantined": 0},
                "held_drafts": [],
                "detached": false,
                "wake": {
                    "bindings": [{
                        "binding_id": binding_id,
                        "agent_id": "ag-1",
                        "mode": "host",
                        "host": "codex",
                        "enabled": true,
                        "configured": true,
                        "verified": true,
                        "awaiting_session": false,
                        "received": 1,
                        "notified": 1,
                        "wake_requested": 0,
                        "session_started": 0,
                        "claimed": 0,
                        "handled": 0,
                        "coalesce_seconds": 30,
                        "rate_limit_per_hour": 10,
                        "max_runtime_seconds": 300,
                        "failures": []
                    }],
                    "truncated": false
                },
                "coordination": {
                    "coordinator": "infra",
                    "coordinator_id": "ag-1",
                    "revision": 1,
                    "pending_proposals": 0,
                    "uncertain_effects": 0,
                    "last_transition": {"operation_id": op_id, "kind": "transfer"}
                }
            })
        };

        // WT40-001: LiveView::Wake pins its opened channel and never retargets
        // a sibling channel when the pinned channel disappears.
        let snap_ab = Snapshot::from_value(&json!({
            "ok": true,
            "data": {
                "channel_count": 2,
                "profiles": [{"profile_id": "p1", "name": "ops", "connection": "online", "origin": "http://127.0.0.1:8080"}],
                "channels": [
                    make_wake_channel("ch-a", "alpha", "bind-a", "op-alpha"),
                    make_wake_channel("ch-b", "beta", "bind-b", "op-beta")
                ],
            }
        }))
        .unwrap();
        let snap_b = Snapshot::from_value(&json!({
            "ok": true,
            "data": {
                "channel_count": 1,
                "profiles": [{"profile_id": "p1", "name": "ops", "connection": "online", "origin": "http://127.0.0.1:8080"}],
                "channels": [make_wake_channel("ch-b", "beta", "bind-b", "op-beta")],
            }
        }))
        .unwrap();
        let mut wake_state = LiveState::default();
        wake_state.apply(snap_ab.clone());
        assert_eq!(
            wake_state.handle_key(KeyCode::Char('w')),
            KeyAction::Continue
        );
        assert_eq!(wake_state.view, LiveView::Wake);
        assert_eq!(wake_state.view_list_len(), 1);
        wake_state.apply(snap_b.clone());
        assert_eq!(
            wake_state.selected_channel().map(|c| c.id.as_str()),
            Some("ch-b")
        );
        assert!(
            wake_state.pinned_wake_channel().is_none(),
            "Wake view must not silently switch to sibling channel ch-b"
        );
        assert_eq!(wake_state.view_list_len(), 0);
        assert_eq!(
            wake_state.handle_key(KeyCode::Char('d')),
            KeyAction::Continue
        );
        assert!(
            wake_state.coord_form.is_none(),
            "D must not open WakeDisableConfirm for sibling channel ch-b"
        );

        // WT40-002: RollbackPreview is gated by update_block() and while it runs
        // (`update_running == true`) settling_block() blocks concurrent mutations.
        let mut upd = LiveState::default();
        upd.apply(snap_ab.clone());
        upd.too_small = true;
        assert!(upd.block_for(&OperatorAction::RollbackPreview).is_some());
        upd.too_small = false;
        upd.reconcile_required = true;
        assert!(upd.block_for(&OperatorAction::RollbackPreview).is_some());
        upd.reconcile_required = false;
        upd.action_started(&OperatorAction::RollbackPreview);
        assert!(upd.update_running);
        assert!(
            upd.block_for(&OperatorAction::Pause).is_some(),
            "in-flight RollbackPreview must block concurrent mutations via settling_block"
        );
        assert!(upd.block_for(&OperatorAction::RollbackApply).is_some());
        upd.action_ended(&OperatorAction::RollbackPreview);
        assert!(upd.block_for(&OperatorAction::RollbackPreview).is_none());

        // WT40-003: view_handover renders pinned_coordination_block(), never
        // sibling channel's last_transition after selection shifts.
        let mut ho = LiveState::default();
        ho.apply(snap_ab);
        let _ = ho.open_view(LiveView::Handover);
        ho.coord_loading = false;
        ho.coord = Some(CoordinationView {
            channel_id: "ch-a".to_owned(),
            channel: "alpha".to_owned(),
            profile: "ops".to_owned(),
            self_agent_id: None,
            holder_agent_id: None,
            holder_agent_name: None,
            revision: 1,
            self_request: 0,
            lease_fencing: None,
            lease_expires_at: None,
            eligible: Vec::new(),
            assignments: Vec::new(),
            duties: Vec::new(),
            proposals: Vec::new(),
            receipts: Vec::new(),
            uncertain_effects: Vec::new(),
            omitted: OmittedView::default(),
            can_request: false,
            can_release: false,
            can_grant: false,
            can_accept: false,
            fetched_at: Instant::now(),
        });
        ho.apply(snap_b);
        let backend = ratatui::backend::TestBackend::new(100, 30);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| {
                crate::ui::draw_live(frame, &ho, crate::ui::RenderOptions::colored(false))
            })
            .unwrap();
        let screen: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(
            !screen.contains("op-beta"),
            "view_handover must not display sibling channel's last_transition: {screen}"
        );
    }

    #[test]
    fn cycle41_history_follow_up_reads_respect_pinned_channel() {
        // WT41-001: after HistoryTrim, HistoryPolicy, or HistoryCancel completes
        // on a server-scope History view whose pinned channel was renamed while
        // the mutation was in flight (and a sibling reused the old name),
        // apply_action must NOT schedule a follow-up HistoryPolicyStatus RPC
        // against the stale name, and awaits() must reject late server responses.
        let ch_json = |id: &str, name: &str| {
            serde_json::json!({
                "channel_id": id,
                "name": name,
                "profile": "p",
                "profile_id": "p1",
                "remote_channel_id": format!("rem-{id}"),
                "connection": "online",
                "generation": 1,
                "desired": "running",
                "observed": "running",
                "binding_count": 0,
                "bindings": [],
                "thread_count": 0,
                "message_count": 0,
                "threads": [],
                "roster_count": 0,
                "roster": [],
                "queue": {"queued": 0, "uncertain": 0, "held": 0, "spool_bytes": 0, "quarantined": 0},
                "held_drafts": [],
                "detached": false,
            })
        };
        let snap_initial = Snapshot::from_value(&serde_json::json!({
            "ok": true,
            "data": {
                "channel_count": 1,
                "service": {"paused": false},
                "profiles": [{"profile_id": "p1", "name": "p", "connection": "online", "origin": "http://127.0.0.1:8080"}],
                "channels": [ch_json("c1", "ops")],
                "bindings": [],
            }
        }));
        let snap_renamed = Snapshot::from_value(&serde_json::json!({
            "ok": true,
            "data": {
                "channel_count": 2,
                "service": {"paused": false},
                "profiles": [{"profile_id": "p1", "name": "p", "connection": "online", "origin": "http://127.0.0.1:8080"}],
                "channels": [ch_json("c1", "ops-old"), ch_json("c2", "ops")],
                "bindings": [],
            }
        }));
        let policy_data = serde_json::json!({
            "scope": "server",
            "policy": {
                "enabled": true,
                "min_age_seconds": 86400,
                "max_batch_threads": 100,
                "max_batch_bytes": 1048576,
                "interval_seconds": 3600,
            }
        });

        for action in [
            OperatorAction::HistoryTrim {
                channel_id: "c1".to_owned(),
                channel: "ops".to_owned(),
                profile: "p".to_owned(),
                preview_id: "prev-1".to_owned(),
                confirm: "TRIM ops c1 1".to_owned(),
            },
            OperatorAction::HistoryPolicy {
                channel: "ops".to_owned(),
                profile: Some("p".to_owned()),
                scope: "server".to_owned(),
                action: HistoryPolicyAction::Grant,
                enabled: true,
                older_than_seconds: Some(86400),
                interval_seconds: Some(3600),
                max_batch_threads: Some(100),
                max_batch_bytes: Some(1048576),
                expires_in_seconds: Some(86400),
                confirm: Some("POLICY ops c1".to_owned()),
            },
            OperatorAction::HistoryCancel {
                profile: "p".to_owned(),
                job_id: "job-1".to_owned(),
            },
        ] {
            let outcome = ActionOutcome {
                ok: true,
                message: "done".to_owned(),
                uncertain: false,
                channel_id: Some("c1".to_owned()),
                data: Some(policy_data.clone()),
            };
            // Control case: while c1 is still named "ops", follow-up read IS scheduled.
            let mut control = LiveState::default();
            control.apply(snap_initial.clone().expect("initial snapshot"));
            control.view = LiveView::History;
            control.history_scope = "server".to_owned();
            control.history_target = Some(("c1".to_owned(), "ops".to_owned(), "p".to_owned()));
            control.history_policy = HistoryPolicyView::from_value(&policy_data);
            control.action_started(&action);
            control.apply_action(&action, outcome.clone());
            assert!(
                matches!(
                    control.pending_action,
                    Some(OperatorAction::HistoryPolicyStatus { ref channel, .. }) if channel == "ops"
                ),
                "control case must schedule HistoryPolicyStatus on {action:?}"
            );

            // Renamed case: concurrent snapshot renames c1 -> "ops-old" and adds sibling c2 -> "ops".
            let mut state = LiveState::default();
            state.apply(snap_initial.clone().expect("initial snapshot"));
            state.view = LiveView::History;
            state.history_scope = "server".to_owned();
            state.history_target = Some(("c1".to_owned(), "ops".to_owned(), "p".to_owned()));
            state.history_policy = HistoryPolicyView::from_value(&policy_data);
            state.action_started(&action);
            state.apply(snap_renamed.clone().expect("renamed snapshot"));
            state.apply_action(&action, outcome);
            assert!(
                state.pending_action.is_none(),
                "must not schedule HistoryPolicyStatus for renamed channel on {action:?}"
            );
            assert!(
                !state.history_policy_loading,
                "history_policy_loading must stay false for renamed channel on {action:?}"
            );
            // A late HistoryPolicyStatus response for the stale name is also rejected.
            assert!(
                !state.awaits(&OperatorAction::HistoryPolicyStatus {
                    channel: "ops".to_owned(),
                    profile: Some("p".to_owned()),
                    scope: "server".to_owned(),
                }),
                "awaits(HistoryPolicyStatus) must reject renamed server target"
            );
        }
    }

    #[test]
    fn cycle42_pinned_views_reject_renamed_and_mismatched_channel_ids() {
        let ch_json = |id: &str, name: &str| {
            serde_json::json!({
                "channel_id": id,
                "name": name,
                "profile_id": "p1",
                "profile": "p",
                "remote_channel_id": format!("rc-{id}"),
                "desired": "running",
                "observed": "connected",
                "generation": 1,
                "bindings": [],
                "threads": [],
                "roster_count": 0,
                "roster": [],
                "queue": {"queued": 0, "uncertain": 0, "held": 0, "spool_bytes": 0, "quarantined": 0},
                "held_drafts": [],
                "detached": false,
            })
        };
        let snap_initial = Snapshot::from_value(&serde_json::json!({
            "ok": true,
            "data": {
                "channel_count": 1,
                "service": {"paused": false},
                "profiles": [{"profile_id": "p1", "name": "p", "connection": "online", "origin": "http://127.0.0.1:8080"}],
                "channels": [ch_json("c1", "ops")],
                "bindings": [],
            }
        }))
        .expect("initial");
        let snap_renamed = Snapshot::from_value(&serde_json::json!({
            "ok": true,
            "data": {
                "channel_count": 2,
                "service": {"paused": false},
                "profiles": [{"profile_id": "p1", "name": "p", "connection": "online", "origin": "http://127.0.0.1:8080"}],
                "channels": [ch_json("c1", "ops-old"), ch_json("c2", "ops")],
                "bindings": [],
            }
        }))
        .expect("renamed");

        // 1. Local HistoryPreview uses immutable channel_id and rejects a
        //    mismatched outcome.channel_id even before snapshot refresh.
        let mut state = LiveState::default();
        state.apply(snap_initial.clone());
        let open = state.handle_key(KeyCode::Char('z'));
        assert_eq!(
            open,
            KeyAction::Submit(OperatorAction::HistoryPreview {
                channel: "c1".into(),
                profile: "p".into(),
                scope: "local".into(),
            })
        );
        state.pending_action = None;
        state.history_apply_after_preview = true;
        let local_action = OperatorAction::HistoryPreview {
            channel: "c1".into(),
            profile: "p".into(),
            scope: "local".into(),
        };
        state.apply_action(
            &local_action,
            ActionOutcome {
                ok: true,
                message: "local preview".into(),
                channel_id: Some("c2".into()),
                uncertain: false,
                data: Some(serde_json::json!({
                    "scope": "local",
                    "channel": "ops",
                    "cutoff": "2026-01-01T00:00:00Z",
                    "counts": {"threads": 1, "messages": 2, "attachments": 0, "bytes": 128},
                    "preview_id": "prev-wrong-channel",
                })),
            },
        );
        assert!(
            state.pending_action.is_none(),
            "mismatched channel_id must NEVER schedule HistoryApply"
        );
        assert!(state.history.is_none());
        assert!(!state.history_loading);
        assert!(!state.history_apply_after_preview);

        // Positive control: matching channel_id DOES schedule HistoryApply.
        state.history_loading = true;
        state.history_apply_after_preview = true;
        state.apply_action(
            &local_action,
            ActionOutcome {
                ok: true,
                message: "local preview".into(),
                channel_id: Some("c1".into()),
                uncertain: false,
                data: Some(serde_json::json!({
                    "scope": "local",
                    "channel": "ops",
                    "cutoff": "2026-01-01T00:00:00Z",
                    "counts": {"threads": 1, "messages": 2, "attachments": 0, "bytes": 128},
                    "preview_id": "prev-c1",
                })),
            },
        );
        assert!(matches!(
            state.pending_action,
            Some(OperatorAction::HistoryApply { ref preview_id }) if preview_id == "prev-c1"
        ));

        // 2. After concurrent rename c1 -> ops-old and c2 -> ops:
        //    - Pressing F while history_loading is refused by pinned_channel_error.
        //    - awaits() rejects server HistoryPreview, LifecycleStatus,
        //      LifecyclePreview, CoordinationRead, and LeavePreview.
        let mut renamed = LiveState::default();
        renamed.apply(snap_initial.clone());
        renamed.handle_key(KeyCode::Char('z'));
        renamed.pending_action = None;
        renamed.history_loading = true;
        renamed.apply(snap_renamed.clone());
        assert_eq!(renamed.handle_key(KeyCode::Char('f')), KeyAction::Continue);
        assert!(
            !renamed.history_apply_after_preview,
            "F must not arm history_apply_after_preview after pinned channel rename"
        );
        assert!(renamed.action_error);

        renamed.history_scope = "server".into();
        let server_preview = OperatorAction::HistoryPreview {
            channel: "ops".into(),
            profile: "p".into(),
            scope: "server".into(),
        };
        assert!(!renamed.awaits(&server_preview));
        renamed.history_trim_after_preview = true;
        renamed.apply_action(
            &server_preview,
            ActionOutcome {
                ok: true,
                message: "server preview".into(),
                channel_id: Some("c2".into()),
                uncertain: false,
                data: Some(serde_json::json!({
                    "scope": "server",
                    "channel": "ops",
                    "cutoff": "2026-01-01T00:00:00Z",
                    "empty": false,
                    "counts": {"threads": 1, "messages": 2, "attachments": 0, "bytes": 128},
                    "preview_id": "prev-server-c2",
                    "phrase": "TRIM ops c2 1",
                })),
            },
        );
        assert!(renamed.coord_form.is_none());
        assert!(renamed.history.is_none());
        assert!(!renamed.history_trim_after_preview);

        // LifecycleStatus & LifecyclePreview on renamed channel
        let mut life = LiveState::default();
        life.apply(snap_initial.clone());
        life.view = LiveView::Lifecycle;
        life.lifecycle_target = Some(("c1".into(), "ops".into(), "p".into()));
        let life_status = OperatorAction::LifecycleStatus {
            channel: "ops".into(),
            profile: "p".into(),
        };
        let life_preview = OperatorAction::LifecyclePreview {
            channel: "ops".into(),
            profile: "p".into(),
            action: "archive".into(),
        };
        assert!(life.awaits(&life_status));
        assert!(life.awaits(&life_preview));
        life.apply(snap_renamed.clone());
        assert!(!life.awaits(&life_status));
        assert!(!life.awaits(&life_preview));

        // CoordinationRead & LeavePreview on renamed channel
        let mut dep = LiveState::default();
        dep.apply(snap_initial);
        dep.view = LiveView::Departure;
        dep.departure_target = Some(("c1".into(), "ops".into(), "p".into()));
        dep.coord_target = Some(("c1".into(), "ops".into(), "p".into()));
        let coord_read = OperatorAction::CoordinationRead {
            channel: "ops".into(),
            profile: "p".into(),
        };
        let leave_preview = OperatorAction::LeavePreview {
            channel: "ops".into(),
            profile: "p".into(),
            successor: None,
        };
        assert!(dep.awaits(&coord_read));
        assert!(dep.awaits(&leave_preview));
        dep.apply(snap_renamed);
        assert!(!dep.awaits(&coord_read));
        assert!(!dep.awaits(&leave_preview));

        // CoordinationRead envelopes put the local UUID in `local_channel_id`
        // while `channel_id` holds the remote server UUID; outcome_from_envelope
        // must extract `local_channel_id` so pinned matching compares local IDs.
        let coord_outcome = outcome_from_envelope(
            &coord_read,
            &serde_json::json!({
                "ok": true,
                "data": {
                    "channel_id": "remote-uuid",
                    "local_channel_id": "c1",
                    "channel": "ops",
                    "profile": "p"
                }
            }),
        );
        assert_eq!(coord_outcome.channel_id.as_deref(), Some("c1"));
    }

    #[test]
    fn cycle43_dropped_pinned_reads_clear_loading_and_notify() {
        // WT43-001: when a background snapshot renames or removes a pinned
        // channel while CoordinationRead, TransitionPreview, LeavePreview,
        // LifecycleStatus, LifecyclePreview, or HistoryPolicyStatus is in
        // flight, apply_action must clear the loading flag (and
        // pending_transfer / policy_form notice) and report the pinned-channel
        // change — while an unrelated stale response from another closed
        // channel must NOT clear a valid view's loading flag.
        let ch_json = |id: &str, name: &str| {
            serde_json::json!({
                "channel_id": id,
                "name": name,
                "profile_id": "p1",
                "profile": "p",
                "remote_channel_id": format!("rc-{id}"),
                "desired": "running",
                "observed": "connected",
                "generation": 1,
                "bindings": [],
                "threads": [],
                "roster_count": 0,
                "roster": [],
                "queue": {"queued": 0, "uncertain": 0, "held": 0, "spool_bytes": 0, "quarantined": 0},
                "held_drafts": [],
                "detached": false,
            })
        };
        let snap_initial = Snapshot::from_value(&serde_json::json!({
            "ok": true,
            "data": {
                "channel_count": 2,
                "service": {"paused": false},
                "profiles": [{"profile_id": "p1", "name": "p", "connection": "online", "origin": "http://127.0.0.1:8080"}],
                "channels": [ch_json("c1", "ops"), ch_json("c2", "other")],
                "bindings": [],
            }
        }))
        .expect("initial");
        let snap_renamed = Snapshot::from_value(&serde_json::json!({
            "ok": true,
            "data": {
                "channel_count": 2,
                "service": {"paused": false},
                "profiles": [{"profile_id": "p1", "name": "p", "connection": "online", "origin": "http://127.0.0.1:8080"}],
                "channels": [ch_json("c1", "ops-old"), ch_json("c2", "ops")],
                "bindings": [],
            }
        }))
        .expect("renamed");
        let ok_outcome = |msg: &str| ActionOutcome {
            ok: true,
            message: msg.into(),
            channel_id: Some("c1".into()),
            uncertain: false,
            data: None,
        };

        // 1. LifecycleStatus & LifecyclePreview
        for action in [
            OperatorAction::LifecycleStatus {
                channel: "ops".into(),
                profile: "p".into(),
            },
            OperatorAction::LifecyclePreview {
                channel: "ops".into(),
                profile: "p".into(),
                action: "archive".into(),
            },
        ] {
            let mut st = LiveState::default();
            st.apply(snap_initial.clone());
            st.view = LiveView::Lifecycle;
            st.lifecycle_target = Some(("c1".into(), "ops".into(), "p".into()));
            st.lifecycle_loading = true;
            st.apply(snap_renamed.clone());
            st.apply_action(&action, ok_outcome("life"));
            assert!(!st.lifecycle_loading, "lifecycle_loading must clear");
            assert!(st.action_error);
            assert!(st.action_notice.is_some());
        }

        // 2. CoordinationRead, LeavePreview, and TransitionPreview
        {
            let mut st = LiveState::default();
            st.apply(snap_initial.clone());
            st.view = LiveView::Coordinator;
            st.coord_target = Some(("c1".into(), "ops".into(), "p".into()));
            st.coord_loading = true;
            st.apply(snap_renamed.clone());
            let action = OperatorAction::CoordinationRead {
                channel: "ops".into(),
                profile: "p".into(),
            };
            st.apply_action(&action, ok_outcome("coord"));
            assert!(
                !st.coord_loading,
                "coord_loading must clear on CoordinationRead"
            );
            assert!(st.action_error);
            assert!(st.action_notice.is_some());
        }
        {
            let mut st = LiveState::default();
            st.apply(snap_initial.clone());
            st.view = LiveView::Departure;
            st.departure_target = Some(("c1".into(), "ops".into(), "p".into()));
            st.coord_loading = true;
            st.apply(snap_renamed.clone());
            let action = OperatorAction::LeavePreview {
                channel: "ops".into(),
                profile: "p".into(),
                successor: None,
            };
            st.apply_action(&action, ok_outcome("leave"));
            assert!(
                !st.coord_loading,
                "coord_loading must clear on LeavePreview"
            );
            assert!(st.action_error);
            assert!(st.action_notice.is_some());
        }
        {
            let mut st = LiveState::default();
            st.apply(snap_initial.clone());
            st.view = LiveView::Transfer;
            st.coord_target = Some(("c1".into(), "ops".into(), "p".into()));
            st.coord_loading = true;
            let pending = PendingTransfer {
                target_agent_id: "agent-b".into(),
                work_ids: vec!["w1".into()],
                duty_ids: Vec::new(),
                include_coordinator: false,
            };
            let body = pending.body();
            st.pending_transfer = Some(pending);
            st.apply(snap_renamed.clone());
            let action = OperatorAction::TransitionPreview {
                channel: "ops".into(),
                profile: "p".into(),
                body,
            };
            st.apply_action(&action, ok_outcome("transfer"));
            assert!(
                !st.coord_loading,
                "coord_loading must clear on TransitionPreview"
            );
            assert!(
                st.pending_transfer.is_none(),
                "pending_transfer must clear on dropped TransitionPreview"
            );
            assert!(st.action_error);
            assert!(st.action_notice.is_some());
        }

        // 3. Server HistoryPolicyStatus
        {
            let mut st = LiveState::default();
            st.apply(snap_initial.clone());
            st.view = LiveView::History;
            st.history_scope = "server".into();
            st.history_target = Some(("c1".into(), "ops".into(), "p".into()));
            st.history_policy_loading = true;
            st.apply(snap_renamed.clone());
            let action = OperatorAction::HistoryPolicyStatus {
                channel: "ops".into(),
                profile: Some("p".into()),
                scope: "server".into(),
            };
            st.apply_action(&action, ok_outcome("policy"));
            assert!(
                !st.history_policy_loading,
                "history_policy_loading must clear on renamed channel"
            );
            assert!(st.action_error);
            assert!(st.action_notice.is_some());
        }

        // 4. Stale response for a DIFFERENT closed channel ("other") must NOT
        //    clear a newly opened valid view's loading flag!
        {
            let mut st = LiveState::default();
            st.apply(snap_initial);
            st.view = LiveView::Lifecycle;
            st.lifecycle_target = Some(("c1".into(), "ops".into(), "p".into()));
            st.lifecycle_loading = true;
            let stale_other = OperatorAction::LifecycleStatus {
                channel: "other".into(),
                profile: "p".into(),
            };
            st.apply_action(&stale_other, ok_outcome("stale"));
            assert!(
                st.lifecycle_loading,
                "stale response for another closed channel must not clear active view's loading flag"
            );
        }
    }

    #[test]
    fn cycle44_history_preview_pending_action_and_trim_approval_pinning() {
        let ch_json = |id: &str, name: &str| {
            serde_json::json!({
                "channel_id": id,
                "name": name,
                "profile_id": "p1",
                "profile": "p",
                "remote_channel_id": format!("rc-{id}"),
                "desired": "running",
                "observed": "connected",
                "generation": 1,
                "bindings": [],
                "threads": [],
                "roster_count": 0,
                "roster": [],
                "queue": {"queued": 0, "uncertain": 0, "held": 0, "spool_bytes": 0, "quarantined": 0},
                "held_drafts": [],
                "detached": false,
            })
        };
        let snap_initial = Snapshot::from_value(&serde_json::json!({
            "ok": true,
            "data": {
                "channel_count": 2,
                "service": {"paused": false},
                "profiles": [{"profile_id": "p1", "name": "p", "connection": "online", "origin": "http://127.0.0.1:8080"}],
                "channels": [ch_json("c1", "ops"), ch_json("c2", "other")],
                "bindings": [],
            }
        }))
        .expect("initial");
        let snap_swapped = Snapshot::from_value(&serde_json::json!({
            "ok": true,
            "data": {
                "channel_count": 2,
                "service": {"paused": false},
                "profiles": [{"profile_id": "p1", "name": "p", "connection": "online", "origin": "http://127.0.0.1:8080"}],
                "channels": [ch_json("c1", "ops-old"), ch_json("c2", "ops")],
                "bindings": [],
            }
        }))
        .expect("swapped");

        let ok_outcome = |channel_id: Option<&str>| ActionOutcome {
            ok: true,
            message: "ok".into(),
            channel_id: channel_id.map(str::to_owned),
            uncertain: false,
            data: Some(serde_json::json!({})),
        };

        // 1. WT44-001 (a): Dropped or channel_id-mismatched HistoryPreview must
        //    clear paired pending_action (HistoryPolicyStatus) and
        //    history_policy_loading.
        for mismatched_only in [false, true] {
            let mut st = LiveState::default();
            st.apply(snap_initial.clone());
            st.view = LiveView::History;
            st.history_scope = "server".into();
            st.history_target = Some(("c1".into(), "ops".into(), "p".into()));
            let submitted = st.preview_history("server");
            let KeyAction::Submit(action) = submitted else {
                panic!("expected HistoryPreview submit");
            };
            assert!(st.history_policy_loading);
            assert!(matches!(
                st.pending_action,
                Some(OperatorAction::HistoryPolicyStatus { .. })
            ));
            if !mismatched_only {
                st.apply(snap_swapped.clone());
            }
            st.apply_action(&action, ok_outcome(Some("c2")));
            assert!(
                st.pending_action.is_none(),
                "paired HistoryPolicyStatus pending_action must clear (mismatched_only={mismatched_only})"
            );
            assert!(
                !st.history_policy_loading,
                "history_policy_loading must clear (mismatched_only={mismatched_only})"
            );
            assert!(st.action_error);
        }

        // 2. WT44-001 (b): action_refused(HistoryPreview) must also clear
        //    paired pending_action (HistoryPolicyStatus) and
        //    history_policy_loading.
        {
            let mut st = LiveState::default();
            st.apply(snap_initial.clone());
            st.view = LiveView::History;
            st.history_scope = "server".into();
            st.history_target = Some(("c1".into(), "ops".into(), "p".into()));
            let KeyAction::Submit(action) = st.preview_history("server") else {
                panic!("expected HistoryPreview submit");
            };
            st.action_refused(&action, "refused");
            assert!(st.pending_action.is_none());
            assert!(!st.history_policy_loading);
        }

        // 3. WT44-001 (c): pinned_channel_mismatch on HistoryPolicyStatus while
        //    CoordFormKind::HistoryPolicy is open must update form.error.
        {
            let mut st = LiveState::default();
            st.apply(snap_initial.clone());
            st.view = LiveView::History;
            st.history_scope = "server".into();
            st.history_target = Some(("c1".into(), "ops".into(), "p".into()));
            st.history_policy_loading = true;
            st.coord_form = Some(CoordForm {
                channel_id: "c1".into(),
                channel_name: "ops".into(),
                profile: "p".into(),
                fields: vec![],
                focus: 0,
                error: "Reading the policy again before it is changed…".into(),
                kind: CoordFormKind::HistoryPolicy {
                    server_channel: "ops".into(),
                    server_channel_id: "rc-c1".into(),
                    basis: None,
                },
            });
            let action = OperatorAction::HistoryPolicyStatus {
                channel: "ops".into(),
                profile: Some("p".into()),
                scope: "server".into(),
            };
            st.apply_action(&action, ok_outcome(Some("c2")));
            assert!(!st.history_policy_loading);
            assert_eq!(
                st.coord_form.as_ref().unwrap().error,
                "The selected channel changed; close and reopen this view."
            );
        }

        // 4. WT44-002: TrimApproval must pin immutable channel_id so renaming
        //    c1 -> ops-old and c2 -> ops never attaches c1's approval banner or
        //    T confirmation modal to sibling c2.
        {
            let mut st = LiveState::default();
            st.apply(snap_initial);
            st.view = LiveView::History;
            st.history_scope = "server".into();
            st.history_target = Some(("c1".into(), "ops".into(), "p".into()));
            let trim_action = OperatorAction::HistoryTrim {
                channel_id: "c1".into(),
                channel: "ops".into(),
                profile: "p".into(),
                preview_id: "00000000-0000-4000-8000-0000000000c1".into(),
                confirm: "TRIM ops 1".into(),
            };
            let asked = serde_json::json!({"ok": false, "error": {
                "code": "approval_required",
                "description": "Approve it first.",
                "details": {"approval_url": "https://comms.example.test/approve/c1"},
            }});
            st.apply_action(&trim_action, outcome_from_envelope(&trim_action, &asked));
            assert!(
                st.waiting_trim().is_some(),
                "c1 should see its own trim approval"
            );

            st.apply(snap_swapped);
            st.history_target = Some(("c2".into(), "ops".into(), "p".into()));
            st.history = None;
            assert!(
                st.waiting_trim().is_none(),
                "sibling c2 renamed to 'ops' must not inherit c1's TrimApproval"
            );
            let next = st.handle_key(KeyCode::Char('t'));
            assert!(
                matches!(
                    next,
                    KeyAction::Submit(OperatorAction::HistoryPreview { .. })
                ),
                "pressing T on c2 must request a fresh server preview, not open c1's TrimApproval modal"
            );
            assert!(st.coord_form.is_none());
        }
    }

    #[test]
    fn cycle51_async_preview_clears_help_and_help_owns_keys_above_modals() {
        // WT51-001: when an asynchronous preview completes while the Help (?)
        // overlay is open, the newly opened confirmation modal must clear
        // `show_help` so it renders visibly; and whenever `show_help` is true,
        // `handle_key` must route `?` and `Esc` to Help before any modal
        // behind it (matching `draw_live`'s visual z-order).
        let mut state = LiveState::default();
        let snap = serde_json::json!({
            "ok": true,
            "data": {
                "channel_count": 1,
                "service": {"paused": false},
                "profiles": [{"profile_id": "p1", "name": "p", "connection": "online", "origin": "http://127.0.0.1:8080"}],
                "channels": [{
                    "channel_id": "c1",
                    "name": "ops",
                    "profile_id": "p1",
                    "profile": "p",
                    "remote_channel_id": "rc-c1",
                    "desired": "running",
                    "observed": "connected",
                    "generation": 1,
                    "bindings": [],
                    "threads": [],
                    "roster_count": 0,
                    "roster": [],
                    "queue": {"queued": 0, "uncertain": 0, "held": 0, "spool_bytes": 0, "quarantined": 0},
                    "held_drafts": [],
                    "detached": false,
                }],
                "bindings": [],
            }
        });
        state.apply(Snapshot::from_value(&snap).expect("snapshot"));
        state.view = LiveView::Lifecycle;
        state.lifecycle_target = Some(("c1".into(), "ops".into(), "p".into()));
        state.lifecycle_loading = true;
        assert!(!state.show_help);

        // Open Help while an async lifecycle preview is in flight.
        state.handle_key(KeyCode::Char('?'));
        assert!(state.show_help);
        assert!(state.coord_form.is_none());

        // Async preview arrives and opens the confirmation modal -> Help closes.
        let action = OperatorAction::LifecyclePreview {
            channel: "ops".into(),
            profile: "p".into(),
            action: "archive".into(),
        };
        let preview = serde_json::json!({
            "ok": true,
            "data": {
                "channel_id": "c1",
                "action": "archive",
                "ticket_id": "00000000-0000-4000-8000-0000000000t1",
                "phrase": "ARCHIVE ops",
                "preview_revision": 1,
                "generation": 1,
                "expires_at": "2026-01-01T00:10:00Z",
                "impact": {
                    "active_members": 1,
                    "open_threads": 0,
                    "active_claims": 0,
                    "uncertain_effects": 0,
                    "active_duties": 0,
                    "pending_proposals": 0,
                    "pending_invitations": 0,
                }
            }
        });
        state.apply_action(&action, outcome_from_envelope(&action, &preview));
        assert!(
            !state.show_help,
            "opening a confirmation modal from async preview must dismiss Help"
        );
        assert!(
            state.coord_form.is_some(),
            "confirmation modal must be open"
        );

        // Also check direct update/rollback confirm openers clear Help.
        state.show_help = true;
        state.open_update_confirm();
        assert!(!state.show_help);
        assert!(state.coord_form.is_some());

        state.show_help = true;
        state.open_rollback_confirm();
        assert!(!state.show_help);
        assert!(state.coord_form.is_some());

        // Defense-in-depth: if show_help and coord_form are ever both active,
        // '?' and Esc dismiss Help without typing into or cancelling coord_form.
        state.show_help = true;
        state.handle_key(KeyCode::Char('?'));
        assert!(!state.show_help, "'?' must close Help when Help is topmost");
        assert!(
            state.coord_form.is_some(),
            "'?' must not cancel coord_form behind Help"
        );
        assert_eq!(
            state.coord_form.as_ref().unwrap().fields[0].value,
            "",
            "'?' must not be typed into hidden coord_form input behind Help"
        );

        state.show_help = true;
        state.handle_key(KeyCode::Esc);
        assert!(!state.show_help, "Esc must close Help when Help is topmost");
        assert!(
            state.coord_form.is_some(),
            "Esc must not silently cancel coord_form behind Help"
        );
    }

    #[test]
    fn cycle52_too_small_gates_hidden_modals_and_views_while_preserving_q_and_r() {
        let mut state = LiveState::default();
        state.apply(snapshot(vec![remote_channel(false)]));

        // 1. Help open while too_small: Q detaches, R refreshes, ?/Esc do not toggle Help.
        state.show_help = true;
        state.too_small = true;
        assert_eq!(state.handle_key(KeyCode::Char('q')), KeyAction::Quit);
        assert_eq!(state.handle_key(KeyCode::Char('R')), KeyAction::Refresh);
        assert_eq!(state.handle_key(KeyCode::Char('?')), KeyAction::Continue);
        assert!(state.show_help);
        state.show_help = false;

        // 2. Roster open while too_small: Q detaches, I does not toggle Roster.
        state.show_roster = true;
        assert_eq!(state.handle_key(KeyCode::Char('Q')), KeyAction::Quit);
        assert_eq!(state.handle_key(KeyCode::Char('i')), KeyAction::Continue);
        assert!(state.show_roster);
        state.show_roster = false;

        // 3. Create form open while too_small: Q detaches, typing does not corrupt input.
        state.too_small = false;
        state.handle_key(KeyCode::Char('n'));
        assert!(state.form.is_some());
        state.too_small = true;
        assert_eq!(state.handle_key(KeyCode::Char('q')), KeyAction::Quit);
        assert_eq!(state.handle_key(KeyCode::Char('x')), KeyAction::Continue);
        assert_eq!(state.form.as_ref().unwrap().first, "");
        state.form = None;

        // 4. Join coord_form open while too_small: Q detaches, Enter does NOT submit JoinPreview.
        state.too_small = false;
        state.open_view(LiveView::Join);
        assert!(state.coord_form.is_some());
        if let Some(form) = state.coord_form.as_mut() {
            form.fields[0].value = "invite-code".to_owned();
        }
        state.too_small = true;
        assert_eq!(state.handle_key(KeyCode::Char('q')), KeyAction::Quit);
        assert_eq!(state.handle_key(KeyCode::Enter), KeyAction::Continue);
        assert_eq!(
            state.coord_form.as_ref().unwrap().fields[0].value,
            "invite-code"
        );
        state.coord_form = None;

        // 5. LiveView::Join without form while too_small: Q still detaches.
        assert_eq!(state.view, LiveView::Join);
        assert_eq!(state.handle_key(KeyCode::Char('q')), KeyAction::Quit);

        // 6. LiveView::Updates while too_small: U must NOT fire OperatorAction::UpdateCheck.
        state.view = LiveView::Updates;
        assert_eq!(state.handle_key(KeyCode::Char('u')), KeyAction::Continue);
        assert_eq!(state.handle_key(KeyCode::Char('Q')), KeyAction::Quit);

        // 7. LiveView::Channels while too_small: N/B/J/I/? must NOT open hidden modals/views.
        state.view = LiveView::Channels;
        for ch in ['n', 'b', 'j', 'i', '?'] {
            assert_eq!(state.handle_key(KeyCode::Char(ch)), KeyAction::Continue);
        }
        assert!(state.form.is_none());
        assert!(state.coord_form.is_none());
        assert!(!state.show_roster);
        assert!(!state.show_help);
        assert_eq!(state.view, LiveView::Channels);

        // 8. When update_running blocks Q while too_small, draw_live shows action_notice.
        state.update_running = true;
        assert_eq!(state.handle_key(KeyCode::Char('q')), KeyAction::Continue);
        let notice = state
            .action_notice
            .clone()
            .expect("quit sets notice during update");
        let rendered = text(&render(&state, 60, 18, true));
        let collapsed: String = rendered.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            collapsed.contains(&notice),
            "too_small screen must surface action_notice when update_running blocks Q: {rendered}"
        );
    }

    #[test]
    fn cycle56_wake_view_repins_and_clamps_selection_on_snapshot_refresh() {
        let make_binding = |id: &str, agent: &str| WakeBindingView {
            binding_id: id.to_owned(),
            agent_id: agent.to_owned(),
            host: Some("codex".to_owned()),
            mode: "wake".to_owned(),
            enabled: true,
            configured: true,
            verified: true,
            awaiting_session: false,
            coalesce_seconds: 5,
            rate_limit_per_hour: 60,
            max_runtime_seconds: 600,
            received: 0,
            notified: 0,
            wake_requested: 0,
            session_started: 0,
            claimed: 0,
            handled: 0,
            failures: Vec::new(),
        };
        let make_snap = |bindings: Vec<WakeBindingView>| {
            let mut ch = channel("c1", "ops", Vec::new());
            ch.wake = Some(WakeBlockView {
                bindings,
                truncated: false,
            });
            snapshot(vec![ch])
        };

        let mut state = LiveState::default();
        state.apply(make_snap(vec![
            make_binding("b-1", "alpha"),
            make_binding("b-2", "beta"),
            make_binding("b-3", "gamma"),
        ]));
        state.handle_key(KeyCode::Char('w'));
        assert_eq!(state.view, LiveView::Wake);
        assert_eq!(state.selection, 0);

        // Select index 2 (b-3), then shrink bindings to 1 (only b-1 remains).
        state.handle_key(KeyCode::Down);
        state.handle_key(KeyCode::Down);
        assert_eq!(state.selection, 2);
        state.apply(make_snap(vec![make_binding("b-1", "alpha")]));
        assert_eq!(
            state.selection, 0,
            "shrinking wake bindings must clamp selection in bounds"
        );
        let rendered = text(&render(&state, 100, 30, true));
        assert!(
            rendered.contains("▸"),
            "clamped wake row must render highlight marker: {rendered}"
        );
        state.handle_key(KeyCode::Char('d'));
        assert!(
            matches!(
                state.coord_form.as_ref().map(|f| &f.kind),
                Some(CoordFormKind::WakeDisableConfirm { binding_id, .. }) if binding_id == "b-1"
            ),
            "pressing D after clamp must target the clamped binding instead of failing"
        );
        state.coord_form = None;

        // Re-populate 3 bindings, select b-2 (index 1), remove b-1 so b-2 moves to index 0.
        state.apply(make_snap(vec![
            make_binding("b-1", "alpha"),
            make_binding("b-2", "beta"),
            make_binding("b-3", "gamma"),
        ]));
        state.selection = 1;
        state.apply(make_snap(vec![
            make_binding("b-2", "beta"),
            make_binding("b-3", "gamma"),
        ]));
        assert_eq!(
            state.selection, 0,
            "removing an earlier binding must keep selection pinned to b-2 by binding_id"
        );
    }
}
