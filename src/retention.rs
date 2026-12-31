//! Retention eligibility and preview (F-044).
//!
//! One pure engine is shared by the server preview and the daemon's local
//! preview. It reads an ordered thread model and a set of named exclusion
//! facts; it never reads a stored thread-state column. A thread is a candidate
//! only when every message committed strictly before the cutoff and at or
//! below the high-water sequence fixed at preview time, and its state derived
//! by [`crate::threads::derive_state`] is `resolved` (or it is a standalone
//! informational message). Every exclusion is reported with its named reason
//! and a count, so an operator sees why older work stays.
//!
//! Server time is authoritative (S8-R5). The server adapter compares
//! `messages.created_at`, which is the server-assigned commit time. The local
//! adapter compares the local `message_published` event's `created_at`, which
//! the ingest copies from that same server value, because a locally authored
//! `messages.created_at` can hold a device time until the server copy arrives.
//! A message with no published event has no confirmed server time and is never
//! eligible. A client-supplied time never decides eligibility; the preview
//! resolves a relative age once with the injected server clock.
//!
//! Reclaimable bytes count each unique blob or cache file once and only when
//! no retained message references it. A file name, subject or body never enters
//! the count, and the preview stores only a digest of the eligible thread IDs.

use crate::domain::ErrorBody;
use crate::threads::{self, QUESTION, ThreadMessage, ThreadState};
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The largest relative age a preview accepts (100 years). It bounds a caller
/// supplied age so a typo cannot request an unbounded scan.
pub const MAX_OLDER_THAN_SECONDS: u64 = 3_155_760_000;
/// A local preview ticket lives for fifteen minutes.
pub const LOCAL_PREVIEW_TTL_SECONDS: u64 = 900;
/// The serialized bound of one in-memory local preview (64 KiB).
pub const LOCAL_PREVIEW_BOUND_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetentionScope {
    Local,
    Server,
}

/// Every named exclusion reason, in reporting order. Pinned and disputed work
/// are reserved at zero because no such table exists; `active_duty` and
/// `referenced_file` are reserved for the documented channel-level and
/// unique-blob cases and are counted zero for threads.
pub const REASONS: &[&str] = &[
    "legal_hold",
    "recent_activity",
    "open",
    "acknowledged",
    "waiting_clarification",
    "blocked",
    "answered",
    "pinned",
    "disputed",
    "active_claim",
    "effect_in_progress",
    "effect_uncertain",
    "active_transfer",
    "unexpired_preview",
    "override_scope",
    "handover_ref",
    "handover_evidence",
    "active_duty",
    "requester_departed",
    "referenced_file",
    "queued_work",
    "uncertain_work",
    "held_draft",
    "draft",
    "spool_file",
    "local_only_history",
];

/// One committed message as the eligibility engine sees it. `seq` is the
/// channel event sequence of its `message_published` event and `created_at` is
/// the server-assigned commit time of that event (or the message row on the
/// server). `time_confirmed` is false when no server-confirmed commit time
/// exists; such a message is never eligible.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetentionMessage {
    pub message_id: String,
    pub thread_id: String,
    pub parent_id: Option<String>,
    pub seq: i64,
    pub kind: String,
    pub status_blocked: bool,
    pub requires_response: bool,
    pub sender_agent_id: String,
    pub account_id: String,
    pub created_at: String,
    pub time_confirmed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetentionThread {
    pub thread_id: String,
    /// Ordered by committed event sequence.
    pub messages: Vec<RetentionMessage>,
}

/// One file that could be reclaimed. `key` is the unique blob, spool or cache
/// identifier and is never reported; two messages sharing one key count the
/// bytes once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetentionAttachment {
    pub key: String,
    pub size_bytes: u64,
    pub thread_id: String,
}

/// Named exclusion facts. Every set carries thread IDs, never content.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RetentionFacts {
    pub legal_hold: bool,
    pub active_claims: BTreeSet<String>,
    pub effects_in_progress: BTreeSet<String>,
    pub effects_uncertain: BTreeSet<String>,
    pub active_transfers: BTreeSet<String>,
    pub unexpired_previews: BTreeSet<String>,
    pub override_scope: BTreeSet<String>,
    pub handover_refs: BTreeSet<String>,
    /// A local resolution cites a verified attachment, or a local handover
    /// event names the thread's work. The server's current-handover state is
    /// not local, so this is deliberately conservative (S8-R2).
    pub handover_evidence: BTreeSet<String>,
    pub requester_departed: BTreeSet<String>,
    pub queued_work: BTreeSet<String>,
    pub uncertain_work: BTreeSet<String>,
    pub held_drafts: BTreeSet<String>,
    pub drafts: BTreeSet<String>,
    pub spool_files: BTreeSet<String>,
    pub local_only_history: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetentionInput {
    pub scope: RetentionScope,
    pub cutoff: String,
    pub high_water_seq: i64,
    pub threads: Vec<RetentionThread>,
    pub facts: RetentionFacts,
    pub attachments: Vec<RetentionAttachment>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RetentionCounts {
    pub threads: i64,
    pub messages: i64,
    pub attachments: i64,
    pub bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetentionResult {
    pub eligible_threads: Vec<String>,
    pub counts: RetentionCounts,
    pub reasons: Vec<(&'static str, i64)>,
    pub digest: String,
    pub empty: bool,
    /// The cutoff and high-water mark the decision was made against, echoed in
    /// the preview so a caller never reconstructs them.
    pub cutoff: String,
    pub high_water_seq: i64,
}

/// The 64-character SHA-256 hex digest binding the exact eligible thread set.
pub fn eligible_digest(thread_ids: &[String]) -> String {
    let mut sorted: Vec<&str> = thread_ids.iter().map(String::as_str).collect();
    sorted.sort_unstable();
    let mut hasher = Sha256::new();
    for (index, id) in sorted.iter().enumerate() {
        if index > 0 {
            hasher.update(b"\n");
        }
        hasher.update(id.as_bytes());
    }
    let digest = hasher.finalize();
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn thread_message(message: &RetentionMessage) -> ThreadMessage {
    ThreadMessage {
        message_id: message.message_id.clone(),
        parent_id: message.parent_id.clone(),
        thread_id: message.thread_id.clone(),
        sender_agent_id: message.sender_agent_id.clone(),
        recipient_agent_id: None,
        kind: message.kind.clone(),
        subject: if message.status_blocked {
            crate::threads::STATUS_BLOCKED.to_owned()
        } else {
            String::new()
        },
        account_id: message.account_id.clone(),
        visible: true,
    }
}

/// A standalone informational thread is one message that is not a question,
/// requires no reply and has no replies. An answer never stands alone: the rest
/// of its thread cannot be read here, so nobody knows whether it is over.
fn standalone_informational(thread: &RetentionThread) -> bool {
    thread.messages.len() == 1
        && thread.messages[0].kind != QUESTION
        && !thread.messages[0].requires_response
        && thread.messages[0].parent_id.is_none()
}

fn state_reason(state: ThreadState) -> &'static str {
    match state {
        ThreadState::Open => "open",
        ThreadState::Acknowledged => "acknowledged",
        ThreadState::WaitingForClarification => "waiting_clarification",
        ThreadState::Blocked => "blocked",
        ThreadState::Answered => "answered",
        ThreadState::Resolved => "resolved",
    }
}

fn first_barrier(
    facts: &RetentionFacts,
    scope: RetentionScope,
    thread_id: &str,
) -> Option<&'static str> {
    let checks: [(&str, &BTreeSet<String>, &'static str); 8] = [
        ("claim", &facts.active_claims, "active_claim"),
        ("effect", &facts.effects_in_progress, "effect_in_progress"),
        ("uncertain", &facts.effects_uncertain, "effect_uncertain"),
        ("transfer", &facts.active_transfers, "active_transfer"),
        ("preview", &facts.unexpired_previews, "unexpired_preview"),
        ("override", &facts.override_scope, "override_scope"),
        ("handover", &facts.handover_refs, "handover_ref"),
        ("departed", &facts.requester_departed, "requester_departed"),
    ];
    for (_label, set, reason) in checks {
        if set.contains(thread_id) {
            return Some(reason);
        }
    }
    if scope == RetentionScope::Local {
        for (set, reason) in [
            (&facts.queued_work, "queued_work"),
            (&facts.uncertain_work, "uncertain_work"),
            (&facts.held_drafts, "held_draft"),
            (&facts.drafts, "draft"),
            (&facts.spool_files, "spool_file"),
            (&facts.handover_evidence, "handover_evidence"),
            (&facts.local_only_history, "local_only_history"),
        ] {
            if set.contains(thread_id) {
                return Some(reason);
            }
        }
    }
    None
}

/// Evaluate one preview. This is the only eligibility decision in the product:
/// the server and the daemon both call it with their own adapter's facts.
pub fn evaluate(input: &RetentionInput) -> RetentionResult {
    let mut counts = RetentionCounts::default();
    let mut reasons: BTreeMap<&'static str, i64> =
        REASONS.iter().map(|reason| (*reason, 0)).collect();
    let mut eligible: Vec<String> = Vec::new();
    let mut eligible_set: BTreeSet<String> = BTreeSet::new();

    for thread in &input.threads {
        let reason = if input.facts.legal_hold {
            Some("legal_hold")
        } else if thread
            .messages
            .iter()
            .any(|message| recent_message(message, input.high_water_seq, &input.cutoff))
        {
            Some("recent_activity")
        } else if !standalone_informational(thread) {
            let ordered: Vec<ThreadMessage> = thread.messages.iter().map(thread_message).collect();
            let state = threads::derive_state(&ordered);
            if state != ThreadState::Resolved {
                Some(state_reason(state))
            } else {
                first_barrier(&input.facts, input.scope, &thread.thread_id)
            }
        } else {
            first_barrier(&input.facts, input.scope, &thread.thread_id)
        };
        match reason {
            Some(reason) => {
                if let Some(count) = reasons.get_mut(reason) {
                    *count += 1;
                }
            }
            None => {
                counts.threads += 1;
                counts.messages += thread.messages.len() as i64;
                eligible_set.insert(thread.thread_id.clone());
                eligible.push(thread.thread_id.clone());
            }
        }
    }

    // A unique file counts once, and only when every message referencing it is
    // in an eligible thread.
    let mut files: BTreeMap<&str, (u64, bool)> = BTreeMap::new();
    for attachment in &input.attachments {
        let entry = files
            .entry(attachment.key.as_str())
            .or_insert((attachment.size_bytes, true));
        if !eligible_set.contains(&attachment.thread_id) {
            entry.1 = false;
        }
    }
    for (_key, (size, reclaimable)) in files {
        if reclaimable {
            counts.attachments += 1;
            counts.bytes += size;
        }
    }

    let digest = eligible_digest(&eligible);
    let empty = eligible.is_empty();
    RetentionResult {
        eligible_threads: eligible,
        counts,
        reasons: REASONS
            .iter()
            .map(|reason| (*reason, reasons.get(reason).copied().unwrap_or(0)))
            .collect(),
        digest,
        empty,
        cutoff: input.cutoff.clone(),
        high_water_seq: input.high_water_seq,
    }
}

fn recent_message(message: &RetentionMessage, high_water_seq: i64, cutoff: &str) -> bool {
    !message.time_confirmed
        || message.seq > high_water_seq
        || is_at_or_after_cutoff(&message.created_at, cutoff)
}

/// Parse a UTC RFC3339 timestamp with optional fractional seconds into
/// `(whole_seconds, nanoseconds)`. Returns `None` for malformed values.
fn parse_utc_nanos(text: &str) -> Option<(i64, u32)> {
    let body = text.strip_suffix('Z')?;
    let (whole, nanos) = match body.split_once('.') {
        Some((prefix, frac)) => {
            if frac.is_empty() || !frac.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            let mut scaled = 0u32;
            for (index, byte) in frac.bytes().take(9).enumerate() {
                let digit = u32::from(byte - b'0');
                let scale = 10u32.pow(8 - index as u32);
                scaled += digit * scale;
            }
            (prefix, scaled)
        }
        None => (body, 0),
    };
    let seconds = crate::server::sessions::parse_rfc3339_seconds(&format!("{whole}Z"))?;
    Some((seconds, nanos))
}

/// True when `created_at` is at or after `cutoff` (or cannot be parsed, failing
/// conservatively so unparseable timestamps are never deleted).
fn is_at_or_after_cutoff(created_at: &str, cutoff: &str) -> bool {
    let Some(created) = parse_utc_nanos(created_at) else {
        return true;
    };
    let Some(limit) = parse_utc_nanos(cutoff) else {
        return true;
    };
    created >= limit
}

/// Normalize an explicit `--before` UTC instant to the server's stored form
/// (`YYYY-MM-DDTHH:MM:SSZ`). Anything else is refused before any read.
pub fn normalize_cutoff(before: &str) -> Option<String> {
    crate::server::sessions::parse_rfc3339_seconds(before)?;
    Some(before.to_owned())
}

/// Resolve a relative age once at preview time with the injected clock.
pub fn cutoff_from_age(now: SystemTime, seconds: u64) -> String {
    let base = now
        .checked_sub(Duration::from_secs(seconds))
        .unwrap_or(UNIX_EPOCH);
    crate::server::events::rfc3339_utc(base)
}

/// Parse a bounded relative age such as `90d`, `12h`, `30m` or `45s`. A plain
/// number is seconds. Zero and values above [`MAX_OLDER_THAN_SECONDS`] are
/// refused so a typo cannot request an unbounded scan.
pub fn parse_age_seconds(text: &str) -> Option<u64> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let (digits, multiplier) = match text.as_bytes().last().copied()? {
        b's' => (&text[..text.len() - 1], 1u64),
        b'm' => (&text[..text.len() - 1], 60u64),
        b'h' => (&text[..text.len() - 1], 3_600u64),
        b'd' => (&text[..text.len() - 1], 86_400u64),
        b'w' => (&text[..text.len() - 1], 604_800u64),
        b'0'..=b'9' => (text, 1u64),
        _ => return None,
    };
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let value: u64 = digits.parse().ok()?;
    let seconds = value.checked_mul(multiplier)?;
    if seconds == 0 || seconds > MAX_OLDER_THAN_SECONDS {
        return None;
    }
    Some(seconds)
}

/// The shortest exact text that `parse_age_seconds` reads as this age.
pub fn age_text(seconds: i64) -> String {
    let seconds = seconds.max(0);
    for (unit, name) in [(86_400, 'd'), (3_600, 'h'), (60, 'm')] {
        if seconds % unit == 0 {
            return format!("{}{name}", seconds / unit);
        }
    }
    format!("{seconds}s")
}

/// Format a UTC instant in the host's local time. The preview reports both so
/// an operator does not mistake a UTC boundary for a local one. Platforms that
/// cannot expose a local zone return `None`; the caller then shows UTC only.
#[cfg(unix)]
pub fn local_cutoff(utc: &str) -> Option<String> {
    let seconds = crate::server::sessions::parse_rfc3339_seconds(utc)?;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let time = seconds as libc::time_t;
    let result = unsafe { libc::localtime_r(&time, &mut tm) };
    if result.is_null() {
        return None;
    }
    let offset = tm.tm_gmtoff;
    let sign = if offset < 0 { '-' } else { '+' };
    let absolute = offset.unsigned_abs();
    Some(format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}{}{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec,
        sign,
        absolute / 3600,
        (absolute % 3600) / 60
    ))
}

#[cfg(windows)]
pub fn local_cutoff(utc: &str) -> Option<String> {
    use windows_sys::Win32::Foundation::SYSTEMTIME;
    use windows_sys::Win32::System::Time::SystemTimeToTzSpecificLocalTime;

    let bytes = utc.as_bytes();
    if bytes.len() != 20 {
        return None;
    }
    let parse =
        |range: std::ops::Range<usize>| -> Option<u16> { utc.get(range)?.parse::<u16>().ok() };
    let utc_time = SYSTEMTIME {
        wYear: parse(0..4)?,
        wMonth: parse(5..7)?,
        wDayOfWeek: 0,
        wDay: parse(8..10)?,
        wHour: parse(11..13)?,
        wMinute: parse(14..16)?,
        wSecond: parse(17..19)?,
        wMilliseconds: 0,
    };
    let mut local: SYSTEMTIME = unsafe { std::mem::zeroed() };
    let ok = unsafe { SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc_time, &mut local) };
    if ok == 0 {
        return None;
    }
    Some(format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        local.wYear, local.wMonth, local.wDay, local.wHour, local.wMinute, local.wSecond
    ))
}

