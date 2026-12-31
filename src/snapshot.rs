//! Operator-only bounded snapshot of local channels, bindings and threads.
//!
//! The snapshot is read-only and carries immutable IDs so a terminal view can
//! keep its selection across refreshes. It never accepts a session capability:
//! agent identity is not mutable through this path. Large journals are not
//! rejected wholesale: the channel list stays available and each channel keeps
//! a bounded recent history with explicit truncation flags. The journal itself
//! is never modified.

use crate::domain::ErrorBody;
use crate::messages;
use crate::profiles::{self, ProfileRuntime};
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAX_CHANNELS: usize = 100;
const MAX_BINDINGS_PER_CHANNEL: usize = 10;
const MAX_ROOT_CHARS: usize = 256;
const MAX_MESSAGES_PER_CHANNEL: usize = 100;
const MAX_HELD_DRAFTS: usize = 20;
const MAX_ROSTER: usize = 50;
/// What stays of a roster when the snapshot is too large.
const SHORT_ROSTER: usize = 5;
const MAX_MESSAGE_BYTES: usize = 192 * 1024;
const MIN_CHANNEL_BUDGET: usize = 1024;
const MAX_CHANNEL_BUDGET: usize = 128 * 1024;
/// Leave room for the response envelope and request metadata.
const WIRE_RESERVE: usize = 16 * 1024;

/// A coordination read older than this is stale and blocks a mutation until the
/// operator refreshes it.
pub const COORDINATION_STALE_AFTER: Duration = Duration::from_secs(30);
/// The bounded uncertain-effect list carried by the snapshot block.
pub const MAX_UNCERTAIN_EFFECTS: usize = 8;

/// One notice receipt remembered for the operator's own agent (F-038).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StandDownReceipt {
    pub event_id: String,
    pub revision: i64,
    pub acknowledged: bool,
}

/// One read-only uncertain effect: IDs and a state word only, never the opaque
/// `effect_ref`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UncertainEffect {
    pub effect_id: String,
    pub work_id: String,
    pub phase: String,
}

/// The operation ID of the latest transfer or leave, so the handover view can
/// read its receipt through the reused receipt command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LastTransition {
    pub operation_id: String,
    pub kind: String,
}

/// One channel's in-memory coordination cache entry (F-038). It is never
/// persisted: the service rebuilds it from the next server read, and a restart
/// leaves every channel `stale` until the operator fetches again (S6-R1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedCoordination {
    pub generation: i64,
    pub holder_agent_id: Option<String>,
    pub holder_agent_name: Option<String>,
    pub revision: i64,
    pub self_request: i64,
    pub self_agent_id: Option<String>,
    pub fetched_at: Instant,
    pub fetched_at_epoch: i64,
    pub invalidated: bool,
    pub my_stand_down: Option<StandDownReceipt>,
    pub pending_proposals_count: usize,
    pub assignments_count: usize,
    pub duties_count: usize,
    pub reconcile_required_count: usize,
    pub uncertain_effects: Vec<UncertainEffect>,
    pub last_transition: Option<LastTransition>,
}

/// The daemon's coordination cache, keyed by local channel ID. IDs, integers,
/// state words and bounded labels only; never a body, reason, handover text,
/// uncertain-effect reference or invitation secret.
#[derive(Debug, Clone, Default)]
pub struct CoordinationCache {
    entries: HashMap<String, CachedCoordination>,
}

impl CoordinationCache {
    /// Fill one entry from a successful coordination read. The previous
    /// `last_transition` survives, because the read route does not carry it.
    pub fn fill(
        &mut self,
        channel_id: &str,
        generation: i64,
        self_agent_id: Option<String>,
        read: &Value,
    ) {
        let holder_agent_id = read
            .pointer("/coordinator/holder_agent_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let holder_agent_name = holder_agent_id.as_ref().and_then(|holder| {
            read.get("eligible_members")
                .and_then(Value::as_array)
                .and_then(|members| {
                    members.iter().find_map(|member| {
                        (member.get("agent_id").and_then(Value::as_str) == Some(holder.as_str()))
                            .then(|| member.get("agent_name").and_then(Value::as_str))
                            .flatten()
                            .map(|name| crate::terminal_text::sanitize(name, 32))
                    })
                })
        });
        let my_stand_down = read
            .get("receipts")
            .and_then(Value::as_array)
            .and_then(|receipts| {
                receipts
                    .iter()
                    .filter(|receipt| {
                        receipt.get("notice").and_then(Value::as_str) == Some("stand_down")
                            && crate::workers::receipt_is_for(receipt, self_agent_id.as_deref())
                    })
                    .filter_map(|receipt| {
                        Some(StandDownReceipt {
                            event_id: receipt.get("event_id")?.as_str()?.to_owned(),
                            revision: receipt.get("revision")?.as_i64()?,
                            acknowledged: receipt
                                .get("acknowledged_at")
                                .is_some_and(|value| !value.is_null()),
                        })
                    })
                    .max_by_key(|receipt| receipt.revision)
            });
        let assignments = read.get("assignments").and_then(Value::as_array);
        let assignments_count = assignments.map_or(0, Vec::len);
        let reconcile_required_count = assignments.map_or(0, |items| {
            items
                .iter()
                .filter(|item| {
                    item.get("reconcile_required")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                })
                .count()
        });
        let uncertain_effects = read
            .get("uncertain_effects")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .take(MAX_UNCERTAIN_EFFECTS)
                    .filter_map(|item| {
                        Some(UncertainEffect {
                            effect_id: item.get("effect_id")?.as_str()?.to_owned(),
                            work_id: item.get("work_id")?.as_str()?.to_owned(),
                            phase: crate::terminal_text::sanitize(item.get("phase")?.as_str()?, 16),
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let last_transition = self
            .entries
            .get(channel_id)
            .and_then(|entry| entry.last_transition.clone());
        self.entries.insert(
            channel_id.to_owned(),
            CachedCoordination {
                generation,
                holder_agent_id,
                holder_agent_name,
                revision: read
                    .pointer("/coordinator/revision")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
                self_request: read
                    .pointer("/coordinator/self_request")
                    .and_then(Value::as_i64)
                    .unwrap_or(1),
                self_agent_id,
                fetched_at: Instant::now(),
                fetched_at_epoch: epoch_now(),
                invalidated: false,
                my_stand_down,
                pending_proposals_count: read
                    .get("pending_proposals")
                    .and_then(Value::as_array)
                    .map_or(0, |proposals| {
                        // The list also shows what ran out lately.
                        proposals
                            .iter()
                            .filter(|proposal| proposal["state"] != "expired")
                            .count()
                    }),
                assignments_count,
                duties_count: read
                    .get("duties")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len),
                reconcile_required_count,
                uncertain_effects,
                last_transition,
            },
        );
    }

    /// Mark one entry stale without discarding it, so a view can still show the
    /// last known holder and revision while refusing a mutation.
    pub fn invalidate(&mut self, channel_id: &str) {
        if let Some(entry) = self.entries.get_mut(channel_id) {
            entry.invalidated = true;
        }
    }

    /// A generation change observed by catch-up invalidates the cached read.
    pub fn invalidate_generation(&mut self, channel_id: &str, generation: i64) {
        if let Some(entry) = self.entries.get_mut(channel_id)
            && entry.generation != generation
        {
            entry.invalidated = true;
        }
    }

    /// Record the latest transfer or leave so the handover view can read its
    /// receipt, and invalidate the cached coordination block so consumers fetch
    /// a fresh read from the server instead of relying on stale counts/holder.
    pub fn note_transition(
        &mut self,
        channel_id: &str,
        operation_id: &str,
        kind: &str,
        _result: &Value,
    ) {
        let last = LastTransition {
            operation_id: operation_id.to_owned(),
            kind: kind.to_owned(),
        };
        if let Some(entry) = self.entries.get_mut(channel_id) {
            entry.last_transition = Some(last);
            entry.invalidated = true;
        } else {
            self.entries.insert(
                channel_id.to_owned(),
                CachedCoordination {
                    generation: 0,
                    holder_agent_id: None,
                    holder_agent_name: None,
                    revision: 0,
                    self_request: 1,
                    self_agent_id: None,
                    fetched_at: Instant::now(),
                    fetched_at_epoch: 0,
                    invalidated: true,
                    my_stand_down: None,
                    pending_proposals_count: 0,
                    assignments_count: 0,
                    duties_count: 0,
                    reconcile_required_count: 0,
                    uncertain_effects: Vec::new(),
                    last_transition: Some(last),
                },
            );
        }
    }

    /// The bounded block for one channel. `stale` is true before the first
    /// fetch, after a restart, after the freshness window, after an observed
    /// catch-up change, or after the channel generation moved.
    pub fn block(&self, channel_id: &str, generation: i64) -> Value {
        let Some(entry) = self.entries.get(channel_id) else {
            return json!({
                "holder_agent_id": Value::Null,
                "holder_agent_name": Value::Null,
                "revision": 0,
                "self_request": 1,
                "fetched_at": Value::Null,
                "stale": true,
                "my_stand_down": Value::Null,
                "pending_proposals_count": 0,
                "assignments_count": 0,
                "duties_count": 0,
                "reconcile_required_count": 0,
                "uncertain_effects": Vec::<Value>::new(),
                "last_transition": Value::Null,
            });
        };
        let stale = entry.invalidated
            || entry.generation != generation
            || entry.fetched_at.elapsed() > COORDINATION_STALE_AFTER;
        json!({
            "holder_agent_id": entry.holder_agent_id,
            "holder_agent_name": entry.holder_agent_name,
            "revision": entry.revision,
            "self_request": entry.self_request,
            "fetched_at": entry.fetched_at_epoch,
            "stale": stale,
            "my_stand_down": entry.my_stand_down.as_ref().map(|receipt| json!({
                "event_id": receipt.event_id,
                "revision": receipt.revision,
                "acknowledged": receipt.acknowledged,
            })),
            "pending_proposals_count": entry.pending_proposals_count,
            "assignments_count": entry.assignments_count,
            "duties_count": entry.duties_count,
            "reconcile_required_count": entry.reconcile_required_count,
            "uncertain_effects": entry.uncertain_effects.iter().map(|effect| json!({
                "effect_id": effect.effect_id,
                "work_id": effect.work_id,
                "phase": effect.phase,
            })).collect::<Vec<_>>(),
            "last_transition": entry.last_transition.as_ref().map(|last| json!({
                "operation_id": last.operation_id,
                "kind": last.kind,
            })),
        })
    }
}

fn epoch_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

pub fn snapshot(
    connection: &Connection,
    runtime: &ProfileRuntime,
    state_dir: &std::path::Path,
    coordination: &CoordinationCache,
) -> Result<Value, ErrorBody> {
    let local_identity = crate::session::Identity::local(state_dir);
    let channel_count: i64 = count(connection, "channels", None)?;
    let mut statement = connection
        .prepare(&format!(
            "SELECT c.channel_id, c.name, c.generation, c.desired_state,
                    c.observed_state, c.profile_id, p.name, c.remote_channel_id,
                    p.observed_state, p.account_id, p.device_id,
                    {},
                    COALESCE(s.state, 'idle'), COALESCE(s.last_seq, 0),
                    s.snapshot_head, s.last_error, c.detached_at, c.cache_cleared_at
             FROM channels c
             LEFT JOIN profiles p ON p.profile_id = c.profile_id
             LEFT JOIN sync_cursors s ON s.channel_id = c.channel_id
                                    AND s.device_id = p.device_id
             ORDER BY (c.profile_id IS NOT NULL), COALESCE(p.name, ''),
                      c.name, c.channel_id
             LIMIT ?1",
            crate::sync::FIRST_VISIBLE
        ))
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map(params![MAX_CHANNELS as i64], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, Option<String>>(8)?,
                row.get::<_, Option<String>>(9)?,
                row.get::<_, Option<String>>(10)?,
                row.get::<_, i64>(11)?,
                row.get::<_, String>(12)?,
                row.get::<_, i64>(13)?,
                row.get::<_, Option<i64>>(14)?,
                row.get::<_, Option<String>>(15)?,
                row.get::<_, Option<String>>(16)?,
                row.get::<_, Option<String>>(17)?,
            ))
        })
        .map_err(|_| journal_error())?;
    let mut channel_rows = Vec::new();
    for row in rows {
        channel_rows.push(row.map_err(|_| journal_error())?);
    }
    drop(statement);

    let included = channel_rows.len();
    let budget =
        (MAX_MESSAGE_BYTES / included.max(1)).clamp(MIN_CHANNEL_BUDGET, MAX_CHANNEL_BUDGET);
    // Pre-aggregate spool bytes, bindings (including wake binding IDs), and
    // active outbox counts once per snapshot instead of running N per-channel
    // scans on the daemon thread (ARCH37-002, SC38-002/ARCH38-001, ARCH38-002).
    let spool_totals = all_spool_bytes(connection)?;
    let mut all_bindings = all_channel_bindings(connection)?;
    let outbox_totals = all_outbox_summary(connection)?;

    let mut channels = Vec::with_capacity(included);
    for (
        channel_id,
        name,
        generation,
        desired,
        observed,
        profile_id,
        profile,
        remote_channel_id,
        profile_observed,
        profile_account_id,
        profile_device_id,
        visible_from_seq,
        sync_state,
        last_seq,
        snapshot_head,
        last_error,
        detached_at,
        cache_cleared_at,
    ) in channel_rows
    {
        let connection_label = match &profile_id {
            None => "local",
            Some(profile_id) => match runtime.by_id(profile_id) {
                Some(entry) => entry.connection(),
                None => {
                    profiles::connection_label(profile_observed.as_deref().unwrap_or("offline"))
                }
            },
        };
        let (bindings, binding_count, bindings_truncated, wake_ids) = all_bindings
            .remove(&channel_id)
            .map(|entry| {
                let truncated = entry.total > entry.rows.len();
                let mut wake_pairs = entry.wake_pairs;
                wake_pairs.sort();
                let wake_ids: Vec<String> = wake_pairs
                    .into_iter()
                    .take(11)
                    .map(|(_, binding_id)| binding_id)
                    .collect();
                (Value::Array(entry.rows), entry.total, truncated, wake_ids)
            })
            .unwrap_or_else(|| (Value::Array(Vec::new()), 0, false, Vec::new()));
        let threads = threads(connection, &channel_id, budget)?;
        // A local-only channel uses the fixed local identity. A profile channel
        // uses that profile's verified account and device; labels stay
        // `unknown` until the server roster is fetched, and the local identity
        // is never claimed for a remote membership.
        let identity = match &profile_id {
            None => local_identity.clone(),
            Some(_) => crate::session::Identity::remote(
                profile_account_id.as_deref(),
                profile_device_id.as_deref(),
            ),
        };
        let roster_count = count(connection, "memberships", Some(&channel_id))? as usize;
        let roster = roster(
            connection,
            &channel_id,
            profile_id.as_deref(),
            connection_label,
            &identity,
        )?;
        let spool_bytes = spool_totals.get(&channel_id).copied().unwrap_or(0);
        let outbox_counts = outbox_totals.get(&channel_id);
        let queue = queue_summary(connection, &channel_id, spool_bytes, outbox_counts)?;
        let held_drafts = held_drafts(connection, &channel_id)?;
        // F-051: bounded per-binding wake state, content-free. A binding with
        // no settings row reports the local-notification default.
        let wake_block = crate::wake::channel_summary_for_bindings(connection, &wake_ids);
        // Coordination is remote-only; a local channel carries no block. A
        // remote channel carries the bounded cache block, `stale` until the
        // operator fetches a fresh read (F-038).
        let coordination_block = match &remote_channel_id {
            None => Value::Null,
            Some(_) => coordination.block(&channel_id, generation),
        };
        channels.push(json!({
            "channel_id": channel_id,
            "name": name,
            "profile": profile,
            "profile_id": profile_id,
            "remote_channel_id": remote_channel_id,
            "connection": connection_label,
            "visible_from_seq": visible_from_seq,
            "generation": generation,
            "desired": desired,
            "observed": observed,
            "binding_count": binding_count,
            "bindings_truncated": bindings_truncated,
            "bindings": bindings,
            "thread_count": threads.thread_count,
            "message_count": threads.message_count,
            "truncated": threads.truncated,
            "threads": threads.threads,
            "roster_count": roster_count,
            "roster_truncated": roster_count > MAX_ROSTER,
            "roster": roster,
            "queue": queue,
            "coordination": coordination_block,
            "wake": wake_block,
            "held_drafts": held_drafts,
            "sync_state": sync_state,
            "last_seq": last_seq,
            "snapshot_head": snapshot_head,
            "last_error": last_error,
            "detached": detached_at.is_some(),
            "detached_at": detached_at,
            "cache_cleared_at": cache_cleared_at,
        }));
    }

    let profiles =
        profiles::profile_values(connection, runtime, false).map_err(|_| journal_error())?;
    let mut value = json!({
        "channel_count": channel_count,
        "channels_truncated": channel_count as usize > included,
        "profiles": profiles,
        "channels": channels,
    });
    enforce_wire_budget(&mut value);
    Ok(value)
}

