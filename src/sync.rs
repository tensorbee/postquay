//! Ordered catch-up, local ingest and cursor repair (F-024).
//!
//! The service thread is the only journal writer. It ingests one server page
//! in one transaction: actor rows, the event, the inbox message and the cursor
//! advance commit together. A page that does not start at `last_seq + 1` is a
//! gap: nothing is stored, the cursor stays put and the channel is marked
//! `blocked` until a refetch or a snapshot repair succeeds. A page already
//! applied advances nothing.
//!
//! Ingested remote actors are written with `memberships.origin = 'remote_peer'`
//! (S4-R2); they are never bindable and never carry the local account identity.
//! The profile's own server membership stays `remote_self`.

use crate::bindings;
use crate::domain::ErrorBody;
#[cfg(test)]
use crate::journal::Journal;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::time::SystemTime;
use uuid::Uuid;

/// The largest page the server returns; a local page is bounded by the same
/// number so a malformed server cannot make the ingest unbounded.
pub const MAX_PAGE_ROWS: usize = 100;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attribution {
    pub account_id: String,
    pub device_id: String,
    pub agent_id: String,
    pub agent_name: String,
    pub username: String,
    pub hostname: String,
    pub session_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteMessage {
    pub seq: i64,
    pub message_id: String,
    pub thread_id: String,
    pub parent_id: Option<String>,
    pub sender_agent_id: String,
    pub recipient_agent_id: Option<String>,
    pub sender: String,
    pub recipient: Option<String>,
    pub kind: String,
    pub requires_response: bool,
    pub subject: String,
    pub body: String,
    pub created_at: String,
    /// The immutable attribution snapshot carried by a snapshot page. Events
    /// pages use the event-level attribution instead.
    pub attribution: Option<Attribution>,
    /// True when the server retired this message (F-046). The record is a
    /// content-free marker: IDs, kind, timestamps and attribution only.
    pub retired: bool,
    /// The files published with the message. Every path that stores a message
    /// stores these with it, in the same transaction.
    pub attachments: Vec<RemoteAttachment>,
}

/// One published file as the server lists it. The bytes stay on the server
/// until an agent asks for them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteAttachment {
    pub index: i64,
    pub blob_id: String,
    pub name: String,
    pub size_bytes: i64,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteEvent {
    pub seq: i64,
    pub event_id: String,
    pub kind: String,
    pub payload: String,
    pub created_at: String,
    pub attribution: Attribution,
    pub message: Option<RemoteMessage>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventsPage {
    pub events: Vec<RemoteEvent>,
    pub next_after_seq: i64,
    pub head_seq: i64,
    pub generation: i64,
    pub visible_from_seq: i64,
    pub has_more: bool,
    /// The server's published retention revision (F-044). An older server omits
    /// it and the client treats it as 0.
    pub retention_revision: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotPage {
    pub channel_id: String,
    /// The server's lifecycle phase at the pinned head (`open` or `archived`).
    /// A rebuild must apply it, or an archived channel would look open locally
    /// (F-040).
    pub phase: String,
    pub generation: i64,
    pub snapshot_head: i64,
    pub visible_from_seq: i64,
    pub messages: Vec<RemoteMessage>,
    pub next_after_seq: i64,
    pub has_more: bool,
    /// The server's published retention revision (F-044).
    pub retention_revision: i64,
    /// The caller's own agents. An older server does not say.
    pub own_agents: Option<Vec<OwnAgent>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnAgent {
    pub agent_id: String,
    pub name: String,
    pub visible_from_seq: i64,
}

/// One content-free retirement record from the member-only feed (F-047). IDs
/// and a timestamp only: no body, subject, name or path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetirementRecord {
    pub message_id: String,
    pub thread_id: String,
    pub retired_at: String,
}

/// One bounded retirement feed page (F-047). `next_after_revision` and
/// `next_after_message_id` are the cursor for the next page; the message cursor
/// is `None` at a revision-group boundary. `complete_through_revision` is the
/// highest revision every record of which has been returned up to and including
/// this page, so the device advances its applied cursor only that far.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetirementFeed {
    pub channel_id: String,
    pub retention_revision: i64,
    pub records: Vec<RetirementRecord>,
    pub next_after_revision: i64,
    pub next_after_message_id: Option<String>,
    pub complete_through_revision: i64,
    pub has_more: bool,
}

/// What one applied retirement feed page cleared. Counts are content-free; the
/// cache files are handed to the file pool after the journal commit.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RetirementResult {
    pub messages: i64,
    pub attachments: i64,
    pub held: i64,
    pub cache_files: Vec<std::path::PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cursor {
    pub last_seq: i64,
    pub snapshot_head: Option<i64>,
    pub snapshot_generation: Option<i64>,
    pub state: String,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IngestResult {
    Advanced {
        has_more: bool,
        /// Newly stored addressed items, as IDs only, for the wake stage hooks.
        /// A duplicate page or a message whose parent is absent adds nothing.
        addressed: Vec<AddressedItem>,
        /// Binding IDs whose agent departed or was reassigned to another account
        /// on this page so the wake supervisor can stop their launchers (SC38-003).
        cancelled_bindings: Vec<String>,
        /// True when any `remote_self` agent was demoted on this page so the
        /// caller can bump the channel epoch (SC54-001).
        demoted: bool,
    },
    Duplicate,
    Gap {
        expected: i64,
        got: i64,
    },
    /// The channel was detached while this page was in flight (F-039). Nothing
    /// was stored and the cursor was not touched.
    Detached,
    /// The page's head is below the local cursor or its generation is below the
    /// local generation (F-042). A restored server must not be treated as a
    /// duplicate: the caller quarantines pending work and rebuilds.
    Regression {
        server_head: i64,
        server_generation: i64,
        reason: &'static str,
    },
}

/// One addressed item newly stored by an ingest page. IDs only, never content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddressedItem {
    pub message_id: String,
    pub agent_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapshotResult {
    Advanced {
        has_more: bool,
        addressed: Vec<AddressedItem>,
        cancelled_bindings: Vec<String>,
        demoted: bool,
    },
    Complete {
        addressed: Vec<AddressedItem>,
        cancelled_bindings: Vec<String>,
        demoted: bool,
    },
    /// The channel was detached while this page was in flight (F-039). Nothing
    /// was stored and the cursor was not touched.
    Detached,
    /// The snapshot head or generation is behind this device (F-042).
    Regression {
        server_head: i64,
        server_generation: i64,
        reason: &'static str,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncRequest {
    Events {
        after_seq: i64,
    },
    Snapshot {
        snapshot_head: Option<i64>,
        after_seq: i64,
        /// Pinned on the first snapshot page; `None` on that first page so a
        /// local generation that lags the server cannot cause a 409 loop.
        generation: Option<i64>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncTarget {
    pub channel_id: String,
    pub profile_id: String,
    pub device_id: String,
    pub remote_channel_id: String,
    /// A binding makes a channel active (30 s poll); otherwise it is idle
    /// (120 s poll) unless it observed a change within ten minutes. Both
    /// intervals carry ±20% jitter.
    pub active: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeadInfo {
    pub head_seq: i64,
    pub last_sync: String,
}

/// Process-local stream state for one profile. It is never persisted; S4-R8
/// forbids a schema change for F-025.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamInfo {
    /// `connected`, `reconnecting` or `polling`.
    pub state: String,
    pub backoff_ms: u64,
    pub last_hint_at: Option<String>,
}

impl StreamInfo {
    pub fn new(state: &str, backoff_ms: u64) -> Self {
        Self {
            state: state.to_owned(),
            backoff_ms,
            last_hint_at: None,
        }
    }
}

/// One operation whose post-revocation/logout S4-R3 hold failed transiently on
/// SQLite and must be retried while kept in `being_sent` (LC40C-001, SC40-002,
/// LC41C-002, LC41-003).
/// One server-committed publish/reconcile acceptance whose local SQLite
/// `mark_accepted` failed transiently and must be retried under `being_sent`
/// before `expire_queued_excluding` or `queue_discard` can touch it
/// (LC42-004 / LC42C-002 / LC42D-002 / SC42-002).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingAccepted {
    pub channel_id: String,
    pub agent_id: String,
    pub seq: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PendingRevokedHold {
    pub reason: &'static str,
    /// True when the operation timed out, panicked, or was unanswered and must
    /// persist `may_have_arrived = 1` before moving into `held_drafts`.
    pub uncertain: bool,
    /// True when the refusal was `channel_not_open` and must use
    /// `messages::hold_draft_archived` (SC44-003).
    pub archived: bool,
    /// True when the refusal came from a sign-in that a newer one replaced.
    /// Only the draft is set aside then; what the refusal says about the
    /// channel and the membership may be out of date (LC58-001).
    pub superseded: bool,
    /// Worker that supplied this observation, if it came from a worker reply.
    /// Independent profile barriers have no such restriction.
    pub sign_in: Option<u64>,
}

/// An explicit logout whose server revocation already succeeded but whose
/// local draft-holding, keychain-deletion, or SQLite state-update steps could
/// not all finish transiently (LC45D-002 / LC47D-002). Retried on daemon ticks
/// (drafts + SQLite), explicit `profile logout` retries (including keychain
/// deletion), and shutdown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingLogout {
    pub name: String,
    pub preserved_error: String,
    pub logout_reason: &'static str,
    pub credential_ref: Option<String>,
    /// True once `messages::hold_profile_drafts_with_reason` succeeded.
    pub drafts_held: bool,
    /// True once the OS credential store entry was deleted (or absent).
    pub secret_deleted: bool,
}

/// An unanswered operation whose local SQLite uncertainty/doubt update failed
/// transiently without an active revocation barrier. Preserves the originating
/// `profile_id`, `revocation_epoch`, and whether `outbox.state` must transition
/// to `'uncertain'` so S4-R3 revocation/logout barriers and receipt/discard
/// semantics are enforced on recovery (LC50C-001).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingUncertain {
    pub profile_id: String,
    pub revocation_epoch: u64,
    pub mark_uncertain: bool,
}

/// The daemon's in-memory sync state. It is never persisted: `head_seq`, `lag`
/// and `last_sync` describe the last fetched page and are `null` until the
/// first fetch after a restart.
pub struct SyncRuntime {
    pub outbound_content_policy: crate::content_guard::Policy,
    /// A test-only scheduler scale. Production leaves it at 1.0; an injected
    /// daemon test can shorten the 30 s/120 s intervals without an environment
    /// variable. It is process state, never persisted.
    pub poll_scale: f64,
    pub inflight: std::collections::HashSet<String>,
    pub heads: HashMap<String, HeadInfo>,
    pub more: std::collections::HashSet<String>,
    pub gap_attempts: HashMap<String, u32>,
    /// Bumped when an operator repair replaces the plan for a channel. A
    /// worker page planned under an older epoch is discarded instead of
    /// clobbering the repaired cursor.
    pub epochs: HashMap<String, u64>,
    /// Round-robin position across running channels.
    pub rotation: usize,
    /// Continue past temporarily ineligible shared-memory destinations.
    pub shared_update_after: i64,
    pub shared_publication_after: Option<(String, String)>,
    pub(crate) verified_publish_history: std::collections::HashSet<String>,
    /// Consecutive server refusals (409/410) per channel. A refusal is retried
    /// after a capped backoff, and only a bounded number of times in a row.
    pub refusals: HashMap<String, u32>,
    /// The earliest time a refused channel may be retried.
    pub retry_at: HashMap<String, std::time::Instant>,
    /// Per-profile stream state, process-local only.
    pub streams: HashMap<String, StreamInfo>,
    /// Sign-in of each worker that has been asked to open a stream.
    pub stream_started: HashMap<String, u64>,
    /// Profiles whose stream paused on a lapsed credential, grant or
    /// membership. Process-local; re-login clears it.
    pub paused_streams: std::collections::HashSet<String>,
    /// When a waiting upload may be tried again after a long outage, by
    /// operation. Its next failure sets it aside again at once.
    pub upload_retry_at: HashMap<String, std::time::Instant>,
    /// How often each profile was signed in since this service started. An
    /// answer that belongs to an earlier sign-in must not end the current one.
    pub sign_ins: HashMap<String, u64>,
    /// Incremented ONLY when an administrator revocation (`profiles::is_revoked`)
    /// is applied or observed on re-login — never on routine token expiry
    /// (LC39D-01, SC39-001, LC39C-01, LC39-01).
    pub revocation_epochs: HashMap<String, u64>,
    /// StreamAuth transitions whose SQLite write failed transiently and must be
    /// retried on subsequent `drain_worker_events` ticks (LC39D-03).
    /// Transiently unpersisted stream auth loss (`profile_id -> error`), retried
    /// on every daemon tick and at shutdown.
    pub pending_stream_auth: HashMap<String, String>,
    /// Transiently unpersisted explicit logout (`profile_id -> PendingLogout`)
    /// after `store.delete` succeeded, retried on every daemon tick and at
    /// shutdown so the profile stays non-sendable and S4-R3 barriers hold
    /// (LC45D-002).
    pub pending_logout: HashMap<String, PendingLogout>,
    /// Most recent S4-R3 barrier reason per profile (`grant_revoked` vs
    /// `profile_logged_out`) paired with `revocation_epochs` (LC40D-003).
    pub revocation_reasons: HashMap<String, &'static str>,
    /// Operations whose S4-R3 post-revocation/logout hold failed transiently on
    /// SQLite and must remain excluded from replay until durably moved to
    /// `held_drafts` (LC40C-001, SC40-002, LC40D-001, LC41C-002, LC41-003).
    pub pending_revoked_holds: HashMap<String, PendingRevokedHold>,
    /// Unanswered operations whose `doubt_operation`/`mark_unanswered` SQLite
    /// write failed transiently without an active revocation barrier; kept in
    /// `being_sent` so `expire_queued_excluding` cannot expire them before
    /// `may_have_arrived = 1` / `state = 'uncertain'` and S4-R3 barriers are
    /// enforced on recovery (LC41C-002, LC50C-001).
    pub pending_uncertain: HashMap<String, PendingUncertain>,
    /// Server-committed sends whose local `mark_accepted` failed transiently on
    /// SQLite; kept in `being_sent` and retried before expiry or discard
    /// (LC42-004 / LC42C-002 / LC42D-002 / SC42-002).
    pub pending_accepted: HashMap<String, PendingAccepted>,
    /// The highest hinted head per channel, coalescing repeated hints.
    pub hint_heads: HashMap<String, i64>,
    pub hint_generations: HashMap<String, i64>,
    /// The earliest time a polling fallback fetch may run for a channel.
    pub poll_due: HashMap<String, std::time::Instant>,
    /// The last hint time per profile, as RFC 3339 text.
    pub last_hint_at: HashMap<String, String>,
    /// The last observed change per channel (a hint or `ready`), used to treat
    /// a channel without a binding as active for ten minutes.
    pub last_activity: HashMap<String, std::time::Instant>,
    /// Channels named by a `ready` frame that still owe one fetch.
    pub ready_due: std::collections::HashSet<String>,
    /// Profiles with news of a channel that could not be looked up. All of their
    /// channels are asked once the journal can be read.
    pub unread: std::collections::HashSet<String>,
    /// Profiles whose queued or uncertain rows need one receipt reconciliation
    /// pass. Filled at daemon start, on reconnect, on re-login and after a
    /// resubmit; process-local only.
    pub reconcile_due: std::collections::HashSet<String>,
    /// How often the last fetches of a channel failed in a row.
    pub failed_fetches: HashMap<String, u32>,
    /// Channels whose wait in `retry_at` is this computer's own choice.
    pub own_wait: std::collections::HashSet<String>,
    /// Profiles whose last pass left rows for later, and when that is.
    pub reconcile_later: HashMap<String, std::time::Instant>,
    /// Sends that got no answer lately. They go last, so that one of them does
    /// not keep the others waiting.
    pub unanswered: HashMap<String, std::time::Instant>,
    /// Uploads that wait for an older message of their conversation, and when
    /// that was last looked at.
    pub upload_behind: HashMap<String, std::time::Instant>,
    /// Profiles with a message held back behind one that is being sent.
    pub held_back: std::collections::HashSet<String>,
    /// Channels whose rows a pass skipped because their checks were not done,
    /// with their profile. The profile is due again once the checks are.
    pub reconcile_waiting: HashMap<String, String>,
    /// Operations a worker may be sending right now. The service loop refills
    /// it before each command, so nothing has to be cleared.
    pub being_sent: std::collections::HashSet<String>,
    /// True while no further remote job may start for a local command.
    pub remote_full: bool,
    /// The same for attachment downloads.
    pub downloads_full: bool,
    pub(crate) local_history_read_busy: bool,
    pub(crate) interrupted_effect_recovery: bool,
    pub trim_cleanup_channel: Option<String>,
    /// No more sends with files may start: their files would be read for nothing.
    pub attachments_full: bool,
    /// The same for imports and cutovers from the old message folder.
    pub imports_full: bool,
    /// Checksums the file pool made for the command being answered now.
    pub checksums: HashMap<std::path::PathBuf, Result<(u64, String), crate::file_io::FileFailure>>,
    /// The original deadline of a `PendingChecksums` request being re-dispatched
    /// so a follow-up checksum pass cannot reset the timeout budget (LC55C-001).
    pub checksum_deadline: Option<std::time::Instant>,
    /// Channels that must be probed for a purge tombstone before any queue
    /// replay (F-042, S7-R8). Filled at start, reconnect and re-login.
    pub purge_due: std::collections::HashSet<String>,
    /// Channels whose tombstone probe answered conclusively (a 200 tombstone or
    /// a uniform 404). Only these may replay queued rows.
    pub purge_checked: std::collections::HashSet<String>,
    /// Channels whose 404 held replay without cleanup (`membership_revoked`).
    pub purge_held: std::collections::HashSet<String>,
    /// The earliest time an inconclusive probe may retry.
    pub purge_retry_at: HashMap<String, std::time::Instant>,
    /// Channels with a tombstone probe in flight, tagged with the channel epoch
    /// at submission so a stale-epoch completion cannot clear a newer epoch's
    /// probe (LC50D-001). Separate from `inflight` so a probe never blocks a
    /// catch-up sync; only queue replay waits for it.
    pub purge_inflight: HashMap<String, u64>,
    /// Channels that must apply the retirement feed before any replay or ingest
    /// (F-047). Filled at start, reconnect and re-login after the tombstone
    /// probe, and again when a page reports a higher retention revision.
    pub retirement_due: std::collections::HashSet<String>,
    /// Channels whose retirement feed is applied up to the server revision.
    /// Only these may replay queued rows and ingest a page.
    pub retirement_applied: std::collections::HashSet<String>,
    /// Channels with a retirement feed fetch in flight, tagged with the channel
    /// epoch at submission so a stale-epoch completion cannot clear a newer
    /// epoch's fetch (LC50D-001).
    pub retirement_inflight: HashMap<String, u64>,
    /// The in-run feed cursor for a channel whose last page was partial. It is
    /// process-local: a restart refetches from the persisted applied revision
    /// and re-applies idempotently. The secondary message cursor continues a
    /// revision group split across pages; the persisted applied revision only
    /// advances to `complete_through_revision` (F-047).
    pub retirement_cursor: HashMap<String, (i64, Option<String>)>,
    /// The earliest time an inconclusive feed fetch may retry.
    pub retirement_retry_at: HashMap<String, std::time::Instant>,
    /// The daemon's process-local local-retention previews (F-044). One per
    /// profile and channel, fifteen minutes, lost on restart.
    pub history_previews: crate::retention::HistoryPreviewStore,
    pub(crate) hydration_resets: crate::service::UnsettledHydrations,
}

impl Default for SyncRuntime {
    fn default() -> Self {
        Self {
            outbound_content_policy: Default::default(),
            poll_scale: 1.0,
            inflight: std::collections::HashSet::new(),
            heads: HashMap::new(),
            more: std::collections::HashSet::new(),
            gap_attempts: HashMap::new(),
            epochs: HashMap::new(),
            rotation: 0,
            shared_update_after: 0,
            shared_publication_after: None,
            verified_publish_history: Default::default(),
            refusals: HashMap::new(),
            retry_at: HashMap::new(),
            streams: HashMap::new(),
            stream_started: HashMap::new(),
            paused_streams: std::collections::HashSet::new(),
            upload_retry_at: HashMap::new(),
            sign_ins: HashMap::new(),
            revocation_epochs: HashMap::new(),
            revocation_reasons: HashMap::new(),
            pending_stream_auth: HashMap::new(),
            pending_logout: HashMap::new(),
            pending_revoked_holds: HashMap::new(),
            pending_uncertain: HashMap::new(),
            pending_accepted: HashMap::new(),
            hint_heads: HashMap::new(),
            hint_generations: HashMap::new(),
            poll_due: HashMap::new(),
            last_hint_at: HashMap::new(),
            last_activity: HashMap::new(),
            ready_due: std::collections::HashSet::new(),
            unread: std::collections::HashSet::new(),
            reconcile_due: std::collections::HashSet::new(),
            failed_fetches: HashMap::new(),
            own_wait: std::collections::HashSet::new(),
            reconcile_later: HashMap::new(),
            unanswered: HashMap::new(),
            upload_behind: HashMap::new(),
            held_back: std::collections::HashSet::new(),
            reconcile_waiting: HashMap::new(),
            being_sent: std::collections::HashSet::new(),
            remote_full: false,
            downloads_full: false,
            local_history_read_busy: false,
            interrupted_effect_recovery: false,
            trim_cleanup_channel: None,
            attachments_full: false,
            imports_full: false,
            checksums: HashMap::new(),
            checksum_deadline: None,
            purge_due: std::collections::HashSet::new(),
            purge_checked: std::collections::HashSet::new(),
            purge_held: std::collections::HashSet::new(),
            purge_retry_at: HashMap::new(),
            purge_inflight: HashMap::new(),
            retirement_due: std::collections::HashSet::new(),
            retirement_applied: std::collections::HashSet::new(),
            retirement_inflight: HashMap::new(),
            retirement_cursor: HashMap::new(),
            retirement_retry_at: HashMap::new(),
            history_previews: crate::retention::HistoryPreviewStore::default(),
            hydration_resets: Default::default(),
        }
    }
}

/// After this many consecutive refusals the channel is marked blocked and only
/// the baseline tick retries it, instead of an immediate follow-up.
pub const MAX_CONSECUTIVE_REFUSALS: u32 = 3;

/// A channel without a binding stays active for ten minutes after a hint or
/// `ready` frame, then polls at the idle cadence.
pub const ACTIVE_WINDOW: std::time::Duration = std::time::Duration::from_secs(600);

impl SyncRuntime {
    /// Queue one operation for durable post-revocation/logout holding,
    /// preserving `grant_revoked` precedence and `uncertain` delivery doubt
    /// across retries (LC41C-002, LC41-003).
    pub fn queue_revoked_hold(
        &mut self,
        operation_id: String,
        reason: &'static str,
        uncertain: bool,
    ) {
        self.queue_revoked_hold_with_archived(operation_id, reason, uncertain, false);
    }

    pub fn queue_revoked_hold_with_archived(
        &mut self,
        operation_id: String,
        reason: &'static str,
        uncertain: bool,
        archived: bool,
    ) {
        self.queue_hold(
            operation_id,
            PendingRevokedHold {
                reason,
                uncertain,
                archived,
                superseded: false,
                sign_in: None,
            },
        );
    }

    /// Keep one hold for the next tick. A reason of the current sign-in always
    /// replaces one of a superseded sign-in and never the other way round, so
    /// an old refusal cannot gain effects on the channel by being combined
    /// with a newer hold (LC58-001).
    pub fn queue_hold(&mut self, operation_id: String, hold: PendingRevokedHold) {
        self.pending_revoked_holds
            .entry(operation_id)
            .and_modify(|existing| {
                existing.uncertain |= hold.uncertain;
                let different_sign_in = existing.sign_in.zip(hold.sign_in);
                let comes_from_newer_worker =
                    different_sign_in.is_some_and(|(first, second)| second > first);
                let comes_from_older_worker =
                    different_sign_in.is_some_and(|(first, second)| second < first);
                if !hold.superseded && (existing.superseded || comes_from_newer_worker) {
                    existing.superseded = false;
                    existing.sign_in = hold.sign_in;
                    existing.archived = hold.archived;
                    if existing.reason != "grant_revoked" {
                        existing.reason = hold.reason;
                    }
                    return;
                }
                if hold.reason == "grant_revoked" {
                    existing.reason = "grant_revoked";
                }
                if existing.superseded == hold.superseded
                    && !comes_from_older_worker
                    && hold.archived
                {
                    existing.archived = true;
                    existing.sign_in = hold.sign_in;
                }
            })
            .or_insert(hold);
    }

    pub fn pending_auth_loss(&self, profile_id: &str) -> Option<&str> {
        self.pending_stream_auth.get(profile_id).map(String::as_str)
    }

    pub fn has_pending_logout(&self, profile_id: &str) -> bool {
        self.pending_logout.contains_key(profile_id)
    }

    pub fn pending_logout_reason(&self, profile_id: &str) -> Option<&'static str> {
        self.pending_logout.get(profile_id).map(|pending| {
            if crate::profiles::is_revoked(Some(pending.preserved_error.as_str())) {
                "grant_revoked"
            } else {
                "profile_logged_out"
            }
        })
    }

    /// Whether an unpersisted logout or non-lock auth loss permits immediate
    /// re-login even while SQLite still shows the profile as connected (LC46-001).
    pub fn allows_relogin(&self, profile_id: &str) -> bool {
        self.has_pending_logout(profile_id)
            || self
                .pending_auth_loss(profile_id)
                .is_some_and(|error| error != "credential_store_unavailable")
    }

    pub fn has_pending_auth_loss(&self, profile_id: &str) -> bool {
        self.pending_stream_auth.contains_key(profile_id)
            || self.pending_logout.contains_key(profile_id)
    }

    pub fn pending_revocation(&self, profile_id: &str) -> bool {
        self.pending_auth_loss(profile_id)
            .is_some_and(|error| crate::profiles::is_revoked(Some(error)))
    }

    /// Nothing else brings back a pass that failed on this side.
    pub fn reconcile_soon(&mut self, profile_id: &str) {
        self.reconcile_later.insert(
            profile_id.to_owned(),
            std::time::Instant::now() + crate::workers::QUEUE_BACKOFF,
        );
    }

    /// A message waits behind an older one of its conversation. The next send
    /// of the profile that ends starts the queue, or else its usual time.
    pub fn hold_back(&mut self, profile_id: &str) {
        self.held_back.insert(profile_id.to_owned());
        self.reconcile_later
            .entry(profile_id.to_owned())
            .or_insert_with(|| std::time::Instant::now() + crate::workers::QUEUE_BACKOFF);
    }

    /// A send of this profile ended, so what waited behind it can be looked at.
    pub fn a_send_ended(&mut self, profile_id: &str) {
        if self.held_back.remove(profile_id) {
            self.reconcile_due.insert(profile_id.to_owned());
        }
    }

    /// Whether the queue said less than a second ago that this upload waits.
    pub fn was_behind(&mut self, operation_id: &str) -> bool {
        let now = std::time::Instant::now();
        self.upload_behind
            .retain(|_, at| now < *at + std::time::Duration::from_secs(1));
        self.upload_behind.contains_key(operation_id)
    }

    /// Whether an older message of its conversation keeps this upload waiting.
    /// The queue is read for it once a second at most.
    pub fn is_behind(
        &mut self,
        connection: &Connection,
        operation: &crate::messages::PendingUploadOperation,
    ) -> bool {
        if self.was_behind(&operation.operation_id) {
            return true;
        }
        let behind = crate::messages::waits_behind(
            connection,
            &operation.channel_id,
            &operation.operation_id,
            None,
        )
        .unwrap_or(true);
        if behind {
            self.upload_behind
                .insert(operation.operation_id.clone(), std::time::Instant::now());
        }
        behind
    }

    pub fn sign_in(&self, profile_id: &str) -> u64 {
        self.sign_ins.get(profile_id).copied().unwrap_or(0)
    }

    pub fn revocation_epoch(&self, profile_id: &str) -> u64 {
        self.revocation_epochs.get(profile_id).copied().unwrap_or(0)
    }

    pub fn revocation_reason(&self, profile_id: &str) -> &'static str {
        self.revocation_reasons
            .get(profile_id)
            .copied()
            .unwrap_or("grant_revoked")
    }

    pub fn bump_revocation_epoch(&mut self, profile_id: &str) {
        self.bump_revocation_epoch_with_reason(profile_id, "grant_revoked");
    }

    pub fn bump_revocation_epoch_with_reason(&mut self, profile_id: &str, reason: &'static str) {
        *self
            .revocation_epochs
            .entry(profile_id.to_owned())
            .or_insert(0) += 1;
        self.revocation_reasons
            .insert(profile_id.to_owned(), reason);
    }

    /// Invalidate all in-memory sync state for a channel when it detaches or
    /// reattaches so in-flight pages cannot clobber a reset cursor or keep
    /// draining a stopped channel (LC40B-001).
    pub fn reset_channel(&mut self, channel_id: &str) {
        self.bump_epoch(channel_id);
        self.stop_follow_up(channel_id);
        self.clear_gap(channel_id);
        self.clear_refusal(channel_id);
        self.hint_heads.remove(channel_id);
        self.hint_generations.remove(channel_id);
        self.poll_due.remove(channel_id);
        self.last_activity.remove(channel_id);
        self.ready_due.remove(channel_id);
        self.heads.remove(channel_id);
        self.failed_fetches.remove(channel_id);
        self.own_wait.remove(channel_id);
        self.reconcile_waiting.remove(channel_id);
        self.purge_due.remove(channel_id);
        self.purge_checked.remove(channel_id);
        self.purge_held.remove(channel_id);
        self.purge_retry_at.remove(channel_id);
        self.retirement_due.remove(channel_id);
        self.retirement_applied.remove(channel_id);
        self.retirement_cursor.remove(channel_id);
        self.retirement_retry_at.remove(channel_id);
    }

    pub fn is_inflight(&self, channel_id: &str) -> bool {
        self.inflight.contains(channel_id)
    }

    pub fn begin(&mut self, channel_id: &str) {
        self.inflight.insert(channel_id.to_owned());
    }

    pub fn finish(&mut self, channel_id: &str) {
        self.inflight.remove(channel_id);
    }

    pub fn continue_with(&mut self, channel_id: &str) {
        self.more.insert(channel_id.to_owned());
    }

    pub fn take_more(&mut self, channel_id: &str) -> bool {
        self.more.remove(channel_id)
    }

    pub fn gap_attempt(&mut self, channel_id: &str) -> u32 {
        let entry = self.gap_attempts.entry(channel_id.to_owned()).or_insert(0);
        *entry += 1;
        *entry
    }

    pub fn clear_gap(&mut self, channel_id: &str) {
        self.gap_attempts.remove(channel_id);
    }

    pub fn epoch(&self, channel_id: &str) -> u64 {
        self.epochs.get(channel_id).copied().unwrap_or(0)
    }

    pub fn bump_epoch(&mut self, channel_id: &str) {
        self.verified_publish_history.remove(channel_id);
        let entry = self.epochs.entry(channel_id.to_owned()).or_insert(0);
        *entry += 1;
    }

    pub fn record_head(&mut self, channel_id: &str, head_seq: i64, last_sync: String) {
        self.heads.insert(
            channel_id.to_owned(),
            HeadInfo {
                head_seq,
                last_sync,
            },
        );
    }

    pub fn note_refusal(&mut self, channel_id: &str) -> u32 {
        let entry = self.refusals.entry(channel_id.to_owned()).or_insert(0);
        *entry += 1;
        *entry
    }

    pub fn clear_refusal(&mut self, channel_id: &str) {
        self.refusals.remove(channel_id);
        self.retry_at.remove(channel_id);
    }

    /// Mark one channel as owing a tombstone probe before any replay. A new
    /// trigger (start, reconnect, re-login) invalidates an earlier check.
    pub fn require_purge_check(&mut self, channel_id: &str) {
        self.verified_publish_history.remove(channel_id);
        self.purge_checked.remove(channel_id);
        self.purge_held.remove(channel_id);
        self.purge_retry_at.remove(channel_id);
        self.purge_due.insert(channel_id.to_owned());
    }

    pub fn purge_checked(&self, channel_id: &str) -> bool {
        self.purge_checked.contains(channel_id)
    }

    /// Whether this computer knows enough about the channel to send queued work:
    /// it was not deleted, and removed threads are known (F-042, F-047).
    pub fn may_replay(&self, channel_id: &str) -> bool {
        self.purge_checked(channel_id) && self.retirement_applied(channel_id)
    }

    pub fn note_publish_history(&mut self, channel_id: &str) {
        self.verified_publish_history.insert(channel_id.to_owned());
    }

    /// Initial shares have no task feed event to anchor their replay to.
    /// Require one verified channel catch-up after startup or reconnection.
    pub fn ready_to_publish_share(&mut self, channel_id: &str) -> bool {
        if !self.may_replay(channel_id) {
            self.want_replay(channel_id);
            return false;
        }
        if !self.verified_publish_history.contains(channel_id) {
            if !self.is_inflight(channel_id) {
                self.continue_with(channel_id);
            }
            return false;
        }
        true
    }

    /// Ask for the checks `may_replay` needs, unless they are already under way.
    pub fn want_replay(&mut self, channel_id: &str) {
        if self.purge_held(channel_id) {
            return;
        }
        if !self.purge_checked(channel_id) && !self.purge_inflight(channel_id) {
            self.purge_due.insert(channel_id.to_owned());
        }
        if !self.retirement_applied(channel_id) && !self.retirement_inflight(channel_id) {
            self.retirement_due.insert(channel_id.to_owned());
        }
    }

    pub fn purge_held(&self, channel_id: &str) -> bool {
        self.purge_held.contains(channel_id)
    }

    pub fn mark_purge_checked(&mut self, channel_id: &str) {
        self.purge_due.remove(channel_id);
        self.purge_held.remove(channel_id);
        self.purge_retry_at.remove(channel_id);
        self.purge_checked.insert(channel_id.to_owned());
    }

    /// A 404 without a tombstone is `membership_revoked`: replay is held and
    /// nothing is cleaned up (S7-R6).
    pub fn mark_purge_held(&mut self, channel_id: &str) {
        self.purge_due.remove(channel_id);
        self.purge_retry_at.remove(channel_id);
        self.purge_checked.remove(channel_id);
        self.purge_held.insert(channel_id.to_owned());
    }

    /// An inconclusive answer keeps the channel due and waits out a backoff.
    pub fn schedule_purge_retry(&mut self, channel_id: &str, delay: std::time::Duration) {
        self.purge_retry_at
            .insert(channel_id.to_owned(), std::time::Instant::now() + delay);
    }

    pub fn purge_retry_ready(&self, channel_id: &str) -> bool {
        self.purge_retry_at
            .get(channel_id)
            .is_none_or(|at| std::time::Instant::now() >= *at)
    }

    pub fn take_purge_due(&mut self, channel_id: &str) -> bool {
        self.purge_due.remove(channel_id)
    }

    pub fn queue_pending_uncertain(
        &mut self,
        operation_id: String,
        profile_id: String,
        revocation_epoch: u64,
        mark_uncertain: bool,
    ) {
        self.pending_uncertain
            .entry(operation_id)
            .and_modify(|existing| {
                if revocation_epoch < existing.revocation_epoch {
                    existing.revocation_epoch = revocation_epoch;
                }
                existing.mark_uncertain |= mark_uncertain;
            })
            .or_insert(PendingUncertain {
                profile_id,
                revocation_epoch,
                mark_uncertain,
            });
    }

    pub fn purge_inflight(&self, channel_id: &str) -> bool {
        self.purge_inflight.contains_key(channel_id)
    }

    pub fn begin_purge_probe(&mut self, channel_id: &str, epoch: u64) {
        self.purge_inflight.insert(channel_id.to_owned(), epoch);
    }

    pub fn finish_purge_probe(&mut self, channel_id: &str, epoch: u64) {
        if self.purge_inflight.get(channel_id).copied() == Some(epoch) {
            self.purge_inflight.remove(channel_id);
        }
    }

    /// Drop all process-local purge state for one channel. A confirmed purge
    /// never restarts, so the channel leaves every queue.
    pub fn clear_purge(&mut self, channel_id: &str) {
        self.purge_due.remove(channel_id);
        self.purge_checked.remove(channel_id);
        self.purge_held.remove(channel_id);
        self.purge_retry_at.remove(channel_id);
        self.purge_inflight.remove(channel_id);
    }

    /// Mark one channel as owing the retirement feed before any replay or
    /// ingest (F-047). A new trigger (start, reconnect, re-login, or a page
    /// with a higher retention revision) invalidates an earlier application.
    pub fn require_retirement_check(&mut self, channel_id: &str) {
        self.retirement_applied.remove(channel_id);
        self.retirement_retry_at.remove(channel_id);
        self.retirement_due.insert(channel_id.to_owned());
    }

    pub fn retirement_applied(&self, channel_id: &str) -> bool {
        self.retirement_applied.contains(channel_id)
    }

    /// The cursor the next feed page asks from: the in-run partial progress if
    /// it is ahead of the persisted applied revision, else the persisted value.
    /// The secondary message cursor continues a group split across pages; a
    /// restart has no in-run cursor and refetches from the persisted revision.
    pub fn retirement_cursor_for(&self, channel_id: &str, persisted: i64) -> (i64, Option<String>) {
        match self.retirement_cursor.get(channel_id) {
            Some((revision, message_id)) if *revision > persisted => {
                (*revision, message_id.clone())
            }
            Some((revision, message_id)) if *revision == persisted => {
                (persisted, message_id.clone())
            }
            _ => (persisted, None),
        }
    }

    /// Record one applied page's cursor. It is kept in memory until the last
    /// page lands, so a partial page is applied and the remainder refetched with
    /// the secondary `(revision, message_id)` cursor.
    pub fn note_retirement_page(
        &mut self,
        channel_id: &str,
        next_after_revision: i64,
        next_after_message_id: Option<String>,
    ) {
        self.retirement_cursor.insert(
            channel_id.to_owned(),
            (next_after_revision, next_after_message_id),
        );
    }

    /// The feed had nothing more to give, so the cursor within it is over.
    pub fn end_retirement_pass(&mut self, channel_id: &str) {
        self.retirement_cursor.remove(channel_id);
    }

    pub fn mark_retirement_applied(&mut self, channel_id: &str) {
        self.retirement_due.remove(channel_id);
        self.retirement_retry_at.remove(channel_id);
        self.retirement_applied.insert(channel_id.to_owned());
    }

    /// A page that reports a higher retention revision was fetched before the
    /// feed landed. It is discarded and the channel is due again; the feed
    /// applies first and the caller refetches from the same cursor.
    pub fn retirement_page_discarded(&mut self, channel_id: &str) {
        self.stop_follow_up(channel_id);
        self.require_retirement_check(channel_id);
        // The feed runs after the tombstone probe, so a channel that was never
        // probed in this daemon owes one now.
        if !self.purge_checked(channel_id) && !self.purge_held(channel_id) {
            self.purge_due.insert(channel_id.to_owned());
        }
    }

    pub fn schedule_retirement_retry(&mut self, channel_id: &str, delay: std::time::Duration) {
        self.retirement_retry_at
            .insert(channel_id.to_owned(), std::time::Instant::now() + delay);
        self.retirement_due.insert(channel_id.to_owned());
    }

    pub fn retirement_retry_ready(&self, channel_id: &str) -> bool {
        self.retirement_retry_at
            .get(channel_id)
            .is_none_or(|at| std::time::Instant::now() >= *at)
    }

    pub fn take_retirement_due(&mut self, channel_id: &str) -> bool {
        self.retirement_due.remove(channel_id)
    }

    pub fn retirement_inflight(&self, channel_id: &str) -> bool {
        self.retirement_inflight.contains_key(channel_id)
    }

    pub fn begin_retirement_fetch(&mut self, channel_id: &str, epoch: u64) {
        self.retirement_inflight
            .insert(channel_id.to_owned(), epoch);
    }

    pub fn finish_retirement_fetch(&mut self, channel_id: &str, epoch: u64) {
        if self.retirement_inflight.get(channel_id).copied() == Some(epoch) {
            self.retirement_inflight.remove(channel_id);
        }
    }

    /// Drop all process-local retirement state for one channel. A confirmed
    /// purge never restarts, so the channel leaves every queue.
    pub fn clear_retirement(&mut self, channel_id: &str) {
        self.retirement_due.remove(channel_id);
        self.retirement_applied.remove(channel_id);
        self.retirement_cursor.remove(channel_id);
        self.retirement_retry_at.remove(channel_id);
        self.retirement_inflight.remove(channel_id);
    }

    /// Keep the channel scheduled and wait before the next attempt. The flag
    /// stays in `more` so the daemon loop's follow-up check picks it up when
    /// the backoff expires.
    pub fn schedule_retry(&mut self, channel_id: &str, delay: std::time::Duration) {
        self.more.insert(channel_id.to_owned());
        self.own_wait.remove(channel_id);
        self.retry_at
            .insert(channel_id.to_owned(), std::time::Instant::now() + delay);
    }

    /// A fetch brought nothing. While the socket is up nobody else asks again, so
    /// this does: after 1, 2, 4 and so on up to 60 seconds.
    pub fn retry_fetch(&mut self, channel_id: &str) {
        let failed = self
            .failed_fetches
            .entry(channel_id.to_owned())
            .or_insert(0);
        let delay = std::time::Duration::from_secs((1u64 << (*failed).min(6)).min(60));
        *failed += 1;
        if !self.more.contains(channel_id) {
            self.schedule_retry(channel_id, delay);
            self.own_wait.insert(channel_id.to_owned());
        }
    }

    pub fn fetch_worked(&mut self, channel_id: &str) {
        self.failed_fetches.remove(channel_id);
    }

    pub fn retry_ready(&self, channel_id: &str) -> bool {
        self.retry_at
            .get(channel_id)
            .is_none_or(|at| std::time::Instant::now() >= *at)
    }

    pub fn clear_retry(&mut self, channel_id: &str) {
        self.retry_at.remove(channel_id);
    }

    pub fn stop_follow_up(&mut self, channel_id: &str) {
        self.more.remove(channel_id);
        self.retry_at.remove(channel_id);
    }

    /// Record a stream state change for one profile. The last hint time is
    /// carried forward so `sync status` keeps it across reconnects.
    pub fn note_stream(&mut self, profile_id: &str, state: &str, backoff_ms: u64) {
        let last_hint_at = self.last_hint_at.get(profile_id).cloned();
        let mut info = StreamInfo::new(state, backoff_ms);
        info.last_hint_at = last_hint_at;
        self.streams.insert(profile_id.to_owned(), info);
    }

    /// Coalesce one hint to the highest head for its channel and schedule an
    /// immediate fetch. A hint for a stopped channel is harmless: it is only
    /// scheduled when the channel is a running target.
    pub fn note_hint(
        &mut self,
        profile_id: &str,
        channel_id: &str,
        head_seq: i64,
        generation: i64,
    ) {
        let entry = self
            .hint_heads
            .entry(channel_id.to_owned())
            .or_insert(head_seq);
        *entry = (*entry).max(head_seq);
        self.hint_generations
            .insert(channel_id.to_owned(), generation);
        self.poll_due
            .insert(channel_id.to_owned(), std::time::Instant::now());
        self.last_activity
            .insert(channel_id.to_owned(), std::time::Instant::now());
        let now = now_text();
        self.last_hint_at.insert(profile_id.to_owned(), now);
        if let Some(info) = self.streams.get_mut(profile_id) {
            info.last_hint_at = self.last_hint_at.get(profile_id).cloned();
        }
    }

    /// A reconnecting client fetches every running channel immediately.
    pub fn note_ready(&mut self, _profile_id: &str, channels: &[(String, i64)]) {
        let now = std::time::Instant::now();
        for (channel_id, _head) in channels {
            self.poll_due.insert(channel_id.clone(), now);
            self.last_activity.insert(channel_id.clone(), now);
            self.ready_due.insert(channel_id.clone());
            // What failed before belongs to the outage. A wait that the server
            // asked for still counts.
            self.failed_fetches.remove(channel_id);
            if self.own_wait.remove(channel_id) {
                self.retry_at.remove(channel_id);
            }
        }
    }

    pub fn has_ready(&self, channel_id: &str) -> bool {
        self.ready_due.contains(channel_id)
    }

    /// A `ready`-driven fetch is consumed only when the job was submitted, so a
    /// failure retries it on the next tick.
    pub fn take_ready(&mut self, channel_id: &str) -> bool {
        self.ready_due.remove(channel_id)
    }

    /// Whether the profile's hint socket is currently up. Polling is a fallback
    /// and runs only while the socket is down or a hint/`ready` needs a fetch.
    pub fn stream_connected(&self, profile_id: &str) -> bool {
        self.streams
            .get(profile_id)
            .is_some_and(|info| info.state == crate::client::ws::StreamState::Connected.as_str())
    }

    /// A lapsed credential, grant or membership pauses only this profile's
    /// stream. Re-login clears the pause; no reconnect is attempted until then.
    pub fn note_stream_paused(&mut self, profile_id: &str) {
        self.paused_streams.insert(profile_id.to_owned());
    }

    pub fn clear_stream_paused(&mut self, profile_id: &str) {
        self.paused_streams.remove(profile_id);
    }

    pub fn stream_paused(&self, profile_id: &str) -> bool {
        self.paused_streams.contains(profile_id)
    }

    /// A channel is active if it has a binding or observed a change within the
    /// last ten minutes; otherwise it is idle and polls less often.
    pub fn recently_active(&self, channel_id: &str, now: std::time::Instant) -> bool {
        self.last_activity
            .get(channel_id)
            .is_some_and(|at| now.saturating_duration_since(*at) < ACTIVE_WINDOW)
    }

    /// Remove the pending hint for a channel after a fetch completed. A hint
    /// that arrived while the fetch was in flight schedules one more page.
    pub fn take_hint(&mut self, channel_id: &str) -> Option<i64> {
        self.hint_generations.remove(channel_id);
        self.hint_heads.remove(channel_id)
    }

    pub fn has_hint(&self, channel_id: &str) -> bool {
        self.hint_heads.contains_key(channel_id)
    }

    pub fn poll_ready(&self, channel_id: &str, now: std::time::Instant) -> bool {
        self.has_hint(channel_id) || self.poll_due.get(channel_id).is_none_or(|at| now >= *at)
    }

    pub fn schedule_poll(&mut self, channel_id: &str, at: std::time::Instant) {
        self.poll_due.insert(channel_id.to_owned(), at);
    }

    /// The polling fallback is active once a fetch succeeds without a socket.
    /// The reconnect backoff is preserved so the status still shows how long
    /// until the next socket attempt.
    pub fn note_polling(&mut self, profile_id: &str) {
        if self.stream_connected(profile_id) {
            return;
        }
        let backoff_ms = self
            .streams
            .get(profile_id)
            .map(|info| info.backoff_ms)
            .unwrap_or(0);
        self.note_stream(
            profile_id,
            crate::client::ws::StreamState::Polling.as_str(),
            backoff_ms,
        );
    }
}

/// A capped exponential backoff for a repeated refusal: 250 ms, 500 ms, 1 s.
pub fn refusal_backoff(count: u32) -> std::time::Duration {
    let shift = count.saturating_sub(1).min(3);
    std::time::Duration::from_millis(250u64 << shift)
}

pub fn now_text() -> String {
    crate::server::events::rfc3339_utc(SystemTime::now())
}

pub fn parse_events_page(value: &Value) -> Result<EventsPage, ErrorBody> {
    let events = value
        .get("events")
        .and_then(Value::as_array)
        .ok_or_else(invalid_remote_response)?;
    if events.len() > MAX_PAGE_ROWS {
        return Err(invalid_remote_response());
    }
    let mut parsed = Vec::with_capacity(events.len());
    for event in events {
        parsed.push(parse_event(event)?);
    }
    let next_after_seq = integer(value, "next_after_seq")?;
    let head_seq = integer(value, "head_seq")?;
    let generation = integer(value, "generation")?;
    let visible_from_seq = integer(value, "visible_from_seq")?;
    let has_more = boolean(value, "has_more")?;
    // Reject impossible negative/zero bounds and inconsistent non-empty/has_more
    // cursors ahead of head_seq (LC53D-002 / LC53C-002 / SC53-001), while still
    // accepting empty `!has_more` pages where `next_after_seq > head_seq >= 0`
    // so genuine server-restore regressions reach `SERVER_REGRESSION`.
    if head_seq < 0
        || visible_from_seq < 0
        || next_after_seq < 0
        || generation < 1
        || (has_more && parsed.is_empty())
        || (!parsed.is_empty() && next_after_seq > head_seq)
        || (has_more && next_after_seq > head_seq)
    {
        return Err(invalid_remote_response());
    }
    Ok(EventsPage {
        events: parsed,
        next_after_seq,
        head_seq,
        generation,
        visible_from_seq,
        has_more,
        retention_revision: retention_revision(value)?,
    })
}

pub fn parse_snapshot_page(value: &Value) -> Result<SnapshotPage, ErrorBody> {
    let messages = value
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(invalid_remote_response)?;
    if messages.len() > MAX_PAGE_ROWS {
        return Err(invalid_remote_response());
    }
    let mut parsed = Vec::with_capacity(messages.len());
    for message in messages {
        parsed.push(parse_message(message)?);
    }
    let generation = integer(value, "generation")?;
    let snapshot_head = integer(value, "snapshot_head")?;
    let visible_from_seq = integer(value, "visible_from_seq")?;
    let next_after_seq = integer(value, "next_after_seq")?;
    let has_more = boolean(value, "has_more")?;
    if generation < 1
        || snapshot_head < 0
        || visible_from_seq < 0
        || next_after_seq < 0
        || (has_more && next_after_seq > snapshot_head)
    {
        return Err(invalid_remote_response());
    }
    Ok(SnapshotPage {
        channel_id: string(value, "channel_id")?,
        phase: lifecycle_phase(value)?,
        generation,
        snapshot_head,
        visible_from_seq,
        messages: parsed,
        next_after_seq,
        has_more,
        retention_revision: retention_revision(value)?,
        own_agents: value
            .get("own_agents")
            .and_then(Value::as_array)
            .map(|agents| {
                agents
                    .iter()
                    .map(|agent| {
                        let visible_from_seq = integer(agent, "visible_from_seq")?;
                        if visible_from_seq < 0 {
                            return Err(invalid_remote_response());
                        }
                        Ok(OwnAgent {
                            agent_id: string(agent, "agent_id")?,
                            name: string(agent, "name")?,
                            visible_from_seq,
                        })
                    })
                    .collect::<Result<_, ErrorBody>>()
            })
            .transpose()?,
    })
}

/// A server older than schema 013 omits the field; a present value must be a
/// non-negative integer. F-044 only carries it for the later trim stories.
fn retention_revision(value: &Value) -> Result<i64, ErrorBody> {
    match value.get("retention_revision") {
        None => Ok(0),
        Some(value) => match value.as_i64() {
            Some(revision) if revision >= 0 => Ok(revision),
            _ => Err(invalid_remote_response()),
        },
    }
}

/// Parse one bounded retirement feed page (F-047). The server returns IDs and
/// timestamps only; every ID is validated before anything is applied.
pub fn parse_retirement_feed(value: &Value) -> Result<RetirementFeed, ErrorBody> {
    let records = value
        .get("records")
        .and_then(Value::as_array)
        .ok_or_else(invalid_remote_response)?;
    if records.len() > MAX_PAGE_ROWS {
        return Err(invalid_remote_response());
    }
    let mut parsed = Vec::with_capacity(records.len());
    for record in records {
        let message_id = string(record, "message_id")?;
        let thread_id = string(record, "thread_id")?;
        let retired_at = string(record, "retired_at")?;
        if Uuid::parse_str(&message_id).is_err()
            || Uuid::parse_str(&thread_id).is_err()
            || retired_at.is_empty()
        {
            return Err(invalid_remote_response());
        }
        parsed.push(RetirementRecord {
            message_id,
            thread_id,
            retired_at,
        });
    }
    let retention_revision = integer(value, "retention_revision")?;
    let next_after_revision = integer(value, "next_after_revision")?;
    let complete_through_revision = integer(value, "complete_through_revision")?;
    if retention_revision < 0 || next_after_revision < 0 || complete_through_revision < 0 {
        return Err(invalid_remote_response());
    }
    let next_after_message_id = match value.get("next_after_message_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(message_id)) => {
            if Uuid::parse_str(message_id).is_err() {
                return Err(invalid_remote_response());
            }
            Some(message_id.clone())
        }
        Some(_) => return Err(invalid_remote_response()),
    };
    Ok(RetirementFeed {
        channel_id: string(value, "channel_id")?,
        retention_revision,
        records: parsed,
        next_after_revision,
        next_after_message_id,
        complete_through_revision,
        has_more: boolean(value, "has_more")?,
    })
}

/// The highest server retention revision whose retirement records this device
/// has fully applied. The ingest barrier compares a page against this cursor,
/// not the mirrored revision, so a partial feed page cannot let a page be
/// ingested before the rest of its retirement group has been applied (F-047).
pub fn local_retirement_applied_revision(
    connection: &Connection,
    channel_id: &str,
) -> Result<i64, ErrorBody> {
    connection
        .query_row(
            "SELECT retirement_applied_revision FROM channels WHERE channel_id = ?1",
            params![channel_id],
            |row| row.get(0),
        )
        .map_err(|_| journal_error())
}

/// Apply one retirement feed page in one journal transaction (F-047). The
/// caller has already matched the page's server channel ID to the channel's
/// remote ID. For each retired message that exists locally, the cached subject,
/// body, digest and attachments are cleared into a `server_retirement`
/// placeholder; queued, uncertain and held replies to a retired parent or
/// thread are held `thread_retired` without being failed. Events, the cursor,
/// receipts, actor columns and the thread shape stay, and the generation does
/// not change. The applied cursor advances only to `complete_through_revision`,
/// so a mid-group page never claims a revision it has not fully seen; the
/// remainder is fetched with the secondary cursor and re-applying a record is
/// idempotent.
pub fn apply_retirements(
    connection: &mut Connection,
    channel_id: &str,
    feed: &RetirementFeed,
) -> Result<RetirementResult, ErrorBody> {
    let retired_threads: std::collections::BTreeSet<String> = feed
        .records
        .iter()
        .map(|record| record.thread_id.clone())
        .collect();
    let retired_messages: std::collections::BTreeSet<String> = feed
        .records
        .iter()
        .map(|record| record.message_id.clone())
        .collect();
    let now = now_text();
    let transaction = connection.transaction().map_err(|_| journal_error())?;
    let detached_or_purged: Option<bool> = transaction
        .query_row(
            "SELECT detached_at IS NOT NULL OR observed_state = 'purged'
             FROM channels WHERE channel_id = ?1",
            params![channel_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| journal_error())?;
    match detached_or_purged {
        None => return Err(journal_error()),
        // A detach or confirmed purge may have committed while the retirement
        // feed was in flight (LC41B-001, LC51D-002). Apply nothing to the
        // detached or purged channel so preserved local history/cache stay intact.
        Some(true) => return Ok(RetirementResult::default()),
        Some(false) => {}
    }
    let mut result = RetirementResult::default();
    let mut cache_paths: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for record in &feed.records {
        // The names of the files are part of the content.
        transaction
            .execute(
                "UPDATE outbox SET staged_files = '[]'
                 WHERE channel_id = ?1 AND message_id = ?2
                   AND state IN ('accepted', 'failed')",
                params![channel_id, record.message_id],
            )
            .map_err(|_| journal_error())?;
        // A message this device never cached has no row: nothing to clear.
        let present: bool = transaction
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM messages WHERE channel_id = ?1 AND message_id = ?2)",
                params![channel_id, record.message_id],
                |row| row.get(0),
            )
            .map_err(|_| journal_error())?;
        if !present {
            continue;
        }
        {
            let mut statement = transaction
                .prepare(
                    "SELECT cache_path FROM message_attachments
                     WHERE channel_id = ?1 AND message_id = ?2 AND cache_path IS NOT NULL",
                )
                .map_err(|_| journal_error())?;
            let rows = statement
                .query_map(params![channel_id, record.message_id], |row| {
                    row.get::<_, String>(0)
                })
                .map_err(|_| journal_error())?;
            for row in rows {
                cache_paths.insert(row.map_err(|_| journal_error())?);
            }
        }
        let cleared = transaction
            .execute(
                "UPDATE messages
                 SET subject = '', body = '', manifest_digest = NULL,
                     evicted_at = ?3, eviction_reason = 'server_retirement'
                 WHERE channel_id = ?1 AND message_id = ?2
                   AND (subject <> '' OR body <> '' OR manifest_digest IS NOT NULL
                        OR evicted_at IS NULL
                        OR COALESCE(eviction_reason, '') <> 'server_retirement')",
                params![channel_id, record.message_id, now],
            )
            .map_err(|_| journal_error())?;
        if cleared > 0 {
            result.messages += 1;
        }
        result.attachments += transaction
            .execute(
                "DELETE FROM message_attachments WHERE channel_id = ?1 AND message_id = ?2",
                params![channel_id, record.message_id],
            )
            .map_err(|_| journal_error())? as i64;
    }
    result.held = crate::messages::hold_retired_in_transaction(
        &transaction,
        channel_id,
        &retired_threads,
        &retired_messages,
    )? as i64;
    transaction
        .execute(
            "UPDATE channels
             SET retirement_applied_revision = MAX(retirement_applied_revision, ?2)
             WHERE channel_id = ?1",
            params![channel_id, feed.complete_through_revision],
        )
        .map_err(|_| journal_error())?;
    transaction
        .execute(
            "UPDATE channels SET retention_revision = MAX(retention_revision, ?2)
             WHERE channel_id = ?1",
            params![channel_id, feed.retention_revision],
        )
        .map_err(|_| journal_error())?;
    transaction.commit().map_err(|_| journal_error())?;
    // A cache file still referenced by another message is never deleted.
    for path in cache_paths {
        let still_referenced: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM message_attachments
                 WHERE channel_id = ?1 AND cache_path = ?2)",
                params![channel_id, path],
                |row| row.get(0),
            )
            .map_err(|_| journal_error())?;
        if !still_referenced {
            result.cache_files.push(std::path::PathBuf::from(path));
        }
    }
    Ok(result)
}