#[cfg(not(any(unix, windows)))]
pub fn local_cutoff(_utc: &str) -> Option<String> {
    None
}

/// A bounded, content-free estimate for the terminal. It is a heuristic, never
/// a promise: one second per 500 messages and one per 50 MiB.
pub fn estimated_delay_seconds(counts: &RetentionCounts) -> i64 {
    let message_seconds = (counts.messages + 499) / 500;
    let byte_seconds = ((counts.bytes + 49 * 1024 * 1024) / (50 * 1024 * 1024)) as i64;
    (message_seconds + byte_seconds).max(0)
}

fn journal_error() -> ErrorBody {
    ErrorBody::new(
        "journal_error",
        false,
        "The local journal could not be read for the retention preview.",
    )
}

fn stale_preview() -> ErrorBody {
    ErrorBody::new(
        "stale_preview",
        false,
        "The local preview expired or changed; run the preview again.",
    )
    .with_details(serde_json::json!({"reason": "expired"}))
}

/// Read one channel's ordered threads and exclusion facts from the local
/// journal inside one read transaction. Server-side barriers that the local
/// journal does not mirror (transfers, previews, overrides) are reported zero
/// here; the server preview is authoritative for server scope.
pub fn local_preview(
    connection: &Connection,
    channel_id: &str,
    cutoff: &str,
    attachments_only: bool,
) -> Result<RetentionResult, ErrorBody> {
    local_preview_inner(connection, channel_id, cutoff, None, attachments_only)
}

/// Recompute a local preview at the high-water sequence recorded when the
/// operator previewed, so a later event cannot change the decision.
pub fn local_preview_at(
    connection: &Connection,
    channel_id: &str,
    cutoff: &str,
    high_water_seq: i64,
    attachments_only: bool,
) -> Result<RetentionResult, ErrorBody> {
    local_preview_inner(
        connection,
        channel_id,
        cutoff,
        Some(high_water_seq),
        attachments_only,
    )
}

fn local_preview_inner(
    connection: &Connection,
    channel_id: &str,
    cutoff: &str,
    bounded_high_water_seq: Option<i64>,
    attachments_only: bool,
) -> Result<RetentionResult, ErrorBody> {
    let transaction = connection
        .unchecked_transaction()
        .map_err(|_| journal_error())?;
    let local_channel: i64 = transaction
        .query_row(
            "SELECT remote_channel_id IS NULL FROM channels WHERE channel_id = ?1",
            params![channel_id],
            |row| row.get(0),
        )
        .map_err(|_| journal_error())?;
    let high_water_seq: i64 = match bounded_high_water_seq {
        Some(high_water_seq) => high_water_seq,
        None => transaction
            .query_row(
                "SELECT COALESCE(MAX(sequence), 0) FROM events WHERE channel_id = ?1",
                params![channel_id],
                |row| row.get(0),
            )
            .map_err(|_| journal_error())?,
    };

    // The recent-activity rule runs before the local thread and attachment
    // barriers. If every potentially confirmed time is later than the cutoff,
    // the result needs only a thread count. Leave same-second timestamps to
    // the full comparison, which handles fractional seconds.
    if let Some(cutoff_seconds) = cutoff.get(..19)
        && parse_utc_nanos(cutoff).is_some()
    {
        let possible_candidate: bool = if local_channel == 0 {
            transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM events
                 WHERE channel_id = ?1 AND kind = 'message_published' AND sequence <= ?2
                   AND substr(created_at, 1, 19) <= ?3)",
                params![channel_id, high_water_seq, cutoff_seconds],
                |row| row.get(0),
            )
        } else {
            transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM messages
                 WHERE channel_id = ?1 AND evicted_at IS NULL
                   AND substr(created_at, 1, 19) <= ?2)",
                params![channel_id, cutoff_seconds],
                |row| row.get(0),
            )
        }
        .map_err(|_| journal_error())?;
        if !possible_candidate {
            let count: i64 = transaction
                .query_row(
                    "SELECT COUNT(DISTINCT thread_id)
                 FROM messages WHERE channel_id = ?1 AND evicted_at IS NULL",
                    params![channel_id],
                    |row| row.get(0),
                )
                .map_err(|_| journal_error())?;
            transaction.commit().map_err(|_| journal_error())?;
            return Ok(RetentionResult {
                eligible_threads: Vec::new(),
                counts: RetentionCounts::default(),
                reasons: REASONS
                    .iter()
                    .map(|reason| {
                        (
                            *reason,
                            if *reason == "recent_activity" {
                                count
                            } else {
                                0
                            },
                        )
                    })
                    .collect(),
                digest: eligible_digest(&[]),
                empty: true,
                cutoff: cutoff.to_owned(),
                high_water_seq,
            });
        }
    }

    // Look up the earliest visible publication for each message with the
    // message-event index. Keep message data only for threads that can pass
    // the time barrier. A recent reply excludes its entire thread.
    let mut threads = Vec::new();
    let mut recent_threads = 0i64;
    {
        let mut statement = transaction
            .prepare(
                "SELECT m.thread_id, m.message_id, m.parent_id, m.sender_agent_id,
                    m.kind, m.requires_response, m.created_at, m.actor_account_id,
                    m.kind = 'status' AND m.subject = 'blocked', p.sequence, p.created_at
             FROM messages m
             LEFT JOIN events p ON p.channel_id = m.channel_id AND p.sequence = (
               SELECT e.sequence FROM events e INDEXED BY events_by_message
               WHERE e.channel_id = m.channel_id AND e.kind = 'message_published'
                 AND json_extract(e.payload, '$.message_id') = +m.message_id AND e.sequence <= ?2
               ORDER BY e.sequence LIMIT 1
             )
             WHERE m.channel_id = ?1 AND m.evicted_at IS NULL
             ORDER BY m.thread_id, m.message_id",
            )
            .map_err(|_| journal_error())?;
        let mut rows = statement
            .query(params![channel_id, high_water_seq])
            .map_err(|_| journal_error())?;
        let mut current: Option<RetentionThread> = None;
        let mut recent = false;
        let mut finish = |mut thread: RetentionThread, recent| {
            if recent {
                recent_threads += 1;
            } else {
                thread.messages.sort_by(|left, right| {
                    left.seq
                        .cmp(&right.seq)
                        .then_with(|| left.message_id.cmp(&right.message_id))
                });
                threads.push(thread);
            }
        };
        while let Some(row) = rows.next().map_err(|_| journal_error())? {
            let thread_id: String = row.get(0).map_err(|_| journal_error())?;
            if current
                .as_ref()
                .is_some_and(|thread| thread.thread_id != thread_id)
            {
                finish(current.take().expect("finished thread"), recent);
                recent = false;
            }
            let thread = current.get_or_insert_with(|| RetentionThread {
                thread_id: thread_id.clone(),
                messages: Vec::new(),
            });
            if recent {
                continue;
            }
            let seq: Option<i64> = row.get(9).map_err(|_| journal_error())?;
            let event_time: Option<String> = row.get(10).map_err(|_| journal_error())?;
            let (created_at, time_confirmed) = if local_channel == 0 && seq.is_some() {
                let time = event_time.unwrap_or_default();
                let confirmed = !time.is_empty();
                (time, confirmed)
            } else {
                (row.get(6).map_err(|_| journal_error())?, seq.is_some())
            };
            let message = RetentionMessage {
                thread_id,
                message_id: row.get(1).map_err(|_| journal_error())?,
                parent_id: row.get(2).map_err(|_| journal_error())?,
                sender_agent_id: row.get(3).map_err(|_| journal_error())?,
                kind: row.get(4).map_err(|_| journal_error())?,
                requires_response: row.get(5).map_err(|_| journal_error())?,
                account_id: row.get(7).map_err(|_| journal_error())?,
                status_blocked: row.get(8).map_err(|_| journal_error())?,
                created_at,
                seq: seq.unwrap_or_default(),
                time_confirmed,
            };
            recent = recent_message(&message, high_water_seq, cutoff);
            if recent {
                thread.messages.clear();
            } else {
                thread.messages.push(message);
            }
        }
        if let Some(thread) = current {
            finish(thread, recent);
        }
    }

    let thread_of_message: HashMap<String, String> = threads
        .iter()
        .flat_map(|thread| {
            thread
                .messages
                .iter()
                .map(|message| (message.message_id.clone(), thread.thread_id.clone()))
        })
        .collect();
    let mut facts = RetentionFacts::default();
    // A local message has no other copy, so a local trim would destroy the only
    // history (F-045's conservative barrier). An attached legacy share keeps the
    // original of what came from it or went to it, and of nothing else (F-054).
    if local_channel != 0 {
        let elsewhere = if crate::legacy::adapter::share_in_use(&transaction, channel_id)? {
            crate::legacy::adapter::messages_on_share(&transaction, channel_id)?
        } else {
            HashSet::new()
        };
        facts.local_only_history = threads
            .iter()
            .filter(|thread| {
                thread
                    .messages
                    .iter()
                    .any(|message| !elsewhere.contains(&message.message_id))
            })
            .map(|thread| thread.thread_id.clone())
            .collect();
    }
    let collect = |sql: &str, target: &mut BTreeSet<String>| -> Result<(), ErrorBody> {
        let mut statement = transaction.prepare(sql).map_err(|_| journal_error())?;
        let rows = statement
            .query_map(params![channel_id], |row| row.get::<_, String>(0))
            .map_err(|_| journal_error())?;
        for row in rows {
            let message_id = row.map_err(|_| journal_error())?;
            if let Some(thread_id) = thread_of_message.get(&message_id) {
                target.insert(thread_id.clone());
            }
        }
        Ok(())
    };
    collect(
        "SELECT message_id FROM claim_leases WHERE channel_id = ?1 AND state = 'active'",
        &mut facts.active_claims,
    )?;
    collect(
        "SELECT message_id FROM claim_effect_intents
         WHERE channel_id = ?1 AND phase IN ('intent', 'started')",
        &mut facts.effects_in_progress,
    )?;
    collect(
        "SELECT message_id FROM claim_effect_intents
         WHERE channel_id = ?1 AND phase = 'uncertain' AND resolution IS NULL",
        &mut facts.effects_uncertain,
    )?;
    // A queued, uncertain or held reply protects the parent's whole thread even
    // though its own message is not committed locally; read the message it
    // answers from the replay payload rather than the new message ID.
    let collect_parent = |sql: &str, target: &mut BTreeSet<String>| -> Result<(), ErrorBody> {
        let mut statement = transaction.prepare(sql).map_err(|_| journal_error())?;
        let rows = statement
            .query_map(params![channel_id], |row| row.get::<_, Option<String>>(0))
            .map_err(|_| journal_error())?;
        for row in rows {
            let payload = row.map_err(|_| journal_error())?;
            let Some(payload) = payload else {
                continue;
            };
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&payload) else {
                continue;
            };
            let Some(parent_id) = value.get("reply_to").and_then(|value| value.as_str()) else {
                continue;
            };
            if let Some(thread_id) = thread_of_message.get(parent_id) {
                target.insert(thread_id.clone());
            }
        }
        Ok(())
    };
    collect_parent(
        "SELECT payload FROM outbox WHERE +channel_id = ?1 AND state = 'queued'",
        &mut facts.queued_work,
    )?;
    collect_parent(
        "SELECT payload FROM outbox WHERE +channel_id = ?1 AND state = 'uncertain'",
        &mut facts.uncertain_work,
    )?;
    collect_parent(
        "SELECT payload FROM held_drafts WHERE channel_id = ?1",
        &mut facts.held_drafts,
    )?;
    // Unsettled quarantined replies after a server regression also protect
    // their local context thread until exported or discarded (LC42B-003).
    collect_parent(
        "SELECT payload FROM sync_quarantine WHERE channel_id = ?1",
        &mut facts.held_drafts,
    )?;
    collect(
        "SELECT message_id FROM message_attachments
         WHERE channel_id = ?1 AND spool_id IS NOT NULL",
        &mut facts.spool_files,
    )?;

    // A local resolution's evidence and a local handover event protect a thread
    // whose verified files could still be cited (conservative, S8-R2).
    let thread_ids: BTreeSet<&str> = threads
        .iter()
        .map(|thread| thread.thread_id.as_str())
        .collect();
    {
        let mut statement = transaction
            .prepare(
                "SELECT payload FROM events
                 WHERE channel_id = ?1
                   AND kind IN ('message_published', 'work_transferred')",
            )
            .map_err(|_| journal_error())?;
        let rows = statement
            .query_map(params![channel_id], |row| row.get::<_, String>(0))
            .map_err(|_| journal_error())?;
        for row in rows {
            let payload = row.map_err(|_| journal_error())?;
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&payload) else {
                continue;
            };
            // A local resolution records the cited evidence message IDs.
            if value.get("kind").and_then(|value| value.as_str()) == Some("resolution")
                && let Some(evidence) = value.get("evidence").and_then(|value| value.as_array())
            {
                for item in evidence {
                    if let Some(message_id) =
                        item.get("message_id").and_then(|value| value.as_str())
                        && let Some(thread_id) = thread_of_message.get(message_id)
                    {
                        facts.handover_evidence.insert(thread_id.clone());
                    }
                }
            }
            // A handover names work items; when an ID is a message or thread in
            // this channel, its thread stays.
            if let Some(items) = value.get("items").and_then(|value| value.as_array()) {
                for item in items {
                    let Some(id) = item.get("id").and_then(|value| value.as_str()) else {
                        continue;
                    };
                    if let Some(thread_id) = thread_of_message.get(id) {
                        facts.handover_evidence.insert(thread_id.clone());
                    } else if thread_ids.contains(id) {
                        facts.handover_evidence.insert(id.to_owned());
                    }
                }
            }
        }
    }

    let mut attachments: Vec<RetentionAttachment> = Vec::new();
    let mut threads_with_attachments: BTreeSet<String> = BTreeSet::new();
    {
        let mut statement = transaction
            .prepare(
                "SELECT m.thread_id, COALESCE(a.cache_path, a.spool_id), a.size_bytes,
                        a.verification_state, a.spool_id, a.origin, a.cache_path
                 FROM message_attachments a JOIN messages m USING (channel_id, message_id)
                 WHERE a.channel_id = ?1 AND m.evicted_at IS NULL
                   AND (a.cache_path IS NOT NULL OR a.spool_id IS NOT NULL)",
            )
            .map_err(|_| journal_error())?;
        let rows = statement
            .query_map(params![channel_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, Option<String>>(6)?,
                ))
            })
            .map_err(|_| journal_error())?;
        for row in rows {
            let (thread_id, key, size_bytes, verification_state, spool_id, origin, cache_path) =
                row.map_err(|_| journal_error())?;
            if attachments_only {
                if origin != "remote"
                    || cache_path.is_none()
                    || spool_id.is_some()
                    || verification_state != "verified"
                {
                    continue;
                }
            } else if verification_state == "corrupt" {
                continue;
            }
            threads_with_attachments.insert(thread_id.clone());
            attachments.push(RetentionAttachment {
                key,
                size_bytes: size_bytes.max(0) as u64,
                thread_id,
            });
        }
    }
    let mut result = evaluate(&RetentionInput {
        scope: RetentionScope::Local,
        cutoff: cutoff.to_owned(),
        high_water_seq,
        threads,
        facts,
        attachments,
    });
    if let Some((_, count)) = result
        .reasons
        .iter_mut()
        .find(|(reason, _)| *reason == "recent_activity")
    {
        *count += recent_threads;
    }
    if attachments_only {
        result
            .eligible_threads
            .retain(|thread_id| threads_with_attachments.contains(thread_id));
        result.counts.threads = result.eligible_threads.len() as i64;
        result.counts.messages = 0;
        result.digest = eligible_digest(&result.eligible_threads);
        result.empty = result.eligible_threads.is_empty();
    }
    if !result.empty {
        result.digest = local_trim_digest(
            &transaction,
            channel_id,
            &result.eligible_threads,
            attachments_only,
        )?;
    }
    transaction.commit().map_err(|_| journal_error())?;
    Ok(result)
}