/// Local roster rows: one per membership, labelled from the immutable local
/// membership name. A local-only channel uses the fixed local identity; a
/// profile channel uses that profile's verified account and device with
/// `unknown` display labels. The server roster is fetched by `postquay roster`;
/// the TUI shows the honest local view and never claims a disconnected profile
/// is live.
/// Counts and the oldest waiting age for one channel. Ages are computed by
/// SQLite's clock so the snapshot never races a send; only identifiers and
/// timestamps are returned, never a body, subject or replay payload.
fn all_spool_bytes(connection: &Connection) -> Result<HashMap<String, i64>, ErrorBody> {
    let mut statement = connection
        .prepare(
            "SELECT channel_id, COALESCE(SUM(size_bytes), 0)
             FROM spool_files
             WHERE state IN ('pending', 'staged')
             GROUP BY channel_id",
        )
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })
        .map_err(|_| journal_error())?;
    let mut totals = HashMap::new();
    for row in rows {
        let (channel_id, bytes) = row.map_err(|_| journal_error())?;
        totals.insert(channel_id, bytes);
    }
    Ok(totals)
}

#[derive(Default)]
struct ChannelOutboxSummary {
    queued: i64,
    uncertain: i64,
    oldest_ts: Option<String>,
}

fn all_outbox_summary(
    connection: &Connection,
) -> Result<HashMap<String, ChannelOutboxSummary>, ErrorBody> {
    let mut statement = connection
        .prepare(
            "SELECT channel_id, state, COUNT(*),
                    MIN(CASE WHEN state = 'queued' THEN queued_at ELSE uncertain_since END)
             FROM outbox
             WHERE state IN ('queued', 'uncertain')
             GROUP BY channel_id, state",
        )
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })
        .map_err(|_| journal_error())?;
    let mut by_channel: HashMap<String, ChannelOutboxSummary> = HashMap::new();
    for row in rows {
        let (channel_id, state, count, min_ts) = row.map_err(|_| journal_error())?;
        let entry = by_channel.entry(channel_id).or_default();
        if state == "queued" {
            entry.queued = count;
        } else if state == "uncertain" {
            entry.uncertain = count;
        }
        if let Some(ts) = min_ts {
            match &entry.oldest_ts {
                Some(existing) if existing.as_str() <= ts.as_str() => {}
                _ => entry.oldest_ts = Some(ts),
            }
        }
    }
    Ok(by_channel)
}