fn lifecycle_phase(value: &Value) -> Result<String, ErrorBody> {
    let phase = string(value, "phase")?;
    match phase.as_str() {
        "open" | "archived" => Ok(phase),
        _ => Err(invalid_remote_response()),
    }
}

fn parse_event(value: &Value) -> Result<RemoteEvent, ErrorBody> {
    let attribution = value
        .get("attribution")
        .ok_or_else(invalid_remote_response)?;
    Ok(RemoteEvent {
        seq: integer(value, "seq")?,
        event_id: string(value, "event_id")?,
        kind: string(value, "kind")?,
        payload: match value.get("payload") {
            Some(Value::String(payload)) => payload.clone(),
            Some(other) => other.to_string(),
            None => "{}".to_owned(),
        },
        created_at: string(value, "created_at")?,
        attribution: Attribution {
            account_id: label(attribution, "account_id"),
            device_id: label(attribution, "device_id"),
            agent_id: label(attribution, "agent_id"),
            agent_name: label(attribution, "agent"),
            username: label(attribution, "username"),
            hostname: label(attribution, "hostname"),
            session_id: label(attribution, "session_id"),
        },
        message: match value.get("message") {
            None | Some(Value::Null) => None,
            Some(message) => Some(parse_message(message)?),
        },
    })
}

fn parse_message(value: &Value) -> Result<RemoteMessage, ErrorBody> {
    Ok(RemoteMessage {
        seq: integer(value, "seq")?,
        message_id: string(value, "message_id")?,
        thread_id: string(value, "thread_id")?,
        parent_id: optional_string(value, "parent_id"),
        sender_agent_id: string(value, "sender_agent_id")?,
        recipient_agent_id: optional_string(value, "recipient_agent_id"),
        sender: string(value, "sender")?,
        recipient: optional_string(value, "recipient"),
        kind: string(value, "kind")?,
        requires_response: boolean(value, "requires_response")?,
        subject: string(value, "subject")?,
        body: string(value, "body")?,
        created_at: string(value, "created_at")?,
        attribution: value.get("attribution").map(|attribution| Attribution {
            account_id: label(attribution, "account_id"),
            device_id: label(attribution, "device_id"),
            agent_id: label(attribution, "agent_id"),
            agent_name: label(attribution, "agent"),
            username: label(attribution, "username"),
            hostname: label(attribution, "hostname"),
            session_id: label(attribution, "session_id"),
        }),
        retired: value
            .get("retired")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        attachments: parse_attachments(value)?,
    })
}

fn parse_attachments(message: &Value) -> Result<Vec<RemoteAttachment>, ErrorBody> {
    let mut parsed = Vec::new();
    for value in message
        .get("attachments")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let index = integer(value, "file_id")?;
        let Some(blob_id) = optional_string(value, "blob_id") else {
            continue;
        };
        if Uuid::parse_str(&blob_id).is_err() || !(1..=16).contains(&index) {
            continue;
        }
        parsed.push(RemoteAttachment {
            index,
            blob_id,
            name: string(value, "name")?,
            size_bytes: integer(value, "size_bytes")?,
            sha256: string(value, "sha256")?,
        });
    }
    Ok(parsed)
}

/// Insert the cursor row when the channel is first adopted. The cursor starts
/// exactly at the first event the member may read.
pub fn ensure_cursor(
    connection: &Connection,
    channel_id: &str,
    device_id: &str,
    visible_from_seq: i64,
) -> Result<Cursor, ErrorBody> {
    connection
        .execute(
            "INSERT INTO sync_cursors
             (channel_id, device_id, last_seq, snapshot_head, state, last_error, updated_at)
             VALUES (?1, ?2, ?3, NULL, 'idle', NULL, ?4)
             ON CONFLICT(channel_id, device_id) DO NOTHING",
            params![
                channel_id,
                device_id,
                (visible_from_seq - 1).max(0),
                now_text()
            ],
        )
        .map_err(|_| journal_error())?;
    cursor(connection, channel_id, device_id)?.ok_or_else(journal_error)
}

pub fn cursor(
    connection: &Connection,
    channel_id: &str,
    device_id: &str,
) -> Result<Option<Cursor>, ErrorBody> {
    connection
        .query_row(
            "SELECT last_seq, snapshot_head, snapshot_generation, state, last_error
             FROM sync_cursors WHERE channel_id = ?1 AND device_id = ?2",
            params![channel_id, device_id],
            |row| {
                Ok(Cursor {
                    last_seq: row.get(0)?,
                    snapshot_head: row.get(1)?,
                    snapshot_generation: row.get(2)?,
                    state: row.get(3)?,
                    last_error: row.get(4)?,
                })
            },
        )
        .optional()
        .map_err(|_| journal_error())
}

/// The profile's own agent IDs in one channel. Ingest never rewrites them to
/// `remote_peer`.
fn own_agents(connection: &Connection, channel_id: &str) -> Result<Vec<String>, ErrorBody> {
    let mut statement = connection
        .prepare(
            "SELECT agent_id FROM memberships
             WHERE channel_id = ?1 AND origin = 'remote_self'",
        )
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map(params![channel_id], |row| row.get::<_, String>(0))
        .map_err(|_| journal_error())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|_| journal_error())
}

/// Whether the channel was restored after the archive that this event is about.
fn is_undone(payload: &str, generation: i64) -> bool {
    serde_json::from_str::<Value>(payload)
        .ok()
        .and_then(|payload| payload["generation"].as_i64())
        .is_some_and(|archived| archived < generation)
}

/// Whose agents they are, as a rebuilt channel learns it. The events that told
/// it are older than the snapshot and are never read.
fn follow_owners(
    connection: &Connection,
    channel_id: &str,
    owned: &[OwnAgent],
) -> Result<(), ErrorBody> {
    for agent in owned {
        ensure_actor(connection, channel_id, &[], &agent.agent_id, &agent.name)?;
        set_name(connection, channel_id, &agent.agent_id, &agent.name)?;
        connection
            .execute(
                "UPDATE memberships SET origin = 'remote_self', visible_from_seq = ?3
                 WHERE channel_id = ?1 AND agent_id = ?2 AND origin LIKE 'remote_%'",
                params![channel_id, agent.agent_id, agent.visible_from_seq],
            )
            .map_err(|_| journal_error())?;
    }
    let owned: Vec<&str> = owned.iter().map(|agent| agent.agent_id.as_str()).collect();
    connection
        .execute(
            "UPDATE memberships SET origin = 'remote_peer'
             WHERE channel_id = ?1 AND origin = 'remote_self'
               AND agent_id NOT IN (SELECT value FROM json_each(?2))",
            params![channel_id, json!(owned).to_string()],
        )
        .map_err(|_| journal_error())?;
    Ok(())
}

/// Cancel pending wake records for any agent that was demoted from `remote_self`
/// to `remote_peer`, and return the affected binding IDs so running launchers
/// can be stopped (SC38-003).
fn cancel_demoted_wakes(
    connection: &Connection,
    channel_id: &str,
    previous_own: &[String],
    current_own: &[String],
    cancelled_bindings: &mut Vec<String>,
) {
    for agent_id in previous_own {
        if !current_own.contains(agent_id) {
            cancelled_bindings.extend(crate::wake::cancel_agent(
                connection,
                channel_id,
                agent_id,
                crate::wake::CLASS_MEMBERSHIP_REVOKED,
            ));
        }
    }
}

/// Somebody gave an agent another name. Messages keep the name they were written
/// under; only who can be addressed under which name changes.
fn follow_rename(
    connection: &Connection,
    channel_id: &str,
    payload: &str,
) -> Result<(), ErrorBody> {
    let payload = serde_json::from_str::<Value>(payload).unwrap_or_default();
    match (payload["agent_id"].as_str(), payload["agent"].as_str()) {
        (Some(agent_id), Some(name)) => set_name(connection, channel_id, agent_id, name),
        _ => Ok(()),
    }
}

/// A name has one agent on the server. Another agent that has it here was renamed
/// or is gone, so it gives way.
pub(crate) fn free_agent_name(
    connection: &Connection,
    channel_id: &str,
    agent_id: &str,
    name: &str,
) -> Result<(), ErrorBody> {
    connection
        .query_row(
            "SELECT agent_id FROM memberships
             WHERE channel_id = ?1 AND display_name = ?2 AND agent_id <> ?3",
            params![channel_id, name, agent_id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .and_then(|holder| match holder {
            Some(holder) => connection.execute(
                RENAME,
                params![channel_id, holder, stand_in_name(name, &holder)],
            ),
            None => Ok(0),
        })
        .map(|_| ())
        .map_err(|_| journal_error())
}

const RENAME: &str = "UPDATE memberships SET display_name = ?3
                      WHERE channel_id = ?1 AND agent_id = ?2 AND display_name <> ?3";

/// Record the name an agent has on the server.
fn set_name(
    connection: &Connection,
    channel_id: &str,
    agent_id: &str,
    name: &str,
) -> Result<(), ErrorBody> {
    if !crate::names::is_valid_short_name(name) {
        return Ok(());
    }
    if !is_member(connection, channel_id, agent_id)? {
        return Ok(());
    }
    free_agent_name(connection, channel_id, agent_id, name)?;
    connection
        .execute(RENAME, params![channel_id, agent_id, name])
        .map_err(|_| journal_error())?;
    Ok(())
}

pub(crate) fn is_member(
    connection: &Connection,
    channel_id: &str,
    agent_id: &str,
) -> Result<bool, ErrorBody> {
    connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM memberships WHERE channel_id = ?1 AND agent_id = ?2)",
            params![channel_id, agent_id],
            |row| row.get(0),
        )
        .map_err(|_| journal_error())
}