/// Bind a local ticket to the attachment rows it authorises us to change.
/// A cache download or replacement can change the scope within one thread.
fn local_trim_digest(
    db: &Connection,
    channel: &str,
    threads: &[String],
    attachments_only: bool,
) -> Result<String, ErrorBody> {
    let selection = serde_json::to_string(threads).map_err(|_| journal_error())?;
    let mut statement = db.prepare_cached(
        "SELECT m.message_id, a.attachment_index, a.size_bytes, a.sha256, a.blob_id,
                a.cache_path, a.spool_id, a.verification_state, a.verified_at
         FROM json_each(?2) selected
         JOIN messages m ON m.channel_id = ?1 AND m.thread_id = selected.value AND m.evicted_at IS NULL
         JOIN message_attachments a ON a.channel_id = m.channel_id AND a.message_id = m.message_id
         WHERE NOT ?3 OR (a.origin = 'remote' AND a.verification_state = 'verified'
                           AND a.cache_path IS NOT NULL AND a.spool_id IS NULL)
         ORDER BY m.message_id, a.attachment_index",
    ).map_err(|_| journal_error())?;
    let mut rows = statement
        .query(params![channel, selection, attachments_only])
        .map_err(|_| journal_error())?;
    let mut hash = Sha256::new();
    hash.update(b"postquay local trim selection v2");
    hash.update([u8::from(attachments_only)]);
    hash.update(eligible_digest(threads).as_bytes());
    while let Some(row) = rows.next().map_err(|_| journal_error())? {
        hash.update(
            row.get::<_, i64>(1)
                .map_err(|_| journal_error())?
                .to_be_bytes(),
        );
        hash.update(
            row.get::<_, i64>(2)
                .map_err(|_| journal_error())?
                .to_be_bytes(),
        );
        for column in [0, 3, 4, 5, 6, 7, 8] {
            let field: Option<String> = row.get(column).map_err(|_| journal_error())?;
            match field {
                Some(field) => {
                    hash.update([1]);
                    hash.update((field.len() as u64).to_be_bytes());
                    hash.update(field.as_bytes());
                }
                None => hash.update([0]),
            }
        }
    }
    Ok(format!("{:x}", hash.finalize()))
}

/// One in-memory local preview ticket. It binds the profile, device, channel,
/// cutoff, high-water mark and eligible digest. It is never persisted, so a
/// restart invalidates it and the operator re-previews (S8-R2 decision 1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalHistoryPreview {
    pub preview_id: String,
    pub profile_id: String,
    pub device_id: String,
    pub channel_id: String,
    pub cutoff: String,
    pub high_water_seq: i64,
    pub digest: String,
    pub expires_at: Instant,
    /// Counts, reasons and the cutoff only; bounded by the store.
    pub data: serde_json::Value,
}

impl LocalHistoryPreview {
    pub fn expired(&self, now: Instant) -> bool {
        now >= self.expires_at
    }
}

/// The daemon's process-local local-preview store. One entry per profile and
/// channel, fifteen minutes and 64 KiB bound.
#[derive(Debug, Default)]
pub struct HistoryPreviewStore {
    entries: HashMap<String, LocalHistoryPreview>,
}

fn store_key(profile_id: &str, channel_id: &str) -> String {
    format!("{profile_id}:{channel_id}")
}

#[allow(dead_code)] // `take` and `sweep` are the store API; production takes by ID.
impl HistoryPreviewStore {
    /// Store one bounded preview, replacing an older one for the same profile
    /// and channel. Returns the preview ID, or `None` when the payload exceeds
    /// the 64 KiB bound.
    #[allow(clippy::too_many_arguments)] // Each field is a distinct ticket binding.
    pub fn store(
        &mut self,
        profile_id: &str,
        device_id: &str,
        channel_id: &str,
        cutoff: &str,
        high_water_seq: i64,
        digest: &str,
        data: serde_json::Value,
        now: Instant,
    ) -> Option<String> {
        let serialized = serde_json::to_string(&data).ok()?;
        if serialized.len() > LOCAL_PREVIEW_BOUND_BYTES {
            return None;
        }
        let preview_id = uuid::Uuid::new_v4().to_string();
        let preview = LocalHistoryPreview {
            preview_id: preview_id.clone(),
            profile_id: profile_id.to_owned(),
            device_id: device_id.to_owned(),
            channel_id: channel_id.to_owned(),
            cutoff: cutoff.to_owned(),
            high_water_seq,
            digest: digest.to_owned(),
            expires_at: now + Duration::from_secs(LOCAL_PREVIEW_TTL_SECONDS),
            data,
        };
        self.entries
            .insert(store_key(profile_id, channel_id), preview);
        Some(preview_id)
    }

    /// Take one preview for apply. A missing or expired entry is
    /// `stale_preview {reason:"expired"}`; a restart leaves the store empty.
    pub fn take(
        &mut self,
        profile_id: &str,
        channel_id: &str,
        now: Instant,
    ) -> Result<LocalHistoryPreview, ErrorBody> {
        let key = store_key(profile_id, channel_id);
        match self.entries.remove(&key) {
            Some(preview) if preview.expired(now) => Err(ErrorBody::new(
                "stale_preview",
                false,
                "The local preview expired; run the preview again.",
            )
            .with_details(serde_json::json!({"reason": "expired"}))),
            Some(preview) => Ok(preview),
            None => Err(ErrorBody::new(
                "stale_preview",
                false,
                "The local preview is unknown; run the preview again.",
            )
            .with_details(serde_json::json!({"reason": "expired"}))),
        }
    }

    /// Take one preview by its opaque ticket ID. A missing or expired entry is
    /// `stale_preview {reason:"expired"}`; a restart leaves the store empty.
    pub fn take_by_id(
        &mut self,
        preview_id: &str,
        now: Instant,
    ) -> Result<LocalHistoryPreview, ErrorBody> {
        let key = self
            .entries
            .iter()
            .find(|(_key, preview)| preview.preview_id == preview_id)
            .map(|(key, _preview)| key.clone());
        let Some(key) = key else {
            return Err(stale_preview());
        };
        match self.entries.remove(&key) {
            Some(preview) if preview.expired(now) => Err(stale_preview()),
            Some(preview) => Ok(preview),
            None => Err(stale_preview()),
        }
    }

    /// Drop expired entries so the map cannot grow across a long run.
    pub fn sweep(&mut self, now: Instant) {
        self.entries.retain(|_key, preview| !preview.expired(now));
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// The rows one local trim removed or reset, and the cache files to hand to the
/// file pool after the row transactions commit (S5-R3). Counts are content-free.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalTrimRows {
    pub threads: i64,
    pub messages: i64,
    pub attachments: i64,
    pub bytes: u64,
    pub cache_files: Vec<std::path::PathBuf>,
    /// Why the trim ended before its last thread. What it counts was removed.
    pub stopped: Option<ErrorBody>,
}

/// Start one local trim in `pending` with the preview's cutoff and high-water
/// mark. The returned ID is recorded before any row changes.
pub fn start_local_trim(
    connection: &Connection,
    channel_id: &str,
    cutoff: &str,
    high_water_seq: i64,
    counts_json: &str,
) -> Result<String, ErrorBody> {
    start_local_trim_triggered(
        connection,
        channel_id,
        cutoff,
        high_water_seq,
        counts_json,
        "manual",
    )
}

/// Start one local trim with an explicit trigger. A scheduled policy run uses
/// `schedule`; a manual apply uses `manual` (F-045/F-048).
pub fn start_local_trim_triggered(
    connection: &Connection,
    channel_id: &str,
    cutoff: &str,
    high_water_seq: i64,
    counts_json: &str,
    trigger: &str,
) -> Result<String, ErrorBody> {
    let generation: i64 = connection
        .query_row(
            "SELECT generation FROM channels WHERE channel_id = ?1",
            params![channel_id],
            |row| row.get(0),
        )
        .map_err(|_| journal_error())?;
    let trim_id = uuid::Uuid::new_v4().to_string();
    connection
        .execute(
            "INSERT INTO local_trims
             (trim_id, channel_id, scope, trigger, cutoff, high_water_seq,
              generation, state, counts_json, error_class, created_at,
              updated_at, completed_at)
             VALUES (?1, ?2, 'local', ?3, ?4, ?5, ?6, 'pending', ?7, NULL,
                     strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
                     strftime('%Y-%m-%dT%H:%M:%SZ', 'now'), NULL)",
            params![
                trim_id,
                channel_id,
                trigger,
                cutoff,
                high_water_seq,
                generation,
                counts_json
            ],
        )
        .map_err(|_| journal_error())?;
    Ok(trim_id)
}

// ---------------------------------------------------------------------------
// F-048, local retention controls and automation
// ---------------------------------------------------------------------------

/// A local policy defaults to a ninety-day minimum age.
pub const LOCAL_POLICY_DEFAULT_OLDER_THAN_SECONDS: u64 = 7_776_000;
/// A local policy defaults to a weekly interval.
pub const LOCAL_POLICY_DEFAULT_INTERVAL_SECONDS: u64 = 604_800;
/// A local policy defaults to a hundred threads per run.
pub const LOCAL_POLICY_DEFAULT_MAX_BATCH_THREADS: i64 = 100;
/// A local policy defaults to 512 MiB per run.
pub const LOCAL_POLICY_DEFAULT_MAX_BATCH_BYTES: i64 = 536_870_912;
/// The local scheduler runs at start and then hourly.
pub const LOCAL_POLICY_INTERVAL_SECONDS: u64 = 3_600;
pub const LOCAL_POLICY_MIN_INTERVAL_SECONDS: u64 = 3_600;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalPolicyDue {
    pub channel_id: String,
    pub older_than_seconds: u64,
    pub interval_seconds: u64,
    pub max_batch_threads: i64,
    pub max_batch_bytes: i64,
}

fn local_policy_audit(
    connection: &Connection,
    channel_id: &str,
    action: &str,
    detail: &serde_json::Value,
    now_text: &str,
) -> Result<(), ErrorBody> {
    let detail_json = detail.to_string();
    if detail_json.len() > 8192 {
        return Err(journal_error());
    }
    connection
        .execute(
            "INSERT INTO retention_policy_audit
             (channel_id, audit_id, actor, action, detail_json, created_at)
             VALUES (?1, ?2, 'local_operator', ?3, ?4, ?5)",
            params![
                channel_id,
                uuid::Uuid::new_v4().to_string(),
                action,
                detail_json,
                now_text
            ],
        )
        .map_err(|_| journal_error())?;
    Ok(())
}

pub(crate) fn local_policy_audit_head(
    connection: &Connection,
    channel_id: &str,
) -> Result<Option<String>, ErrorBody> {
    connection
        .query_row(
            "SELECT audit_id FROM retention_policy_audit
         WHERE channel_id = ?1 ORDER BY rowid DESC LIMIT 1",
            [channel_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| journal_error())
}

/// Enable, update or disable one local policy. `next_due_at` is set to one
/// interval after the change so the operator can preview before the first run;
/// a test or an operator can move it with the journal fixture (S8-R11).
#[allow(clippy::too_many_arguments)]
pub(crate) fn configure_local_policy(
    connection: &Connection,
    channel_id: &str,
    enabled: bool,
    older_than_seconds: u64,
    interval_seconds: u64,
    max_batch_threads: i64,
    max_batch_bytes: i64,
    now: SystemTime,
) -> Result<(), ErrorBody> {
    if !(86_400..=MAX_OLDER_THAN_SECONDS).contains(&older_than_seconds) {
        return Err(ErrorBody::invalid_request());
    }
    if !(LOCAL_POLICY_MIN_INTERVAL_SECONDS..=31_536_000).contains(&interval_seconds) {
        return Err(ErrorBody::invalid_request());
    }
    if !(1..=10_000).contains(&max_batch_threads) {
        return Err(ErrorBody::invalid_request());
    }
    if !(1..=1_000_000_000_000).contains(&max_batch_bytes) {
        return Err(ErrorBody::invalid_request());
    }
    let now_text = crate::server::events::rfc3339_utc(now);
    let next_due_at = crate::server::events::rfc3339_utc(
        now + Duration::from_secs(if enabled { interval_seconds } else { 0 }),
    );
    // The existence check, upsert, and audit record share one transaction, and
    // any SQLite read error fails closed as `journal_error` (LC38B-001).
    let transaction = connection
        .unchecked_transaction()
        .map_err(|_| journal_error())?;
    let existing: Option<i64> = transaction
        .query_row(
            "SELECT enabled FROM retention_policies WHERE channel_id = ?1",
            params![channel_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| journal_error())?;
    transaction
        .execute(
            "INSERT INTO retention_policies
             (channel_id, enabled, older_than_seconds, interval_seconds,
              max_batch_threads, max_batch_bytes, last_run_at, next_due_at,
              last_trim_id, last_outcome, pause_reason, last_report_json, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, ?7, NULL, NULL, NULL, '{}', ?8)
             ON CONFLICT(channel_id) DO UPDATE SET
                 enabled = excluded.enabled,
                 older_than_seconds = excluded.older_than_seconds,
                 interval_seconds = excluded.interval_seconds,
                 max_batch_threads = excluded.max_batch_threads,
                 max_batch_bytes = excluded.max_batch_bytes,
                 next_due_at = excluded.next_due_at,
                 last_outcome = NULL,
                 pause_reason = NULL,
                 last_report_json = '{}',
                 updated_at = excluded.updated_at",
            params![
                channel_id,
                i64::from(enabled),
                older_than_seconds as i64,
                interval_seconds as i64,
                max_batch_threads,
                max_batch_bytes,
                next_due_at,
                now_text
            ],
        )
        .map_err(|_| journal_error())?;
    let action = if !enabled {
        "policy_disable"
    } else if existing.is_some() {
        "policy_update"
    } else {
        "policy_enable"
    };
    local_policy_audit(
        &transaction,
        channel_id,
        action,
        &serde_json::json!({
            "enabled": enabled,
            "older_than_seconds": older_than_seconds,
            "interval_seconds": interval_seconds,
            "max_batch_threads": max_batch_threads,
            "max_batch_bytes": max_batch_bytes,
            "next_due_at": next_due_at,
        }),
        &now_text,
    )?;
    transaction.commit().map_err(|_| journal_error())
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub fn local_policy_set(
    connection: &Connection,
    channel_id: &str,
    enabled: bool,
    older_than_seconds: u64,
    interval_seconds: u64,
    max_batch_threads: i64,
    max_batch_bytes: i64,
    now: SystemTime,
) -> Result<serde_json::Value, ErrorBody> {
    configure_local_policy(
        connection,
        channel_id,
        enabled,
        older_than_seconds,
        interval_seconds,
        max_batch_threads,
        max_batch_bytes,
        now,
    )?;
    local_policy_status(connection, channel_id, now)
}

/// Read one local policy and an on-demand estimate. A missing row reports the
/// disabled defaults. The estimate never writes a ticket.
pub fn local_policy_status(
    connection: &Connection,
    channel_id: &str,
    now: SystemTime,
) -> Result<serde_json::Value, ErrorBody> {
    type LocalPolicyRow = (
        i64,
        i64,
        i64,
        i64,
        i64,
        Option<String>,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        String,
        String,
    );
    let row: Option<LocalPolicyRow> = connection
        .query_row(
            "SELECT enabled, older_than_seconds, interval_seconds,
                    max_batch_threads, max_batch_bytes, last_run_at,
                    next_due_at, last_trim_id, last_outcome, pause_reason,
                    last_report_json, updated_at
             FROM retention_policies WHERE channel_id = ?1",
            params![channel_id],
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
                    row.get(9)?,
                    row.get(10)?,
                    row.get(11)?,
                ))
            },
        )
        .optional()
        .map_err(|_| journal_error())?;
    let (
        enabled,
        older_than,
        interval,
        threads,
        bytes,
        last_run,
        next_due,
        trim_id,
        outcome,
        pause,
        report,
        updated,
    ) = match row {
        Some((
            enabled,
            older_than,
            interval,
            threads,
            bytes,
            last_run,
            next_due,
            trim_id,
            outcome,
            pause,
            report,
            updated,
        )) => (
            enabled == 1,
            older_than as u64,
            interval as u64,
            threads,
            bytes,
            last_run,
            Some(next_due),
            trim_id,
            outcome,
            pause,
            report,
            Some(updated),
        ),
        None => (
            false,
            LOCAL_POLICY_DEFAULT_OLDER_THAN_SECONDS,
            LOCAL_POLICY_DEFAULT_INTERVAL_SECONDS,
            LOCAL_POLICY_DEFAULT_MAX_BATCH_THREADS,
            LOCAL_POLICY_DEFAULT_MAX_BATCH_BYTES,
            None,
            None,
            None,
            None,
            None,
            "{}".to_owned(),
            None,
        ),
    };
    let cutoff = cutoff_from_age(now, older_than);
    let estimate = local_preview(connection, channel_id, &cutoff, false)?;
    let report_value: serde_json::Value =
        serde_json::from_str(&report).unwrap_or_else(|_| serde_json::json!({}));
    Ok(serde_json::json!({
        "channel_id": channel_id,
        "scope": "local",
        "enabled": enabled,
        "older_than_seconds": older_than,
        "interval_seconds": interval,
        "max_batch_threads": threads,
        "max_batch_bytes": bytes,
        "last_run_at": last_run,
        "next_due_at": next_due,
        "last_trim_id": trim_id,
        "last_outcome": outcome,
        "pause_reason": pause,
        "last_report": report_value,
        "updated_at": updated,
        "cutoff": cutoff,
        "estimate": {
            "threads": estimate.counts.threads,
            "messages": estimate.counts.messages,
            "attachments": estimate.counts.attachments,
            "bytes": estimate.counts.bytes,
            "empty": estimate.empty,
        },
    }))
}

/// Every enabled, unpaused, due local policy. The scheduler runs at most one
/// local trim per policy per tick; a missed slot is not replayed per slot.
pub fn local_policy_due(
    connection: &Connection,
    now: SystemTime,
) -> Result<Vec<LocalPolicyDue>, ErrorBody> {
    let now_text = crate::server::events::rfc3339_utc(now);
    let mut statement = connection
        .prepare(
            "SELECT channel_id, older_than_seconds, interval_seconds,
                    max_batch_threads, max_batch_bytes
             FROM retention_policies
             WHERE enabled = 1 AND pause_reason IS NULL AND next_due_at <= ?1
             ORDER BY next_due_at, channel_id LIMIT 50",
        )
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map(params![now_text], |row| {
            Ok(LocalPolicyDue {
                channel_id: row.get(0)?,
                older_than_seconds: row.get::<_, i64>(1)?.max(1) as u64,
                interval_seconds: row.get::<_, i64>(2)?.max(1) as u64,
                max_batch_threads: row.get(3)?,
                max_batch_bytes: row.get(4)?,
            })
        })
        .map_err(|_| journal_error())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|_| journal_error())
}