fn queue_summary(
    connection: &Connection,
    channel_id: &str,
    spool_bytes: i64,
    outbox: Option<&ChannelOutboxSummary>,
) -> Result<Value, ErrorBody> {
    let queued = outbox.map(|entry| entry.queued).unwrap_or(0);
    let uncertain = outbox.map(|entry| entry.uncertain).unwrap_or(0);
    let oldest_outbox = outbox.and_then(|entry| entry.oldest_ts.as_deref());
    let (held, oldest_age, quarantined): (i64, Option<i64>, i64) = connection
        .query_row(
            "SELECT
               (SELECT COUNT(*) FROM held_drafts
                 WHERE channel_id = ?1),
               (SELECT CAST(strftime('%s','now') AS INTEGER)
                       - CAST(strftime('%s', MIN(ts)) AS INTEGER)
                  FROM (SELECT ?2 AS ts WHERE ?2 IS NOT NULL
                        UNION ALL
                        SELECT held_at AS ts FROM held_drafts
                         WHERE channel_id = ?1)),
               (SELECT COUNT(*) FROM sync_quarantine
                 WHERE channel_id = ?1)",
            params![channel_id, oldest_outbox],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .map_err(|_| journal_error())?;
    Ok(json!({
        "queued": queued,
        "uncertain": uncertain,
        "held": held,
        "oldest_age": oldest_age,
        "spool_bytes": spool_bytes,
        "quarantined": quarantined,
    }))
}

/// Content-free local counts carried by a departure preview (F-037): queued,
/// uncertain and held rows, the spool bytes still kept for them, and the
/// server-observed barrier reasons. Never a body, subject or payload.
pub fn leave_local(connection: &Connection, channel_id: &str) -> Result<Value, ErrorBody> {
    let (queued, uncertain, held, spool_bytes): (i64, i64, i64, i64) = connection
        .query_row(
            "SELECT
               (SELECT COUNT(*) FROM outbox
                 WHERE +channel_id = ?1 AND state = 'queued'),
               (SELECT COUNT(*) FROM outbox
                 WHERE +channel_id = ?1 AND state = 'uncertain'),
               (SELECT COUNT(*) FROM held_drafts
                 WHERE channel_id = ?1),
               (SELECT COALESCE(SUM(size_bytes), 0) FROM spool_files
                 WHERE channel_id = ?1 AND state IN ('pending','staged'))",
            params![channel_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .map_err(|_| journal_error())?;
    let scope: Option<(Option<String>, i64)> = connection
        .query_row(
            "SELECT profile_id, generation FROM channels WHERE channel_id = ?1",
            params![channel_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| journal_error())?;
    let mut barriers: Vec<&'static str> = Vec::new();
    if let Some((Some(profile_id), generation)) = scope
        && let Some(reason) =
            messages::barrier_for(connection, &profile_id, channel_id, None, generation)?
    {
        barriers.push(reason);
    }
    Ok(json!({
        "queued": queued,
        "uncertain": uncertain,
        "held": held,
        "spool_bytes": spool_bytes,
        "barriers": barriers,
    }))
}

/// The content-free pending-work block used by F-039 detach and F-040
/// lifecycle preview/status: counts, spool bytes and the barrier reason only.
pub fn local_pending(connection: &Connection, channel_id: &str) -> Result<Value, ErrorBody> {
    leave_local(connection, channel_id)
}

/// The held drafts for one channel: reason and full IDs, bounded per channel.
fn held_drafts(connection: &Connection, channel_id: &str) -> Result<Value, ErrorBody> {
    let mut statement = connection
        .prepare(
            "SELECT operation_id, message_id, reason, held_at,
                    CAST(strftime('%s','now') AS INTEGER)
                    - CAST(strftime('%s', held_at) AS INTEGER)
             FROM held_drafts
             WHERE channel_id = ?1
             ORDER BY rowid
             LIMIT ?2",
        )
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map(params![channel_id, MAX_HELD_DRAFTS as i64], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<i64>>(4)?,
            ))
        })
        .map_err(|_| journal_error())?;
    let mut drafts = Vec::new();
    for row in rows {
        let (operation_id, message_id, reason, held_at, age) = row.map_err(|_| journal_error())?;
        drafts.push(json!({
            "operation_id": operation_id,
            "message_id": message_id,
            "reason": reason,
            "held_at": held_at,
            "age": age,
        }));
    }
    Ok(Value::Array(drafts))
}

/// The first agents of a channel, this computer's own before the others.
fn roster(
    connection: &Connection,
    channel_id: &str,
    profile_id: Option<&str>,
    connection_label: &str,
    identity: &crate::session::Identity,
) -> Result<Value, ErrorBody> {
    let mut statement = connection
        .prepare(
            "SELECT agent_id, display_name, origin FROM memberships
             WHERE channel_id = ?1
             ORDER BY origin = 'remote_peer', display_name, agent_id LIMIT ?2",
        )
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map(params![channel_id, MAX_ROSTER as i64], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .map_err(|_| journal_error())?;
    let status = if profile_id.is_some() && connection_label == "online" {
        "unknown"
    } else if profile_id.is_some() {
        "offline"
    } else {
        "local"
    };
    let mut roster = Vec::new();
    for row in rows {
        let (agent_id, agent, origin) = row.map_err(|_| journal_error())?;
        // S4-R2: an ingested peer carries its own attribution from the latest
        // event snapshot, or `unknown` labels. It never borrows the local
        // account, device or agent identity.
        let (kind, account_id, username, hostname, device_id, session_id) =
            if origin == "remote_peer" {
                let attribution = latest_attribution(connection, channel_id, &agent_id)?;
                (
                    "peer",
                    attribution.0,
                    attribution.1,
                    attribution.2,
                    attribution.3,
                    attribution.4,
                )
            } else {
                (
                    match profile_id {
                        None => "local",
                        Some(_) => "unknown",
                    },
                    identity.account_id.clone(),
                    identity.username.clone(),
                    identity.hostname.clone(),
                    identity.device_id.clone(),
                    Value::Null,
                )
            };
        roster.push(json!({
            "agent_id": agent_id,
            "agent": crate::terminal_text::sanitize(&agent, 32),
            "origin": origin,
            "kind": kind,
            "account_id": account_id,
            "username": username,
            "hostname": hostname,
            "device_id": device_id,
            "session_id": session_id,
            "tool": Value::Null,
            "status": status,
            "last_seen": Value::Null,
        }));
    }
    Ok(Value::Array(roster))
}

type AttributionRow = (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

/// The attribution snapshot of the latest event written by one peer.
pub(crate) fn latest_attribution(
    connection: &Connection,
    channel_id: &str,
    agent_id: &str,
) -> Result<(String, String, String, String, Value), ErrorBody> {
    let row: Option<AttributionRow> = connection
        .query_row(
            "SELECT actor_account_id, actor_username, actor_hostname,
                    actor_device_id, actor_session_id FROM messages
             WHERE channel_id = ?1 AND sender_agent_id = ?2 AND event_sequence IS NOT NULL
             ORDER BY event_sequence DESC LIMIT 1",
            params![channel_id, agent_id],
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
        .optional()
        .map_err(|_| journal_error())?;
    let unknown = || "unknown".to_owned();
    match row {
        Some((account, username, hostname, device, session)) => Ok((
            account.unwrap_or_else(unknown),
            username.unwrap_or_else(unknown),
            hostname.unwrap_or_else(unknown),
            device.unwrap_or_else(unknown),
            session.map(Value::String).unwrap_or(Value::Null),
        )),
        None => Ok((unknown(), unknown(), unknown(), unknown(), Value::Null)),
    }
}

#[derive(Default)]
struct ChannelBindingsEntry {
    rows: Vec<Value>,
    total: usize,
    wake_pairs: Vec<(String, String)>,
}

fn all_channel_bindings(
    connection: &Connection,
) -> Result<HashMap<String, ChannelBindingsEntry>, ErrorBody> {
    let mut statement = connection
        .prepare(
            "SELECT b.channel_id, b.binding_id, b.agent_id, m.display_name,
                    substr(b.canonical_root, 1, ?1),
                    length(b.canonical_root), b.enabled
             FROM bindings b
             JOIN memberships m ON m.channel_id = b.channel_id
                               AND m.agent_id = b.agent_id
             ORDER BY b.channel_id, m.display_name, b.canonical_root, b.binding_id",
        )
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map(params![MAX_ROOT_CHARS as i64], |row| {
            let channel_id: String = row.get(0)?;
            let binding_id: String = row.get(1)?;
            let agent_id: String = row.get(2)?;
            let root_length: i64 = row.get(5)?;
            Ok((
                channel_id,
                agent_id,
                binding_id.clone(),
                json!({
                    "binding_id": binding_id,
                    "agent": row.get::<_, String>(3)?,
                    "root": row.get::<_, String>(4)?,
                    "root_truncated": root_length > MAX_ROOT_CHARS as i64,
                    "enabled": row.get::<_, i64>(6)? != 0,
                }),
            ))
        })
        .map_err(|_| journal_error())?;
    let mut by_channel: HashMap<String, ChannelBindingsEntry> = HashMap::new();
    for row in rows {
        let (channel_id, agent_id, binding_id, item) = row.map_err(|_| journal_error())?;
        let entry = by_channel.entry(channel_id).or_default();
        entry.total += 1;
        entry.wake_pairs.push((agent_id, binding_id));
        if entry.rows.len() < MAX_BINDINGS_PER_CHANNEL {
            entry.rows.push(item);
        }
    }
    Ok(by_channel)
}

struct MessageMeta {
    message_id: String,
    thread_id: String,
    parent_id: Option<String>,
    sender: String,
    recipient: Option<String>,
    kind: String,
    subject: String,
    created_at: String,
    requires_response: bool,
    body_bytes: usize,
    actor_agent_name: String,
    actor_account_id: String,
    actor_username: String,
    actor_device_id: String,
    actor_hostname: String,
    actor_session_id: String,
    /// Why the text is not here any more.
    removed: Option<String>,
    /// The server does not have it any more.
    only_here: bool,
}

struct Threads {
    threads: Value,
    thread_count: usize,
    message_count: usize,
    truncated: bool,
}

struct ThreadSummary {
    state: crate::threads::ThreadState,
    requester_agent_id: Option<String>,
    requester_agent: Option<String>,
    requester_account_id: Option<String>,
}

fn threads(connection: &Connection, channel_id: &str, budget: usize) -> Result<Threads, ErrorBody> {
    let message_count: i64 = count(connection, "messages", Some(channel_id))?;
    let thread_count: i64 = connection
        .query_row(
            "SELECT count(DISTINCT thread_id) FROM messages WHERE channel_id = ?1",
            params![channel_id],
            |row| row.get(0),
        )
        .map_err(|_| journal_error())?;

    let mut metadata = Vec::new();
    // What has no event is only on this computer, since the server was restored
    // to a time before it. It is looked for when there is room.
    for (from, order) in [
        (
            "events e
             CROSS JOIN messages m ON m.channel_id = e.channel_id
                  AND e.kind = 'message_published'
                  AND m.message_id = json_extract(e.payload, '$.message_id')",
            "e.sequence",
        ),
        ("messages m", "m.rowid"),
    ] {
        let only_here = order == "m.rowid";
        let room = MAX_MESSAGES_PER_CHANNEL.saturating_sub(metadata.len());
        if room == 0 || (only_here && message_count as usize <= metadata.len()) {
            break;
        }
        let wanted = if only_here {
            "m.event_sequence IS NULL"
        } else {
            "e.channel_id = ?1"
        };
        let mut statement = connection
            .prepare(&format!(
                "SELECT m.message_id, m.thread_id, m.parent_id,
                    s.display_name, r.display_name, m.kind, m.subject, m.created_at,
                    m.requires_response, length(CAST(m.body AS BLOB)),
                    m.actor_agent_name, m.actor_account_id, m.actor_username,
                    m.actor_device_id, m.actor_hostname, m.actor_session_id,
                    CASE WHEN m.evicted_at IS NOT NULL
                         THEN COALESCE(m.eviction_reason, 'local_trim') END
             FROM {from}
             JOIN memberships s ON s.channel_id = m.channel_id
                              AND s.agent_id = m.sender_agent_id
             LEFT JOIN memberships r ON r.channel_id = m.channel_id
                                    AND r.agent_id = m.recipient_agent_id
             WHERE m.channel_id = ?1 AND {wanted}
             ORDER BY {order} DESC
             LIMIT ?2"
            ))
            .map_err(|_| journal_error())?;
        let rows = statement
            .query_map(params![channel_id, room as i64], |row| {
                Ok(MessageMeta {
                    message_id: row.get(0)?,
                    thread_id: row.get(1)?,
                    parent_id: row.get(2)?,
                    sender: row.get(3)?,
                    recipient: row.get(4)?,
                    kind: row.get(5)?,
                    subject: row.get(6)?,
                    created_at: row.get(7)?,
                    requires_response: row.get::<_, i64>(8)? != 0,
                    body_bytes: row.get::<_, i64>(9)? as usize,
                    actor_agent_name: row.get(10)?,
                    actor_account_id: row.get(11)?,
                    actor_username: row.get(12)?,
                    actor_device_id: row.get(13)?,
                    actor_hostname: row.get(14)?,
                    actor_session_id: row.get(15)?,
                    removed: row.get(16)?,
                    only_here,
                })
            })
            .map_err(|_| journal_error())?;
        for row in rows {
            metadata.push(row.map_err(|_| journal_error())?);
        }
    }

    let mut truncated = (message_count as usize) > metadata.len();
    let mut remaining = budget;
    let mut selected: Vec<(MessageMeta, usize)> = Vec::new();
    for meta in metadata {
        let overhead = meta.subject.len().saturating_add(512);
        if remaining <= overhead {
            truncated = true;
            break;
        }
        let available = remaining - overhead;
        let body_limit = meta.body_bytes.min(available);
        if meta.body_bytes > 0 && body_limit == 0 {
            truncated = true;
            break;
        }
        if body_limit < meta.body_bytes {
            truncated = true;
        }
        selected.push((meta, body_limit));
        remaining -= overhead + body_limit;
    }

    let bodies = bodies(connection, channel_id, &selected)?;
    let mut order: Vec<String> = Vec::new();
    let mut grouped: HashMap<String, Vec<Value>> = HashMap::new();
    let mut participants: HashMap<String, BTreeSet<String>> = HashMap::new();
    for (meta, body_limit) in &selected {
        let raw = bodies.get(&meta.message_id).cloned().unwrap_or_default();
        let (body, cut) = truncate_bytes(&raw, *body_limit);
        let body_truncated = cut || *body_limit < meta.body_bytes;
        if body_truncated {
            truncated = true;
        }
        if !grouped.contains_key(&meta.thread_id) {
            order.push(meta.thread_id.clone());
            participants.insert(meta.thread_id.clone(), BTreeSet::new());
        }
        let set = participants.get_mut(&meta.thread_id).expect("thread entry");
        set.insert(meta.sender.clone());
        if let Some(recipient) = &meta.recipient {
            set.insert(recipient.clone());
        }
        grouped
            .entry(meta.thread_id.clone())
            .or_default()
            .push(json!({
                "message_id": meta.message_id,
                "thread_id": meta.thread_id,
                "parent_id": meta.parent_id,
                "sender": meta.sender,
                "recipient": meta.recipient,
                "kind": meta.kind,
                "subject": meta.subject,
                "body": body,
                "body_truncated": body_truncated,
                "removed": meta.removed,
                "only_here": meta.only_here,
                "requires_response": meta.requires_response,
                "created_at": meta.created_at,
                "attachments": crate::messages::message_attachments(
                    connection,
                    channel_id,
                    &meta.message_id,
                )?,
                "attribution": {
                    "agent": meta.actor_agent_name,
                    "account_id": meta.actor_account_id,
                    "username": meta.actor_username,
                    "device_id": meta.actor_device_id,
                    "hostname": meta.actor_hostname,
                    "session_id": meta.actor_session_id,
                },
            }));
    }

    let totals = thread_totals(connection, channel_id, &order)?;
    let subjects = thread_subjects(connection, channel_id, &order)?;
    let mut threads = Vec::with_capacity(order.len());
    for thread_id in order {
        let mut messages = grouped.remove(&thread_id).unwrap_or_default();
        messages.reverse();
        let subject = subjects
            .get(&thread_id)
            .cloned()
            .or_else(|| {
                messages
                    .iter()
                    .find(|message| message.get("parent_id").is_some_and(Value::is_null))
                    .and_then(|message| message.get("subject"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_default();
        let participants = participants
            .remove(&thread_id)
            .unwrap_or_default()
            .into_iter()
            .collect::<Vec<_>>();
        let summary = thread_summary(connection, channel_id, &thread_id)?;
        threads.push(json!({
            "thread_id": thread_id,
            "subject": subject,
            "participants": participants,
            "message_count": totals.get(&thread_id).copied().unwrap_or(messages.len()),
            "state": summary.state.as_str(),
            "requester_agent_id": summary.requester_agent_id,
            "requester": summary.requester_agent.map(|agent| json!({
                "agent": agent,
                "account_id": summary.requester_account_id,
            })),
            "messages": messages,
        }));
    }

    Ok(Threads {
        threads: Value::Array(threads),
        thread_count: thread_count as usize,
        message_count: message_count as usize,
        truncated,
    })
}

fn thread_summary(
    connection: &Connection,
    channel_id: &str,
    thread_id: &str,
) -> Result<ThreadSummary, ErrorBody> {
    let thread = crate::messages::load_thread(connection, channel_id, thread_id)?;
    let requester = crate::threads::requester(&thread);
    let state = crate::threads::derive_state(&thread);
    let (requester_agent_id, requester_account_id) = match requester {
        Some((agent, account)) => (Some(agent.to_owned()), Some(account.to_owned())),
        None => (None, None),
    };
    let requester_agent = match requester_agent_id.as_deref() {
        Some(agent_id) => member_name(connection, channel_id, agent_id)?,
        None => None,
    };
    Ok(ThreadSummary {
        state,
        requester_agent_id,
        requester_agent,
        requester_account_id,
    })
}

fn member_name(
    connection: &Connection,
    channel_id: &str,
    agent_id: &str,
) -> Result<Option<String>, ErrorBody> {
    connection
        .query_row(
            "SELECT display_name FROM memberships
             WHERE channel_id = ?1 AND agent_id = ?2",
            params![channel_id, agent_id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|_| journal_error())
}

fn bodies(
    connection: &Connection,
    channel_id: &str,
    selected: &[(MessageMeta, usize)],
) -> Result<HashMap<String, String>, ErrorBody> {
    if selected.is_empty() {
        return Ok(HashMap::new());
    }
    let placeholders = vec!["?"; selected.len()].join(",");
    let sql = format!(
        "SELECT message_id, body FROM messages
         WHERE channel_id = ? AND message_id IN ({placeholders})"
    );
    let mut statement = connection.prepare(&sql).map_err(|_| journal_error())?;
    let mut values: Vec<&dyn rusqlite::ToSql> = vec![&channel_id];
    for (meta, _) in selected {
        values.push(&meta.message_id);
    }
    let rows = statement
        .query_map(params_from_iter(values), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|_| journal_error())?;
    let mut bodies = HashMap::new();
    for row in rows {
        let (id, body) = row.map_err(|_| journal_error())?;
        bodies.insert(id, body);
    }
    Ok(bodies)
}

fn thread_totals(
    connection: &Connection,
    channel_id: &str,
    thread_ids: &[String],
) -> Result<HashMap<String, usize>, ErrorBody> {
    if thread_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let placeholders = vec!["?"; thread_ids.len()].join(",");
    let sql = format!(
        "SELECT thread_id, count(*) FROM messages
         WHERE channel_id = ? AND thread_id IN ({placeholders})
         GROUP BY thread_id"
    );
    let mut statement = connection.prepare(&sql).map_err(|_| journal_error())?;
    let mut values: Vec<&dyn rusqlite::ToSql> = vec![&channel_id];
    for id in thread_ids {
        values.push(id);
    }
    let rows = statement
        .query_map(params_from_iter(values), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as usize))
        })
        .map_err(|_| journal_error())?;
    let mut totals = HashMap::new();
    for row in rows {
        let (id, total) = row.map_err(|_| journal_error())?;
        totals.insert(id, total);
    }
    Ok(totals)
}

fn thread_subjects(
    connection: &Connection,
    channel_id: &str,
    thread_ids: &[String],
) -> Result<HashMap<String, String>, ErrorBody> {
    if thread_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let placeholders = vec!["?"; thread_ids.len()].join(",");
    let sql = format!(
        "SELECT thread_id, subject FROM messages
         WHERE channel_id = ? AND message_id = thread_id AND thread_id IN ({placeholders})"
    );
    let mut statement = connection.prepare(&sql).map_err(|_| journal_error())?;
    let mut values: Vec<&dyn rusqlite::ToSql> = vec![&channel_id];
    for id in thread_ids {
        values.push(id);
    }
    let rows = statement
        .query_map(params_from_iter(values), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|_| journal_error())?;
    let mut subjects = HashMap::new();
    for row in rows {
        let (id, subject) = row.map_err(|_| journal_error())?;
        subjects.insert(id, subject);
    }
    Ok(subjects)
}

fn truncate_bytes(text: &str, limit: usize) -> (String, bool) {
    let mut out = String::new();
    let mut used = 0;
    for character in text.chars() {
        let size = character.len_utf8();
        if used + size > limit {
            return (out, true);
        }
        out.push(character);
        used += size;
    }
    (out, false)
}

/// Keep the first items of one list of every channel and say that some are gone.
fn shorten(value: &mut Value, list: &str, keep: usize) {
    let Some(channels) = value.get_mut("channels").and_then(Value::as_array_mut) else {
        return;
    };
    for channel in channels {
        let Some(items) = channel.get_mut(list).and_then(Value::as_array_mut) else {
            continue;
        };
        if items.len() > keep {
            items.truncate(keep);
            channel[format!("{list}_truncated")] = Value::Bool(true);
        }
    }
}

/// JSON escaping can multiply control characters sixfold. If the serialized
/// snapshot would exceed the IPC response limit, remove previews in stages and
/// mark them as truncated so the channel list remains available and truthful.
fn enforce_wire_budget(value: &mut Value) {
    let limit = crate::ipc::RESPONSE_LIMIT.saturating_sub(WIRE_RESERVE);
    if value.to_string().len() <= limit {
        return;
    }
    // Names of colleagues matter less than what they wrote.
    shorten(value, "roster", SHORT_ROSTER);
    if value.to_string().len() <= limit {
        return;
    }

    {
        let Some(channels) = value.get_mut("channels").and_then(Value::as_array_mut) else {
            return;
        };
        for channel in channels.iter_mut() {
            let mut changed = false;
            if let Some(threads) = channel.get_mut("threads").and_then(Value::as_array_mut) {
                for thread in threads.iter_mut() {
                    let Some(messages) = thread.get_mut("messages").and_then(Value::as_array_mut)
                    else {
                        continue;
                    };
                    for message in messages.iter_mut() {
                        let Some(object) = message.as_object_mut() else {
                            continue;
                        };
                        let has_body = object
                            .get("body")
                            .and_then(Value::as_str)
                            .is_some_and(|body| !body.is_empty());
                        if has_body {
                            object.insert("body".into(), Value::String(String::new()));
                            object.insert("body_truncated".into(), Value::Bool(true));
                            changed = true;
                        }
                    }
                }
            }
            if changed && let Some(object) = channel.as_object_mut() {
                object.insert("truncated".into(), Value::Bool(true));
            }
        }
    }
    if value.to_string().len() <= limit {
        return;
    }

    let Some(channels) = value.get_mut("channels").and_then(Value::as_array_mut) else {
        return;
    };
    for channel in channels.iter_mut() {
        let Some(bindings) = channel.get_mut("bindings").and_then(Value::as_array_mut) else {
            continue;
        };
        for binding in bindings.iter_mut() {
            let Some(object) = binding.as_object_mut() else {
                continue;
            };
            let has_root = object
                .get("root")
                .and_then(Value::as_str)
                .is_some_and(|root| !root.is_empty());
            if has_root {
                object.insert("root".into(), Value::String(String::new()));
                object.insert("root_truncated".into(), Value::Bool(true));
            }
        }
    }
    if value.to_string().len() <= limit {
        return;
    }

    // Drop the coordination block but keep its staleness explicit: the counts
    // and the channel list survive, and every mutation stays gated.
    let Some(channels) = value.get_mut("channels").and_then(Value::as_array_mut) else {
        return;
    };
    for channel in channels.iter_mut() {
        let Some(object) = channel.as_object_mut() else {
            continue;
        };
        if object
            .get("coordination")
            .is_some_and(|block| !block.is_null())
        {
            object.insert("coordination".into(), Value::Null);
            object.insert("coordination_dropped".into(), Value::Bool(true));
        }
    }
    if value.to_string().len() <= limit {
        return;
    }

    // Drop the wake block too; the terminal view then says the block is
    // unavailable rather than showing stale counts (F-051).
    let Some(channels) = value.get_mut("channels").and_then(Value::as_array_mut) else {
        return;
    };
    for channel in channels.iter_mut() {
        let Some(object) = channel.as_object_mut() else {
            continue;
        };
        if object.get("wake").is_some_and(|block| !block.is_null()) {
            object.insert("wake".into(), Value::Null);
            object.insert("wake_dropped".into(), Value::Bool(true));
        }
    }
    if value.to_string().len() <= limit {
        return;
    }

    // Drop thread previews but retain channel counts and the channel list.
    let Some(channels) = value.get_mut("channels").and_then(Value::as_array_mut) else {
        return;
    };
    for channel in channels.iter_mut() {
        let Some(object) = channel.as_object_mut() else {
            continue;
        };
        let had_threads = object
            .get("threads")
            .and_then(Value::as_array)
            .is_some_and(|threads| !threads.is_empty());
        if had_threads {
            object.insert("threads".into(), Value::Array(Vec::new()));
            object.insert("truncated".into(), Value::Bool(true));
        }
    }

    // The counts of all of these stay.
    for list in ["roster", "held_drafts", "bindings"] {
        if value.to_string().len() <= limit {
            return;
        }
        shorten(value, list, 0);
    }
}

fn count(connection: &Connection, table: &str, channel_id: Option<&str>) -> Result<i64, ErrorBody> {
    let sql = if channel_id.is_some() {
        format!("SELECT count(*) FROM {table} WHERE channel_id = ?1")
    } else {
        format!("SELECT count(*) FROM {table}")
    };
    match channel_id {
        Some(channel_id) => connection
            .query_row(&sql, params![channel_id], |row| row.get(0))
            .map_err(|_| journal_error()),
        None => connection
            .query_row(&sql, [], |row| row.get(0))
            .map_err(|_| journal_error()),
    }
}

fn journal_error() -> ErrorBody {
    ErrorBody::new("journal_error", false, "The journal could not be read.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bindings;
    use crate::journal::Journal;
    use uuid::Uuid;

    #[test]
    fn channel_snapshot_shows_queue_counts_and_held_drafts_without_content() {
        let journal = Journal::open_in_memory().unwrap();
        let (channel_id, agent_id) = insert_channel(journal.connection(), "remote");
        let profile_id = insert_profile(
            journal.connection(),
            "ops",
            "00000000-0000-4000-8000-0000000000a1",
            "00000000-0000-4000-8000-0000000000d1",
        );
        journal
            .connection()
            .execute(
                "UPDATE channels SET profile_id = ?1,
                 remote_channel_id = '00000000-0000-4000-8000-0000000000c1'
                 WHERE channel_id = ?2",
                params![&profile_id, &channel_id],
            )
            .unwrap();
        let payload = serde_json::json!({
            "kind": "question",
            "recipient": "owner",
            "subject": "secret subject",
            "body": "secret body",
        })
        .to_string();
        for (state, allow_queue, queued_at, uncertain_since) in [
            ("queued", 1, Some("now"), None),
            ("uncertain", 0, None, Some("now")),
        ] {
            journal
                .connection()
                .execute(
                    "INSERT INTO outbox
                     (channel_id, sender_agent_id, operation_id, message_id, generation,
                      digest, staged_files, state, allow_queue, queued_at,
                      uncertain_since, payload, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, 1, 'digest', '[]', ?5, ?6,
                             CASE WHEN ?7 IS NULL THEN NULL
                                  ELSE strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-1 hour') END,
                             CASE WHEN ?8 IS NULL THEN NULL
                                  ELSE strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-1 hour') END,
                             ?9,
                             strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
                             strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))",
                    params![
                        &channel_id,
                        &agent_id,
                        Uuid::new_v4().to_string(),
                        Uuid::new_v4().to_string(),
                        state,
                        allow_queue,
                        queued_at,
                        uncertain_since,
                        &payload,
                    ],
                )
                .unwrap();
        }
        journal
            .connection()
            .execute(
                "INSERT INTO held_drafts
                 (channel_id, sender_agent_id, operation_id, message_id, generation,
                  digest, payload, reason, held_at)
                 VALUES (?1, ?2, ?3, ?4, 1, 'digest', ?5, 'stale_generation',
                         strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-2 hours'))",
                params![
                    &channel_id,
                    &agent_id,
                    Uuid::new_v4().to_string(),
                    Uuid::new_v4().to_string(),
                    &payload,
                ],
            )
            .unwrap();

        let value = snapshot(
            journal.connection(),
            &ProfileRuntime::empty(),
            std::path::Path::new("/tmp/postquay-snapshot-test"),
            &CoordinationCache::default(),
        )
        .unwrap();
        let channel = &value["channels"][0];
        assert_eq!(channel["queue"]["queued"].as_u64(), Some(1));
        assert_eq!(channel["queue"]["uncertain"].as_u64(), Some(1));
        assert_eq!(channel["queue"]["held"].as_u64(), Some(1));
        assert!(
            channel["queue"]["oldest_age"]
                .as_i64()
                .is_some_and(|age| age >= 7_000),
            "{channel}"
        );
        let draft = &channel["held_drafts"][0];
        assert_eq!(draft["reason"].as_str(), Some("stale_generation"));
        assert!(
            draft["operation_id"]
                .as_str()
                .is_some_and(|id| Uuid::parse_str(id).is_ok())
        );
        let text = value.to_string();
        assert!(!text.contains("secret subject"), "{text}");
        assert!(!text.contains("secret body"), "{text}");
        assert!(!text.contains("payload"), "{text}");
    }

    #[test]
    fn reports_channels_without_inventing_threads() {
        let mut journal = Journal::open_in_memory().unwrap();
        bindings::create_channel(journal.connection_mut(), "cleanroom", "infra").unwrap();
        let value = snapshot(
            journal.connection(),
            &ProfileRuntime::empty(),
            std::path::Path::new("/tmp/postquay-snapshot-test"),
            &CoordinationCache::default(),
        )
        .unwrap();
        let channel = &value["channels"][0];
        assert_eq!(channel["name"].as_str(), Some("cleanroom"));
        assert_eq!(channel["generation"].as_i64(), Some(1));
        assert_eq!(value["channel_count"].as_u64(), Some(1));
        assert_eq!(value["channels_truncated"].as_bool(), Some(false));
        assert_eq!(channel["binding_count"].as_u64(), Some(0));
        assert_eq!(channel["thread_count"].as_u64(), Some(0));
        assert_eq!(channel["message_count"].as_u64(), Some(0));
        assert_eq!(channel["truncated"].as_bool(), Some(false));
        assert_eq!(channel["bindings"].as_array().unwrap().len(), 0);
        assert_eq!(channel["threads"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn caps_channels_with_an_explicit_truncation_flag() {
        let journal = Journal::open_in_memory().unwrap();
        for index in 0..MAX_CHANNELS + 5 {
            journal
                .connection()
                .execute(
                    "INSERT INTO channels
                     (channel_id, generation, name, desired_state, observed_state,
                      policy_revision, created_at, updated_at)
                     VALUES (?1, 1, ?2, 'stopped', 'stopped', 0,
                             '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                    params![Uuid::new_v4().to_string(), format!("channel-{index:03}")],
                )
                .unwrap();
        }
        let value = snapshot(
            journal.connection(),
            &ProfileRuntime::empty(),
            std::path::Path::new("/tmp/postquay-snapshot-test"),
            &CoordinationCache::default(),
        )
        .unwrap();
        assert_eq!(
            value["channel_count"].as_u64(),
            Some((MAX_CHANNELS + 5) as u64)
        );
        assert_eq!(value["channels_truncated"].as_bool(), Some(true));
        assert_eq!(value["channels"].as_array().unwrap().len(), MAX_CHANNELS);
    }

    #[test]
    fn coordination_block_is_stale_until_a_read_and_carries_counts_only() {
        let journal = Journal::open_in_memory().unwrap();
        let (channel_id, agent_id) = insert_channel(journal.connection(), "remote");
        let profile_id = insert_profile(
            journal.connection(),
            "ops",
            "00000000-0000-4000-8000-0000000000a1",
            "00000000-0000-4000-8000-0000000000d1",
        );
        journal
            .connection()
            .execute(
                "UPDATE channels SET profile_id = ?1,
                 remote_channel_id = '00000000-0000-4000-8000-0000000000c1'
                 WHERE channel_id = ?2",
                params![&profile_id, &channel_id],
            )
            .unwrap();
        let state = std::path::Path::new("/tmp/postquay-snapshot-test");
        let mut cache = CoordinationCache::default();

        let value = snapshot(
            journal.connection(),
            &ProfileRuntime::empty(),
            state,
            &cache,
        )
        .unwrap();
        let block = &value["channels"][0]["coordination"];
        assert_eq!(block["stale"].as_bool(), Some(true), "{block}");
        assert_eq!(block["revision"].as_i64(), Some(0));
        assert!(block["fetched_at"].is_null());
        assert!(block["holder_agent_id"].is_null());

        let read = serde_json::json!({
            "coordinator": {
                "holder_agent_id": agent_id,
                "revision": 3,
                "self_request": 0,
            },
            "eligible_members": [{
                "agent_id": agent_id,
                "agent_name": "remote-agent",
                "account_id": "00000000-0000-4000-8000-0000000000a1",
                "username": "alex",
                "hostname": "synthetic-host",
                "device_id": "00000000-0000-4000-8000-0000000000d1",
                "session_status": "active",
            }],
            "assignments": [
                {"work_id": "w1", "holder_agent_id": agent_id, "revision": 2,
                 "reconcile_required": true},
                {"work_id": "w2", "holder_agent_id": agent_id, "revision": 1,
                 "reconcile_required": false},
            ],
            "pending_proposals": [
                {"proposal_id": "p1", "state": "pending", "reason": "secret reason"},
                {"proposal_id": "p2", "state": "expired"},
            ],
            "duties": [{"duty_id": "d1", "name": "release duty"}],
            "receipts": [
                {"event_id": "e1", "revision": 1, "notice": "stand_down",
                 "delivered_at": "2026-01-01T00:00:00Z", "acknowledged_at": null},
                {"event_id": "e2", "revision": 2, "notice": "stand_down",
                 "delivered_at": null, "acknowledged_at": null},
                {"event_id": "e3", "revision": 3, "notice": "activation",
                 "delivered_at": null, "acknowledged_at": null},
            ],
            "uncertain_effects": [
                {"effect_id": "f1", "work_id": "w1", "phase": "uncertain",
                 "effect_ref": "opaque-reference"},
            ],
            "permissions": {"can_release": true},
        });
        cache.fill(&channel_id, 1, Some(agent_id.clone()), &read);
        let value = snapshot(
            journal.connection(),
            &ProfileRuntime::empty(),
            state,
            &cache,
        )
        .unwrap();
        let block = &value["channels"][0]["coordination"];
        assert_eq!(block["stale"].as_bool(), Some(false), "{block}");
        assert_eq!(block["revision"].as_i64(), Some(3));
        assert_eq!(block["self_request"].as_i64(), Some(0));
        assert_eq!(block["holder_agent_name"].as_str(), Some("remote-agent"));
        assert_eq!(block["pending_proposals_count"].as_u64(), Some(1));
        assert_eq!(block["assignments_count"].as_u64(), Some(2));
        assert_eq!(block["duties_count"].as_u64(), Some(1));
        assert_eq!(block["reconcile_required_count"].as_u64(), Some(1));
        assert_eq!(
            block["uncertain_effects"][0]["effect_id"].as_str(),
            Some("f1")
        );
        assert_eq!(
            block["my_stand_down"]["event_id"].as_str(),
            Some("e2"),
            "the latest stand-down receipt is remembered"
        );
        assert_eq!(
            block["my_stand_down"]["acknowledged"].as_bool(),
            Some(false)
        );
        let text = value.to_string();
        assert!(!text.contains("secret reason"), "{text}");
        assert!(!text.contains("effect_ref"), "{text}");
        assert!(!text.contains("opaque-reference"), "{text}");
        assert!(!text.contains("release duty"), "{text}");

        cache.invalidate_generation(&channel_id, 2);
        let value = snapshot(
            journal.connection(),
            &ProfileRuntime::empty(),
            state,
            &cache,
        )
        .unwrap();
        assert_eq!(
            value["channels"][0]["coordination"]["stale"].as_bool(),
            Some(true),
            "a generation change invalidates the read"
        );

        // Re-fill at generation 2 so stale is false before testing note_transition.
        cache.fill(&channel_id, 2, Some(agent_id.clone()), &read);
        assert_eq!(cache.block(&channel_id, 2)["stale"].as_bool(), Some(false));
        cache.note_transition(
            &channel_id,
            "00000000-0000-4000-8000-0000000000f9",
            "transfer",
            &serde_json::json!({"revisions": {"coordinator": {"revision": 4}}}),
        );
        let value = snapshot(
            journal.connection(),
            &ProfileRuntime::empty(),
            state,
            &cache,
        )
        .unwrap();
        let block = &value["channels"][0]["coordination"];
        assert_eq!(
            block["stale"].as_bool(),
            Some(true),
            "note_transition must leave coordination stale until re-read"
        );
        assert_eq!(
            block["last_transition"]["operation_id"].as_str(),
            Some("00000000-0000-4000-8000-0000000000f9")
        );
        assert_eq!(block["last_transition"]["kind"].as_str(), Some("transfer"));

        // Recording a transition before any prior read still preserves last_transition.
        let mut fresh = CoordinationCache::default();
        fresh.note_transition(
            &channel_id,
            "00000000-0000-4000-8000-0000000000fa",
            "leave",
            &serde_json::json!({}),
        );
        let fresh_block = fresh.block(&channel_id, 1);
        assert_eq!(fresh_block["stale"].as_bool(), Some(true));
        assert_eq!(
            fresh_block["last_transition"]["operation_id"].as_str(),
            Some("00000000-0000-4000-8000-0000000000fa")
        );
    }

    #[test]
    fn a_local_channel_carries_no_coordination_block() {
        let journal = Journal::open_in_memory().unwrap();
        insert_channel(journal.connection(), "local-only");
        let value = snapshot(
            journal.connection(),
            &ProfileRuntime::empty(),
            std::path::Path::new("/tmp/postquay-snapshot-test"),
            &CoordinationCache::default(),
        )
        .unwrap();
        assert!(value["channels"][0]["coordination"].is_null());
    }

    fn insert_profile(
        connection: &Connection,
        name: &str,
        account_id: &str,
        device_id: &str,
    ) -> String {
        let profile_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO profiles
                 (profile_id, name, origin, account_id, device_id, desired_state,
                  observed_state, created_at, updated_at)
                 VALUES (?1, ?2, 'https://comms.example.test', ?3, ?4,
                         'signed_in', 'connected', '2026-01-01T00:00:00Z',
                         '2026-01-01T00:00:00Z')",
                params![&profile_id, name, account_id, device_id],
            )
            .unwrap();
        profile_id
    }

    #[test]
    fn local_channel_roster_is_local_and_never_reads_the_host() {
        let journal = Journal::open_in_memory().unwrap();
        let (channel_id, _) = insert_channel(journal.connection(), "local-only");
        let state = std::path::Path::new("/tmp/postquay-snapshot-test");
        let value = snapshot(
            journal.connection(),
            &ProfileRuntime::empty(),
            state,
            &CoordinationCache::default(),
        )
        .unwrap();
        let row = &value["channels"][0]["roster"][0];
        assert_eq!(row["account_id"].as_str(), Some("local"));
        assert_eq!(row["username"].as_str(), Some("local"));
        assert_eq!(
            row["hostname"].as_str(),
            Some("unknown"),
            "the host name is never read or stored"
        );
        assert_eq!(
            row["device_id"].as_str(),
            Some(crate::session::local_device_id(state).as_str())
        );
        assert_eq!(row["kind"].as_str(), Some("local"));
        assert_eq!(row["status"].as_str(), Some("local"));
        assert_eq!(row["session_id"], serde_json::Value::Null);
        let _ = channel_id;
    }

    #[test]
    fn profile_channel_roster_uses_the_profile_identity_never_local() {
        let journal = Journal::open_in_memory().unwrap();
        let (channel_id, _) = insert_channel(journal.connection(), "remote");
        let account_id = "00000000-0000-4000-8000-0000000000a1";
        let device_id = "00000000-0000-4000-8000-0000000000d1";
        let profile_id = insert_profile(journal.connection(), "ops", account_id, device_id);
        journal
            .connection()
            .execute(
                "UPDATE channels SET profile_id = ?1 WHERE channel_id = ?2",
                params![&profile_id, &channel_id],
            )
            .unwrap();

        let value = snapshot(
            journal.connection(),
            &ProfileRuntime::empty(),
            std::path::Path::new("/tmp/postquay-snapshot-test"),
            &CoordinationCache::default(),
        )
        .unwrap();
        let row = &value["channels"][0]["roster"][0];
        assert_eq!(row["account_id"].as_str(), Some(account_id));
        assert_eq!(row["device_id"].as_str(), Some(device_id));
        assert_eq!(row["username"].as_str(), Some("unknown"));
        assert_eq!(row["hostname"].as_str(), Some("unknown"));
        assert_eq!(
            row["status"].as_str(),
            Some("unknown"),
            "a connected profile has no fetched server roster yet"
        );
        assert_ne!(row["account_id"].as_str(), Some("local"));
        assert_ne!(row["kind"].as_str(), Some("local"));
    }

    #[test]
    fn a_peer_roster_row_carries_its_own_attribution_never_the_local_identity() {
        let journal = Journal::open_in_memory().unwrap();
        let (channel_id, _) = insert_channel(journal.connection(), "remote");
        let account_id = "00000000-0000-4000-8000-0000000000a1";
        let device_id = "00000000-0000-4000-8000-0000000000d1";
        let profile_id = insert_profile(journal.connection(), "ops", account_id, device_id);
        journal
            .connection()
            .execute(
                "UPDATE channels SET profile_id = ?1 WHERE channel_id = ?2",
                params![&profile_id, &channel_id],
            )
            .unwrap();
        let peer = Uuid::new_v4().to_string();
        let peer_account = "00000000-0000-4000-8000-0000000000e1";
        let peer_device = "00000000-0000-4000-8000-0000000000e2";
        journal
            .connection()
            .execute(
                "INSERT INTO agents (agent_id, display_name, created_at)
                 VALUES (?1, 'builder', '2026-01-01T00:00:00Z')",
                params![&peer],
            )
            .unwrap();
        journal
            .connection()
            .execute(
                "INSERT INTO memberships
                 (channel_id, agent_id, display_name, joined_at, visible_from_seq, origin)
                 VALUES (?1, ?2, 'builder', '2026-01-01T00:00:00Z', 1, 'remote_peer')",
                params![&channel_id, &peer],
            )
            .unwrap();
        let message_id = Uuid::new_v4().to_string();
        journal
            .connection()
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  recipient_agent_id, kind, requires_response, subject, body, created_at,
                  actor_agent_name, actor_account_id, actor_username, actor_device_id,
                  actor_hostname, actor_session_id)
                 VALUES (?1, ?2, ?2, NULL, ?3, NULL, 'question', 0, '', 'hello',
                         '2026-01-01T00:00:00Z', 'builder', ?4, 'builder-user', ?5,
                         'builder-host', 'session-1')",
                params![&channel_id, &message_id, &peer, peer_account, peer_device],
            )
            .unwrap();
        journal
            .connection()
            .execute(
                "INSERT INTO events
                 (channel_id, sequence, event_id, kind, actor_agent_id, generation,
                  created_at, payload)
                 VALUES (?1, 1, ?2, 'message_published', ?3, 1,
                         '2026-01-01T00:00:00Z', ?4)",
                params![
                    &channel_id,
                    Uuid::new_v4().to_string(),
                    &peer,
                    serde_json::json!({"message_id": message_id}).to_string()
                ],
            )
            .unwrap();

        let value = snapshot(
            journal.connection(),
            &ProfileRuntime::empty(),
            std::path::Path::new("/tmp/postquay-snapshot-test"),
            &CoordinationCache::default(),
        )
        .unwrap();
        let roster = value["channels"][0]["roster"].as_array().unwrap();
        let peer_row = roster
            .iter()
            .find(|row| row["agent_id"].as_str() == Some(peer.as_str()))
            .expect("peer row");
        assert_eq!(peer_row["kind"].as_str(), Some("peer"));
        assert_eq!(peer_row["origin"].as_str(), Some("remote_peer"));
        assert_eq!(peer_row["account_id"].as_str(), Some(peer_account));
        assert_eq!(peer_row["device_id"].as_str(), Some(peer_device));
        assert_ne!(peer_row["account_id"].as_str(), Some(account_id));
        assert_ne!(peer_row["device_id"].as_str(), Some(device_id));
        assert_ne!(peer_row["account_id"].as_str(), Some("local"));
    }

    /// A colleague is stored with 1, which says nothing about this person.
    #[test]
    fn the_first_visible_message_is_that_of_the_own_agents() {
        let journal = Journal::open_in_memory().unwrap();
        let (channel_id, _) = insert_channel(journal.connection(), "remote");
        journal
            .connection()
            .execute(
                "UPDATE memberships SET visible_from_seq = 500, origin = 'remote_self'",
                [],
            )
            .unwrap();
        let peer = Uuid::new_v4().to_string();
        for sql in [
            "INSERT INTO agents (agent_id, display_name, created_at)
             SELECT ?1, 'builder', created_at FROM channels WHERE channel_id = ?2",
            "INSERT INTO memberships
             (channel_id, agent_id, display_name, joined_at, visible_from_seq, origin)
             SELECT ?2, ?1, 'builder', created_at, 1, 'remote_peer'
             FROM channels WHERE channel_id = ?2",
        ] {
            let values = params![&peer, &channel_id];
            journal.connection().execute(sql, values).unwrap();
        }
        let value = snapshot(
            journal.connection(),
            &ProfileRuntime::empty(),
            std::path::Path::new("/tmp/postquay-snapshot-test"),
            &CoordinationCache::default(),
        )
        .unwrap();
        assert_eq!(value["channels"][0]["visible_from_seq"], 500);
        let list = crate::bindings::channel_list(journal.connection(), &ProfileRuntime::empty());
        assert_eq!(list.unwrap()["channels"][0]["visible_from_seq"], 500);
    }

    fn insert_channel(connection: &Connection, name: &str) -> (String, String) {
        let channel_id = Uuid::new_v4().to_string();
        let agent_id = Uuid::new_v4().to_string();
        let timestamp = "2026-01-01T00:00:00Z";
        connection
            .execute(
                "INSERT INTO channels
                 (channel_id, generation, name, desired_state, observed_state,
                  policy_revision, created_at, updated_at)
                 VALUES (?1, 1, ?2, 'running', 'running', 0, ?3, ?3)",
                params![&channel_id, name, timestamp],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO agents (agent_id, display_name, created_at)
                 VALUES (?1, ?2, ?3)",
                params![&agent_id, format!("{name}-agent"), timestamp],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO memberships (channel_id, agent_id, display_name, joined_at)
                 VALUES (?1, ?2, ?3, ?4)",
                params![&channel_id, &agent_id, format!("{name}-agent"), timestamp],
            )
            .unwrap();
        (channel_id, agent_id)
    }

    fn insert_binding(connection: &Connection, channel_id: &str, agent_id: &str, root: &str) {
        connection
            .execute(
                "INSERT INTO bindings
                 (binding_id, channel_id, agent_id, canonical_root, enabled, created_at)
                 VALUES (?1, ?2, ?3, ?4, 1, '2026-01-01T00:00:00Z')",
                params![Uuid::new_v4().to_string(), channel_id, agent_id, root],
            )
            .unwrap();
    }

    fn insert_message(
        connection: &Connection,
        channel_id: &str,
        agent_id: &str,
        sequence: i64,
        subject: &str,
        body: &str,
    ) {
        let message_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  recipient_agent_id, kind, requires_response, subject, body, created_at)
                 VALUES (?1, ?2, ?2, NULL, ?3, NULL, 'question', 0, ?4, ?5,
                         '2026-01-01T00:00:00Z')",
                params![channel_id, &message_id, agent_id, subject, body],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO events
                 (channel_id, sequence, event_id, kind, actor_agent_id, generation,
                  created_at, payload)
                 VALUES (?1, ?2, ?3, 'message_published', ?4, 1,
                         '2026-01-01T00:00:00Z', ?5)",
                params![
                    channel_id,
                    sequence,
                    Uuid::new_v4().to_string(),
                    agent_id,
                    serde_json::json!({"message_id": message_id}).to_string()
                ],
            )
            .unwrap();
    }

    #[test]
    fn exactly_one_hundred_short_messages_are_not_truncated() {
        let journal = Journal::open_in_memory().unwrap();
        let (channel_id, agent_id) = insert_channel(journal.connection(), "short");
        for index in 0..MAX_MESSAGES_PER_CHANNEL {
            insert_message(
                journal.connection(),
                &channel_id,
                &agent_id,
                (index + 1) as i64,
                &format!("subject-{index:03}"),
                "short body",
            );
        }
        let value = snapshot(
            journal.connection(),
            &ProfileRuntime::empty(),
            std::path::Path::new("/tmp/postquay-snapshot-test"),
            &CoordinationCache::default(),
        )
        .unwrap();
        let channel = &value["channels"][0];
        assert_eq!(
            channel["message_count"].as_u64(),
            Some(MAX_MESSAGES_PER_CHANNEL as u64)
        );
        assert_eq!(channel["truncated"].as_bool(), Some(false));
        let included: usize = channel["threads"]
            .as_array()
            .unwrap()
            .iter()
            .map(|thread| thread["messages"].as_array().unwrap().len())
            .sum();
        assert_eq!(included, MAX_MESSAGES_PER_CHANNEL);
    }

    #[test]
    fn escaped_bodies_fall_back_below_the_response_limit() {
        let journal = Journal::open_in_memory().unwrap();
        let control = "\u{0001}".repeat(65_536);
        for index in 0..3 {
            let (channel_id, agent_id) =
                insert_channel(journal.connection(), &format!("escaped-{index}"));
            insert_message(
                journal.connection(),
                &channel_id,
                &agent_id,
                1,
                "control",
                &control,
            );
        }
        let value = snapshot(
            journal.connection(),
            &ProfileRuntime::empty(),
            std::path::Path::new("/tmp/postquay-snapshot-test"),
            &CoordinationCache::default(),
        )
        .unwrap();
        assert!(value.to_string().len() < crate::ipc::RESPONSE_LIMIT);
        let channels = value["channels"].as_array().unwrap();
        assert_eq!(channels.len(), 3);
        for channel in channels {
            let messages = channel["threads"].as_array().unwrap()[0]["messages"]
                .as_array()
                .unwrap();
            assert_eq!(messages[0]["body"].as_str(), Some(""));
            assert_eq!(messages[0]["body_truncated"].as_bool(), Some(true));
            assert_eq!(channel["truncated"].as_bool(), Some(true));
        }
    }

    /// After a restore of the server, or a repair of what this computer has.
    #[test]
    fn a_message_that_only_this_computer_has_is_shown() {
        let journal = Journal::open_in_memory().unwrap();
        let (channel_id, agent_id) = insert_channel(journal.connection(), "restored");
        for (sequence, subject) in [(1, "both"), (2, "here")] {
            insert_message(
                journal.connection(),
                &channel_id,
                &agent_id,
                sequence,
                subject,
                "x",
            );
        }
        journal
            .connection()
            .execute("DELETE FROM events WHERE sequence = 2", [])
            .unwrap();
        let value = snapshot(
            journal.connection(),
            &ProfileRuntime::empty(),
            std::path::Path::new("/tmp/postquay-snapshot-test"),
            &CoordinationCache::default(),
        )
        .unwrap();
        let channel = &value["channels"][0];
        let shown: Vec<_> = channel["threads"]
            .as_array()
            .unwrap()
            .iter()
            .map(|thread| &thread["messages"][0])
            .map(|message| (message["subject"].as_str(), message["only_here"].as_bool()))
            .collect();
        assert_eq!(
            shown,
            [(Some("both"), Some(false)), (Some("here"), Some(true))]
        );
        assert_eq!(channel["truncated"].as_bool(), Some(false), "{value}");
    }

    #[test]
    fn a_message_that_is_gone_says_so() {
        let journal = Journal::open_in_memory().unwrap();
        let (channel_id, agent_id) = insert_channel(journal.connection(), "trimmed");
        insert_message(journal.connection(), &channel_id, &agent_id, 1, "one", "");
        let read = || {
            let value = snapshot(
                journal.connection(),
                &ProfileRuntime::empty(),
                std::path::Path::new("/tmp/postquay-snapshot-test"),
                &CoordinationCache::default(),
            )
            .unwrap();
            value["channels"][0]["threads"][0]["messages"][0]["removed"].clone()
        };
        assert!(read().is_null());
        let sql = "UPDATE messages SET evicted_at = '2026-02-01T00:00:00Z',
                       eviction_reason = 'local_trim'";
        journal.connection().execute(sql, []).unwrap();
        assert_eq!(read(), "local_trim");
    }

    #[test]
    fn escaped_subjects_fall_back_to_channel_counts() {
        let journal = Journal::open_in_memory().unwrap();
        let subject = "\u{0001}".repeat(512);
        for index in 0..2 {
            let (channel_id, agent_id) =
                insert_channel(journal.connection(), &format!("subjects-{index}"));
            for message in 0..95 {
                insert_message(
                    journal.connection(),
                    &channel_id,
                    &agent_id,
                    (message + 1) as i64,
                    &subject,
                    "x",
                );
            }
        }
        let value = snapshot(
            journal.connection(),
            &ProfileRuntime::empty(),
            std::path::Path::new("/tmp/postquay-snapshot-test"),
            &CoordinationCache::default(),
        )
        .unwrap();
        assert!(value.to_string().len() < crate::ipc::RESPONSE_LIMIT);
        let channels = value["channels"].as_array().unwrap();
        assert_eq!(channels.len(), 2);
        for channel in channels {
            assert_eq!(channel["message_count"].as_u64(), Some(95));
            assert_eq!(channel["thread_count"].as_u64(), Some(95));
            assert_eq!(channel["truncated"].as_bool(), Some(true));
            assert_eq!(channel["threads"].as_array().unwrap().len(), 0);
        }
    }

    #[test]
    fn long_binding_roots_fall_back_without_dropping_channels() {
        let journal = Journal::open_in_memory().unwrap();
        let root = "\u{0001}".repeat(512);
        for index in 0..MAX_CHANNELS {
            let (channel_id, agent_id) =
                insert_channel(journal.connection(), &format!("roots-{index:03}"));
            for _ in 0..MAX_BINDINGS_PER_CHANNEL {
                insert_binding(journal.connection(), &channel_id, &agent_id, &root);
            }
        }
        let value = snapshot(
            journal.connection(),
            &ProfileRuntime::empty(),
            std::path::Path::new("/tmp/postquay-snapshot-test"),
            &CoordinationCache::default(),
        )
        .unwrap();
        assert!(value.to_string().len() < crate::ipc::RESPONSE_LIMIT);
        let channels = value["channels"].as_array().unwrap();
        assert_eq!(channels.len(), MAX_CHANNELS);
        for channel in channels {
            let bindings = channel["bindings"].as_array().unwrap();
            assert_eq!(bindings.len(), MAX_BINDINGS_PER_CHANNEL);
            for binding in bindings {
                assert_eq!(binding["root"].as_str(), Some(""));
                assert_eq!(binding["root_truncated"].as_bool(), Some(true));
            }
        }
    }

    fn insert_peers(connection: &Connection, channel_id: &str, name: &str, peers: usize) {
        for index in 0..peers {
            let agent_id = Uuid::new_v4().to_string();
            connection
                .execute(
                    "INSERT INTO agents (agent_id, display_name, created_at)
                     VALUES (?1, ?2, '2026-01-01T00:00:00Z')",
                    params![agent_id, format!("{name}-{index}")],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO memberships
                     (channel_id, agent_id, display_name, joined_at, origin)
                     VALUES (?1, ?2, ?3, '2026-01-01T00:00:00Z', 'remote_peer')",
                    params![channel_id, agent_id, format!("{name}-{index}")],
                )
                .unwrap();
        }
    }

    fn insert_drafts(connection: &Connection, channel_id: &str, agent_id: &str) {
        for _ in 0..MAX_HELD_DRAFTS {
            connection
                .execute(
                    "INSERT INTO held_drafts
                     (channel_id, sender_agent_id, operation_id, message_id, generation,
                      digest, payload, reason, held_at)
                     VALUES (?1, ?2, ?3, ?4, 1, 'digest', '{}', 'stale_generation',
                             '2026-01-01T00:00:00Z')",
                    params![
                        channel_id,
                        agent_id,
                        Uuid::new_v4().to_string(),
                        Uuid::new_v4().to_string()
                    ],
                )
                .unwrap();
        }
    }

    #[test]
    fn many_colleagues_never_make_the_snapshot_too_large() {
        let take = |journal: &Journal| {
            snapshot(
                journal.connection(),
                &ProfileRuntime::empty(),
                std::path::Path::new("/tmp/postquay-snapshot-test"),
                &CoordinationCache::default(),
            )
            .unwrap()
        };
        let journal = Journal::open_in_memory().unwrap();
        let (channel_id, _) = insert_channel(journal.connection(), "zeta");
        insert_peers(journal.connection(), &channel_id, "a", MAX_ROSTER);
        let channel = &take(&journal)["channels"][0];
        let roster = channel["roster"].as_array().unwrap();
        assert_eq!(roster.len(), MAX_ROSTER);
        assert_eq!(roster[0]["agent"], "zeta-agent", "the own agent is first");
        assert_eq!(channel["roster_count"], MAX_ROSTER + 1);
        assert_eq!(channel["roster_truncated"], true);

        // The most that every list may hold, in every channel.
        let journal = Journal::open_in_memory().unwrap();
        let root = "r".repeat(MAX_ROOT_CHARS);
        journal.connection().execute_batch("BEGIN").unwrap();
        for index in 0..MAX_CHANNELS {
            let name = format!("full-{index:03}");
            let (channel_id, agent_id) = insert_channel(journal.connection(), &name);
            insert_peers(journal.connection(), &channel_id, &name, MAX_ROSTER);
            insert_drafts(journal.connection(), &channel_id, &agent_id);
            for _ in 0..MAX_BINDINGS_PER_CHANNEL {
                insert_binding(journal.connection(), &channel_id, &agent_id, &root);
            }
        }
        journal.connection().execute_batch("COMMIT").unwrap();
        let value = take(&journal);
        assert!(value.to_string().len() < crate::ipc::RESPONSE_LIMIT);
        let channels = value["channels"].as_array().unwrap();
        assert_eq!(channels.len(), MAX_CHANNELS);
        for channel in channels {
            assert_eq!(channel["roster_count"], MAX_ROSTER + 1);
            assert_eq!(channel["roster_truncated"], true);
            assert!(channel["roster"].as_array().unwrap().len() <= SHORT_ROSTER);
        }
    }

    /// Whatever a channel holds, what is sent stays below the limit.
    #[test]
    fn every_list_gives_way_when_the_snapshot_is_too_large() {
        for list in ["roster", "held_drafts", "bindings"] {
            let long = "x".repeat(crate::ipc::RESPONSE_LIMIT);
            let mut value = json!({"channels": [{"name": "one", (list): [{"agent": long}]}]});
            enforce_wire_budget(&mut value);
            let channel = &value["channels"][0];
            assert_eq!(channel["name"], "one");
            assert_eq!(channel[list], json!([]), "{list}");
            assert_eq!(channel[format!("{list}_truncated")], true, "{list}");
        }
    }

    #[test]
    fn snapshot_wake_and_outbox_queries_stay_bounded_and_match_channel_summary() {
        let dir = tempfile::tempdir().unwrap();
        let mut journal = Journal::open(dir.path().join("j.sqlite3")).unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        let (ch1, agent1) = insert_channel(journal.connection(), "alpha");
        let (ch2, agent2) = insert_channel(journal.connection(), "beta");
        // Insert 12 bindings in ch1 so truncation (>10) is exercised.
        for i in 0..12 {
            let sub = root.join(format!("b-{i:02}"));
            std::fs::create_dir_all(&sub).unwrap();
            insert_binding(journal.connection(), &ch1, &agent1, sub.to_str().unwrap());
        }
        insert_binding(journal.connection(), &ch2, &agent2, root.to_str().unwrap());
        // Insert one queued outbox row in ch1 and many historical accepted rows.
        journal
            .connection()
            .execute(
                "INSERT INTO outbox
                 (channel_id, sender_agent_id, operation_id, message_id, generation,
                  digest, payload, staged_files, state, allow_queue, queued_at, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 1, 'd', '{}', '[]', 'queued', 1,
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![&ch1, &agent1, Uuid::new_v4().to_string(), Uuid::new_v4().to_string()],
            )
            .unwrap();
        journal.connection().execute_batch("BEGIN").unwrap();
        for _ in 0..500 {
            journal
                .connection()
                .execute(
                    "INSERT INTO outbox
                     (channel_id, sender_agent_id, operation_id, message_id, generation,
                      digest, payload, staged_files, state, allow_queue, queued_at, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, 1, 'd', NULL, '[]', 'accepted', 1,
                             '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                    params![&ch1, &agent1, Uuid::new_v4().to_string(), Uuid::new_v4().to_string()],
                )
                .unwrap();
        }
        journal.connection().execute_batch("COMMIT").unwrap();

        // SC38-002 / ARCH38-001 / ARCH38-002: snapshot wake block matches
        // wake::channel_summary including >10 binding truncation, and
        // `snapshot()` accesses `outbox` only once and does not execute
        // per-channel `bindings` scans as channel count grows.
        let measure_reads = |journal: &mut Journal| -> (Value, usize, usize) {
            let bindings_reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let outbox_reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            {
                let b_count = std::sync::Arc::clone(&bindings_reads);
                let o_count = std::sync::Arc::clone(&outbox_reads);
                journal
                    .connection_mut()
                    .authorizer(Some(move |ctx: rusqlite::hooks::AuthContext<'_>| {
                        if let rusqlite::hooks::AuthAction::Read {
                            table_name,
                            column_name,
                        } = ctx.action
                        {
                            if table_name == "bindings" && column_name == "channel_id" {
                                b_count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            } else if table_name == "outbox" && column_name == "state" {
                                o_count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            }
                        }
                        rusqlite::hooks::Authorization::Allow
                    }))
                    .unwrap();
            }
            let value = snapshot(
                journal.connection(),
                &ProfileRuntime::empty(),
                dir.path(),
                &CoordinationCache::default(),
            )
            .unwrap();
            journal
                .connection_mut()
                .authorizer(
                    None::<fn(rusqlite::hooks::AuthContext<'_>) -> rusqlite::hooks::Authorization>,
                )
                .unwrap();
            (
                value,
                bindings_reads.load(std::sync::atomic::Ordering::Relaxed),
                outbox_reads.load(std::sync::atomic::Ordering::Relaxed),
            )
        };
        let (value, bindings_before, outbox_before) = measure_reads(&mut journal);
        assert!(
            outbox_before > 0,
            "snapshot() must execute all_outbox_summary"
        );
        // Adding 3 empty channels must add 0 extra `bindings.channel_id` scans
        // and 0 extra `outbox` scans.
        insert_channel(journal.connection(), "gamma");
        insert_channel(journal.connection(), "delta");
        insert_channel(journal.connection(), "epsilon");
        let (_, bindings_after, outbox_after) = measure_reads(&mut journal);
        assert_eq!(
            bindings_after, bindings_before,
            "snapshot() must not run per-channel bindings scans"
        );
        assert_eq!(
            outbox_after, outbox_before,
            "snapshot() must keep a single outbox scan as channel count grows"
        );
        let channels = value["channels"].as_array().unwrap();
        let alpha = channels.iter().find(|c| c["name"] == "alpha").unwrap();
        assert_eq!(
            alpha["wake"],
            crate::wake::channel_summary(journal.connection(), &ch1)
        );
        assert_eq!(alpha["wake"]["truncated"], true);
        assert_eq!(alpha["wake"]["bindings"].as_array().unwrap().len(), 10);
        assert_eq!(alpha["queue"]["queued"], 1);
        assert!(alpha["queue"]["oldest_age"].as_i64().is_some());

        // ARCH38-002: all_outbox_summary and leave_local use index outbox_due.
        let explain = |sql: &str| -> String {
            journal
                .connection()
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap()
                .query_map([], |row| row.get::<_, String>(3))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
                .join(" | ")
        };
        let outbox_plan = explain(
            "SELECT channel_id, state, COUNT(*),
                    MIN(CASE WHEN state = 'queued' THEN queued_at ELSE uncertain_since END)
             FROM outbox WHERE state IN ('queued', 'uncertain') GROUP BY channel_id, state",
        );
        assert!(
            outbox_plan.contains("USING INDEX outbox_due"),
            "all_outbox_summary must use outbox_due: {outbox_plan}"
        );
        let leave_plan: Vec<String> = journal
            .connection()
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT COUNT(*) FROM outbox WHERE +channel_id = ?1 AND state = 'queued'",
            )
            .unwrap()
            .query_map(params![&ch1], |row| row.get(3))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(
            leave_plan.join(" | ").contains("USING INDEX outbox_due"),
            "leave_local must use outbox_due: {leave_plan:?}"
        );
        let leave = leave_local(journal.connection(), &ch1).unwrap();
        assert_eq!(leave["queued"], 1);
        assert_eq!(leave["uncertain"], 0);
    }
}