/// What an agent is called here while another one has its name.
fn stand_in_name(name: &str, agent_id: &str) -> String {
    let prefix: String = name.chars().take(23).collect();
    let id: String = agent_id.chars().take(8).collect();
    format!("{prefix}~{id}")
}

/// An agent left, perhaps from another computer. It no longer stands for this
/// person here.
fn follow_departure(
    connection: &Connection,
    channel_id: &str,
    payload: &str,
) -> Result<(), ErrorBody> {
    let payload = serde_json::from_str::<Value>(payload).unwrap_or_default();
    // One agent left, or a person with all of theirs.
    let all = payload["agent_ids"].as_array().into_iter().flatten();
    for agent_id in all.chain([&payload["agent_id"]]).filter_map(Value::as_str) {
        crate::messages::give_up_agent(connection, channel_id, agent_id)?;
    }
    Ok(())
}

/// An agent joined or changed hands. Only the person it belongs to may bind and use it, and
/// which agents these are is known here from `origin`.
fn follow_assignment(
    connection: &Connection,
    channel_id: &str,
    own: &[String],
    payload: &str,
) -> Result<(), ErrorBody> {
    let Ok(payload) = serde_json::from_str::<Value>(payload) else {
        return Ok(());
    };
    let (Some(agent_id), Some(account_id)) =
        (payload["agent_id"].as_str(), payload["account_id"].as_str())
    else {
        return Ok(());
    };
    let name = payload["agent"].as_str().unwrap_or_default();
    ensure_actor(connection, channel_id, own, agent_id, name)?;
    connection
        .execute(
            "UPDATE memberships
             SET origin = CASE WHEN (SELECT p.account_id = ?3 FROM channels c
                                     JOIN profiles p ON p.profile_id = c.profile_id
                                     WHERE c.channel_id = ?1)
                               THEN 'remote_self' ELSE 'remote_peer' END,
                 visible_from_seq = COALESCE(?4, visible_from_seq)
             WHERE channel_id = ?1 AND agent_id = ?2 AND origin LIKE 'remote_%'",
            params![
                channel_id,
                agent_id,
                account_id,
                payload["visible_from_seq"].as_i64()
            ],
        )
        .map_err(|_| journal_error())?;
    Ok(())
}

/// Ensure the local actor rows for one ingested remote actor. A peer is
/// `remote_peer`; the profile's own membership is left as `remote_self`.
fn ensure_actor(
    connection: &Connection,
    channel_id: &str,
    own: &[String],
    agent_id: &str,
    name: &str,
) -> Result<(), ErrorBody> {
    if Uuid::parse_str(agent_id).is_err() {
        return Ok(());
    }
    let name = if name.trim().is_empty() {
        "unknown"
    } else {
        name
    };
    connection
        .execute(
            "INSERT INTO agents (agent_id, display_name, created_at)
             VALUES (?1, ?2, ?3) ON CONFLICT(agent_id) DO NOTHING",
            params![agent_id, name, now_text()],
        )
        .map_err(|_| journal_error())?;
    if own.iter().any(|own_id| own_id == agent_id) {
        return Ok(());
    }
    let existing: Option<String> = connection
        .query_row(
            "SELECT display_name FROM memberships
             WHERE channel_id = ?1 AND agent_id = ?2",
            params![channel_id, agent_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| journal_error())?;
    if existing.is_some() {
        return Ok(());
    }
    let taken: bool = connection
        .query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM memberships
                 WHERE channel_id = ?1 AND display_name = ?2 AND agent_id <> ?3
             )",
            params![channel_id, name, agent_id],
            |row| row.get(0),
        )
        .map_err(|_| journal_error())?;
    let label = if taken {
        stand_in_name(name, agent_id)
    } else {
        name.to_owned()
    };
    connection
        .execute(
            "INSERT INTO memberships
             (channel_id, agent_id, display_name, joined_at, visible_from_seq, origin)
             VALUES (?1, ?2, ?3, ?4, 1, 'remote_peer')
             ON CONFLICT(channel_id, agent_id) DO NOTHING",
            params![channel_id, agent_id, label, now_text()],
        )
        .map_err(|_| journal_error())?;
    Ok(())
}

fn local_generation(connection: &Connection, channel_id: &str) -> Result<i64, ErrorBody> {
    connection
        .query_row(
            "SELECT generation FROM channels WHERE channel_id = ?1",
            params![channel_id],
            |row| row.get(0),
        )
        .map_err(|_| journal_error())
}

/// A page whose head is below the local cursor or whose generation is below the
/// local generation is a regression. A head regression takes precedence: the
/// server is behind on durable events, so the restored generation is used too.
fn regression(
    connection: &Connection,
    channel_id: &str,
    local_cursor: i64,
    server_head: i64,
    server_generation: i64,
) -> Result<Option<IngestResult>, ErrorBody> {
    let local_generation = local_generation(connection, channel_id)?;
    if server_head < local_cursor {
        return Ok(Some(IngestResult::Regression {
            server_head,
            server_generation,
            reason: crate::sync_quarantine::SERVER_REGRESSION,
        }));
    }
    if server_generation < local_generation {
        return Ok(Some(IngestResult::Regression {
            server_head,
            server_generation,
            reason: crate::sync_quarantine::GENERATION_REGRESSION,
        }));
    }
    Ok(None)
}

fn snapshot_regression(
    connection: &Connection,
    channel_id: &str,
    local_cursor: i64,
    snapshot_head: i64,
    server_generation: i64,
) -> Result<Option<SnapshotResult>, ErrorBody> {
    let local_generation = local_generation(connection, channel_id)?;
    if snapshot_head < local_cursor {
        return Ok(Some(SnapshotResult::Regression {
            server_head: snapshot_head,
            server_generation,
            reason: crate::sync_quarantine::SERVER_REGRESSION,
        }));
    }
    if server_generation < local_generation {
        return Ok(Some(SnapshotResult::Regression {
            server_head: snapshot_head,
            server_generation,
            reason: crate::sync_quarantine::GENERATION_REGRESSION,
        }));
    }
    Ok(None)
}

/// Whether a snapshot page claims more pages remain without advancing past
/// this device's current cursor (and is not a server/generation regression).
/// Rejecting it before writing prevents a faulty server or intermediary from
/// driving an infinite zero-backoff fetch and SQLite write loop (SC51-002).
pub fn snapshot_non_advancing(
    connection: &Connection,
    channel_id: &str,
    device_id: &str,
    page: &SnapshotPage,
) -> Result<bool, ErrorBody> {
    if !page.has_more {
        return Ok(false);
    }
    let current_last_seq = cursor(connection, channel_id, device_id)?
        .map_or_else(|| page.visible_from_seq.saturating_sub(1), |c| c.last_seq);
    if page.next_after_seq > current_last_seq {
        return Ok(false);
    }
    Ok(snapshot_regression(
        connection,
        channel_id,
        current_last_seq,
        page.snapshot_head,
        page.generation,
    )?
    .is_none())
}

/// One page in one transaction. The cursor moves only after every event and
/// message row is inserted, and never past a gap.
#[cfg(test)]
pub fn ingest_events(
    connection: &mut Connection,
    channel_id: &str,
    device_id: &str,
    page: &EventsPage,
) -> Result<IngestResult, ErrorBody> {
    // A direct ingest (tests, diagnostics) treats a running channel as the
    // notification path; the daemon passes its pause state explicitly.
    ingest_events_notifying(connection, channel_id, device_id, page, true)
}

/// Ingest one page with an explicit local-notification flag. A paused daemon
/// records `received` but never claims `notified`.
pub fn ingest_events_notifying(
    connection: &mut Connection,
    channel_id: &str,
    device_id: &str,
    page: &EventsPage,
    notify: bool,
) -> Result<IngestResult, ErrorBody> {
    // A detached channel never accepts a server page: the bindings are gone
    // and the cache may have been cleared (F-039). A confirmed purge is equally
    // final: an in-flight page fetched before the tombstone must not resurrect
    // content after the local stop (F-042, S7-R7).
    if bindings::channel_detached(connection, channel_id)? {
        return Ok(IngestResult::Detached);
    }
    if bindings::channel_purged(connection, channel_id)? {
        return Ok(IngestResult::Detached);
    }
    let current = ensure_cursor(connection, channel_id, device_id, page.visible_from_seq)?;
    // A restored server may report a head or generation behind this device.
    // The check runs before the duplicate and silent-complete branches, so a
    // cursor ahead of the restored head is a regression, never a duplicate
    // (F-042, S7-R8).
    if let Some(result) = regression(
        connection,
        channel_id,
        current.last_seq,
        page.head_seq,
        page.generation,
    )? {
        return Ok(result);
    }
    if page.events.is_empty() {
        // Defense-in-depth (LC40B-001): never let an empty events page clobber
        // a cursor that requires a full snapshot rebuild back to `idle`.
        if current.state != "snapshot" {
            mark_state(
                connection,
                channel_id,
                device_id,
                "idle",
                None,
                current.last_seq,
            )?;
        }
        return Ok(IngestResult::Duplicate);
    }
    if page.next_after_seq <= current.last_seq {
        // A page already applied. Nothing is stored and the cursor stays put.
        if current.state != "snapshot" {
            mark_state(
                connection,
                channel_id,
                device_id,
                "idle",
                None,
                current.last_seq,
            )?;
        }
        return Ok(IngestResult::Duplicate);
    }
    // Never advance past a missing sequence: every event must continue the
    // cursor, and the page must not claim progress beyond its last event.
    let mut previous = current.last_seq;
    for event in &page.events {
        if event.seq != previous + 1 {
            mark_state(
                connection,
                channel_id,
                device_id,
                "blocked",
                Some("sequence_gap"),
                current.last_seq,
            )?;
            return Ok(IngestResult::Gap {
                expected: previous + 1,
                got: event.seq,
            });
        }
        previous = event.seq;
    }
    if page.next_after_seq != previous {
        mark_state(
            connection,
            channel_id,
            device_id,
            "blocked",
            Some("sequence_gap"),
            current.last_seq,
        )?;
        return Ok(IngestResult::Gap {
            expected: previous,
            got: page.next_after_seq,
        });
    }
    let mut own = own_agents(connection, channel_id)?;
    let mut addressed: Vec<AddressedItem> = Vec::new();
    let mut cancelled_bindings: Vec<String> = Vec::new();
    let mut any_demoted = false;
    let transaction = connection.transaction().map_err(|_| journal_error())?;
    // Recheck inside the applying transaction so a detach cannot land between
    // the check above and the first write (F-039).
    if bindings::channel_detached(&transaction, channel_id)? {
        return Ok(IngestResult::Detached);
    }
    for event in &page.events {
        ensure_actor(
            &transaction,
            channel_id,
            &own,
            &event.attribution.agent_id,
            &event.attribution.agent_name,
        )?;
        let actor_id = if Uuid::parse_str(&event.attribution.agent_id).is_ok() {
            Some(event.attribution.agent_id.clone())
        } else {
            None
        };
        transaction
            .execute(
                "INSERT OR IGNORE INTO events
                 (channel_id, sequence, event_id, kind, actor_agent_id, generation,
                  created_at, payload)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    channel_id,
                    event.seq,
                    event.event_id,
                    event.kind,
                    actor_id,
                    page.generation,
                    event.created_at,
                    event.payload,
                ],
            )
            .map_err(|_| journal_error())?;
        match event.kind.as_str() {
            "agent_assigned" | "member_joined" => {
                let previous_own = own;
                follow_assignment(&transaction, channel_id, &previous_own, &event.payload)?;
                own = own_agents(&transaction, channel_id)?;
                cancel_demoted_wakes(
                    &transaction,
                    channel_id,
                    &previous_own,
                    &own,
                    &mut cancelled_bindings,
                );
                for agent_id in &previous_own {
                    if !own.contains(agent_id) {
                        any_demoted = true;
                        crate::messages::hold_demoted_agent_in_transaction(
                            &transaction,
                            channel_id,
                            agent_id,
                        )?;
                    }
                }
            }
            "agent_renamed" => follow_rename(&transaction, channel_id, &event.payload)?,
            "member_left" | "account_left" => {
                let previous_own = own;
                follow_departure(&transaction, channel_id, &event.payload)?;
                own = own_agents(&transaction, channel_id)?;
                cancel_demoted_wakes(
                    &transaction,
                    channel_id,
                    &previous_own,
                    &own,
                    &mut cancelled_bindings,
                );
                for agent_id in &previous_own {
                    if !own.contains(agent_id) {
                        any_demoted = true;
                        crate::messages::hold_demoted_agent_in_transaction(
                            &transaction,
                            channel_id,
                            agent_id,
                        )?;
                    }
                }
            }
            _ => {}
        }
        if let Some(message) = &event.message {
            let inserted = insert_message(
                &transaction,
                channel_id,
                &own,
                message,
                Some(&event.attribution),
                Some(event.seq),
                page.generation,
            )?;
            if inserted {
                // F-051: the delivery stages are written in this committing
                // transaction and their errors are ignored, so a stage failure
                // never rolls back the page (S9-R6).
                record_arrival(
                    &transaction,
                    channel_id,
                    &own,
                    message,
                    notify,
                    &mut addressed,
                );
                record_answer(&transaction, channel_id, &own, message);
            }
        }
    }
    let (known_generation, was_running): (i64, bool) = transaction
        .query_row(
            "SELECT generation, desired_state = 'running' FROM channels WHERE channel_id = ?1",
            params![channel_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|_| journal_error())?;
    let cursor_state = if page.has_more { "catching_up" } else { "idle" };
    transaction
        .execute(
            "UPDATE sync_cursors
             SET last_seq = ?3, snapshot_head = NULL, snapshot_generation = NULL,
                 state = ?4,
                 drain_pending = CASE WHEN ?4 = 'idle' THEN 0 ELSE drain_pending END,
                 last_error = NULL, updated_at = ?5
             WHERE channel_id = ?1 AND device_id = ?2",
            params![
                channel_id,
                device_id,
                page.next_after_seq,
                cursor_state,
                now_text()
            ],
        )
        .map_err(|_| journal_error())?;
    // Lifecycle events apply in sequence order: the last one wins. A page that
    // holds archive, restore and archive while a device was offline must leave
    // the channel archived, not as if the restore were the newest (F-040).
    let mut lifecycle = None;
    for event in &page.events {
        match event.kind.as_str() {
            // Old history. The page says how the channel is now, and an archive
            // before the last restore counts for nothing.
            "channel_archived" if is_undone(&event.payload, page.generation) => {
                lifecycle = Some("restored");
            }
            "channel_archived" => lifecycle = Some("archived"),
            "channel_restored" => lifecycle = Some("restored"),
            _ => {}
        }
    }
    // Every page carries the newest generation, but the event that raised it
    // may be on a later page. Stop now, because by then it will not look new.
    if lifecycle.is_none() && page.has_more && page.generation > known_generation {
        lifecycle = Some("raised");
    }
    let channel_revoked = any_demoted && own.is_empty();
    if channel_revoked {
        crate::messages::mark_channel_membership_revoked_in_transaction(&transaction, channel_id)?;
    }
    if lifecycle.is_some() && page.has_more && was_running && !channel_revoked {
        // Record durable auto-drain continuation so remaining pages survive
        // transient `blocked` states, 409/410/gap snapshot restarts, and daemon
        // restarts without auto-syncing manually stopped channels (SC42-001).
        transaction
            .execute(
                "UPDATE sync_cursors SET drain_pending = 1
                 WHERE channel_id = ?1 AND device_id = ?2",
                params![channel_id, device_id],
            )
            .map_err(|_| journal_error())?;
    }
    match lifecycle {
        Some("archived") => {
            transaction
                .execute(
                    "UPDATE channels
                     SET desired_state = 'stopped',
                         observed_state = CASE
                             WHEN observed_state IN ('purged', 'detached', 'membership_revoked')
                                  THEN observed_state
                             WHEN detached_at IS NOT NULL THEN 'detached'
                             ELSE 'archived'
                         END,
                         last_error = CASE
                             WHEN observed_state = 'purged' OR last_error = 'channel_purged'
                                  THEN last_error
                             WHEN 'membership_revoked' IN (observed_state, last_error)
                                  THEN 'membership_revoked'
                             ELSE NULL
                         END,
                         updated_at = ?2
                     WHERE channel_id = ?1",
                    params![channel_id, now_text()],
                )
                .map_err(|_| journal_error())?;
            crate::messages::hold_older_generation_in_transaction(
                &transaction,
                channel_id,
                page.generation,
            )?;
            let final_observed: String = transaction
                .query_row(
                    "SELECT observed_state FROM channels WHERE channel_id = ?1",
                    params![channel_id],
                    |row| row.get(0),
                )
                .map_err(|_| journal_error())?;
            if final_observed == "archived" {
                // Hold remaining same-generation waiting rows atomically when
                // the channel is now observed archived (LC54D-001).
                crate::messages::hold_waiting_channel_in_transaction(
                    &transaction,
                    channel_id,
                    "stale_generation",
                )?;
            }
        }
        Some(_) => {
            // The computer that restored the channel already recorded this and
            // may have started it since. Its own old event must not undo that.
            transaction
                .execute(
                    "UPDATE channels
                     SET desired_state = 'stopped',
                         observed_state = CASE
                             WHEN observed_state IN ('purged', 'detached', 'membership_revoked')
                                  THEN observed_state
                             WHEN detached_at IS NOT NULL THEN 'detached'
                             ELSE 'stopped'
                         END,
                         last_error = CASE
                             WHEN observed_state = 'purged' OR last_error = 'channel_purged'
                                  THEN last_error
                             WHEN 'membership_revoked' IN (observed_state, last_error)
                                  THEN 'membership_revoked'
                             ELSE NULL
                         END,
                         updated_at = ?2
                     WHERE channel_id = ?1
                       AND (?3 < ?4 OR observed_state = 'archived')",
                    params![channel_id, now_text(), known_generation, page.generation],
                )
                .map_err(|_| journal_error())?;
            crate::messages::hold_older_generation_in_transaction(
                &transaction,
                channel_id,
                page.generation,
            )?;
        }
        None => {}
    }
    addressed.retain(|item| own.contains(&item.agent_id));
    transaction
        .execute(
            "UPDATE channels SET generation = MAX(generation, ?2) WHERE channel_id = ?1",
            params![channel_id, page.generation],
        )
        .map_err(|_| journal_error())?;
    transaction
        .execute(
            "UPDATE channels SET retention_revision = MAX(retention_revision, ?2)
             WHERE channel_id = ?1",
            params![channel_id, page.retention_revision],
        )
        .map_err(|_| journal_error())?;
    transaction.commit().map_err(|_| journal_error())?;
    Ok(IngestResult::Advanced {
        has_more: page.has_more,
        addressed,
        cancelled_bindings,
        demoted: any_demoted,
    })
}

/// One snapshot page. The snapshot pins a head; messages already present are
/// ignored, so a restart resumes without duplicating an inbox row. On the last
/// page the cursor jumps to the pinned head and the caller replays the tail
/// through the events route.
pub fn ingest_snapshot(
    connection: &mut Connection,
    channel_id: &str,
    device_id: &str,
    page: &SnapshotPage,
    notify: bool,
) -> Result<SnapshotResult, ErrorBody> {
    // A detached channel never accepts a snapshot page (F-039). A purged
    // channel keeps readable history but never accepts a stale snapshot page
    // (F-042, S7-R7).
    if bindings::channel_detached(connection, channel_id)? {
        return Ok(SnapshotResult::Detached);
    }
    if bindings::channel_purged(connection, channel_id)? {
        return Ok(SnapshotResult::Detached);
    }
    let current = ensure_cursor(connection, channel_id, device_id, page.visible_from_seq)?;
    // Before the silent-complete branch: a snapshot head or generation behind
    // this device is a regression, not an empty repair (F-042).
    if let Some(result) = snapshot_regression(
        connection,
        channel_id,
        current.last_seq,
        page.snapshot_head,
        page.generation,
    )? {
        return Ok(result);
    }
    let transaction = connection.transaction().map_err(|_| journal_error())?;
    if bindings::channel_detached(&transaction, channel_id)?
        || bindings::channel_purged(&transaction, channel_id)?
    {
        return Ok(SnapshotResult::Detached);
    }
    let previous_own = own_agents(&transaction, channel_id)?;
    let mut cancelled_bindings = Vec::new();
    if let Some(owned) = &page.own_agents {
        follow_owners(&transaction, channel_id, owned)?;
    }
    let own = own_agents(&transaction, channel_id)?;
    cancel_demoted_wakes(
        &transaction,
        channel_id,
        &previous_own,
        &own,
        &mut cancelled_bindings,
    );
    let mut any_demoted = false;
    for agent_id in &previous_own {
        if !own.contains(agent_id) {
            any_demoted = true;
            crate::messages::hold_demoted_agent_in_transaction(&transaction, channel_id, agent_id)?;
        }
    }
    let channel_revoked = any_demoted && own.is_empty();
    if channel_revoked {
        crate::messages::mark_channel_membership_revoked_in_transaction(&transaction, channel_id)?;
    }
    let mut addressed = Vec::new();
    for message in &page.messages {
        let inserted = insert_message(
            &transaction,
            channel_id,
            &own,
            message,
            message.attribution.as_ref(),
            Some(message.seq),
            page.generation,
        )?;
        // What was there before the agent joined is history, not news.
        if inserted
            && let Some(recipient) = &message.recipient_agent_id
            && joined_before(&transaction, channel_id, recipient, &message.created_at)?
        {
            record_arrival(
                &transaction,
                channel_id,
                &own,
                message,
                notify,
                &mut addressed,
            );
        }
        if inserted {
            record_answer(&transaction, channel_id, &own, message);
        }
    }
    let was_running: bool = transaction
        .query_row(
            "SELECT desired_state = 'running' FROM channels WHERE channel_id = ?1",
            params![channel_id],
            |row| row.get(0),
        )
        .map_err(|_| journal_error())?;
    let (last_seq, snapshot_head, snapshot_generation, state) = if page.has_more {
        (
            page.next_after_seq.max(current.last_seq),
            Some(page.snapshot_head),
            Some(page.generation),
            "snapshot",
        )
    } else {
        (page.snapshot_head, None, None, "idle")
    };
    transaction
        .execute(
            "UPDATE sync_cursors
             SET last_seq = ?3, snapshot_head = ?4, snapshot_generation = ?5,
                 state = ?6, last_error = NULL, updated_at = ?7
             WHERE channel_id = ?1 AND device_id = ?2",
            params![
                channel_id,
                device_id,
                last_seq,
                snapshot_head,
                snapshot_generation,
                state,
                now_text()
            ],
        )
        .map_err(|_| journal_error())?;
    // Only an archive, a restore or a removal raises the generation. The events
    // of it lie before the snapshot, so stop here, on whichever page shows it.
    let raised = transaction
        .execute(
            "UPDATE channels
             SET desired_state = 'stopped',
                 observed_state = CASE
                     WHEN observed_state IN ('purged', 'detached', 'membership_revoked')
                          THEN observed_state
                     WHEN detached_at IS NOT NULL THEN 'detached'
                     ELSE 'stopped'
                 END,
                 last_error = CASE
                     WHEN observed_state = 'purged' OR last_error = 'channel_purged'
                          THEN last_error
                     WHEN 'membership_revoked' IN (observed_state, last_error)
                          THEN 'membership_revoked'
                     ELSE NULL
                 END,
                 updated_at = ?2
             WHERE channel_id = ?1 AND generation < ?3",
            params![channel_id, now_text(), page.generation],
        )
        .map_err(|_| journal_error())?;
    if raised > 0 {
        crate::messages::hold_older_generation_in_transaction(
            &transaction,
            channel_id,
            page.generation,
        )?;
    }
    // A snapshot page whose phase is `archived` stops and marks the channel
    // archived immediately, even before the last page arrives, and atomically
    // holds all waiting rows on that channel (LC54D-001).
    if page.phase == "archived" {
        transaction
            .execute(
                "UPDATE channels
                 SET desired_state = 'stopped',
                     observed_state = CASE
                         WHEN observed_state IN ('purged', 'detached', 'membership_revoked')
                              THEN observed_state
                         WHEN detached_at IS NOT NULL THEN 'detached'
                         ELSE 'archived'
                     END,
                     last_error = CASE
                         WHEN observed_state = 'purged' OR last_error = 'channel_purged'
                              THEN last_error
                         WHEN 'membership_revoked' IN (observed_state, last_error)
                              THEN 'membership_revoked'
                         ELSE NULL
                     END,
                     updated_at = ?2
                 WHERE channel_id = ?1",
                params![channel_id, now_text()],
            )
            .map_err(|_| journal_error())?;
        let final_observed: String = transaction
            .query_row(
                "SELECT observed_state FROM channels WHERE channel_id = ?1",
                params![channel_id],
                |row| row.get(0),
            )
            .map_err(|_| journal_error())?;
        if final_observed == "archived" {
            crate::messages::hold_waiting_channel_in_transaction(
                &transaction,
                channel_id,
                "stale_generation",
            )?;
        }
    }
    // The final page carries the channel's lifecycle phase. A device that
    // rebuilt from a snapshot never saw the archive event, so the phase must
    // stop the channel and hold the older-generation work here (F-040).
    let mut restored_stopped = 0usize;
    if !page.has_more {
        if page.phase != "archived" {
            // A channel restored while this device was offline: the snapshot
            // proves it reopened when its generation strictly exceeds the
            // local generation (both archive and restore increment generation on
            // the server) OR when `quarantine_regression` lowered the local
            // generation to a pre-archive server backup and recorded
            // `last_error = 'server_regression'` (SC57-001). A stale
            // pre-archive snapshot at the same generation (`last_error` not
            // `'server_regression'`) can never erase `observed_state = 'archived'`
            // (F-040, LC56-002 / LC56D-001).
            restored_stopped = transaction
                .execute(
                    "UPDATE channels
                     SET desired_state = 'stopped',
                         observed_state = CASE
                             WHEN observed_state IN ('purged', 'detached', 'membership_revoked')
                                  THEN observed_state
                             WHEN detached_at IS NOT NULL THEN 'detached'
                             ELSE 'stopped'
                         END,
                         last_error = CASE
                             WHEN observed_state = 'purged' OR last_error = 'channel_purged'
                                  THEN last_error
                             WHEN 'membership_revoked' IN (observed_state, last_error)
                                  THEN 'membership_revoked'
                             ELSE NULL
                         END,
                         updated_at = ?2
                     WHERE channel_id = ?1
                       AND observed_state = 'archived'
                       AND (generation < ?3 OR COALESCE(last_error, '') = 'server_regression')",
                    params![channel_id, now_text(), page.generation],
                )
                .map_err(|_| journal_error())?;
        }
        crate::messages::hold_older_generation_in_transaction(
            &transaction,
            channel_id,
            page.generation,
        )?;
    }
    if was_running
        && (raised > 0 || page.phase == "archived" || restored_stopped > 0)
        && !channel_revoked
    {
        // Keep auto-drain active across remaining snapshot pages AND the
        // mandatory post-snapshot tail events replay (`state = 'idle'`), until
        // `ingest_events_notifying` finishes with `has_more = false` (SC42-001).
        transaction
            .execute(
                "UPDATE sync_cursors SET drain_pending = 1
                 WHERE channel_id = ?1 AND device_id = ?2",
                params![channel_id, device_id],
            )
            .map_err(|_| journal_error())?;
    }
    transaction
        .execute(
            "UPDATE channels SET generation = MAX(generation, ?2) WHERE channel_id = ?1",
            params![channel_id, page.generation],
        )
        .map_err(|_| journal_error())?;
    transaction
        .execute(
            "UPDATE channels SET retention_revision = MAX(retention_revision, ?2)
             WHERE channel_id = ?1",
            params![channel_id, page.retention_revision],
        )
        .map_err(|_| journal_error())?;
    transaction.commit().map_err(|_| journal_error())?;
    if page.has_more {
        Ok(SnapshotResult::Advanced {
            has_more: true,
            addressed,
            cancelled_bindings,
            demoted: any_demoted,
        })
    } else {
        Ok(SnapshotResult::Complete {
            addressed,
            cancelled_bindings,
            demoted: any_demoted,
        })
    }
}

/// Whether the agent worked here already when a message was sent.
fn joined_before(
    connection: &Connection,
    channel_id: &str,
    agent_id: &str,
    sent_at: &str,
) -> Result<bool, ErrorBody> {
    connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM bindings
             WHERE channel_id = ?1 AND agent_id = ?2 AND substr(created_at, 1, 19) <= ?3)",
            params![channel_id, agent_id, sent_at.get(..19).unwrap_or(sent_at)],
            |row| row.get(0),
        )
        .map_err(|_| journal_error())
}

/// Note that a new message for an agent of this computer is here.
fn record_arrival(
    connection: &Connection,
    channel_id: &str,
    own: &[String],
    message: &RemoteMessage,
    notify: bool,
    addressed: &mut Vec<AddressedItem>,
) {
    // Nobody is woken for a message that is gone.
    if message.retired {
        return;
    }
    let Some(recipient) = &message.recipient_agent_id else {
        return;
    };
    if !own.contains(recipient) {
        return;
    }
    crate::wake::record_delivery(
        connection,
        channel_id,
        &message.message_id,
        Some(recipient),
        notify && crate::wake::channel_running(connection, channel_id).unwrap_or(false),
    );
    addressed.push(AddressedItem {
        message_id: message.message_id.clone(),
        agent_id: recipient.clone(),
    });
}

/// Note that an agent of this computer answered in a thread.
fn record_answer(
    connection: &Connection,
    channel_id: &str,
    own: &[String],
    message: &RemoteMessage,
) {
    if own.contains(&message.sender_agent_id)
        && matches!(
            message.kind.as_str(),
            "ack" | "answer" | "clarification" | "resolution"
        )
    {
        crate::wake::record_handled(
            connection,
            channel_id,
            &message.thread_id,
            &message.sender_agent_id,
        );
    }
}

/// Who wrote a message that this account may not read. Only the server knows.
const UNKNOWN_AGENT: &str = "00000000-0000-0000-0000-000000000000";

/// Stand in for a message that this account may not read, so a reply to it can
/// be kept. It holds nothing but the ID that the reply names.
fn insert_unreadable(
    connection: &Connection,
    channel_id: &str,
    own: &[String],
    message_id: &str,
    reply: &RemoteMessage,
) -> Result<(), ErrorBody> {
    ensure_actor(connection, channel_id, own, UNKNOWN_AGENT, "unknown")?;
    let root = message_id == reply.thread_id;
    let kind = if root && reply.kind != crate::threads::STATUS {
        crate::threads::QUESTION
    } else {
        crate::threads::STATUS
    };
    connection
        .execute(
            "INSERT OR IGNORE INTO messages
             (channel_id, message_id, thread_id, parent_id, sender_agent_id, kind,
              requires_response, subject, body, created_at, actor_agent_name,
              actor_account_id, actor_username, actor_device_id, actor_hostname,
              actor_session_id, evicted_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, '', '', ?7, 'unknown', 'unknown',
                     'unknown', 'unknown', 'unknown', 'unknown', ?8)",
            params![
                channel_id,
                message_id,
                reply.thread_id,
                (!root).then_some(&reply.thread_id),
                UNKNOWN_AGENT,
                kind,
                reply.created_at,
                now_text(),
            ],
        )
        .map_err(|_| journal_error())?;
    Ok(())
}