/// Record one completed, empty or failed local policy run.
pub fn local_policy_record_run(
    connection: &Connection,
    channel_id: &str,
    trim_id: Option<&str>,
    outcome: &str,
    report: &serde_json::Value,
    next_due_at: &str,
    now_text: &str,
) -> Result<(), ErrorBody> {
    let report_json = report.to_string();
    if report_json.len() > 8192 {
        return Err(journal_error());
    }
    // The change and its record are stored together or not at all.
    let transaction = connection
        .unchecked_transaction()
        .map_err(|_| journal_error())?;
    transaction
        .execute(
            "UPDATE retention_policies
             SET last_run_at = ?2, next_due_at = ?3, last_trim_id = ?4,
                 last_outcome = ?5, pause_reason = NULL, last_report_json = ?6,
                 updated_at = ?2
             WHERE channel_id = ?1",
            params![
                channel_id,
                now_text,
                next_due_at,
                trim_id,
                outcome,
                report_json
            ],
        )
        .map_err(|_| journal_error())?;
    local_policy_audit(
        &transaction,
        channel_id,
        "policy_run",
        &serde_json::json!({
            "trim_id": trim_id,
            "outcome": outcome,
            "threads": report.get("threads").and_then(serde_json::Value::as_i64),
            "messages": report.get("messages").and_then(serde_json::Value::as_i64),
            "bytes": report.get("bytes").and_then(serde_json::Value::as_u64),
        }),
        now_text,
    )?;
    transaction.commit().map_err(|_| journal_error())
}

/// Pause one local policy visibly. It never resumes without an operator change.
pub fn local_policy_pause(
    connection: &Connection,
    channel_id: &str,
    reason: &str,
    report: &serde_json::Value,
    now_text: &str,
) -> Result<(), ErrorBody> {
    let report_json = report.to_string();
    if report_json.len() > 8192 {
        return Err(journal_error());
    }
    // The change and its record are stored together or not at all.
    let transaction = connection
        .unchecked_transaction()
        .map_err(|_| journal_error())?;
    transaction
        .execute(
            "UPDATE retention_policies
             SET last_outcome = 'paused', pause_reason = ?2,
                 last_report_json = ?3, updated_at = ?4
             WHERE channel_id = ?1",
            params![channel_id, reason, report_json, now_text],
        )
        .map_err(|_| journal_error())?;
    local_policy_audit(
        &transaction,
        channel_id,
        "policy_pause",
        &serde_json::json!({"reason": reason}),
        now_text,
    )?;
    transaction.commit().map_err(|_| journal_error())
}

/// Record a trim's honest state. `completed`, `failed` and `cancelled` also set
/// `completed_at`.
pub fn set_local_trim_state(
    connection: &Connection,
    trim_id: &str,
    state: &str,
    counts_json: &str,
    error_class: Option<&str>,
) -> Result<(), ErrorBody> {
    connection
        .execute(
            "UPDATE local_trims
             SET state = ?2, counts_json = ?3, error_class = ?4,
                 updated_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
                 completed_at = CASE WHEN ?2 IN ('completed','failed','cancelled')
                                     THEN strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
                                     ELSE completed_at END
             WHERE trim_id = ?1",
            params![trim_id, state, counts_json, error_class],
        )
        .map_err(|_| journal_error())?;
    Ok(())
}

/// End every trim that was cut off. A trim runs within one call of the service,
/// so whatever is open when nothing trims has nobody left to finish it. Each
/// thread was trimmed as a whole, and a new preview finds the rest.
pub fn abandon_interrupted_trims(connection: &Connection) -> Result<usize, ErrorBody> {
    connection
        .execute(
            "UPDATE local_trims
             SET state = 'failed', error_class = 'interrupted',
                 updated_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
                 completed_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
             WHERE state IN ('pending','rows_done','files_done')",
            [],
        )
        .map_err(|_| journal_error())
}

/// How many threads one transaction trims. Each commit waits for the disk, and
/// the whole service with it.
const TRIM_GROUP: usize = 500;

/// Evict each eligible thread's content or reset its verified attachments, every
/// thread as a whole. A thread that fails ends the trim,
/// and the ones before it stay trimmed: `stopped` says so. The caller schedules the returned files after the commit.
/// A cache path still referenced by a retained message is never returned for
/// deletion. The placeholder rows keep IDs, kind, timestamps and thread links.
pub fn apply_local_rows(
    connection: &mut Connection,
    channel_id: &str,
    eligible_threads: &[String],
    attachments_only: bool,
) -> Result<LocalTrimRows, ErrorBody> {
    let mut report = LocalTrimRows::default();
    let mut files: BTreeMap<String, u64> = BTreeMap::new();
    for group in eligible_threads.chunks(TRIM_GROUP) {
        let mut trimmed = Vec::new();
        let mut stopped = None;
        let mut trim = || -> Result<(), ErrorBody> {
            let mut transaction = connection.transaction().map_err(|_| journal_error())?;
            for thread_id in group {
                let whole = transaction.savepoint().map_err(|_| journal_error())?;
                match trim_thread(&whole, channel_id, thread_id, attachments_only) {
                    Ok(done) => trimmed.push(done),
                    // Leaving it takes back what it did, and nothing else.
                    Err(error) => {
                        stopped = Some(error);
                        break;
                    }
                }
                whole.commit().map_err(|_| journal_error())?;
            }
            transaction.commit().map_err(|_| journal_error())
        };
        if let Err(error) = trim() {
            // Nothing of this group was kept.
            report.stopped = Some(error);
            break;
        }
        for (done, paths) in trimmed {
            report.threads += done.threads;
            report.messages += done.messages;
            report.attachments += done.attachments;
            files.extend(paths);
        }
        if stopped.is_some() {
            report.stopped = stopped;
            break;
        }
    }
    if files.is_empty() {
        return Ok(report);
    }
    // Check references after the commits. An untrimmed thread, or a row left
    // intact by attachment-only trimming, can still name the same path.
    let preserve = (|| {
        let candidates = serde_json::to_string(&files.keys().collect::<Vec<_>>())
            .map_err(|_| journal_error())?;
        let mut statement = connection
            .prepare(
                "SELECT DISTINCT cache_path FROM message_attachments
                 WHERE channel_id = ?1
                   AND cache_path IN (SELECT value FROM json_each(?2))",
            )
            .map_err(|_| journal_error())?;
        let paths = statement
            .query_map(params![channel_id, candidates], |row| {
                row.get::<_, String>(0)
            })
            .map_err(|_| journal_error())?;
        paths
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| journal_error())
    })();
    match preserve {
        Ok(paths) => {
            for path in paths {
                files.remove(&path);
            }
            for (path, size) in files {
                report.bytes += size;
                report.cache_files.push(std::path::PathBuf::from(path));
            }
        }
        Err(error) => {
            report.stopped.get_or_insert(error);
        }
    }
    Ok(report)
}

/// Trim one thread, all of it or nothing. The files it named are returned.
fn trim_thread(
    transaction: &Connection,
    channel_id: &str,
    thread_id: &str,
    attachments_only: bool,
) -> Result<(LocalTrimRows, BTreeMap<String, u64>), ErrorBody> {
    let mut done = LocalTrimRows::default();
    let mut files: BTreeMap<String, u64> = BTreeMap::new();
    if attachments_only {
        let mut thread_attachments = 0i64;
        {
            let mut statement = transaction
                .prepare_cached(
                    "SELECT ma.message_id, ma.attachment_index, ma.cache_path, ma.size_bytes
                     FROM message_attachments ma
                     JOIN messages m ON m.channel_id = ma.channel_id
                                   AND m.message_id = ma.message_id
                     WHERE ma.channel_id = ?1 AND m.thread_id = ?2
                       AND m.evicted_at IS NULL
                       AND ma.origin = 'remote' AND ma.verification_state = 'verified'
                       AND ma.cache_path IS NOT NULL AND ma.spool_id IS NULL",
                )
                .map_err(|_| journal_error())?;
            let rows = statement
                .query_map(params![channel_id, thread_id], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)?,
                    ))
                })
                .map_err(|_| journal_error())?;
            for row in rows {
                let (message_id, index, path, size) = row.map_err(|_| journal_error())?;
                let changed = transaction
                    .prepare_cached(
                        "UPDATE message_attachments
                         SET verification_state = 'remote', cache_path = NULL,
                             verified_at = NULL, error = NULL, download_offset = 0
                         WHERE channel_id = ?1 AND message_id = ?2 AND attachment_index = ?3
                           AND origin = 'remote' AND verification_state = 'verified'
                           AND cache_path IS NOT NULL",
                    )
                    .and_then(|mut statement| {
                        statement.execute(params![channel_id, message_id, index])
                    })
                    .map_err(|_| journal_error())?;
                if changed > 0 {
                    thread_attachments += 1;
                    files.insert(path, size.max(0) as u64);
                }
            }
        }
        if thread_attachments > 0 {
            done.threads += 1;
            done.attachments += thread_attachments;
        }
        return Ok((done, files));
    }

    let message_ids: Vec<String> = {
        let mut statement = transaction
            .prepare_cached(
                "SELECT message_id FROM messages
                 WHERE channel_id = ?1 AND thread_id = ?2 AND evicted_at IS NULL",
            )
            .map_err(|_| journal_error())?;
        let rows = statement
            .query_map(params![channel_id, thread_id], |row| {
                row.get::<_, String>(0)
            })
            .map_err(|_| journal_error())?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|_| journal_error())?
    };
    if message_ids.is_empty() {
        return Ok((done, files));
    }
    let mut thread_attachments = 0i64;
    {
        let mut statement = transaction
            .prepare_cached(
                "SELECT ma.cache_path, ma.size_bytes
                 FROM message_attachments ma
                 JOIN messages m ON m.channel_id = ma.channel_id
                               AND m.message_id = ma.message_id
                 WHERE ma.channel_id = ?1 AND m.thread_id = ?2
                   AND m.evicted_at IS NULL",
            )
            .map_err(|_| journal_error())?;
        let rows = statement
            .query_map(params![channel_id, thread_id], |row| {
                Ok((row.get::<_, Option<String>>(0)?, row.get::<_, i64>(1)?))
            })
            .map_err(|_| journal_error())?;
        for row in rows {
            let (path, size) = row.map_err(|_| journal_error())?;
            thread_attachments += 1;
            if let Some(path) = path {
                files.insert(path, size.max(0) as u64);
            }
        }
    }
    // The names of the files are part of the content.
    transaction
        .prepare_cached(
            "UPDATE outbox SET staged_files = '[]'
             WHERE channel_id = ?1 AND state IN ('accepted', 'failed')
               AND staged_files <> '[]' AND message_id IN (
                 SELECT message_id FROM messages
                 WHERE channel_id = ?1 AND thread_id = ?2 AND evicted_at IS NULL
             )",
        )
        .and_then(|mut statement| statement.execute(params![channel_id, thread_id]))
        .map_err(|_| journal_error())?;
    transaction
        .prepare_cached(
            "DELETE FROM message_attachments
             WHERE channel_id = ?1 AND message_id IN (
                 SELECT message_id FROM messages
                 WHERE channel_id = ?1 AND thread_id = ?2 AND evicted_at IS NULL
             )",
        )
        .and_then(|mut statement| statement.execute(params![channel_id, thread_id]))
        .map_err(|_| journal_error())?;
    transaction
        .prepare_cached(
            "UPDATE messages
             SET subject = '', body = '', manifest_digest = NULL,
                 evicted_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
                 eviction_reason = 'local_trim'
             WHERE channel_id = ?1 AND thread_id = ?2 AND evicted_at IS NULL",
        )
        .and_then(|mut statement| statement.execute(params![channel_id, thread_id]))
        .map_err(|_| journal_error())?;
    done.threads += 1;
    done.messages += message_ids.len() as i64;
    done.attachments += thread_attachments;
    Ok((done, files))
}

/// Remaining cached attachment bytes for one channel. It reads the rows, never
/// a file.
pub fn cache_bytes_remaining(connection: &Connection, channel_id: &str) -> Result<u64, ErrorBody> {
    connection
        .query_row(
            "SELECT COALESCE(SUM(size_bytes), 0) FROM message_attachments
             WHERE channel_id = ?1 AND cache_path IS NOT NULL",
            params![channel_id],
            |row| row.get::<_, i64>(0),
        )
        .map(|bytes| bytes.max(0) as u64)
        .map_err(|_| journal_error())
}