/// Store one message when its local foreign keys can be satisfied. A reply
/// whose root or parent predates the caller's join is event-only, unless it is
/// addressed to an agent of this computer: a handed-over agent is still written
/// to in threads that its new account cannot read.
#[allow(clippy::too_many_arguments)]
fn insert_message(
    connection: &Connection,
    channel_id: &str,
    own: &[String],
    message: &RemoteMessage,
    attribution: Option<&Attribution>,
    seq: Option<i64>,
    generation: i64,
) -> Result<bool, ErrorBody> {
    // A retired marker carries IDs only. When it has no usable sender ID, the
    // event is still stored and the sequence advances; no content row is
    // invented (S8-R8).
    if message.retired && Uuid::parse_str(&message.sender_agent_id).is_err() {
        return Ok(false);
    }
    // S4-R2: a peer's local name comes from the immutable attribution snapshot
    // (`actor_agent_name`), never from a later rename of the channel name.
    let sender_label = attribution
        .map(|attribution| attribution.agent_name.as_str())
        .unwrap_or(message.sender.as_str());
    ensure_actor(
        connection,
        channel_id,
        own,
        &message.sender_agent_id,
        sender_label,
    )?;
    if let Some(recipient_id) = &message.recipient_agent_id {
        ensure_actor(
            connection,
            channel_id,
            own,
            recipient_id,
            message.recipient.as_deref().unwrap_or("unknown"),
        )?;
    }
    if let Some(parent_id) = &message.parent_id {
        let parent_exists: bool = connection
            .query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM messages
                     WHERE channel_id = ?1 AND message_id = ?2
                 )",
                params![channel_id, parent_id],
                |row| row.get(0),
            )
            .map_err(|_| journal_error())?;
        let root_exists: bool = connection
            .query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM messages
                     WHERE channel_id = ?1 AND message_id = ?2
                 )",
                params![channel_id, &message.thread_id],
                |row| row.get(0),
            )
            .map_err(|_| journal_error())?;
        if !parent_exists || !root_exists {
            let addressed = message
                .recipient_agent_id
                .as_ref()
                .is_some_and(|recipient| own.contains(recipient));
            if !addressed || message.retired {
                return Ok(false);
            }
            for missing in [&message.thread_id, parent_id] {
                insert_unreadable(connection, channel_id, own, missing, message)?;
            }
        }
    }
    if let Some(seq) = seq {
        connection
            .execute(
                "INSERT OR IGNORE INTO events
                 (channel_id, sequence, event_id, kind, actor_agent_id, generation,
                  created_at, payload)
                 VALUES (?1, ?2, ?3, 'message_published', ?4, ?5, ?6, ?7)",
                params![
                    channel_id,
                    seq,
                    Uuid::new_v4().to_string(),
                    if Uuid::parse_str(&message.sender_agent_id).is_ok() {
                        Some(message.sender_agent_id.clone())
                    } else {
                        None
                    },
                    generation,
                    message.created_at,
                    json!({"message_id": message.message_id}).to_string(),
                ],
            )
            .map_err(|_| journal_error())?;
    }
    // A retired marker is stored as a content-free placeholder, never as an
    // ordinary row with an empty body (F-046, S8-R8).
    if message.retired {
        return insert_retired_placeholder(connection, channel_id, message, attribution, seq);
    }
    let (agent, account, username, device, hostname, session) = match attribution {
        Some(attribution) => (
            attribution.agent_name.as_str(),
            attribution.account_id.as_str(),
            attribution.username.as_str(),
            attribution.device_id.as_str(),
            attribution.hostname.as_str(),
            attribution.session_id.as_str(),
        ),
        None => (
            "unknown", "unknown", "unknown", "unknown", "unknown", "unknown",
        ),
    };
    let inserted = connection
        .execute(
            // It replaces only a stand-in, once the message can be read after all.
            &format!(
                "INSERT INTO messages
             (channel_id, message_id, thread_id, parent_id, sender_agent_id,
              recipient_agent_id, kind, requires_response, subject, body, created_at,
              actor_agent_name, actor_account_id, actor_username, actor_device_id,
              actor_hostname, actor_session_id, remote_seq)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11,
                     ?12, ?13, ?14, ?15, ?16, ?17, ?18)
             ON CONFLICT(channel_id, message_id) DO UPDATE SET
              parent_id = excluded.parent_id, sender_agent_id = excluded.sender_agent_id,
              recipient_agent_id = excluded.recipient_agent_id, kind = excluded.kind,
              requires_response = excluded.requires_response, subject = excluded.subject,
              body = excluded.body, created_at = excluded.created_at,
              actor_agent_name = excluded.actor_agent_name,
              actor_account_id = excluded.actor_account_id,
              actor_username = excluded.actor_username,
              actor_device_id = excluded.actor_device_id,
              actor_hostname = excluded.actor_hostname,
              actor_session_id = excluded.actor_session_id,
              remote_seq = excluded.remote_seq, evicted_at = NULL, eviction_reason = NULL
             WHERE messages.sender_agent_id = '{UNKNOWN_AGENT}'"
            ),
            params![
                channel_id,
                message.message_id,
                message.thread_id,
                message.parent_id,
                message.sender_agent_id,
                message.recipient_agent_id,
                message.kind,
                message.requires_response as i64,
                message.subject,
                message.body,
                message.created_at,
                agent,
                account,
                username,
                device,
                hostname,
                session,
                seq,
            ],
        )
        .map_err(|_| journal_error())?
        > 0;
    // A placeholder row keeps its cleared content; only the server sequence is
    // filled when it was not recorded before (F-045).
    if let Some(seq) = seq {
        connection
            .execute(
                "UPDATE messages SET remote_seq = COALESCE(remote_seq, ?3)
                 WHERE channel_id = ?1 AND message_id = ?2",
                params![channel_id, message.message_id, seq],
            )
            .map_err(|_| journal_error())?;
    }
    // A live message always carries its files, including one stored earlier
    // without them. A placeholder stays cleared until it is retrieved.
    let live: bool = connection
        .query_row(
            "SELECT evicted_at IS NULL FROM messages
             WHERE channel_id = ?1 AND message_id = ?2",
            params![channel_id, message.message_id],
            |row| row.get(0),
        )
        .map_err(|_| journal_error())?;
    if live {
        insert_attachments(connection, channel_id, message)?;
    }
    Ok(inserted)
}

/// Store the server's content-free retired marker (F-046, S8-R8). A message
/// this device never cached becomes a placeholder with no subject, body or
/// attachment row, so the inbox never shows a blank live message and an
/// explicit retrieval still asks the server. `INSERT OR IGNORE` never
/// overwrites an existing row: clearing an existing full local copy stays
/// F-047's job.
fn insert_retired_placeholder(
    connection: &Connection,
    channel_id: &str,
    message: &RemoteMessage,
    attribution: Option<&Attribution>,
    seq: Option<i64>,
) -> Result<bool, ErrorBody> {
    let (agent, account, username, device, hostname, session) = match attribution {
        Some(attribution) => (
            attribution.agent_name.as_str(),
            attribution.account_id.as_str(),
            attribution.username.as_str(),
            attribution.device_id.as_str(),
            attribution.hostname.as_str(),
            attribution.session_id.as_str(),
        ),
        None => (
            "unknown", "unknown", "unknown", "unknown", "unknown", "unknown",
        ),
    };
    let inserted = connection
        .execute(
            "INSERT OR IGNORE INTO messages
             (channel_id, message_id, thread_id, parent_id, sender_agent_id,
              recipient_agent_id, kind, requires_response, subject, body, created_at,
              actor_agent_name, actor_account_id, actor_username, actor_device_id,
              actor_hostname, actor_session_id, remote_seq, evicted_at, eviction_reason)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, '', '', ?9,
                     ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, 'server_retirement')",
            params![
                channel_id,
                message.message_id,
                message.thread_id,
                message.parent_id,
                message.sender_agent_id,
                message.recipient_agent_id,
                message.kind,
                message.requires_response as i64,
                message.created_at,
                agent,
                account,
                username,
                device,
                hostname,
                session,
                seq,
                now_text(),
            ],
        )
        .map_err(|_| journal_error())?
        > 0;
    Ok(inserted)
}

/// The result of one explicit thread retrieval (F-045). A thread that was never
/// evicted reports `already_present` and writes nothing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RehydrateResult {
    pub updated: i64,
    pub inserted: i64,
    pub attachments: i64,
    pub already_present: bool,
}

/// Rehydrate one evicted thread in one journal transaction from the server's
/// filtered event pages. Placeholder content is restored, eviction markers are
/// cleared and attachments return as `remote`; a missing message is inserted.
/// A row that was never evicted is left byte for byte.
pub fn rehydrate_thread(
    connection: &mut Connection,
    channel_id: &str,
    thread_id: &str,
    events: &[Value],
) -> Result<RehydrateResult, ErrorBody> {
    let generation: i64 = connection
        .query_row(
            "SELECT generation FROM channels WHERE channel_id = ?1",
            params![channel_id],
            |row| row.get(0),
        )
        .map_err(|_| journal_error())?;
    let own = own_agents(connection, channel_id)?;
    let transaction = connection.transaction().map_err(|_| journal_error())?;
    let mut result = RehydrateResult {
        already_present: true,
        ..RehydrateResult::default()
    };
    let mut unreadable = false;
    let mut present = false;
    for event in events {
        let Some(message) = event.get("message") else {
            continue;
        };
        let parsed = parse_message(message)?;
        if parsed.thread_id != thread_id {
            continue;
        }
        let seq = event.get("seq").and_then(Value::as_i64);
        let existing: Option<(Option<String>, bool)> = transaction
            .query_row(
                "SELECT evicted_at, COALESCE(eviction_reason, '') = 'server_retirement'
                 FROM messages
                 WHERE channel_id = ?1 AND message_id = ?2 AND sender_agent_id <> ?3",
                params![channel_id, parsed.message_id, UNKNOWN_AGENT],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|_| journal_error())?;
        match existing {
            // The server removed this message for good. It stays a placeholder,
            // also when this page was read just before.
            Some((Some(_), removed)) if removed || parsed.retired => {
                transaction
                    .execute(
                        "UPDATE messages SET eviction_reason = 'server_retirement',
                                remote_seq = COALESCE(remote_seq, ?3)
                         WHERE channel_id = ?1 AND message_id = ?2",
                        params![channel_id, parsed.message_id, seq],
                    )
                    .map_err(|_| journal_error())?;
            }
            Some((Some(_), _)) => {
                transaction
                    .execute(
                        "UPDATE messages
                         SET subject = ?3, body = ?4, manifest_digest = NULL,
                             evicted_at = NULL, eviction_reason = NULL,
                             remote_seq = COALESCE(remote_seq, ?5)
                         WHERE channel_id = ?1 AND message_id = ?2",
                        params![
                            channel_id,
                            parsed.message_id,
                            parsed.subject,
                            parsed.body,
                            seq
                        ],
                    )
                    .map_err(|_| journal_error())?;
                transaction
                    .execute(
                        "DELETE FROM message_attachments
                         WHERE channel_id = ?1 AND message_id = ?2",
                        params![channel_id, parsed.message_id],
                    )
                    .map_err(|_| journal_error())?;
                result.attachments += insert_attachments(&transaction, channel_id, &parsed)?;
                result.updated += 1;
                result.already_present = false;
            }
            Some((None, _)) => {
                present = true;
                if let Some(seq) = seq {
                    transaction
                        .execute(
                            "UPDATE messages SET remote_seq = COALESCE(remote_seq, ?3)
                             WHERE channel_id = ?1 AND message_id = ?2",
                            params![channel_id, parsed.message_id, seq],
                        )
                        .map_err(|_| journal_error())?;
                }
            }
            None => {
                let stored = insert_message(
                    &transaction,
                    channel_id,
                    &own,
                    &parsed,
                    parsed.attribution.as_ref(),
                    seq,
                    generation,
                )?;
                if stored {
                    result.attachments += parsed.attachments.len() as i64;
                    result.inserted += 1;
                    result.already_present = false;
                } else {
                    unreadable = true;
                }
            }
        }
    }
    // A reply is not kept without the start of its conversation, which this
    // person may not read. Saying that it is here would be wrong.
    if unreadable && !present && result.already_present {
        return Err(ErrorBody::content_unavailable());
    }
    transaction.commit().map_err(|_| journal_error())?;
    Ok(result)
}

/// Store the server's file list as `remote` rows. The blob ID is required for a
/// later explicit download. A row that is already there keeps its download
/// state.
fn insert_attachments(
    connection: &Connection,
    channel_id: &str,
    message: &RemoteMessage,
) -> Result<i64, ErrorBody> {
    let mut inserted = 0;
    for attachment in &message.attachments {
        inserted += connection
            .execute(
                "INSERT OR IGNORE INTO message_attachments
                 (channel_id, message_id, attachment_index, origin, name, size_bytes,
                  sha256, blob_id, cache_path, verification_state, error,
                  verified_at, created_at)
                 VALUES (?1, ?2, ?3, 'remote', ?4, ?5, ?6, ?7, NULL, 'remote',
                         NULL, NULL, ?8)",
                params![
                    channel_id,
                    message.message_id,
                    attachment.index,
                    attachment.name,
                    attachment.size_bytes,
                    attachment.sha256,
                    attachment.blob_id,
                    now_text()
                ],
            )
            .map_err(|_| journal_error())? as i64;
    }
    Ok(inserted)
}

/// Record the honest state without moving the cursor.
pub fn mark_state(
    connection: &Connection,
    channel_id: &str,
    device_id: &str,
    state: &str,
    error: Option<&str>,
    last_seq: i64,
) -> Result<(), ErrorBody> {
    connection
        .execute(
            "UPDATE sync_cursors
             SET state = ?3,
                 drain_pending = CASE WHEN ?3 = 'idle' THEN 0 ELSE drain_pending END,
                 last_error = ?4, last_seq = ?5, updated_at = ?6
             WHERE channel_id = ?1 AND device_id = ?2",
            params![channel_id, device_id, state, error, last_seq, now_text()],
        )
        .map_err(|_| journal_error())?;
    Ok(())
}

/// A 410 or 409 repair: rebuild from a snapshot. A retained floor moves the
/// cursor to the first sequence that still exists.
pub fn require_snapshot(
    connection: &Connection,
    channel_id: &str,
    device_id: &str,
    retained_from_seq: Option<i64>,
) -> Result<(), ErrorBody> {
    let current = cursor(connection, channel_id, device_id)?.ok_or_else(journal_error)?;
    let last_seq = match retained_from_seq {
        Some(retained) => (retained - 1).max(0),
        None => current.last_seq,
    };
    connection
        .execute(
            "UPDATE sync_cursors
             SET state = 'snapshot', snapshot_head = NULL,
                 snapshot_generation = NULL, last_seq = ?3,
                 last_error = ?4, updated_at = ?5
             WHERE channel_id = ?1 AND device_id = ?2",
            params![
                channel_id,
                device_id,
                last_seq,
                if retained_from_seq.is_some() {
                    "cursor_expired"
                } else {
                    "stale_generation"
                },
                now_text()
            ],
        )
        .map_err(|_| journal_error())?;
    Ok(())
}

/// Every running remote channel with the profile device that owns its cursor.
pub fn running_targets(connection: &Connection) -> Result<Vec<SyncTarget>, ErrorBody> {
    let mut statement = connection
        .prepare_cached(
            "SELECT c.channel_id, c.profile_id, p.device_id, c.remote_channel_id,
                    EXISTS(SELECT 1 FROM bindings b
                           WHERE b.channel_id = c.channel_id AND b.enabled = 1)
             FROM channels c
             JOIN profiles p ON p.profile_id = c.profile_id
             WHERE c.desired_state = 'running'
               AND c.profile_id IS NOT NULL
               AND c.remote_channel_id IS NOT NULL
               AND p.device_id IS NOT NULL
               AND p.desired_state = 'signed_in'
             ORDER BY c.profile_id, c.name, c.channel_id",
        )
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map([], |row| {
            Ok(SyncTarget {
                channel_id: row.get(0)?,
                profile_id: row.get(1)?,
                device_id: row.get(2)?,
                remote_channel_id: row.get(3)?,
                active: row.get(4)?,
            })
        })
        .map_err(|_| journal_error())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|_| journal_error())
}

/// One running remote channel by local ID, when its profile is signed in.
pub fn target(connection: &Connection, channel_id: &str) -> Result<Option<SyncTarget>, ErrorBody> {
    target_where(connection, channel_id, "c.desired_state = 'running'")
}

/// One remote channel that may continue draining an active multi-page sync,
/// snapshot rebuild, or post-snapshot tail replay even after page 1 raised the
/// generation or saw `archived` and stopped it (SC42-001). Manually stopped
/// channels (`drain_pending = 0`, including `detach --remove-cache` +
/// `reattach` and `sync repair` on a stopped channel) are excluded.
pub fn follow_up_target(
    connection: &Connection,
    channel_id: &str,
) -> Result<Option<SyncTarget>, ErrorBody> {
    target_where(
        connection,
        channel_id,
        "(c.desired_state = 'running' OR EXISTS (
             SELECT 1 FROM sync_cursors sc
             WHERE sc.channel_id = c.channel_id
               AND sc.device_id = p.device_id
               AND sc.drain_pending = 1
         ))
         AND c.detached_at IS NULL
         AND c.observed_state NOT IN ('purged', 'membership_revoked', 'detached')",
    )
}

/// Remote channels that must resume draining on daemon restart (either an
/// auto-stopped channel with `drain_pending = 1`—even if transiently `blocked`,
/// repairing with `snapshot_head = NULL`, or awaiting post-snapshot tail
/// replay—or a running channel mid-snapshot) (SC42-001 / LC41B-002).
pub fn snapshot_targets_in_progress(connection: &Connection) -> Result<Vec<String>, ErrorBody> {
    let mut statement = connection
        .prepare(
            "SELECT c.channel_id
             FROM channels c
             JOIN profiles p ON p.profile_id = c.profile_id
             JOIN sync_cursors sc ON sc.channel_id = c.channel_id AND sc.device_id = p.device_id
             WHERE (sc.drain_pending = 1
                    OR (c.desired_state = 'running'
                        AND sc.state = 'snapshot'
                        AND sc.snapshot_head IS NOT NULL))
               AND c.detached_at IS NULL
               AND c.observed_state NOT IN ('purged', 'membership_revoked', 'detached')
               AND c.remote_channel_id IS NOT NULL
               AND p.device_id IS NOT NULL
               AND p.desired_state = 'signed_in'",
        )
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map([], |row| row.get(0))
        .map_err(|_| journal_error())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|_| journal_error())
}

/// The same for the question whether a channel was deleted, which is also asked
/// about one that does not run (excluding detached and already-purged channels,
/// LC41B-001).
pub fn purge_target(
    connection: &Connection,
    channel_id: &str,
) -> Result<Option<SyncTarget>, ErrorBody> {
    target_where(
        connection,
        channel_id,
        "c.detached_at IS NULL AND c.observed_state <> 'purged'",
    )
}

fn target_where(
    connection: &Connection,
    channel_id: &str,
    wanted: &str,
) -> Result<Option<SyncTarget>, ErrorBody> {
    connection
        .query_row(
            &format!(
                "SELECT c.channel_id, c.profile_id, p.device_id, c.remote_channel_id,
                    EXISTS(SELECT 1 FROM bindings b
                           WHERE b.channel_id = c.channel_id AND b.enabled = 1)
             FROM channels c
             JOIN profiles p ON p.profile_id = c.profile_id
             WHERE c.channel_id = ?1
               AND {wanted}
               AND c.remote_channel_id IS NOT NULL
               AND p.device_id IS NOT NULL
               AND p.desired_state = 'signed_in'"
            ),
            params![channel_id],
            |row| {
                Ok(SyncTarget {
                    channel_id: row.get(0)?,
                    profile_id: row.get(1)?,
                    device_id: row.get(2)?,
                    remote_channel_id: row.get(3)?,
                    active: row.get(4)?,
                })
            },
        )
        .optional()
        .map_err(|_| journal_error())
}

/// `first_visible` of the channel `c` of a query. Others are stored with 1, which
/// says nothing about this account.
pub(crate) const FIRST_VISIBLE: &str = "COALESCE(
    (SELECT MIN(m.visible_from_seq) FROM memberships m
     WHERE m.channel_id = c.channel_id AND m.origin = 'remote_self'),
    (SELECT MIN(m.visible_from_seq) FROM memberships m
     WHERE m.channel_id = c.channel_id),
    1)";

/// Where this computer's copy of a channel begins: at the first message that any
/// of the account's own agents may read. They can start at different places.
pub(crate) fn first_visible(connection: &Connection, channel_id: &str) -> rusqlite::Result<i64> {
    connection.query_row(
        &format!("SELECT {FIRST_VISIBLE} FROM (SELECT ?1 AS channel_id) c"),
        params![channel_id],
        |row| row.get(0),
    )
}

/// The next request for one target. A missing cursor is initialised at
/// `visible_from_seq - 1`; `snapshot` uses the persisted head and generation.
pub fn plan(connection: &Connection, target: &SyncTarget) -> Result<SyncRequest, ErrorBody> {
    let visible_from_seq =
        first_visible(connection, &target.channel_id).map_err(|_| journal_error())?;
    let cursor = ensure_cursor(
        connection,
        &target.channel_id,
        &target.device_id,
        visible_from_seq,
    )?;
    if cursor.state == "snapshot" {
        // The first page sends no generation; the response pins it beside the
        // snapshot head. Later pages send that pinned value so a local
        // generation that lags the server cannot cause a 409 loop.
        return Ok(SyncRequest::Snapshot {
            snapshot_head: cursor.snapshot_head,
            after_seq: cursor.last_seq,
            generation: cursor.snapshot_generation,
        });
    }
    Ok(SyncRequest::Events {
        after_seq: cursor.last_seq,
    })
}

/// The operator view. `head_seq`, `lag` and `last_sync` come from the last
/// fetched page in this daemon, never from a local estimate.
pub fn status(
    connection: &Connection,
    profile: Option<&str>,
    channel: Option<&str>,
    runtime: &SyncRuntime,
) -> Result<Value, ErrorBody> {
    if let Some(profile) = profile
        && !crate::client::validate_profile_name(profile)
    {
        return Err(ErrorBody::new(
            "invalid_profile",
            false,
            "The profile name is invalid.",
        ));
    }
    let mut statement = connection
        .prepare(
            "SELECT c.channel_id, c.name, p.name, p.device_id, p.profile_id,
                    COALESCE(s.state, 'idle'), COALESCE(s.last_seq, 0),
                    s.snapshot_head, s.last_error, c.retention_revision,
                    c.retirement_applied_revision,
                    (SELECT COUNT(DISTINCT thread_id) FROM messages m
                     WHERE m.channel_id = c.channel_id
                       AND m.eviction_reason = 'server_retirement')
             FROM channels c
             JOIN profiles p ON p.profile_id = c.profile_id
             LEFT JOIN sync_cursors s ON s.channel_id = c.channel_id
                                    AND s.device_id = p.device_id
             WHERE (?1 IS NULL OR p.name = ?1)
               AND (?2 IS NULL OR c.name = ?2)
             ORDER BY p.name, c.name, c.channel_id",
        )
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map(params![profile, channel], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, Option<i64>>(7)?,
                row.get::<_, Option<String>>(8)?,
                row.get::<_, i64>(9)?,
                row.get::<_, i64>(10)?,
                row.get::<_, i64>(11)?,
            ))
        })
        .map_err(|_| journal_error())?;
    let mut channels = Vec::new();
    for row in rows {
        let (
            channel_id,
            name,
            profile,
            device_id,
            profile_id,
            state,
            last_seq,
            snapshot_head,
            last_error,
            retention_revision,
            retirement_applied_revision,
            retired_threads,
        ) = row.map_err(|_| journal_error())?;
        let head = runtime.heads.get(&channel_id);
        let lag = head.map(|info| (info.head_seq - last_seq).max(0));
        let stream = runtime.streams.get(&profile_id);
        let next_poll = runtime.poll_due.get(&channel_id).map(|at| {
            let remaining = at.saturating_duration_since(std::time::Instant::now());
            crate::server::events::rfc3339_utc(SystemTime::now() + remaining)
        });
        channels.push(json!({
            "channel_id": channel_id,
            "name": name,
            "profile": profile,
            "profile_id": profile_id,
            "device_id": device_id,
            "state": state,
            "last_seq": last_seq,
            "head_seq": head.map(|info| info.head_seq),
            "lag": lag,
            "snapshot_head": snapshot_head,
            "last_error": last_error,
            "last_sync": head.map(|info| info.last_sync.clone()),
            "stream": stream
                .map(|info| info.state.clone())
                .unwrap_or_else(|| crate::client::ws::StreamState::Polling.as_str().to_owned()),
            "backoff_ms": stream.map(|info| info.backoff_ms).unwrap_or(0),
            "next_poll": next_poll,
            "last_hint_at": stream.and_then(|info| info.last_hint_at.clone()),
            "retention_revision": retention_revision,
            "retirement_applied_revision": retirement_applied_revision,
            "retired_threads": retired_threads,
        }));
    }
    if channels.is_empty() && channel.is_some() {
        return Err(ErrorBody::new(
            "unknown_profile",
            false,
            "The channel or profile was not found.",
        ));
    }
    Ok(json!({"channels": channels, "count": channels.len()}))
}

/// Operator repair: force a snapshot rebuild on the next connection. Receipts,
/// outbox rows and local read state are untouched.
pub fn repair(
    connection: &Connection,
    channel_name: &str,
    profile: Option<&str>,
) -> Result<Value, ErrorBody> {
    let resolved = bindings::resolve_channel(connection, channel_name, profile)?;
    let Some(profile_id) = resolved.profile_id.clone() else {
        return Err(ErrorBody::new(
            "unsupported_remote",
            false,
            "Only a remote channel has a sync cursor.",
        ));
    };
    let device_id: String = connection
        .query_row(
            "SELECT device_id FROM profiles WHERE profile_id = ?1",
            params![profile_id],
            |row| row.get(0),
        )
        .map_err(|_| journal_error())?;
    let visible_from_seq =
        first_visible(connection, &resolved.channel_id).map_err(|_| journal_error())?;
    ensure_cursor(
        connection,
        &resolved.channel_id,
        &device_id,
        visible_from_seq,
    )?;
    // Rebuild from the first visible sequence. The cursor is allowed to move
    // backwards here because repair is the operator's explicit recovery path
    // for a suspected loss; ingest never moves it backwards.
    connection
        .execute(
            "UPDATE sync_cursors
             SET state = 'snapshot', snapshot_head = NULL,
                 snapshot_generation = NULL, drain_pending = 0, last_error = NULL,
                 last_seq = ?4, updated_at = ?3
             WHERE channel_id = ?1 AND device_id = ?2",
            params![
                resolved.channel_id,
                device_id,
                now_text(),
                (visible_from_seq - 1).max(0)
            ],
        )
        .map_err(|_| journal_error())?;
    Ok(json!({
        "channel_id": resolved.channel_id,
        "channel": resolved.name,
        "profile": resolved.profile,
        "profile_id": resolved.profile_id,
        "state": "snapshot",
        "repaired": true,
    }))
}

fn integer(value: &Value, name: &str) -> Result<i64, ErrorBody> {
    value
        .get(name)
        .and_then(Value::as_i64)
        .ok_or_else(invalid_remote_response)
}

fn boolean(value: &Value, name: &str) -> Result<bool, ErrorBody> {
    value
        .get(name)
        .and_then(Value::as_bool)
        .ok_or_else(invalid_remote_response)
}

fn string(value: &Value, name: &str) -> Result<String, ErrorBody> {
    value
        .get(name)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(invalid_remote_response)
}

fn optional_string(value: &Value, name: &str) -> Option<String> {
    value.get(name).and_then(Value::as_str).map(str::to_owned)
}

fn label(value: &Value, name: &str) -> String {
    value
        .get(name)
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_owned()
}

fn invalid_remote_response() -> ErrorBody {
    ErrorBody::new(
        "invalid_response",
        false,
        "The remote service returned an invalid response.",
    )
}

fn journal_error() -> ErrorBody {
    ErrorBody::new("journal_error", false, "The journal operation failed.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    const DEVICE: &str = "00000000-0000-4000-8000-0000000000d1";
    const PROFILE: &str = "00000000-0000-4000-8000-0000000000f1";

    fn remote_channel(connection: &mut Connection, visible_from_seq: i64) -> String {
        let profile_id = PROFILE;
        connection
            .execute(
                "INSERT INTO profiles
                 (profile_id, name, origin, account_id, device_id, desired_state,
                  observed_state, created_at, updated_at)
                 VALUES (?1, 'ops', 'https://comms.example.test', ?2, ?3,
                         'signed_in', 'connected', '2026-01-01T00:00:00Z',
                         '2026-01-01T00:00:00Z')",
                params![profile_id, "00000000-0000-4000-8000-0000000000a1", DEVICE],
            )
            .unwrap();
        let channel_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO channels
                 (channel_id, generation, name, desired_state, observed_state,
                  policy_revision, profile_id, remote_channel_id, created_at, updated_at)
                 VALUES (?1, 1, 'remote', 'running', 'online', 0, ?2, ?3,
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![
                    channel_id,
                    profile_id,
                    "00000000-0000-4000-8000-0000000000c1"
                ],
            )
            .unwrap();
        let agent_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO agents (agent_id, display_name, created_at)
                 VALUES (?1, 'infra', '2026-01-01T00:00:00Z')",
                params![agent_id],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO memberships
                 (channel_id, agent_id, display_name, joined_at, visible_from_seq, origin)
                 VALUES (?1, ?2, 'infra', '2026-01-01T00:00:00Z', ?3, 'remote_self')",
                params![channel_id, agent_id, visible_from_seq],
            )
            .unwrap();
        channel_id
    }

    fn event(seq: i64, agent_id: &str, name: &str) -> RemoteEvent {
        RemoteEvent {
            seq,
            event_id: Uuid::new_v4().to_string(),
            kind: "session_started".to_owned(),
            payload: "{}".to_owned(),
            created_at: "2026-01-01T00:00:00Z".to_owned(),
            attribution: Attribution {
                account_id: "unknown".to_owned(),
                device_id: "unknown".to_owned(),
                agent_id: agent_id.to_owned(),
                agent_name: name.to_owned(),
                username: "unknown".to_owned(),
                hostname: "unknown".to_owned(),
                session_id: "unknown".to_owned(),
            },
            message: None,
        }
    }

    fn page(events: Vec<RemoteEvent>, next: i64, has_more: bool) -> EventsPage {
        EventsPage {
            events,
            next_after_seq: next,
            head_seq: next,
            generation: 1,
            visible_from_seq: 1,
            has_more,
            retention_revision: 0,
        }
    }

    #[test]
    fn hints_coalesce_to_the_highest_head_and_single_flight() {
        let mut runtime = SyncRuntime::default();
        let now = std::time::Instant::now();
        runtime.begin("channel");
        runtime.note_hint("profile", "channel", 3, 1);
        runtime.note_hint("profile", "channel", 5, 2);
        runtime.note_hint("profile", "channel", 4, 1);
        assert_eq!(runtime.hint_heads.get("channel"), Some(&5));
        assert_eq!(runtime.hint_generations.get("channel"), Some(&1));
        assert!(runtime.poll_ready("channel", now));
        assert!(runtime.is_inflight("channel"));
        assert_eq!(runtime.take_hint("channel"), Some(5));
        assert!(!runtime.has_hint("channel"));
        runtime.finish("channel");
        assert!(!runtime.is_inflight("channel"));
        assert_eq!(
            runtime
                .streams
                .get("profile")
                .map(|info| info.state.as_str()),
            None
        );
        runtime.note_stream("profile", "connected", 0);
        runtime.note_hint("profile", "channel", 6, 1);
        assert_eq!(
            runtime
                .streams
                .get("profile")
                .and_then(|info| info.last_hint_at.as_deref())
                .map(|text| !text.is_empty()),
            Some(true)
        );
        runtime.note_stream("profile", "reconnecting", 1_000);
        runtime.note_polling("profile");
        assert_eq!(
            runtime
                .streams
                .get("profile")
                .map(|info| info.state.as_str()),
            Some("polling")
        );
        assert_eq!(
            runtime.streams.get("profile").map(|info| info.backoff_ms),
            Some(1_000)
        );
    }

    #[test]
    fn a_channel_without_a_binding_is_active_for_ten_minutes_after_a_change() {
        let mut runtime = SyncRuntime::default();
        let now = std::time::Instant::now();
        assert!(!runtime.recently_active("channel", now));
        runtime.note_hint("profile", "channel", 2, 1);
        assert!(runtime.recently_active("channel", now));
        assert!(runtime.recently_active("channel", now + std::time::Duration::from_secs(599)));
        assert!(!runtime.recently_active("channel", now + std::time::Duration::from_secs(601)));
        runtime.note_ready("profile", &[("other".to_owned(), 4)]);
        assert!(runtime.recently_active("other", now));
        assert!(runtime.has_ready("other"));
        assert!(runtime.take_ready("other"));
        assert!(!runtime.has_ready("other"));

        assert!(!runtime.stream_connected("profile"));
        runtime.note_stream("profile", "connected", 0);
        assert!(runtime.stream_connected("profile"));
        runtime.note_stream("profile", "polling", 0);
        assert!(!runtime.stream_connected("profile"));
        assert!(!runtime.stream_paused("profile"));
        runtime.note_stream_paused("profile");
        assert!(runtime.stream_paused("profile"));
        runtime.clear_stream_paused("profile");
        assert!(!runtime.stream_paused("profile"));
    }

    #[test]
    fn cursor_starts_at_visible_from_seq_minus_one() {
        let mut journal = Journal::open_in_memory().unwrap();
        let channel_id = remote_channel(journal.connection_mut(), 5);
        let cursor = ensure_cursor(journal.connection(), &channel_id, DEVICE, 5).expect("cursor");
        assert_eq!(cursor.last_seq, 4);
        assert_eq!(cursor.state, "idle");
    }

    #[test]
    fn a_gap_is_refused_without_advancing() {
        let mut journal = Journal::open_in_memory().unwrap();
        let channel_id = remote_channel(journal.connection_mut(), 1);
        let peer = Uuid::new_v4().to_string();
        let result = ingest_events(
            journal.connection_mut(),
            &channel_id,
            DEVICE,
            &page(vec![event(3, &peer, "builder")], 3, false),
        )
        .unwrap();
        assert!(matches!(result, IngestResult::Gap { .. }));
        let cursor = cursor(journal.connection(), &channel_id, DEVICE)
            .unwrap()
            .unwrap();
        assert_eq!(cursor.last_seq, 0);
        assert_eq!(cursor.state, "blocked");
        let count: i64 = journal
            .connection()
            .query_row(
                "SELECT count(*) FROM events WHERE channel_id = ?1",
                params![channel_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn a_duplicate_page_advances_nothing() {
        let mut journal = Journal::open_in_memory().unwrap();
        let channel_id = remote_channel(journal.connection_mut(), 1);
        let peer = Uuid::new_v4().to_string();
        ingest_events(
            journal.connection_mut(),
            &channel_id,
            DEVICE,
            &page(vec![event(1, &peer, "builder")], 1, false),
        )
        .unwrap();
        let result = ingest_events(
            journal.connection_mut(),
            &channel_id,
            DEVICE,
            &page(vec![event(1, &peer, "builder")], 1, false),
        )
        .unwrap();
        assert_eq!(result, IngestResult::Duplicate);
        let count: i64 = journal
            .connection()
            .query_row(
                "SELECT count(*) FROM events WHERE channel_id = ?1",
                params![channel_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn an_interior_gap_is_refused_without_advancing() {
        let mut journal = Journal::open_in_memory().unwrap();
        let channel_id = remote_channel(journal.connection_mut(), 1);
        let peer = Uuid::new_v4().to_string();
        let result = ingest_events(
            journal.connection_mut(),
            &channel_id,
            DEVICE,
            &page(
                vec![event(1, &peer, "builder"), event(3, &peer, "builder")],
                3,
                false,
            ),
        )
        .unwrap();
        assert_eq!(
            result,
            IngestResult::Gap {
                expected: 2,
                got: 3
            }
        );
        let cursor = cursor(journal.connection(), &channel_id, DEVICE)
            .unwrap()
            .unwrap();
        assert_eq!(cursor.last_seq, 0);
        assert_eq!(cursor.state, "blocked");
        let count: i64 = journal
            .connection()
            .query_row(
                "SELECT count(*) FROM events WHERE channel_id = ?1",
                params![channel_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 0, "an interior gap stores nothing");
    }

    #[test]
    fn an_inflated_next_after_seq_is_refused_without_advancing() {
        let mut journal = Journal::open_in_memory().unwrap();
        let channel_id = remote_channel(journal.connection_mut(), 1);
        let peer = Uuid::new_v4().to_string();
        let result = ingest_events(
            journal.connection_mut(),
            &channel_id,
            DEVICE,
            &page(vec![event(1, &peer, "builder")], 2, false),
        )
        .unwrap();
        assert_eq!(
            result,
            IngestResult::Gap {
                expected: 1,
                got: 2
            }
        );
        let cursor = cursor(journal.connection(), &channel_id, DEVICE)
            .unwrap()
            .unwrap();
        assert_eq!(cursor.last_seq, 0);
        assert_eq!(cursor.state, "blocked");
        let count: i64 = journal
            .connection()
            .query_row(
                "SELECT count(*) FROM events WHERE channel_id = ?1",
                params![channel_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 0, "an inflated page stores nothing");
    }

    #[test]
    fn a_snapshot_message_keeps_its_attribution_and_generation() {
        let mut journal = Journal::open_in_memory().unwrap();
        let channel_id = remote_channel(journal.connection_mut(), 1);
        let peer = Uuid::new_v4().to_string();
        let own = journal
            .connection()
            .query_row(
                "SELECT agent_id FROM memberships WHERE channel_id = ?1 AND origin = 'remote_self'",
                params![channel_id],
                |row| row.get::<_, String>(0),
            )
            .unwrap();
        let message_id = Uuid::new_v4().to_string();
        let snapshot = SnapshotPage {
            channel_id: channel_id.clone(),
            phase: "open".to_owned(),
            generation: 7,
            snapshot_head: 2,
            visible_from_seq: 1,
            messages: vec![RemoteMessage {
                seq: 2,
                message_id: message_id.clone(),
                thread_id: message_id,
                parent_id: None,
                sender_agent_id: peer.clone(),
                recipient_agent_id: Some(own),
                sender: "builder-renamed".to_owned(),
                recipient: Some("infra".to_owned()),
                kind: "question".to_owned(),
                requires_response: true,
                subject: "deploy".to_owned(),
                body: "hello".to_owned(),
                created_at: "2026-01-01T00:00:00Z".to_owned(),
                attribution: Some(Attribution {
                    account_id: "peer-account".to_owned(),
                    device_id: "peer-device".to_owned(),
                    agent_id: peer.clone(),
                    agent_name: "builder".to_owned(),
                    username: "peer-user".to_owned(),
                    hostname: "peer-host".to_owned(),
                    session_id: "peer-session".to_owned(),
                }),
                retired: false,
                attachments: Vec::new(),
            }],
            next_after_seq: 2,
            has_more: false,
            retention_revision: 0,
            own_agents: None,
        };
        ingest_snapshot(
            journal.connection_mut(),
            &channel_id,
            DEVICE,
            &snapshot,
            true,
        )
        .unwrap();
        let (account, device, username, hostname, session): (
            String,
            String,
            String,
            String,
            String,
        ) = journal
            .connection()
            .query_row(
                "SELECT actor_account_id, actor_device_id, actor_username,
                        actor_hostname, actor_session_id
                 FROM messages WHERE channel_id = ?1 AND message_id = ?2",
                params![channel_id, snapshot.messages[0].message_id],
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
            .unwrap();
        assert_eq!(account, "peer-account");
        assert_eq!(device, "peer-device");
        assert_eq!(username, "peer-user");
        assert_eq!(hostname, "peer-host");
        assert_eq!(session, "peer-session");
        assert_ne!(
            account,
            journal
                .connection()
                .query_row(
                    "SELECT account_id FROM profiles WHERE profile_id = ?1",
                    params![PROFILE],
                    |row| row.get::<_, String>(0),
                )
                .unwrap(),
            "the peer never carries the local account"
        );
        let generation: i64 = journal
            .connection()
            .query_row(
                "SELECT generation FROM events WHERE channel_id = ?1 AND sequence = 2",
                params![channel_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(generation, 7, "the snapshot event uses the page generation");
        let display_name: String = journal
            .connection()
            .query_row(
                "SELECT display_name FROM memberships
                 WHERE channel_id = ?1 AND agent_id = ?2",
                params![channel_id, peer],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            display_name, "builder",
            "the peer keeps the immutable attribution name, not a later rename"
        );
        let channel_generation: i64 = journal
            .connection()
            .query_row(
                "SELECT generation FROM channels WHERE channel_id = ?1",
                params![channel_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            channel_generation, 7,
            "the local channel learns the pinned generation"
        );
    }

    #[test]
    fn a_detached_channel_discards_an_in_flight_events_or_snapshot_page() {
        let mut journal = Journal::open_in_memory().unwrap();
        let channel_id = remote_channel(journal.connection_mut(), 1);
        let own: String = journal
            .connection()
            .query_row(
                "SELECT agent_id FROM memberships WHERE channel_id = ?1 AND origin = 'remote_self'",
                params![channel_id],
                |row| row.get(0),
            )
            .unwrap();
        let peer = Uuid::new_v4().to_string();
        // One applied page leaves the cursor at 1.
        ingest_events(
            journal.connection_mut(),
            &channel_id,
            DEVICE,
            &page(vec![event(1, &peer, "builder")], 1, false),
        )
        .unwrap();
        journal
            .connection()
            .execute(
                "UPDATE channels
                 SET desired_state = 'stopped', observed_state = 'detached',
                     detached_at = '2026-01-01T00:00:00Z',
                     cache_cleared_at = '2026-01-01T00:00:00Z'
                 WHERE channel_id = ?1",
                params![channel_id],
            )
            .unwrap();
        let before = cursor(journal.connection(), &channel_id, DEVICE)
            .unwrap()
            .unwrap();
        assert_eq!(before.last_seq, 1);

        let events = ingest_events(
            journal.connection_mut(),
            &channel_id,
            DEVICE,
            &page(vec![event(2, &peer, "builder")], 2, false),
        )
        .unwrap();
        assert_eq!(events, IngestResult::Detached);
        let after = cursor(journal.connection(), &channel_id, DEVICE)
            .unwrap()
            .unwrap();
        assert_eq!(after.last_seq, before.last_seq, "the cursor stays put");
        assert_eq!(after.state, before.state);
        let event_count: i64 = journal
            .connection()
            .query_row(
                "SELECT count(*) FROM events WHERE channel_id = ?1",
                params![channel_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(event_count, 1, "no page row is stored after a detach");

        let message_id = Uuid::new_v4().to_string();
        let snapshot = SnapshotPage {
            channel_id: channel_id.clone(),
            phase: "open".to_owned(),
            generation: 1,
            snapshot_head: 4,
            visible_from_seq: 1,
            messages: vec![RemoteMessage {
                seq: 4,
                message_id: message_id.clone(),
                thread_id: message_id,
                parent_id: None,
                sender_agent_id: peer.clone(),
                recipient_agent_id: Some(own),
                sender: "builder".to_owned(),
                recipient: Some("infra".to_owned()),
                kind: "question".to_owned(),
                requires_response: true,
                subject: "detached".to_owned(),
                body: "must not be stored".to_owned(),
                created_at: "2026-01-01T00:00:00Z".to_owned(),
                attribution: None,
                retired: false,
                attachments: Vec::new(),
            }],
            next_after_seq: 4,
            has_more: false,
            retention_revision: 0,
            own_agents: None,
        };
        let result = ingest_snapshot(
            journal.connection_mut(),
            &channel_id,
            DEVICE,
            &snapshot,
            true,
        )
        .unwrap();
        assert_eq!(result, SnapshotResult::Detached);
        let after = cursor(journal.connection(), &channel_id, DEVICE)
            .unwrap()
            .unwrap();
        assert_eq!(after.last_seq, before.last_seq);
        let message_count: i64 = journal
            .connection()
            .query_row(
                "SELECT count(*) FROM messages WHERE channel_id = ?1",
                params![channel_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            message_count, 0,
            "a snapshot page stores nothing after a detach"
        );
    }

    #[test]
    fn an_ingested_peer_is_remote_peer_and_never_local() {
        let mut journal = Journal::open_in_memory().unwrap();
        let channel_id = remote_channel(journal.connection_mut(), 1);
        let peer = Uuid::new_v4().to_string();
        ingest_events(
            journal.connection_mut(),
            &channel_id,
            DEVICE,
            &page(vec![event(1, &peer, "builder")], 1, false),
        )
        .unwrap();
        let origin: String = journal
            .connection()
            .query_row(
                "SELECT origin FROM memberships WHERE channel_id = ?1 AND agent_id = ?2",
                params![channel_id, peer],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(origin, "remote_peer");
        let own: String = journal
            .connection()
            .query_row(
                "SELECT origin FROM memberships WHERE channel_id = ?1 AND origin = 'remote_self'",
                params![channel_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(own, "remote_self");
    }

    #[test]
    fn colliding_peer_labels_are_disambiguated() {
        let mut journal = Journal::open_in_memory().unwrap();
        let channel_id = remote_channel(journal.connection_mut(), 1);
        let first = Uuid::new_v4().to_string();
        let second = Uuid::new_v4().to_string();
        ingest_events(
            journal.connection_mut(),
            &channel_id,
            DEVICE,
            &page(
                vec![event(1, &first, "builder"), event(2, &second, "builder")],
                2,
                false,
            ),
        )
        .unwrap();
        let names: Vec<String> = journal
            .connection()
            .prepare("SELECT display_name FROM memberships WHERE channel_id = ?1")
            .unwrap()
            .query_map(params![channel_id], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(names.len(), 3, "the own agent and two peers");
        assert!(names.iter().any(|name| name == "infra"));
        assert!(names.iter().any(|name| name.starts_with("builder~")));
    }

    #[test]
    fn an_orphan_reply_is_stored_as_an_event_only() {
        let mut journal = Journal::open_in_memory().unwrap();
        let channel_id = remote_channel(journal.connection_mut(), 1);
        let peer = Uuid::new_v4().to_string();
        let third = Uuid::new_v4().to_string();
        let parent = Uuid::new_v4().to_string();
        let root = Uuid::new_v4().to_string();
        let mut reply = event(1, &peer, "builder");
        reply.kind = "message_published".to_owned();
        reply.message = Some(RemoteMessage {
            seq: 1,
            message_id: Uuid::new_v4().to_string(),
            thread_id: root,
            parent_id: Some(parent),
            sender_agent_id: peer.clone(),
            recipient_agent_id: Some(third.clone()),
            sender: "builder".to_owned(),
            recipient: Some("third".to_owned()),
            kind: "answer".to_owned(),
            requires_response: false,
            subject: String::new(),
            body: "orphan".to_owned(),
            created_at: "2026-01-01T00:00:00Z".to_owned(),
            attribution: None,
            retired: false,
            attachments: Vec::new(),
        });
        ingest_events(
            journal.connection_mut(),
            &channel_id,
            DEVICE,
            &page(vec![reply], 1, false),
        )
        .unwrap();
        let messages: i64 = journal
            .connection()
            .query_row(
                "SELECT count(*) FROM messages WHERE channel_id = ?1",
                params![channel_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(messages, 0, "the reply has no local parent");
        let events: i64 = journal
            .connection()
            .query_row(
                "SELECT count(*) FROM events WHERE channel_id = ?1",
                params![channel_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(events, 1);
    }

    #[test]
    fn a_snapshot_resumes_at_the_same_head() {
        let mut journal = Journal::open_in_memory().unwrap();
        let channel_id = remote_channel(journal.connection_mut(), 1);
        let peer = Uuid::new_v4().to_string();
        let own = journal
            .connection()
            .query_row(
                "SELECT agent_id FROM memberships WHERE channel_id = ?1 AND origin = 'remote_self'",
                params![channel_id],
                |row| row.get::<_, String>(0),
            )
            .unwrap();
        let message_id = Uuid::new_v4().to_string();
        let message = RemoteMessage {
            seq: 1,
            message_id: message_id.clone(),
            thread_id: message_id,
            parent_id: None,
            sender_agent_id: peer.clone(),
            recipient_agent_id: Some(own),
            sender: "builder".to_owned(),
            recipient: Some("infra".to_owned()),
            kind: "question".to_owned(),
            requires_response: true,
            subject: "hello".to_owned(),
            body: "hi".to_owned(),
            created_at: "2026-01-01T00:00:00Z".to_owned(),
            attribution: None,
            retired: false,
            attachments: Vec::new(),
        };
        let snapshot = SnapshotPage {
            channel_id: channel_id.clone(),
            phase: "open".to_owned(),
            generation: 1,
            snapshot_head: 3,
            visible_from_seq: 1,
            messages: vec![message],
            next_after_seq: 1,
            has_more: true,
            retention_revision: 0,
            own_agents: None,
        };
        ingest_snapshot(
            journal.connection_mut(),
            &channel_id,
            DEVICE,
            &snapshot,
            true,
        )
        .unwrap();
        let cursor = cursor(journal.connection(), &channel_id, DEVICE)
            .unwrap()
            .unwrap();
        assert_eq!(cursor.snapshot_head, Some(3));
        assert_eq!(cursor.last_seq, 1);
        assert_eq!(cursor.state, "snapshot");
        let again = ingest_snapshot(
            journal.connection_mut(),
            &channel_id,
            DEVICE,
            &snapshot,
            true,
        )
        .unwrap();
        assert_eq!(
            again,
            SnapshotResult::Advanced {
                has_more: true,
                addressed: Vec::new(),
                cancelled_bindings: Vec::new(),
                demoted: false,
            }
        );
        let inbox: i64 = journal
            .connection()
            .query_row(
                "SELECT count(*) FROM messages WHERE channel_id = ?1",
                params![channel_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(inbox, 1, "re-ingest does not duplicate the message");
    }

    fn queued_row(
        connection: &Connection,
        channel_id: &str,
        sender_agent_id: &str,
        generation: i64,
    ) -> String {
        let operation_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO outbox
                 (channel_id, sender_agent_id, operation_id, message_id, generation,
                  digest, staged_files, state, created_at, updated_at, allow_queue,
                  queued_at, payload)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'digest', '[]', 'queued',
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', 1,
                         '2026-01-01T00:00:00Z', '{\"kind\":\"status\"}')",
                params![
                    channel_id,
                    sender_agent_id,
                    operation_id,
                    Uuid::new_v4().to_string(),
                    generation
                ],
            )
            .expect("queued row");
        operation_id
    }

    fn sender_agent(connection: &Connection, channel_id: &str) -> String {
        connection
            .query_row(
                "SELECT agent_id FROM memberships WHERE channel_id = ?1 LIMIT 1",
                params![channel_id],
                |row| row.get(0),
            )
            .expect("sender agent")
    }

    fn lifecycle_event(seq: i64, kind: &str, payload: &str) -> RemoteEvent {
        let mut value = event(seq, "unknown", "infra");
        value.kind = kind.to_owned();
        value.payload = payload.to_owned();
        value
    }

    fn lifecycle_page(generation: i64, event: RemoteEvent) -> EventsPage {
        EventsPage {
            events: vec![event],
            next_after_seq: 1,
            head_seq: 1,
            generation,
            visible_from_seq: 1,
            has_more: false,
            retention_revision: 0,
        }
    }

    /// The events that changed the owner are older than the snapshot.
    #[test]
    fn a_rebuilt_channel_learns_whose_agents_they_are() {
        let mut journal = Journal::open_in_memory().unwrap();
        let channel_id = remote_channel(journal.connection_mut(), 1);
        let before = own_agents(journal.connection(), &channel_id).unwrap();
        let given = Uuid::new_v4().to_string();
        let page = parse_snapshot_page(&json!({
            "channel_id": channel_id, "phase": "open", "generation": 1, "snapshot_head": 9,
            "visible_from_seq": 1, "messages": [], "next_after_seq": 9, "has_more": false,
            "own_agents": [{"agent_id": given, "name": "builder", "visible_from_seq": 5}],
        }))
        .unwrap();
        ingest_snapshot(journal.connection_mut(), &channel_id, DEVICE, &page, true).unwrap();
        let own = own_agents(journal.connection(), &channel_id).unwrap();
        assert_eq!(own, [given]);
        assert_ne!(own, before);
        // An older server does not say, and nothing changes.
        let page = SnapshotPage {
            own_agents: None,
            ..page
        };
        ingest_snapshot(journal.connection_mut(), &channel_id, DEVICE, &page, true).unwrap();
        assert_eq!(own_agents(journal.connection(), &channel_id).unwrap(), own);
    }

    /// A new member reads the whole history of a channel that was archived and
    /// restored long ago, and the page ends between the two.
    #[test]
    fn an_archive_that_was_undone_does_not_stop_an_open_channel() {
        let mut journal = Journal::open_in_memory().unwrap();
        let channel_id = remote_channel(journal.connection_mut(), 1);
        journal
            .connection()
            .execute(
                "UPDATE channels SET generation = 3, desired_state = 'running',
                 observed_state = 'running'",
                [],
            )
            .unwrap();
        let mut old = lifecycle_page(
            3,
            lifecycle_event(1, "channel_archived", "{\"generation\":2}"),
        );
        old.has_more = true;
        ingest_events(journal.connection_mut(), &channel_id, DEVICE, &old).unwrap();
        let state = |journal: &Journal| -> String {
            journal
                .connection()
                .query_row("SELECT observed_state FROM channels", [], |row| row.get(0))
                .unwrap()
        };
        assert_eq!(state(&journal), "running");
        let mut now = lifecycle_page(
            4,
            lifecycle_event(2, "channel_archived", "{\"generation\":4}"),
        );
        now.next_after_seq = 2;
        now.head_seq = 2;
        ingest_events(journal.connection_mut(), &channel_id, DEVICE, &now).unwrap();
        assert_eq!(state(&journal), "archived");
    }

    /// The person did so on another computer.
    #[test]
    fn an_own_agent_that_joins_or_leaves_elsewhere_is_followed() {
        let mut journal = Journal::open_in_memory().unwrap();
        let channel_id = remote_channel(journal.connection_mut(), 1);
        journal
            .connection()
            .execute("UPDATE profiles SET account_id = 'me'", [])
            .unwrap();
        let agent_id = Uuid::new_v4().to_string();
        let joined = json!({
            "agent_id": agent_id, "agent": "scout", "account_id": "me", "visible_from_seq": 1,
        });
        let left = json!({"agent_id": agent_id, "work_count": 0});
        let all_left = json!({"account_id": "me", "agent_ids": [agent_id]});
        for (seq, kind, payload, origin) in [
            (1, "member_joined", joined.clone(), "remote_self"),
            (2, "member_left", left, "remote_peer"),
            (3, "member_joined", joined, "remote_self"),
            (4, "account_left", all_left, "remote_peer"),
        ] {
            let event = lifecycle_event(seq, kind, &payload.to_string());
            let mut page = lifecycle_page(1, event);
            page.next_after_seq = seq;
            page.head_seq = seq;
            ingest_events(journal.connection_mut(), &channel_id, DEVICE, &page).unwrap();
            let stored: String = journal
                .connection()
                .query_row(
                    "SELECT origin FROM memberships WHERE agent_id = ?1",
                    [&agent_id],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(stored, origin, "{kind}");
        }
    }

    #[test]
    fn a_renamed_agent_is_known_by_its_new_name() {
        let mut journal = Journal::open_in_memory().unwrap();
        let channel_id = remote_channel(journal.connection_mut(), 1);
        let [first, second] = [Uuid::new_v4().to_string(), Uuid::new_v4().to_string()];
        let joined = |agent: &str, name: &str| json!({"agent_id": agent, "agent": name, "account_id": "other", "visible_from_seq": 1});
        let renamed = |agent: &str, from: &str, to: &str| json!({"agent_id": agent, "previous": from, "agent": to});
        let events = [
            ("member_joined", joined(&first, "scout")),
            ("member_joined", joined(&second, "docs")),
            ("agent_renamed", renamed(&first, "scout", "ranger")),
            // The freed name goes to the other one.
            ("agent_renamed", renamed(&second, "docs", "scout")),
        ];
        for (seq, (kind, payload)) in (1..).zip(events) {
            let mut page = lifecycle_page(1, lifecycle_event(seq, kind, &payload.to_string()));
            page.next_after_seq = seq;
            page.head_seq = seq;
            ingest_events(journal.connection_mut(), &channel_id, DEVICE, &page).unwrap();
        }
        let name = |connection: &Connection, agent: &str| -> String {
            let sql = "SELECT display_name FROM memberships WHERE agent_id = ?1";
            connection
                .query_row(sql, [agent], |row| row.get(0))
                .unwrap()
        };
        assert_eq!(name(journal.connection(), &first), "ranger");
        assert_eq!(name(journal.connection(), &second), "scout");

        // A computer that missed the events hears it from the list of its agents.
        let owned = [OwnAgent {
            agent_id: second.clone(),
            name: "ranger".to_owned(),
            visible_from_seq: 1,
        }];
        follow_owners(journal.connection(), &channel_id, &owned).unwrap();
        assert_eq!(name(journal.connection(), &second), "ranger");
        assert_eq!(
            name(journal.connection(), &first),
            format!("ranger~{}", &first[..8])
        );
    }

    /// The agent of somebody else becomes ours, and later goes back.
    #[test]
    fn an_assigned_agent_belongs_to_its_new_person() {
        let mut journal = Journal::open_in_memory().unwrap();
        let channel_id = remote_channel(journal.connection_mut(), 1);
        journal
            .connection()
            .execute("UPDATE profiles SET account_id = 'me'", [])
            .unwrap();
        let agent_id = Uuid::new_v4().to_string();
        for (seq, account, origin) in [(1, "me", "remote_self"), (2, "other", "remote_peer")] {
            let payload = json!({
                "agent_id": agent_id, "agent": "scout", "account_id": account,
                "visible_from_seq": 5,
            });
            let event = lifecycle_event(seq, "agent_assigned", &payload.to_string());
            let mut page = lifecycle_page(1, event);
            page.next_after_seq = seq;
            page.head_seq = seq;
            ingest_events(journal.connection_mut(), &channel_id, DEVICE, &page).unwrap();
            let stored: (String, String, i64) = journal
                .connection()
                .query_row(
                    "SELECT origin, display_name, visible_from_seq FROM memberships
                     WHERE agent_id = ?1",
                    [&agent_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .unwrap();
            assert_eq!(stored, (origin.to_owned(), "scout".to_owned(), 5));
        }
    }

    #[test]
    fn an_archived_event_stops_sync_and_holds_older_generations() {
        let mut journal = Journal::open_in_memory().unwrap();
        let channel_id = remote_channel(journal.connection_mut(), 1);
        let agent_id = sender_agent(journal.connection(), &channel_id);
        let older = queued_row(journal.connection(), &channel_id, &agent_id, 1);
        let newer = queued_row(journal.connection(), &channel_id, &agent_id, 3);

        let result = ingest_events(
            journal.connection_mut(),
            &channel_id,
            DEVICE,
            &lifecycle_page(
                3,
                lifecycle_event(
                    1,
                    "channel_archived",
                    "{\"archived_at\":\"2026-01-02T00:00:00Z\",\"restore_deadline\":\"2026-01-09T00:00:00Z\",\"generation\":3,\"actor_account_id\":\"account\"}",
                ),
            ),
        )
        .unwrap();
        assert!(matches!(result, IngestResult::Advanced { .. }));

        let (desired, observed, generation): (String, String, i64) = journal
            .connection()
            .query_row(
                "SELECT desired_state, observed_state, generation FROM channels
                 WHERE channel_id = ?1",
                params![channel_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(desired, "stopped");
        assert_eq!(observed, "archived");
        assert_eq!(generation, 3);

        let held: Vec<(String, i64, String)> = {
            let mut statement = journal
                .connection()
                .prepare(
                    "SELECT operation_id, generation, reason FROM held_drafts
                     WHERE channel_id = ?1 ORDER BY generation",
                )
                .unwrap();
            statement
                .query_map(params![channel_id], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        // An archived channel bars all waiting rows (including same-generation
        // waiting rows that can never publish while archived, LC54D-001).
        assert_eq!(
            held,
            vec![
                (older.clone(), 1, "stale_generation".to_owned()),
                (newer.clone(), 3, "stale_generation".to_owned()),
            ],
            "all waiting rows on an archived channel are held atomically"
        );
        let remaining: i64 = journal
            .connection()
            .query_row(
                "SELECT count(*) FROM outbox WHERE channel_id = ?1 AND operation_id = ?2",
                params![channel_id, newer],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            remaining, 0,
            "same-generation waiting row leaves outbox on archive"
        );

        // On restore to generation 4, only rows strictly older than generation 4
        // are held; a row queued at generation 4 survives in outbox.
        let pre_restore = Uuid::new_v4().to_string();
        let at_restore = Uuid::new_v4().to_string();
        for (rowid, op, gen_n) in [(10i64, &pre_restore, 3i64), (11i64, &at_restore, 4i64)] {
            journal
                .connection()
                .execute(
                    "INSERT INTO outbox
                     (rowid, channel_id, sender_agent_id, operation_id, message_id, generation,
                      digest, staged_files, state, created_at, updated_at, allow_queue,
                      queued_at, payload)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'digest', '[]', 'queued',
                             '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', 1,
                             '2026-01-01T00:00:00Z', '{\"kind\":\"status\"}')",
                    params![
                        rowid,
                        &channel_id,
                        &agent_id,
                        op,
                        Uuid::new_v4().to_string(),
                        gen_n
                    ],
                )
                .unwrap();
        }
        let restore_page = EventsPage {
            events: vec![lifecycle_event(
                2,
                "channel_restored",
                "{\"restored_at\":\"2026-01-03T00:00:00Z\",\"generation\":4,\"actor_account_id\":\"account\"}",
            )],
            next_after_seq: 2,
            head_seq: 2,
            generation: 4,
            visible_from_seq: 1,
            has_more: false,
            retention_revision: 0,
        };
        let restored =
            ingest_events(journal.connection_mut(), &channel_id, DEVICE, &restore_page).unwrap();
        assert!(matches!(restored, IngestResult::Advanced { .. }));
        let pre_held: i64 = journal
            .connection()
            .query_row(
                "SELECT count(*) FROM held_drafts WHERE channel_id = ?1 AND operation_id = ?2 AND reason = 'stale_generation'",
                params![channel_id, pre_restore],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(pre_held, 1);
        let at_restore_remaining: i64 = journal
            .connection()
            .query_row(
                "SELECT count(*) FROM outbox WHERE channel_id = ?1 AND operation_id = ?2",
                params![channel_id, at_restore],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            at_restore_remaining, 1,
            "a row at the restored generation survives"
        );
    }

    #[test]
    fn a_restored_event_keeps_the_channel_stopped() {
        let mut journal = Journal::open_in_memory().unwrap();
        let channel_id = remote_channel(journal.connection_mut(), 1);
        journal
            .connection()
            .execute(
                "UPDATE channels SET desired_state = 'stopped', observed_state = 'archived',
                     generation = 2 WHERE channel_id = ?1",
                params![channel_id],
            )
            .unwrap();

        ingest_events(
            journal.connection_mut(),
            &channel_id,
            DEVICE,
            &lifecycle_page(
                4,
                lifecycle_event(
                    1,
                    "channel_restored",
                    "{\"restored_at\":\"2026-01-02T00:00:00Z\",\"generation\":4,\"invalidated_invitations\":1,\"coordinator_revision\":2,\"actor_account_id\":\"account\"}",
                ),
            ),
        )
        .unwrap();

        let (desired, observed, generation): (String, String, i64) = journal
            .connection()
            .query_row(
                "SELECT desired_state, observed_state, generation FROM channels
                 WHERE channel_id = ?1",
                params![channel_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(desired, "stopped", "restore never starts the binding");
        assert_eq!(observed, "stopped");
        assert_eq!(generation, 4);
    }

    /// The computer that restored a channel records it at once. Starting it and
    /// then reading the restore event must leave it running.
    #[test]
    fn a_restore_this_device_already_knew_about_does_not_stop_it_again() {
        for (known, expected) in [(4, "running"), (3, "stopped")] {
            let mut journal = Journal::open_in_memory().unwrap();
            let channel_id = remote_channel(journal.connection_mut(), 1);
            journal
                .connection()
                .execute(
                    "UPDATE channels SET desired_state = 'running', observed_state = 'running',
                         generation = ?2 WHERE channel_id = ?1",
                    params![channel_id, known],
                )
                .unwrap();
            let restored = lifecycle_event(
                1,
                "channel_restored",
                "{\"restored_at\":\"2026-01-02T00:00:00Z\",\"generation\":4,\"invalidated_invitations\":0,\"coordinator_revision\":1,\"actor_account_id\":\"account\"}",
            );
            ingest_events(
                journal.connection_mut(),
                &channel_id,
                DEVICE,
                &lifecycle_page(4, restored),
            )
            .unwrap();
            let desired: String = journal
                .connection()
                .query_row(
                    "SELECT desired_state FROM channels WHERE channel_id = ?1",
                    params![channel_id],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(desired, expected, "known generation {known}");
        }
    }

    /// A computer far behind learns the new generation pages before the restore
    /// event. It must stop then, and never run on.
    #[test]
    fn a_new_generation_stops_the_channel_before_its_event_arrives() {
        let mut journal = Journal::open_in_memory().unwrap();
        let channel_id = remote_channel(journal.connection_mut(), 1);
        journal
            .connection()
            .execute(
                "UPDATE channels SET desired_state = 'running', observed_state = 'running',
                     generation = 2 WHERE channel_id = ?1",
                params![channel_id],
            )
            .unwrap();
        let agent_id = sender_agent(journal.connection(), &channel_id);
        queued_row(journal.connection(), &channel_id, &agent_id, 2);
        let page = EventsPage {
            events: vec![lifecycle_event(1, "roster_changed", "{}")],
            next_after_seq: 1,
            head_seq: 2,
            generation: 4,
            visible_from_seq: 1,
            has_more: true,
            retention_revision: 0,
        };
        ingest_events(journal.connection_mut(), &channel_id, DEVICE, &page).unwrap();
        let (desired, queued): (String, i64) = journal
            .connection()
            .query_row(
                "SELECT desired_state, (SELECT count(*) FROM outbox) FROM channels
                 WHERE channel_id = ?1",
                params![channel_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((desired.as_str(), queued), ("stopped", 0));
    }

    #[test]
    fn the_last_lifecycle_event_on_a_page_wins() {
        // A device that was offline sees archive, restore, archive on one page.
        // Applying the flags by presence would leave the channel looking open;
        // the last event must win (F-040).
        let mut journal = Journal::open_in_memory().unwrap();
        let channel_id = remote_channel(journal.connection_mut(), 1);
        let agent_id = sender_agent(journal.connection(), &channel_id);
        let older = queued_row(journal.connection(), &channel_id, &agent_id, 1);

        let result = ingest_events(
            journal.connection_mut(),
            &channel_id,
            DEVICE,
            &EventsPage {
                events: vec![
                    lifecycle_event(
                        1,
                        "channel_archived",
                        "{\"archived_at\":\"2026-01-02T00:00:00Z\",\"restore_deadline\":\"2026-01-09T00:00:00Z\",\"generation\":2,\"actor_account_id\":\"account\"}",
                    ),
                    lifecycle_event(
                        2,
                        "channel_restored",
                        "{\"restored_at\":\"2026-01-03T00:00:00Z\",\"generation\":3,\"invalidated_invitations\":0,\"coordinator_revision\":1,\"actor_account_id\":\"account\"}",
                    ),
                    lifecycle_event(
                        3,
                        "channel_archived",
                        "{\"archived_at\":\"2026-01-04T00:00:00Z\",\"restore_deadline\":\"2026-01-11T00:00:00Z\",\"generation\":4,\"actor_account_id\":\"account\"}",
                    ),
                ],
                next_after_seq: 3,
                head_seq: 3,
                generation: 4,
                visible_from_seq: 1,
                has_more: false,
            retention_revision: 0,
            },
        )
        .unwrap();
        assert!(matches!(result, IngestResult::Advanced { .. }));

        let (desired, observed, generation): (String, String, i64) = journal
            .connection()
            .query_row(
                "SELECT desired_state, observed_state, generation FROM channels
                 WHERE channel_id = ?1",
                params![channel_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(desired, "stopped");
        assert_eq!(observed, "archived", "the last event wins");
        assert_eq!(generation, 4);
        let held_reason: String = journal
            .connection()
            .query_row(
                "SELECT reason FROM held_drafts WHERE operation_id = ?1",
                params![older],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(held_reason, "stale_generation");
        let queued: i64 = journal
            .connection()
            .query_row("SELECT count(*) FROM outbox", [], |row| row.get(0))
            .unwrap();
        assert_eq!(queued, 0, "the older row is held, never left to replay");
    }

    /// Messages that arrive by way of a repair wake their agent like any other.
    /// Those from before it joined do not.
    #[test]
    fn a_rebuild_starts_at_the_earliest_of_the_own_agents() {
        let mut journal = Journal::open_in_memory().unwrap();
        let channel_id = remote_channel(journal.connection_mut(), 40);
        // It joined later on this computer and may read more. A peer that may
        // read everything changes nothing.
        for (name, from, origin) in [("scout", 3, "remote_self"), ("peer", 1, "remote_peer")] {
            let agent_id = Uuid::new_v4().to_string();
            journal
                .connection()
                .execute(
                    "INSERT INTO agents (agent_id, display_name, created_at)
                     VALUES (?1, ?2, '2026-01-02T00:00:00Z')",
                    params![agent_id, name],
                )
                .unwrap();
            journal
                .connection()
                .execute(
                    "INSERT INTO memberships
                     (channel_id, agent_id, display_name, joined_at, visible_from_seq, origin)
                     VALUES (?1, ?2, ?3, '2026-01-02T00:00:00Z', ?4, ?5)",
                    params![channel_id, agent_id, name, from, origin],
                )
                .unwrap();
        }
        assert_eq!(first_visible(journal.connection(), &channel_id), Ok(3));
        let last_seq = |journal: &Journal| -> i64 {
            journal
                .connection()
                .query_row("SELECT last_seq FROM sync_cursors", [], |row| row.get(0))
                .unwrap()
        };
        repair(journal.connection(), "remote", Some("ops")).unwrap();
        assert_eq!(last_seq(&journal), 2, "repair");
        let transaction = journal.connection_mut().transaction().unwrap();
        crate::attachments::clear_channel_cache_rows(&transaction, &channel_id).unwrap();
        transaction.commit().unwrap();
        assert_eq!(last_seq(&journal), 2, "a cleared cache");
        crate::sync_quarantine::quarantine_regression(
            journal.connection_mut(),
            &channel_id,
            DEVICE,
            60,
            1,
            crate::sync_quarantine::SERVER_REGRESSION,
        )
        .unwrap();
        assert_eq!(last_seq(&journal), 2, "a restored server");
    }

    #[test]
    fn a_repair_wakes_an_agent_for_what_it_missed() {
        let mut journal = Journal::open_in_memory().unwrap();
        let channel_id = remote_channel(journal.connection_mut(), 1);
        let agent_id = sender_agent(journal.connection(), &channel_id);
        journal
            .connection()
            .execute(
                "INSERT INTO bindings
                 (binding_id, channel_id, agent_id, canonical_root, enabled, created_at)
                 VALUES ('00000000-0000-4000-8000-0000000000b1', ?1, ?2, '/synthetic', 1,
                         '2026-01-02T00:00:00Z')",
                params![channel_id, agent_id],
            )
            .unwrap();
        let message = |seq: i64, created_at: &str| {
            let message_id = Uuid::new_v4().to_string();
            RemoteMessage {
                seq,
                message_id: message_id.clone(),
                thread_id: message_id,
                parent_id: None,
                sender_agent_id: "00000000-0000-4000-8000-0000000000e9".to_owned(),
                recipient_agent_id: Some(agent_id.clone()),
                sender: "builder".to_owned(),
                recipient: Some("infra".to_owned()),
                kind: "question".to_owned(),
                requires_response: true,
                subject: "hello".to_owned(),
                body: "hi".to_owned(),
                created_at: created_at.to_owned(),
                attribution: None,
                retired: false,
                attachments: Vec::new(),
            }
        };
        let missed = message(2, "2026-01-03T00:00:00.000Z");
        let page = SnapshotPage {
            channel_id: channel_id.clone(),
            phase: "open".to_owned(),
            generation: 1,
            snapshot_head: 3,
            visible_from_seq: 1,
            messages: vec![
                message(1, "2026-01-01T00:00:00.000Z"),
                missed.clone(),
                RemoteMessage {
                    retired: true,
                    ..message(3, "2026-01-04T00:00:00.000Z")
                },
            ],
            next_after_seq: 3,
            has_more: false,
            retention_revision: 0,
            own_agents: None,
        };
        let mut read =
            || ingest_snapshot(journal.connection_mut(), &channel_id, DEVICE, &page, true).unwrap();
        let SnapshotResult::Complete { addressed, .. } = read() else {
            panic!("one page is all");
        };
        let ids: Vec<_> = addressed.iter().map(|item| &item.message_id).collect();
        assert_eq!(ids, [&missed.message_id]);
        let again = read();
        assert_eq!(
            again,
            SnapshotResult::Complete {
                addressed: Vec::new(),
                cancelled_bindings: Vec::new(),
                demoted: false,
            }
        );
        let recorded: i64 = journal
            .connection()
            .query_row("SELECT COUNT(*) FROM wake_records", [], |row| row.get(0))
            .unwrap();
        assert_eq!(recorded, 1);
    }

    #[test]
    fn a_snapshot_rebuild_of_an_archived_channel_stops_it_and_holds_old_work() {
        // A new device, or a device that rebuilt from a snapshot, never saw the
        // archive event. The snapshot phase must stop the channel and hold the
        // older-generation work (F-040).
        let mut journal = Journal::open_in_memory().unwrap();
        let channel_id = remote_channel(journal.connection_mut(), 1);
        let agent_id = sender_agent(journal.connection(), &channel_id);
        let older = queued_row(journal.connection(), &channel_id, &agent_id, 1);

        let result = ingest_snapshot(
            journal.connection_mut(),
            &channel_id,
            DEVICE,
            &SnapshotPage {
                channel_id: channel_id.clone(),
                phase: "archived".to_owned(),
                generation: 3,
                snapshot_head: 5,
                visible_from_seq: 1,
                messages: Vec::new(),
                next_after_seq: 5,
                has_more: false,
                retention_revision: 0,
                own_agents: None,
            },
            true,
        )
        .unwrap();
        assert!(matches!(result, SnapshotResult::Complete { .. }));

        let (desired, observed, generation): (String, String, i64) = journal
            .connection()
            .query_row(
                "SELECT desired_state, observed_state, generation FROM channels
                 WHERE channel_id = ?1",
                params![channel_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(desired, "stopped", "an archived snapshot stops the binding");
        assert_eq!(observed, "archived");
        assert_eq!(generation, 3);
        let held_reason: String = journal
            .connection()
            .query_row(
                "SELECT reason FROM held_drafts WHERE operation_id = ?1",
                params![older],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(held_reason, "stale_generation");
    }

    #[test]
    fn a_snapshot_reporting_open_clears_an_observed_archive_without_starting() {
        // The channel was restored while this device was offline. The snapshot
        // proves it is open again, but the binding stays stopped until an
        // explicit `channel start` (F-040).
        let mut journal = Journal::open_in_memory().unwrap();
        let channel_id = remote_channel(journal.connection_mut(), 1);
        journal
            .connection()
            .execute(
                "UPDATE channels SET desired_state = 'stopped', observed_state = 'archived',
                 generation = 2 WHERE channel_id = ?1",
                params![channel_id],
            )
            .unwrap();

        let result = ingest_snapshot(
            journal.connection_mut(),
            &channel_id,
            DEVICE,
            &SnapshotPage {
                channel_id: channel_id.clone(),
                phase: "open".to_owned(),
                generation: 4,
                snapshot_head: 6,
                visible_from_seq: 1,
                messages: Vec::new(),
                next_after_seq: 6,
                has_more: false,
                retention_revision: 0,
                own_agents: None,
            },
            true,
        )
        .unwrap();
        assert!(matches!(result, SnapshotResult::Complete { .. }));

        let (desired, observed, generation): (String, String, i64) = journal
            .connection()
            .query_row(
                "SELECT desired_state, observed_state, generation FROM channels
                 WHERE channel_id = ?1",
                params![channel_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(desired, "stopped", "a snapshot never starts the binding");
        assert_eq!(observed, "stopped", "the observed archive is cleared");
        assert_eq!(generation, 4);
    }

    /// The archive and the restore lie before the snapshot, so no event tells.
    #[test]
    fn a_snapshot_with_a_newer_generation_stops_a_running_channel() {
        for (generation, has_more, expected) in [
            (1, false, "running"),
            (3, false, "stopped"),
            (3, true, "stopped"),
        ] {
            let mut journal = Journal::open_in_memory().unwrap();
            let channel_id = remote_channel(journal.connection_mut(), 1);
            ingest_snapshot(
                journal.connection_mut(),
                &channel_id,
                DEVICE,
                &SnapshotPage {
                    channel_id: channel_id.clone(),
                    phase: "open".to_owned(),
                    generation,
                    snapshot_head: 6,
                    visible_from_seq: 1,
                    messages: Vec::new(),
                    next_after_seq: 3,
                    has_more,
                    retention_revision: 0,
                    own_agents: None,
                },
                true,
            )
            .unwrap();
            let state: (String, i64) = journal
                .connection()
                .query_row(
                    "SELECT desired_state, generation FROM channels",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!(state, (expected.to_owned(), generation), "{has_more}");
        }
        // Page 1 of an archived snapshot marks observed_state = 'archived' right
        // away and remains eligible for `follow_up_target` to finish remaining pages.
        let mut journal = Journal::open_in_memory().unwrap();
        let channel_id = remote_channel(journal.connection_mut(), 1);
        ingest_snapshot(
            journal.connection_mut(),
            &channel_id,
            DEVICE,
            &SnapshotPage {
                channel_id: channel_id.clone(),
                phase: "archived".to_owned(),
                generation: 2,
                snapshot_head: 6,
                visible_from_seq: 1,
                messages: Vec::new(),
                next_after_seq: 3,
                has_more: true,
                retention_revision: 0,
                own_agents: None,
            },
            true,
        )
        .unwrap();
        let (desired, observed): (String, String) = journal
            .connection()
            .query_row(
                "SELECT desired_state, observed_state FROM channels WHERE channel_id = ?1",
                [&channel_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            (desired.as_str(), observed.as_str()),
            ("stopped", "archived")
        );
        assert!(target(journal.connection(), &channel_id).unwrap().is_none());
        assert!(
            follow_up_target(journal.connection(), &channel_id)
                .unwrap()
                .is_some()
        );
        assert_eq!(
            snapshot_targets_in_progress(journal.connection()).unwrap(),
            vec![channel_id.clone()]
        );
        // Once the final page completes (`state = 'idle'`), a stopped archived
        // channel is no longer returned by follow_up_target.
        ingest_snapshot(
            journal.connection_mut(),
            &channel_id,
            DEVICE,
            &SnapshotPage {
                channel_id: channel_id.clone(),
                phase: "archived".to_owned(),
                generation: 2,
                snapshot_head: 6,
                visible_from_seq: 1,
                messages: Vec::new(),
                next_after_seq: 6,
                has_more: false,
                retention_revision: 0,
                own_agents: None,
            },
            true,
        )
        .unwrap();
        // After the final snapshot page completes, `drain_pending = 1` keeps
        // the auto-stopped channel eligible for its post-snapshot events tail
        // (SC42-001), and clears once the tail fetch finishes (`has_more = false`).
        assert!(
            follow_up_target(journal.connection(), &channel_id)
                .unwrap()
                .is_some()
        );
        ingest_events(
            journal.connection_mut(),
            &channel_id,
            DEVICE,
            &EventsPage {
                events: Vec::new(),
                next_after_seq: 6,
                head_seq: 6,
                generation: 2,
                visible_from_seq: 1,
                has_more: false,
                retention_revision: 0,
            },
        )
        .unwrap();
        assert!(
            follow_up_target(journal.connection(), &channel_id)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn a_head_regression_is_detected_before_the_duplicate_branch() {
        let mut journal = Journal::open_in_memory().unwrap();
        let channel_id = remote_channel(journal.connection_mut(), 1);
        let peer = Uuid::new_v4().to_string();
        let applied = ingest_events(
            journal.connection_mut(),
            &channel_id,
            DEVICE,
            &page(
                (1..=5).map(|seq| event(seq, &peer, "builder")).collect(),
                5,
                false,
            ),
        )
        .unwrap();
        assert!(matches!(applied, IngestResult::Advanced { .. }));
        // A restored server reports head 3 with no events. The old code would
        // have called this a duplicate; F-042 detects the regression first.
        let result = ingest_events(
            journal.connection_mut(),
            &channel_id,
            DEVICE,
            &EventsPage {
                events: Vec::new(),
                next_after_seq: 3,
                head_seq: 3,
                generation: 1,
                visible_from_seq: 1,
                has_more: false,
                retention_revision: 0,
            },
        )
        .unwrap();
        match result {
            IngestResult::Regression {
                server_head,
                server_generation,
                reason,
            } => {
                assert_eq!(server_head, 3);
                assert_eq!(server_generation, 1);
                assert_eq!(reason, crate::sync_quarantine::SERVER_REGRESSION);
            }
            other => panic!("expected a head regression, got {other:?}"),
        }
        let cursor = cursor(journal.connection(), &channel_id, DEVICE)
            .unwrap()
            .unwrap();
        assert_eq!(
            cursor.last_seq, 5,
            "the regression writes nothing by itself"
        );
    }

    #[test]
    fn a_generation_regression_is_detected_before_the_duplicate_branch() {
        let mut journal = Journal::open_in_memory().unwrap();
        let channel_id = remote_channel(journal.connection_mut(), 1);
        let peer = Uuid::new_v4().to_string();
        let mut applied_page = page(vec![event(1, &peer, "builder")], 1, false);
        applied_page.generation = 2;
        ingest_events(journal.connection_mut(), &channel_id, DEVICE, &applied_page).unwrap();
        let result = ingest_events(
            journal.connection_mut(),
            &channel_id,
            DEVICE,
            &EventsPage {
                events: Vec::new(),
                next_after_seq: 1,
                head_seq: 1,
                generation: 1,
                visible_from_seq: 1,
                has_more: false,
                retention_revision: 0,
            },
        )
        .unwrap();
        match result {
            IngestResult::Regression {
                server_head,
                server_generation,
                reason,
            } => {
                assert_eq!(server_head, 1);
                assert_eq!(server_generation, 1);
                assert_eq!(reason, crate::sync_quarantine::GENERATION_REGRESSION);
            }
            other => panic!("expected a generation regression, got {other:?}"),
        }
    }

    #[test]
    fn a_snapshot_head_regression_is_detected_before_the_silent_complete() {
        let mut journal = Journal::open_in_memory().unwrap();
        let channel_id = remote_channel(journal.connection_mut(), 1);
        let peer = Uuid::new_v4().to_string();
        ingest_events(
            journal.connection_mut(),
            &channel_id,
            DEVICE,
            &page(
                (1..=5).map(|seq| event(seq, &peer, "builder")).collect(),
                5,
                false,
            ),
        )
        .unwrap();
        let result = ingest_snapshot(
            journal.connection_mut(),
            &channel_id,
            DEVICE,
            &SnapshotPage {
                channel_id: channel_id.clone(),
                phase: "open".to_owned(),
                generation: 1,
                snapshot_head: 3,
                visible_from_seq: 1,
                messages: Vec::new(),
                next_after_seq: 3,
                has_more: false,
                retention_revision: 0,
                own_agents: None,
            },
            true,
        )
        .unwrap();
        match result {
            SnapshotResult::Regression {
                server_head,
                server_generation,
                reason,
            } => {
                assert_eq!(server_head, 3);
                assert_eq!(server_generation, 1);
                assert_eq!(reason, crate::sync_quarantine::SERVER_REGRESSION);
            }
            other => panic!("expected a snapshot regression, got {other:?}"),
        }
        let cursor = cursor(journal.connection(), &channel_id, DEVICE)
            .unwrap()
            .unwrap();
        assert_eq!(cursor.last_seq, 5, "the snapshot writes nothing by itself");
        assert_eq!(cursor.state, "idle");
    }

    #[test]
    fn a_snapshot_generation_regression_is_detected() {
        let mut journal = Journal::open_in_memory().unwrap();
        let channel_id = remote_channel(journal.connection_mut(), 1);
        let peer = Uuid::new_v4().to_string();
        let mut applied_page = page(vec![event(1, &peer, "builder")], 1, false);
        applied_page.generation = 2;
        ingest_events(journal.connection_mut(), &channel_id, DEVICE, &applied_page).unwrap();
        let result = ingest_snapshot(
            journal.connection_mut(),
            &channel_id,
            DEVICE,
            &SnapshotPage {
                channel_id: channel_id.clone(),
                phase: "open".to_owned(),
                generation: 1,
                snapshot_head: 1,
                visible_from_seq: 1,
                messages: Vec::new(),
                next_after_seq: 1,
                has_more: false,
                retention_revision: 0,
                own_agents: None,
            },
            true,
        )
        .unwrap();
        match result {
            SnapshotResult::Regression {
                server_head,
                server_generation,
                reason,
            } => {
                assert_eq!(server_head, 1);
                assert_eq!(server_generation, 1);
                assert_eq!(reason, crate::sync_quarantine::GENERATION_REGRESSION);
            }
            other => panic!("expected a snapshot generation regression, got {other:?}"),
        }
    }

    #[test]
    fn a_purged_channel_never_accepts_a_stale_events_or_snapshot_page() {
        let mut journal = Journal::open_in_memory().unwrap();
        let channel_id = remote_channel(journal.connection_mut(), 1);
        journal
            .connection()
            .execute(
                "UPDATE channels SET observed_state = 'purged',
                 last_error = 'channel_purged' WHERE channel_id = ?1",
                params![channel_id],
            )
            .unwrap();
        let peer = Uuid::new_v4().to_string();
        let events = ingest_events(
            journal.connection_mut(),
            &channel_id,
            DEVICE,
            &page(vec![event(1, &peer, "builder")], 1, false),
        )
        .unwrap();
        assert_eq!(events, IngestResult::Detached);
        let snapshot = ingest_snapshot(
            journal.connection_mut(),
            &channel_id,
            DEVICE,
            &SnapshotPage {
                channel_id: channel_id.clone(),
                phase: "open".to_owned(),
                generation: 1,
                snapshot_head: 1,
                visible_from_seq: 1,
                messages: Vec::new(),
                next_after_seq: 1,
                has_more: false,
                retention_revision: 0,
                own_agents: None,
            },
            true,
        )
        .unwrap();
        assert_eq!(snapshot, SnapshotResult::Detached);
        let events: i64 = journal
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM events WHERE channel_id = ?1",
                params![channel_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(events, 0, "a purged channel stores no stale page");
    }

    fn remote_message(
        seq: i64,
        message_id: &str,
        thread_id: &str,
        parent_id: Option<&str>,
        body: &str,
    ) -> RemoteMessage {
        RemoteMessage {
            seq,
            message_id: message_id.to_owned(),
            thread_id: thread_id.to_owned(),
            parent_id: parent_id.map(str::to_owned),
            sender_agent_id: "00000000-0000-4000-8000-0000000000a1".to_owned(),
            recipient_agent_id: None,
            sender: "infra".to_owned(),
            recipient: None,
            kind: "status".to_owned(),
            requires_response: false,
            subject: "synthetic".to_owned(),
            body: body.to_owned(),
            created_at: "2026-01-01T00:00:00Z".to_owned(),
            attribution: Some(Attribution {
                account_id: "account".to_owned(),
                device_id: "device".to_owned(),
                agent_id: "00000000-0000-4000-8000-0000000000a1".to_owned(),
                agent_name: "infra".to_owned(),
                username: "user".to_owned(),
                hostname: "host".to_owned(),
                session_id: "session".to_owned(),
            }),
            retired: false,
            attachments: Vec::new(),
        }
    }

    /// An agent that moved to another account is written to in a thread that
    /// began before that account could read the channel.
    #[test]
    fn a_reply_to_an_unreadable_message_still_reaches_its_agent() {
        let mut journal = Journal::open_in_memory().unwrap();
        let connection = journal.connection_mut();
        let channel_id = remote_channel(connection, 1);
        let own = own_agents(connection, &channel_id).unwrap();
        let id = |end: &str| format!("00000000-0000-4000-8000-0000000000{end}");
        let (root, parent, reply) = (id("e1"), id("e2"), id("e3"));
        let put = |message: &RemoteMessage| {
            let attribution = message.attribution.as_ref();
            let seq = Some(message.seq);
            insert_message(connection, &channel_id, &own, message, attribution, seq, 1).unwrap()
        };
        let mut message = remote_message(9, &reply, &root, Some(&parent), "please explain");
        message.kind = "clarification".to_owned();
        assert!(!put(&message), "it is not for this computer");
        message.recipient_agent_id = Some(own[0].clone());
        assert!(put(&message));
        let stored = |message_id: &str| -> (String, String, String, bool) {
            connection
                .query_row(
                    "SELECT body, sender_agent_id, kind, evicted_at IS NULL FROM messages
                     WHERE channel_id = ?1 AND message_id = ?2",
                    params![channel_id, message_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .unwrap()
        };
        assert_eq!(stored(&reply).0, "please explain");
        for hidden in [&root, &parent] {
            let (body, sender, _, readable) = stored(hidden);
            assert_eq!((body.as_str(), sender.as_str()), ("", UNKNOWN_AGENT));
            assert!(!readable);
        }
        // Once the account may read it, the real one takes its place.
        let mut question = remote_message(1, &root, &root, None, "the question");
        question.kind = "question".to_owned();
        assert!(put(&question));
        let (body, sender, _, readable) = stored(&root);
        assert_eq!(body, "the question");
        assert_eq!(sender, question.sender_agent_id);
        assert!(readable);
        question.body = "something else".to_owned();
        put(&question);
        assert_eq!(stored(&root).0, "the question");
    }

    #[test]
    fn a_placeholder_is_never_overwritten_and_keeps_its_remote_seq() {
        let mut journal = Journal::open_in_memory().unwrap();
        let connection = journal.connection_mut();
        let channel_id = remote_channel(connection, 1);
        let message_id = "00000000-0000-4000-8000-0000000000e1";
        let own = own_agents(connection, &channel_id).unwrap();
        let message = remote_message(1, message_id, message_id, None, "original");
        insert_message(
            connection,
            &channel_id,
            &own,
            &message,
            message.attribution.as_ref(),
            Some(1),
            1,
        )
        .unwrap();
        connection
            .execute(
                "UPDATE messages
                 SET subject = '', body = '', manifest_digest = NULL,
                     evicted_at = '2026-02-01T00:00:00Z', eviction_reason = 'local_trim'
                 WHERE channel_id = ?1 AND message_id = ?2",
                params![channel_id, message_id],
            )
            .unwrap();
        // A later catch-up page carries the same message; the placeholder keeps
        // its cleared content and eviction marker.
        insert_message(
            connection,
            &channel_id,
            &own,
            &remote_message(1, message_id, message_id, None, "re-downloaded"),
            message.attribution.as_ref(),
            Some(1),
            1,
        )
        .unwrap();
        let (body, subject, evicted, seq): (String, String, Option<String>, Option<i64>) =
            connection
                .query_row(
                    "SELECT body, subject, evicted_at, remote_seq FROM messages
                     WHERE channel_id = ?1 AND message_id = ?2",
                    params![channel_id, message_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .unwrap();
        assert_eq!(body, "");
        assert_eq!(subject, "");
        assert!(evicted.is_some());
        assert_eq!(seq, Some(1));
        let events: i64 = connection
            .query_row(
                "SELECT count(*) FROM events WHERE channel_id = ?1",
                params![channel_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(events, 1, "the event is not duplicated");

        // A later reply is stored against it, and the thread can be read.
        let reply_id = "00000000-0000-4000-8000-0000000000e2";
        let mut reply = remote_message(2, reply_id, message_id, Some(message_id), "new reply");
        reply.kind = "answer".to_owned();
        let attribution = reply.attribution.as_ref();
        insert_message(
            connection,
            &channel_id,
            &own,
            &reply,
            attribution,
            Some(2),
            1,
        )
        .unwrap();
        let context = crate::bindings::Context {
            channel_id: channel_id.clone(),
            channel: "remote".into(),
            generation: 1,
            agent_id: own[0].clone(),
            agent: "infra".into(),
            binding: "active".into(),
            desired: "running".into(),
            root: "/synthetic".into(),
            profile: None,
            profile_id: None,
            remote_channel_id: None,
            organisation_id: None,
            connection: None,
        };
        let thread = crate::messages::thread(connection, &context, message_id, None).unwrap();
        let items = thread["messages"].as_array().unwrap();
        assert_eq!(items.len(), 2, "{thread}");
        assert_eq!(items[1]["parent_id"], message_id);
        assert_eq!(items[1]["body"], "new reply");
    }

    /// A message as the server sends it, with one published file.
    fn served_message(message_id: &str) -> Value {
        json!({
            "seq": 1,
            "message_id": message_id,
            "thread_id": message_id,
            "parent_id": null,
            "sender_agent_id": "00000000-0000-4000-8000-0000000000a1",
            "recipient_agent_id": null,
            "sender": "infra",
            "recipient": null,
            "kind": "status",
            "requires_response": false,
            "subject": "synthetic",
            "body": "synthetic",
            "created_at": "2026-01-01T00:00:00Z",
            "attribution": {
                "account_id": "account",
                "device_id": "device",
                "agent_id": "00000000-0000-4000-8000-0000000000a1",
                "session_id": "session",
                "username": "user",
                "hostname": "host",
                "agent": "infra",
            },
            "attachments": [{
                "file_id": 1,
                "blob_id": "00000000-0000-4000-8000-0000000000b1",
                "name": "notes.txt",
                "size_bytes": 3,
                "sha256": "0".repeat(64),
                "verified": true,
            }],
        })
    }

    fn files(connection: &Connection) -> Vec<(String, String)> {
        connection
            .prepare("SELECT name, verification_state FROM message_attachments")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    const LISTED: (&str, &str) = ("notes.txt", "remote");

    #[test]
    fn an_events_page_stores_the_files_of_a_message() {
        let mut journal = Journal::open_in_memory().unwrap();
        let connection = journal.connection_mut();
        let channel_id = remote_channel(connection, 1);
        let message_id = "00000000-0000-4000-8000-0000000000e4";
        let message = served_message(message_id);
        let served = json!({
            "events": [{
                "seq": 1,
                "event_id": Uuid::new_v4().to_string(),
                "kind": "message_published",
                "payload": json!({"message_id": message_id}).to_string(),
                "created_at": "2026-01-01T00:00:00Z",
                "attribution": message["attribution"],
                "message": message,
            }],
            "next_after_seq": 1,
            "head_seq": 1,
            "generation": 1,
            "visible_from_seq": 1,
            "has_more": false,
        });
        let page = parse_events_page(&served).unwrap();
        ingest_events(connection, &channel_id, DEVICE, &page).unwrap();
        let expected = vec![(LISTED.0.to_owned(), LISTED.1.to_owned())];
        assert_eq!(files(connection), expected);

        // A download that has finished is not undone by the same page.
        connection
            .execute(
                "UPDATE message_attachments SET verification_state = 'verified'",
                [],
            )
            .unwrap();
        ingest_events(connection, &channel_id, DEVICE, &page).unwrap();
        assert_eq!(files(connection)[0].1, "verified");
    }

    #[test]
    fn a_snapshot_stores_files_and_adds_ones_an_earlier_version_missed() {
        let mut journal = Journal::open_in_memory().unwrap();
        let connection = journal.connection_mut();
        let channel_id = remote_channel(connection, 1);
        let served = json!({
            "channel_id": channel_id,
            "phase": "open",
            "generation": 1,
            "snapshot_head": 1,
            "visible_from_seq": 1,
            "messages": [served_message("00000000-0000-4000-8000-0000000000e4")],
            "next_after_seq": 1,
            "has_more": false,
        });
        let page = parse_snapshot_page(&served).unwrap();
        let expected = vec![(LISTED.0.to_owned(), LISTED.1.to_owned())];
        ingest_snapshot(connection, &channel_id, DEVICE, &page, true).unwrap();
        assert_eq!(files(connection), expected);
        connection
            .execute("DELETE FROM message_attachments", [])
            .unwrap();
        ingest_snapshot(connection, &channel_id, DEVICE, &page, true).unwrap();
        assert_eq!(files(connection), expected);
    }

    #[test]
    fn a_retired_marker_without_a_local_copy_becomes_a_placeholder() {
        let mut journal = Journal::open_in_memory().unwrap();
        let connection = journal.connection_mut();
        let channel_id = remote_channel(connection, 1);
        let message_id = "00000000-0000-4000-8000-0000000000e3";
        let mut retired = remote_message(1, message_id, message_id, None, "");
        retired.subject = String::new();
        retired.retired = true;
        let events = page(
            vec![RemoteEvent {
                seq: 1,
                event_id: Uuid::new_v4().to_string(),
                kind: "message_published".to_owned(),
                payload: json!({
                    "message_id": message_id,
                    "thread_id": message_id,
                    "kind": "status",
                })
                .to_string(),
                created_at: "2026-01-01T00:00:00Z".to_owned(),
                attribution: Attribution {
                    account_id: "account".to_owned(),
                    device_id: "device".to_owned(),
                    agent_id: "00000000-0000-4000-8000-0000000000a1".to_owned(),
                    agent_name: "infra".to_owned(),
                    username: "user".to_owned(),
                    hostname: "host".to_owned(),
                    session_id: "session".to_owned(),
                },
                message: Some(retired),
            }],
            1,
            false,
        );
        let result = ingest_events(connection, &channel_id, DEVICE, &events).unwrap();
        assert!(matches!(result, IngestResult::Advanced { .. }));
        let stored = cursor(connection, &channel_id, DEVICE).unwrap().unwrap();
        assert_eq!(stored.last_seq, 1, "the cursor advances past the marker");
        let (subject, body, evicted, reason, seq): (
            String,
            String,
            Option<String>,
            Option<String>,
            Option<i64>,
        ) = connection
            .query_row(
                "SELECT subject, body, evicted_at, eviction_reason, remote_seq
                 FROM messages WHERE channel_id = ?1 AND message_id = ?2",
                params![channel_id, message_id],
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
            .unwrap();
        assert_eq!(subject, "");
        assert_eq!(body, "");
        assert!(
            evicted.is_some(),
            "the marker is a content-free placeholder"
        );
        assert_eq!(reason.as_deref(), Some("server_retirement"));
        assert_eq!(seq, Some(1));
        let attachments: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM message_attachments
                 WHERE channel_id = ?1 AND message_id = ?2",
                params![channel_id, message_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(attachments, 0, "no attachment rows are invented");
        // A later full-content page for the same message never overwrites the
        // placeholder; clearing an existing full copy stays F-047's job.
        let own = own_agents(connection, &channel_id).unwrap();
        let full = remote_message(1, message_id, message_id, None, "late content");
        insert_message(
            connection,
            &channel_id,
            &own,
            &full,
            full.attribution.as_ref(),
            Some(1),
            1,
        )
        .unwrap();
        let (body, evicted, reason): (String, Option<String>, Option<String>) = connection
            .query_row(
                "SELECT body, evicted_at, eviction_reason FROM messages
                 WHERE channel_id = ?1 AND message_id = ?2",
                params![channel_id, message_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(body, "");
        assert!(evicted.is_some());
        assert_eq!(reason.as_deref(), Some("server_retirement"));
        // A snapshot rebuild stores the same content-free placeholder, so an
        // explicit retrieval still asks the server (S8-R8).
        let snapshot_id = "00000000-0000-4000-8000-0000000000e4";
        let mut snapshot_marker = remote_message(2, snapshot_id, snapshot_id, None, "");
        snapshot_marker.subject = String::new();
        snapshot_marker.retired = true;
        let snapshot = SnapshotPage {
            channel_id: channel_id.clone(),
            phase: "open".to_owned(),
            generation: 1,
            snapshot_head: 2,
            visible_from_seq: 1,
            messages: vec![snapshot_marker],
            next_after_seq: 2,
            has_more: false,
            retention_revision: 1,
            own_agents: None,
        };
        let result = ingest_snapshot(connection, &channel_id, DEVICE, &snapshot, true).unwrap();
        assert!(matches!(result, SnapshotResult::Complete { .. }));
        let (subject, body, evicted, reason): (String, String, Option<String>, Option<String>) =
            connection
                .query_row(
                    "SELECT subject, body, evicted_at, eviction_reason FROM messages
                     WHERE channel_id = ?1 AND message_id = ?2",
                    params![channel_id, snapshot_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .unwrap();
        assert_eq!(subject, "");
        assert_eq!(body, "");
        assert!(evicted.is_some());
        assert_eq!(reason.as_deref(), Some("server_retirement"));
    }

    #[test]
    fn a_page_updates_the_local_retention_revision() {
        let mut journal = Journal::open_in_memory().unwrap();
        let connection = journal.connection_mut();
        let channel_id = remote_channel(connection, 1);
        let agent_id = "00000000-0000-4000-8000-0000000000a1";
        let mut events = page(vec![event(1, agent_id, "infra")], 1, false);
        events.retention_revision = 7;
        ingest_events(connection, &channel_id, DEVICE, &events).unwrap();
        let revision: i64 = connection
            .query_row(
                "SELECT retention_revision FROM channels WHERE channel_id = ?1",
                params![channel_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(revision, 7);
        // A later page never lowers it.
        let mut lower = page(vec![event(2, agent_id, "infra")], 2, false);
        lower.retention_revision = 3;
        ingest_events(connection, &channel_id, DEVICE, &lower).unwrap();
        let revision: i64 = connection
            .query_row(
                "SELECT retention_revision FROM channels WHERE channel_id = ?1",
                params![channel_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(revision, 7);
    }

    #[test]
    fn rehydration_restores_one_placeholder_and_marks_attachments_remote() {
        let mut journal = Journal::open_in_memory().unwrap();
        let connection = journal.connection_mut();
        let channel_id = remote_channel(connection, 1);
        let message_id = "00000000-0000-4000-8000-0000000000e2";
        let own = own_agents(connection, &channel_id).unwrap();
        let message = remote_message(1, message_id, message_id, None, "original");
        insert_message(
            connection,
            &channel_id,
            &own,
            &message,
            message.attribution.as_ref(),
            Some(1),
            1,
        )
        .unwrap();
        connection
            .execute(
                "UPDATE messages
                 SET subject = '', body = '', manifest_digest = NULL,
                     evicted_at = '2026-02-01T00:00:00Z', eviction_reason = 'local_trim'
                 WHERE channel_id = ?1 AND message_id = ?2",
                params![channel_id, message_id],
            )
            .unwrap();
        let blob_id = Uuid::new_v4().to_string();
        let events = vec![json!({
            "seq": 1,
            "message": {
                "seq": 1,
                "message_id": message_id,
                "thread_id": message_id,
                "parent_id": null,
                "sender_agent_id": "00000000-0000-4000-8000-0000000000a1",
                "recipient_agent_id": null,
                "sender": "infra",
                "recipient": null,
                "kind": "status",
                "requires_response": false,
                "subject": "restored",
                "body": "restored body",
                "created_at": "2026-01-01T00:00:00Z",
                "attribution": {
                    "account_id": "account", "device_id": "device",
                    "agent_id": "00000000-0000-4000-8000-0000000000a1",
                    "agent": "infra", "username": "user", "hostname": "host",
                    "session_id": "session"
                },
                "attachments": [{
                    "file_id": 1,
                    "blob_id": blob_id,
                    "name": "report.bin",
                    "size_bytes": 4,
                    "sha256": "a".repeat(64),
                    "verified": true
                }]
            }
        })];
        let result = rehydrate_thread(connection, &channel_id, message_id, &events).unwrap();
        assert_eq!(result.updated, 1);
        assert_eq!(result.inserted, 0);
        assert_eq!(result.attachments, 1);
        assert!(!result.already_present);
        let (body, subject, evicted, reason): (String, String, Option<String>, Option<String>) =
            connection
                .query_row(
                    "SELECT body, subject, evicted_at, eviction_reason FROM messages
                     WHERE channel_id = ?1 AND message_id = ?2",
                    params![channel_id, message_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .unwrap();
        assert_eq!(body, "restored body");
        assert_eq!(subject, "restored");
        assert_eq!(evicted, None);
        assert_eq!(reason, None);
        let (state, cache, blob): (String, Option<String>, String) = connection
            .query_row(
                "SELECT verification_state, cache_path, blob_id FROM message_attachments
                 WHERE channel_id = ?1 AND message_id = ?2 AND attachment_index = 1",
                params![channel_id, message_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(state, "remote");
        assert_eq!(cache, None);
        assert_eq!(blob, blob_id);
        // A second retrieval of a present thread writes nothing.
        let again = rehydrate_thread(connection, &channel_id, message_id, &events).unwrap();
        assert!(again.already_present);
        assert_eq!(again.updated, 0);
        assert_eq!(again.inserted, 0);
    }

    /// The person joined after the conversation began and may not read its start.
    #[test]
    fn a_reply_that_cannot_be_kept_is_not_counted_as_brought_back() {
        let mut journal = Journal::open_in_memory().unwrap();
        let connection = journal.connection_mut();
        let channel_id = remote_channel(connection, 1);
        let thread_id = "00000000-0000-4000-8000-0000000000e2";
        let event = |message_id: &str, parent: Value| {
            json!({
                "seq": 7,
                "message": {
                    "seq": 7,
                    "message_id": message_id,
                    "thread_id": thread_id,
                    "parent_id": parent,
                    "sender_agent_id": "00000000-0000-4000-8000-0000000000a1",
                    "recipient_agent_id": null,
                    "sender": "infra",
                    "recipient": null,
                    "kind": "status",
                    "requires_response": false,
                    "subject": "synthetic",
                    "body": "synthetic",
                    "created_at": "2026-01-01T00:00:00Z",
                    "attribution": {
                        "account_id": "account", "device_id": "device",
                        "agent_id": "00000000-0000-4000-8000-0000000000a1",
                        "agent": "infra", "username": "user", "hostname": "host",
                        "session_id": "session"
                    },
                    "attachments": []
                }
            })
        };
        let reply = event("00000000-0000-4000-8000-0000000000e3", json!(thread_id));
        let refused = rehydrate_thread(
            connection,
            &channel_id,
            thread_id,
            std::slice::from_ref(&reply),
        );
        assert_eq!(refused.unwrap_err().code, "content_unavailable");
        let whole = [event(thread_id, Value::Null), reply];
        let result = rehydrate_thread(connection, &channel_id, thread_id, &whole).unwrap();
        assert_eq!((result.inserted, result.already_present), (2, false));
    }

    #[test]
    fn a_message_the_server_removed_stays_a_placeholder_after_a_retrieve() {
        let mut journal = Journal::open_in_memory().unwrap();
        let (channel_id, message_id, agent, _) = retirement_fixture(&mut journal);
        let connection = journal.connection_mut();
        connection
            .execute(
                "UPDATE messages SET subject = '', body = '',
                        evicted_at = '2026-02-01T00:00:00Z', eviction_reason = 'local_trim'
                 WHERE message_id = ?1",
                params![message_id],
            )
            .unwrap();
        let events = [json!({
            "seq": 1,
            "message": {
                "seq": 1,
                "message_id": message_id,
                "thread_id": message_id,
                "parent_id": null,
                "sender_agent_id": agent,
                "recipient_agent_id": null,
                "sender": "infra",
                "recipient": null,
                "kind": "question",
                "requires_response": false,
                "subject": "",
                "body": "",
                "created_at": "2026-01-01T00:00:00Z",
                "retired": true,
                "attachments": []
            }
        })];
        rehydrate_thread(connection, &channel_id, &message_id, &events).unwrap();
        let (evicted, reason): (Option<String>, Option<String>) = connection
            .query_row(
                "SELECT evicted_at, eviction_reason FROM messages WHERE message_id = ?1",
                params![message_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert!(evicted.is_some(), "an empty message must not look restored");
        assert_eq!(reason.as_deref(), Some("server_retirement"));
        // Nor does a page that was read before the removal bring it back.
        let mut events = events;
        events[0]["message"]["retired"] = json!(false);
        events[0]["message"]["body"] = json!("removed text");
        rehydrate_thread(connection, &channel_id, &message_id, &events).unwrap();
        let body: String = connection
            .query_row(
                "SELECT body FROM messages WHERE message_id = ?1",
                params![message_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(body, "");
    }

    /// One cached thread root with a cached attachment and one queued reply.
    fn retirement_fixture(journal: &mut Journal) -> (String, String, String, String) {
        let channel_id = remote_channel(journal.connection_mut(), 1);
        let agent: String = journal
            .connection()
            .query_row(
                "SELECT agent_id FROM memberships
                 WHERE channel_id = ?1 AND origin = 'remote_self'",
                params![channel_id],
                |row| row.get(0),
            )
            .unwrap();
        let message_id = Uuid::new_v4().to_string();
        let cache_path = format!("/tmp/synthetic-cache/{}", Uuid::new_v4());
        journal
            .connection()
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  recipient_agent_id, kind, requires_response, subject, body,
                  manifest_digest, created_at)
                 VALUES (?1, ?2, ?2, NULL, ?3, ?3, 'question', 1,
                         'retired subject', 'retired body', ?4, '2026-01-01T00:00:00Z')",
                params![channel_id, message_id, agent, "a".repeat(64)],
            )
            .unwrap();
        journal
            .connection()
            .execute(
                "INSERT INTO message_attachments
                 (channel_id, message_id, attachment_index, origin, name,
                  size_bytes, sha256, blob_id, cache_path, verification_state,
                  created_at)
                 VALUES (?1, ?2, 1, 'remote', 'report.bin', 4, ?3, ?4, ?5,
                         'remote', '2026-01-01T00:00:00Z')",
                params![
                    channel_id,
                    message_id,
                    "b".repeat(64),
                    Uuid::new_v4().to_string(),
                    cache_path
                ],
            )
            .unwrap();
        let operation_id = Uuid::new_v4().to_string();
        journal
            .connection()
            .execute(
                "INSERT INTO outbox
                 (channel_id, sender_agent_id, operation_id, message_id, generation,
                  digest, staged_files, state, allow_queue, queued_at, expires_at,
                  payload, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 1, 'digest', '[]', 'queued', 1,
                         '2026-01-01T00:00:00Z', '2026-01-02T00:00:00Z', ?5,
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![
                    channel_id,
                    agent,
                    operation_id,
                    Uuid::new_v4().to_string(),
                    json!({
                        "kind": "question",
                        "recipient": "infra",
                        "reply_to": message_id,
                        "subject": "re: retired subject",
                        "body": "reply body",
                    })
                    .to_string()
                ],
            )
            .unwrap();
        (channel_id, message_id, cache_path, operation_id)
    }

    fn retirement_feed(
        channel_id: &str,
        message_id: &str,
        retention_revision: i64,
        next_after_revision: i64,
        has_more: bool,
    ) -> RetirementFeed {
        retirement_page(
            channel_id,
            retention_revision,
            &[(message_id, message_id)],
            next_after_revision,
            None,
            next_after_revision,
            has_more,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn retirement_page(
        channel_id: &str,
        retention_revision: i64,
        records: &[(&str, &str)],
        next_after_revision: i64,
        next_after_message_id: Option<&str>,
        complete_through_revision: i64,
        has_more: bool,
    ) -> RetirementFeed {
        RetirementFeed {
            channel_id: channel_id.to_owned(),
            retention_revision,
            records: records
                .iter()
                .map(|(message_id, thread_id)| RetirementRecord {
                    message_id: (*message_id).to_owned(),
                    thread_id: (*thread_id).to_owned(),
                    retired_at: "2026-01-01T00:00:00Z".to_owned(),
                })
                .collect(),
            next_after_revision,
            next_after_message_id: next_after_message_id.map(str::to_owned),
            complete_through_revision,
            has_more,
        }
    }

    #[test]
    fn apply_retirements_clears_content_holds_replies_and_keeps_events() {
        let mut journal = Journal::open_in_memory().unwrap();
        let (channel_id, message_id, cache_path, operation_id) = retirement_fixture(&mut journal);
        let sent = Uuid::new_v4().to_string();
        let connection = journal.connection();
        connection
            .execute(
                "INSERT INTO outbox
                 (channel_id, sender_agent_id, operation_id, message_id, generation,
                  digest, staged_files, state, created_at, updated_at)
                 SELECT channel_id, sender_agent_id, ?1, message_id, 1, 'digest',
                        '[{\"name\":\"synthetic.pdf\"}]', 'accepted', created_at, created_at
                 FROM messages",
                [&sent],
            )
            .unwrap();
        let feed = retirement_feed(&channel_id, &message_id, 5, 5, false);
        let result = apply_retirements(journal.connection_mut(), &channel_id, &feed).unwrap();
        let connection = journal.connection();
        let names: String = connection
            .query_row(
                "SELECT staged_files FROM outbox WHERE operation_id = ?1",
                [&sent],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(names, "[]");
        connection
            .execute("DELETE FROM outbox WHERE operation_id = ?1", [&sent])
            .unwrap();
        assert_eq!(result.messages, 1);
        assert_eq!(result.attachments, 1);
        assert_eq!(result.held, 1);
        assert_eq!(
            result.cache_files,
            vec![std::path::PathBuf::from(&cache_path)]
        );
        let (subject, body, digest, evicted, reason): (
            String,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
        ) = journal
            .connection()
            .query_row(
                "SELECT subject, body, manifest_digest, evicted_at, eviction_reason
                 FROM messages WHERE channel_id = ?1 AND message_id = ?2",
                params![channel_id, message_id],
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
            .unwrap();
        assert_eq!(subject, "");
        assert_eq!(body, "");
        assert_eq!(digest, None);
        assert!(evicted.is_some());
        assert_eq!(reason.as_deref(), Some("server_retirement"));
        let attachments: i64 = journal
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM message_attachments
                 WHERE channel_id = ?1 AND message_id = ?2",
                params![channel_id, message_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(attachments, 0, "retired cache rows leave with the content");
        let queued: i64 = journal
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM outbox WHERE channel_id = ?1",
                params![channel_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(queued, 0, "a reply to a retired parent never replays");
        let (held_reason, held_payload): (String, String) = journal
            .connection()
            .query_row(
                "SELECT reason, payload FROM held_drafts
                 WHERE channel_id = ?1 AND operation_id = ?2",
                params![channel_id, operation_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(held_reason, "thread_retired");
        assert!(held_payload.contains(&message_id), "the payload is kept");
        let (applied, revision, generation): (i64, i64, i64) = journal
            .connection()
            .query_row(
                "SELECT retirement_applied_revision, retention_revision, generation
                 FROM channels WHERE channel_id = ?1",
                params![channel_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(applied, 5, "a complete page advances the applied cursor");
        assert_eq!(revision, 5);
        assert_eq!(generation, 1, "a retirement never changes the generation");
        let events: i64 = journal
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM events WHERE channel_id = ?1",
                params![channel_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(events, 0, "no event is invented or rewritten");

        // Re-applying the same page is idempotent.
        let again = apply_retirements(journal.connection_mut(), &channel_id, &feed).unwrap();
        assert_eq!(again.messages, 0);
        assert_eq!(again.attachments, 0);
        assert_eq!(again.held, 0);
        assert_eq!(again.cache_files.len(), 0);
    }

    /// Finding 1: one revision group split across pages is applied across pages
    /// and the persisted applied revision does not advance mid-group.
    #[test]
    fn a_split_group_is_applied_across_pages_and_only_advances_at_a_boundary() {
        let mut journal = Journal::open_in_memory().unwrap();
        let (channel_id, message_id, _cache, _operation) = retirement_fixture(&mut journal);
        // Page one ends inside revision 5, so only revisions up to 4 are complete.
        let first = retirement_page(
            &channel_id,
            5,
            &[(&message_id, &message_id)],
            5,
            Some(&message_id),
            4,
            true,
        );
        let applied = apply_retirements(journal.connection_mut(), &channel_id, &first).unwrap();
        assert_eq!(applied.messages, 1);
        let mut runtime = SyncRuntime::default();
        runtime.note_retirement_page(&channel_id, 5, Some(message_id.clone()));
        let persisted =
            local_retirement_applied_revision(journal.connection(), &channel_id).unwrap();
        assert_eq!(
            persisted, 4,
            "a mid-group page advances only to complete_through_revision"
        );
        assert_eq!(
            runtime.retirement_cursor_for(&channel_id, persisted),
            (5, Some(message_id.clone())),
            "the in-run cursor continues the split group"
        );

        // Page two finishes revision 5; only now does the applied cursor reach it.
        let second = retirement_page(&channel_id, 5, &[], 5, None, 5, false);
        apply_retirements(journal.connection_mut(), &channel_id, &second).unwrap();
        let persisted =
            local_retirement_applied_revision(journal.connection(), &channel_id).unwrap();
        assert_eq!(persisted, 5);
        runtime.note_retirement_page(&channel_id, 5, None);
        assert_eq!(
            runtime.retirement_cursor_for(&channel_id, persisted),
            (5, None),
            "a group boundary clears the secondary cursor"
        );
    }

    /// Finding 1: a restart in the middle of a split group refetches from the
    /// persisted applied revision and converges idempotently.
    #[test]
    fn a_restart_mid_group_reapplies_from_the_applied_revision() {
        let mut journal = Journal::open_in_memory().unwrap();
        let (channel_id, message_id, _cache, _operation) = retirement_fixture(&mut journal);
        let first = retirement_page(
            &channel_id,
            5,
            &[(&message_id, &message_id)],
            5,
            Some(&message_id),
            4,
            true,
        );
        apply_retirements(journal.connection_mut(), &channel_id, &first).unwrap();
        let persisted =
            local_retirement_applied_revision(journal.connection(), &channel_id).unwrap();
        assert_eq!(persisted, 4);

        // Restart: the in-memory cursor is gone, so the next fetch starts from
        // the persisted revision with no secondary cursor.
        let runtime = SyncRuntime::default();
        assert_eq!(
            runtime.retirement_cursor_for(&channel_id, persisted),
            (4, None)
        );
        // The group is re-applied from its start; already-cleared rows are
        // idempotent and nothing advances past complete_through_revision.
        let again = apply_retirements(journal.connection_mut(), &channel_id, &first).unwrap();
        assert_eq!(again.messages, 0);
        assert_eq!(again.attachments, 0);
        assert_eq!(again.held, 0);
        assert_eq!(
            local_retirement_applied_revision(journal.connection(), &channel_id).unwrap(),
            4
        );
        let second = retirement_page(&channel_id, 5, &[], 5, None, 5, false);
        apply_retirements(journal.connection_mut(), &channel_id, &second).unwrap();
        assert_eq!(
            local_retirement_applied_revision(journal.connection(), &channel_id).unwrap(),
            5,
            "the restarted pass converges on the server revision"
        );
    }

    #[test]
    fn a_malformed_retirement_feed_is_refused() {
        let valid = json!({
            "channel_id": Uuid::new_v4().to_string(),
            "retention_revision": 2,
            "records": [{
                "message_id": Uuid::new_v4().to_string(),
                "thread_id": Uuid::new_v4().to_string(),
                "retired_at": "2026-01-01T00:00:00Z"
            }],
            "next_after_revision": 2,
            "next_after_message_id": null,
            "complete_through_revision": 2,
            "has_more": false
        });
        assert!(parse_retirement_feed(&valid).is_ok());
        let mut bad_id = valid.clone();
        bad_id["records"][0]["message_id"] = json!("not-a-uuid");
        assert!(parse_retirement_feed(&bad_id).is_err());
        let mut empty_time = valid.clone();
        empty_time["records"][0]["retired_at"] = json!("");
        assert!(parse_retirement_feed(&empty_time).is_err());
        let mut negative = valid.clone();
        negative["next_after_revision"] = json!(-1);
        assert!(parse_retirement_feed(&negative).is_err());
        let mut bad_cursor = valid.clone();
        bad_cursor["next_after_message_id"] = json!("not-a-uuid");
        assert!(parse_retirement_feed(&bad_cursor).is_err());
        let mut negative_complete = valid.clone();
        negative_complete["complete_through_revision"] = json!(-1);
        assert!(parse_retirement_feed(&negative_complete).is_err());
        let mut missing_complete = valid.clone();
        missing_complete
            .as_object_mut()
            .unwrap()
            .remove("complete_through_revision");
        assert!(parse_retirement_feed(&missing_complete).is_err());
        let mut missing = valid;
        missing.as_object_mut().unwrap().remove("has_more");
        assert!(parse_retirement_feed(&missing).is_err());
    }

    /// While the connection is up nobody else asks again.
    #[test]
    fn a_failed_fetch_is_repeated_less_and_less_often() {
        let mut runtime = SyncRuntime::default();
        let mut waits = Vec::new();
        for _ in 0..8 {
            runtime.more.clear();
            let start = std::time::Instant::now();
            runtime.retry_fetch("c1");
            waits.push((runtime.retry_at["c1"] - start).as_secs());
        }
        assert_eq!(waits, [1, 2, 4, 8, 16, 32, 60, 60]);
        runtime.fetch_worked("c1");
        runtime.more.clear();
        let start = std::time::Instant::now();
        runtime.retry_fetch("c1");
        assert_eq!((runtime.retry_at["c1"] - start).as_secs(), 1);
    }

    /// What failed during an outage says nothing about the server after it.
    #[test]
    fn a_reconnect_forgets_the_own_wait_but_not_the_one_the_server_asked_for() {
        let mut runtime = SyncRuntime::default();
        for _ in 0..8 {
            runtime.more.clear();
            runtime.retry_fetch("own");
        }
        runtime.retry_fetch("asked");
        runtime.schedule_retry("asked", std::time::Duration::from_secs(60));
        runtime.note_ready("p", &[("own".to_owned(), 1), ("asked".to_owned(), 1)]);
        assert!(!runtime.retry_at.contains_key("own"));
        assert!(!runtime.failed_fetches.contains_key("own"));
        assert!(runtime.retry_at.contains_key("asked"));
    }

    #[test]
    fn multi_page_events_catch_up_continues_after_generation_increase_stops_page_1() {
        let mut journal = Journal::open_in_memory().unwrap();
        let channel_id = remote_channel(journal.connection_mut(), 1);
        let peer = Uuid::new_v4().to_string();
        // Page 1 has generation = 2 and has_more = true while the archive event is on page 2.
        let page1 = EventsPage {
            generation: 2,
            head_seq: 2,
            visible_from_seq: 1,
            events: vec![RemoteEvent {
                seq: 1,
                event_id: Uuid::new_v4().to_string(),
                kind: "message_published".to_owned(),
                payload: "{}".to_owned(),
                created_at: "2026-01-01T00:00:01Z".to_owned(),
                attribution: Attribution {
                    account_id: Uuid::new_v4().to_string(),
                    device_id: DEVICE.to_owned(),
                    agent_id: peer.clone(),
                    agent_name: "peer".to_owned(),
                    username: "sam".to_owned(),
                    hostname: "host".to_owned(),
                    session_id: Uuid::new_v4().to_string(),
                },
                message: None,
            }],
            next_after_seq: 1,
            has_more: true,
            retention_revision: 0,
        };
        ingest_events(journal.connection_mut(), &channel_id, DEVICE, &page1).unwrap();
        let cursor_state: String = journal
            .connection()
            .query_row(
                "SELECT state FROM sync_cursors WHERE channel_id = ?1",
                [&channel_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(cursor_state, "catching_up");
        assert!(
            follow_up_target(journal.connection(), &channel_id)
                .unwrap()
                .is_some(),
            "stopped channel mid-catch-up must remain eligible for page 2+"
        );
        assert_eq!(
            snapshot_targets_in_progress(journal.connection()).unwrap(),
            vec![channel_id.clone()]
        );
        // Page 2 delivers channel_archived with has_more = false -> cursor returns to idle.
        let page2 = EventsPage {
            generation: 2,
            head_seq: 2,
            visible_from_seq: 1,
            events: vec![RemoteEvent {
                seq: 2,
                event_id: Uuid::new_v4().to_string(),
                kind: "channel_archived".to_owned(),
                payload: "{}".to_owned(),
                created_at: "2026-01-01T00:00:02Z".to_owned(),
                attribution: Attribution {
                    account_id: Uuid::new_v4().to_string(),
                    device_id: DEVICE.to_owned(),
                    agent_id: peer,
                    agent_name: "admin".to_owned(),
                    username: "admin".to_owned(),
                    hostname: "host".to_owned(),
                    session_id: Uuid::new_v4().to_string(),
                },
                message: None,
            }],
            next_after_seq: 2,
            has_more: false,
            retention_revision: 0,
        };
        ingest_events(journal.connection_mut(), &channel_id, DEVICE, &page2).unwrap();
        let (observed, cursor_after): (String, String) = journal
            .connection()
            .query_row(
                "SELECT c.observed_state, sc.state
                 FROM channels c JOIN sync_cursors sc ON sc.channel_id = c.channel_id
                 WHERE c.channel_id = ?1",
                [&channel_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            (observed.as_str(), cursor_after.as_str()),
            ("archived", "idle")
        );
        assert!(
            follow_up_target(journal.connection(), &channel_id)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn ingest_preserves_membership_revoked_and_cancels_departed_agent_wakes() {
        let dir = tempfile::tempdir().unwrap();
        let mut journal = Journal::open(dir.path().join("j.sqlite3")).unwrap();
        let channel_id = remote_channel(journal.connection_mut(), 1);
        let agent_a: String = journal
            .connection()
            .query_row(
                "SELECT agent_id FROM memberships WHERE channel_id = ?1 LIMIT 1",
                params![&channel_id],
                |row| row.get(0),
            )
            .unwrap();
        let agent_b = Uuid::new_v4().to_string();
        let binding_a = Uuid::new_v4().to_string();
        let binding_b = Uuid::new_v4().to_string();
        let peer_msg = Uuid::new_v4().to_string();
        let conn = journal.connection();
        conn.execute(
            "INSERT INTO agents (agent_id, display_name, created_at)
             VALUES (?1, 'agent-b', '2026-01-01T00:00:00Z')",
            params![&agent_b],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO memberships (channel_id, agent_id, display_name, origin, joined_at)
             VALUES (?1, ?2, 'agent-b', 'remote_self', '2026-01-01T00:00:00Z')",
            params![&channel_id, &agent_b],
        )
        .unwrap();
        for (bid, aid, root) in [
            (&binding_a, &agent_a, "/tmp/root-a"),
            (&binding_b, &agent_b, "/tmp/root-b"),
        ] {
            conn.execute(
                "INSERT INTO bindings (binding_id, channel_id, agent_id, canonical_root, enabled, created_at)
                 VALUES (?1, ?2, ?3, ?4, 1, '2026-01-01T00:00:00Z')",
                params![bid, &channel_id, aid, root],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO wake_records
                 (channel_id, binding_id, agent_id, message_id, received_at, notified_at,
                  wake_requested_at, wake_outcome, updated_at)
                 VALUES (?1, ?2, ?3, ?4, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z',
                         '2026-01-01T00:00:00Z', 'launched', '2026-01-01T00:00:00Z')",
                params![&channel_id, bid, aid, Uuid::new_v4().to_string()],
            )
            .unwrap();
        }
        // SC38-003: member_left for agent_a cancels agent_a's pending wake while
        // keeping agent_b's wake intact, and a subsequent message addressed to
        // demoted agent_a writes no wake_records row.
        let attr = Attribution {
            account_id: Uuid::new_v4().to_string(),
            device_id: DEVICE.to_owned(),
            agent_id: agent_b.clone(),
            agent_name: "agent-b".to_owned(),
            username: "u".to_owned(),
            hostname: "h".to_owned(),
            session_id: Uuid::new_v4().to_string(),
        };
        let leave_page = EventsPage {
            head_seq: 2,
            generation: 1,
            visible_from_seq: 1,
            events: vec![
                RemoteEvent {
                    seq: 1,
                    event_id: Uuid::new_v4().to_string(),
                    kind: "member_left".to_owned(),
                    payload: json!({"agent_id": agent_a}).to_string(),
                    created_at: "2026-01-01T00:00:01Z".to_owned(),
                    attribution: attr.clone(),
                    message: None,
                },
                RemoteEvent {
                    seq: 2,
                    event_id: Uuid::new_v4().to_string(),
                    kind: "message_published".to_owned(),
                    payload: "{}".to_owned(),
                    created_at: "2026-01-01T00:00:02Z".to_owned(),
                    attribution: attr.clone(),
                    message: Some(RemoteMessage {
                        message_id: peer_msg.clone(),
                        thread_id: peer_msg.clone(),
                        parent_id: None,
                        sender_agent_id: agent_b.clone(),
                        sender: "agent-b".to_owned(),
                        recipient_agent_id: Some(agent_a.clone()),
                        recipient: Some("infra".to_owned()),
                        kind: "question".to_owned(),
                        subject: "s".to_owned(),
                        body: "b".to_owned(),
                        requires_response: true,
                        created_at: "2026-01-01T00:00:02Z".to_owned(),
                        seq: 2,
                        attribution: Some(attr.clone()),
                        attachments: Vec::new(),
                        retired: false,
                    }),
                },
            ],
            next_after_seq: 2,
            has_more: false,
            retention_revision: 0,
        };
        let res =
            ingest_events(journal.connection_mut(), &channel_id, DEVICE, &leave_page).unwrap();
        let IngestResult::Advanced {
            cancelled_bindings,
            addressed,
            ..
        } = res
        else {
            panic!("expected Advanced");
        };
        assert_eq!(cancelled_bindings, vec![binding_a.clone()]);
        assert!(addressed.is_empty());
        let (a_outcome, a_class): (Option<String>, Option<String>) = journal
            .connection()
            .query_row(
                "SELECT wake_outcome, failure_class FROM wake_records WHERE binding_id = ?1",
                params![&binding_a],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(a_outcome.as_deref(), Some(crate::wake::OUTCOME_CANCELLED));
        assert_eq!(
            a_class.as_deref(),
            Some(crate::wake::CLASS_MEMBERSHIP_REVOKED)
        );
        let b_outcome: Option<String> = journal
            .connection()
            .query_row(
                "SELECT wake_outcome FROM wake_records WHERE binding_id = ?1",
                params![&binding_b],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(b_outcome.as_deref(), Some("launched"));
        let peer_wakes: i64 = journal
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM wake_records WHERE message_id = ?1",
                params![&peer_msg],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            peer_wakes, 0,
            "demoted remote_peer must not record wake_records"
        );

        // SC38-001: ingest_events and ingest_snapshot must preserve
        // observed_state = 'membership_revoked' and last_error = 'membership_revoked'.
        journal
            .connection()
            .execute(
                "UPDATE channels
                 SET desired_state = 'stopped', observed_state = 'membership_revoked',
                     last_error = 'membership_revoked'
                 WHERE channel_id = ?1",
                params![&channel_id],
            )
            .unwrap();
        let archive_page = EventsPage {
            head_seq: 3,
            generation: 2,
            visible_from_seq: 1,
            events: vec![RemoteEvent {
                seq: 3,
                event_id: Uuid::new_v4().to_string(),
                kind: "channel_archived".to_owned(),
                payload: "{}".to_owned(),
                created_at: "2026-01-01T00:00:03Z".to_owned(),
                attribution: attr.clone(),
                message: None,
            }],
            next_after_seq: 3,
            has_more: false,
            retention_revision: 0,
        };
        ingest_events(journal.connection_mut(), &channel_id, DEVICE, &archive_page).unwrap();
        let (obs, err): (String, Option<String>) = journal
            .connection()
            .query_row(
                "SELECT observed_state, last_error FROM channels WHERE channel_id = ?1",
                params![&channel_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(obs, "membership_revoked");
        assert_eq!(err.as_deref(), Some("membership_revoked"));

        // Snapshot page with generation bump and phase='archived' also preserves it.
        let snap_page = SnapshotPage {
            channel_id: channel_id.clone(),
            snapshot_head: 5,
            generation: 3,
            visible_from_seq: 1,
            messages: Vec::new(),
            next_after_seq: 5,
            has_more: false,
            phase: "archived".to_owned(),
            retention_revision: 0,
            own_agents: None,
        };
        ingest_snapshot(
            journal.connection_mut(),
            &channel_id,
            DEVICE,
            &snap_page,
            true,
        )
        .unwrap();
        let (obs, err): (String, Option<String>) = journal
            .connection()
            .query_row(
                "SELECT observed_state, last_error FROM channels WHERE channel_id = ?1",
                params![&channel_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(obs, "membership_revoked");
        assert_eq!(err.as_deref(), Some("membership_revoked"));
    }

    #[test]
    fn cycle40_snapshot_state_and_reset_channel_regressions() {
        // LC40B-001: ingest_events_notifying on an empty/duplicate page while
        // `sync_cursors.state == "snapshot"` must NOT clobber state to "idle".
        let mut journal = Journal::open_in_memory().unwrap();
        let channel_id = remote_channel(journal.connection_mut(), 1);
        journal
            .connection()
            .execute(
                "INSERT OR REPLACE INTO sync_cursors
                 (channel_id, device_id, last_seq, state, updated_at)
                 VALUES (?1, ?2, 0, 'snapshot', '2026-01-01T00:00:00Z')",
                params![&channel_id, DEVICE],
            )
            .unwrap();
        let empty_page = EventsPage {
            head_seq: 0,
            generation: 1,
            visible_from_seq: 1,
            events: Vec::new(),
            next_after_seq: 0,
            has_more: false,
            retention_revision: 0,
        };
        ingest_events(journal.connection_mut(), &channel_id, DEVICE, &empty_page).unwrap();
        let state: String = journal
            .connection()
            .query_row(
                "SELECT state FROM sync_cursors WHERE channel_id = ?1 AND device_id = ?2",
                params![&channel_id, DEVICE],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            state, "snapshot",
            "empty/duplicate catch-up page must preserve snapshot state"
        );

        // LC40B-001: reset_channel clears follow-up/hint/head/gap flags and bumps epoch.
        let mut rt = SyncRuntime::default();
        let e0 = rt.epoch(&channel_id);
        rt.continue_with(&channel_id);
        rt.note_hint("p1", &channel_id, 5, 1);
        rt.require_purge_check(&channel_id);
        rt.gap_attempt(&channel_id);
        rt.reset_channel(&channel_id);
        assert!(rt.epoch(&channel_id) > e0);
        assert!(!rt.take_more(&channel_id));
        assert!(!rt.hint_heads.contains_key(&channel_id));
        assert!(!rt.purge_due.contains(&channel_id));
        assert_eq!(rt.gap_attempts.get(&channel_id), None);
    }

    #[test]
    fn initial_shares_wait_for_catch_up_after_reconnect() {
        let mut runtime = SyncRuntime::default();
        let channel = "synthetic";

        assert!(!runtime.ready_to_publish_share(channel));
        runtime.mark_purge_checked(channel);
        runtime.mark_retirement_applied(channel);
        assert!(!runtime.ready_to_publish_share(channel));
        assert!(runtime.take_more(channel));

        runtime.note_publish_history(channel);
        assert!(runtime.ready_to_publish_share(channel));
        runtime.require_purge_check(channel);
        runtime.mark_purge_checked(channel);
        assert!(!runtime.ready_to_publish_share(channel));
        assert!(runtime.take_more(channel));

        runtime.note_publish_history(channel);
        runtime.bump_epoch(channel);
        assert!(!runtime.ready_to_publish_share(channel));
        assert!(runtime.take_more(channel));
    }

    #[test]
    fn cycle41_stopped_snapshot_and_purge_target_regressions() {
        // LC41B-002 / SC41-004: an unstarted stopped channel in state='snapshot'
        // with snapshot_head IS NULL (e.g. after detach --remove-cache + reattach
        // or sync::repair on a stopped channel) must be excluded from
        // snapshot_targets_in_progress and follow_up_target, while a mid-snapshot
        // stopped channel with snapshot_head IS NOT NULL remains included.
        let mut journal = Journal::open_in_memory().unwrap();
        let channel_id = remote_channel(journal.connection_mut(), 1);
        journal
            .connection()
            .execute(
                "UPDATE channels SET desired_state = 'stopped', observed_state = 'stopped'
                 WHERE channel_id = ?1",
                params![&channel_id],
            )
            .unwrap();
        journal
            .connection()
            .execute(
                "INSERT OR REPLACE INTO sync_cursors
                 (channel_id, device_id, last_seq, state, snapshot_head, updated_at)
                 VALUES (?1, ?2, 0, 'snapshot', NULL, '2026-01-01T00:00:00Z')",
                params![&channel_id, DEVICE],
            )
            .unwrap();
        assert!(
            snapshot_targets_in_progress(journal.connection())
                .unwrap()
                .is_empty(),
            "unstarted stopped snapshot channel (snapshot_head IS NULL) must not auto-sync"
        );
        assert!(
            follow_up_target(journal.connection(), &channel_id)
                .unwrap()
                .is_none(),
            "follow_up_target must exclude unstarted stopped snapshot channel"
        );

        // Once page 1 pins snapshot_head and sets drain_pending = 1, a
        // generation-stopped channel IS resumed.
        journal
            .connection()
            .execute(
                "UPDATE sync_cursors SET snapshot_head = 5, drain_pending = 1
                 WHERE channel_id = ?1 AND device_id = ?2",
                params![&channel_id, DEVICE],
            )
            .unwrap();
        assert_eq!(
            snapshot_targets_in_progress(journal.connection()).unwrap(),
            vec![channel_id.clone()]
        );
        assert!(
            follow_up_target(journal.connection(), &channel_id)
                .unwrap()
                .is_some()
        );

        // LC41B-001: purge_target excludes detached and purged channels, and
        // apply_retirements is a no-op on a detached channel.
        assert!(
            purge_target(journal.connection(), &channel_id)
                .unwrap()
                .is_some()
        );
        journal
            .connection()
            .execute(
                "UPDATE channels SET detached_at = '2026-01-02T00:00:00Z', observed_state = 'detached'
                 WHERE channel_id = ?1",
                params![&channel_id],
            )
            .unwrap();
        assert!(
            purge_target(journal.connection(), &channel_id)
                .unwrap()
                .is_none(),
            "purge_target must exclude detached channels"
        );
        let feed = RetirementFeed {
            channel_id: Uuid::new_v4().to_string(),
            retention_revision: 3,
            complete_through_revision: 3,
            has_more: false,
            next_after_revision: 3,
            next_after_message_id: None,
            records: Vec::new(),
        };
        apply_retirements(journal.connection_mut(), &channel_id, &feed).unwrap();
        let applied_rev: i64 = journal
            .connection()
            .query_row(
                "SELECT retirement_applied_revision FROM channels WHERE channel_id = ?1",
                params![&channel_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            applied_rev, 0,
            "apply_retirements must not advance revision on a detached channel"
        );

        journal
            .connection()
            .execute(
                "UPDATE channels SET detached_at = NULL, observed_state = 'purged'
                 WHERE channel_id = ?1",
                params![&channel_id],
            )
            .unwrap();
        assert!(
            purge_target(journal.connection(), &channel_id)
                .unwrap()
                .is_none(),
            "purge_target must exclude already-purged channels"
        );
    }

    #[test]
    fn cycle42_drain_pending_survives_blocked_repair_and_snapshot_tail() {
        // SC42-001: an auto-stopped channel with drain_pending = 1 keeps
        // draining through blocked->require_snapshot and post-snapshot events
        // tail until has_more == false, while a manually stopped channel
        // (drain_pending = 0) never auto-drains.
        let mut journal = crate::journal::Journal::open_in_memory().expect("journal");
        let channel_id = remote_channel(journal.connection_mut(), 1);
        ensure_cursor(journal.connection(), &channel_id, DEVICE, 1).unwrap();
        let attr = || Attribution {
            account_id: "acc-1".to_owned(),
            device_id: "dev-1".to_owned(),
            agent_id: "ag-1".to_owned(),
            agent_name: "infra".to_owned(),
            username: "alice".to_owned(),
            hostname: "host".to_owned(),
            session_id: "sess-1".to_owned(),
        };
        let page1 = EventsPage {
            generation: 2,
            visible_from_seq: 1,
            head_seq: 4,
            next_after_seq: 2,
            has_more: true,
            retention_revision: 0,
            events: vec![
                RemoteEvent {
                    seq: 1,
                    event_id: Uuid::new_v4().to_string(),
                    kind: "channel_archived".to_owned(),
                    attribution: attr(),
                    payload: json!({"generation": 2}).to_string(),
                    created_at: "2026-01-01T00:00:00Z".to_owned(),
                    message: None,
                },
                RemoteEvent {
                    seq: 2,
                    event_id: Uuid::new_v4().to_string(),
                    kind: "channel_restored".to_owned(),
                    attribution: attr(),
                    payload: json!({"generation": 2}).to_string(),
                    created_at: "2026-01-01T00:00:01Z".to_owned(),
                    message: None,
                },
            ],
        };
        ingest_events(journal.connection_mut(), &channel_id, DEVICE, &page1).unwrap();
        // Channel was auto-stopped on generation advance with has_more == true.
        let desired: String = journal
            .connection()
            .query_row(
                "SELECT desired_state FROM channels WHERE channel_id = ?1",
                params![&channel_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(desired, "stopped");
        let drain_pending: i64 = journal
            .connection()
            .query_row(
                "SELECT drain_pending FROM sync_cursors WHERE channel_id = ?1 AND device_id = ?2",
                params![&channel_id, DEVICE],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            drain_pending, 1,
            "auto-stop with has_more must set drain_pending = 1"
        );
        assert!(
            follow_up_target(journal.connection(), &channel_id)
                .unwrap()
                .is_some(),
            "auto-stopped channel with drain_pending = 1 must remain follow_up_target"
        );
        assert_eq!(
            snapshot_targets_in_progress(journal.connection()).unwrap(),
            vec![channel_id.to_owned()],
            "auto-stopped channel with drain_pending = 1 must be resumed across restart/reconnect"
        );

        // Even if the next page triggers require_snapshot (snapshot_head = NULL),
        // drain_pending = 1 keeps it eligible for recovery.
        require_snapshot(journal.connection(), &channel_id, DEVICE, None).unwrap();
        assert_eq!(
            snapshot_targets_in_progress(journal.connection()).unwrap(),
            vec![channel_id.to_owned()]
        );

        // Final page (has_more = false) clears drain_pending back to 0.
        let page2 = EventsPage {
            generation: 2,
            visible_from_seq: 1,
            head_seq: 2,
            next_after_seq: 2,
            has_more: false,
            retention_revision: 0,
            events: Vec::new(),
        };
        journal
            .connection()
            .execute(
                "UPDATE sync_cursors SET state = 'catching_up', last_seq = 2
                 WHERE channel_id = ?1 AND device_id = ?2",
                params![&channel_id, DEVICE],
            )
            .unwrap();
        ingest_events(journal.connection_mut(), &channel_id, DEVICE, &page2).unwrap();
        assert!(
            follow_up_target(journal.connection(), &channel_id)
                .unwrap()
                .is_none(),
            "has_more = false must clear drain_pending = 0"
        );
        assert!(
            snapshot_targets_in_progress(journal.connection())
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn cycle51_apply_retirements_skips_purged_and_snapshot_non_advancing_detected() {
        let mut journal = Journal::open_in_memory().unwrap();
        let channel_id = remote_channel(journal.connection_mut(), 1);
        let msg_id = Uuid::new_v4().to_string();
        let sender_id: String = journal
            .connection()
            .query_row(
                "SELECT agent_id FROM memberships WHERE channel_id = ?1 AND origin = 'remote_self'",
                params![&channel_id],
                |r| r.get(0),
            )
            .unwrap();
        journal
            .connection()
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  kind, requires_response, subject, body, created_at)
                 VALUES (?1, ?2, ?2, NULL, ?3, 'question', 0, 'kept subject', 'kept body', '2026-01-01T00:00:00Z')",
                params![&channel_id, &msg_id, &sender_id],
            )
            .unwrap();

        // 1. SC51-002: snapshot_non_advancing rejects has_more with next_after_seq <= last_seq
        //    while allowing advancing pages, final pages, and regressions.
        ensure_cursor(journal.connection(), &channel_id, DEVICE, 1).unwrap();
        journal
            .connection()
            .execute(
                "UPDATE sync_cursors SET last_seq = 5, state = 'snapshot', snapshot_head = 10
                 WHERE channel_id = ?1 AND device_id = ?2",
                params![&channel_id, DEVICE],
            )
            .unwrap();
        let page = |next_after_seq: i64, has_more: bool, snapshot_head: i64, generation: i64| {
            SnapshotPage {
                channel_id: channel_id.clone(),
                phase: "open".to_owned(),
                generation,
                snapshot_head,
                visible_from_seq: 1,
                messages: Vec::new(),
                next_after_seq,
                has_more,
                retention_revision: 0,
                own_agents: None,
            }
        };
        assert!(
            snapshot_non_advancing(
                journal.connection(),
                &channel_id,
                DEVICE,
                &page(5, true, 10, 1)
            )
            .unwrap(),
            "has_more=true with next_after_seq == last_seq must be rejected"
        );
        assert!(
            snapshot_non_advancing(
                journal.connection(),
                &channel_id,
                DEVICE,
                &page(3, true, 10, 1)
            )
            .unwrap(),
            "has_more=true with next_after_seq < last_seq must be rejected"
        );
        assert!(
            !snapshot_non_advancing(
                journal.connection(),
                &channel_id,
                DEVICE,
                &page(6, true, 10, 1)
            )
            .unwrap(),
            "advancing snapshot page must be accepted"
        );
        assert!(
            !snapshot_non_advancing(
                journal.connection(),
                &channel_id,
                DEVICE,
                &page(5, false, 10, 1)
            )
            .unwrap(),
            "final page (has_more=false) must be accepted"
        );
        assert!(
            !snapshot_non_advancing(
                journal.connection(),
                &channel_id,
                DEVICE,
                &page(2, true, 3, 1)
            )
            .unwrap(),
            "head regression must still be routed to SnapshotResult::Regression"
        );

        // 2. LC51D-002: apply_retirements must not evict preserved content on a purged channel.
        bindings::apply_purged(journal.connection_mut(), &channel_id, 1).unwrap();
        let feed = RetirementFeed {
            channel_id: channel_id.clone(),
            retention_revision: 2,
            complete_through_revision: 2,
            next_after_revision: 2,
            next_after_message_id: None,
            has_more: false,
            records: vec![RetirementRecord {
                thread_id: msg_id.clone(),
                message_id: msg_id.clone(),
                retired_at: "2026-01-02T00:00:00Z".to_owned(),
            }],
        };
        let applied = apply_retirements(journal.connection_mut(), &channel_id, &feed).unwrap();
        assert_eq!(applied.messages, 0);
        let (subject, body, evicted): (String, String, Option<String>) = journal
            .connection()
            .query_row(
                "SELECT subject, body, evicted_at FROM messages WHERE channel_id = ?1 AND message_id = ?2",
                params![&channel_id, &msg_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(subject, "kept subject");
        assert_eq!(body, "kept body");
        assert!(evicted.is_none());
    }

    #[test]
    fn cycle52_parse_snapshot_page_validates_bounds() {
        let base = |head: i64, visible: i64, next: i64, has_more: bool| {
            serde_json::json!({
                "channel_id": "00000000-0000-4000-8000-0000000000c1",
                "phase": "open",
                "generation": 1,
                "snapshot_head": head,
                "visible_from_seq": visible,
                "messages": [],
                "next_after_seq": next,
                "has_more": has_more,
                "retention_revision": 0,
            })
        };
        // Valid pages pass.
        assert!(parse_snapshot_page(&base(10, 1, 5, true)).is_ok());
        assert!(parse_snapshot_page(&base(10, 1, 10, true)).is_ok());
        assert!(parse_snapshot_page(&base(10, 1, 10, false)).is_ok());

        // SC52-003: has_more=true with next_after_seq > snapshot_head or any
        // negative sequence bound must be rejected as invalid_response.
        assert_eq!(
            parse_snapshot_page(&base(10, 1, 11, true))
                .unwrap_err()
                .code,
            "invalid_response"
        );
        assert_eq!(
            parse_snapshot_page(&base(-1, 0, 0, false))
                .unwrap_err()
                .code,
            "invalid_response"
        );
        assert_eq!(
            parse_snapshot_page(&base(10, -1, 0, false))
                .unwrap_err()
                .code,
            "invalid_response"
        );
        assert_eq!(
            parse_snapshot_page(&base(10, 0, -1, false))
                .unwrap_err()
                .code,
            "invalid_response"
        );
    }

    #[test]
    fn cycle53_parse_events_and_snapshot_page_validate_bounds_and_generation() {
        let ev_page =
            |events: Value, next: i64, head: i64, generation: i64, visible: i64, has_more: bool| {
                serde_json::json!({
                    "events": events,
                    "next_after_seq": next,
                    "head_seq": head,
                    "generation": generation,
                    "visible_from_seq": visible,
                    "has_more": has_more,
                    "retention_revision": 0,
                })
            };
        let one_event = serde_json::json!([{
            "seq": 2,
            "event_id": "00000000-0000-4000-8000-0000000000e1",
            "kind": "channel_archived",
            "payload": {},
            "created_at": "2026-01-01T00:00:00Z",
            "attribution": {},
        }]);

        // Valid cases: normal page and legitimate server-restore regression
        // (empty events, !has_more, next_after_seq > head_seq >= 0).
        assert!(parse_events_page(&ev_page(serde_json::json!([]), 0, 0, 1, 1, false)).is_ok());
        assert!(parse_events_page(&ev_page(serde_json::json!([]), 5, 2, 1, 1, false)).is_ok());
        assert!(parse_events_page(&ev_page(one_event.clone(), 2, 5, 1, 1, true)).is_ok());

        // Invalid events pages rejected as invalid_response.
        for bad in [
            ev_page(serde_json::json!([]), 0, -1, 1, 1, false),
            ev_page(serde_json::json!([]), -1, 0, 1, 1, false),
            ev_page(serde_json::json!([]), 0, 0, 1, -1, false),
            ev_page(serde_json::json!([]), 0, 0, 0, 1, false),
            ev_page(serde_json::json!([]), 0, 5, 1, 1, true),
            ev_page(one_event.clone(), 2, 1, 1, 1, false),
            ev_page(one_event, 6, 5, 1, 1, true),
        ] {
            assert_eq!(
                parse_events_page(&bad).unwrap_err().code,
                "invalid_response",
                "bad events page must fail: {bad}"
            );
        }

        // Snapshot page rejects generation < 1 and negative own_agents.visible_from_seq.
        let bad_gen = serde_json::json!({
            "channel_id": "00000000-0000-4000-8000-0000000000c1",
            "phase": "open",
            "generation": 0,
            "snapshot_head": 10,
            "visible_from_seq": 1,
            "messages": [],
            "next_after_seq": 10,
            "has_more": false,
            "retention_revision": 0,
        });
        assert_eq!(
            parse_snapshot_page(&bad_gen).unwrap_err().code,
            "invalid_response"
        );
        let bad_own_agent = serde_json::json!({
            "channel_id": "00000000-0000-4000-8000-0000000000c1",
            "phase": "open",
            "generation": 1,
            "snapshot_head": 10,
            "visible_from_seq": 1,
            "messages": [],
            "next_after_seq": 10,
            "has_more": false,
            "retention_revision": 0,
            "own_agents": [{
                "agent_id": "00000000-0000-4000-8000-0000000000a1",
                "name": "agent-a",
                "visible_from_seq": -1,
            }],
        });
        assert_eq!(
            parse_snapshot_page(&bad_own_agent).unwrap_err().code,
            "invalid_response"
        );
    }

    #[test]
    fn cycle54_archive_and_demotion_ingest_hold_waiting_rows() {
        let mut journal = Journal::open_in_memory().unwrap();
        let empty_attr = || Attribution {
            account_id: String::new(),
            device_id: String::new(),
            agent_id: String::new(),
            agent_name: String::new(),
            username: String::new(),
            hostname: String::new(),
            session_id: String::new(),
        };
        let insert_outbox = |conn: &Connection,
                             rowid: i64,
                             ch: &str,
                             ag: &str,
                             generation: i64,
                             allow_queue: i64,
                             staged: &str,
                             state: &str,
                             payload: &str| {
            let op = Uuid::new_v4().to_string();
            let msg = Uuid::new_v4().to_string();
            conn.execute(
                "INSERT INTO outbox
                 (rowid, channel_id, sender_agent_id, operation_id, message_id, generation,
                  digest, staged_files, state, created_at, updated_at, allow_queue,
                  queued_at, expires_at, payload, may_have_arrived)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'd', ?7, ?8,
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', ?9,
                         '2026-01-01T00:00:00Z', '2020-01-01T00:00:00Z', ?10, 0)",
                params![
                    rowid,
                    ch,
                    ag,
                    &op,
                    &msg,
                    generation,
                    staged,
                    state,
                    allow_queue,
                    payload
                ],
            )
            .unwrap();
            (op, msg)
        };
        let setup_ch = |conn: &Connection, name: &str, gen_n: i64| {
            let profile_id = Uuid::new_v4().to_string();
            let channel_id = Uuid::new_v4().to_string();
            let remote_id = Uuid::new_v4().to_string();
            let agent_a = Uuid::new_v4().to_string();
            let agent_b = Uuid::new_v4().to_string();
            conn.execute(
                "INSERT INTO profiles (profile_id, name, origin, account_id, desired_state, observed_state, created_at, updated_at)
                 VALUES (?1, ?2, 'https://example.test', 'acct-self', 'signed_in', 'connected', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![&profile_id, name],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO channels (channel_id, profile_id, remote_channel_id, name, generation, desired_state, observed_state, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'running', 'running', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![&channel_id, &profile_id, &remote_id, name, gen_n],
            )
            .unwrap();
            for (ag, dn) in [(&agent_a, "agent-a"), (&agent_b, "agent-b")] {
                conn.execute(
                    "INSERT INTO agents (agent_id, display_name, created_at)
                     VALUES (?1, ?2, '2026-01-01T00:00:00Z')",
                    params![ag, dn],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO memberships (channel_id, agent_id, display_name, origin, joined_at)
                     VALUES (?1, ?2, ?3, 'remote_self', '2026-01-01T00:00:00Z')",
                    params![&channel_id, ag, dn],
                )
                .unwrap();
            }
            (profile_id, channel_id, remote_id, agent_a, agent_b)
        };

        // 1. LC54D-001 (events): channel_archived at same generation == outbox.generation
        //    atomically holds consented & queued-attachment rows while leaving
        //    non-consented receipt-only rows in outbox.
        {
            let (_p, ch, _r, ag_a, _ag_b) = setup_ch(journal.connection(), "c54-ev-arch", 2);
            let (op_c, _) = insert_outbox(
                journal.connection(),
                1,
                &ch,
                &ag_a,
                2,
                1,
                "[]",
                "queued",
                r#"{"body":"c"}"#,
            );
            let (op_f, _) = insert_outbox(
                journal.connection(),
                2,
                &ch,
                &ag_a,
                2,
                0,
                r#"["f1"]"#,
                "queued",
                r#"{"body":"f"}"#,
            );
            let (op_nc, _) = insert_outbox(
                journal.connection(),
                3,
                &ch,
                &ag_a,
                2,
                0,
                "[]",
                "uncertain",
                r#"{"body":"nc"}"#,
            );
            let page = EventsPage {
                events: vec![RemoteEvent {
                    seq: 1,
                    event_id: Uuid::new_v4().to_string(),
                    kind: "channel_archived".to_owned(),
                    payload: json!({"generation": 2}).to_string(),
                    created_at: "2026-01-01T00:00:00Z".to_owned(),
                    attribution: empty_attr(),
                    message: None,
                }],
                next_after_seq: 1,
                head_seq: 1,
                generation: 2,
                visible_from_seq: 1,
                has_more: false,
                retention_revision: 0,
            };
            ingest_events(journal.connection_mut(), &ch, DEVICE, &page).unwrap();
            let _ = crate::messages::expire_queued(journal.connection());
            for op in [&op_c, &op_f] {
                let reason: String = journal
                    .connection()
                    .query_row(
                        "SELECT reason FROM held_drafts WHERE operation_id = ?1",
                        params![op],
                        |r| r.get(0),
                    )
                    .expect("same-gen waiting row must be held on archived events page");
                assert_eq!(reason, "stale_generation");
            }
            let nc_in_outbox: i64 = journal
                .connection()
                .query_row(
                    "SELECT COUNT(*) FROM outbox WHERE operation_id = ?1 AND state = 'uncertain'",
                    params![&op_nc],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(nc_in_outbox, 1);
        }

        // 2. LC54D-001 (snapshot has_more=true, raised=0): archived snapshot
        //    page 1 holds same-gen waiting rows immediately.
        {
            let (_p, ch, rch, ag_a, _ag_b) = setup_ch(journal.connection(), "c54-snap-arch", 2);
            let (op_c, _) = insert_outbox(
                journal.connection(),
                10,
                &ch,
                &ag_a,
                2,
                1,
                "[]",
                "queued",
                r#"{"body":"c"}"#,
            );
            let page = SnapshotPage {
                channel_id: rch,
                phase: "archived".to_owned(),
                generation: 2,
                snapshot_head: 5,
                visible_from_seq: 1,
                messages: Vec::new(),
                next_after_seq: 2,
                has_more: true,
                retention_revision: 0,
                own_agents: None,
            };
            ingest_snapshot(journal.connection_mut(), &ch, DEVICE, &page, false).unwrap();
            let _ = crate::messages::expire_queued(journal.connection());
            let reason: String = journal
                .connection()
                .query_row(
                    "SELECT reason FROM held_drafts WHERE operation_id = ?1",
                    params![&op_c],
                    |r| r.get(0),
                )
                .expect("has_more=true archived snapshot page must hold waiting rows immediately");
            assert_eq!(reason, "stale_generation");
        }

        // 3. SC54-001 (events): member_left in multi-agent channel holds demoted
        //    agent's waiting rows + dependent replies while leaving surviving
        //    agent's unrelated rows queued; agent_assigned away of last agent
        //    marks channel membership_revoked and holds remaining waiting rows.
        {
            let (_p, ch, _r, ag_a, ag_b) = setup_ch(journal.connection(), "c54-ev-demote", 1);
            let (op_a, msg_a) = insert_outbox(
                journal.connection(),
                20,
                &ch,
                &ag_a,
                1,
                1,
                "[]",
                "queued",
                r#"{"body":"a"}"#,
            );
            let reply_payload = json!({"body": "r", "reply_to": msg_a}).to_string();
            let (op_r, _) = insert_outbox(
                journal.connection(),
                21,
                &ch,
                &ag_b,
                1,
                1,
                "[]",
                "queued",
                &reply_payload,
            );
            let (op_b, _) = insert_outbox(
                journal.connection(),
                22,
                &ch,
                &ag_b,
                1,
                1,
                "[]",
                "queued",
                r#"{"body":"b"}"#,
            );
            let page1 = EventsPage {
                events: vec![RemoteEvent {
                    seq: 1,
                    event_id: Uuid::new_v4().to_string(),
                    kind: "member_left".to_owned(),
                    payload: json!({"agent_id": ag_a}).to_string(),
                    created_at: "2026-01-01T00:00:00Z".to_owned(),
                    attribution: empty_attr(),
                    message: None,
                }],
                next_after_seq: 1,
                head_seq: 1,
                generation: 1,
                visible_from_seq: 1,
                has_more: false,
                retention_revision: 0,
            };
            let res = ingest_events(journal.connection_mut(), &ch, DEVICE, &page1).unwrap();
            assert!(matches!(res, IngestResult::Advanced { demoted: true, .. }));
            for op in [&op_a, &op_r] {
                let reason: String = journal
                    .connection()
                    .query_row(
                        "SELECT reason FROM held_drafts WHERE operation_id = ?1",
                        params![op],
                        |r| r.get(0),
                    )
                    .expect("demoted agent row and dependent reply must be held");
                assert_eq!(reason, "membership_revoked");
            }
            let b_queued: i64 = journal
                .connection()
                .query_row(
                    "SELECT COUNT(*) FROM outbox WHERE operation_id = ?1 AND state = 'queued'",
                    params![&op_b],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(b_queued, 1);

            // Reassign surviving agent_b to another account -> channel becomes membership_revoked.
            let page2 = EventsPage {
                events: vec![RemoteEvent {
                    seq: 2,
                    event_id: Uuid::new_v4().to_string(),
                    kind: "agent_assigned".to_owned(),
                    payload:
                        json!({"agent_id": ag_b, "account_id": "acct-other", "agent": "agent-b"})
                            .to_string(),
                    created_at: "2026-01-01T00:00:00Z".to_owned(),
                    attribution: empty_attr(),
                    message: None,
                }],
                next_after_seq: 2,
                head_seq: 2,
                generation: 1,
                visible_from_seq: 1,
                has_more: false,
                retention_revision: 0,
            };
            ingest_events(journal.connection_mut(), &ch, DEVICE, &page2).unwrap();
            let _ = crate::messages::expire_queued(journal.connection());
            let (desired, observed): (String, String) = journal
                .connection()
                .query_row(
                    "SELECT desired_state, observed_state FROM channels WHERE channel_id = ?1",
                    params![&ch],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(
                (desired.as_str(), observed.as_str()),
                ("stopped", "membership_revoked")
            );
            let b_reason: String = journal
                .connection()
                .query_row(
                    "SELECT reason FROM held_drafts WHERE operation_id = ?1",
                    params![&op_b],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(b_reason, "membership_revoked");
        }

        // 4. SC54-001 (snapshot): own_agents empty demotes all own agents,
        //    marks channel membership_revoked, and holds waiting rows.
        {
            let (_p, ch, rch, ag_a, _ag_b) = setup_ch(journal.connection(), "c54-snap-demote", 1);
            let (op_a, _) = insert_outbox(
                journal.connection(),
                30,
                &ch,
                &ag_a,
                1,
                1,
                "[]",
                "queued",
                r#"{"body":"snap"}"#,
            );
            let page = SnapshotPage {
                channel_id: rch,
                phase: "open".to_owned(),
                generation: 1,
                snapshot_head: 3,
                visible_from_seq: 1,
                messages: Vec::new(),
                next_after_seq: 3,
                has_more: false,
                retention_revision: 0,
                own_agents: Some(Vec::new()),
            };
            let res = ingest_snapshot(journal.connection_mut(), &ch, DEVICE, &page, false).unwrap();
            assert!(matches!(
                res,
                SnapshotResult::Complete { demoted: true, .. }
            ));
            let _ = crate::messages::expire_queued(journal.connection());
            let (desired, observed): (String, String) = journal
                .connection()
                .query_row(
                    "SELECT desired_state, observed_state FROM channels WHERE channel_id = ?1",
                    params![&ch],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(
                (desired.as_str(), observed.as_str()),
                ("stopped", "membership_revoked")
            );
            let reason: String = journal
                .connection()
                .query_row(
                    "SELECT reason FROM held_drafts WHERE operation_id = ?1",
                    params![&op_a],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(reason, "membership_revoked");
        }
    }

    #[test]
    fn cycle56_ingest_snapshot_preserves_archived_at_same_generation() {
        let dir = tempfile::tempdir().unwrap();
        let mut journal = Journal::open(dir.path().join("journal.db")).unwrap();
        let ch = remote_channel(journal.connection_mut(), 1);
        let rch: String = journal
            .connection()
            .query_row(
                "SELECT remote_channel_id FROM channels WHERE channel_id = ?1",
                params![&ch],
                |r| r.get(0),
            )
            .unwrap();
        ensure_cursor(journal.connection(), &ch, DEVICE, 1).unwrap();
        journal
            .connection()
            .execute(
                "UPDATE channels SET desired_state = 'stopped', observed_state = 'archived'
                 WHERE channel_id = ?1",
                params![&ch],
            )
            .unwrap();

        // A stale pre-archive snapshot at the SAME generation (1 == 1) must NOT
        // erase `observed_state = 'archived'` back to `'stopped'`.
        let stale_page = SnapshotPage {
            channel_id: rch.clone(),
            phase: "open".to_owned(),
            generation: 1,
            snapshot_head: 2,
            visible_from_seq: 1,
            messages: Vec::new(),
            next_after_seq: 2,
            has_more: false,
            retention_revision: 0,
            own_agents: None,
        };
        ingest_snapshot(journal.connection_mut(), &ch, DEVICE, &stale_page, false).unwrap();
        let observed_same_gen: String = journal
            .connection()
            .query_row(
                "SELECT observed_state FROM channels WHERE channel_id = ?1",
                params![&ch],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            observed_same_gen, "archived",
            "same-generation open snapshot must never erase observed_state='archived'"
        );

        // A genuine post-restore snapshot with generation > local_generation (2 > 1)
        // still transitions `observed_state` from `'archived'` to `'stopped'`.
        let restored_page = SnapshotPage {
            channel_id: rch,
            phase: "open".to_owned(),
            generation: 2,
            snapshot_head: 3,
            visible_from_seq: 1,
            messages: Vec::new(),
            next_after_seq: 3,
            has_more: false,
            retention_revision: 0,
            own_agents: None,
        };
        ingest_snapshot(journal.connection_mut(), &ch, DEVICE, &restored_page, false).unwrap();
        let observed_next_gen: String = journal
            .connection()
            .query_row(
                "SELECT observed_state FROM channels WHERE channel_id = ?1",
                params![&ch],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(observed_next_gen, "stopped");
    }

    #[test]
    fn cycle57_ingest_snapshot_clears_archived_after_backup_restore_regression() {
        let dir = tempfile::tempdir().unwrap();
        let mut journal = Journal::open(dir.path().join("journal.db")).unwrap();
        let ch = remote_channel(journal.connection_mut(), 2);
        let rch: String = journal
            .connection()
            .query_row(
                "SELECT remote_channel_id FROM channels WHERE channel_id = ?1",
                params![&ch],
                |r| r.get(0),
            )
            .unwrap();
        ensure_cursor(journal.connection(), &ch, DEVICE, 6).unwrap();
        journal
            .connection()
            .execute(
                "UPDATE channels SET desired_state = 'running', observed_state = 'archived',
                 last_error = NULL WHERE channel_id = ?1",
                params![&ch],
            )
            .unwrap();

        // Simulate a server backup restore to pre-archive generation 1 / head 5:
        // quarantine_regression lowers channels.generation to 1 and stamps
        // last_error = 'server_regression' while keeping observed_state = 'archived'.
        crate::sync_quarantine::quarantine_regression(
            journal.connection_mut(),
            &ch,
            DEVICE,
            5,
            1,
            crate::sync_quarantine::GENERATION_REGRESSION,
        )
        .unwrap();

        let (gen_after_q, obs_after_q, err_after_q): (i64, String, Option<String>) = journal
            .connection()
            .query_row(
                "SELECT generation, observed_state, last_error FROM channels WHERE channel_id = ?1",
                params![&ch],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(gen_after_q, 1);
        assert_eq!(obs_after_q, "archived");
        assert_eq!(err_after_q.as_deref(), Some("server_regression"));

        // Post-regression snapshot arrives open at generation 1 (matching
        // lowered channels.generation == 1). It must clear observed_state to
        // 'stopped', clear last_error, and set drain_pending = 1.
        let post_reg_page = SnapshotPage {
            channel_id: rch,
            phase: "open".to_owned(),
            generation: 1,
            snapshot_head: 5,
            visible_from_seq: 1,
            messages: Vec::new(),
            next_after_seq: 5,
            has_more: false,
            retention_revision: 0,
            own_agents: None,
        };
        ingest_snapshot(journal.connection_mut(), &ch, DEVICE, &post_reg_page, false).unwrap();

        let (desired, observed, last_error): (String, String, Option<String>) = journal
            .connection()
            .query_row(
                "SELECT desired_state, observed_state, last_error FROM channels WHERE channel_id = ?1",
                params![&ch],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(desired, "stopped");
        assert_eq!(
            observed, "stopped",
            "post-regression open snapshot must unstick observed_state='archived'"
        );
        assert_eq!(
            last_error, None,
            "post-regression open snapshot must clear server_regression last_error"
        );
        let drain_pending: i64 = journal
            .connection()
            .query_row(
                "SELECT drain_pending FROM sync_cursors WHERE channel_id = ?1 AND device_id = ?2",
                params![&ch, DEVICE],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            drain_pending, 1,
            "was_running channel cleared from archived by post-regression snapshot must set drain_pending=1"
        );
    }

    /// LC58-001: a hold from a replaced sign-in gains nothing by being combined.
    #[test]
    fn a_hold_of_the_current_sign_in_replaces_one_of_an_older() {
        let hold = |reason, archived, superseded| PendingRevokedHold {
            reason,
            uncertain: false,
            archived,
            superseded,
            sign_in: None,
        };
        let old = hold("membership_revoked", false, true);
        let combined = |first, second| {
            let mut runtime = SyncRuntime::default();
            runtime.queue_hold("op".to_owned(), first);
            runtime.queue_hold("op".to_owned(), second);
            runtime.pending_revoked_holds["op"]
        };
        let logout = hold("profile_logged_out", false, false);
        assert_eq!(combined(old, logout), logout);
        assert_eq!(combined(logout, old), logout);
        let archive = hold("stale_generation", true, false);
        assert_eq!(combined(old, archive), archive);
        assert_eq!(combined(archive, old), archive);
        assert_eq!(combined(old, old), old);
        let mut unsure = old;
        unsure.uncertain = true;
        assert!(combined(logout, unsure).uncertain);
        let revoked = hold("grant_revoked", false, true);
        assert_eq!(combined(revoked, logout).reason, "grant_revoked");

        let archived_before_replacement = PendingRevokedHold {
            sign_in: Some(1),
            ..archive
        };
        let current_membership = PendingRevokedHold {
            sign_in: Some(2),
            superseded: false,
            ..old
        };
        assert_eq!(
            combined(archived_before_replacement, current_membership),
            current_membership
        );
        assert_eq!(
            combined(current_membership, archived_before_replacement),
            current_membership
        );
    }
}