/// SQLite's reusable free pages after the row transactions committed.
pub fn sqlite_free_pages(connection: &Connection) -> i64 {
    connection
        .query_row("PRAGMA freelist_count", [], |row| row.get(0))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(
        thread: &str,
        id: &str,
        seq: i64,
        kind: &str,
        requires_response: bool,
        created_at: &str,
    ) -> RetentionMessage {
        RetentionMessage {
            message_id: id.to_owned(),
            thread_id: thread.to_owned(),
            parent_id: (id != thread).then(|| thread.to_owned()),
            seq,
            kind: kind.to_owned(),
            status_blocked: false,
            requires_response,
            sender_agent_id: "agent-a".to_owned(),
            account_id: "account-a".to_owned(),
            created_at: created_at.to_owned(),
            time_confirmed: true,
        }
    }

    fn resolved_thread(thread: &str) -> RetentionThread {
        RetentionThread {
            thread_id: thread.to_owned(),
            messages: vec![
                message(thread, thread, 2, "question", true, "2026-01-01T00:00:00Z"),
                message(
                    thread,
                    "answer-1",
                    3,
                    "answer",
                    false,
                    "2026-01-01T00:00:01Z",
                ),
                message(
                    thread,
                    "resolution-1",
                    4,
                    "resolution",
                    false,
                    "2026-01-01T00:00:02Z",
                ),
            ],
        }
    }

    fn input(threads: Vec<RetentionThread>) -> RetentionInput {
        RetentionInput {
            scope: RetentionScope::Server,
            cutoff: "2026-02-01T00:00:00Z".to_owned(),
            high_water_seq: 100,
            threads,
            facts: RetentionFacts::default(),
            attachments: Vec::new(),
        }
    }

    fn reason(result: &RetentionResult, name: &str) -> i64 {
        result
            .reasons
            .iter()
            .find(|(reason, _)| *reason == name)
            .map(|(_, count)| *count)
            .expect("named reason")
    }

    #[test]
    fn strict_cutoff_and_high_water_mark_keep_recent_work() {
        let mut at_cutoff = resolved_thread("t1");
        at_cutoff.messages[2].created_at = "2026-02-01T00:00:00Z".to_owned();
        let mut above_high_water = resolved_thread("t2");
        above_high_water.messages[1].seq = 101;
        let result = evaluate(&input(vec![at_cutoff, above_high_water]));
        assert_eq!(result.counts.threads, 0);
        assert_eq!(reason(&result, "recent_activity"), 2);
    }

    #[test]
    fn a_reply_at_or_after_the_cutoff_keeps_the_whole_parent_chain() {
        // The resolution itself is the activity at the cutoff: the thread is
        // derived `resolved` but must not be trimmed.
        let mut thread = resolved_thread("t1");
        thread.messages[2].created_at = "2026-02-01T00:00:01Z".to_owned();
        let result = evaluate(&input(vec![thread]));
        assert!(result.empty);
        assert_eq!(reason(&result, "recent_activity"), 1);
    }

    #[test]
    fn resolved_and_standalone_status_are_eligible_but_open_work_is_not() {
        let open = RetentionThread {
            thread_id: "open".to_owned(),
            messages: vec![message(
                "open",
                "open",
                2,
                "question",
                true,
                "2026-01-01T00:00:00Z",
            )],
        };
        let acknowledged = RetentionThread {
            thread_id: "ack".to_owned(),
            messages: vec![
                message("ack", "ack", 3, "question", true, "2026-01-01T00:00:00Z"),
                message("ack", "ack-a", 4, "ack", false, "2026-01-01T00:00:01Z"),
            ],
        };
        let mut acknowledged = acknowledged;
        acknowledged.messages[1].sender_agent_id = "agent-b".to_owned();
        let answered = RetentionThread {
            thread_id: "answered".to_owned(),
            messages: vec![
                message(
                    "answered",
                    "answered",
                    5,
                    "question",
                    true,
                    "2026-01-01T00:00:00Z",
                ),
                message(
                    "answered",
                    "answered-a",
                    6,
                    "answer",
                    false,
                    "2026-01-01T00:00:01Z",
                ),
            ],
        };
        let mut answered = answered;
        answered.messages[1].sender_agent_id = "agent-b".to_owned();
        let standalone = RetentionThread {
            thread_id: "status".to_owned(),
            messages: vec![message(
                "status",
                "status",
                7,
                "status",
                false,
                "2026-01-01T00:00:00Z",
            )],
        };
        // The question it answers cannot be read here.
        let mut answer = message(
            "far",
            "far-a",
            8,
            "clarification",
            false,
            "2026-01-01T00:00:00Z",
        );
        answer.parent_id = Some("far".to_owned());
        let far = RetentionThread {
            thread_id: "far".to_owned(),
            messages: vec![answer],
        };
        let result = evaluate(&input(vec![open, acknowledged, answered, standalone, far]));
        assert_eq!(result.counts.threads, 1);
        assert_eq!(result.eligible_threads, vec!["status".to_owned()]);
        assert_eq!(reason(&result, "open"), 2);
        assert_eq!(reason(&result, "acknowledged"), 1);
        assert_eq!(reason(&result, "answered"), 1);
        assert_eq!(reason(&result, "pinned"), 0);
        assert_eq!(reason(&result, "disputed"), 0);
    }

    #[test]
    #[allow(clippy::type_complexity)] // A table of named barrier mutators reads best inline.
    fn every_barrier_has_its_named_reason() {
        let cases: Vec<(&str, fn(&mut RetentionFacts))> = vec![
            ("active_claim", |facts| {
                facts.active_claims.insert("t".to_owned());
            }),
            ("effect_in_progress", |facts| {
                facts.effects_in_progress.insert("t".to_owned());
            }),
            ("effect_uncertain", |facts| {
                facts.effects_uncertain.insert("t".to_owned());
            }),
            ("active_transfer", |facts| {
                facts.active_transfers.insert("t".to_owned());
            }),
            ("unexpired_preview", |facts| {
                facts.unexpired_previews.insert("t".to_owned());
            }),
            ("override_scope", |facts| {
                facts.override_scope.insert("t".to_owned());
            }),
            ("handover_ref", |facts| {
                facts.handover_refs.insert("t".to_owned());
            }),
            ("requester_departed", |facts| {
                facts.requester_departed.insert("t".to_owned());
            }),
        ];
        for (expected, set) in cases {
            let mut input = input(vec![resolved_thread("t")]);
            set(&mut input.facts);
            let result = evaluate(&input);
            assert!(result.empty, "{expected}");
            assert_eq!(reason(&result, expected), 1, "{expected}");
        }
        let mut input = input(vec![resolved_thread("t")]);
        input.facts.legal_hold = true;
        let result = evaluate(&input);
        assert!(result.empty);
        assert_eq!(reason(&result, "legal_hold"), 1);
    }

    #[test]
    fn local_reasons_only_apply_to_local_scope() {
        let mut facts = RetentionFacts::default();
        facts.queued_work.insert("t".to_owned());
        facts.uncertain_work.insert("t".to_owned());
        facts.held_drafts.insert("t".to_owned());
        facts.spool_files.insert("t".to_owned());
        let server = RetentionInput {
            scope: RetentionScope::Server,
            facts: facts.clone(),
            ..input(vec![resolved_thread("t")])
        };
        // Queued, uncertain, held, draft and spool rows are local-only
        // barriers; a server preview never reads them.
        let server_result = evaluate(&server);
        assert_eq!(server_result.counts.threads, 1);
        assert_eq!(reason(&server_result, "held_draft"), 0);
        let mut local = server;
        local.scope = RetentionScope::Local;
        let local_result = evaluate(&local);
        assert!(local_result.empty);
    }

    #[test]
    fn shared_files_count_once_and_only_when_unreferenced() {
        let eligible = resolved_thread("t1");
        let retained = RetentionThread {
            thread_id: "t2".to_owned(),
            messages: vec![message(
                "t2",
                "t2",
                10,
                "question",
                true,
                "2026-01-01T00:00:00Z",
            )],
        };
        let mut input = input(vec![eligible, retained]);
        input.attachments = vec![
            RetentionAttachment {
                key: "blob-1".to_owned(),
                size_bytes: 100,
                thread_id: "t1".to_owned(),
            },
            RetentionAttachment {
                key: "blob-1".to_owned(),
                size_bytes: 100,
                thread_id: "t1".to_owned(),
            },
            RetentionAttachment {
                key: "blob-2".to_owned(),
                size_bytes: 50,
                thread_id: "t1".to_owned(),
            },
            RetentionAttachment {
                key: "blob-2".to_owned(),
                size_bytes: 50,
                thread_id: "t2".to_owned(),
            },
        ];
        let result = evaluate(&input);
        assert_eq!(result.counts.threads, 1);
        assert_eq!(result.counts.attachments, 1);
        assert_eq!(result.counts.bytes, 100);
        assert_eq!(result.digest.len(), 64);
        assert_eq!(result.digest, eligible_digest(&["t1".to_owned()]));
        assert_eq!(reason(&result, "open"), 1);
    }

    #[test]
    fn receipts_are_not_part_of_eligibility() {
        // The engine only sees messages and files: a content-free receipt is
        // never a thread message and never counts as reclaimable bytes.
        let result = evaluate(&input(vec![resolved_thread("t")]));
        assert_eq!(result.counts.messages, 3);
        assert_eq!(result.counts.attachments, 0);
        assert_eq!(result.counts.bytes, 0);
    }

    #[test]
    fn cutoff_normalization_and_age_resolution() {
        assert_eq!(
            normalize_cutoff("2026-01-01T00:00:00Z"),
            Some("2026-01-01T00:00:00Z".to_owned())
        );
        assert_eq!(normalize_cutoff("2026-01-01T00:00:00"), None);
        assert_eq!(normalize_cutoff("2026-01-01T00:00:00+01:00"), None);
        assert_eq!(parse_age_seconds("90d"), Some(90 * 86_400));
        assert_eq!(parse_age_seconds("12h"), Some(12 * 3_600));
        assert_eq!(parse_age_seconds("30m"), Some(30 * 60));
        assert_eq!(parse_age_seconds("45"), Some(45));
        assert_eq!(parse_age_seconds("0d"), None);
        assert_eq!(parse_age_seconds("90x"), None);
        assert_eq!(parse_age_seconds(""), None);
        assert_eq!(parse_age_seconds("999999d"), None);
        let now = UNIX_EPOCH + Duration::from_secs(90 * 86_400);
        assert_eq!(cutoff_from_age(now, 90 * 86_400), "1970-01-01T00:00:00Z");
    }

    #[test]
    fn the_local_preview_store_is_ephemeral_bounded_and_one_per_channel() {
        let mut store = HistoryPreviewStore::default();
        let now = Instant::now();
        let first = store
            .store(
                "profile-1",
                "device-1",
                "channel-1",
                "2026-01-01T00:00:00Z",
                10,
                "digest",
                serde_json::json!({"counts": {"threads": 1}}),
                now,
            )
            .expect("stored");
        let second = store
            .store(
                "profile-1",
                "device-1",
                "channel-1",
                "2026-01-01T00:00:00Z",
                11,
                "digest",
                serde_json::json!({"counts": {"threads": 2}}),
                now,
            )
            .expect("stored");
        assert_ne!(first, second);
        assert_eq!(store.len(), 1, "one entry per profile and channel");
        let preview = store
            .take("profile-1", "channel-1", now)
            .expect("take once");
        assert_eq!(preview.high_water_seq, 11);
        assert!(store.take("profile-1", "channel-1", now).is_err());
        // A fresh store is a restart: the ticket is gone.
        let mut restarted = HistoryPreviewStore::default();
        let error = restarted
            .take("profile-1", "channel-1", now)
            .expect_err("lost on restart");
        assert_eq!(error.code, "stale_preview");
        assert_eq!(
            error
                .details
                .as_ref()
                .and_then(|d| d.get("reason"))
                .and_then(|v| v.as_str()),
            Some("expired")
        );
        // An oversized payload is refused.
        let oversized = serde_json::json!({"padding": "x".repeat(LOCAL_PREVIEW_BOUND_BYTES)});
        assert!(
            store
                .store(
                    "profile-1",
                    "device-1",
                    "channel-2",
                    "2026-01-01T00:00:00Z",
                    1,
                    "digest",
                    oversized,
                    now
                )
                .is_none()
        );
        // TTL expiry sweeps the entry.
        let mut expired = HistoryPreviewStore::default();
        expired
            .store(
                "profile-1",
                "device-1",
                "channel-3",
                "2026-01-01T00:00:00Z",
                1,
                "digest",
                serde_json::json!({}),
                now,
            )
            .expect("stored");
        expired.sweep(now + Duration::from_secs(LOCAL_PREVIEW_TTL_SECONDS));
        assert!(expired.is_empty());
    }

    /// A migrated journal with one remote channel, profile, agent and membership.
    fn remote_journal() -> (crate::journal::Journal, String, String) {
        let journal = crate::journal::Journal::open_in_memory().expect("journal");
        let profile_id = "11111111-1111-4111-8111-111111111111";
        let channel_id = "22222222-2222-4222-8222-222222222222";
        let agent_id = "33333333-3333-4333-8333-333333333333";
        let now = "2025-01-01T00:00:00Z";
        {
            let connection = journal.connection();
            connection
                .execute(
                    "INSERT INTO profiles
                     (profile_id, name, origin, account_id, device_id, desired_state,
                      observed_state, created_at, updated_at)
                     VALUES (?1, 'pilot', 'https://example.test', 'account-a', 'device-a',
                             'signed_in', 'connected', ?2, ?2)",
                    params![profile_id, now],
                )
                .expect("profile");
            connection
                .execute(
                    "INSERT INTO channels
                     (channel_id, generation, name, desired_state, observed_state,
                      created_at, updated_at, profile_id, remote_channel_id)
                     VALUES (?1, 1, 'pilot', 'running', 'connected', ?2, ?2, ?3, ?4)",
                    params![channel_id, now, profile_id, "remote-channel"],
                )
                .expect("channel");
            connection
                .execute(
                    "INSERT INTO agents (agent_id, display_name, created_at)
                     VALUES (?1, 'infra', ?2)",
                    params![agent_id, now],
                )
                .expect("agent");
            connection
                .execute(
                    "INSERT INTO memberships
                     (channel_id, agent_id, display_name, joined_at)
                     VALUES (?1, ?2, 'infra', ?3)",
                    params![channel_id, agent_id, now],
                )
                .expect("membership");
        }
        (journal, channel_id.to_owned(), agent_id.to_owned())
    }

    #[test]
    fn a_local_policy_defaults_off_runs_once_after_missed_slots_and_pauses_visibly() {
        let (journal, channel_id, _) = remote_journal();
        let connection = journal.connection();
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);

        let status = local_policy_status(connection, &channel_id, now).expect("status");
        assert_eq!(status["enabled"].as_bool(), Some(false));
        assert_eq!(
            status["older_than_seconds"].as_u64(),
            Some(LOCAL_POLICY_DEFAULT_OLDER_THAN_SECONDS)
        );
        assert_eq!(
            status["interval_seconds"].as_u64(),
            Some(LOCAL_POLICY_DEFAULT_INTERVAL_SECONDS)
        );
        assert!(local_policy_due(connection, now).expect("due").is_empty());

        local_policy_set(
            connection,
            &channel_id,
            true,
            86_400,
            3_600,
            100,
            536_870_912,
            now,
        )
        .expect("enable");
        let status = local_policy_status(connection, &channel_id, now).expect("status");
        assert_eq!(status["enabled"].as_bool(), Some(true));
        assert_eq!(status["older_than_seconds"].as_u64(), Some(86_400));
        assert_eq!(status["interval_seconds"].as_u64(), Some(3_600));
        assert!(status["next_due_at"].as_str().is_some());
        assert!(local_policy_due(connection, now).expect("due").is_empty());

        // Two missed slots collapse to one due entry. Recording one run moves
        // the next due forward and writes one audit row.
        connection
            .execute(
                "UPDATE retention_policies SET next_due_at = '2020-01-01T00:00:00Z'
                 WHERE channel_id = ?1",
                params![channel_id],
            )
            .expect("due fixture");
        let due = local_policy_due(connection, now).expect("due");
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].channel_id, channel_id);
        let next_due = crate::server::events::rfc3339_utc(now + Duration::from_secs(3_600));
        local_policy_record_run(
            connection,
            &channel_id,
            None,
            "completed",
            &serde_json::json!({"threads": 0, "messages": 0, "bytes": 0}),
            &next_due,
            "2026-01-01T00:00:00Z",
        )
        .expect("record");
        assert!(local_policy_due(connection, now).expect("due").is_empty());
        let status = local_policy_status(connection, &channel_id, now).expect("status");
        assert_eq!(status["last_outcome"].as_str(), Some("completed"));
        assert_eq!(status["pause_reason"], serde_json::Value::Null);

        local_policy_pause(
            connection,
            &channel_id,
            "volume_exceeded",
            &serde_json::json!({"threads": 200}),
            "2026-01-01T00:00:00Z",
        )
        .expect("pause");
        let status = local_policy_status(connection, &channel_id, now).expect("status");
        assert_eq!(status["pause_reason"].as_str(), Some("volume_exceeded"));
        assert_eq!(status["last_outcome"].as_str(), Some("paused"));
        assert!(local_policy_due(connection, now).expect("due").is_empty());
        let audits: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM retention_policy_audit
                 WHERE channel_id = ?1 AND action = 'policy_pause'",
                params![channel_id],
                |row| row.get(0),
            )
            .expect("audit");
        assert_eq!(audits, 1);

        // Disabling keeps a separate row and never touches a server policy.
        local_policy_set(
            connection,
            &channel_id,
            false,
            86_400,
            3_600,
            100,
            536_870_912,
            now,
        )
        .expect("disable");
        let status = local_policy_status(connection, &channel_id, now).expect("status");
        assert_eq!(status["enabled"].as_bool(), Some(false));
        let enabled: i64 = connection
            .query_row(
                "SELECT enabled FROM retention_policies WHERE channel_id = ?1",
                params![channel_id],
                |row| row.get(0),
            )
            .expect("row");
        assert_eq!(enabled, 0);
    }

    /// What cannot be recorded is not changed.
    #[test]
    fn a_policy_change_and_its_record_go_together() {
        let (journal, channel_id, _) = remote_journal();
        let connection = journal.connection();
        let now = SystemTime::now();
        let set = |enabled| {
            local_policy_set(
                connection,
                &channel_id,
                enabled,
                86_400,
                3_600,
                100,
                536_870_912,
                now,
            )
        };
        let enabled = || {
            local_policy_status(connection, &channel_id, now).expect("status")["enabled"] == true
        };
        connection
            .execute_batch(
                "CREATE TEMP TRIGGER refused BEFORE INSERT ON main.retention_policy_audit
                 BEGIN SELECT RAISE(ABORT, 'full'); END;",
            )
            .expect("trigger");
        assert!(set(true).is_err());
        assert!(!enabled());
        connection
            .execute_batch("DROP TRIGGER refused")
            .expect("room");
        set(true).expect("enabled");
        assert!(enabled());
    }

    #[test]
    fn the_local_adapter_reads_a_migrated_journal() {
        // The local adapter queries the client journal schema. A blank journal
        // has no channel, so the read refuses cleanly instead of panicking.
        let journal = crate::journal::Journal::open_in_memory().expect("journal");
        assert!(
            local_preview(
                journal.connection(),
                "missing",
                "2026-01-01T00:00:00Z",
                false
            )
            .is_err()
        );
    }

    #[test]
    fn the_local_adapter_selects_a_resolved_thread_and_counts_one_unique_file() {
        let mut journal = crate::journal::Journal::open_in_memory().expect("journal");
        let connection = journal.connection_mut();
        let profile_id = "11111111-1111-4111-8111-111111111111";
        let channel_id = "22222222-2222-4222-8222-222222222222";
        let agent_a = "33333333-3333-4333-8333-333333333333";
        let agent_b = "44444444-4444-4444-8444-444444444444";
        let question = "55555555-5555-4555-8555-555555555555";
        let answer = "66666666-6666-4666-8666-666666666666";
        let resolution = "77777777-7777-4777-8777-777777777777";
        let now = "2025-01-01T00:00:00Z";
        connection
            .execute(
                "INSERT INTO profiles
                 (profile_id, name, origin, account_id, device_id, desired_state,
                  observed_state, created_at, updated_at)
                 VALUES (?1, 'pilot', 'https://example.test', 'account-a', 'device-a',
                         'signed_in', 'connected', ?2, ?2)",
                params![profile_id, now],
            )
            .expect("profile");
        connection
            .execute(
                "INSERT INTO channels
                 (channel_id, generation, name, desired_state, observed_state,
                  created_at, updated_at, profile_id, remote_channel_id)
                 VALUES (?1, 1, 'pilot', 'running', 'connected', ?2, ?2, ?3, ?4)",
                params![channel_id, now, profile_id, "remote-channel"],
            )
            .expect("channel");
        for (agent_id, name) in [(agent_a, "infra"), (agent_b, "helper")] {
            connection
                .execute(
                    "INSERT INTO agents (agent_id, display_name, created_at)
                     VALUES (?1, ?2, ?3)",
                    params![agent_id, name, now],
                )
                .expect("agent");
            connection
                .execute(
                    "INSERT INTO memberships
                     (channel_id, agent_id, display_name, joined_at)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![channel_id, agent_id, name, now],
                )
                .expect("membership");
        }
        for (seq, message_id, kind, parent, sender, body) in [
            (1, question, "question", None, agent_a, "synthetic question"),
            (
                2,
                answer,
                "answer",
                Some(question),
                agent_b,
                "synthetic answer",
            ),
            (
                3,
                resolution,
                "resolution",
                Some(question),
                agent_a,
                "synthetic resolution",
            ),
        ] {
            connection
                .execute(
                    "INSERT INTO events
                     (channel_id, sequence, event_id, kind, actor_agent_id, generation,
                      created_at, payload)
                     VALUES (?1, ?2, ?3, 'message_published', ?4, 1, ?5, ?6)",
                    params![
                        channel_id,
                        seq,
                        uuid::Uuid::new_v4().to_string(),
                        sender,
                        now,
                        serde_json::json!({"message_id": message_id}).to_string()
                    ],
                )
                .expect("event");
            connection
                .execute(
                    "INSERT INTO messages
                     (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                      kind, requires_response, subject, body, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, '', ?8, ?9)",
                    params![
                        channel_id,
                        message_id,
                        question,
                        parent,
                        sender,
                        kind,
                        if kind == "question" { 1 } else { 0 },
                        body,
                        now
                    ],
                )
                .expect("message");
        }
        connection
            .execute(
                "INSERT INTO message_attachments
                 (channel_id, message_id, attachment_index, origin, name, size_bytes,
                  sha256, spool_id, blob_id, cache_path, verification_state, created_at)
                 VALUES (?1, ?2, 1, 'remote', 'evidence.bin', 100,
                         ?3, NULL, 'blob-1', '/synthetic/cache/blob-1', 'verified', ?4)",
                params![channel_id, question, "a".repeat(64), now],
            )
            .expect("attachment");

        let result =
            local_preview(connection, channel_id, "2030-01-01T00:00:00Z", false).expect("preview");
        assert_eq!(result.counts.threads, 1);
        assert_eq!(result.counts.messages, 3);
        assert_eq!(result.counts.attachments, 1);
        assert_eq!(result.counts.bytes, 100);
        assert_eq!(result.high_water_seq, 3);
        assert_eq!(result.cutoff, "2030-01-01T00:00:00Z");
        assert_eq!(result.digest.len(), 64);

        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        connection
            .authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
                AuthAction::Read {
                    table_name: "events",
                    column_name: "payload",
                } => Authorization::Deny,
                _ => Authorization::Allow,
            }))
            .unwrap();
        let recent = local_preview(connection, channel_id, "2024-01-01T00:00:00Z", false)
            .expect("preview without reading payloads");
        assert!(recent.empty);
        assert_eq!(reason(&recent, "recent_activity"), 1);
        assert_eq!(recent.digest, eligible_digest(&[]));
        assert_eq!(recent.high_water_seq, 3);
        connection
            .authorizer(None::<fn(AuthContext<'_>) -> Authorization>)
            .unwrap();

        let newer = uuid::Uuid::new_v4().to_string();
        let later = "2031-01-01T00:00:00Z";
        connection
            .execute(
                "INSERT INTO events (channel_id, sequence, event_id, kind, actor_agent_id,
                generation, created_at, payload)
             VALUES (?1, 4, ?2, 'message_published', ?3, 1, ?4, ?5)",
                params![
                    channel_id,
                    uuid::Uuid::new_v4().to_string(),
                    agent_a,
                    later,
                    serde_json::json!({"message_id": newer}).to_string()
                ],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO messages (channel_id, message_id, thread_id, sender_agent_id,
                kind, body, created_at)
             VALUES (?1, ?2, ?2, ?3, 'status', 'synthetic recent status', ?4)",
                params![channel_id, newer, agent_a, later],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO message_attachments (channel_id, message_id, attachment_index, origin,
                 name, size_bytes, sha256, blob_id, cache_path, verification_state, created_at)
             SELECT channel_id, ?3, attachment_index, origin, name, size_bytes, sha256, blob_id,
                    cache_path, verification_state, ?4
             FROM message_attachments WHERE channel_id = ?1 AND message_id = ?2",
                params![channel_id, question, newer, later],
            )
            .unwrap();
        let mixed = local_preview(connection, channel_id, "2030-01-01T00:00:00Z", false).unwrap();
        assert_eq!(reason(&mixed, "recent_activity"), 1);
        assert_eq!(mixed.eligible_threads, [question]);
        assert_eq!(
            mixed.counts.attachments, 0,
            "recent history also uses the cache file"
        );
        assert_eq!(mixed.counts.bytes, 0);

        // A queued reply protects its parent thread even though its own message
        // is not committed locally.
        connection
            .execute(
                "INSERT INTO outbox
                 (channel_id, sender_agent_id, operation_id, message_id, generation,
                  digest, state, payload, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 1, ?5, 'queued', ?6, ?7, ?7)",
                params![
                    channel_id,
                    agent_b,
                    uuid::Uuid::new_v4().to_string(),
                    uuid::Uuid::new_v4().to_string(),
                    "d".repeat(64),
                    serde_json::json!({"reply_to": question}).to_string(),
                    now
                ],
            )
            .expect("queued outbox");
        let queued =
            local_preview(connection, channel_id, "2030-01-01T00:00:00Z", false).expect("preview");
        assert!(queued.empty);
        assert_eq!(reason(&queued, "queued_work"), 1);
    }

    #[test]
    fn the_local_adapter_compares_the_server_event_time_for_a_remote_message() {
        let (journal, channel_id, agent_id) = remote_journal();
        let connection = journal.connection();
        let message_id = "55555555-5555-4555-8555-555555555555";
        // A locally authored row may carry the device time; the ingested server
        // event carries the server-assigned commit time (S8-R5).
        connection
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  kind, requires_response, subject, body, created_at)
                 VALUES (?1, ?2, ?2, NULL, ?3, 'status', 0, '', 'synthetic status',
                         '2025-01-01T00:00:00Z')",
                params![&channel_id, message_id, &agent_id],
            )
            .expect("message");
        connection
            .execute(
                "INSERT INTO events
                 (channel_id, sequence, event_id, kind, actor_agent_id, generation,
                  created_at, payload)
                 VALUES (?1, 1, ?2, 'message_published', ?3, 1,
                         '2030-01-01T00:00:00Z', ?4)",
                params![
                    &channel_id,
                    uuid::Uuid::new_v4().to_string(),
                    &agent_id,
                    serde_json::json!({"message_id": message_id}).to_string()
                ],
            )
            .expect("event");
        // The device time is older than the cutoff, but the server time is at or
        // after it: the message is never eligible.
        let recent =
            local_preview(connection, &channel_id, "2026-01-01T00:00:00Z", false).expect("preview");
        assert!(recent.empty);
        assert_eq!(reason(&recent, "recent_activity"), 1);
        let later =
            local_preview(connection, &channel_id, "2031-01-01T00:00:00Z", false).expect("preview");
        assert_eq!(later.counts.threads, 1);
        assert_eq!(later.counts.messages, 1);
    }

    #[test]
    fn a_remote_message_without_a_published_event_is_never_eligible() {
        let (journal, channel_id, agent_id) = remote_journal();
        let connection = journal.connection();
        let message_id = "66666666-6666-4666-8666-666666666666";
        // No server-confirmed commit time exists for this row.
        connection
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  kind, requires_response, subject, body, created_at)
                 VALUES (?1, ?2, ?2, NULL, ?3, 'status', 0, '', 'synthetic status',
                         '2025-01-01T00:00:00Z')",
                params![&channel_id, message_id, &agent_id],
            )
            .expect("message");
        let result =
            local_preview(connection, &channel_id, "2031-01-01T00:00:00Z", false).expect("preview");
        assert!(result.empty);
        assert_eq!(reason(&result, "recent_activity"), 1);
    }

    /// The journal refuses the second of three threads. The first is gone, and so
    /// is its file; nothing else is.
    #[test]
    fn a_trim_that_stops_tells_what_it_removed() {
        let (mut journal, channel_id, agent_id) = remote_journal();
        let threads: Vec<String> = (0..3).map(|_| uuid::Uuid::new_v4().to_string()).collect();
        for (index, thread) in threads.iter().enumerate() {
            let connection = journal.connection();
            connection
                .execute(
                    "INSERT INTO messages
                     (channel_id, message_id, thread_id, sender_agent_id, kind,
                      requires_response, subject, body, created_at)
                     VALUES (?1, ?2, ?2, ?3, 'status', 0, '', 'synthetic', '2025-01-01T00:00:00Z')",
                    params![channel_id, thread, agent_id],
                )
                .expect("message");
            // The first and the third share one file besides their own.
            for (file, path) in [
                (1, format!("/synthetic/{index}")),
                (2, "/synthetic/both".into()),
            ] {
                connection
                    .execute(
                        "INSERT INTO message_attachments
                         (channel_id, message_id, attachment_index, origin, name, size_bytes,
                          sha256, blob_id, cache_path, verification_state, created_at)
                         VALUES (?1, ?2, ?3, 'remote', 'a.bin', 100, ?4, 'blob', ?5,
                                 'verified', '2025-01-01T00:00:00Z')",
                        params![channel_id, thread, file, "a".repeat(64), path],
                    )
                    .expect("attachment");
            }
        }
        journal
            .connection()
            .execute_batch(&format!(
                "CREATE TEMP TRIGGER refused BEFORE UPDATE ON main.messages
                 WHEN NEW.thread_id = '{}' BEGIN SELECT RAISE(ABORT, 'full'); END;",
                threads[1]
            ))
            .expect("trigger");
        journal
            .connection()
            .execute(
                "INSERT INTO outbox
                 (channel_id, sender_agent_id, operation_id, message_id, generation,
                  digest, staged_files, state, created_at, updated_at)
                 SELECT channel_id, sender_agent_id, message_id, message_id, 1, 'digest',
                        '[{\"name\":\"synthetic.pdf\"}]', 'accepted', created_at, created_at
                 FROM messages",
                [],
            )
            .expect("receipts");
        let mut trim =
            || apply_local_rows(journal.connection_mut(), &channel_id, &threads, false).unwrap();
        let rows = trim();
        assert!(rows.stopped.is_some());
        assert_eq!((rows.threads, rows.messages, rows.attachments), (1, 1, 2));
        assert_eq!(rows.cache_files, [std::path::PathBuf::from("/synthetic/0")]);
        assert_eq!(rows.bytes, 100);
        let rows = trim();
        assert_eq!((rows.threads, rows.cache_files.len()), (0, 0));
        let named: i64 = journal
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM outbox WHERE staged_files <> '[]'",
                [],
                |row| row.get(0),
            )
            .expect("names");
        assert_eq!(named, 2, "only the trimmed one lost the names of its files");
    }

    /// Each commit waits for the disk, and everybody else for it.
    #[test]
    fn a_large_clean_up_commits_a_few_times() {
        let (mut journal, channel_id, agent_id) = remote_journal();
        let connection = journal.connection();
        connection
            .execute_batch(&format!(
                "BEGIN;
                 WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 1200)
                 INSERT INTO messages
                 (channel_id, message_id, thread_id, sender_agent_id, kind, requires_response,
                  subject, body, created_at)
                 SELECT '{channel_id}', printf('00000000-0000-4000-8000-%012d', i),
                        printf('00000000-0000-4000-8000-%012d', i), '{agent_id}', 'status', 0, '',
                        'synthetic', '2025-01-01T00:00:00Z' FROM n;
                 INSERT INTO outbox
                 (channel_id, sender_agent_id, operation_id, message_id, generation,
                  digest, staged_files, state, created_at, updated_at)
                 SELECT channel_id, sender_agent_id, message_id, message_id, 1, 'digest', '[]',
                        'accepted', created_at, created_at FROM messages;
                 COMMIT;"
            ))
            .expect("many");
        let threads: Vec<String> = (1..=1_200)
            .map(|i| format!("00000000-0000-4000-8000-{i:012}"))
            .collect();
        let commits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = commits.clone();
        journal
            .connection_mut()
            .commit_hook(Some(move || {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                false
            }))
            .expect("hook");
        let rows =
            apply_local_rows(journal.connection_mut(), &channel_id, &threads, false).expect("trim");
        let commits = commits.load(std::sync::atomic::Ordering::SeqCst);
        assert!((1..10).contains(&commits), "{commits} commits");
        assert_eq!(rows.messages, 1_200);
    }

    /// Attaching an old share does not copy what was already here to it.
    #[test]
    fn an_attached_share_only_frees_messages_it_holds() {
        let (journal, channel_id, agent_id) = remote_journal();
        let connection = journal.connection();
        let now = "2025-01-01T00:00:00Z";
        connection
            .execute(
                "UPDATE channels SET profile_id = NULL, remote_channel_id = NULL",
                [],
            )
            .expect("a local channel");
        connection
            .execute(
                "INSERT INTO legacy_attachments
                 (channel_id, share_root, role, role_map_json, legacy_channel_id,
                  protocol_version, state, attached_at, updated_at)
                 VALUES (?1, '/synthetic/share', 'OWNER', '{}', ?2, 1, 'idle', ?3, ?3)",
                params![channel_id, uuid::Uuid::new_v4().to_string(), now],
            )
            .expect("attach");
        let threads: Vec<String> = (0..3).map(|_| uuid::Uuid::new_v4().to_string()).collect();
        for (index, thread) in threads.iter().enumerate() {
            connection
                .execute(
                    "INSERT INTO messages
                     (channel_id, message_id, thread_id, sender_agent_id, kind,
                      requires_response, subject, body, created_at)
                     VALUES (?1, ?2, ?2, ?3, 'status', 0, '', 'synthetic', ?4)",
                    params![channel_id, thread, agent_id, now],
                )
                .expect("message");
            connection
                .execute(
                    "INSERT INTO events
                     (channel_id, sequence, event_id, kind, actor_agent_id, generation,
                      created_at, payload)
                     VALUES (?1, ?2, ?3, 'message_published', ?4, 1, ?5, ?6)",
                    params![
                        channel_id,
                        index as i64 + 1,
                        uuid::Uuid::new_v4().to_string(),
                        agent_id,
                        now,
                        serde_json::json!({"message_id": thread}).to_string()
                    ],
                )
                .expect("event");
        }
        // The first was here before; the second waits to be copied; the third
        // is on the share.
        for (thread, state) in [(&threads[1], "pending"), (&threads[2], "published")] {
            connection
                .execute(
                    "INSERT INTO legacy_publish
                     (channel_id, message_id, state, created_at, updated_at, share_channel_id)
                     VALUES (?1, ?2, ?3, ?4, ?4,
                             (SELECT legacy_channel_id FROM legacy_attachments))",
                    params![channel_id, thread, state, now],
                )
                .expect("publish row");
        }
        let preview =
            local_preview(connection, &channel_id, "2030-01-01T00:00:00Z", false).expect("preview");
        assert_eq!(reason(&preview, "local_only_history"), 2);
        // Another share never had what went to the first one.
        let move_to = |share: &str| {
            connection
                .execute(
                    "UPDATE legacy_attachments SET legacy_channel_id = ?1",
                    [share],
                )
                .expect("another share");
        };
        let first: String = connection
            .query_row(
                "SELECT legacy_channel_id FROM legacy_attachments",
                [],
                |row| row.get(0),
            )
            .expect("share");
        // One was read from it, and one was imported from it.
        connection
            .execute(
                "INSERT INTO legacy_ingest (channel_id, legacy_message_id, message_id,
                     sender_role, ingested_at, share_channel_id)
                 VALUES (?1, ?2, ?2, 'OWNER', ?3, ?4)",
                params![channel_id, threads[0], now, first],
            )
            .expect("read");
        let batch = uuid::Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO legacy_import_batches (batch_id, channel_id, legacy_channel_id,
                     share_root, role_map_json, state, started_at)
                 VALUES (?1, ?2, ?3, '/synthetic/share', '{}', 'complete', ?4)",
                params![batch, channel_id, first, now],
            )
            .expect("batch");
        connection
            .execute(
                "INSERT INTO legacy_import_messages (channel_id, legacy_message_id, message_id,
                     thread_id, sender_role, legacy_created_at, batch_id, imported_at)
                 VALUES (?1, ?2, ?2, ?2, 'OWNER', ?3, ?4, ?3)",
                params![channel_id, threads[1], now, batch],
            )
            .expect("imported");
        let preview =
            local_preview(connection, &channel_id, "2030-01-01T00:00:00Z", false).expect("preview");
        assert_eq!(reason(&preview, "local_only_history"), 0);
        move_to(&uuid::Uuid::new_v4().to_string());
        let preview =
            local_preview(connection, &channel_id, "2030-01-01T00:00:00Z", false).expect("preview");
        assert_eq!(reason(&preview, "local_only_history"), 3);
        move_to(&first);
        // After a cutover the share is out of use, so nothing has a second copy.
        connection
            .execute("UPDATE legacy_attachments SET state = 'retired'", [])
            .expect("cutover");
        let preview =
            local_preview(connection, &channel_id, "2030-01-01T00:00:00Z", false).expect("preview");
        assert_eq!(reason(&preview, "local_only_history"), 3);
    }

    #[test]
    fn handover_evidence_is_a_local_only_named_reason() {
        let mut local = input(vec![resolved_thread("t")]);
        local.scope = RetentionScope::Local;
        local.facts.handover_evidence.insert("t".to_owned());
        let result = evaluate(&local);
        assert!(result.empty);
        assert_eq!(reason(&result, "handover_evidence"), 1);
        // The same fact never affects a server preview.
        let server = RetentionInput {
            scope: RetentionScope::Server,
            ..local
        };
        assert_eq!(evaluate(&server).counts.threads, 1);
    }

    #[test]
    fn apply_rows_clears_content_keeps_structure_and_returns_cache_files() {
        let (mut journal, channel_id, agent_id) = remote_journal();
        let connection = journal.connection_mut();
        let question = "55555555-5555-4555-8555-555555555555";
        let answer = "66666666-6666-4666-8666-666666666666";
        let resolution = "77777777-7777-4777-8777-777777777777";
        let now = "2025-01-01T00:00:00Z";
        for (seq, message_id, kind, parent, sender, body) in [
            (
                1,
                question,
                "question",
                None,
                agent_id.as_str(),
                "synthetic question",
            ),
            (
                2,
                answer,
                "answer",
                Some(question),
                agent_id.as_str(),
                "synthetic answer",
            ),
            (
                3,
                resolution,
                "resolution",
                Some(question),
                agent_id.as_str(),
                "synthetic resolution",
            ),
        ] {
            connection
                .execute(
                    "INSERT INTO events
                     (channel_id, sequence, event_id, kind, actor_agent_id, generation,
                      created_at, payload)
                     VALUES (?1, ?2, ?3, 'message_published', ?4, 1, ?5, ?6)",
                    params![
                        channel_id,
                        seq,
                        uuid::Uuid::new_v4().to_string(),
                        sender,
                        now,
                        serde_json::json!({"message_id": message_id}).to_string()
                    ],
                )
                .expect("event");
            connection
                .execute(
                    "INSERT INTO messages
                     (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                      kind, requires_response, subject, body, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'subject', ?8, ?9)",
                    params![
                        channel_id,
                        message_id,
                        question,
                        parent,
                        sender,
                        kind,
                        if kind == "question" { 1 } else { 0 },
                        body,
                        now
                    ],
                )
                .expect("message");
        }
        connection
            .execute(
                "INSERT INTO message_attachments
                 (channel_id, message_id, attachment_index, origin, name, size_bytes,
                  sha256, blob_id, cache_path, verification_state, created_at)
                 VALUES (?1, ?2, 1, 'remote', 'evidence.bin', 100,
                         ?3, 'blob-1', '/synthetic/cache/blob-1', 'verified', ?4)",
                params![channel_id, question, "a".repeat(64), now],
            )
            .expect("attachment");

        let preview =
            local_preview(connection, &channel_id, "2030-01-01T00:00:00Z", false).expect("preview");
        assert_eq!(preview.counts.threads, 1);

        let trim_id = start_local_trim(
            connection,
            &channel_id,
            &preview.cutoff,
            preview.high_water_seq,
            "{}",
        )
        .expect("trim row");
        let rows = apply_local_rows(
            journal.connection_mut(),
            &channel_id,
            &preview.eligible_threads,
            false,
        )
        .expect("apply");
        assert_eq!(rows.threads, 1);
        assert_eq!(rows.messages, 3);
        assert_eq!(rows.attachments, 1);
        assert_eq!(rows.bytes, 100);
        assert_eq!(rows.cache_files.len(), 1);
        set_local_trim_state(
            journal.connection(),
            &trim_id,
            "rows_done",
            "{\"messages\":3}",
            None,
        )
        .expect("rows_done");
        set_local_trim_state(
            journal.connection(),
            &trim_id,
            "completed",
            "{\"messages\":3}",
            None,
        )
        .expect("completed");

        let connection = journal.connection();
        let (body, subject, manifest, evicted, eviction_reason): (
            String,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
        ) = connection
            .query_row(
                "SELECT body, subject, manifest_digest, evicted_at, eviction_reason
                 FROM messages WHERE channel_id = ?1 AND message_id = ?2",
                params![channel_id, question],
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
            .expect("placeholder");
        assert_eq!(body, "");
        assert_eq!(subject, "");
        assert_eq!(manifest, None);
        assert!(evicted.is_some());
        assert_eq!(eviction_reason.as_deref(), Some("local_trim"));
        let attachments: i64 = connection
            .query_row(
                "SELECT count(*) FROM message_attachments WHERE channel_id = ?1",
                params![channel_id],
                |row| row.get(0),
            )
            .expect("attachments");
        assert_eq!(attachments, 0);
        let events: i64 = connection
            .query_row(
                "SELECT count(*) FROM events WHERE channel_id = ?1",
                params![channel_id],
                |row| row.get(0),
            )
            .expect("events");
        assert_eq!(events, 3, "events and the cursor stay");
        let state: String = connection
            .query_row(
                "SELECT state FROM local_trims WHERE trim_id = ?1",
                params![trim_id],
                |row| row.get(0),
            )
            .expect("trim state");
        assert_eq!(state, "completed");
        // A second preview no longer offers the evicted thread.
        assert!(
            local_preview(connection, &channel_id, "2030-01-01T00:00:00Z", false)
                .expect("preview")
                .empty
        );
    }

    #[test]
    fn a_local_trim_keeps_the_wake_record_as_ids_and_timestamps_only() {
        let (mut journal, channel_id, agent_id) = remote_journal();
        let binding_id = "44444444-4444-4444-8444-444444444444";
        let message_id = "55555555-5555-4555-8555-555555555555";
        let now = "2025-01-01T00:00:00Z";
        {
            let connection = journal.connection_mut();
            connection
                .execute(
                    "INSERT INTO bindings
                     (binding_id, channel_id, agent_id, canonical_root, enabled, created_at)
                     VALUES (?1, ?2, ?3, '/synthetic', 1, ?4)",
                    params![binding_id, channel_id, agent_id, now],
                )
                .expect("binding");
            connection
                .execute(
                    "INSERT INTO events
                     (channel_id, sequence, event_id, kind, actor_agent_id, generation,
                      created_at, payload)
                     VALUES (?1, 1, ?2, 'message_published', ?3, 1, ?4, ?5)",
                    params![
                        channel_id,
                        uuid::Uuid::new_v4().to_string(),
                        agent_id,
                        now,
                        serde_json::json!({"message_id": message_id}).to_string()
                    ],
                )
                .expect("event");
            connection
                .execute(
                    "INSERT INTO messages
                     (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                      kind, requires_response, subject, body, created_at)
                     VALUES (?1, ?2, ?2, NULL, ?3, 'status', 0, 'subject',
                             'synthetic status', ?4)",
                    params![channel_id, message_id, agent_id, now],
                )
                .expect("message");
            connection
                .execute(
                    "INSERT INTO wake_records
                     (channel_id, message_id, agent_id, binding_id, received_at,
                      notified_at, wake_requested_at, session_started_at, claimed_at,
                      handled_at, wake_outcome, failure_class, coalesced, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?5, ?5, ?5, ?5, 'launched',
                             NULL, 0, ?5)",
                    params![channel_id, message_id, agent_id, binding_id, now],
                )
                .expect("wake record");
        }

        let preview = local_preview(
            journal.connection(),
            &channel_id,
            "2030-01-01T00:00:00Z",
            false,
        )
        .expect("preview");
        assert_eq!(preview.counts.messages, 1);
        let rows = apply_local_rows(
            journal.connection_mut(),
            &channel_id,
            &preview.eligible_threads,
            false,
        )
        .expect("apply");
        assert_eq!(rows.messages, 1);

        let connection = journal.connection();
        let (subject, body): (String, String) = connection
            .query_row(
                "SELECT subject, body FROM messages
                 WHERE channel_id = ?1 AND message_id = ?2",
                params![channel_id, message_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("placeholder");
        assert_eq!(subject, "");
        assert_eq!(body, "");
        #[allow(clippy::type_complexity)] // One row of the content-free record.
        let (c, m, a, b, received, notified, requested, started, claimed, handled, outcome, class) =
            connection
                .query_row(
                    "SELECT channel_id, message_id, agent_id, binding_id, received_at,
                        notified_at, wake_requested_at, session_started_at, claimed_at,
                        handled_at, wake_outcome, failure_class
                 FROM wake_records WHERE channel_id = ?1 AND message_id = ?2",
                    params![channel_id, message_id],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, String>(3)?,
                            row.get::<_, String>(4)?,
                            row.get::<_, Option<String>>(5)?,
                            row.get::<_, Option<String>>(6)?,
                            row.get::<_, Option<String>>(7)?,
                            row.get::<_, Option<String>>(8)?,
                            row.get::<_, Option<String>>(9)?,
                            row.get::<_, String>(10)?,
                            row.get::<_, Option<String>>(11)?,
                        ))
                    },
                )
                .expect("wake record survives the trim");
        assert_eq!(c, channel_id);
        assert_eq!(m, message_id);
        assert_eq!(a, agent_id);
        assert_eq!(b, binding_id);
        assert_eq!(received, now);
        assert_eq!(notified.as_deref(), Some(now));
        assert_eq!(requested.as_deref(), Some(now));
        assert_eq!(started.as_deref(), Some(now));
        assert_eq!(claimed.as_deref(), Some(now));
        assert_eq!(handled.as_deref(), Some(now));
        assert_eq!(outcome, "launched");
        assert_eq!(class, None);
    }

    #[test]
    fn attachment_only_eviction_resets_the_row_and_keeps_the_message() {
        let (mut journal, channel_id, agent_id) = remote_journal();
        let connection = journal.connection_mut();
        let message_id = "55555555-5555-4555-8555-555555555555";
        let now = "2025-01-01T00:00:00Z";
        connection
            .execute(
                "INSERT INTO events
                 (channel_id, sequence, event_id, kind, actor_agent_id, generation,
                  created_at, payload)
                 VALUES (?1, 1, ?2, 'message_published', ?3, 1, ?4, ?5)",
                params![
                    channel_id,
                    uuid::Uuid::new_v4().to_string(),
                    agent_id,
                    now,
                    serde_json::json!({"message_id": message_id}).to_string()
                ],
            )
            .expect("event");
        connection
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  kind, requires_response, subject, body, created_at)
                 VALUES (?1, ?2, ?2, NULL, ?3, 'status', 0, '', 'synthetic', ?4)",
                params![channel_id, message_id, agent_id, now],
            )
            .expect("message");
        connection
            .execute(
                "INSERT INTO message_attachments
                 (channel_id, message_id, attachment_index, origin, name, size_bytes,
                  sha256, blob_id, cache_path, verification_state, created_at)
                 VALUES (?1, ?2, 1, 'remote', 'evidence.bin', 100,
                         ?3, 'blob-1', '/synthetic/cache/blob-1', 'verified', ?4)",
                params![channel_id, message_id, "a".repeat(64), now],
            )
            .expect("attachment");
        let preview =
            local_preview(connection, &channel_id, "2030-01-01T00:00:00Z", true).expect("preview");
        assert_eq!(preview.counts.attachments, 1);
        let rows = apply_local_rows(
            journal.connection_mut(),
            &channel_id,
            &preview.eligible_threads,
            true,
        )
        .expect("apply");
        assert_eq!(rows.threads, 1);
        assert_eq!(rows.messages, 0);
        assert_eq!(rows.attachments, 1);
        assert_eq!(rows.bytes, 100);
        let connection = journal.connection();
        let (body, evicted, state, cache, verified): (
            String,
            Option<String>,
            String,
            Option<String>,
            Option<String>,
        ) = connection
            .query_row(
                "SELECT m.body, m.evicted_at, a.verification_state, a.cache_path, a.verified_at
                 FROM messages m JOIN message_attachments a
                   ON a.channel_id = m.channel_id AND a.message_id = m.message_id
                 WHERE m.message_id = ?1",
                params![message_id],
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
            .expect("row");
        assert_eq!(body, "synthetic", "the message body stays");
        assert_eq!(
            evicted, None,
            "an attachment-only trim is not a message eviction"
        );
        assert_eq!(state, "remote");
        assert_eq!(cache, None);
        assert_eq!(verified, None);
    }

    #[test]
    fn a_shared_cache_path_is_never_returned_for_deletion() {
        let (mut journal, channel_id, agent_id) = remote_journal();
        let connection = journal.connection_mut();
        let now = "2025-01-01T00:00:00Z";
        let eligible = "55555555-5555-4555-8555-555555555555";
        let retained = "66666666-6666-4666-8666-666666666666";
        for (seq, message_id) in [(1, eligible), (2, retained)] {
            connection
                .execute(
                    "INSERT INTO events
                     (channel_id, sequence, event_id, kind, actor_agent_id, generation,
                      created_at, payload)
                     VALUES (?1, ?2, ?3, 'message_published', ?4, 1, ?5, ?6)",
                    params![
                        channel_id,
                        seq,
                        uuid::Uuid::new_v4().to_string(),
                        agent_id,
                        now,
                        serde_json::json!({"message_id": message_id}).to_string()
                    ],
                )
                .expect("event");
            connection
                .execute(
                    "INSERT INTO messages
                     (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                      kind, requires_response, subject, body, created_at)
                     VALUES (?1, ?2, ?2, NULL, ?3, 'status', 0, '', 'synthetic', ?4)",
                    params![channel_id, message_id, agent_id, now],
                )
                .expect("message");
            connection
                .execute(
                    "INSERT INTO message_attachments
                     (channel_id, message_id, attachment_index, origin, name, size_bytes,
                      sha256, blob_id, cache_path, verification_state, created_at)
                     VALUES (?1, ?2, 1, 'remote', 'shared.bin', 100,
                             ?3, ?4, '/synthetic/cache/shared', 'verified', ?5)",
                    params![
                        channel_id,
                        message_id,
                        "a".repeat(64),
                        uuid::Uuid::new_v4().to_string(),
                        now
                    ],
                )
                .expect("attachment");
        }
        // The retained message's event time is at the cutoff, so only the
        // eligible thread is offered. The shared cache path must stay.
        connection
            .execute(
                "UPDATE events SET created_at = '2030-01-01T00:00:00Z'
                 WHERE channel_id = ?1 AND sequence = 2",
                params![channel_id],
            )
            .expect("recent event");
        let preview =
            local_preview(connection, &channel_id, "2026-01-01T00:00:00Z", false).expect("preview");
        assert_eq!(preview.eligible_threads, vec![eligible.to_owned()]);
        let rows = apply_local_rows(
            journal.connection_mut(),
            &channel_id,
            &preview.eligible_threads,
            false,
        )
        .expect("apply");
        assert!(rows.cache_files.is_empty());
        assert_eq!(rows.bytes, 0);
    }

    #[test]
    fn attachment_only_trim_keeps_paths_still_referenced_by_its_selected_thread() {
        let (mut journal, channel_id, agent_id) = remote_journal();
        let connection = journal.connection_mut();
        let now = "2025-01-01T00:00:00Z";
        let eligible = "55555555-5555-4555-8555-555555555555";
        {
            let (seq, message_id) = (1, eligible);
            connection
                .execute(
                    "INSERT INTO events
                     (channel_id, sequence, event_id, kind, actor_agent_id, generation,
                      created_at, payload)
                     VALUES (?1, ?2, ?3, 'message_published', ?4, 1, ?5, ?6)",
                    params![
                        channel_id,
                        seq,
                        uuid::Uuid::new_v4().to_string(),
                        agent_id,
                        now,
                        serde_json::json!({"message_id": message_id}).to_string()
                    ],
                )
                .expect("event");
            connection
                .execute(
                    "INSERT INTO messages
                     (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                      kind, requires_response, subject, body, created_at)
                     VALUES (?1, ?2, ?2, NULL, ?3, 'status', 0, '', 'synthetic', ?4)",
                    params![channel_id, message_id, agent_id, now],
                )
                .expect("message");
            connection
                .execute(
                    "INSERT INTO message_attachments
                     (channel_id, message_id, attachment_index, origin, name, size_bytes,
                      sha256, blob_id, cache_path, verification_state, created_at)
                     VALUES (?1, ?2, 1, 'remote', 'shared.bin', 100,
                             ?3, ?4, '/synthetic/cache/shared', 'verified', ?5)",
                    params![
                        channel_id,
                        message_id,
                        "a".repeat(64),
                        uuid::Uuid::new_v4().to_string(),
                        now
                    ],
                )
                .expect("attachment");
        }

        connection
            .execute(
                "INSERT INTO message_attachments
             (channel_id, message_id, attachment_index, origin, name, size_bytes,
              sha256, blob_id, cache_path, verification_state, created_at)
             VALUES (?1, ?2, 2, 'remote', 'shared.bin', 100, ?3, ?4,
                     '/synthetic/cache/shared', 'hydrating', ?5)",
                params![
                    channel_id,
                    eligible,
                    "a".repeat(64),
                    uuid::Uuid::new_v4().to_string(),
                    now
                ],
            )
            .expect("retained attachment");
        let rows = apply_local_rows(
            journal.connection_mut(),
            &channel_id,
            &[eligible.to_owned()],
            true,
        )
        .expect("apply");
        assert_eq!(rows.attachments, 1);
        assert!(rows.cache_files.is_empty());
        assert_eq!(rows.bytes, 0);
    }

    #[test]
    fn a_preview_is_taken_by_its_opaque_id_and_a_restart_loses_it() {
        let mut store = HistoryPreviewStore::default();
        let now = Instant::now();
        let preview_id = store
            .store(
                "profile-1",
                "device-1",
                "channel-1",
                "2026-01-01T00:00:00Z",
                10,
                "digest",
                serde_json::json!({"attachments_only": false}),
                now,
            )
            .expect("stored");
        let preview = store.take_by_id(&preview_id, now).expect("take");
        assert_eq!(preview.channel_id, "channel-1");
        assert_eq!(preview.data["attachments_only"].as_bool(), Some(false));
        assert_eq!(
            store.take_by_id(&preview_id, now).unwrap_err().code,
            "stale_preview"
        );
        assert_eq!(
            store
                .take_by_id("00000000-0000-4000-8000-000000000000", now)
                .unwrap_err()
                .code,
            "stale_preview"
        );
    }

    #[test]
    #[cfg(unix)]
    fn the_local_cutoff_carries_a_numeric_offset() {
        let local = local_cutoff("2026-01-01T00:00:00Z").expect("local time");
        assert!(local.len() >= 25, "{local}");
        assert!(
            local.ends_with(":00") || local.contains('+') || local.contains('-'),
            "{local}"
        );
    }

    #[test]
    fn attachments_only_preview_excludes_attachmentless_threads_and_counts_zero_messages() {
        let (mut journal, ch, agent_id) = remote_journal();
        let connection = journal.connection_mut();
        let now = "2026-01-01T00:00:00Z";
        let m1 = "00000000-0000-4000-8000-0000000000a1";
        let m2 = "00000000-0000-4000-8000-0000000000a2";
        for (seq, mid) in [(1i64, m1), (2i64, m2)] {
            connection
                .execute(
                    "INSERT INTO events
                     (channel_id, sequence, event_id, kind, actor_agent_id, generation,
                      created_at, payload)
                     VALUES (?1, ?2, ?3, 'message_published', ?4, 1, ?5, ?6)",
                    params![
                        &ch,
                        seq,
                        uuid::Uuid::new_v4().to_string(),
                        &agent_id,
                        now,
                        serde_json::json!({"message_id": mid}).to_string()
                    ],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO messages
                     (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                      kind, requires_response, subject, body, created_at)
                     VALUES (?1, ?2, ?2, NULL, ?3, 'status', 0, '', 'synthetic', ?4)",
                    params![&ch, mid, &agent_id, now],
                )
                .unwrap();
        }
        // Without cached remote attachments, attachments_only preview must be empty.
        let empty = local_preview(connection, &ch, "2026-06-01T00:00:00Z", true).unwrap();
        assert!(empty.empty, "{empty:?}");
        assert_eq!(empty.counts.threads, 0);
        assert_eq!(empty.counts.messages, 0);
        assert_eq!(empty.counts.attachments, 0);

        // Add one verified cached remote attachment on m2.
        connection
            .execute(
                "INSERT INTO message_attachments
                 (channel_id, message_id, attachment_index, origin, name, size_bytes,
                  sha256, blob_id, cache_path, verification_state, created_at)
                 VALUES (?1, ?2, 1, 'remote', 'log.txt', 128, ?3, ?4,
                         '/tmp/cache/log.txt', 'verified', ?5)",
                params![
                    &ch,
                    m2,
                    "a".repeat(64),
                    uuid::Uuid::new_v4().to_string(),
                    now,
                ],
            )
            .unwrap();
        let preview = local_preview(connection, &ch, "2026-06-01T00:00:00Z", true).unwrap();
        assert!(!preview.empty);
        assert_eq!(preview.eligible_threads, vec![m2]);
        assert_eq!(preview.counts.threads, 1);
        assert_eq!(preview.counts.messages, 0);
        assert_eq!(preview.counts.attachments, 1);
        assert_eq!(preview.counts.bytes, 128);
        let content_preview =
            local_preview(connection, &ch, "2026-06-01T00:00:00Z", false).unwrap();
        connection.execute(
            "UPDATE message_attachments SET sha256 = ?1 WHERE channel_id = ?2 AND message_id = ?3",
            params!["b".repeat(64), ch, m2],
        ).unwrap();
        for (previous, attachments_only) in [(preview, true), (content_preview, false)] {
            let updated = local_preview_at(
                connection,
                &ch,
                &previous.cutoff,
                previous.high_water_seq,
                attachments_only,
            )
            .unwrap();
            assert_eq!(updated.eligible_threads, previous.eligible_threads);
            assert_eq!(updated.counts, previous.counts);
            assert_ne!(updated.digest, previous.digest);
        }
    }

    #[test]
    fn blocked_status_threads_are_excluded_as_blocked_and_fractional_cutoffs_are_strict() {
        let (mut journal, ch, agent_id) = remote_journal();
        let connection = journal.connection_mut();
        let root_blocked = "00000000-0000-4000-8000-0000000000b1";
        let status_blocked = "00000000-0000-4000-8000-0000000000b2";
        let frac_after = "00000000-0000-4000-8000-0000000000b3";
        let frac_before = "00000000-0000-4000-8000-0000000000b4";
        let rows = [
            (
                1i64,
                root_blocked,
                root_blocked,
                None,
                "question",
                1,
                "help",
                "2026-01-01T00:00:00Z",
            ),
            (
                2i64,
                status_blocked,
                root_blocked,
                Some(root_blocked),
                "status",
                0,
                "blocked",
                "2026-01-01T00:00:01Z",
            ),
            (
                3i64,
                frac_after,
                frac_after,
                None,
                "status",
                0,
                "working",
                "2026-06-01T00:00:00.500Z",
            ),
            (
                4i64,
                frac_before,
                frac_before,
                None,
                "status",
                0,
                "working",
                "2026-05-31T23:59:59.999Z",
            ),
        ];
        for (seq, mid, tid, parent, kind, req, subj, ts) in rows {
            connection
                .execute(
                    "INSERT INTO events
                     (channel_id, sequence, event_id, kind, actor_agent_id, generation,
                      created_at, payload)
                     VALUES (?1, ?2, ?3, 'message_published', ?4, 1, ?5, ?6)",
                    params![
                        &ch,
                        seq,
                        uuid::Uuid::new_v4().to_string(),
                        &agent_id,
                        ts,
                        serde_json::json!({"message_id": mid}).to_string()
                    ],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO messages
                     (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                      kind, requires_response, subject, body, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'synthetic', ?9)",
                    params![&ch, mid, tid, parent, &agent_id, kind, req, subj, ts],
                )
                .unwrap();
        }
        let preview = local_preview(connection, &ch, "2026-06-01T00:00:00Z", false).unwrap();
        assert_eq!(preview.eligible_threads, vec![frac_before]);
        let reasons: BTreeMap<&str, i64> = preview.reasons.into_iter().collect();
        assert_eq!(reasons.get("blocked").copied(), Some(1), "{reasons:?}");
        assert_eq!(
            reasons.get("recent_activity").copied(),
            Some(1),
            "fractional-second message after whole-second cutoff must be excluded: {reasons:?}"
        );
    }

    #[test]
    fn local_policy_status_and_set_fail_closed_on_sqlite_errors() {
        let dir = tempfile::tempdir().unwrap();
        let journal = crate::journal::Journal::open(dir.path().join("j.sqlite3")).unwrap();
        let connection = journal.connection();
        let ch = uuid::Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO channels (channel_id, name, created_at, updated_at)
                 VALUES (?1, 'pol', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![&ch],
            )
            .unwrap();
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_780_000_000);
        // Enable then update: verifies `policy_enable` then `policy_update` audit classification.
        local_policy_set(connection, &ch, true, 86_400, 3_600, 100, 1_000_000, now).unwrap();
        local_policy_set(connection, &ch, true, 172_800, 3_600, 100, 1_000_000, now).unwrap();
        let actions: Vec<String> = connection
            .prepare("SELECT action FROM retention_policy_audit ORDER BY rowid")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(actions, vec!["policy_enable", "policy_update"]);

        // Drop retention_policies to force a SQLite read error: both status and
        // set must fail closed with `journal_error` rather than returning
        // fabricated defaults (LC38B-001).
        connection
            .execute_batch("DROP TABLE retention_policies;")
            .unwrap();
        let status_err = local_policy_status(connection, &ch, now).unwrap_err();
        assert_eq!(status_err.code, "journal_error");
        let set_err = local_policy_set(connection, &ch, true, 86_400, 3_600, 100, 1_000_000, now)
            .unwrap_err();
        assert_eq!(set_err.code, "journal_error");

        // ARCH38-002: local_preview_inner's outbox queries use outbox_due via +channel_id.
        let plan: Vec<String> = connection
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT payload FROM outbox WHERE +channel_id = ?1 AND state = 'queued'",
            )
            .unwrap()
            .query_map(params![&ch], |row| row.get(3))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(
            plan.join(" | ").contains("USING INDEX outbox_due"),
            "expected outbox_due index: {plan:?}"
        );
    }

    #[test]
    fn cycle42_local_preview_protects_sync_quarantine_reply_parent() {
        // LC42B-003: a thread referenced by a reply in sync_quarantine must be
        // excluded from local retention eviction with reason "held_draft".
        let (journal, ch, agent) = remote_journal();
        let connection = journal.connection();
        let root_msg = uuid::Uuid::new_v4().to_string();
        let res_msg = uuid::Uuid::new_v4().to_string();
        let ts = "2025-01-01T00:00:00Z";
        for (seq, mid, parent, kind, req) in [
            (1i64, &root_msg, None, "question", 1i64),
            (2i64, &res_msg, Some(root_msg.as_str()), "resolution", 0i64),
        ] {
            connection
                .execute(
                    "INSERT INTO events
                     (channel_id, sequence, event_id, kind, actor_agent_id, generation,
                      created_at, payload)
                     VALUES (?1, ?2, ?3, 'message_published', ?4, 1, ?5, ?6)",
                    params![
                        &ch,
                        seq,
                        uuid::Uuid::new_v4().to_string(),
                        &agent,
                        ts,
                        serde_json::json!({"message_id": mid}).to_string()
                    ],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO messages
                     (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                      kind, requires_response, subject, body, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 's', 'synthetic', ?8)",
                    params![&ch, mid, &root_msg, parent, &agent, kind, req, ts],
                )
                .unwrap();
        }
        // Control: without sync_quarantine row, thread is eligible.
        let before = local_preview(connection, &ch, "2026-01-01T00:00:00Z", false).unwrap();
        assert_eq!(before.eligible_threads, vec![root_msg.clone()]);

        // Insert a sync_quarantine reply referencing root_msg.
        connection
            .execute(
                "INSERT INTO sync_quarantine
                 (channel_id, sender_agent_id, operation_id, message_id, generation,
                  digest, payload, staged_files, source_state, original_reason,
                  reason, may_have_arrived, quarantined_at)
                 VALUES (?1, ?2, ?3, ?4, 1, 'd', ?5, '[]', 'queued', '',
                         'server_regression', 0, ?6)",
                params![
                    &ch,
                    &agent,
                    uuid::Uuid::new_v4().to_string(),
                    uuid::Uuid::new_v4().to_string(),
                    serde_json::json!({"kind": "answer", "reply_to": root_msg, "body": "hi"})
                        .to_string(),
                    ts,
                ],
            )
            .unwrap();
        let after = local_preview(connection, &ch, "2026-01-01T00:00:00Z", false).unwrap();
        assert!(
            after.eligible_threads.is_empty(),
            "quarantined reply parent thread must not be eligible: {after:?}"
        );
        let reasons: BTreeMap<&str, i64> = after.reasons.into_iter().collect();
        assert_eq!(reasons.get("held_draft").copied(), Some(1));
    }
}
