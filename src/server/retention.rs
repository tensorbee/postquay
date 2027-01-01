//! Server retention eligibility and preview (F-044).
//!
//! The server adapter reads committed messages in event order, gathers the
//! named exclusion facts from the coordination, claim and lifecycle tables and
//! calls the shared pure engine in [`crate::retention`]. It stores only a
//! one-use preview ticket and one content-free audit row. A preview never
//! writes a message, body, subject, name, label, path or token.

use crate::retention::{
    self, RetentionAttachment, RetentionFacts, RetentionInput, RetentionMessage, RetentionScope,
    RetentionThread,
};
use crate::server::approvals;
use crate::server::config::LifecycleConfig;
use crate::server::context::AuthContext;
use crate::server::coordination::{digest as coordination_digest, stored_receipt, write_receipt};
use crate::server::error::AuthError;
use crate::server::events::rfc3339_utc;
use crate::server::is_uuid;
use crate::server::lifecycle::load_phase;
use crate::server::membership::{
    require_active_member, require_channel_admin, require_human_member, resolve_channel_any,
};
use crate::server::sessions::{STALE_SECONDS, parse_rfc3339_seconds};
use crate::server::stream::StreamHub;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

/// A server preview ticket lives for fifteen minutes.
pub const SERVER_PREVIEW_TTL_SECONDS: u64 = 900;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryPreviewInput {
    pub channel_id: String,
    pub scope: String,
    pub before: Option<String>,
    pub older_than_seconds: Option<u64>,
}

/// Validate the body before any lookup. Exactly one time selector is required
/// and the relative age is bounded by the engine's maximum.
pub fn validate(input: &HistoryPreviewInput) -> Result<(), AuthError> {
    if !is_uuid(&input.channel_id) {
        return Err(AuthError::NotFound);
    }
    if input.scope != "server" {
        return Err(AuthError::InvalidPayload);
    }
    match (&input.before, input.older_than_seconds) {
        (Some(before), None) => {
            let canonical = retention::normalize_cutoff(before).ok_or(AuthError::InvalidPayload)?;
            if canonical.len() != 20 {
                return Err(AuthError::InvalidPayload);
            }
        }
        (None, Some(seconds)) if seconds > 0 && seconds <= retention::MAX_OLDER_THAN_SECONDS => {}
        _ => return Err(AuthError::InvalidPayload),
    }
    Ok(())
}

/// The cutoff resolved once at preview time. `before` is already canonical.
fn cutoff(input: &HistoryPreviewInput, now: SystemTime) -> String {
    match &input.before {
        Some(before) => before.clone(),
        None => retention::cutoff_from_age(now, input.older_than_seconds.unwrap_or_default()),
    }
}

fn collect_fact(
    transaction: &Transaction<'_>,
    channel_id: &str,
    sql: &str,
    extra: &[&dyn rusqlite::ToSql],
    threads: &HashMap<String, String>,
    target: &mut BTreeSet<String>,
) -> Result<(), AuthError> {
    let mut statement = transaction.prepare(sql).map_err(|_| AuthError::Internal)?;
    let mut values: Vec<&dyn rusqlite::ToSql> = vec![&channel_id];
    values.extend_from_slice(extra);
    let rows = statement
        .query_map(values.as_slice(), |row| row.get::<_, String>(0))
        .map_err(|_| AuthError::Internal)?;
    for row in rows {
        let message_id = row.map_err(|_| AuthError::Internal)?;
        if let Some(thread_id) = threads.get(&message_id) {
            target.insert(thread_id.clone());
        }
    }
    Ok(())
}

fn work_ids(
    value: &Value,
    key: &str,
    threads: &HashMap<String, String>,
    target: &mut BTreeSet<String>,
) {
    if let Some(ids) = value.get(key).and_then(Value::as_array) {
        for id in ids.iter().filter_map(Value::as_str) {
            if let Some(thread_id) = threads.get(id) {
                target.insert(thread_id.clone());
            }
        }
    }
}

const ACTIVE_CLAIMS_SQL: &str =
    "SELECT message_id FROM claims WHERE channel_id = ?1 AND state = 'active'";

const EFFECTS_IN_PROGRESS_SQL: &str = "SELECT message_id FROM claim_effects
WHERE channel_id = ?1 AND phase IN ('intent', 'started')";

const EFFECTS_UNCERTAIN_SQL: &str = "SELECT message_id FROM claim_effects
WHERE channel_id = ?1 AND phase = 'uncertain' AND resolution IS NULL";

const OPEN_PREVIEWS_SQL: &str = "SELECT items_json FROM transition_previews
WHERE channel_id = ?1 AND expires_at > ?2 AND consumed_at IS NULL";

/// Open transfer proposals with an active override scope, driving from
/// `transfer_proposals_by_channel` into `override_audit`'s primary key
/// `(channel_id, override_id)` (3SM45-001 / ARCH45-003).
const OPEN_OVERRIDES_SQL: &str = "SELECT o.scope_json
FROM transfer_proposals p
JOIN override_audit o ON o.channel_id = p.channel_id
                     AND o.override_id = p.override_id
WHERE p.channel_id = ?1
  AND p.state IN ('pending', 'approved')
  AND p.expires_at > ?2
  AND p.override_id IS NOT NULL";

/// Keyset-indexed retirement feed page without a secondary message cursor
/// (ARCH45-001).
const RETIREMENTS_FEED_SQL: &str = "SELECT message_id, thread_id, retired_at, retention_revision
FROM message_retirements
WHERE channel_id = ?1 AND retention_revision > ?2
ORDER BY retention_revision, message_id
LIMIT ?3";

/// Keyset-indexed retirement feed page resuming mid-revision using SQLite's
/// row-value comparison on `message_retirements_by_revision` (ARCH45-001).
const RETIREMENTS_FEED_AFTER_MESSAGE_SQL: &str =
    "SELECT message_id, thread_id, retired_at, retention_revision
FROM message_retirements
WHERE channel_id = ?1 AND (retention_revision, message_id) > (?2, ?3)
ORDER BY retention_revision, message_id
LIMIT ?4";

/// Read one channel's ordered threads, files and exclusion facts inside the
/// caller's transaction; `only` limits it to these threads.
fn load_input(
    transaction: &Transaction<'_>,
    channel_id: &str,
    cutoff: &str,
    high_water_seq: i64,
    now_text: &str,
    legal_hold: bool,
    only: Option<&[String]>,
) -> Result<(RetentionInput, Value), AuthError> {
    let only = only.map(|threads| json!(threads).to_string());
    let threads_wanted = if only.is_some() {
        "thread_id IN (SELECT value FROM json_each(?2))"
    } else {
        "?2 IS NULL"
    };
    let m_threads_wanted = if only.is_some() {
        "m.thread_id IN (SELECT value FROM json_each(?2))"
    } else {
        "?2 IS NULL"
    };
    // Every published message records a receipt pointing to its event, so both
    // full-channel and per-thread reads join `messages -> message_receipts ->
    // events` without scanning retired historical events (ARCH40-002). Fall
    // back to scanning `events` only if a legacy fixture lacks a receipt.
    const BY_RECEIPT: &str = "message_receipts r
         CROSS JOIN events e
              ON e.channel_id = r.channel_id AND e.seq = r.seq AND e.kind = 'message_published'
         WHERE r.channel_id = m.channel_id AND r.message_id = m.message_id";
    let by_receipt = !transaction
        .query_row(
            &format!(
                "SELECT EXISTS (SELECT 1 FROM messages m
                 WHERE m.channel_id = ?1 AND {m_threads_wanted}
                   AND NOT EXISTS (SELECT 1 FROM {BY_RECEIPT}))"
            ),
            params![channel_id, only],
            |row| row.get::<_, bool>(0),
        )
        .map_err(|_| AuthError::Internal)?;
    // Read the published events once in sequence order, bounded by the
    // high-water mark, rather than joining every message to the event payload.
    // The event carries the server-assigned commit time and actor.
    let mut published: HashMap<String, (i64, Option<String>)> = HashMap::new();
    {
        let mut statement = transaction
            .prepare(&if by_receipt {
                format!(
                    "SELECT m.message_id, e.seq, e.actor_account_id
                     FROM messages m CROSS JOIN {BY_RECEIPT}
                       AND m.channel_id = ?1 AND {m_threads_wanted} AND e.seq <= ?3"
                )
            } else {
                "SELECT json_extract(payload, '$.message_id'), seq, actor_account_id
                 FROM events
                 WHERE channel_id = ?1 AND kind = 'message_published' AND seq <= ?2
                 ORDER BY seq"
                    .to_owned()
            })
            .map_err(|_| AuthError::Internal)?;
        let read = |row: &rusqlite::Row<'_>| {
            Ok((
                row.get::<_, Option<String>>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        };
        let rows = if by_receipt {
            statement.query_map(params![channel_id, only, high_water_seq], read)
        } else {
            statement.query_map(params![channel_id, high_water_seq], read)
        };
        let rows = rows.map_err(|_| AuthError::Internal)?;
        for row in rows {
            let (message_id, seq, actor) = row.map_err(|_| AuthError::Internal)?;
            if let Some(message_id) = message_id {
                published.entry(message_id).or_insert((seq, actor));
            }
        }
    }
    let mut threads: BTreeMap<String, Vec<RetentionMessage>> = BTreeMap::new();
    {
        let mut statement = transaction
            .prepare(&format!(
                "SELECT message_id, thread_id, parent_id, sender_agent_id,
                        kind, requires_response, created_at,
                        CASE WHEN kind = 'status' AND subject = 'blocked' THEN 1 ELSE 0 END
                 FROM messages
                 WHERE channel_id = ?1 AND {threads_wanted}
                 ORDER BY thread_id, message_id"
            ))
            .map_err(|_| AuthError::Internal)?;
        let rows = statement
            .query_map(params![channel_id, only], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, i64>(7)?,
                ))
            })
            .map_err(|_| AuthError::Internal)?;
        for row in rows {
            let (
                message_id,
                thread_id,
                parent_id,
                sender_agent_id,
                kind,
                requires_response,
                created_at,
                status_blocked,
            ) = row.map_err(|_| AuthError::Internal)?;
            // A message row without a published event has no committed
            // sequence and no confirmed commit time; it keeps its thread
            // excluded rather than disappearing from the model.
            let (seq, account_id, time_confirmed) = match published.get(&message_id) {
                Some((seq, actor)) => (
                    *seq,
                    actor.clone().unwrap_or_else(|| "unknown".to_owned()),
                    true,
                ),
                None => (0, "unknown".to_owned(), false),
            };
            threads
                .entry(thread_id.clone())
                .or_default()
                .push(RetentionMessage {
                    message_id,
                    thread_id,
                    parent_id,
                    sender_agent_id,
                    kind,
                    status_blocked: status_blocked != 0,
                    requires_response: requires_response != 0,
                    created_at,
                    seq,
                    account_id,
                    time_confirmed,
                });
        }
    }
    let threads: Vec<RetentionThread> = threads
        .into_iter()
        .map(|(thread_id, mut messages)| {
            messages.sort_by(|left, right| {
                left.seq
                    .cmp(&right.seq)
                    .then_with(|| left.message_id.cmp(&right.message_id))
            });
            RetentionThread {
                thread_id,
                messages,
            }
        })
        .collect();
    let thread_of_message: HashMap<String, String> = threads
        .iter()
        .flat_map(|thread| {
            thread
                .messages
                .iter()
                .map(|message| (message.message_id.clone(), thread.thread_id.clone()))
        })
        .collect();

    let mut facts = RetentionFacts {
        legal_hold,
        ..RetentionFacts::default()
    };
    collect_fact(
        transaction,
        channel_id,
        ACTIVE_CLAIMS_SQL,
        &[],
        &thread_of_message,
        &mut facts.active_claims,
    )?;
    collect_fact(
        transaction,
        channel_id,
        EFFECTS_IN_PROGRESS_SQL,
        &[],
        &thread_of_message,
        &mut facts.effects_in_progress,
    )?;
    collect_fact(
        transaction,
        channel_id,
        EFFECTS_UNCERTAIN_SQL,
        &[],
        &thread_of_message,
        &mut facts.effects_uncertain,
    )?;
    collect_fact(
        transaction,
        channel_id,
        "SELECT pi.item_id
         FROM transfer_proposals p
         JOIN proposal_items pi ON pi.channel_id = p.channel_id
                              AND pi.proposal_id = p.proposal_id
         WHERE p.channel_id = ?1 AND p.state IN ('pending', 'approved')
           AND p.expires_at > ?2 AND pi.item_kind = 'work'",
        &[&now_text],
        &thread_of_message,
        &mut facts.active_transfers,
    )?;

    // An unexpired transition preview names work items; a duty or coordinator
    // item is channel-level and never thread-scoped.
    {
        let mut statement = transaction
            .prepare(OPEN_PREVIEWS_SQL)
            .map_err(|_| AuthError::Internal)?;
        let rows = statement
            .query_map(params![channel_id, now_text], |row| row.get::<_, String>(0))
            .map_err(|_| AuthError::Internal)?;
        for row in rows {
            let text = row.map_err(|_| AuthError::Internal)?;
            let Ok(items) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            if let Some(items) = items.as_array() {
                for item in items {
                    if item.get("kind").and_then(Value::as_str) == Some("work")
                        && let Some(id) = item.get("id").and_then(Value::as_str)
                        && let Some(thread_id) = thread_of_message.get(id)
                    {
                        facts.unexpired_previews.insert(thread_id.clone());
                    }
                }
            }
        }
    }

    // An override scope is current while its proposal is pending or approved.
    {
        let mut statement = transaction
            .prepare(OPEN_OVERRIDES_SQL)
            .map_err(|_| AuthError::Internal)?;
        let rows = statement
            .query_map(params![channel_id, now_text], |row| row.get::<_, String>(0))
            .map_err(|_| AuthError::Internal)?;
        for row in rows {
            let text = row.map_err(|_| AuthError::Internal)?;
            if let Ok(scope) = serde_json::from_str::<Value>(&text) {
                work_ids(
                    &scope,
                    "work_ids",
                    &thread_of_message,
                    &mut facts.override_scope,
                );
            }
        }
    }

    collect_fact(
        transaction,
        channel_id,
        "SELECT handover_ref FROM transfer_proposals
         WHERE channel_id = ?1 AND state IN ('pending', 'approved')
           AND expires_at > ?2 AND handover_ref IS NOT NULL",
        &[&now_text],
        &thread_of_message,
        &mut facts.handover_refs,
    )?;

    // A departed requester keeps the whole thread for review.
    {
        let mut statement = transaction
            .prepare("SELECT agent_id, state FROM channel_memberships WHERE channel_id = ?1")
            .map_err(|_| AuthError::Internal)?;
        let rows = statement
            .query_map(params![channel_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|_| AuthError::Internal)?;
        let mut states: HashMap<String, String> = HashMap::new();
        for row in rows {
            let (agent_id, state) = row.map_err(|_| AuthError::Internal)?;
            states.insert(agent_id, state);
        }
        for thread in &threads {
            let Some(root) = thread
                .messages
                .iter()
                .find(|message| message.parent_id.is_none())
            else {
                continue;
            };
            if root.kind == crate::threads::QUESTION
                && states.get(&root.sender_agent_id).map(String::as_str) != Some("active")
            {
                facts.requester_departed.insert(thread.thread_id.clone());
            }
        }
    }

    // Server files: one blob per attachment, so a unique blob is reclaimable
    // only when its message's thread is eligible. `retire_batch` passes
    // `only = Some(&threads)` and discards both attachment byte totals and
    // channel-wide `counts()`, so skip those whole-channel queries on batch
    // evaluation inside the single SQLite writer (ARCH44-002).
    let mut attachments: Vec<RetentionAttachment> = Vec::new();
    let counts = if only.is_none() {
        let mut statement = transaction
            .prepare(&format!(
                "SELECT a.blob_id, b.size_bytes, a.message_id
                 FROM message_attachments a
                 JOIN blobs b ON b.channel_id = a.channel_id AND b.blob_id = a.blob_id
                 WHERE a.channel_id = ?1 AND {threads_wanted}"
            ))
            .map_err(|_| AuthError::Internal)?;
        let rows = statement
            .query_map(params![channel_id, only], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(|_| AuthError::Internal)?;
        for row in rows {
            let (blob_id, size_bytes, message_id) = row.map_err(|_| AuthError::Internal)?;
            let Some(thread_id) = thread_of_message.get(&message_id) else {
                continue;
            };
            attachments.push(RetentionAttachment {
                key: blob_id,
                size_bytes: size_bytes.max(0) as u64,
                thread_id: thread_id.clone(),
            });
        }
        counts(transaction, channel_id, now_text)?
    } else {
        Value::Null
    };
    let input = RetentionInput {
        scope: RetentionScope::Server,
        cutoff: cutoff.to_owned(),
        high_water_seq,
        threads,
        facts,
        attachments,
    };
    Ok((input, counts))
}

/// The channel-level impact counters, never content.
fn counts(
    transaction: &Transaction<'_>,
    channel_id: &str,
    now_text: &str,
) -> Result<Value, AuthError> {
    let count = |sql: &str, extra: &[&dyn rusqlite::ToSql]| -> Result<i64, AuthError> {
        let mut values: Vec<&dyn rusqlite::ToSql> = vec![&channel_id];
        values.extend_from_slice(extra);
        transaction
            .query_row(sql, values.as_slice(), |row| row.get(0))
            .map_err(|_| AuthError::Internal)
    };
    Ok(json!({
        "active_claims": count(
            "SELECT COUNT(*) FROM claims WHERE channel_id = ?1 AND state = 'active'",
            &[],
        )?,
        "active_effects": count(
            "SELECT COUNT(*) FROM claim_effects INDEXED BY claim_effects_unsettled_by_channel
             WHERE channel_id = ?1
               AND phase IN ('intent', 'started', 'uncertain')
               AND resolution IS NULL",
            &[],
        )?,
        "pending_proposals": count(
            "SELECT COUNT(*) FROM transfer_proposals
             WHERE channel_id = ?1 AND state IN ('pending', 'approved') AND expires_at > ?2",
            &[&now_text],
        )?,
        "unexpired_previews": count(
            "SELECT COUNT(*) FROM transition_previews
             WHERE channel_id = ?1 AND expires_at > ?2 AND consumed_at IS NULL",
            &[&now_text],
        )?,
        "active_duties": count(
            "SELECT COUNT(*) FROM named_duties WHERE channel_id = ?1 AND state = 'active'",
            &[],
        )?,
    }))
}

/// Computers that could still hold a copy. `unconfirmed` is true when the device
/// has not been seen within the server's presence window (`STALE_SECONDS`).
fn devices(
    transaction: &Transaction<'_>,
    channel_id: &str,
    presence_cutoff: &str,
) -> Result<Vec<Value>, AuthError> {
    let list = crate::server::lifecycle::computers(transaction, channel_id)?;
    Ok(list
        .into_iter()
        .map(|(device_id, last_seen_at)| {
            json!({
                "device_id": device_id,
                "last_seen_at": last_seen_at,
                "unconfirmed": last_seen_at.as_str() < presence_cutoff,
            })
        })
        .collect())
}

fn retention_revision(transaction: &Transaction<'_>, channel_id: &str) -> Result<i64, AuthError> {
    transaction
        .query_row(
            "SELECT COALESCE(
                 (SELECT revision FROM channel_retention WHERE channel_id = ?1), 0)",
            params![channel_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)
}

fn counts_json(result: &crate::retention::RetentionResult) -> String {
    let reasons = result
        .reasons
        .iter()
        .map(|(reason, count)| ((*reason).to_owned(), json!(count)))
        .collect::<serde_json::Map<String, Value>>();
    json!({
        "counts": {
            "threads": result.counts.threads,
            "messages": result.counts.messages,
            "attachments": result.counts.attachments,
            "bytes": result.counts.bytes,
        },
        "reasons": reasons,
    })
    .to_string()
}

/// Earliest expiry among open proposals and transition previews for a channel
/// at `now_text`. A prepared WAL-reader evaluation stays valid only while
/// `now_text` has not crossed this boundary (4SS41-001 / 3SM41-001 / ARCH41-001).
fn earliest_open_expiry(
    transaction: &Transaction<'_>,
    channel_id: &str,
    now_text: &str,
) -> Result<Option<String>, AuthError> {
    let proposal: Option<String> = transaction
        .query_row(
            "SELECT MIN(expires_at) FROM transfer_proposals
             WHERE channel_id = ?1 AND state IN ('pending', 'approved')
               AND expires_at > ?2",
            params![channel_id, now_text],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    let preview: Option<String> = transaction
        .query_row(
            "SELECT MIN(expires_at) FROM transition_previews
             WHERE channel_id = ?1 AND consumed_at IS NULL AND expires_at > ?2",
            params![channel_id, now_text],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    Ok(match (proposal, preview) {
        (Some(a), Some(b)) => Some(if a <= b { a } else { b }),
        (a, b) => a.or(b),
    })
}

fn hash_str(hasher: &mut Sha256, value: &str) {
    hasher.update((value.len() as u64).to_be_bytes());
    hasher.update(value.as_bytes());
}

fn hash_i64(hasher: &mut Sha256, value: i64) {
    hasher.update(value.to_be_bytes());
}

/// Lossless channel-scoped state digest captured on a WAL reader and
/// re-verified inside the writer's `BEGIN IMMEDIATE` transaction when no
/// `db::Writer` monotonic write epoch is available (4SS41-001 / 3SM41-001 /
/// ARCH41-001). When `db::Writer` provides a monotonic `write_epoch`, live
/// commits validate `prepared.writer_epoch == current_writer_epoch` in O(1)
/// with zero SQLite queries instead.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ChannelStamp {
    digest: [u8; 32],
}

impl ChannelStamp {
    fn load(
        transaction: &Transaction<'_>,
        channel_id: &str,
        now_text: &str,
    ) -> Result<Option<Self>, AuthError> {
        let channel: Option<(String, i64, i64, String)> = transaction
            .query_row(
                "SELECT name, head_seq, generation, state FROM channels WHERE channel_id = ?1",
                params![channel_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()
            .map_err(|_| AuthError::Internal)?;
        let Some((channel_name, head_seq, generation, state)) = channel else {
            return Ok(None);
        };
        let phase = load_phase(
            transaction,
            channel_id,
            crate::server::membership::ChannelState::parse(&state)
                .unwrap_or(crate::server::membership::ChannelState::Open),
        )?
        .phase;
        let retention_revision = retention_revision(transaction, channel_id)?;
        let mut hasher = Sha256::new();
        hash_str(&mut hasher, &channel_name);
        hash_i64(&mut hasher, head_seq);
        hash_i64(&mut hasher, generation);
        hash_str(&mut hasher, &state);
        hash_str(&mut hasher, &phase);
        hash_i64(&mut hasher, retention_revision);

        let message_count: i64 = transaction
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE channel_id = ?1",
                params![channel_id],
                |row| row.get(0),
            )
            .map_err(|_| AuthError::Internal)?;
        hash_i64(&mut hasher, message_count);

        let retired_items: i64 = transaction
            .query_row(
                "SELECT COUNT(*)
                 FROM trim_items ti
                 JOIN trim_jobs tj ON tj.job_id = ti.job_id
                 WHERE tj.channel_id = ?1 AND ti.state = 'retired'",
                params![channel_id],
                |row| row.get(0),
            )
            .map_err(|_| AuthError::Internal)?;
        hash_i64(&mut hasher, retired_items);

        let overrides: i64 = transaction
            .query_row(
                "SELECT COUNT(*) FROM override_audit WHERE channel_id = ?1",
                params![channel_id],
                |row| row.get(0),
            )
            .map_err(|_| AuthError::Internal)?;
        hash_i64(&mut hasher, overrides);

        // Hash exact sorted rows across every non-head_seq barrier table so
        // same-second transitions, interior UUID swaps, and trim batch updates
        // can never collide with a stale snapshot.
        hash_str(&mut hasher, "claims");
        {
            let mut stmt = transaction
                .prepare_cached(
                    "SELECT lease_id, message_id, fencing
                     FROM claims
                     WHERE channel_id = ?1 AND state = 'active'
                     ORDER BY lease_id",
                )
                .map_err(|_| AuthError::Internal)?;
            let rows = stmt
                .query_map(params![channel_id], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                })
                .map_err(|_| AuthError::Internal)?;
            for row in rows {
                let (lease_id, message_id, fencing) = row.map_err(|_| AuthError::Internal)?;
                hash_str(&mut hasher, &lease_id);
                hash_str(&mut hasher, &message_id);
                hash_i64(&mut hasher, fencing);
            }
        }

        hash_str(&mut hasher, "effects");
        {
            let mut stmt = transaction
                .prepare_cached(
                    "SELECT effect_id, message_id, phase, COALESCE(resolution, ''), updated_at
                     FROM claim_effects INDEXED BY claim_effects_unsettled_by_channel
                     WHERE channel_id = ?1
                       AND phase IN ('intent', 'started', 'uncertain')
                       AND resolution IS NULL
                     ORDER BY effect_id",
                )
                .map_err(|_| AuthError::Internal)?;
            let rows = stmt
                .query_map(params![channel_id], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                    ))
                })
                .map_err(|_| AuthError::Internal)?;
            for row in rows {
                let (effect_id, message_id, eff_phase, resolution, updated_at) =
                    row.map_err(|_| AuthError::Internal)?;
                hash_str(&mut hasher, &effect_id);
                hash_str(&mut hasher, &message_id);
                hash_str(&mut hasher, &eff_phase);
                hash_str(&mut hasher, &resolution);
                hash_str(&mut hasher, &updated_at);
            }
        }

        hash_str(&mut hasher, "proposals");
        {
            let mut stmt = transaction
                .prepare_cached(
                    "SELECT proposal_id, action, COALESCE(handover_ref, ''), state, expires_at
                     FROM transfer_proposals
                     WHERE channel_id = ?1 AND state IN ('pending', 'approved')
                       AND expires_at > ?2
                     ORDER BY proposal_id",
                )
                .map_err(|_| AuthError::Internal)?;
            let rows = stmt
                .query_map(params![channel_id, now_text], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                    ))
                })
                .map_err(|_| AuthError::Internal)?;
            for row in rows {
                let (proposal_id, action, handover_ref, prop_state, expires_at) =
                    row.map_err(|_| AuthError::Internal)?;
                hash_str(&mut hasher, &proposal_id);
                hash_str(&mut hasher, &action);
                hash_str(&mut hasher, &handover_ref);
                hash_str(&mut hasher, &prop_state);
                hash_str(&mut hasher, &expires_at);
            }
        }

        hash_str(&mut hasher, "previews");
        {
            let mut stmt = transaction
                .prepare_cached(
                    "SELECT preview_id, action, body_digest, expires_at
                     FROM transition_previews
                     WHERE channel_id = ?1 AND consumed_at IS NULL AND expires_at > ?2
                     ORDER BY preview_id",
                )
                .map_err(|_| AuthError::Internal)?;
            let rows = stmt
                .query_map(params![channel_id, now_text], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                })
                .map_err(|_| AuthError::Internal)?;
            for row in rows {
                let (preview_id, action, body_digest, expires_at) =
                    row.map_err(|_| AuthError::Internal)?;
                hash_str(&mut hasher, &preview_id);
                hash_str(&mut hasher, &action);
                hash_str(&mut hasher, &body_digest);
                hash_str(&mut hasher, &expires_at);
            }
        }

        hash_str(&mut hasher, "duties");
        {
            let mut stmt = transaction
                .prepare_cached(
                    "SELECT duty_id, updated_at
                     FROM named_duties
                     WHERE channel_id = ?1 AND state = 'active'
                     ORDER BY duty_id",
                )
                .map_err(|_| AuthError::Internal)?;
            let rows = stmt
                .query_map(params![channel_id], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(|_| AuthError::Internal)?;
            for row in rows {
                let (duty_id, updated_at) = row.map_err(|_| AuthError::Internal)?;
                hash_str(&mut hasher, &duty_id);
                hash_str(&mut hasher, &updated_at);
            }
        }

        hash_str(&mut hasher, "memberships");
        {
            let mut stmt = transaction
                .prepare_cached(
                    "SELECT agent_id, account_id, state, joined_at
                     FROM channel_memberships
                     WHERE channel_id = ?1
                     ORDER BY agent_id",
                )
                .map_err(|_| AuthError::Internal)?;
            let rows = stmt
                .query_map(params![channel_id], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                })
                .map_err(|_| AuthError::Internal)?;
            for row in rows {
                let (agent_id, account_id, mem_state, joined_at) =
                    row.map_err(|_| AuthError::Internal)?;
                hash_str(&mut hasher, &agent_id);
                hash_str(&mut hasher, &account_id);
                hash_str(&mut hasher, &mem_state);
                hash_str(&mut hasher, &joined_at);
            }
        }

        hash_str(&mut hasher, "trim_jobs");
        {
            let mut stmt = transaction
                .prepare_cached(
                    "SELECT job_id, phase, updated_at, COALESCE(checkpoint_json, '')
                     FROM trim_jobs
                     WHERE channel_id = ?1
                     ORDER BY job_id",
                )
                .map_err(|_| AuthError::Internal)?;
            let rows = stmt
                .query_map(params![channel_id], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                })
                .map_err(|_| AuthError::Internal)?;
            for row in rows {
                let (job_id, job_phase, updated_at, checkpoint_json) =
                    row.map_err(|_| AuthError::Internal)?;
                hash_str(&mut hasher, &job_id);
                hash_str(&mut hasher, &job_phase);
                hash_str(&mut hasher, &updated_at);
                hash_str(&mut hasher, &checkpoint_json);
            }
        }

        Ok(Some(Self {
            digest: hasher.finalize().into(),
        }))
    }
}

/// Cross-process + in-process CAS guard for WAL-reader retention preparations
/// (4SS41-001, 4SS42-001, CLI42-001).
pub struct WriterEpochGuard<'a> {
    pub epoch: &'a std::sync::atomic::AtomicU64,
    pub last_data_version: &'a mut i64,
}

fn prepared_matches(
    transaction: &Transaction<'_>,
    channel_id: &str,
    now_text: &str,
    writer_epoch: Option<u64>,
    writer_guard: Option<WriterEpochGuard<'_>>,
    earliest_expiry: Option<&str>,
    stamp: Option<&ChannelStamp>,
) -> Result<bool, AuthError> {
    if earliest_expiry.is_some_and(|exp| now_text >= exp) {
        return Ok(false);
    }
    if let (Some(prepared_epoch), Some(guard)) = (writer_epoch, writer_guard) {
        // Check SQLite's O(1) cross-process PRAGMA data_version inside
        // BEGIN IMMEDIATE so live `postquay server remove` / `server key revoke`
        // commits in another process invalidate stale preparations (4SS42-001 / CLI42-001).
        let data_version: i64 = transaction
            .pragma_query_value(None, "data_version", |row| row.get(0))
            .map_err(|_| AuthError::Internal)?;
        let external_changed = data_version != *guard.last_data_version;
        *guard.last_data_version = data_version;
        if external_changed {
            guard
                .epoch
                .fetch_add(1, std::sync::atomic::Ordering::Release);
            return Ok(false);
        }
        return Ok(prepared_epoch == guard.epoch.load(std::sync::atomic::Ordering::Acquire));
    }
    let Some(expected) = stamp else {
        return Ok(false);
    };
    let current = ChannelStamp::load(transaction, channel_id, now_text)?;
    Ok(current.as_ref() == Some(expected))
}

/// Precomputed retention preview from a WAL reader (ARCH40-002).
#[derive(Debug, Clone)]
pub struct PreparedPreview {
    writer_epoch: Option<u64>,
    earliest_expiry: Option<String>,
    stamp: Option<ChannelStamp>,
    cutoff: String,
    result: crate::retention::RetentionResult,
    impact_counts: Value,
}

/// Reader-side outcome of preparing a retention preview. An empty candidate set
/// returns directly without acquiring the writer lock.
#[derive(Debug, Clone)]
pub enum PreviewPreparation {
    Empty(Value),
    Ready(Box<PreparedPreview>),
}

/// Precomputed trim-request evaluation from a WAL reader (ARCH40-002).
#[derive(Debug, Clone)]
pub struct PreparedTrim {
    writer_epoch: Option<u64>,
    earliest_expiry: Option<String>,
    stamp: Option<ChannelStamp>,
    preview_id: String,
    cutoff: String,
    high_water_seq: i64,
    result: crate::retention::RetentionResult,
    sizes: BTreeMap<String, i64>,
}

/// Precomputed policy-run evaluation from a WAL reader (ARCH40-002).
#[derive(Debug, Clone)]
pub struct PreparedPolicyRun {
    writer_epoch: Option<u64>,
    earliest_expiry: Option<String>,
    stamp: Option<ChannelStamp>,
    cutoff: String,
    head_seq: i64,
    result: crate::retention::RetentionResult,
    sizes: BTreeMap<String, i64>,
}

fn thread_sizes(input: &RetentionInput) -> BTreeMap<String, i64> {
    let mut sizes: BTreeMap<String, i64> = BTreeMap::new();
    for attachment in &input.attachments {
        *sizes.entry(attachment.thread_id.clone()).or_insert(0) +=
            attachment.size_bytes.min(i64::MAX as u64) as i64;
    }
    sizes
}

#[allow(clippy::too_many_arguments)]
fn build_preview_body(
    channel_id: &str,
    channel_name: &str,
    generation: i64,
    revision: i64,
    cutoff: &str,
    high_water_seq: i64,
    result: &crate::retention::RetentionResult,
    devices_list: Vec<Value>,
    legal_hold: bool,
    impact_counts: &Value,
) -> Value {
    let reason_counts = result
        .reasons
        .iter()
        .map(|(reason, count)| ((*reason).to_owned(), json!(count)))
        .collect::<serde_json::Map<String, Value>>();
    json!({
        "scope": "server",
        "channel_id": channel_id,
        "channel": channel_name,
        "generation": generation,
        "retention_revision": revision,
        "cutoff": cutoff,
        "high_water_seq": high_water_seq,
        "empty": result.empty,
        "counts": {
            "threads": result.counts.threads,
            "messages": result.counts.messages,
            "attachments": result.counts.attachments,
            "bytes": result.counts.bytes,
        },
        "reasons": reason_counts,
        "estimated_delay_seconds": retention::estimated_delay_seconds(&result.counts),
        "devices": devices_list,
        "held_backups": 0,
        "backup_expiry": Value::Null,
        "backup_expiry_known": false,
        "legal_hold": legal_hold,
        "active_claims": impact_counts.get("active_claims").cloned().unwrap_or(json!(0)),
        "active_effects": impact_counts.get("active_effects").cloned().unwrap_or(json!(0)),
        "pending_proposals": impact_counts.get("pending_proposals").cloned().unwrap_or(json!(0)),
        "unexpired_previews": impact_counts.get("unexpired_previews").cloned().unwrap_or(json!(0)),
        "active_duties": impact_counts.get("active_duties").cloned().unwrap_or(json!(0)),
        "preview_id": Value::Null,
        "expires_at": Value::Null,
        "phrase": Value::Null,
        "digest": &result.digest,
    })
}

/// Evaluate a retention preview on a read-only WAL connection inside a single
/// deferred snapshot transaction (ARCH40-002). Empty previews return directly
/// without ever queueing on the writer thread.
pub fn prepare_preview(
    connection: &Connection,
    context: &AuthContext,
    input: &HistoryPreviewInput,
    now: SystemTime,
    settings: &LifecycleConfig,
    writer_epoch: Option<u64>,
) -> Result<PreviewPreparation, AuthError> {
    validate(input)?;
    let now_text = rfc3339_utc(now);
    let presence_cutoff = rfc3339_utc(
        now.checked_sub(Duration::from_secs(STALE_SECONDS as u64))
            .unwrap_or(UNIX_EPOCH),
    );
    let cutoff = cutoff(input, now);
    let transaction = connection
        .unchecked_transaction()
        .map_err(|_| AuthError::Internal)?;
    require_active_member(&transaction, context)?;
    require_human_member(&transaction, context)?;
    let channel = resolve_channel_any(&transaction, &context.org.org_id, &input.channel_id)?
        .ok_or(AuthError::NotFound)?;
    require_channel_admin(&transaction, context, &channel.channel_id)?;
    let phase = load_phase(&transaction, &channel.channel_id, channel.state)?;
    if phase.phase != "open" {
        return Err(AuthError::ChannelNotOpen);
    }
    if settings.legal_hold {
        return Err(AuthError::RetentionBlocked {
            reason: "legal_hold",
        });
    }
    let high_water_seq = channel.head_seq;
    let revision = retention_revision(&transaction, &channel.channel_id)?;
    let earliest_expiry = earliest_open_expiry(&transaction, &channel.channel_id, &now_text)?;
    let stamp = if writer_epoch.is_none() {
        Some(
            ChannelStamp::load(&transaction, &channel.channel_id, &now_text)?
                .ok_or(AuthError::NotFound)?,
        )
    } else {
        None
    };
    let (retention_input, impact_counts) = load_input(
        &transaction,
        &channel.channel_id,
        &cutoff,
        high_water_seq,
        &now_text,
        settings.legal_hold,
        None,
    )?;
    let result = retention::evaluate(&retention_input);
    let devices_list = if result.empty {
        devices(&transaction, &channel.channel_id, &presence_cutoff)?
    } else {
        Vec::new()
    };
    transaction.commit().map_err(|_| AuthError::Internal)?;
    if result.empty {
        let body = build_preview_body(
            &channel.channel_id,
            &channel.name,
            channel.generation,
            revision,
            &cutoff,
            high_water_seq,
            &result,
            devices_list,
            settings.legal_hold,
            &impact_counts,
        );
        return Ok(PreviewPreparation::Empty(body));
    }
    Ok(PreviewPreparation::Ready(Box::new(PreparedPreview {
        writer_epoch,
        earliest_expiry,
        stamp,
        cutoff,
        result,
        impact_counts,
    })))
}

/// Mint one server preview ticket inside a single immediate transaction. The
/// ticket binds the actor, channel, generation, retention revision, high-water
/// mark, cutoff and eligible digest. An empty candidate set writes nothing.
#[cfg(test)]
pub fn preview(
    connection: &mut Connection,
    context: &AuthContext,
    input: &HistoryPreviewInput,
    now: SystemTime,
    settings: &LifecycleConfig,
) -> Result<Value, AuthError> {
    preview_with_prepared(connection, context, input, now, settings, None, None)
}

/// Mint one server preview ticket inside a short immediate transaction, reusing
/// `prepared` from a WAL reader whenever the writer epoch or lossless channel
/// stamp still matches (ARCH40-002, 4SS41-001, 3SM41-001, ARCH41-001).
pub fn preview_with_prepared(
    connection: &mut Connection,
    context: &AuthContext,
    input: &HistoryPreviewInput,
    now: SystemTime,
    settings: &LifecycleConfig,
    prepared: Option<PreparedPreview>,
    writer_guard: Option<WriterEpochGuard<'_>>,
) -> Result<Value, AuthError> {
    validate(input)?;
    let now_text = rfc3339_utc(now);
    let expires_at = rfc3339_utc(now + Duration::from_secs(SERVER_PREVIEW_TTL_SECONDS));
    let presence_cutoff = rfc3339_utc(
        now.checked_sub(Duration::from_secs(STALE_SECONDS as u64))
            .unwrap_or(UNIX_EPOCH),
    );
    let cutoff = cutoff(input, now);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    require_active_member(&transaction, context)?;
    // A workload account is never a human operator (S8-R4): refuse it before
    // any channel lookup that could reveal content.
    require_human_member(&transaction, context)?;
    let channel = resolve_channel_any(&transaction, &context.org.org_id, &input.channel_id)?
        .ok_or(AuthError::NotFound)?;
    require_channel_admin(&transaction, context, &channel.channel_id)?;
    let phase = load_phase(&transaction, &channel.channel_id, channel.state)?;
    if phase.phase != "open" {
        return Err(AuthError::ChannelNotOpen);
    }
    if settings.legal_hold {
        return Err(AuthError::RetentionBlocked {
            reason: "legal_hold",
        });
    }
    let high_water_seq = channel.head_seq;
    let revision = retention_revision(&transaction, &channel.channel_id)?;
    let matched = match prepared {
        Some(prepared) if prepared.cutoff == cutoff => {
            if prepared_matches(
                &transaction,
                &channel.channel_id,
                &now_text,
                prepared.writer_epoch,
                writer_guard,
                prepared.earliest_expiry.as_deref(),
                prepared.stamp.as_ref(),
            )? {
                Some(prepared)
            } else {
                None
            }
        }
        _ => None,
    };
    // Always compute the bounded device presence list inside the writer
    // transaction so device grants, revocations, and STALE_SECONDS boundaries
    // are never stale (4SS41-001 / 3SM41-001).
    let devices_list = devices(&transaction, &channel.channel_id, &presence_cutoff)?;
    let (result, impact_counts) = match matched {
        Some(prepared) => (prepared.result, prepared.impact_counts),
        None => {
            let (retention_input, impact_counts) = load_input(
                &transaction,
                &channel.channel_id,
                &cutoff,
                high_water_seq,
                &now_text,
                settings.legal_hold,
                None,
            )?;
            let result = retention::evaluate(&retention_input);
            (result, impact_counts)
        }
    };
    let mut body = build_preview_body(
        &channel.channel_id,
        &channel.name,
        channel.generation,
        revision,
        &cutoff,
        high_water_seq,
        &result,
        devices_list,
        settings.legal_hold,
        &impact_counts,
    );
    if result.empty {
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Ok(body);
    }

    let preview_id = Uuid::new_v4().to_string();
    transaction
        .execute(
            "INSERT INTO retention_previews
             (preview_id, channel_id, actor_account_id, scope, cutoff, high_water_seq,
              generation, retention_revision, eligible_digest, counts_json,
              reclaimable_bytes, created_at, expires_at, consumed_at)
             VALUES (?1, ?2, ?3, 'server', ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, NULL)",
            params![
                &preview_id,
                &channel.channel_id,
                context.account_id,
                &cutoff,
                high_water_seq,
                channel.generation,
                revision,
                &result.digest,
                counts_json(&result),
                result.counts.bytes as i64,
                &now_text,
                &expires_at
            ],
        )
        .map_err(|_| AuthError::Internal)?;
    let detail = json!({
        "action": "preview",
        "preview_id": &preview_id,
        "counts": {
            "threads": result.counts.threads,
            "messages": result.counts.messages,
            "attachments": result.counts.attachments,
            "bytes": result.counts.bytes,
        },
        "cutoff": &cutoff,
        "high_water_seq": high_water_seq,
        "retention_revision": revision,
    })
    .to_string();
    transaction
        .execute(
            "INSERT INTO retention_audit
             (audit_id, channel_id, actor_account_id, action, detail_json, created_at)
             VALUES (?1, ?2, ?3, 'preview', ?4, ?5)",
            params![
                Uuid::new_v4().to_string(),
                &channel.channel_id,
                context.account_id,
                detail,
                &now_text
            ],
        )
        .map_err(|_| AuthError::Internal)?;
    transaction.commit().map_err(|_| AuthError::Internal)?;

    if let Some(object) = body.as_object_mut() {
        object.insert("preview_id".into(), json!(&preview_id));
        object.insert("expires_at".into(), json!(&expires_at));
        object.insert(
            "phrase".into(),
            json!(format!(
                "TRIM {} {} {}",
                channel.name,
                &channel.channel_id[..8],
                result.counts.threads
            )),
        );
    }
    Ok(body)
}

/// `GET /v1/admin/channels/{channel_id}/retention`: the published revision and
/// the latest job pointer. The policy block stays reserved for F-048.
pub fn status(
    connection: &Connection,
    context: &AuthContext,
    channel_id: &str,
) -> Result<Value, AuthError> {
    if !is_uuid(channel_id) {
        return Err(AuthError::NotFound);
    }
    let transaction = connection
        .unchecked_transaction()
        .map_err(|_| AuthError::Internal)?;
    require_active_member(&transaction, context)?;
    // The retention status read is operator-only too (S8-R4).
    require_human_member(&transaction, context)?;
    let channel = resolve_channel_any(&transaction, &context.org.org_id, channel_id)?
        .ok_or(AuthError::NotFound)?;
    require_channel_admin(&transaction, context, &channel.channel_id)?;
    let (revision, last_job_id, last_trim_at): (i64, Option<String>, Option<String>) = transaction
        .query_row(
            "SELECT COALESCE(
                 (SELECT revision FROM channel_retention WHERE channel_id = ?1), 0),
                 (SELECT last_job_id FROM channel_retention WHERE channel_id = ?1),
                 (SELECT last_trim_at FROM channel_retention WHERE channel_id = ?1)",
            params![channel.channel_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .map_err(|_| AuthError::Internal)?;
    let last_job = match &last_job_id {
        Some(job_id) => json!({
            "job_id": job_id,
            "state": Value::Null,
            "trimmed_threads": Value::Null,
        }),
        None => Value::Null,
    };
    let policy = match load_policy(&transaction, &channel.channel_id)? {
        Some(row) => json!({
            "enabled": row.enabled == 1 && row.revoked_at.is_none(),
            "scope": "server",
            "min_age_seconds": row.min_age_seconds,
            "max_batch_threads": row.max_batch_threads,
            "max_batch_bytes": row.max_batch_bytes,
            "interval_seconds": row.interval_seconds,
            "granted_by_account_id": row.granted_by_account_id,
            "granted_at": row.granted_at,
            "expires_at": row.expires_at,
            "revoked_at": row.revoked_at,
            "next_due_at": row.next_due_at,
            "last_run_at": row.last_run_at,
            "last_job_id": row.last_job_id,
            "last_outcome": row.last_outcome,
            "pause_reason": row.pause_reason,
            "updated_at": row.updated_at,
        }),
        None => json!({
            "enabled": false,
            "scope": "server",
            "min_age_seconds": POLICY_DEFAULT_MIN_AGE_SECONDS,
            "max_batch_threads": POLICY_DEFAULT_MAX_BATCH_THREADS,
            "max_batch_bytes": POLICY_DEFAULT_MAX_BATCH_BYTES,
            "interval_seconds": POLICY_DEFAULT_INTERVAL_SECONDS,
            "granted_by_account_id": Value::Null,
            "granted_at": Value::Null,
            "expires_at": Value::Null,
            "revoked_at": Value::Null,
            "next_due_at": Value::Null,
            "last_run_at": Value::Null,
            "last_job_id": Value::Null,
            "last_outcome": Value::Null,
            "pause_reason": Value::Null,
            "updated_at": Value::Null,
        }),
    };
    transaction.commit().map_err(|_| AuthError::Internal)?;
    Ok(json!({
        "channel_id": channel.channel_id,
        "channel": channel.name,
        "revision": revision,
        "last_job_id": last_job_id,
        "last_trim_at": last_trim_at,
        "last_job": last_job,
        "policy": policy,
    }))
}

/// Resolve a UTC instant to epoch seconds. Used by the route to report the
/// cutoff without trusting a client clock.
#[allow(dead_code)]
pub fn cutoff_epoch(cutoff: &str) -> Option<i64> {
    parse_rfc3339_seconds(cutoff)
}

/// The current instant as an RFC 3339 UTC string, for the route's audit merge.
#[allow(dead_code)]
pub fn now_text(now: SystemTime) -> String {
    let seconds = now
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    rfc3339_utc(UNIX_EPOCH + Duration::from_secs(seconds))
}

// ---------------------------------------------------------------------------
// F-046, authorised server history trim
// ---------------------------------------------------------------------------

/// A trim retires about fifty whole threads per short writer transaction.
pub const TRIM_BATCH_THREADS: usize = 50;
/// Reclamation deletes at most this many blobs per short writer transaction.
pub const TRIM_BATCH_BLOBS: usize = 100;

/// The content-free failure classes a trim job records. Anything else is
/// stored as `step_failed`, so an error message can never leak into
/// `error_class`.
const TRIM_FAILURE_CLASSES: &[&str] = &[
    "file_delete_failed",
    "rescan_failed",
    "step_failed",
    "operator_revoked",
    "verification_failed",
];

/// A failed trim job resumes from the checkpoint phase that could not finish.
const TRIM_RESUME_PHASES: &[&str] = &["requested", "retiring", "reclaiming", "verifying"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrimRequest {
    pub channel_id: String,
    pub operation_id: String,
    pub preview_id: String,
    pub confirm: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrimOutcome {
    pub job_id: String,
    pub phase: String,
    pub generation: i64,
    pub retention_revision: i64,
    pub replayed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrimCancelInput {
    pub job_id: String,
    pub operation_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrimCancelOutcome {
    pub job_id: String,
    pub phase: String,
    pub committed: TrimCommitted,
    pub replayed: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrimCommitted {
    pub threads: i64,
    pub messages: i64,
    pub bytes: i64,
}

/// One trim job step. File deletion and the residual scan always run on a
/// blocking task outside the writer (S5-R3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrimStepAction {
    Continue,
    /// Delete `files/<channel>/<blob>` for every listed blob after the
    /// transaction commits. The lease observation decides whether the worker
    /// defers them to the F-030 sweep.
    DeleteFiles {
        channel_id: String,
        blobs: Vec<(String, i64)>,
    },
    /// Observe leases, residual files, WAL bytes and the sweep checkpoint.
    ScanFiles {
        channel_id: String,
    },
    Completed,
    Failed,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrimFileReport {
    pub removed: i64,
    pub bytes: i64,
    /// Blob IDs whose file was removed or was already absent. Their `blobs`
    /// rows may be deleted only after this report is committed.
    #[serde(default)]
    pub handled: Vec<String>,
    /// Blob IDs left for the F-030 maintenance sweep because an unexpired
    /// maintenance lease blocked reclamation (S5-R6). Their `blobs` rows stay,
    /// so the sweep can still find and reclaim the files.
    #[serde(default)]
    pub deferred: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrimScanReport {
    pub held_backups: i64,
    pub held_backup_latest: Option<String>,
    pub files_remaining: i64,
    pub bytes_remaining: i64,
    pub wal_bytes: i64,
    pub sweep_checkpoint: Option<String>,
}

struct TrimJobRow {
    job_id: String,
    channel_id: String,
    org_id: String,
    source: String,
    actor_account_id: Option<String>,
    retention_revision: i64,
    cutoff: String,
    high_water_seq: i64,
    phase: String,
    checkpoint_json: String,
    error_class: Option<String>,
}

type TrimJobValues = (
    String,
    String,
    String,
    String,
    Option<String>,
    i64,
    String,
    i64,
    String,
    String,
    Option<String>,
);

fn load_trim_job(transaction: &Transaction<'_>, job_id: &str) -> Result<TrimJobRow, AuthError> {
    let row: Option<TrimJobValues> = transaction
        .query_row(
            "SELECT job_id, channel_id, org_id, source, actor_account_id,
                    retention_revision, cutoff, high_water_seq, phase, checkpoint_json,
                    error_class
             FROM trim_jobs WHERE job_id = ?1",
            params![job_id],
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
                ))
            },
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let Some((
        job_id,
        channel_id,
        org_id,
        source,
        actor_account_id,
        retention_revision,
        cutoff,
        high_water_seq,
        phase,
        checkpoint_json,
        error_class,
    )) = row
    else {
        return Err(AuthError::NotFound);
    };
    Ok(TrimJobRow {
        job_id,
        channel_id,
        org_id,
        source,
        actor_account_id,
        retention_revision,
        cutoff,
        high_water_seq,
        phase,
        checkpoint_json,
        error_class,
    })
}

fn trim_checkpoint(value: &str) -> Value {
    serde_json::from_str(value).unwrap_or_else(|_| json!({}))
}

fn trim_checkpoint_phase(value: &str) -> Option<String> {
    trim_checkpoint(value)
        .get("phase")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn update_trim_job(
    transaction: &Transaction<'_>,
    job_id: &str,
    phase: &str,
    update: &Value,
    now_text: &str,
) -> Result<(), AuthError> {
    let current: Option<String> = transaction
        .query_row(
            "SELECT checkpoint_json FROM trim_jobs WHERE job_id = ?1",
            params![job_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let mut merged = current
        .as_deref()
        .map(trim_checkpoint)
        .unwrap_or_else(|| json!({}));
    if let (Some(object), Some(fields)) = (merged.as_object_mut(), update.as_object()) {
        for (key, value) in fields {
            object.insert(key.clone(), value.clone());
        }
    } else {
        merged = update.clone();
    }
    let text = merged.to_string();
    if text.len() > 4096 {
        return Err(AuthError::Internal);
    }
    transaction
        .execute(
            "UPDATE trim_jobs SET phase = ?2, checkpoint_json = ?3, updated_at = ?4
             WHERE job_id = ?1",
            params![job_id, phase, text, now_text],
        )
        .map_err(|_| AuthError::Internal)?;
    Ok(())
}

/// Record one content-free retention audit row (F-044/F-046).
#[allow(clippy::too_many_arguments)]
fn write_retention_audit(
    transaction: &Transaction<'_>,
    channel_id: &str,
    account_id: &str,
    action: &str,
    detail: &Value,
    now_text: &str,
) -> Result<(), AuthError> {
    let detail_json = detail.to_string();
    if detail_json.len() > 4096 {
        return Err(AuthError::Internal);
    }
    transaction
        .execute(
            "INSERT INTO retention_audit
             (audit_id, channel_id, actor_account_id, action, detail_json, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                Uuid::new_v4().to_string(),
                channel_id,
                account_id,
                action,
                detail_json,
                now_text
            ],
        )
        .map_err(|_| AuthError::Internal)?;
    Ok(())
}

/// True when the account is still an active human channel or organisation
/// administrator (S8-R4). A running operator job fails `operator_revoked` when
/// this turns false.
fn operator_qualifies(
    transaction: &Transaction<'_>,
    org_id: &str,
    channel_id: &str,
    account_id: &str,
) -> Result<bool, AuthError> {
    let org: Option<(String, String)> = transaction
        .query_row(
            "SELECT role, kind FROM org_memberships
             WHERE org_id = ?1 AND account_id = ?2 AND state = 'active'",
            params![org_id, account_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let Some((role, kind)) = org else {
        return Ok(false);
    };
    if kind != "human" {
        return Ok(false);
    }
    if role == "admin" {
        return Ok(true);
    }
    let membership: Option<String> = transaction
        .query_row(
            "SELECT role FROM channel_memberships
             WHERE channel_id = ?1 AND account_id = ?2 AND state = 'active'
             ORDER BY role = 'admin' DESC LIMIT 1",
            params![channel_id, account_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    Ok(membership.as_deref() == Some("admin"))
}

fn validate_trim(input: &TrimRequest) -> Result<(), AuthError> {
    if !is_uuid(&input.channel_id) || !is_uuid(&input.operation_id) || !is_uuid(&input.preview_id) {
        return Err(AuthError::InvalidPayload);
    }
    if input.confirm.is_empty() || input.confirm.len() > 128 {
        return Err(AuthError::ConfirmationRequired);
    }
    Ok(())
}

fn trim_digest(input: &TrimRequest) -> String {
    coordination_digest(&[
        &input.channel_id,
        &input.operation_id,
        &input.preview_id,
        &input.confirm,
    ])
}

fn stale_preview(reason: &'static str) -> AuthError {
    AuthError::StalePreview { reason }
}

struct PreviewRow {
    cutoff: String,
    high_water_seq: i64,
    generation: i64,
    retention_revision: i64,
    eligible_digest: String,
    expires_at: String,
    consumed_at: Option<String>,
}

type PreviewTuple = (String, i64, i64, i64, String, String, Option<String>);
type TrimJobStatusTuple = (
    String,
    String,
    String,
    Option<String>,
    String,
    i64,
    i64,
    String,
    i64,
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
    String,
);

fn load_preview(
    transaction: &Transaction<'_>,
    context: &AuthContext,
    input: &TrimRequest,
) -> Result<PreviewRow, AuthError> {
    let row: Option<PreviewTuple> = transaction
        .query_row(
            "SELECT cutoff, high_water_seq, generation, retention_revision,
                    eligible_digest, expires_at, consumed_at
             FROM retention_previews
             WHERE preview_id = ?1 AND actor_account_id = ?2 AND channel_id = ?3",
            params![&input.preview_id, &context.account_id, &input.channel_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            },
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let Some((
        cutoff,
        high_water_seq,
        generation,
        retention_revision,
        eligible_digest,
        expires_at,
        consumed_at,
    )) = row
    else {
        return Err(stale_preview("expired"));
    };
    Ok(PreviewRow {
        cutoff,
        high_water_seq,
        generation,
        retention_revision,
        eligible_digest,
        expires_at,
        consumed_at,
    })
}

/// Precompute a trim request's candidate evaluation on a WAL reader so the
/// writer's `BEGIN IMMEDIATE` transaction only checks the channel stamp and
/// writes the job metadata (ARCH40-002). Returns `Ok(None)` when a replay
/// receipt or precondition should be resolved directly on the writer.
pub fn prepare_trim_request(
    connection: &Connection,
    context: &AuthContext,
    input: &TrimRequest,
    now: SystemTime,
    settings: &LifecycleConfig,
    writer_epoch: Option<u64>,
) -> Result<Option<PreparedTrim>, AuthError> {
    validate_trim(input)?;
    let now_text = rfc3339_utc(now);
    let expected_digest = trim_digest(input);
    let transaction = connection
        .unchecked_transaction()
        .map_err(|_| AuthError::Internal)?;
    let org: Option<String> = transaction
        .query_row(
            "SELECT org_id FROM channels WHERE channel_id = ?1",
            params![&input.channel_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    if org.as_deref() != Some(context.org.org_id.as_str()) {
        return Ok(None);
    }
    if stored_receipt(
        &transaction,
        &input.channel_id,
        &context.account_id,
        &input.operation_id,
        &expected_digest,
        &["trim"],
    )?
    .is_some()
    {
        return Ok(None);
    }
    if require_active_member(&transaction, context).is_err()
        || require_human_member(&transaction, context).is_err()
    {
        return Ok(None);
    }
    let Some(channel) = resolve_channel_any(&transaction, &context.org.org_id, &input.channel_id)?
    else {
        return Ok(None);
    };
    if require_channel_admin(&transaction, context, &channel.channel_id).is_err() {
        return Ok(None);
    }
    let phase = load_phase(&transaction, &channel.channel_id, channel.state)?;
    if phase.phase != "open" || settings.legal_hold {
        return Ok(None);
    }
    let Ok(preview) = load_preview(&transaction, context, input) else {
        return Ok(None);
    };
    if preview.consumed_at.is_some()
        || preview.expires_at.as_str() <= now_text.as_str()
        || channel.generation != preview.generation
    {
        return Ok(None);
    }
    let revision = retention_revision(&transaction, &channel.channel_id)?;
    if revision != preview.retention_revision {
        return Ok(None);
    }
    let earliest_expiry = earliest_open_expiry(&transaction, &channel.channel_id, &now_text)?;
    let stamp = if writer_epoch.is_none() {
        let Some(stamp) = ChannelStamp::load(&transaction, &channel.channel_id, &now_text)? else {
            return Ok(None);
        };
        Some(stamp)
    } else {
        None
    };
    let (retention_input, _counts) = load_input(
        &transaction,
        &channel.channel_id,
        &preview.cutoff,
        preview.high_water_seq,
        &now_text,
        settings.legal_hold,
        None,
    )?;
    let result = retention::evaluate(&retention_input);
    let sizes = thread_sizes(&retention_input);
    transaction.commit().map_err(|_| AuthError::Internal)?;
    Ok(Some(PreparedTrim {
        writer_epoch,
        earliest_expiry,
        stamp,
        preview_id: input.preview_id.clone(),
        cutoff: preview.cutoff,
        high_water_seq: preview.high_water_seq,
        result,
        sizes,
    }))
}

/// Request one authorised server trim. One `BEGIN IMMEDIATE` transaction binds
/// the preview, rechecks the candidate set at its cutoff and high-water mark,
/// compares the phrase, records the job and items and writes one content-free
/// audit row and one account-keyed receipt. Nothing is deleted here.
#[cfg(test)]
pub fn trim_request(
    connection: &mut Connection,
    context: &AuthContext,
    input: &TrimRequest,
    now: SystemTime,
    settings: &LifecycleConfig,
    hints: Option<&StreamHub>,
) -> Result<TrimOutcome, AuthError> {
    trim_request_with_prepared(connection, context, input, now, settings, hints, None, None)
}

/// Commit a trim request inside a short immediate transaction, reusing
/// `prepared` from a WAL reader whenever the writer epoch or lossless channel
/// stamp still matches (ARCH40-002, 4SS41-001, 3SM41-001, ARCH41-001).
#[allow(clippy::too_many_arguments)]
pub fn trim_request_with_prepared(
    connection: &mut Connection,
    context: &AuthContext,
    input: &TrimRequest,
    now: SystemTime,
    settings: &LifecycleConfig,
    hints: Option<&StreamHub>,
    prepared: Option<PreparedTrim>,
    writer_guard: Option<WriterEpochGuard<'_>>,
) -> Result<TrimOutcome, AuthError> {
    validate_trim(input)?;
    let now_text = rfc3339_utc(now);
    let expected_digest = trim_digest(input);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    // Another organisation gets the uniform 404 before any authority check.
    let org: Option<String> = transaction
        .query_row(
            "SELECT org_id FROM channels WHERE channel_id = ?1",
            params![&input.channel_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    if org.as_deref() != Some(context.org.org_id.as_str()) {
        return Err(AuthError::NotFound);
    }
    if let Some(result_json) = stored_receipt(
        &transaction,
        &input.channel_id,
        &context.account_id,
        &input.operation_id,
        &expected_digest,
        &["trim"],
    )? {
        let mut outcome: TrimOutcome =
            serde_json::from_str(&result_json).map_err(|_| AuthError::Internal)?;
        outcome.replayed = true;
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Ok(outcome);
    }
    require_active_member(&transaction, context)?;
    require_human_member(&transaction, context)?;
    let channel = resolve_channel_any(&transaction, &context.org.org_id, &input.channel_id)?
        .ok_or(AuthError::NotFound)?;
    require_channel_admin(&transaction, context, &channel.channel_id)?;
    let phase = load_phase(&transaction, &channel.channel_id, channel.state)?;
    if phase.phase != "open" {
        return Err(AuthError::ChannelNotOpen);
    }
    if settings.legal_hold {
        return Err(AuthError::RetentionBlocked {
            reason: "legal_hold",
        });
    }
    let preview = load_preview(&transaction, context, input)?;
    if preview.consumed_at.is_some() {
        return Err(stale_preview("consumed"));
    }
    if preview.expires_at.as_str() <= now_text.as_str() {
        return Err(stale_preview("expired"));
    }
    if channel.generation != preview.generation {
        return Err(stale_preview("generation_changed"));
    }
    let revision = retention_revision(&transaction, &channel.channel_id)?;
    if revision != preview.retention_revision {
        return Err(stale_preview("revision_changed"));
    }
    let matched = match prepared {
        Some(prepared)
            if prepared.preview_id == input.preview_id
                && prepared.cutoff == preview.cutoff
                && prepared.high_water_seq == preview.high_water_seq =>
        {
            if prepared_matches(
                &transaction,
                &channel.channel_id,
                &now_text,
                prepared.writer_epoch,
                writer_guard,
                prepared.earliest_expiry.as_deref(),
                prepared.stamp.as_ref(),
            )? {
                Some(prepared)
            } else {
                None
            }
        }
        _ => None,
    };
    let (result, sizes) = match matched {
        Some(prepared) => (prepared.result, prepared.sizes),
        None => {
            let (retention_input, _counts) = load_input(
                &transaction,
                &channel.channel_id,
                &preview.cutoff,
                preview.high_water_seq,
                &now_text,
                settings.legal_hold,
                None,
            )?;
            let result = retention::evaluate(&retention_input);
            let sizes = thread_sizes(&retention_input);
            (result, sizes)
        }
    };
    if result.digest != preview.eligible_digest {
        return Err(stale_preview("candidate_changed"));
    }
    let phrase = format!(
        "TRIM {} {} {}",
        channel.name,
        &channel.channel_id[..8],
        result.counts.threads
    );
    if input.confirm != phrase {
        return Err(AuthError::ConfirmationRequired);
    }
    // One active job per channel. The partial unique index is the backstop; the
    // explicit lookup lets the response name the running job.
    let active: Option<String> = transaction
        .query_row(
            "SELECT job_id FROM trim_jobs
             WHERE channel_id = ?1 AND phase NOT IN ('completed', 'failed', 'cancelled')
             ORDER BY created_at LIMIT 1",
            params![&channel.channel_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    if let Some(job_id) = active {
        return Err(AuthError::TrimInProgress { job_id });
    }
    approvals::require(
        &transaction,
        context,
        &channel.channel_id,
        "trim",
        Some(&input.preview_id),
        &coordination_digest(&[&channel.channel_id, &input.preview_id, &input.confirm]),
        json!({
            "channel": channel.name,
            "threads": result.counts.threads,
            "messages": result.counts.messages,
            "attachments": result.counts.attachments,
        }),
        now,
    )?;
    let consumed = transaction
        .execute(
            "UPDATE retention_previews SET consumed_at = ?1
             WHERE preview_id = ?2 AND consumed_at IS NULL",
            params![&now_text, &input.preview_id],
        )
        .map_err(|_| AuthError::Internal)?;
    if consumed != 1 {
        return Err(stale_preview("consumed"));
    }

    let job_id = Uuid::new_v4().to_string();
    let counts_json = json!({
        "threads": result.counts.threads,
        "messages": result.counts.messages,
        "attachments": result.counts.attachments,
        "bytes": result.counts.bytes,
    })
    .to_string();
    transaction
        .execute(
            "INSERT INTO trim_jobs
             (job_id, channel_id, org_id, source, actor_account_id, generation,
              retention_revision, cutoff, high_water_seq, eligible_digest, phase,
              checkpoint_json, counts_json, report_json, created_at, updated_at,
              completed_at, outcome, error_class)
             VALUES (?1, ?2, ?3, 'operator', ?4, ?5, ?6, ?7, ?8, ?9, 'requested',
                     ?10, ?11, '{}', ?12, ?12, NULL, NULL, NULL)",
            params![
                &job_id,
                &channel.channel_id,
                &context.org.org_id,
                &context.account_id,
                channel.generation,
                revision,
                &preview.cutoff,
                preview.high_water_seq,
                &result.digest,
                json!({"phase": "requested"}).to_string(),
                &counts_json,
                &now_text
            ],
        )
        .map_err(|_| AuthError::Internal)?;
    for thread_id in &result.eligible_threads {
        transaction
            .execute(
                "INSERT INTO trim_items (job_id, thread_id, size_bytes, state, reason)
                 VALUES (?1, ?2, ?3, 'pending', NULL)",
                params![
                    &job_id,
                    thread_id,
                    sizes.get(thread_id).copied().unwrap_or(0)
                ],
            )
            .map_err(|_| AuthError::Internal)?;
    }
    write_retention_audit(
        &transaction,
        &channel.channel_id,
        &context.account_id,
        "trim_request",
        &json!({
            "job_id": job_id,
            "preview_id": input.preview_id,
            "threads": result.counts.threads,
            "messages": result.counts.messages,
            "attachments": result.counts.attachments,
            "bytes": result.counts.bytes,
            "cutoff": preview.cutoff,
            "high_water_seq": preview.high_water_seq,
            "retention_revision": revision,
        }),
        &now_text,
    )?;
    let outcome = TrimOutcome {
        job_id: job_id.clone(),
        phase: "requested".to_owned(),
        generation: channel.generation,
        retention_revision: revision,
        replayed: false,
    };
    write_receipt(
        &transaction,
        &channel.channel_id,
        &context.account_id,
        None,
        &input.operation_id,
        &expected_digest,
        "trim",
        &json!({
            "job_id": job_id,
            "phase": "requested",
            "generation": channel.generation,
            "retention_revision": revision,
            "replayed": false,
        }),
        &now_text,
    )?;
    transaction.commit().map_err(|_| AuthError::Internal)?;
    if let Some(hints) = hints {
        hints.publish_hint(
            &context.org.org_id,
            &channel.channel_id,
            0,
            channel.generation,
        );
    }
    Ok(outcome)
}

fn trim_committed(transaction: &Transaction<'_>, job_id: &str) -> Result<TrimCommitted, AuthError> {
    let (threads, bytes): (i64, i64) = transaction
        .query_row(
            "SELECT COUNT(*), COALESCE(SUM(size_bytes), 0) FROM trim_items
             WHERE job_id = ?1 AND state = 'retired'",
            params![job_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|_| AuthError::Internal)?;
    let messages: i64 = transaction
        .query_row(
            "SELECT COUNT(*) FROM message_retirements WHERE job_id = ?1",
            params![job_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    Ok(TrimCommitted {
        threads,
        messages,
        bytes,
    })
}

fn cancel_digest(input: &TrimCancelInput) -> String {
    coordination_digest(&[&input.job_id, &input.operation_id])
}

/// True when the channel is already purging or deleted. A trim job must never
/// append `history_retired` into `events` or mutate `channel_retention`,
/// `uploads`, or `blobs` while a channel purge owns or has removed the channel
/// (3SM50-001).
fn channel_is_purging_or_missing(
    transaction: &Transaction<'_>,
    channel_id: &str,
) -> Result<bool, AuthError> {
    let exists: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM channels WHERE channel_id = ?1)",
            params![channel_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    if !exists {
        return Ok(true);
    }
    let phase: Option<String> = transaction
        .query_row(
            "SELECT phase FROM channel_lifecycle WHERE channel_id = ?1",
            params![channel_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    Ok(phase.as_deref() == Some("purging"))
}

/// Mark a trim job terminally cancelled without announcing `history_retired`
/// when a channel purge supersedes it (3SM50-001).
fn cancel_for_purge(
    transaction: &Transaction<'_>,
    job_id: &str,
    now_text: &str,
) -> Result<(), AuthError> {
    transaction
        .execute(
            "UPDATE trim_jobs
             SET phase = 'cancelled', outcome = 'cancelled', error_class = NULL,
                 completed_at = COALESCE(completed_at, ?2), updated_at = ?2
             WHERE job_id = ?1 AND phase NOT IN ('completed', 'cancelled')",
            params![job_id, now_text],
        )
        .map_err(|_| AuthError::Internal)?;
    Ok(())
}

/// Make the deletions of a job that is over known: clients read them once the
/// channel's revision covers them. Returns the new revision.
fn announce_retirements(
    transaction: &Transaction<'_>,
    job: &TrimJobRow,
    retired: &TrimCommitted,
    now_text: &str,
) -> Result<i64, AuthError> {
    if channel_is_purging_or_missing(transaction, &job.channel_id)? {
        return Err(AuthError::ChannelNotOpen);
    }
    let revision = job.retention_revision + 1;
    let published = transaction
        .execute(
            "UPDATE channel_retention
             SET revision = ?2, last_job_id = ?3, last_trim_at = ?4, updated_at = ?4
             WHERE channel_id = ?1 AND revision = ?5",
            params![
                &job.channel_id,
                revision,
                &job.job_id,
                now_text,
                job.retention_revision
            ],
        )
        .map_err(|_| AuthError::Internal)?;
    if published != 1 {
        // Never reuse or go back to a revision that was already announced.
        return Err(AuthError::Internal);
    }
    let payload = json!({
        "job_id": job.job_id,
        "retention_revision": revision,
        "cutoff": job.cutoff,
        "high_water_seq": job.high_water_seq,
        "threads": retired.threads,
        "messages": retired.messages,
        "bytes": retired.bytes,
    })
    .to_string();
    crate::server::events::append_in_transaction(
        transaction,
        &job.channel_id,
        crate::server::events::HISTORY_RETIRED,
        &payload,
        None,
        now_text,
    )
    .map_err(|_| AuthError::Internal)?;
    Ok(revision)
}

/// The same for a job that ends early, by failing or by being cancelled: what it
/// deleted stays deleted. A job that resumes later continues under a new revision.
/// Returns whether there was anything to tell.
fn announce_early_end(
    transaction: &Transaction<'_>,
    job: &TrimJobRow,
    now_text: &str,
) -> Result<bool, AuthError> {
    if channel_is_purging_or_missing(transaction, &job.channel_id)? {
        return Ok(false);
    }
    let unannounced: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM message_retirements r
             JOIN channel_retention c ON c.channel_id = r.channel_id AND c.revision = ?2
             WHERE r.channel_id = ?3 AND r.retention_revision = ?2 + 1 AND r.job_id = ?1)",
            params![&job.job_id, job.retention_revision, &job.channel_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    if unannounced {
        let committed = trim_committed(transaction, &job.job_id)?;
        announce_retirements(transaction, job, &committed, now_text)?;
    }
    Ok(unannounced)
}

/// Wake every client of a channel once, so that it fetches what is new.
fn wake_channel(connection: &Connection, hints: Option<&StreamHub>, channel_id: &str) {
    let Some(hints) = hints else { return };
    if let Ok((org_id, head_seq, generation)) = connection.query_row(
        "SELECT org_id, head_seq, generation FROM channels WHERE channel_id = ?1",
        params![channel_id],
        |row| Ok((row.get::<_, String>(0)?, row.get(1)?, row.get(2)?)),
    ) {
        hints.publish_hint(&org_id, channel_id, head_seq, generation);
    }
}

/// Cancel one trim job. Purge jobs are never cancellable (S8-R10); the purge
/// path is unchanged.
pub fn trim_cancel(
    connection: &mut Connection,
    context: &AuthContext,
    input: &TrimCancelInput,
    now: SystemTime,
    hints: Option<&StreamHub>,
) -> Result<TrimCancelOutcome, AuthError> {
    if !is_uuid(&input.job_id) || !is_uuid(&input.operation_id) {
        return Err(AuthError::InvalidPayload);
    }
    let now_text = rfc3339_utc(now);
    let expected_digest = cancel_digest(input);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    let job: Option<(String, String, String, String)> = transaction
        .query_row(
            "SELECT channel_id, org_id, phase, source FROM trim_jobs WHERE job_id = ?1",
            params![&input.job_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let Some((channel_id, org_id, phase, source)) = job else {
        // A purge job is never cancellable (S8-R10), but only someone who may
        // see it learns that it exists. Everyone else gets the uniform 404.
        crate::server::purge::job_status(&transaction, context, &input.job_id)?;
        return Err(AuthError::JobNotCancellable);
    };
    if org_id != context.org.org_id {
        return Err(AuthError::NotFound);
    }
    if let Some(result_json) = stored_receipt(
        &transaction,
        &channel_id,
        &context.account_id,
        &input.operation_id,
        &expected_digest,
        &["trim_cancel"],
    )? {
        let mut outcome: TrimCancelOutcome =
            serde_json::from_str(&result_json).map_err(|_| AuthError::Internal)?;
        outcome.replayed = true;
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Ok(outcome);
    }
    require_active_member(&transaction, context)?;
    require_human_member(&transaction, context)?;
    require_channel_admin(&transaction, context, &channel_id)?;
    if channel_is_purging_or_missing(&transaction, &channel_id)? {
        return Err(AuthError::JobNotCancellable);
    }
    if matches!(phase.as_str(), "completed" | "cancelled") {
        return Err(AuthError::JobNotCancellable);
    }
    let updated = transaction
        .execute(
            "UPDATE trim_jobs
             SET phase = 'cancelled', outcome = 'cancelled', completed_at = ?2,
                 updated_at = ?2
             WHERE job_id = ?1 AND (phase IN
                 ('requested', 'retiring', 'reclaiming', 'verifying')
                 -- A failed job is tried again, unless a restore replaced it.
                 OR (phase = 'failed' AND error_class IS NOT 'restore_superseded'))",
            params![&input.job_id, &now_text],
        )
        .map_err(|_| AuthError::Internal)?;
    if updated != 1 {
        return Err(AuthError::JobNotCancellable);
    }
    let committed = trim_committed(&transaction, &input.job_id)?;
    let job_row = load_trim_job(&transaction, &input.job_id)?;
    // What is deleted stays deleted, so the clients have to hear about it.
    let retired = announce_early_end(&transaction, &job_row, &now_text)?;
    if source == "policy" {
        let live_rows = trim_live_rows(&transaction, &job_row)?;
        let report = json!({
            "committed": {
                "threads": committed.threads,
                "messages": committed.messages,
                "bytes": committed.bytes,
            },
            "live_rows": live_rows,
            "outcome": "cancelled",
        })
        .to_string();
        record_policy_job_outcome(
            &transaction,
            &job_row,
            "cancelled",
            &report,
            None,
            &now_text,
        )?;
    }
    write_retention_audit(
        &transaction,
        &channel_id,
        &context.account_id,
        "trim_cancel",
        &json!({
            "job_id": input.job_id,
            "committed": {
                "threads": committed.threads,
                "messages": committed.messages,
                "bytes": committed.bytes,
            },
        }),
        &now_text,
    )?;
    let outcome = TrimCancelOutcome {
        job_id: input.job_id.clone(),
        phase: "cancelled".to_owned(),
        committed: committed.clone(),
        replayed: false,
    };
    write_receipt(
        &transaction,
        &channel_id,
        &context.account_id,
        None,
        &input.operation_id,
        &expected_digest,
        "trim_cancel",
        &json!({
            "job_id": input.job_id,
            "phase": "cancelled",
            "committed": {
                "threads": committed.threads,
                "messages": committed.messages,
                "bytes": committed.bytes,
            },
            "replayed": false,
        }),
        &now_text,
    )?;
    transaction.commit().map_err(|_| AuthError::Internal)?;
    if retired {
        wake_channel(connection, hints, &channel_id);
    }
    Ok(outcome)
}

/// The named exclusion reason for one thread, recomputed against the preview's
/// cutoff and high-water mark. `None` means the thread is still eligible.
fn thread_reason(input: &RetentionInput, thread_id: &str) -> Option<&'static str> {
    let Some(thread) = input.threads.iter().find(|t| t.thread_id == thread_id) else {
        return Some("recent_activity");
    };
    let single = RetentionInput {
        scope: input.scope,
        cutoff: input.cutoff.clone(),
        high_water_seq: input.high_water_seq,
        threads: vec![thread.clone()],
        facts: input.facts.clone(),
        attachments: Vec::new(),
    };
    let result = retention::evaluate(&single);
    if result.empty {
        retention::REASONS
            .iter()
            .find(|reason| {
                result
                    .reasons
                    .iter()
                    .any(|(name, count)| name == *reason && *count == 1)
            })
            .copied()
    } else {
        None
    }
}

fn fail_trim_job(
    transaction: &Transaction<'_>,
    job: &TrimJobRow,
    error_class: &str,
    resume_phase: &str,
    report: &Value,
    now_text: &str,
) -> Result<(), AuthError> {
    let error_class = if TRIM_FAILURE_CLASSES.contains(&error_class) {
        error_class
    } else {
        "step_failed"
    };
    let report_text = report.to_string();
    if report_text.len() > 8192 {
        return Err(AuthError::Internal);
    }
    update_trim_job(
        transaction,
        &job.job_id,
        "failed",
        &json!({"phase": resume_phase, "error_class": error_class}),
        now_text,
    )?;
    transaction
        .execute(
            "UPDATE trim_jobs
             SET outcome = 'failed', error_class = ?2, report_json = ?3,
                 completed_at = ?4, updated_at = ?4
             WHERE job_id = ?1",
            params![&job.job_id, error_class, report_text, now_text],
        )
        .map_err(|_| AuthError::Internal)?;
    if error_class == "operator_revoked" {
        // The job is taken up again at some later start, and then only announces
        // and cleans up what is gone already. That the person has their rights
        // back by then approves no further deletion.
        transaction
            .execute(
                "UPDATE trim_items SET state = 'skipped', reason = 'operator_revoked'
                 WHERE job_id = ?1 AND state = 'pending'",
                params![&job.job_id],
            )
            .map_err(|_| AuthError::Internal)?;
    }
    announce_early_end(transaction, job, now_text)?;
    if job.source == "policy" {
        let pause_reason = if error_class == "operator_revoked" {
            "operator_revoked"
        } else {
            "run_failed"
        };
        let paused = record_policy_job_outcome(
            transaction,
            job,
            "failed",
            &report_text,
            Some(pause_reason),
            now_text,
        )?;
        if paused {
            write_retention_audit(
                transaction,
                &job.channel_id,
                job.actor_account_id.as_deref().unwrap_or_default(),
                "policy_pause",
                &json!({"reason": pause_reason, "job_id": job.job_id}),
                now_text,
            )?;
        }
    }
    Ok(())
}

/// The messages of one thread, newest first, so replies come before the root.
pub(super) fn messages_of_thread(
    transaction: &Transaction<'_>,
    channel_id: &str,
    thread_id: &str,
) -> Result<Vec<String>, AuthError> {
    let mut statement = transaction
        .prepare(
            "SELECT message_id FROM messages
             WHERE channel_id = ?1 AND thread_id = ?2 ORDER BY rowid DESC",
        )
        .map_err(|_| AuthError::Internal)?;
    statement
        .query_map(params![channel_id, thread_id], |row| row.get(0))
        .and_then(Iterator::collect)
        .map_err(|_| AuthError::Internal)
}

/// Run one deletion for each message (`?1` the channel, `?2` the message). With
/// the thread in a subquery instead, SQLite reads every message of the channel.
pub(super) fn delete_for_messages(
    transaction: &Transaction<'_>,
    sql: &str,
    channel_id: &str,
    message_ids: &[String],
) -> Result<(), AuthError> {
    let mut statement = transaction.prepare(sql).map_err(|_| AuthError::Internal)?;
    for message_id in message_ids {
        statement
            .execute(params![channel_id, message_id])
            .map_err(|_| AuthError::Internal)?;
    }
    Ok(())
}

/// Delete one eligible thread in FK-safe order and record one retirement row
/// per message. Every step is idempotent by message and thread ID so a restart
/// repeats nothing that already committed.
fn retire_thread(
    transaction: &Transaction<'_>,
    job: &TrimJobRow,
    thread_id: &str,
    now_text: &str,
) -> Result<i64, AuthError> {
    let message_ids = messages_of_thread(transaction, &job.channel_id, thread_id)?;
    let of_each_message =
        |sql: &str| delete_for_messages(transaction, sql, &job.channel_id, &message_ids);
    // (b) effects, then claims, then the root's work assignment.
    of_each_message("DELETE FROM claim_effects WHERE channel_id = ?1 AND message_id = ?2")?;
    of_each_message(
        "DELETE FROM claims WHERE channel_id = ?1 AND message_id = ?2 AND state <> 'active'",
    )?;
    transaction
        .execute(
            "DELETE FROM work_assignments WHERE channel_id = ?1 AND work_id = ?2",
            params![&job.channel_id, thread_id],
        )
        .map_err(|_| AuthError::Internal)?;
    // (b) mark completed uploads of retired messages before deleting their
    // message_attachments so even a cancelled, failed, or archived trim lets
    // the hourly sweep reclaim blobs and never leaves unredacted metadata
    // (3SM39-01), then delete attachments and replies before the root.
    // Query message_attachments first (PK lookup) and update uploads by
    // (blob_id, channel_id) via `uploads_by_blob` so attachment-free messages
    // do zero work on `uploads`.
    let mut retired_blobs = Vec::new();
    {
        let mut lookup = transaction
            .prepare_cached(
                "SELECT blob_id FROM message_attachments
                 WHERE channel_id = ?1 AND message_id = ?2",
            )
            .map_err(|_| AuthError::Internal)?;
        for message_id in &message_ids {
            let rows = lookup
                .query_map(params![&job.channel_id, message_id], |row| {
                    row.get::<_, String>(0)
                })
                .map_err(|_| AuthError::Internal)?;
            for row in rows {
                retired_blobs.push(row.map_err(|_| AuthError::Internal)?);
            }
        }
    }
    if !retired_blobs.is_empty() {
        let mut mark_upload = transaction
            .prepare_cached(
                "UPDATE uploads
                 SET retired_at = COALESCE(retired_at, ?3),
                     name = 'deleted',
                     sha256 = printf('%064d', 0)
                 WHERE blob_id = ?1 AND channel_id = ?2 AND state = 'complete'",
            )
            .map_err(|_| AuthError::Internal)?;
        for blob_id in &retired_blobs {
            mark_upload
                .execute(params![blob_id, &job.channel_id, now_text])
                .map_err(|_| AuthError::Internal)?;
        }
    }
    of_each_message("DELETE FROM message_attachments WHERE channel_id = ?1 AND message_id = ?2")?;
    for message_id in &message_ids {
        transaction
            .execute(
                "DELETE FROM messages WHERE channel_id = ?1 AND message_id = ?2",
                params![&job.channel_id, message_id],
            )
            .map_err(|_| AuthError::Internal)?;
        transaction
            .execute(
                "INSERT OR IGNORE INTO message_retirements
                 (channel_id, org_id, message_id, thread_id, job_id,
                  retention_revision, retired_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    &job.channel_id,
                    &job.org_id,
                    message_id,
                    thread_id,
                    &job.job_id,
                    // The revision the job publishes at completion, so a
                    // device at revision N sees the retirements of the job
                    // that moves the channel from N to N+1 (F-047 feed).
                    job.retention_revision + 1,
                    now_text
                ],
            )
            .map_err(|_| AuthError::Internal)?;
    }
    Ok(message_ids.len() as i64)
}

fn retire_batch(
    transaction: &Transaction<'_>,
    job: &TrimJobRow,
    now_text: &str,
    legal_hold: bool,
) -> Result<TrimStepAction, AuthError> {
    // Recheck the channel phase and, for an operator job, the actor's standing.
    let phase: Option<String> = transaction
        .query_row(
            "SELECT phase FROM channel_lifecycle WHERE channel_id = ?1",
            params![&job.channel_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    if phase.as_deref() != Some("open") {
        fail_trim_job(
            transaction,
            job,
            "step_failed",
            "retiring",
            &json!({"live_rows": null, "reason": "channel_not_open"}),
            now_text,
        )?;
        return Ok(TrimStepAction::Failed);
    }
    // The person behind a job is checked again before every batch it deletes
    // (S8-R4). With nothing left to delete, it only announces and cleans up what
    // is gone already, whoever asked for that.
    let deletes: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM trim_items WHERE job_id = ?1 AND state = 'pending')",
            params![&job.job_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    if deletes && matches!(job.source.as_str(), "operator" | "policy") {
        let qualifies = match job.actor_account_id.as_deref() {
            Some(actor) => operator_qualifies(transaction, &job.org_id, &job.channel_id, actor)?,
            None => false,
        };
        if !qualifies {
            fail_trim_job(
                transaction,
                job,
                "operator_revoked",
                "retiring",
                &json!({"live_rows": null, "reason": "operator_revoked"}),
                now_text,
            )?;
            return Ok(TrimStepAction::Failed);
        }
    }
    if job.source == "policy" {
        // Whoever ended the policy, or replaced it by another one, wanted no
        // more deletions by this one. The job still ends in order, so what it
        // already removed is announced.
        transaction
            .execute(
                "UPDATE trim_items SET state = 'skipped', reason = 'policy_ended'
                 WHERE job_id = ?1 AND state = 'pending' AND NOT EXISTS(
                     SELECT 1 FROM trim_jobs j
                     JOIN retention_policies p ON p.channel_id = j.channel_id
                     WHERE j.job_id = ?1 AND p.enabled = 1 AND p.revoked_at IS NULL
                       AND p.expires_at > ?2
                       AND p.granted_at <= j.created_at
                       -- Nor does it go on with what a longer age now protects.
                       AND unixepoch(j.cutoff)
                           <= unixepoch(j.created_at) - p.min_age_seconds)",
                params![&job.job_id, now_text],
            )
            .map_err(|_| AuthError::Internal)?;
    }
    let checkpoint = trim_checkpoint(&job.checkpoint_json);
    let cursor = checkpoint
        .get("last_thread_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let pending: Vec<(String, i64)> = {
        let mut statement = transaction
            .prepare(RETIRE_BATCH_SQL)
            .map_err(|_| AuthError::Internal)?;
        let rows = statement
            .query_map(
                params![&job.job_id, cursor, TRIM_BATCH_THREADS as i64],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
            )
            .map_err(|_| AuthError::Internal)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|_| AuthError::Internal)?
    };
    if pending.is_empty() {
        update_trim_job(
            transaction,
            &job.job_id,
            "reclaiming",
            &json!({"phase": "reclaiming"}),
            now_text,
        )?;
        return Ok(TrimStepAction::Continue);
    }
    // The writer has nothing else to do meanwhile, so read only this batch. One
    // thread never decides about another.
    let threads: Vec<String> = pending.iter().map(|(thread, _)| thread.clone()).collect();
    let (retention_input, _counts) = load_input(
        transaction,
        &job.channel_id,
        &job.cutoff,
        job.high_water_seq,
        now_text,
        legal_hold,
        Some(&threads),
    )?;
    let result = retention::evaluate(&retention_input);
    let eligible: BTreeSet<&str> = result.eligible_threads.iter().map(String::as_str).collect();
    let mut retired = checkpoint
        .get("retired")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let mut skipped = checkpoint
        .get("skipped")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let mut last_thread_id = checkpoint
        .get("last_thread_id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    for (thread_id, _size) in &pending {
        if eligible.contains(thread_id.as_str()) {
            retired += retire_thread(transaction, job, thread_id, now_text)?;
            transaction
                .execute(
                    "UPDATE trim_items SET state = 'retired', reason = NULL
                     WHERE job_id = ?1 AND thread_id = ?2",
                    params![&job.job_id, thread_id],
                )
                .map_err(|_| AuthError::Internal)?;
        } else {
            let reason = thread_reason(&retention_input, thread_id).unwrap_or("recent_activity");
            skipped += 1;
            transaction
                .execute(
                    "UPDATE trim_items SET state = 'skipped', reason = ?3
                     WHERE job_id = ?1 AND thread_id = ?2",
                    params![&job.job_id, thread_id, reason],
                )
                .map_err(|_| AuthError::Internal)?;
        }
        last_thread_id = Some(thread_id.clone());
    }
    let has_more = pending.len() == TRIM_BATCH_THREADS && {
        let next_cursor = last_thread_id.as_deref().unwrap_or("");
        transaction
            .query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM trim_items
                     WHERE job_id = ?1 AND thread_id > ?2 AND state = 'pending'
                 )",
                params![&job.job_id, next_cursor],
                |row| row.get::<_, bool>(0),
            )
            .map_err(|_| AuthError::Internal)?
    };
    let (next_phase, phase) = if has_more {
        ("retiring", "retiring")
    } else {
        ("reclaiming", "reclaiming")
    };
    update_trim_job(
        transaction,
        &job.job_id,
        next_phase,
        &json!({
            "phase": phase,
            "retired": retired,
            "skipped": skipped,
            "last_thread_id": last_thread_id,
        }),
        now_text,
    )?;
    Ok(TrimStepAction::Continue)
}

const RETIRE_BATCH_SQL: &str = "SELECT thread_id, size_bytes FROM trim_items
     WHERE job_id = ?1 AND thread_id > ?2 AND state = 'pending'
     ORDER BY thread_id LIMIT ?3";

const RECLAIMABLE_BLOBS_SQL: &str = "SELECT b.blob_id, b.size_bytes
     FROM uploads u INDEXED BY uploads_retired_pending
     JOIN blobs b ON b.channel_id = u.channel_id AND b.blob_id = u.blob_id
     JOIN message_retirements r ON r.channel_id = u.channel_id
                               AND r.message_id = u.message_id
     WHERE u.channel_id = ?1
       AND u.state = 'complete'
       AND u.retired_at IS NOT NULL
       AND u.blob_id IS NOT NULL
       AND NOT EXISTS (
           SELECT 1 FROM message_attachments a
           WHERE a.channel_id = b.channel_id AND a.blob_id = b.blob_id
       )
     ORDER BY u.upload_id LIMIT ?2";

const HAS_RECLAIMABLE_BLOBS_SQL: &str = "SELECT EXISTS(
         SELECT 1
         FROM uploads u INDEXED BY uploads_retired_pending
         JOIN blobs b ON b.channel_id = u.channel_id AND b.blob_id = u.blob_id
         JOIN message_retirements r ON r.channel_id = u.channel_id
                                   AND r.message_id = u.message_id
         WHERE u.channel_id = ?1
           AND u.state = 'complete'
           AND u.retired_at IS NOT NULL
           AND u.blob_id IS NOT NULL
           AND NOT EXISTS (
               SELECT 1 FROM message_attachments a
               WHERE a.channel_id = b.channel_id AND a.blob_id = b.blob_id
           )
     )";

/// The blobs a `reclaiming` job may hand to the file pool: one row per unique
/// blob that belongs to a retired message through its completed upload and has
/// no committed attachment reference any more. Driving from
/// `uploads_retired_pending(channel_id, upload_id)` in `u.upload_id` order
/// avoids full-channel scans and TEMP B-TREE sorts (ARCH40-001 / ARCH43-003).
fn reclaimable_blobs(
    transaction: &Transaction<'_>,
    channel_id: &str,
    limit: usize,
) -> Result<Vec<(String, i64)>, AuthError> {
    let mut statement = transaction
        .prepare(RECLAIMABLE_BLOBS_SQL)
        .map_err(|_| AuthError::Internal)?;
    let rows = statement
        .query_map(params![channel_id, limit as i64], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })
        .map_err(|_| AuthError::Internal)?;
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for row in rows {
        let (blob_id, size_bytes) = row.map_err(|_| AuthError::Internal)?;
        if seen.insert(blob_id.clone()) {
            out.push((blob_id, size_bytes));
        }
    }
    Ok(out)
}

/// Fast existence probe for `trim_files_done` without ORDER BY or DISTINCT
/// (ARCH43-003).
fn has_reclaimable_blobs(
    transaction: &Transaction<'_>,
    channel_id: &str,
) -> Result<bool, AuthError> {
    transaction
        .query_row(HAS_RECLAIMABLE_BLOBS_SQL, params![channel_id], |row| {
            row.get(0)
        })
        .map_err(|_| AuthError::Internal)
}

fn reclaim_batch(
    transaction: &Transaction<'_>,
    job: &TrimJobRow,
    now_text: &str,
) -> Result<TrimStepAction, AuthError> {
    let blobs = reclaimable_blobs(transaction, &job.channel_id, TRIM_BATCH_BLOBS)?;
    if blobs.is_empty() {
        update_trim_job(
            transaction,
            &job.job_id,
            "verifying",
            &json!({"phase": "verifying"}),
            now_text,
        )?;
        return Ok(TrimStepAction::ScanFiles {
            channel_id: job.channel_id.clone(),
        });
    }
    // The rows are deleted only after the worker reports the files gone. If the
    // process stops between this commit and the file removal, the next run
    // re-selects the same immutable `blobs` rows and retries, so retired bytes
    // can never be left without a row pointing at them.
    update_trim_job(
        transaction,
        &job.job_id,
        "reclaiming",
        &json!({"phase": "reclaiming"}),
        now_text,
    )?;
    Ok(TrimStepAction::DeleteFiles {
        channel_id: job.channel_id.clone(),
        blobs,
    })
}

fn trim_live_rows(transaction: &Transaction<'_>, job: &TrimJobRow) -> Result<i64, AuthError> {
    let messages: i64 = transaction
        .query_row(
            "SELECT COUNT(*) FROM messages m
             JOIN trim_items i ON i.job_id = ?1 AND i.thread_id = m.thread_id
             WHERE m.channel_id = ?2 AND i.state = 'retired'",
            params![&job.job_id, &job.channel_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    let attachments: i64 = transaction
        .query_row(
            "SELECT COUNT(*) FROM message_attachments a
             JOIN message_retirements r ON r.channel_id = a.channel_id
                                       AND r.message_id = a.message_id
             WHERE r.job_id = ?1",
            params![&job.job_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    let blobs: i64 = transaction
        .query_row(
            "SELECT COUNT(*) FROM (
                 SELECT DISTINCT u.blob_id
                 FROM uploads u INDEXED BY uploads_retired_pending
                 JOIN blobs b ON b.channel_id = u.channel_id AND b.blob_id = u.blob_id
                 JOIN message_retirements r ON r.channel_id = u.channel_id
                                           AND r.message_id = u.message_id
                 WHERE u.channel_id = ?1
                   AND u.state = 'complete'
                   AND u.retired_at IS NOT NULL
                   AND u.blob_id IS NOT NULL
             )",
            params![&job.channel_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    Ok(messages + attachments + blobs)
}

fn verify_trim(
    transaction: &Transaction<'_>,
    job: &TrimJobRow,
    now_text: &str,
) -> Result<TrimStepAction, AuthError> {
    let checkpoint = trim_checkpoint(&job.checkpoint_json);
    let Some(observed) = checkpoint.get("observed").filter(|value| value.is_object()) else {
        // The residual scan has not run yet; a restart repeats it rather than
        // claiming an unobserved zero.
        return Ok(TrimStepAction::ScanFiles {
            channel_id: job.channel_id.clone(),
        });
    };
    let live_rows = trim_live_rows(transaction, job)?;
    let retired_threads: i64 = transaction
        .query_row(
            "SELECT COUNT(*) FROM trim_items WHERE job_id = ?1 AND state = 'retired'",
            params![&job.job_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    let retired_messages: i64 = transaction
        .query_row(
            "SELECT COUNT(*) FROM message_retirements WHERE job_id = ?1",
            params![&job.job_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    let sqlite_free_pages: i64 = transaction
        .pragma_query_value(None, "freelist_count", |row| row.get(0))
        .map_err(|_| AuthError::Internal)?;
    let bytes: i64 = transaction
        .query_row(
            "SELECT COALESCE(SUM(size_bytes), 0) FROM trim_items
             WHERE job_id = ?1 AND state = 'retired'",
            params![&job.job_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    let files_removed = checkpoint
        .get("files_removed")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let bytes_reclaimed = checkpoint
        .get("bytes_reclaimed")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let report = json!({
        "retired_threads": retired_threads,
        "retired_messages": retired_messages,
        "live_rows": live_rows,
        "files_removed": files_removed,
        "bytes_reclaimed": bytes_reclaimed,
        "bytes_retired": bytes,
        "sqlite_free_pages": sqlite_free_pages,
        "wal_bytes": observed.get("wal_bytes").cloned().unwrap_or(json!(0)),
        "held_backups": observed.get("held_backups").cloned().unwrap_or(json!(0)),
        "held_backup_latest": observed.get("held_backup_latest").cloned().unwrap_or(Value::Null),
        "files_remaining": observed.get("files_remaining").cloned().unwrap_or(json!(0)),
        "bytes_remaining": observed.get("bytes_remaining").cloned().unwrap_or(json!(0)),
        "sweep_checkpoint": observed.get("sweep_checkpoint").cloned().unwrap_or(Value::Null),
        "offline_copies": "unknown",
        "backups": "unknown",
        "snapshots": "unknown",
    });
    let report_text = report.to_string();
    if report_text.len() > 8192 {
        return Err(AuthError::Internal);
    }
    if live_rows != 0 {
        fail_trim_job(
            transaction,
            job,
            "verification_failed",
            "retiring",
            &report,
            now_text,
        )?;
        return Ok(TrimStepAction::Failed);
    }
    // Completion: one revision bump, one content-free event, one audit row.
    let revision = announce_retirements(
        transaction,
        job,
        &TrimCommitted {
            threads: retired_threads,
            messages: retired_messages,
            bytes: bytes_reclaimed,
        },
        now_text,
    )?;
    write_retention_audit(
        transaction,
        &job.channel_id,
        job.actor_account_id.as_deref().unwrap_or_default(),
        "trim_complete",
        &json!({
            "job_id": job.job_id,
            "retention_revision": revision,
            "threads": retired_threads,
            "messages": retired_messages,
            "bytes": bytes_reclaimed,
            "live_rows": 0,
        }),
        now_text,
    )?;
    // A policy-started job reports its last outcome on the policy row (F-048).
    record_policy_job_outcome(transaction, job, "completed", &report_text, None, now_text)?;
    transaction
        .execute(
            "UPDATE trim_jobs
             SET phase = 'completed', outcome = 'completed', error_class = NULL,
                 report_json = ?2, completed_at = ?3, updated_at = ?3,
                 checkpoint_json = ?4
             WHERE job_id = ?1",
            params![
                &job.job_id,
                report_text,
                now_text,
                json!({"phase": "completed"}).to_string()
            ],
        )
        .map_err(|_| AuthError::Internal)?;
    Ok(TrimStepAction::Completed)
}

/// Advance one trim job by one short writer transaction. File deletion and the
/// residual scan always run on a blocking task, never inside the writer.
pub fn trim_step(
    connection: &mut Connection,
    job_id: &str,
    now: SystemTime,
    legal_hold: bool,
    hints: Option<&StreamHub>,
) -> Result<TrimStepAction, AuthError> {
    let now_text = rfc3339_utc(now);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    let job = load_trim_job(&transaction, job_id)?;
    let channel_id = job.channel_id.clone();
    if job.phase == "failed" && job.error_class.as_deref() == Some("restore_superseded") {
        return Ok(TrimStepAction::Failed);
    }
    if !matches!(job.phase.as_str(), "completed" | "cancelled")
        && channel_is_purging_or_missing(&transaction, &channel_id)?
    {
        cancel_for_purge(&transaction, job_id, &now_text)?;
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Ok(TrimStepAction::Completed);
    }
    let action = match job.phase.as_str() {
        "completed" | "cancelled" => TrimStepAction::Completed,
        "failed" => {
            // A restore-superseded job is terminal: the restore record already
            // applied the retirement and the worker must resume nothing for it.
            if job.error_class.as_deref() == Some("restore_superseded") {
                return Ok(TrimStepAction::Failed);
            }
            // While it was failed, another job may have started on the channel.
            // It owns the next revision, so this one waits for a later wake.
            let busy: bool = transaction
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM trim_jobs
                     WHERE channel_id = ?1 AND phase NOT IN ('completed', 'failed', 'cancelled'))",
                    params![&channel_id],
                    |row| row.get(0),
                )
                .map_err(|_| AuthError::Internal)?;
            if busy {
                return Ok(TrimStepAction::Failed);
            }
            // Another job may also have finished. Computers that applied its
            // revision never ask for it again, so take the next one instead.
            let revision = retention_revision(&transaction, &channel_id)?;
            let same_generation: bool = transaction
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM trim_jobs j
                     JOIN channels c ON c.channel_id = j.channel_id AND c.generation = j.generation
                     WHERE j.job_id = ?1)",
                    params![job_id],
                    |row| row.get(0),
                )
                .map_err(|_| AuthError::Internal)?;
            if !same_generation {
                // The channel was archived and restored since the approval. What
                // was already removed is still announced, but nothing more goes.
                transaction
                    .execute(
                        "UPDATE trim_items SET state = 'skipped', reason = 'generation_changed'
                         WHERE job_id = ?1 AND state = 'pending'",
                        params![job_id],
                    )
                    .map_err(|_| AuthError::Internal)?;
            }
            let next = trim_checkpoint_phase(&job.checkpoint_json)
                .filter(|phase| TRIM_RESUME_PHASES.contains(&phase.as_str()))
                .unwrap_or_else(|| "retiring".to_owned());
            transaction
                .execute(
                    "UPDATE trim_jobs
                     SET phase = ?2, outcome = NULL, error_class = NULL,
                         completed_at = NULL, report_json = '{}', updated_at = ?3,
                         retention_revision = ?4
                     WHERE job_id = ?1",
                    params![job_id, next, now_text, revision],
                )
                .map_err(|_| AuthError::Internal)?;
            TrimStepAction::Continue
        }
        "requested" => {
            update_trim_job(
                &transaction,
                job_id,
                "retiring",
                &json!({"phase": "retiring", "retired": 0, "skipped": 0}),
                &now_text,
            )?;
            TrimStepAction::Continue
        }
        "retiring" => retire_batch(&transaction, &job, &now_text, legal_hold)?,
        "reclaiming" => reclaim_batch(&transaction, &job, &now_text)?,
        "verifying" => verify_trim(&transaction, &job, &now_text)?,
        _ => return Err(AuthError::Internal),
    };
    transaction.commit().map_err(|_| AuthError::Internal)?;
    // A trim that ended appended one `history_retired` event; wake every client
    // once so it fetches the content-free marker (F-046).
    if matches!(action, TrimStepAction::Completed | TrimStepAction::Failed) {
        wake_channel(connection, hints, &channel_id);
    }
    Ok(action)
}

/// Record the file deletion counts of one reclamation batch.
pub fn trim_files_done(
    connection: &mut Connection,
    job_id: &str,
    report: &TrimFileReport,
    now: SystemTime,
) -> Result<(), AuthError> {
    let now_text = rfc3339_utc(now);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    let job = load_trim_job(&transaction, job_id)?;
    if channel_is_purging_or_missing(&transaction, &job.channel_id)? {
        cancel_for_purge(&transaction, job_id, &now_text)?;
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Ok(());
    }
    if job.phase == "reclaiming" {
        // A file that is gone (removed now or already absent) no longer needs
        // its row. Expire the owning upload before deleting the blob, exactly
        // as the 014 comment requires.
        for blob_id in &report.handled {
            transaction
                .execute(
                    "UPDATE uploads SET state = 'expired', blob_id = NULL,
                         name = 'deleted', sha256 = printf('%064d', 0)
                     WHERE channel_id = ?1 AND blob_id = ?2",
                    params![&job.channel_id, blob_id],
                )
                .map_err(|_| AuthError::Internal)?;
            transaction
                .execute(
                    "DELETE FROM blobs WHERE channel_id = ?1 AND blob_id = ?2",
                    params![&job.channel_id, blob_id],
                )
                .map_err(|_| AuthError::Internal)?;
        }
        // An unexpired maintenance lease defers the file to the F-030 sweep
        // (S5-R6). Expire the owning upload so this job stops claiming it, but
        // keep the `blobs` row so the sweep can still find and reclaim the
        // file. The sweep deletes files, never rows, so no bytes are orphaned.
        for blob_id in &report.deferred {
            transaction
                .execute(
                    "UPDATE uploads SET state = 'expired', blob_id = NULL,
                         name = 'deleted', sha256 = printf('%064d', 0)
                     WHERE channel_id = ?1 AND blob_id = ?2",
                    params![&job.channel_id, blob_id],
                )
                .map_err(|_| AuthError::Internal)?;
        }
        let checkpoint = trim_checkpoint(&job.checkpoint_json);
        let files = checkpoint
            .get("files_removed")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            + report.removed;
        let bytes = checkpoint
            .get("bytes_reclaimed")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            + report.bytes;
        let removed = checkpoint
            .get("blobs_removed")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            + report.handled.len() as i64;
        // Stay `reclaiming` while a failed or newly appeared batch remains; a
        // deferred lease and a completed batch both leave no candidate because
        // the owning uploads no longer name the blob. Only one probe row is
        // needed to decide the next phase (ARCH40-001).
        let next = if has_reclaimable_blobs(&transaction, &job.channel_id)? {
            "reclaiming"
        } else {
            "verifying"
        };
        update_trim_job(
            &transaction,
            job_id,
            next,
            &json!({
                "phase": next,
                "files_removed": files,
                "bytes_reclaimed": bytes,
                "blobs_removed": removed,
            }),
            &now_text,
        )?;
    }
    transaction.commit().map_err(|_| AuthError::Internal)?;
    Ok(())
}

/// Record the post-reclamation observation and keep the job in `verifying`.
pub fn trim_scan_done(
    connection: &mut Connection,
    job_id: &str,
    report: &TrimScanReport,
    now: SystemTime,
) -> Result<(), AuthError> {
    let now_text = rfc3339_utc(now);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    let job = load_trim_job(&transaction, job_id)?;
    if channel_is_purging_or_missing(&transaction, &job.channel_id)? {
        cancel_for_purge(&transaction, job_id, &now_text)?;
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Ok(());
    }
    if job.phase == "verifying" {
        update_trim_job(
            &transaction,
            job_id,
            "verifying",
            &json!({"phase": "verifying", "observed": report}),
            &now_text,
        )?;
    }
    transaction.commit().map_err(|_| AuthError::Internal)?;
    Ok(())
}

/// Record a content-free failure. A terminal job is left untouched, so a late
/// failure cannot rewrite a completed or cancelled record.
pub fn trim_fail(
    connection: &mut Connection,
    job_id: &str,
    error_class: &str,
    report: &Value,
    now: SystemTime,
    hints: Option<&StreamHub>,
) -> Result<(), AuthError> {
    let now_text = rfc3339_utc(now);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    let job = load_trim_job(&transaction, job_id)?;
    if matches!(job.phase.as_str(), "completed" | "failed" | "cancelled") {
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Ok(());
    }
    if channel_is_purging_or_missing(&transaction, &job.channel_id)? {
        cancel_for_purge(&transaction, job_id, &now_text)?;
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Ok(());
    }
    let resume_phase = trim_checkpoint_phase(&job.checkpoint_json)
        .filter(|phase| TRIM_RESUME_PHASES.contains(&phase.as_str()))
        .unwrap_or_else(|| job.phase.clone());
    fail_trim_job(
        &transaction,
        &job,
        error_class,
        &resume_phase,
        report,
        &now_text,
    )?;
    transaction.commit().map_err(|_| AuthError::Internal)?;
    wake_channel(connection, hints, &job.channel_id);
    Ok(())
}

/// One bounded control-plane read for a trim job, with the same shape as a
/// purge job and `kind:"trim"`.
pub fn trim_job_status(
    connection: &Connection,
    context: &AuthContext,
    job_id: &str,
) -> Result<Value, AuthError> {
    if !is_uuid(job_id) {
        return Err(AuthError::NotFound);
    }
    let row: Option<TrimJobStatusTuple> = connection
        .query_row(
            "SELECT job_id, channel_id, org_id, actor_account_id, source, generation,
                    retention_revision, cutoff, high_water_seq, phase, checkpoint_json,
                    counts_json, report_json, completed_at, outcome, error_class,
                    created_at, updated_at
             FROM trim_jobs WHERE job_id = ?1",
            params![job_id],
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
                    row.get(12)?,
                    row.get(13)?,
                    row.get(14)?,
                    row.get(15)?,
                    row.get(16)?,
                    row.get(17)?,
                ))
            },
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let Some((
        job_id,
        channel_id,
        org_id,
        actor_account_id,
        source,
        generation,
        retention_revision,
        cutoff,
        high_water_seq,
        phase,
        checkpoint_json,
        counts_json,
        report_json,
        completed_at,
        outcome,
        error_class,
        created_at,
        updated_at,
    )) = row
    else {
        return Err(AuthError::NotFound);
    };
    if org_id != context.org.org_id {
        return Err(AuthError::NotFound);
    }
    let recorded_operator = actor_account_id.as_deref() == Some(context.account_id.as_str())
        && crate::server::purge::active_org_member(connection, &org_id, &context.account_id)?;
    let channel_exists: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM channels WHERE channel_id = ?1)",
            params![&channel_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    let allowed = if channel_exists {
        if crate::server::membership::is_org_admin(connection, context)? || recorded_operator {
            true
        } else {
            let channel = resolve_channel_any(connection, &context.org.org_id, &channel_id)?
                .ok_or(AuthError::NotFound)?;
            let membership = crate::server::membership::channel_membership(
                connection,
                &channel.channel_id,
                &context.account_id,
            )?;
            matches!(
                membership,
                Some(ref membership)
                    if membership.state == "active"
                        && membership.role == crate::server::membership::ChannelRole::Admin
            )
        }
    } else {
        crate::server::membership::is_org_admin(connection, context)? || recorded_operator
    };
    if !allowed {
        return Err(AuthError::NotFound);
    }
    let committed = {
        let transaction = connection
            .unchecked_transaction()
            .map_err(|_| AuthError::Internal)?;
        let committed = trim_committed(&transaction, &job_id)?;
        transaction.commit().map_err(|_| AuthError::Internal)?;
        committed
    };
    Ok(json!({
        "job_id": job_id,
        "kind": "trim",
        "channel_id": channel_id,
        "source": source,
        "generation": generation,
        "retention_revision": retention_revision,
        "cutoff": cutoff,
        "high_water_seq": high_water_seq,
        "phase": phase,
        "checkpoint": trim_checkpoint(&checkpoint_json),
        "counts": trim_checkpoint(&counts_json),
        "committed": {
            "threads": committed.threads,
            "messages": committed.messages,
            "bytes": committed.bytes,
        },
        "report": trim_checkpoint(&report_json),
        "created_at": created_at,
        "updated_at": updated_at,
        "completed_at": completed_at,
        "outcome": outcome,
        "error_class": error_class,
    }))
}

/// Pending trim jobs on a read connection, including resumable `failed` jobs.
/// Only IDs leave the database.
fn pending_trim_jobs_on(
    connection: &Connection,
    include_failed: bool,
) -> Result<Vec<String>, AuthError> {
    let mut statement = connection
        .prepare(
            "SELECT job_id FROM trim_jobs
             WHERE phase NOT IN ('completed', 'cancelled')
               AND NOT (phase = 'failed' AND error_class = 'restore_superseded')
               AND (?1 OR phase <> 'failed')
             ORDER BY created_at, job_id",
        )
        .map_err(|_| AuthError::Internal)?;
    let rows = statement
        .query_map(params![include_failed], |row| row.get::<_, String>(0))
        .map_err(|_| AuthError::Internal)?;
    rows.map(|row| row.map_err(|_| AuthError::Internal))
        .collect()
}

#[cfg(test)]
fn pending_trim_jobs(database: &Path, include_failed: bool) -> Result<Vec<String>, AuthError> {
    let connection = crate::server::db::open_reader(database).map_err(|_| AuthError::Internal)?;
    pending_trim_jobs_on(&connection, include_failed)
}

fn trim_job_channel_on(connection: &Connection, job_id: &str) -> Result<Option<String>, AuthError> {
    connection
        .query_row(
            "SELECT channel_id FROM trim_jobs WHERE job_id = ?1",
            params![job_id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)
}

/// Observe the residual state for a failure report on a blocking task. No file
/// work happens inside a writer transaction (S5-R3).
async fn observe_trim_failure(
    state: &crate::server::AppState,
    database: &Path,
    data_dir: &Path,
    channel_id: &str,
) -> Value {
    let now_seconds = crate::server::sessions::epoch_seconds(state.clock().now());
    let directory = data_dir.to_path_buf();
    let database_path = database.to_path_buf();
    let channel = channel_id.to_owned();
    let observed = tokio::task::spawn_blocking(move || {
        // Null when the files could not be seen: unknown is not zero.
        let (bytes_remaining, files_remaining) =
            crate::server::purge::remaining_channel_files(&directory, &channel).unzip();
        let (held_backups, held_backup_latest) =
            crate::server::purge::lease_state(&directory, now_seconds);
        let wal = crate::server::purge::wal_bytes(&database_path);
        (
            bytes_remaining,
            files_remaining,
            held_backups,
            held_backup_latest,
            wal,
        )
    })
    .await
    .unwrap_or((None, None, 0, None, 0));
    let (bytes_remaining, files_remaining, held_backups, held_backup_latest, wal) = observed;
    json!({
        "live_rows": null,
        "files_remaining": files_remaining,
        "bytes_remaining": bytes_remaining,
        "held_backups": held_backups,
        "held_backup_latest": held_backup_latest,
        "wal_bytes": wal,
        "snapshots": "unknown",
        "backups": "unknown",
        "offline_copies": "unknown",
    })
}

async fn list_pending(
    state: &crate::server::AppState,
    database: &Path,
    include_failed: bool,
) -> Result<Vec<String>, AuthError> {
    if let Some(runtime) = state.auth() {
        return runtime
            .read(move |connection| pending_trim_jobs_on(connection, include_failed))
            .await;
    }
    let database = database.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let connection =
            crate::server::db::open_reader(&database).map_err(|_| AuthError::Internal)?;
        pending_trim_jobs_on(&connection, include_failed)
    })
    .await
    .map_err(|_| AuthError::Internal)?
}

async fn record_trim_failure(
    state: &crate::server::AppState,
    writer: &crate::server::db::WriterClient,
    database: &Path,
    data_dir: &Path,
    job_id: &str,
    error_class: &str,
) {
    let found = if let Some(runtime) = state.auth() {
        let id = job_id.to_owned();
        runtime
            .read(move |connection| trim_job_channel_on(connection, &id))
            .await
            .ok()
            .flatten()
    } else {
        let (path, id) = (database.to_path_buf(), job_id.to_owned());
        tokio::task::spawn_blocking(move || {
            let connection = crate::server::db::open_reader(&path).ok()?;
            trim_job_channel_on(&connection, &id).ok().flatten()
        })
        .await
        .ok()
        .flatten()
    };
    let Some(channel_id) = found else {
        tracing::warn!(job_id = %job_id, code = error_class, "trim job failure was not recorded");
        return;
    };
    let report = observe_trim_failure(state, database, data_dir, &channel_id).await;
    let recorded = match writer.try_trim_fail(job_id.to_owned(), error_class.to_owned(), report) {
        Ok(receiver) => matches!(receiver.await, Ok(Ok(()))),
        Err(_) => false,
    };
    if !recorded {
        tracing::warn!(job_id = %job_id, code = error_class, "trim job failure was not recorded");
    }
}

/// Delete the listed blob files for one channel on a blocking task. An
/// unexpired maintenance lease defers every file to the F-030 sweep and reports
/// the residual honestly; the `blobs` row stays so the sweep can reclaim it.
/// Only paths derived from IDs are touched.
fn delete_trim_files(
    data_dir: &Path,
    channel_id: &str,
    blobs: &[(String, i64)],
    leases: i64,
) -> TrimFileReport {
    let mut report = TrimFileReport::default();
    if leases > 0 {
        report.deferred = blobs.iter().map(|(blob_id, _)| blob_id.clone()).collect();
        return report;
    }
    let directory = crate::server::uploads::blob_dir(data_dir, channel_id);
    for (blob_id, size) in blobs {
        let path = directory.join(blob_id);
        match std::fs::symlink_metadata(&path) {
            // A failed removal leaves the row and is retried on the next run;
            // the blob row is not deleted before its file.
            Ok(metadata) if metadata.is_file() => {
                if std::fs::remove_file(&path).is_ok() {
                    report.removed += 1;
                    report.bytes += (*size).max(0);
                    report.handled.push(blob_id.clone());
                }
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                report.handled.push(blob_id.clone());
            }
            Err(_) => {}
        }
    }
    report
}

async fn run_trim_job(
    state: &crate::server::AppState,
    database: &Path,
    data_dir: &Path,
    job_id: &str,
) {
    let Some(runtime) = state.auth() else {
        return;
    };
    let writer = runtime.writer.clone();
    loop {
        let receiver = match writer.try_trim_step(job_id.to_owned()) {
            Ok(receiver) => receiver,
            Err(_) => return,
        };
        let action = match receiver.await {
            Ok(Ok(action)) => action,
            Ok(Err(error)) => {
                tracing::warn!(job_id = %job_id, code = error.code(), "trim job step failed");
                record_trim_failure(state, &writer, database, data_dir, job_id, "step_failed")
                    .await;
                return;
            }
            Err(_) => return,
        };
        match action {
            TrimStepAction::Continue => {}
            TrimStepAction::DeleteFiles { channel_id, blobs } => {
                let now = state.clock().now();
                let now_seconds = crate::server::sessions::epoch_seconds(now);
                let directory = data_dir.to_path_buf();
                let (leases, _latest) = tokio::task::spawn_blocking(move || {
                    crate::server::purge::lease_state(&directory, now_seconds)
                })
                .await
                .unwrap_or(crate::server::purge::LEASES_UNKNOWN);
                let directory = data_dir.to_path_buf();
                let channel = channel_id.clone();
                let report = tokio::task::spawn_blocking(move || {
                    delete_trim_files(&directory, &channel, &blobs, leases)
                })
                .await
                .unwrap_or_default();
                let progressed =
                    report.removed > 0 || !report.handled.is_empty() || !report.deferred.is_empty();
                if let Ok(receiver) = writer.try_trim_files_done(job_id.to_owned(), report)
                    && !matches!(receiver.await, Ok(Ok(())))
                {
                    return;
                }
                if !progressed {
                    // Every selected file could not be removed. Record a
                    // content-free failure so the job resumes from `reclaiming`
                    // on the next wake instead of spinning in this loop.
                    record_trim_failure(
                        state,
                        &writer,
                        database,
                        data_dir,
                        job_id,
                        "file_delete_failed",
                    )
                    .await;
                    return;
                }
            }
            TrimStepAction::ScanFiles { channel_id } => {
                let now = state.clock().now();
                let now_seconds = crate::server::sessions::epoch_seconds(now);
                let directory = data_dir.to_path_buf();
                let database_path = database.to_path_buf();
                let channel = channel_id.clone();
                let observed = tokio::task::spawn_blocking(move || {
                    let (bytes_remaining, files_remaining) =
                        crate::server::purge::remaining_channel_files(&directory, &channel)
                            .ok_or(AuthError::Internal)?;
                    let (held_backups, held_backup_latest) =
                        crate::server::purge::lease_state(&directory, now_seconds);
                    Ok::<_, AuthError>(TrimScanReport {
                        held_backups,
                        held_backup_latest,
                        files_remaining,
                        bytes_remaining,
                        wal_bytes: crate::server::purge::wal_bytes(&database_path),
                        sweep_checkpoint: crate::server::purge::sweep_checkpoint(&directory),
                    })
                })
                .await;
                let report = match observed {
                    Ok(Ok(report)) => report,
                    _ => {
                        record_trim_failure(
                            state,
                            &writer,
                            database,
                            data_dir,
                            job_id,
                            "rescan_failed",
                        )
                        .await;
                        return;
                    }
                };
                if let Ok(receiver) = writer.try_trim_scan_done(job_id.to_owned(), report)
                    && !matches!(receiver.await, Ok(Ok(())))
                {
                    return;
                }
            }
            TrimStepAction::Completed | TrimStepAction::Failed => return,
        }
    }
}

/// The trim worker. It wakes after a committed request and at startup, lists
/// every non-completed job on a read connection and runs each to its next
/// terminal state. A failed job is retried once per wake from its checkpoint.
pub async fn worker(
    state: crate::server::AppState,
    database: std::path::PathBuf,
    data_dir: std::path::PathBuf,
) {
    loop {
        state.trim_notify().notified().await;
        crate::server::purge::settle_jobs(
            "trim",
            |include_failed| list_pending(&state, &database, include_failed),
            |job_id| {
                let (state, database, data_dir) = (&state, &database, &data_dir);
                async move { run_trim_job(state, database, data_dir, &job_id).await }
            },
        )
        .await;
    }
}

/// The bound on one retirement feed page (F-047): 100 records or 512 KiB of
/// serialized records, whichever comes first. A revision group larger than one
/// page is split by the secondary `(retention_revision, message_id)` cursor, so
/// a trim job that retires a large backlog never produces an oversized response
/// or an unbounded in-memory group.
pub const MAX_RETIREMENT_RECORDS: usize = 100;
pub const MAX_RETIREMENT_PAGE_BYTES: usize = 512 * 1024;

/// One member-only retirement feed page (F-047). It returns IDs and timestamps
/// only, ordered by `(retention_revision, message_id)`, and never content.
/// `after_message_id` continues inside a revision group; `next_after_message_id`
/// is `null` at a group boundary and `complete_through_revision` is the highest
/// revision every record of which has been returned up to and including this
/// page. A non-member, another organisation or an unknown channel is the
/// uniform 404.
pub fn retirements_feed(
    connection: &rusqlite::Connection,
    context: &AuthContext,
    channel_id: &str,
    after_revision: i64,
    after_message_id: Option<&str>,
) -> Result<Value, AuthError> {
    if !is_uuid(channel_id) || after_revision < 0 {
        return Err(if !is_uuid(channel_id) {
            AuthError::NotFound
        } else {
            AuthError::InvalidRequest
        });
    }
    if let Some(message_id) = after_message_id
        && !is_uuid(message_id)
    {
        return Err(AuthError::InvalidRequest);
    }
    let transaction = connection
        .unchecked_transaction()
        .map_err(|_| AuthError::Internal)?;
    crate::server::membership::resolve_channel(&transaction, &context.org.org_id, channel_id)?
        .ok_or(AuthError::NotFound)?;
    crate::server::membership::require_channel_member_read(&transaction, context, channel_id)?;
    let retention_revision: i64 = transaction
        .query_row(
            "SELECT COALESCE(
                 (SELECT revision FROM channel_retention WHERE channel_id = ?1), 0)",
            rusqlite::params![channel_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    // Fetch one row past the page budget so the first record not returned tells
    // us whether the page ended mid-group. This bounds the server's memory to
    // one page plus a single look-ahead row. A request without a secondary
    // cursor keeps today's `revision > N` meaning.
    let mut rows: Vec<(String, String, String, i64)> = Vec::new();
    {
        let limit = (MAX_RETIREMENT_RECORDS + 1) as i64;
        let read_row = |row: &rusqlite::Row<'_>| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
            ))
        };
        if let Some(after_message_id) = after_message_id {
            let mut statement = transaction
                .prepare(RETIREMENTS_FEED_AFTER_MESSAGE_SQL)
                .map_err(|_| AuthError::Internal)?;
            let mapped = statement
                .query_map(
                    rusqlite::params![channel_id, after_revision, after_message_id, limit],
                    read_row,
                )
                .map_err(|_| AuthError::Internal)?;
            for row in mapped {
                rows.push(row.map_err(|_| AuthError::Internal)?);
            }
        } else {
            let mut statement = transaction
                .prepare(RETIREMENTS_FEED_SQL)
                .map_err(|_| AuthError::Internal)?;
            let mapped = statement
                .query_map(
                    rusqlite::params![channel_id, after_revision, limit],
                    read_row,
                )
                .map_err(|_| AuthError::Internal)?;
            for row in mapped {
                rows.push(row.map_err(|_| AuthError::Internal)?);
            }
        }
    }
    let mut records: Vec<Value> = Vec::new();
    let mut serialized = 0usize;
    let mut last_revision = after_revision;
    let mut last_message_id: Option<String> = None;
    for (message_id, thread_id, retired_at, revision) in &rows {
        if records.len() >= MAX_RETIREMENT_RECORDS {
            break;
        }
        let record = serde_json::json!({
            "message_id": message_id,
            "thread_id": thread_id,
            "retired_at": retired_at,
        });
        let record_len = record.to_string().len();
        // Keep the serialised records inside the page budget. One UUID record is
        // far below it, so a page always carries at least one record.
        if !records.is_empty() && serialized + record_len > MAX_RETIREMENT_PAGE_BYTES {
            break;
        }
        serialized += record_len;
        last_revision = *revision;
        last_message_id = Some(message_id.clone());
        records.push(record);
    }
    // The first record not returned decides the next cursor: a shared revision
    // means the page stopped mid-group; a different revision is a boundary.
    let (has_more, next_after_message_id, complete_through_revision) = match rows.get(records.len())
    {
        Some((_, _, _, revision)) => {
            if *revision == last_revision {
                (
                    true,
                    last_message_id.clone(),
                    last_revision.saturating_sub(1),
                )
            } else {
                (true, None, last_revision)
            }
        }
        None => (false, None, last_revision.max(retention_revision)),
    };
    // A running trim files its records under the revision it will publish when
    // it ends. Until then more can follow, so that revision is not complete.
    let complete_through_revision = complete_through_revision.min(retention_revision);
    transaction.commit().map_err(|_| AuthError::Internal)?;
    Ok(json!({
        "channel_id": channel_id,
        "retention_revision": retention_revision,
        "records": records,
        "next_after_revision": last_revision,
        "next_after_message_id": next_after_message_id,
        "complete_through_revision": complete_through_revision,
        "has_more": has_more,
    }))
}

// ---------------------------------------------------------------------------
// F-048, retention controls and automation
// ---------------------------------------------------------------------------

/// A standing server policy defaults to a ninety-day minimum age.
pub const POLICY_DEFAULT_MIN_AGE_SECONDS: i64 = 7_776_000;
/// A standing server policy defaults to a hundred threads per run.
pub const POLICY_DEFAULT_MAX_BATCH_THREADS: i64 = 100;
/// A standing server policy defaults to 512 MiB per run.
pub const POLICY_DEFAULT_MAX_BATCH_BYTES: i64 = 536_870_912;
/// A standing server policy defaults to a weekly interval.
pub const POLICY_DEFAULT_INTERVAL_SECONDS: i64 = 604_800;
/// A grant defaults to a thirty-day expiry.
pub const POLICY_DEFAULT_EXPIRES_IN_SECONDS: i64 = 2_592_000;
/// The scheduler runs at start and then hourly.
pub const POLICY_SCHEDULER_INTERVAL_SECONDS: u64 = 3_600;
/// A policy minimum age must be a whole number of days, so the phrase is stable.
pub const POLICY_MIN_MIN_AGE_SECONDS: i64 = 86_400;
/// The interval and expiry bounds keep the phrase and due comparison sane.
pub const POLICY_MIN_INTERVAL_SECONDS: i64 = 3_600;
pub const POLICY_MAX_INTERVAL_SECONDS: i64 = 31_536_000;
pub const POLICY_MAX_EXPIRES_IN_SECONDS: i64 = 31_536_000;
/// One policy change is bounded like every other operator phrase.
pub const POLICY_MAX_CONFIRM_LEN: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyInput {
    pub channel_id: String,
    pub operation_id: String,
    pub action: String,
    pub min_age_seconds: Option<i64>,
    pub max_batch_threads: Option<i64>,
    pub max_batch_bytes: Option<i64>,
    pub interval_seconds: Option<i64>,
    pub expires_in_seconds: Option<i64>,
    pub confirm: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyOutcome {
    pub channel_id: String,
    pub action: String,
    pub enabled: bool,
    pub min_age_seconds: i64,
    pub max_batch_threads: i64,
    pub max_batch_bytes: i64,
    pub interval_seconds: i64,
    pub granted_at: String,
    pub expires_at: String,
    pub revoked_at: Option<String>,
    pub next_due_at: String,
    pub replayed: bool,
}

/// One scheduler decision. A skipped policy is not an error: the channel may be
/// archived, another job may be running, or the slot is not due.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyRunOutcome {
    Skipped,
    Created {
        job_id: String,
        threads: i64,
        messages: i64,
        bytes: i64,
    },
}

struct PolicyRow {
    org_id: String,
    enabled: i64,
    min_age_seconds: i64,
    max_batch_threads: i64,
    max_batch_bytes: i64,
    interval_seconds: i64,
    granted_by_account_id: String,
    granted_at: String,
    expires_at: String,
    revoked_at: Option<String>,
    revoked_by_account_id: Option<String>,
    last_run_at: Option<String>,
    next_due_at: String,
    last_job_id: Option<String>,
    last_outcome: Option<String>,
    pause_reason: Option<String>,
    last_report_json: String,
    updated_at: String,
}

type PolicyTuple = (
    String,
    i64,
    i64,
    i64,
    i64,
    i64,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
    String,
);

fn load_policy(
    transaction: &Transaction<'_>,
    channel_id: &str,
) -> Result<Option<PolicyRow>, AuthError> {
    let row: Option<PolicyTuple> = transaction
        .query_row(
            "SELECT org_id, enabled, min_age_seconds, max_batch_threads,
                    max_batch_bytes, interval_seconds, granted_by_account_id,
                    granted_at, expires_at, revoked_at, revoked_by_account_id,
                    last_run_at, next_due_at, last_job_id, last_outcome,
                    pause_reason, last_report_json, updated_at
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
                    row.get(12)?,
                    row.get(13)?,
                    row.get(14)?,
                    row.get(15)?,
                    row.get(16)?,
                    row.get(17)?,
                ))
            },
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let Some((
        org_id,
        enabled,
        min_age_seconds,
        max_batch_threads,
        max_batch_bytes,
        interval_seconds,
        granted_by_account_id,
        granted_at,
        expires_at,
        revoked_at,
        revoked_by_account_id,
        last_run_at,
        next_due_at,
        last_job_id,
        last_outcome,
        pause_reason,
        last_report_json,
        updated_at,
    )) = row
    else {
        return Ok(None);
    };
    Ok(Some(PolicyRow {
        org_id,
        enabled,
        min_age_seconds,
        max_batch_threads,
        max_batch_bytes,
        interval_seconds,
        granted_by_account_id,
        granted_at,
        expires_at,
        revoked_at,
        revoked_by_account_id,
        last_run_at,
        next_due_at,
        last_job_id,
        last_outcome,
        pause_reason,
        last_report_json,
        updated_at,
    }))
}

fn policy_days(min_age_seconds: i64) -> Option<i64> {
    if min_age_seconds >= POLICY_MIN_MIN_AGE_SECONDS && min_age_seconds % 86_400 == 0 {
        Some(min_age_seconds / 86_400)
    } else {
        None
    }
}

/// The exact phrase an administrator types. It names the immutable ID (S8-R3).
pub fn policy_phrase(
    channel_name: &str,
    channel_id: &str,
    min_age_seconds: i64,
    action: &str,
) -> Option<String> {
    let id8 = channel_id.get(..8)?;
    if action == "revoke" {
        return Some(format!("POLICY {channel_name} {id8} REVOKE"));
    }
    let days = policy_days(min_age_seconds)?;
    Some(format!("POLICY {channel_name} {id8} {days}"))
}

fn validate_policy(input: &PolicyInput) -> Result<(), AuthError> {
    if !is_uuid(&input.channel_id) || !is_uuid(&input.operation_id) {
        return Err(AuthError::InvalidPayload);
    }
    if !matches!(input.action.as_str(), "grant" | "update" | "revoke") {
        return Err(AuthError::InvalidPayload);
    }
    if input.confirm.is_empty() || input.confirm.len() > POLICY_MAX_CONFIRM_LEN {
        return Err(AuthError::ConfirmationRequired);
    }
    if input.action != "revoke" {
        if let Some(min_age) = input.min_age_seconds
            && (min_age < POLICY_MIN_MIN_AGE_SECONDS
                || min_age % 86_400 != 0
                || min_age > retention::MAX_OLDER_THAN_SECONDS as i64)
        {
            return Err(AuthError::InvalidPayload);
        }
        if let Some(threads) = input.max_batch_threads
            && !(1..=10_000).contains(&threads)
        {
            return Err(AuthError::InvalidPayload);
        }
        if let Some(bytes) = input.max_batch_bytes
            && !(1..=1_000_000_000_000).contains(&bytes)
        {
            return Err(AuthError::InvalidPayload);
        }
        if let Some(interval) = input.interval_seconds
            && !(POLICY_MIN_INTERVAL_SECONDS..=POLICY_MAX_INTERVAL_SECONDS).contains(&interval)
        {
            return Err(AuthError::InvalidPayload);
        }
        if let Some(expires) = input.expires_in_seconds
            && !(POLICY_MIN_INTERVAL_SECONDS..=POLICY_MAX_EXPIRES_IN_SECONDS).contains(&expires)
        {
            return Err(AuthError::InvalidPayload);
        }
    }
    Ok(())
}

fn policy_digest(input: &PolicyInput) -> String {
    coordination_digest(&[
        &input.channel_id,
        &input.operation_id,
        &input.action,
        &input.min_age_seconds.unwrap_or_default().to_string(),
        &input.max_batch_threads.unwrap_or_default().to_string(),
        &input.max_batch_bytes.unwrap_or_default().to_string(),
        &input.interval_seconds.unwrap_or_default().to_string(),
        &input.expires_in_seconds.unwrap_or_default().to_string(),
        &input.confirm,
    ])
}

fn policy_outcome_from_row(row: &PolicyRow, action: &str, replayed: bool) -> PolicyOutcome {
    PolicyOutcome {
        channel_id: String::new(),
        action: action.to_owned(),
        enabled: row.enabled == 1 && row.revoked_at.is_none(),
        min_age_seconds: row.min_age_seconds,
        max_batch_threads: row.max_batch_threads,
        max_batch_bytes: row.max_batch_bytes,
        interval_seconds: row.interval_seconds,
        granted_at: row.granted_at.clone(),
        expires_at: row.expires_at.clone(),
        revoked_at: row.revoked_at.clone(),
        next_due_at: row.next_due_at.clone(),
        replayed,
    }
}

/// Insert a fresh grant or update the existing row in place (F-048). The
/// conflict branch keeps the grantor, grant time, expiry unless replaced, last
/// run, last job, last outcome and last content-free report; it clears only
/// revocation and the pause reason. A running policy job therefore still
/// records its terminal outcome, and the History screen keeps the last report.
fn upsert_policy(
    transaction: &Transaction<'_>,
    channel_id: &str,
    org_id: &str,
    account_id: &str,
    values: (i64, i64, i64, i64, i64, &str, &str, &str, &str),
) -> Result<(), AuthError> {
    let (
        min_age_seconds,
        max_batch_threads,
        max_batch_bytes,
        interval_seconds,
        enabled,
        granted_at,
        expires_at,
        next_due_at,
        updated_at,
    ) = values;
    transaction
        .execute(
            "INSERT INTO retention_policies
             (channel_id, org_id, enabled, min_age_seconds, max_batch_threads,
              max_batch_bytes, interval_seconds, granted_by_account_id, granted_at,
              expires_at, revoked_at, revoked_by_account_id, last_run_at,
              next_due_at, last_job_id, last_outcome, pause_reason,
              last_report_json, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, NULL, NULL,
                     NULL, ?11, NULL, NULL, NULL, '{}', ?12)
             ON CONFLICT(channel_id) DO UPDATE SET
                 org_id = excluded.org_id,
                 enabled = excluded.enabled,
                 min_age_seconds = excluded.min_age_seconds,
                 max_batch_threads = excluded.max_batch_threads,
                 max_batch_bytes = excluded.max_batch_bytes,
                 interval_seconds = excluded.interval_seconds,
                 granted_by_account_id = excluded.granted_by_account_id,
                 granted_at = excluded.granted_at,
                 expires_at = excluded.expires_at,
                 revoked_at = NULL,
                 revoked_by_account_id = NULL,
                 next_due_at = excluded.next_due_at,
                 pause_reason = NULL,
                 updated_at = excluded.updated_at",
            params![
                channel_id,
                org_id,
                enabled,
                min_age_seconds,
                max_batch_threads,
                max_batch_bytes,
                interval_seconds,
                account_id,
                granted_at,
                expires_at,
                next_due_at,
                updated_at
            ],
        )
        .map_err(|_| AuthError::Internal)?;
    Ok(())
}

/// Grant, update or revoke one standing server policy in one immediate
/// transaction (F-048, S8-R4). A human channel or organisation administrator
/// with a fresh sign-in must type the exact immutable-ID phrase; one audit row
/// and one account-keyed receipt are written with the policy row.
pub fn policy_change(
    connection: &mut Connection,
    context: &AuthContext,
    input: &PolicyInput,
    now: SystemTime,
    settings: &LifecycleConfig,
) -> Result<PolicyOutcome, AuthError> {
    validate_policy(input)?;
    let now_text = rfc3339_utc(now);
    let expected_digest = policy_digest(input);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    let org: Option<String> = transaction
        .query_row(
            "SELECT org_id FROM channels WHERE channel_id = ?1",
            params![&input.channel_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    if org.as_deref() != Some(context.org.org_id.as_str()) {
        return Err(AuthError::NotFound);
    }
    if let Some(result_json) = stored_receipt(
        &transaction,
        &input.channel_id,
        &context.account_id,
        &input.operation_id,
        &expected_digest,
        &["retention_policy"],
    )? {
        let mut outcome: PolicyOutcome =
            serde_json::from_str(&result_json).map_err(|_| AuthError::Internal)?;
        outcome.replayed = true;
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Ok(outcome);
    }
    require_active_member(&transaction, context)?;
    require_human_member(&transaction, context)?;
    let channel = resolve_channel_any(&transaction, &context.org.org_id, &input.channel_id)?
        .ok_or(AuthError::NotFound)?;
    require_channel_admin(&transaction, context, &channel.channel_id)?;
    let phase = load_phase(&transaction, &channel.channel_id, channel.state)?;
    if phase.phase != "open" {
        return Err(AuthError::ChannelNotOpen);
    }
    if settings.legal_hold && input.action != "revoke" {
        return Err(AuthError::RetentionBlocked {
            reason: "legal_hold",
        });
    }
    let existing = load_policy(&transaction, &channel.channel_id)?;
    let (mut row, audit_action) = match input.action.as_str() {
        "grant" => {
            let min_age = input
                .min_age_seconds
                .unwrap_or(POLICY_DEFAULT_MIN_AGE_SECONDS);
            let threads = input
                .max_batch_threads
                .unwrap_or(POLICY_DEFAULT_MAX_BATCH_THREADS);
            let bytes = input
                .max_batch_bytes
                .unwrap_or(POLICY_DEFAULT_MAX_BATCH_BYTES);
            let interval = input
                .interval_seconds
                .unwrap_or(POLICY_DEFAULT_INTERVAL_SECONDS);
            let expires_in = input
                .expires_in_seconds
                .unwrap_or(POLICY_DEFAULT_EXPIRES_IN_SECONDS);
            let phrase = policy_phrase(&channel.name, &channel.channel_id, min_age, "grant")
                .ok_or(AuthError::InvalidPayload)?;
            if input.confirm != phrase {
                return Err(AuthError::ConfirmationRequired);
            }
            let expires_at = rfc3339_utc(now + Duration::from_secs(expires_in.max(1) as u64));
            let next_due_at = rfc3339_utc(now + Duration::from_secs(interval.max(1) as u64));
            upsert_policy(
                &transaction,
                &channel.channel_id,
                &context.org.org_id,
                &context.account_id,
                (
                    min_age,
                    threads,
                    bytes,
                    interval,
                    1,
                    &now_text,
                    &expires_at,
                    &next_due_at,
                    &now_text,
                ),
            )?;
            let row = load_policy(&transaction, &channel.channel_id)?.ok_or(AuthError::Internal)?;
            (row, "policy_grant")
        }
        "update" => {
            let Some(existing) = existing.as_ref().filter(|row| {
                row.enabled == 1 && row.revoked_at.is_none() && row.org_id == context.org.org_id
            }) else {
                return Err(AuthError::RetentionBlocked { reason: "policy" });
            };
            // An update keeps the grantor (S8-R4), so an update cannot resume a
            // policy whose grantor has lost administrator rights. Refuse it and
            // name the reason, so the administrator issues a new grant instead.
            if !operator_qualifies(
                &transaction,
                &existing.org_id,
                &channel.channel_id,
                &existing.granted_by_account_id,
            )? {
                return Err(AuthError::RetentionBlocked {
                    reason: "operator_revoked",
                });
            }
            let min_age = input.min_age_seconds.unwrap_or(existing.min_age_seconds);
            let threads = input
                .max_batch_threads
                .unwrap_or(existing.max_batch_threads);
            let bytes = input.max_batch_bytes.unwrap_or(existing.max_batch_bytes);
            let interval = input.interval_seconds.unwrap_or(existing.interval_seconds);
            let phrase = policy_phrase(&channel.name, &channel.channel_id, min_age, "update")
                .ok_or(AuthError::InvalidPayload)?;
            if input.confirm != phrase {
                return Err(AuthError::ConfirmationRequired);
            }
            let expires_at = match input.expires_in_seconds {
                Some(seconds) => rfc3339_utc(now + Duration::from_secs(seconds.max(1) as u64)),
                None => existing.expires_at.clone(),
            };
            let next_due_at = rfc3339_utc(now + Duration::from_secs(interval.max(1) as u64));
            upsert_policy(
                &transaction,
                &channel.channel_id,
                &context.org.org_id,
                &existing.granted_by_account_id,
                (
                    min_age,
                    threads,
                    bytes,
                    interval,
                    1,
                    &existing.granted_at,
                    &expires_at,
                    &next_due_at,
                    &now_text,
                ),
            )?;
            let row = load_policy(&transaction, &channel.channel_id)?.ok_or(AuthError::Internal)?;
            (row, "policy_update")
        }
        _ => {
            let Some(_existing) = existing.as_ref().filter(|row| {
                row.enabled == 1 && row.revoked_at.is_none() && row.org_id == context.org.org_id
            }) else {
                return Err(AuthError::RetentionBlocked { reason: "policy" });
            };
            let phrase = policy_phrase(&channel.name, &channel.channel_id, 0, "revoke")
                .ok_or(AuthError::Internal)?;
            if input.confirm != phrase {
                return Err(AuthError::ConfirmationRequired);
            }
            transaction
                .execute(
                    "UPDATE retention_policies
                     SET enabled = 0, revoked_at = ?2, revoked_by_account_id = ?3,
                         pause_reason = NULL, updated_at = ?2
                     WHERE channel_id = ?1",
                    params![&channel.channel_id, &now_text, &context.account_id],
                )
                .map_err(|_| AuthError::Internal)?;
            let row = load_policy(&transaction, &channel.channel_id)?.ok_or(AuthError::Internal)?;
            (row, "policy_revoke")
        }
    };
    // Revoking a standing policy stops deletions, so it needs no approval.
    // The approval covers the exact result shown to the person: an update names
    // the policy it changes, and a new end date is the one that was displayed.
    if audit_action != "policy_revoke" {
        let changes = existing
            .as_ref()
            .filter(|_| input.action == "update")
            .map(|row| {
                format!(
                    "{} {} {}",
                    row.granted_by_account_id, row.granted_at, row.expires_at
                )
            });
        let approved = approvals::require(
            &transaction,
            context,
            &channel.channel_id,
            "retention_policy",
            None,
            &coordination_digest(&[
                &channel.channel_id,
                &input.action,
                &row.min_age_seconds.to_string(),
                &row.max_batch_threads.to_string(),
                &row.max_batch_bytes.to_string(),
                &row.interval_seconds.to_string(),
                &format!("{:?}", input.expires_in_seconds),
                &format!("{changes:?}"),
                &input.confirm,
            ]),
            json!({
                "channel": channel.name,
                "min_age_seconds": row.min_age_seconds,
                "interval_seconds": row.interval_seconds,
                "max_batch_threads": row.max_batch_threads,
                "max_batch_bytes": row.max_batch_bytes,
                "expires_at": row.expires_at,
            }),
            now,
        )?;
        row.expires_at = approved["expires_at"]
            .as_str()
            .ok_or(AuthError::Internal)?
            .to_owned();
        transaction
            .execute(
                "UPDATE retention_policies SET expires_at = ?2 WHERE channel_id = ?1",
                params![&channel.channel_id, &row.expires_at],
            )
            .map_err(|_| AuthError::Internal)?;
    }
    let detail = json!({
        "action": audit_action,
        "enabled": row.enabled,
        "min_age_seconds": row.min_age_seconds,
        "max_batch_threads": row.max_batch_threads,
        "max_batch_bytes": row.max_batch_bytes,
        "interval_seconds": row.interval_seconds,
        "granted_at": row.granted_at,
        "expires_at": row.expires_at,
        "revoked_at": row.revoked_at,
        "next_due_at": row.next_due_at,
    });
    write_retention_audit(
        &transaction,
        &channel.channel_id,
        &context.account_id,
        audit_action,
        &detail,
        &now_text,
    )?;
    let mut outcome = policy_outcome_from_row(&row, &input.action, false);
    outcome.channel_id = channel.channel_id.clone();
    write_receipt(
        &transaction,
        &channel.channel_id,
        &context.account_id,
        None,
        &input.operation_id,
        &expected_digest,
        "retention_policy",
        &json!({
            "channel_id": channel.channel_id,
            "action": input.action,
            "enabled": outcome.enabled,
            "min_age_seconds": outcome.min_age_seconds,
            "max_batch_threads": outcome.max_batch_threads,
            "max_batch_bytes": outcome.max_batch_bytes,
            "interval_seconds": outcome.interval_seconds,
            "granted_at": outcome.granted_at,
            "expires_at": outcome.expires_at,
            "revoked_at": outcome.revoked_at,
            "next_due_at": outcome.next_due_at,
            "replayed": false,
        }),
        &now_text,
    )?;
    transaction.commit().map_err(|_| AuthError::Internal)?;
    Ok(outcome)
}

fn policy_report(
    row: &PolicyRow,
    enabled: bool,
    estimate: &crate::retention::RetentionResult,
) -> Value {
    json!({
        "scope": "server",
        "enabled": enabled,
        "min_age_seconds": row.min_age_seconds,
        "max_batch_threads": row.max_batch_threads,
        "max_batch_bytes": row.max_batch_bytes,
        "interval_seconds": row.interval_seconds,
        "granted_by_account_id": row.granted_by_account_id,
        "granted_at": row.granted_at,
        "expires_at": row.expires_at,
        "revoked_at": row.revoked_at,
        "revoked_by_account_id": row.revoked_by_account_id,
        "last_run_at": row.last_run_at,
        "next_due_at": row.next_due_at,
        "last_job_id": row.last_job_id,
        "last_outcome": row.last_outcome,
        "pause_reason": row.pause_reason,
        "last_report": trim_checkpoint(&row.last_report_json),
        "estimate": {
            "threads": estimate.counts.threads,
            "messages": estimate.counts.messages,
            "attachments": estimate.counts.attachments,
            "bytes": estimate.counts.bytes,
            "empty": estimate.empty,
        },
    })
}

/// Read the standing policy and an on-demand estimate without minting a ticket
/// (F-048). The estimate is recomputed by F-044's engine at the current cutoff.
pub fn policy_status(
    connection: &Connection,
    context: &AuthContext,
    channel_id: &str,
    now: SystemTime,
    settings: &LifecycleConfig,
) -> Result<Value, AuthError> {
    if !is_uuid(channel_id) {
        return Err(AuthError::NotFound);
    }
    let now_text = rfc3339_utc(now);
    let transaction = connection
        .unchecked_transaction()
        .map_err(|_| AuthError::Internal)?;
    require_active_member(&transaction, context)?;
    require_human_member(&transaction, context)?;
    let channel = resolve_channel_any(&transaction, &context.org.org_id, channel_id)?
        .ok_or(AuthError::NotFound)?;
    require_channel_admin(&transaction, context, &channel.channel_id)?;
    let row = load_policy(&transaction, &channel.channel_id)?;
    let min_age = row
        .as_ref()
        .map(|row| row.min_age_seconds)
        .unwrap_or(POLICY_DEFAULT_MIN_AGE_SECONDS);
    let cutoff = retention::cutoff_from_age(now, min_age.max(0) as u64);
    let (retention_input, _counts) = load_input(
        &transaction,
        &channel.channel_id,
        &cutoff,
        channel.head_seq,
        &now_text,
        settings.legal_hold,
        None,
    )?;
    let estimate = retention::evaluate(&retention_input);
    let mut body = match &row {
        Some(row) => policy_report(row, row.enabled == 1 && row.revoked_at.is_none(), &estimate),
        None => json!({
            "scope": "server",
            "enabled": false,
            "min_age_seconds": POLICY_DEFAULT_MIN_AGE_SECONDS,
            "max_batch_threads": POLICY_DEFAULT_MAX_BATCH_THREADS,
            "max_batch_bytes": POLICY_DEFAULT_MAX_BATCH_BYTES,
            "interval_seconds": POLICY_DEFAULT_INTERVAL_SECONDS,
            "granted_by_account_id": Value::Null,
            "granted_at": Value::Null,
            "expires_at": Value::Null,
            "revoked_at": Value::Null,
            "revoked_by_account_id": Value::Null,
            "last_run_at": Value::Null,
            "next_due_at": Value::Null,
            "last_job_id": Value::Null,
            "last_outcome": Value::Null,
            "pause_reason": Value::Null,
            "last_report": json!({}),
            "estimate": {
                "threads": estimate.counts.threads,
                "messages": estimate.counts.messages,
                "attachments": estimate.counts.attachments,
                "bytes": estimate.counts.bytes,
                "empty": estimate.empty,
            },
        }),
    };
    if let Some(object) = body.as_object_mut() {
        object.insert("channel_id".into(), json!(channel.channel_id));
        object.insert("channel".into(), json!(channel.name));
        object.insert("cutoff".into(), json!(cutoff));
        object.insert("legal_hold".into(), json!(settings.legal_hold));
    }
    transaction.commit().map_err(|_| AuthError::Internal)?;
    Ok(body)
}

/// Record one policy job's terminal outcome on the policy row (F-048). The
/// report is content-free; a failure pauses the policy visibly. False: the
/// policy has a newer grant, which the job says nothing about.
fn record_policy_job_outcome(
    transaction: &Transaction<'_>,
    job: &TrimJobRow,
    outcome: &str,
    report_text: &str,
    pause_reason: Option<&str>,
    now_text: &str,
) -> Result<bool, AuthError> {
    if job.source != "policy" {
        return Ok(false);
    }
    transaction
        .execute(
            "UPDATE retention_policies
             SET last_outcome = ?2, last_report_json = ?3,
                 -- Only an administrator ends a pause, not a job that is through.
                 pause_reason = COALESCE(?4, pause_reason),
                 updated_at = ?5
             WHERE channel_id = ?1 AND last_job_id = ?6
               AND granted_at <= (SELECT created_at FROM trim_jobs WHERE job_id = ?6)",
            params![
                &job.channel_id,
                outcome,
                report_text,
                pause_reason,
                now_text,
                &job.job_id
            ],
        )
        .map(|changed| changed > 0)
        .map_err(|_| AuthError::Internal)
}

fn policy_pause(
    transaction: &Transaction<'_>,
    channel_id: &str,
    account_id: &str,
    reason: &str,
    now_text: &str,
) -> Result<(), AuthError> {
    transaction
        .execute(
            "UPDATE retention_policies
             SET last_outcome = 'paused', pause_reason = ?2, updated_at = ?3
             WHERE channel_id = ?1",
            params![channel_id, reason, now_text],
        )
        .map_err(|_| AuthError::Internal)?;
    write_retention_audit(
        transaction,
        channel_id,
        account_id,
        "policy_pause",
        &json!({"reason": reason}),
        now_text,
    )?;
    Ok(())
}

/// Precompute a due standing policy's candidate evaluation on a WAL reader so
/// the hourly policy tick never runs full-channel scans inside the writer
/// transaction (ARCH40-002).
pub fn prepare_policy_run(
    connection: &Connection,
    channel_id: &str,
    now: SystemTime,
    settings: &LifecycleConfig,
    writer_epoch: Option<u64>,
) -> Result<Option<PreparedPolicyRun>, AuthError> {
    if !is_uuid(channel_id) {
        return Ok(None);
    }
    let now_text = rfc3339_utc(now);
    let transaction = connection
        .unchecked_transaction()
        .map_err(|_| AuthError::Internal)?;
    let Some(policy) = load_policy(&transaction, channel_id)? else {
        return Ok(None);
    };
    if policy.enabled != 1
        || policy.revoked_at.is_some()
        || policy.pause_reason.is_some()
        || policy.next_due_at.as_str() > now_text.as_str()
        || settings.legal_hold
        || policy.expires_at.as_str() <= now_text.as_str()
    {
        return Ok(None);
    }
    let channel: Option<(String, i64, String)> = transaction
        .query_row(
            "SELECT org_id, head_seq, state FROM channels WHERE channel_id = ?1",
            params![channel_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let Some((org_id, head_seq, state)) = channel else {
        return Ok(None);
    };
    let phase = load_phase(
        &transaction,
        channel_id,
        crate::server::membership::ChannelState::parse(&state)
            .unwrap_or(crate::server::membership::ChannelState::Open),
    )?;
    if org_id != policy.org_id || phase.phase != "open" {
        return Ok(None);
    }
    if !operator_qualifies(
        &transaction,
        &policy.org_id,
        channel_id,
        &policy.granted_by_account_id,
    )? {
        return Ok(None);
    }
    let active: Option<String> = transaction
        .query_row(
            "SELECT job_id FROM trim_jobs
             WHERE channel_id = ?1 AND phase NOT IN ('completed', 'failed', 'cancelled')
             ORDER BY created_at LIMIT 1",
            params![channel_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    if active.is_some() {
        return Ok(None);
    }
    let earliest_expiry = earliest_open_expiry(&transaction, channel_id, &now_text)?;
    let stamp = if writer_epoch.is_none() {
        let Some(stamp) = ChannelStamp::load(&transaction, channel_id, &now_text)? else {
            return Ok(None);
        };
        Some(stamp)
    } else {
        None
    };
    let cutoff = retention::cutoff_from_age(now, policy.min_age_seconds.max(1) as u64);
    let (retention_input, _counts) = load_input(
        &transaction,
        channel_id,
        &cutoff,
        head_seq,
        &now_text,
        settings.legal_hold,
        None,
    )?;
    let result = retention::evaluate(&retention_input);
    let sizes = thread_sizes(&retention_input);
    transaction.commit().map_err(|_| AuthError::Internal)?;
    Ok(Some(PreparedPolicyRun {
        writer_epoch,
        earliest_expiry,
        stamp,
        cutoff,
        head_seq,
        result,
        sizes,
    }))
}

/// One scheduler decision in one immediate transaction (F-048). A due policy
/// re-checks its grantor (S8-R4), pauses on volume, expiry or an unavailable
/// channel, and otherwise creates one system-issued trim job bound to the
/// current retention revision. A missed slot runs once, never once per slot.
#[cfg(test)]
pub fn policy_run(
    connection: &mut Connection,
    channel_id: &str,
    now: SystemTime,
    settings: &LifecycleConfig,
    hints: Option<&StreamHub>,
) -> Result<PolicyRunOutcome, AuthError> {
    policy_run_with_prepared(connection, channel_id, now, settings, hints, None, None)
}

/// Commit a standing policy run inside a short immediate transaction, reusing
/// `prepared` from a WAL reader whenever the writer epoch or lossless channel
/// stamp still matches (ARCH40-002, 4SS41-001, 3SM41-001, ARCH41-001).
pub fn policy_run_with_prepared(
    connection: &mut Connection,
    channel_id: &str,
    now: SystemTime,
    settings: &LifecycleConfig,
    hints: Option<&StreamHub>,
    prepared: Option<PreparedPolicyRun>,
    writer_guard: Option<WriterEpochGuard<'_>>,
) -> Result<PolicyRunOutcome, AuthError> {
    if !is_uuid(channel_id) {
        return Ok(PolicyRunOutcome::Skipped);
    }
    let now_text = rfc3339_utc(now);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    let Some(policy) = load_policy(&transaction, channel_id)? else {
        return Ok(PolicyRunOutcome::Skipped);
    };
    if policy.enabled != 1
        || policy.revoked_at.is_some()
        || policy.pause_reason.is_some()
        || policy.next_due_at.as_str() > now_text.as_str()
    {
        return Ok(PolicyRunOutcome::Skipped);
    }
    let channel: Option<(String, String, i64, i64, String)> = transaction
        .query_row(
            "SELECT org_id, name, head_seq, generation, state
             FROM channels WHERE channel_id = ?1",
            params![channel_id],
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
        .map_err(|_| AuthError::Internal)?;
    let Some((org_id, _channel_name, head_seq, generation, state)) = channel else {
        return Ok(PolicyRunOutcome::Skipped);
    };
    if org_id != policy.org_id {
        return Ok(PolicyRunOutcome::Skipped);
    }
    let phase = load_phase(
        &transaction,
        channel_id,
        crate::server::membership::ChannelState::parse(&state)
            .unwrap_or(crate::server::membership::ChannelState::Open),
    )?;
    let next_due_at = rfc3339_utc(now + Duration::from_secs(policy.interval_seconds.max(1) as u64));
    if phase.phase != "open" {
        // An archived or purging channel is never trimmed. Advance the slot so
        // the scheduler does not retry it every hour.
        transaction
            .execute(
                "UPDATE retention_policies SET next_due_at = ?2, updated_at = ?3
                 WHERE channel_id = ?1",
                params![channel_id, &next_due_at, &now_text],
            )
            .map_err(|_| AuthError::Internal)?;
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Ok(PolicyRunOutcome::Skipped);
    }
    if settings.legal_hold {
        policy_pause(
            &transaction,
            channel_id,
            &policy.granted_by_account_id,
            "legal_hold",
            &now_text,
        )?;
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Ok(PolicyRunOutcome::Skipped);
    }
    if !operator_qualifies(
        &transaction,
        &policy.org_id,
        channel_id,
        &policy.granted_by_account_id,
    )? {
        policy_pause(
            &transaction,
            channel_id,
            &policy.granted_by_account_id,
            "operator_revoked",
            &now_text,
        )?;
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Ok(PolicyRunOutcome::Skipped);
    }
    if policy.expires_at.as_str() <= now_text.as_str() {
        policy_pause(
            &transaction,
            channel_id,
            &policy.granted_by_account_id,
            "grant_expired",
            &now_text,
        )?;
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Ok(PolicyRunOutcome::Skipped);
    }
    let active: Option<String> = transaction
        .query_row(
            "SELECT job_id FROM trim_jobs
             WHERE channel_id = ?1 AND phase NOT IN ('completed', 'failed', 'cancelled')
             ORDER BY created_at LIMIT 1",
            params![channel_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    if active.is_some() {
        // Leave the slot due; the next tick tries again after the job settles.
        return Ok(PolicyRunOutcome::Skipped);
    }
    let cutoff = retention::cutoff_from_age(now, policy.min_age_seconds.max(1) as u64);
    let matched = match prepared {
        Some(prepared) if prepared.cutoff == cutoff && prepared.head_seq == head_seq => {
            if prepared_matches(
                &transaction,
                channel_id,
                &now_text,
                prepared.writer_epoch,
                writer_guard,
                prepared.earliest_expiry.as_deref(),
                prepared.stamp.as_ref(),
            )? {
                Some(prepared)
            } else {
                None
            }
        }
        _ => None,
    };
    let (result, sizes) = match matched {
        Some(prepared) => (prepared.result, prepared.sizes),
        None => {
            let (retention_input, _counts) = load_input(
                &transaction,
                channel_id,
                &cutoff,
                head_seq,
                &now_text,
                settings.legal_hold,
                None,
            )?;
            let result = retention::evaluate(&retention_input);
            let sizes = thread_sizes(&retention_input);
            (result, sizes)
        }
    };
    if result.counts.threads > policy.max_batch_threads
        || result.counts.bytes > policy.max_batch_bytes as u64
    {
        policy_pause(
            &transaction,
            channel_id,
            &policy.granted_by_account_id,
            "volume_exceeded",
            &now_text,
        )?;
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Ok(PolicyRunOutcome::Skipped);
    }
    let coordinator_requests = super::coordinator_conversation::retire_completed(
        &transaction,
        channel_id,
        &cutoff,
        &now_text,
        policy
            .max_batch_threads
            .saturating_sub(result.counts.threads),
        (policy.max_batch_bytes as u64).saturating_sub(result.counts.bytes),
    )?;

    let revision = retention_revision(&transaction, channel_id)?;
    let report_text = counts_json(&result);
    if result.empty {
        transaction
            .execute(
                "UPDATE retention_policies
                 SET last_run_at = ?2, next_due_at = ?3, last_job_id = NULL,
                     last_outcome = 'completed', pause_reason = NULL,
                     last_report_json = ?4, updated_at = ?2
                 WHERE channel_id = ?1",
                params![channel_id, &now_text, &next_due_at, &report_text],
            )
            .map_err(|_| AuthError::Internal)?;
        write_retention_audit(
            &transaction,
            channel_id,
            &policy.granted_by_account_id,
            "policy_run",
            &json!({
                "job_id": Value::Null,
                "threads": 0,
                "messages": 0,
                "attachments": 0,
                "bytes": 0,
                "cutoff": cutoff,
                "retention_revision": revision,
                "coordinator_requests": coordinator_requests,
            }),
            &now_text,
        )?;
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Ok(PolicyRunOutcome::Created {
            job_id: String::new(),
            threads: 0,
            messages: 0,
            bytes: 0,
        });
    }
    let preview_id = Uuid::new_v4().to_string();
    transaction
        .execute(
            "INSERT INTO retention_previews
             (preview_id, channel_id, actor_account_id, scope, cutoff, high_water_seq,
              generation, retention_revision, eligible_digest, counts_json,
              reclaimable_bytes, created_at, expires_at, consumed_at)
             VALUES (?1, ?2, ?3, 'server', ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?11)",
            params![
                &preview_id,
                channel_id,
                &policy.granted_by_account_id,
                &cutoff,
                head_seq,
                generation,
                revision,
                &result.digest,
                &report_text,
                result.counts.bytes as i64,
                &now_text,
                rfc3339_utc(now + Duration::from_secs(SERVER_PREVIEW_TTL_SECONDS)),
            ],
        )
        .map_err(|_| AuthError::Internal)?;
    let job_id = Uuid::new_v4().to_string();
    transaction
        .execute(
            "INSERT INTO trim_jobs
             (job_id, channel_id, org_id, source, actor_account_id, generation,
              retention_revision, cutoff, high_water_seq, eligible_digest, phase,
              checkpoint_json, counts_json, report_json, created_at, updated_at,
              completed_at, outcome, error_class)
             VALUES (?1, ?2, ?3, 'policy', ?4, ?5, ?6, ?7, ?8, ?9, 'requested',
                     ?10, ?11, ?11, ?12, ?12, NULL, NULL, NULL)",
            params![
                &job_id,
                channel_id,
                &policy.org_id,
                &policy.granted_by_account_id,
                generation,
                revision,
                &cutoff,
                head_seq,
                &result.digest,
                json!({"phase": "requested"}).to_string(),
                &report_text,
                &now_text,
            ],
        )
        .map_err(|_| AuthError::Internal)?;
    for thread_id in &result.eligible_threads {
        transaction
            .execute(
                "INSERT INTO trim_items (job_id, thread_id, size_bytes, state, reason)
                 VALUES (?1, ?2, ?3, 'pending', NULL)",
                params![
                    &job_id,
                    thread_id,
                    sizes.get(thread_id).copied().unwrap_or(0)
                ],
            )
            .map_err(|_| AuthError::Internal)?;
    }
    transaction
        .execute(
            "UPDATE retention_policies
             SET last_run_at = ?2, next_due_at = ?3, last_job_id = ?4,
                 last_outcome = NULL, pause_reason = NULL,
                 last_report_json = ?5, updated_at = ?2
             WHERE channel_id = ?1",
            params![channel_id, &now_text, &next_due_at, &job_id, &report_text],
        )
        .map_err(|_| AuthError::Internal)?;
    write_retention_audit(
        &transaction,
        channel_id,
        &policy.granted_by_account_id,
        "policy_run",
        &json!({
            "job_id": job_id,
            "preview_id": preview_id,
            "threads": result.counts.threads,
            "messages": result.counts.messages,
            "attachments": result.counts.attachments,
            "bytes": result.counts.bytes,
            "cutoff": cutoff,
            "high_water_seq": head_seq,
            "retention_revision": revision,
                "coordinator_requests": coordinator_requests,
        }),
        &now_text,
    )?;
    transaction.commit().map_err(|_| AuthError::Internal)?;
    if let Some(hints) = hints {
        hints.publish_hint(&policy.org_id, channel_id, 0, generation);
    }
    Ok(PolicyRunOutcome::Created {
        job_id,
        threads: result.counts.threads,
        messages: result.counts.messages,
        bytes: result.counts.bytes.min(i64::MAX as u64) as i64,
    })
}

/// Run the hourly policy tick. Every due, enabled, unpaused policy is evaluated
/// through the writer; a created job wakes the trim worker.
pub async fn policy_tick(state: &crate::server::AppState, database: &Path) {
    let Some(runtime) = state.auth() else {
        return;
    };
    let now_text = rfc3339_utc(state.clock().now());
    let _ = database;
    let due: Vec<String> = match runtime
        .read(move |connection| -> Result<Vec<String>, AuthError> {
            let mut statement = connection
                .prepare(
                    "SELECT channel_id FROM retention_policies
                     WHERE enabled = 1 AND revoked_at IS NULL
                       AND pause_reason IS NULL AND next_due_at <= ?1
                     ORDER BY next_due_at, channel_id LIMIT 50",
                )
                .map_err(|_| AuthError::Internal)?;
            let rows = statement
                .query_map(params![now_text], |row| row.get::<_, String>(0))
                .map_err(|_| AuthError::Internal)?;
            rows.map(|row| row.map_err(|_| AuthError::Internal))
                .collect()
        })
        .await
    {
        Ok(due) => due,
        Err(_) => {
            tracing::warn!("retention policy tick could not read due policies");
            return;
        }
    };
    for channel_id in due {
        let now = state.clock().now();
        let writer_epoch = runtime.writer.write_epoch();
        let lifecycle = runtime.lifecycle.clone();
        let channel_for_read = channel_id.clone();
        let prepared = runtime
            .read(move |connection| {
                prepare_policy_run(
                    connection,
                    &channel_for_read,
                    now,
                    &lifecycle,
                    Some(writer_epoch),
                )
            })
            .await
            .ok()
            .flatten();
        let receiver = match runtime.writer.try_policy_run(channel_id.clone(), prepared) {
            Ok(receiver) => receiver,
            Err(_) => {
                tracing::warn!("retention policy tick could not queue a run");
                return;
            }
        };
        match receiver.await {
            Ok(Ok(PolicyRunOutcome::Created {
                job_id, threads, ..
            })) => {
                if !job_id.is_empty() {
                    tracing::info!(
                        job_id = %job_id,
                        threads = threads,
                        "retention policy run created a trim job"
                    );
                    state.trim_notify().notify_one();
                }
            }
            Ok(Ok(PolicyRunOutcome::Skipped)) => {}
            Ok(Err(error)) => {
                tracing::warn!(code = error.code(), "retention policy run failed");
            }
            Err(_) => {
                tracing::warn!("retention policy tick writer stopped");
                return;
            }
        }
    }
}

/// The policy scheduler. It runs at start and then hourly.
pub async fn policy_scheduler(state: crate::server::AppState, database: std::path::PathBuf) {
    loop {
        policy_tick(&state, &database).await;
        tokio::time::sleep(Duration::from_secs(POLICY_SCHEDULER_INTERVAL_SECONDS)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::config::LifecycleConfig;
    use crate::server::context::{OrgContext, OrgKind, OrgRole};
    use crate::server::test_support::{fixture_channel, migrated_connection, temp_database};
    use rusqlite::params;

    const ACCOUNT: &str = "00000000-0000-4000-8000-0000000000a1";
    const DEVICE: &str = "00000000-0000-4000-8000-0000000000d1";
    const GRANT: &str = "00000000-0000-4000-8000-000000000091";
    const AGENT: &str = "00000000-0000-4000-8000-0000000000c1";

    /// A synthetic administrator with a fresh sign-in and an open channel.
    fn fixture() -> (Connection, String, String, AuthContext, SystemTime) {
        let connection = migrated_connection();
        let channel_id = fixture_channel(&connection);
        let org_id: String = connection
            .query_row(
                "SELECT org_id FROM channels WHERE channel_id = ?1",
                params![channel_id],
                |row| row.get(0),
            )
            .expect("org");
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let now_text = rfc3339_utc(now);
        let authenticated = rfc3339_utc(now - Duration::from_secs(60));
        connection
            .execute_batch(&format!(
                "INSERT INTO accounts (account_id, issuer, subject, username, created_at, updated_at)
                 VALUES ('{ACCOUNT}', 'https://id.example.test', 'subject-admin', 'alex', '{now_text}', '{now_text}');
                 INSERT INTO devices
                 (device_id, account_id, hostname_label, platform, created_at, updated_at, last_seen_at)
                 VALUES ('{DEVICE}', '{ACCOUNT}', 'host', 'linux', '{now_text}', '{now_text}', '{now_text}');
                 INSERT INTO refresh_credentials
                 (grant_id, device_id, account_id, org_id, refresh_hash, issued_at, expires_at, authenticated_at)
                 VALUES ('{GRANT}', '{DEVICE}', '{ACCOUNT}', '{org_id}', zeroblob(32),
                         '{now_text}', '{now_text}', '{authenticated}');
                 INSERT INTO org_memberships (org_id, account_id, role, kind, state, created_at, updated_at)
                 VALUES ('{org_id}', '{ACCOUNT}', 'admin', 'human', 'active', '{now_text}', '{now_text}');
                 INSERT INTO channel_agents (agent_id, channel_id, account_id, state, created_at)
                 VALUES ('{AGENT}', '{channel_id}', '{ACCOUNT}', 'active', '{now_text}');
                 INSERT INTO channel_memberships
                 (channel_id, agent_id, account_id, device_id, role, visible_from_seq, state, joined_at)
                 VALUES ('{channel_id}', '{AGENT}', '{ACCOUNT}', '{DEVICE}', 'admin', 1, 'active', '{now_text}');"
            ))
            .expect("fixture rows");
        let context = AuthContext {
            account_id: ACCOUNT.to_owned(),
            device_id: DEVICE.to_owned(),
            credential_id: GRANT.to_owned(),
            token_hash: None,
            expires_at: rfc3339_utc(now + Duration::from_secs(900)),
            org: OrgContext {
                org_id: org_id.clone(),
                name: "Synthetic".to_owned(),
                role: OrgRole::Admin,
                kind: OrgKind::Human,
            },
        };
        (connection, channel_id, org_id, context, now)
    }

    fn insert_trim_job(
        connection: &Connection,
        job_id: &str,
        channel_id: &str,
        org_id: &str,
        phase: &str,
        now_text: &str,
    ) {
        insert_trim_job_from(
            connection, job_id, channel_id, org_id, "operator", phase, now_text,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_trim_job_from(
        connection: &Connection,
        job_id: &str,
        channel_id: &str,
        org_id: &str,
        source: &str,
        phase: &str,
        now_text: &str,
    ) {
        connection
            .execute(
                "INSERT INTO trim_jobs
                 (job_id, channel_id, org_id, source, actor_account_id, generation,
                  retention_revision, cutoff, high_water_seq, eligible_digest, phase,
                  checkpoint_json, counts_json, report_json, created_at, updated_at,
                  completed_at, outcome, error_class)
                 VALUES (?1, ?2, ?3, ?4, ?5, 1, 0,
                         '2030-01-01T00:00:00Z', 0,
                         'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',
                         ?6, ?7, '{}', '{}', ?8, ?8, NULL, NULL, NULL)",
                params![
                    job_id,
                    channel_id,
                    org_id,
                    source,
                    ACCOUNT,
                    phase,
                    json!({"phase": phase}).to_string(),
                    now_text
                ],
            )
            .expect("trim job");
    }

    #[test]
    fn an_unexpired_lease_defers_blob_file_deletion() {
        let directory = tempfile::tempdir().expect("temp dir");
        let channel = Uuid::new_v4().to_string();
        let blob = Uuid::new_v4().to_string();
        let blob_dir = crate::server::uploads::blob_dir(directory.path(), &channel);
        std::fs::create_dir_all(&blob_dir).expect("blob dir");
        let path = blob_dir.join(&blob);
        std::fs::write(&path, b"synthetic").expect("blob file");
        let blobs = vec![(blob.clone(), 9)];

        // A live maintenance lease defers every file to the F-030 sweep.
        let deferred = delete_trim_files(directory.path(), &channel, &blobs, 1);
        assert_eq!(deferred.removed, 0);
        assert_eq!(deferred.deferred, vec![blob.clone()]);
        assert!(path.exists(), "the held blob is not removed");

        // Without a lease the same batch removes the file and reports bytes.
        let removed = delete_trim_files(directory.path(), &channel, &blobs, 0);
        assert_eq!(removed.removed, 1);
        assert_eq!(removed.bytes, 9);
        assert_eq!(removed.handled, vec![blob.clone()]);
        assert!(!path.exists());
    }

    /// The one writer retires a batch, so a long history must not cost more.
    #[test]
    fn a_batch_of_a_trim_reads_only_its_own_threads() {
        let short_baseline = trim_batch_steps(250, false);
        let short = trim_batch_steps(250, true);
        let long_baseline = trim_batch_steps(2_000, false);
        let long = trim_batch_steps(2_000, true);
        assert!(long_baseline < 20 * (2 * TRIM_BATCH_THREADS as i64 + 2_000));
        // Measure the index's additional cost separately from the existing
        // retirement queries. The same batch must stay bounded as history grows.
        let short_index = short - short_baseline;
        let long_index = long - long_baseline;
        assert!(
            long_index < short_index + 6_000 && short_index < 75_000 && long_index < 75_000,
            "{short_index} extra steps with 250 unrelated messages, {long_index} with 2,000"
        );
    }

    fn trim_batch_steps(unrelated: i64, maintain_audit_index: bool) -> i64 {
        use std::sync::atomic::{AtomicI64, Ordering};
        let (mut connection, channel_id, org_id, _, now) = fixture();
        if !maintain_audit_index {
            connection
                .execute_batch(
                    "DROP TRIGGER fleet_audit_message_index;
                 DROP TRIGGER fleet_audit_message_delete;
                 DROP TRIGGER fleet_audit_retirement_delete;",
                )
                .expect("measure the base retirement work");
        }
        let now_text = rfc3339_utc(now);
        let job_id = Uuid::new_v4().to_string();
        insert_trim_job(
            &connection,
            &job_id,
            &channel_id,
            &org_id,
            "retiring",
            &now_text,
        );
        let first: i64 = connection
            .query_row(
                "SELECT head_seq + 1 FROM channels WHERE channel_id = ?1",
                params![channel_id],
                |row| row.get(0),
            )
            .expect("head");
        connection
            .execute(
                "INSERT INTO channel_lifecycle (channel_id, phase, updated_at)
                 VALUES (?1, 'open', ?2)
                 ON CONFLICT(channel_id) DO UPDATE SET phase = 'open'",
                params![channel_id, now_text],
            )
            .expect("open");
        let lease = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO agent_sessions
                 (session_id, org_id, channel_id, agent_id, account_id, device_id,
                  hostname_label, started_at, last_seen)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'host', ?7, ?7)",
                params![lease, org_id, channel_id, AGENT, ACCOUNT, DEVICE, now_text],
            )
            .expect("session");
        let transaction = connection.transaction().expect("transaction");
        let count = 2 * TRIM_BATCH_THREADS as i64 + unrelated;
        for index in 0..count {
            let id = Uuid::new_v4().to_string();
            transaction
                .execute(
                    "INSERT INTO messages
                     (channel_id, message_id, thread_id, sender_agent_id, kind,
                      requires_response, subject, body, created_at)
                     VALUES (?1, ?2, ?2, ?3, 'status', 0, 's', 'b', ?4)",
                    params![channel_id, id, AGENT, now_text],
                )
                .expect("message");
            let seq = first + index;
            crate::server::events::append_in_transaction(
                &transaction,
                &channel_id,
                "message_published",
                &json!({ "message_id": id }).to_string(),
                None,
                &now_text,
            )
            .expect("event");
            transaction
                .execute(
                    "INSERT INTO message_receipts
                     (channel_id, sender_agent_id, operation_id, digest, message_id, seq,
                      created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        channel_id,
                        AGENT,
                        Uuid::new_v4().to_string(),
                        "a".repeat(64),
                        id,
                        seq,
                        now_text
                    ],
                )
                .expect("receipt");
            // The others have a file and a finished action each.
            if index == TRIM_BATCH_THREADS as i64 {
                transaction
                    .execute(
                        "INSERT INTO claims
                         (channel_id, message_id, lease_id, holder_agent_id, session_id,
                          device_id, fencing, state, granted_at, expires_at, released_at)
                         VALUES (?1, ?2, ?3, ?4, ?3, ?5, 1, 'released', ?6, ?6, ?6)",
                        params![channel_id, id, lease, AGENT, DEVICE, now_text],
                    )
                    .expect("claim");
            }
            if index >= TRIM_BATCH_THREADS as i64 && index < count - 2 {
                for statement in [
                    "INSERT INTO claim_effects
                     (channel_id, effect_id, message_id, lease_id, fencing, holder_agent_id,
                      effect_ref, phase, created_at, updated_at)
                     VALUES (?1, ?2, ?2, ?3, 1, ?4, 'synthetic', 'completed', ?5, ?5)",
                    "INSERT INTO blobs (blob_id, channel_id, size_bytes, sha256, created_at)
                     SELECT ?2, ?1, 1, printf('%064d', 0), ?5 WHERE ?3 <> ?4",
                    "INSERT INTO uploads
                     (upload_id, channel_id, sender_agent_id, generation, operation_id,
                      message_id, manifest_index, name, size_bytes, sha256, state,
                      durable_offset, blob_id, created_at, expires_at, completed_at)
                     SELECT ?2, ?1, ?4, 1, ?2, ?2, 1, 'file', 1, printf('%064d', 0),
                            'complete', 1, ?2, ?5, ?5, ?5 WHERE ?3 <> ?4",
                ] {
                    transaction
                        .execute(statement, params![channel_id, id, lease, AGENT, now_text])
                        .expect("file and action");
                }
            }
            // The last ones are named too, and were published after the preview.
            if index < TRIM_BATCH_THREADS as i64 - 2 || index >= count - 2 {
                transaction
                    .execute(
                        "INSERT INTO trim_items (job_id, thread_id, size_bytes, state, reason)
                         VALUES (?1, ?2, 1, 'pending', NULL)",
                        params![job_id, id],
                    )
                    .expect("item");
            }
        }
        let job = TrimJobRow {
            job_id: job_id.clone(),
            channel_id: channel_id.clone(),
            org_id,
            source: "operator".to_owned(),
            actor_account_id: Some(ACCOUNT.to_owned()),
            retention_revision: 0,
            cutoff: "2030-01-01T00:00:00Z".to_owned(),
            high_water_seq: first + count - 3,
            phase: "retiring".to_owned(),
            checkpoint_json: "{\"phase\":\"retiring\"}".to_owned(),
            error_class: None,
        };
        let steps = std::sync::Arc::new(AtomicI64::new(0));
        let counter = steps.clone();
        transaction.commit().expect("commit");
        connection
            .progress_handler(
                100,
                Some(move || {
                    counter.fetch_add(100, Ordering::Relaxed);
                    false
                }),
            )
            .expect("count steps");
        let transaction = connection.transaction().expect("transaction");
        let qualifies = operator_qualifies(&transaction, &job.org_id, &channel_id, ACCOUNT);
        assert!(qualifies.expect("operator"));
        let action = retire_batch(&transaction, &job, &now_text, false).expect("batch");
        assert!(matches!(action, TrimStepAction::Continue));
        let batch_steps = steps.load(Ordering::Relaxed);
        let states: String = transaction
            .query_row(
                "SELECT group_concat(state || n) FROM (SELECT state, count(*) AS n
                 FROM trim_items GROUP BY state ORDER BY state)",
                [],
                |row| row.get(0),
            )
            .expect("states");
        assert_eq!(states, "retired48,skipped2");
        transaction
            .execute("UPDATE trim_jobs SET phase = 'reclaiming'", [])
            .expect("reclaiming");
        transaction.commit().expect("commit");
        // Each removed file is looked up by its own ID. What is left to remove is
        // asked once, and that reads the files of the channel one time.
        steps.store(0, Ordering::Relaxed);
        let mut files: Vec<String> = connection
            .prepare("SELECT blob_id FROM blobs ORDER BY blob_id LIMIT 50")
            .expect("prepare")
            .query_map([], |row| row.get(0))
            .expect("files")
            .collect::<Result<_, _>>()
            .expect("files");
        steps.store(0, Ordering::Relaxed);
        let report = TrimFileReport {
            deferred: files.split_off(25),
            handled: files,
            ..TrimFileReport::default()
        };
        trim_files_done(&mut connection, &job_id, &report, now).expect("files");
        let taken = steps.load(Ordering::Relaxed);
        assert!(taken < 40 * count, "{taken} steps for 50 files");
        batch_steps
    }

    #[test]
    fn a_second_trim_request_is_trim_in_progress() {
        let (mut connection, channel_id, org_id, context, now) = fixture();
        let now_text = rfc3339_utc(now);
        let message_id = Uuid::new_v4().to_string();
        connection
            .execute_batch(&format!(
                "INSERT INTO events (channel_id, seq, event_id, kind, payload, created_at)
                 VALUES ('{channel_id}', 1, '{}', 'message_published',
                         '{{\"message_id\":\"{message_id}\",\"kind\":\"status\",\"thread_id\":\"{message_id}\"}}',
                         '{now_text}');
                 UPDATE channels SET head_seq = 1 WHERE channel_id = '{channel_id}';
                 INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  recipient_agent_id, kind, requires_response, subject, body, created_at)
                 VALUES ('{channel_id}', '{message_id}', '{message_id}', NULL, '{AGENT}',
                         NULL, 'status', 0, 's', 'b', '{now_text}');",
                Uuid::new_v4()
            ))
            .expect("message fixture");
        let settings = LifecycleConfig::default();
        let preview = preview(
            &mut connection,
            &context,
            &HistoryPreviewInput {
                channel_id: channel_id.clone(),
                scope: "server".to_owned(),
                before: Some("2030-01-01T00:00:00Z".to_owned()),
                older_than_seconds: None,
            },
            now,
            &settings,
        )
        .expect("preview");
        assert_eq!(preview["empty"].as_bool(), Some(false));
        let preview_id = preview["preview_id"]
            .as_str()
            .expect("preview id")
            .to_owned();
        let phrase = preview["phrase"].as_str().expect("phrase").to_owned();
        insert_trim_job(
            &connection,
            &Uuid::new_v4().to_string(),
            &channel_id,
            &org_id,
            "retiring",
            &now_text,
        );
        let error = trim_request(
            &mut connection,
            &context,
            &TrimRequest {
                channel_id: channel_id.clone(),
                operation_id: Uuid::new_v4().to_string(),
                preview_id,
                confirm: phrase,
            },
            now,
            &settings,
            None,
        )
        .expect_err("second job");
        assert_eq!(error.code(), "trim_in_progress");
    }

    #[test]
    fn a_cancel_sets_a_non_terminal_trim_job_to_cancelled_and_reports_counts() {
        let (mut connection, channel_id, org_id, context, now) = fixture();
        let job_id = Uuid::new_v4().to_string();
        insert_trim_job(
            &connection,
            &job_id,
            &channel_id,
            &org_id,
            "retiring",
            &rfc3339_utc(now),
        );
        let outcome = trim_cancel(
            &mut connection,
            &context,
            &TrimCancelInput {
                job_id: job_id.clone(),
                operation_id: Uuid::new_v4().to_string(),
            },
            now,
            None,
        )
        .expect("cancel");
        assert_eq!(outcome.phase, "cancelled");
        assert_eq!(outcome.committed, TrimCommitted::default());
        let phase: String = connection
            .query_row(
                "SELECT phase FROM trim_jobs WHERE job_id = ?1",
                params![job_id],
                |row| row.get(0),
            )
            .expect("phase");
        assert_eq!(phase, "cancelled");
    }

    #[test]
    fn a_terminal_trim_job_and_a_purge_job_are_not_cancellable() {
        let (mut connection, channel_id, org_id, context, now) = fixture();
        let now_text = rfc3339_utc(now);
        let completed = Uuid::new_v4().to_string();
        insert_trim_job(
            &connection,
            &completed,
            &channel_id,
            &org_id,
            "completed",
            &now_text,
        );
        let error = trim_cancel(
            &mut connection,
            &context,
            &TrimCancelInput {
                job_id: completed,
                operation_id: Uuid::new_v4().to_string(),
            },
            now,
            None,
        )
        .expect_err("terminal");
        assert_eq!(error.code(), "job_not_cancellable");

        // A purge job is never cancellable (S8-R10).
        let purge = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO purge_jobs
                 (job_id, channel_id, org_id, actor_account_id, generation, phase,
                  checkpoint_json, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 1, 'requested', '{}', ?5, ?5)",
                params![purge, channel_id, org_id, ACCOUNT, now_text],
            )
            .expect("purge job");
        let error = trim_cancel(
            &mut connection,
            &context,
            &TrimCancelInput {
                job_id: purge.clone(),
                operation_id: Uuid::new_v4().to_string(),
            },
            now,
            None,
        )
        .expect_err("purge");
        assert_eq!(error.code(), "job_not_cancellable");

        // Whoever may not see the purge gets the same answer as for no job.
        let mut outsider = second_admin(&connection, &org_id, now);
        connection
            .execute(
                "UPDATE org_memberships SET role = 'member' WHERE account_id = ?1",
                params![SECOND_ACCOUNT],
            )
            .expect("member");
        for other_org in [false, true] {
            if other_org {
                outsider.org.org_id = Uuid::new_v4().to_string();
            }
            for job_id in [purge.clone(), Uuid::new_v4().to_string()] {
                let input = TrimCancelInput {
                    job_id,
                    operation_id: Uuid::new_v4().to_string(),
                };
                let error = trim_cancel(&mut connection, &outsider, &input, now, None);
                assert_eq!(error.expect_err("hidden"), AuthError::NotFound);
            }
        }
    }

    #[test]
    fn every_referencing_row_type_is_deleted_or_kept_with_scoped_triggers() {
        let (mut connection, channel_id, org_id, _context, now) = fixture();
        let now_text = rfc3339_utc(now);
        let root = Uuid::new_v4().to_string();
        let reply = Uuid::new_v4().to_string();
        let other = Uuid::new_v4().to_string();
        let blob = Uuid::new_v4().to_string();
        let other_blob = Uuid::new_v4().to_string();
        let lease = Uuid::new_v4().to_string();
        let session = Uuid::new_v4().to_string();
        let effect = Uuid::new_v4().to_string();
        let job_id = Uuid::new_v4().to_string();
        let digest = "a".repeat(64);
        connection
            .execute_batch(&format!(
                "INSERT INTO agent_sessions
                 (session_id, org_id, channel_id, agent_id, account_id, device_id,
                  hostname_label, started_at, last_seen)
                 VALUES ('{session}', '{org_id}', '{channel_id}', '{AGENT}', '{ACCOUNT}',
                         '{DEVICE}', 'host', '{now_text}', '{now_text}');
                 INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  recipient_agent_id, kind, requires_response, subject, body, created_at)
                 VALUES ('{channel_id}', '{root}', '{root}', NULL, '{AGENT}', NULL,
                         'status', 0, 'root', 'root', '{now_text}'),
                        ('{channel_id}', '{reply}', '{root}', '{root}', '{AGENT}', NULL,
                         'status', 0, 'reply', 'reply', '{now_text}'),
                        ('{channel_id}', '{other}', '{other}', NULL, '{AGENT}', NULL,
                         'status', 0, 'other', 'other', '{now_text}');
                 INSERT INTO work_assignments
                 (channel_id, work_id, holder_agent_id, revision, created_at, updated_at)
                 VALUES ('{channel_id}', '{root}', '{AGENT}', 1, '{now_text}', '{now_text}');
                 INSERT INTO claims
                 (channel_id, message_id, lease_id, holder_agent_id, session_id, device_id,
                  fencing, state, granted_at, expires_at, released_at)
                 VALUES ('{channel_id}', '{root}', '{lease}', '{AGENT}', '{session}',
                         '{DEVICE}', 1, 'released', '{now_text}', '{now_text}', '{now_text}');
                 INSERT INTO claim_effects
                 (channel_id, effect_id, message_id, lease_id, fencing, holder_agent_id,
                  effect_ref, phase, created_at, updated_at)
                 VALUES ('{channel_id}', '{effect}', '{root}', '{lease}', 1, '{AGENT}',
                         'synthetic', 'completed', '{now_text}', '{now_text}');
                 INSERT INTO blobs (blob_id, channel_id, size_bytes, sha256, created_at)
                 VALUES ('{blob}', '{channel_id}', 1, '{digest}', '{now_text}'),
                        ('{other_blob}', '{channel_id}', 1, '{digest}', '{now_text}');
                 INSERT INTO uploads
                 (upload_id, channel_id, sender_agent_id, generation, operation_id,
                  message_id, manifest_index, name, size_bytes, sha256, state,
                  durable_offset, blob_id, created_at, expires_at, completed_at)
                 VALUES ('{}', '{channel_id}', '{AGENT}', 1, '{}', '{root}', 1, 'file', 1,
                         '{digest}', 'complete', 1, '{blob}', '{now_text}', '{now_text}',
                         '{now_text}');
                 INSERT INTO message_attachments
                 (channel_id, message_id, attachment_index, blob_id, name, size_bytes,
                  sha256, created_at)
                 VALUES ('{channel_id}', '{root}', 1, '{blob}', 'file', 1, '{digest}',
                         '{now_text}'),
                        ('{channel_id}', '{other}', 1, '{other_blob}', 'other', 1,
                         '{digest}', '{now_text}');
                 INSERT INTO message_receipts
                 (channel_id, sender_agent_id, operation_id, digest, message_id, seq,
                  created_at)
                 VALUES ('{channel_id}', '{AGENT}', '{}', '{digest}', '{root}', 1,
                         '{now_text}');
                 INSERT INTO claim_fencing_counters (channel_id, message_id, last_fencing)
                 VALUES ('{channel_id}', '{root}', 7);",
                Uuid::new_v4(),
                Uuid::new_v4(),
                Uuid::new_v4()
            ))
            .expect("referencing rows");
        insert_trim_job(
            &connection,
            &job_id,
            &channel_id,
            &org_id,
            "retiring",
            &now_text,
        );
        connection
            .execute(
                "INSERT INTO trim_items (job_id, thread_id, size_bytes, state, reason)
                 VALUES (?1, ?2, 1, 'pending', NULL)",
                params![job_id, root],
            )
            .expect("trim item");
        let job = TrimJobRow {
            job_id: job_id.clone(),
            channel_id: channel_id.clone(),
            org_id: org_id.clone(),
            source: "operator".to_owned(),
            actor_account_id: Some(ACCOUNT.to_owned()),
            retention_revision: 0,
            cutoff: "2030-01-01T00:00:00Z".to_owned(),
            high_water_seq: 0,
            phase: "retiring".to_owned(),
            checkpoint_json: "{\"phase\":\"retiring\"}".to_owned(),
            error_class: None,
        };

        // Outside a `reclaiming` job the blob trigger still refuses deletion.
        let error = connection
            .execute(
                "DELETE FROM blobs WHERE channel_id = ?1 AND blob_id = ?2",
                params![channel_id, blob],
            )
            .expect_err("immutable blob");
        assert!(error.to_string().contains("immutable"));

        let transaction = connection.transaction().expect("transaction");
        let retired = retire_thread(&transaction, &job, &root, &now_text).expect("retire");
        assert_eq!(retired, 2);
        // A message outside the job's items is still immutable (S8-R7).
        let error = transaction
            .execute(
                "DELETE FROM messages WHERE channel_id = ?1 AND message_id = ?2",
                params![channel_id, other],
            )
            .expect_err("immutable message");
        assert!(error.to_string().contains("immutable"));
        let error = transaction
            .execute(
                "DELETE FROM message_attachments WHERE channel_id = ?1 AND message_id = ?2",
                params![channel_id, other],
            )
            .expect_err("immutable attachment");
        assert!(error.to_string().contains("immutable"));
        for (table, expected) in [
            ("messages", 1i64),
            ("message_attachments", 1),
            ("claims", 0),
            ("claim_effects", 0),
            ("work_assignments", 0),
            ("message_retirements", 2),
            ("message_receipts", 1),
            ("claim_fencing_counters", 1),
        ] {
            let count: i64 = transaction
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .expect("count");
            assert_eq!(count, expected, "{table} after retiring");
        }
        let fencing: i64 = transaction
            .query_row(
                "SELECT last_fencing FROM claim_fencing_counters WHERE message_id = ?1",
                params![root],
                |row| row.get(0),
            )
            .expect("fencing survives");
        assert_eq!(fencing, 7);
        // The retirement rows carry the revision the job publishes at
        // completion, so a device at revision N sees the job that moves N to
        // N+1 (F-047's `after_revision` feed).
        let retirement_revisions: Vec<i64> = {
            let mut statement = transaction
                .prepare("SELECT retention_revision FROM message_retirements ORDER BY message_id")
                .expect("retirement revisions");
            statement
                .query_map([], |row| row.get(0))
                .expect("rows")
                .collect::<Result<Vec<_>, _>>()
                .expect("revisions")
        };
        assert_eq!(retirement_revisions, vec![1, 1]);

        transaction.commit().expect("commit");

        // `reclaiming` selects the blob and hands its file to the worker. The
        // rows are deleted only after the file is gone (finding 1), so both
        // blob rows still exist at this point.
        let transaction = connection.transaction().expect("transaction");
        transaction
            .execute(
                "UPDATE trim_jobs SET phase = 'reclaiming', updated_at = ?2 WHERE job_id = ?1",
                params![job_id, now_text],
            )
            .expect("reclaiming phase");
        let action = reclaim_batch(&transaction, &job, &now_text).expect("reclaim");
        assert!(matches!(action, TrimStepAction::DeleteFiles { .. }));
        let blobs_before: i64 = transaction
            .query_row("SELECT COUNT(*) FROM blobs", [], |row| row.get(0))
            .expect("blobs");
        assert_eq!(blobs_before, 2, "no row is deleted before its file");
        transaction.commit().expect("commit");

        // The worker removes the retired thread's file and reports it handled;
        // only then is the owning upload expired and its blob row deleted.
        let report = TrimFileReport {
            removed: 1,
            bytes: 1,
            handled: vec![blob.clone()],
            deferred: Vec::new(),
        };
        trim_files_done(&mut connection, &job_id, &report, now).expect("files done");
        let (state, blob_id): (String, Option<String>) = connection
            .query_row(
                "SELECT state, blob_id FROM uploads WHERE channel_id = ?1",
                params![channel_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("upload");
        assert_eq!(state, "expired");
        assert_eq!(blob_id, None);
        let blobs: i64 = connection
            .query_row("SELECT COUNT(*) FROM blobs", [], |row| row.get(0))
            .expect("blobs");
        assert_eq!(blobs, 1, "the unreferenced thread's blob is not reclaimed");
    }

    fn retirement(
        connection: &Connection,
        channel_id: &str,
        org_id: &str,
        revision: i64,
        message_id: &str,
    ) {
        connection
            .execute(
                "INSERT INTO message_retirements
                 (channel_id, org_id, message_id, thread_id, job_id,
                  retention_revision, retired_at)
                 VALUES (?1, ?2, ?3, ?3, ?4, ?5, '2026-01-01T00:00:00Z')",
                params![
                    channel_id,
                    org_id,
                    message_id,
                    Uuid::new_v4().to_string(),
                    revision
                ],
            )
            .expect("retirement row");
    }

    #[test]
    fn the_retirement_feed_is_member_only_content_free_and_exact() {
        let (connection, channel_id, org_id, context, _now) = fixture();
        let first = Uuid::new_v4().to_string();
        let second = Uuid::new_v4().to_string();
        let third = Uuid::new_v4().to_string();
        retirement(&connection, &channel_id, &org_id, 1, &first);
        retirement(&connection, &channel_id, &org_id, 2, &second);
        retirement(&connection, &channel_id, &org_id, 2, &third);
        publish_revision(&connection, &channel_id, 2);

        let page = retirements_feed(&connection, &context, &channel_id, 0, None).expect("feed");
        assert_eq!(page["channel_id"].as_str(), Some(channel_id.as_str()));
        assert_eq!(page["retention_revision"].as_i64(), Some(2));
        assert_eq!(page["next_after_revision"].as_i64(), Some(2));
        assert_eq!(page["next_after_message_id"], Value::Null);
        assert_eq!(page["complete_through_revision"].as_i64(), Some(2));
        assert_eq!(page["has_more"].as_bool(), Some(false));
        let records = page["records"].as_array().expect("records");
        assert_eq!(records.len(), 3);
        for record in records {
            let mut keys: Vec<&str> = record
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            keys.sort_unstable();
            assert_eq!(keys, vec!["message_id", "retired_at", "thread_id"]);
            assert!(record.get("body").is_none(), "no content in the feed");
            assert!(record.get("subject").is_none());
        }
        assert_eq!(records[0]["message_id"].as_str(), Some(first.as_str()));

        // A cursor inside the first revision group returns only later rows.
        let later = retirements_feed(&connection, &context, &channel_id, 1, None).expect("feed");
        assert_eq!(later["records"].as_array().unwrap().len(), 2);
        assert_eq!(later["next_after_revision"].as_i64(), Some(2));
        assert_eq!(later["complete_through_revision"].as_i64(), Some(2));
        let empty = retirements_feed(&connection, &context, &channel_id, 2, None).expect("feed");
        assert_eq!(empty["records"].as_array().unwrap().len(), 0);
        assert_eq!(empty["has_more"].as_bool(), Some(false));
        assert_eq!(empty["complete_through_revision"].as_i64(), Some(2));

        // A non-member and another organisation get the uniform 404.
        let mut outsider = context.clone();
        outsider.account_id = Uuid::new_v4().to_string();
        assert!(matches!(
            retirements_feed(&connection, &outsider, &channel_id, 0, None),
            Err(AuthError::NotFound)
        ));
        let mut foreign = context.clone();
        foreign.org.org_id = Uuid::new_v4().to_string();
        assert!(matches!(
            retirements_feed(&connection, &foreign, &channel_id, 0, None),
            Err(AuthError::NotFound)
        ));
        // An unusable secondary cursor is refused before any read.
        assert!(matches!(
            retirements_feed(&connection, &context, &channel_id, 0, Some("not-a-uuid")),
            Err(AuthError::InvalidRequest)
        ));
    }

    /// Insert `count` retirements of one revision in a single transaction and
    /// return their sorted message IDs, which is the feed's order.
    fn bulk_retirements(
        connection: &mut Connection,
        channel_id: &str,
        org_id: &str,
        revision: i64,
        count: usize,
    ) -> Vec<String> {
        let transaction = connection.transaction().expect("bulk transaction");
        let mut ids = Vec::with_capacity(count);
        {
            let mut statement = transaction
                .prepare(
                    "INSERT INTO message_retirements
                     (channel_id, org_id, message_id, thread_id, job_id,
                      retention_revision, retired_at)
                     VALUES (?1, ?2, ?3, ?3, ?4, ?5, '2026-01-01T00:00:00Z')",
                )
                .expect("prepare");
            for _ in 0..count {
                let message_id = Uuid::new_v4().to_string();
                statement
                    .execute(params![
                        channel_id,
                        org_id,
                        &message_id,
                        Uuid::new_v4().to_string(),
                        revision
                    ])
                    .expect("retirement");
                ids.push(message_id);
            }
        }
        transaction.commit().expect("commit");
        ids.sort_unstable();
        ids
    }

    /// A device that reads the feed while a trim runs must ask again after it,
    /// or it keeps the messages retired in between.
    #[test]
    fn a_running_trim_is_never_reported_complete() {
        let (mut connection, channel_id, org_id, context, _now) = fixture();
        let feed = |connection: &Connection| {
            retirements_feed(connection, &context, &channel_id, 0, None).expect("feed")
        };
        bulk_retirements(&mut connection, &channel_id, &org_id, 1, 2);
        let running = feed(&connection);
        assert_eq!(running["records"].as_array().unwrap().len(), 2);
        assert_eq!(running["retention_revision"].as_i64(), Some(0));
        assert_eq!(running["complete_through_revision"].as_i64(), Some(0));
        bulk_retirements(&mut connection, &channel_id, &org_id, 1, 1);
        publish_revision(&connection, &channel_id, 1);
        let finished = feed(&connection);
        assert_eq!(finished["records"].as_array().unwrap().len(), 3);
        assert_eq!(finished["complete_through_revision"].as_i64(), Some(1));
    }

    fn publish_revision(connection: &Connection, channel_id: &str, revision: i64) {
        connection
            .execute(
                "INSERT INTO channel_retention (channel_id, revision, updated_at)
                 VALUES (?1, ?2, '2026-01-01T00:00:00Z')
                 ON CONFLICT(channel_id) DO UPDATE SET revision = excluded.revision",
                params![channel_id, revision],
            )
            .expect("publish the revision");
    }

    /// Finding 1: a revision group larger than one page must be deliverable.
    /// Pages are bounded, contiguous, skip and duplicate nothing, and report
    /// `complete_through_revision` correctly.
    #[test]
    fn a_revision_group_larger_than_one_page_is_split_contiguously() {
        let (mut connection, channel_id, org_id, context, _now) = fixture();
        let expected = bulk_retirements(
            &mut connection,
            &channel_id,
            &org_id,
            1,
            MAX_RETIREMENT_RECORDS + 25,
        );
        publish_revision(&connection, &channel_id, 1);
        let mut seen: Vec<String> = Vec::new();
        let mut cursor_revision = 0i64;
        let mut cursor_message: Option<String> = None;
        let mut pages = 0;
        loop {
            let page = retirements_feed(
                &connection,
                &context,
                &channel_id,
                cursor_revision,
                cursor_message.as_deref(),
            )
            .expect("feed");
            pages += 1;
            let records = page["records"].as_array().expect("records");
            assert!(
                records.len() <= MAX_RETIREMENT_RECORDS,
                "a page carries at most {MAX_RETIREMENT_RECORDS} records"
            );
            let serialized: usize = records.iter().map(|record| record.to_string().len()).sum();
            assert!(
                serialized <= MAX_RETIREMENT_PAGE_BYTES,
                "a page stays inside the byte budget"
            );
            for record in records {
                seen.push(record["message_id"].as_str().unwrap().to_owned());
            }
            let has_more = page["has_more"].as_bool().expect("has_more");
            let next_revision = page["next_after_revision"].as_i64().expect("revision");
            let next_message = page["next_after_message_id"].as_str().map(str::to_owned);
            if has_more {
                assert_eq!(
                    page["complete_through_revision"].as_i64(),
                    Some(0),
                    "a mid-group page reports only the previous revision"
                );
                assert_eq!(next_revision, 1);
                assert!(
                    next_message.is_some(),
                    "a mid-group page returns a secondary cursor"
                );
                assert_ne!(next_message, cursor_message);
            } else {
                assert_eq!(
                    page["complete_through_revision"].as_i64(),
                    Some(1),
                    "the last page completes the whole revision"
                );
                assert!(next_message.is_none(), "a group boundary clears the cursor");
                break;
            }
            cursor_revision = next_revision;
            cursor_message = next_message;
        }
        assert_eq!(pages, 2, "the group needs exactly two pages");
        assert_eq!(seen, expected, "every record once, in order");
    }

    /// Finding 1: a group whose serialised size exceeds the client's 1 MiB page
    /// cap is still delivered in bounded pages instead of one oversized page.
    #[test]
    fn a_revision_group_larger_than_one_mib_is_delivered_in_bounded_pages() {
        let (mut connection, channel_id, org_id, context, _now) = fixture();
        // Ten thousand records serialise to roughly 1.3 MiB.
        let expected = bulk_retirements(&mut connection, &channel_id, &org_id, 1, 10_000);
        publish_revision(&connection, &channel_id, 1);
        let mut seen: Vec<String> = Vec::new();
        let mut total = 0usize;
        let mut cursor_revision = 0i64;
        let mut cursor_message: Option<String> = None;
        let mut pages = 0;
        loop {
            let page = retirements_feed(
                &connection,
                &context,
                &channel_id,
                cursor_revision,
                cursor_message.as_deref(),
            )
            .expect("feed");
            pages += 1;
            let records = page["records"].as_array().expect("records");
            assert!(records.len() <= MAX_RETIREMENT_RECORDS);
            let serialized: usize = records.iter().map(|record| record.to_string().len()).sum();
            assert!(serialized <= MAX_RETIREMENT_PAGE_BYTES);
            total += serialized;
            for record in records {
                seen.push(record["message_id"].as_str().unwrap().to_owned());
            }
            if !page["has_more"].as_bool().expect("has_more") {
                assert_eq!(page["complete_through_revision"].as_i64(), Some(1));
                break;
            }
            assert_eq!(page["complete_through_revision"].as_i64(), Some(0));
            cursor_revision = page["next_after_revision"].as_i64().expect("revision");
            cursor_message = page["next_after_message_id"].as_str().map(str::to_owned);
            assert!(cursor_message.is_some());
        }
        assert!(pages > 1, "the group spans more than one page");
        assert!(
            total > 1024 * 1024,
            "the whole group exceeds the client's 1 MiB cap"
        );
        assert_eq!(seen, expected, "every record once, in order");
    }

    /// A retired thread whose blob and completed upload still exist, ready for
    /// the reclamation step.
    fn retired_blob_fixture(
        connection: &Connection,
        directory: &Path,
        channel_id: &str,
        org_id: &str,
        job_id: &str,
        now_text: &str,
    ) -> String {
        let message_id = Uuid::new_v4().to_string();
        let blob_id = Uuid::new_v4().to_string();
        let digest = "d".repeat(64);
        connection
            .execute(
                "INSERT INTO blobs (blob_id, channel_id, size_bytes, sha256, created_at)
                 VALUES (?1, ?2, 4, ?3, ?4)",
                params![blob_id, channel_id, digest, now_text],
            )
            .expect("blob");
        connection
            .execute(
                "INSERT INTO uploads
                 (upload_id, channel_id, sender_agent_id, generation, operation_id,
                  message_id, manifest_index, name, size_bytes, sha256, state,
                  durable_offset, blob_id, created_at, expires_at, completed_at, retired_at)
                 VALUES (?1, ?2, ?3, 1, ?4, ?5, 1, 'deleted', 4, ?6, 'complete',
                         4, ?7, ?8, ?8, ?8, ?8)",
                params![
                    Uuid::new_v4().to_string(),
                    channel_id,
                    AGENT,
                    Uuid::new_v4().to_string(),
                    message_id,
                    "0".repeat(64),
                    blob_id,
                    now_text
                ],
            )
            .expect("upload");
        connection
            .execute(
                "INSERT INTO message_retirements
                 (channel_id, org_id, message_id, thread_id, job_id,
                  retention_revision, retired_at)
                 VALUES (?1, ?2, ?3, ?3, ?4, 1, ?5)",
                params![channel_id, org_id, message_id, job_id, now_text],
            )
            .expect("retirement");
        let path = crate::server::uploads::blob_path(directory, channel_id, &blob_id);
        std::fs::create_dir_all(path.parent().expect("blob dir")).expect("blob dir");
        std::fs::write(&path, b"blob").expect("blob file");
        blob_id
    }

    /// Finding 1: a crash after the reclamation plan commits but before the
    /// worker removes the file must not leave retired bytes without a row. The
    /// next run re-selects the same blob because the row is deleted only after
    /// the file is gone.
    #[test]
    fn a_crash_between_reclaim_and_file_removal_leaves_no_orphan_blob() {
        let (mut connection, channel_id, org_id, _context, now) = fixture();
        let now_text = rfc3339_utc(now);
        let directory = tempfile::tempdir().expect("temp dir");
        let job_id = Uuid::new_v4().to_string();
        insert_trim_job(
            &connection,
            &job_id,
            &channel_id,
            &org_id,
            "reclaiming",
            &now_text,
        );
        let blob_id = retired_blob_fixture(
            &connection,
            directory.path(),
            &channel_id,
            &org_id,
            &job_id,
            &now_text,
        );
        let path = crate::server::uploads::blob_path(directory.path(), &channel_id, &blob_id);

        // The writer commits the reclaiming plan and hands the file to the
        // worker.
        let action = trim_step(&mut connection, &job_id, now, false, None).expect("plan");
        let TrimStepAction::DeleteFiles { blobs, .. } = action else {
            panic!("the reclaiming step must select the blob: {action:?}");
        };
        assert!(blobs.iter().any(|(id, _)| id == &blob_id));
        assert!(path.exists(), "the worker has not run yet");

        // Stop here: the process dies before the file is removed and before
        // `trim_files_done` records the batch.
        let action = trim_step(&mut connection, &job_id, now, false, None).expect("resume");
        let TrimStepAction::DeleteFiles { blobs, .. } = action else {
            panic!("the next run must re-select the blob: {action:?}");
        };
        assert!(
            blobs.iter().any(|(id, _)| id == &blob_id),
            "the row is deleted only after the file is gone"
        );
        let report = delete_trim_files(directory.path(), &channel_id, &blobs, 0);
        trim_files_done(&mut connection, &job_id, &report, now).expect("files done");
        assert!(!path.exists(), "the next run removes the retired bytes");
        let blobs_left: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM blobs WHERE channel_id = ?1 AND blob_id = ?2",
                params![channel_id, blob_id],
                |row| row.get(0),
            )
            .expect("blobs");
        assert_eq!(blobs_left, 0, "the blob row is deleted after its file");
        let phase: String = connection
            .query_row(
                "SELECT phase FROM trim_jobs WHERE job_id = ?1",
                params![job_id],
                |row| row.get(0),
            )
            .expect("phase");
        assert_eq!(phase, "verifying");
        let checkpoint: String = connection
            .query_row(
                "SELECT checkpoint_json FROM trim_jobs WHERE job_id = ?1",
                params![job_id],
                |row| row.get(0),
            )
            .expect("checkpoint");
        let checkpoint: Value = serde_json::from_str(&checkpoint).expect("checkpoint json");
        assert_eq!(checkpoint["files_removed"].as_i64(), Some(1));
        assert_eq!(checkpoint["bytes_reclaimed"].as_i64(), Some(4));
    }

    /// Finding 1 and S5-R6: an unexpired maintenance lease defers the file to
    /// the F-030 sweep. The blob row is kept so the sweep can still find and
    /// reclaim the file; the trim job advances without claiming the bytes.
    #[test]
    fn an_unexpired_lease_hands_the_blob_to_the_sweep_without_orphaning_it() {
        let (mut connection, channel_id, org_id, _context, now) = fixture();
        let now_text = rfc3339_utc(now);
        let directory = tempfile::tempdir().expect("temp dir");
        let job_id = Uuid::new_v4().to_string();
        insert_trim_job(
            &connection,
            &job_id,
            &channel_id,
            &org_id,
            "reclaiming",
            &now_text,
        );
        let blob_id = retired_blob_fixture(
            &connection,
            directory.path(),
            &channel_id,
            &org_id,
            &job_id,
            &now_text,
        );
        let path = crate::server::uploads::blob_path(directory.path(), &channel_id, &blob_id);
        let action = trim_step(&mut connection, &job_id, now, false, None).expect("plan");
        let TrimStepAction::DeleteFiles { blobs, .. } = action else {
            panic!("the reclaiming step must select the blob: {action:?}");
        };
        let report = delete_trim_files(directory.path(), &channel_id, &blobs, 1);
        assert_eq!(report.removed, 0, "the lease blocks the file removal");
        assert!(path.exists(), "the held blob is preserved");
        trim_files_done(&mut connection, &job_id, &report, now).expect("files done");
        assert!(
            path.exists(),
            "the sweep, not the trim, reclaims the deferred file"
        );
        let blobs_left: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM blobs WHERE channel_id = ?1 AND blob_id = ?2",
                params![channel_id, blob_id],
                |row| row.get(0),
            )
            .expect("blobs");
        assert_eq!(
            blobs_left, 1,
            "the blob row stays so the F-030 sweep can reclaim the file"
        );
        let (state, upload_blob): (String, Option<String>) = connection
            .query_row(
                "SELECT state, blob_id FROM uploads WHERE channel_id = ?1",
                params![channel_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("upload");
        assert_eq!(state, "expired");
        assert_eq!(upload_blob, None, "the trim job no longer claims the blob");
        let phase: String = connection
            .query_row(
                "SELECT phase FROM trim_jobs WHERE job_id = ?1",
                params![job_id],
                |row| row.get(0),
            )
            .expect("phase");
        assert_eq!(phase, "verifying", "the job does not block on the lease");
        let checkpoint: String = connection
            .query_row(
                "SELECT checkpoint_json FROM trim_jobs WHERE job_id = ?1",
                params![job_id],
                |row| row.get(0),
            )
            .expect("checkpoint");
        let checkpoint: Value = serde_json::from_str(&checkpoint).expect("checkpoint json");
        assert_eq!(
            checkpoint["bytes_reclaimed"].as_i64(),
            Some(0),
            "deferred bytes are never claimed as reclaimed"
        );
    }

    /// Finding 2: a restore-superseded job is terminal and never appears in the
    /// worker's resume list, with or without failed jobs included.
    #[test]
    fn a_restore_superseded_job_is_not_resumed() {
        let (directory, path, connection) = temp_database();
        let channel_id = fixture_channel(&connection);
        let org_id: String = connection
            .query_row(
                "SELECT org_id FROM channels WHERE channel_id = ?1",
                params![channel_id],
                |row| row.get(0),
            )
            .expect("org");
        let job_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO trim_jobs
                 (job_id, channel_id, org_id, source, actor_account_id, generation,
                  retention_revision, cutoff, high_water_seq, eligible_digest, phase,
                  checkpoint_json, counts_json, report_json, created_at, updated_at,
                  completed_at, outcome, error_class)
                 VALUES (?1, ?2, ?3, 'operator', NULL, 1, 0, '2030-01-01T00:00:00Z',
                         0, ?4, 'retiring', '{\"phase\":\"retiring\"}', '{}', '{}',
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z',
                         NULL, NULL, NULL)",
                params![job_id, channel_id, org_id, "a".repeat(64)],
            )
            .expect("trim job");
        connection
            .execute(
                "UPDATE trim_jobs
                 SET phase = 'failed', outcome = 'failed',
                     error_class = 'restore_superseded',
                     completed_at = '2026-01-01T00:00:00Z',
                     updated_at = '2026-01-01T00:00:00Z'
                 WHERE job_id = ?1",
                params![job_id],
            )
            .expect("superseded");
        assert!(
            pending_trim_jobs(&path, true).expect("list").is_empty(),
            "the worker must not resume a superseded job"
        );
        assert!(
            pending_trim_jobs(&path, false).expect("list").is_empty(),
            "a superseded job is never retried"
        );
        drop(directory);
    }

    const SECOND_ACCOUNT: &str = "00000000-0000-4000-8000-0000000000a2";
    const SECOND_DEVICE: &str = "00000000-0000-4000-8000-0000000000d2";
    const SECOND_GRANT: &str = "00000000-0000-4000-8000-000000000092";

    /// A second synthetic organisation administrator with a fresh sign-in.
    fn second_admin(connection: &Connection, org_id: &str, now: SystemTime) -> AuthContext {
        let now_text = rfc3339_utc(now);
        let authenticated = rfc3339_utc(now - Duration::from_secs(60));
        connection
            .execute_batch(&format!(
                "INSERT INTO accounts (account_id, issuer, subject, username, created_at, updated_at)
                 VALUES ('{SECOND_ACCOUNT}', 'https://id.example.test', 'subject-second', 'blair',
                         '{now_text}', '{now_text}');
                 INSERT INTO devices
                 (device_id, account_id, hostname_label, platform, created_at, updated_at, last_seen_at)
                 VALUES ('{SECOND_DEVICE}', '{SECOND_ACCOUNT}', 'second-host', 'linux',
                         '{now_text}', '{now_text}', '{now_text}');
                 INSERT INTO refresh_credentials
                 (grant_id, device_id, account_id, org_id, refresh_hash, issued_at, expires_at,
                  authenticated_at)
                 VALUES ('{SECOND_GRANT}', '{SECOND_DEVICE}', '{SECOND_ACCOUNT}', '{org_id}',
                         randomblob(32), '{now_text}', '{now_text}', '{authenticated}');
                 INSERT INTO org_memberships
                 (org_id, account_id, role, kind, state, created_at, updated_at)
                 VALUES ('{org_id}', '{SECOND_ACCOUNT}', 'admin', 'human', 'active',
                         '{now_text}', '{now_text}');"
            ))
            .expect("second admin rows");
        AuthContext {
            account_id: SECOND_ACCOUNT.to_owned(),
            device_id: SECOND_DEVICE.to_owned(),
            credential_id: SECOND_GRANT.to_owned(),
            token_hash: None,
            expires_at: rfc3339_utc(now + Duration::from_secs(900)),
            org: OrgContext {
                org_id: org_id.to_owned(),
                name: "Synthetic".to_owned(),
                role: OrgRole::Admin,
                kind: OrgKind::Human,
            },
        }
    }

    /// Insert one old, standalone informational thread that F-044's engine
    /// counts as eligible at a one-day cutoff.
    fn insert_old_status(connection: &Connection, channel_id: &str, seq: i64) {
        let message_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO events (channel_id, seq, event_id, kind, payload, created_at)
                 VALUES (?1, ?2, ?3, 'message_published', ?4, '1969-06-01T00:00:00Z')",
                params![
                    channel_id,
                    seq,
                    Uuid::new_v4().to_string(),
                    json!({
                        "message_id": message_id,
                        "kind": "status",
                        "thread_id": message_id,
                    })
                    .to_string()
                ],
            )
            .expect("event");
        connection
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  recipient_agent_id, kind, requires_response, subject, body, created_at)
                 VALUES (?1, ?2, ?2, NULL, ?3, NULL, 'status', 0, 'synthetic subject',
                         'synthetic body', '1969-06-01T00:00:00Z')",
                params![channel_id, message_id, AGENT],
            )
            .expect("message");
        connection
            .execute(
                "UPDATE channels SET head_seq = ?2 WHERE channel_id = ?1",
                params![channel_id, seq],
            )
            .expect("head");
    }

    /// A computer that was only connected to another organisation never had a
    /// copy. One that was disconnected from this one may still have it.
    #[test]
    fn only_computers_that_were_connected_here_may_hold_a_copy() {
        let (connection, channel_id, here, _context, _now) = fixture();
        let at = "2026-01-01T00:00:00Z";
        let membership = "INSERT OR IGNORE INTO channel_memberships
            (channel_id, agent_id, account_id, device_id, role, visible_from_seq, state, joined_at)
            SELECT channel_id, agent_id, account_id, (SELECT device_id FROM devices LIMIT 1),
                   'member', 1, 'active', created_at
            FROM channel_agents WHERE account_id = ?1";
        connection.execute(membership, [ACCOUNT]).unwrap();
        connection
            .execute("DELETE FROM device_org_grants", [])
            .unwrap();
        let other = Uuid::new_v4().to_string();
        let sql = "INSERT INTO organisations (org_id, name, created_at) VALUES (?1, 'Other', ?2)";
        connection.execute(sql, params![other, at]).unwrap();
        let add = |org_id: &str, state: &str| {
            let device_id = Uuid::new_v4().to_string();
            let sql = "INSERT INTO devices
                       (device_id, account_id, hostname_label, created_at, updated_at, last_seen_at)
                       VALUES (?1, ?2, 'synthetic', ?3, ?3, ?3)";
            connection
                .execute(sql, params![device_id, ACCOUNT, at])
                .unwrap();
            let sql = "INSERT INTO device_org_grants
                       (grant_id, device_id, org_id, account_id, state, created_at)
                       VALUES (?1, ?2, ?3, ?4, ?5, ?6)";
            let grant_id = Uuid::new_v4().to_string();
            connection
                .execute(
                    sql,
                    params![grant_id, device_id, org_id, ACCOUNT, state, at],
                )
                .unwrap();
            device_id
        };
        let mut expected = vec![add(&here, "active"), add(&here, "revoked")];
        add(&other, "active");
        let transaction = connection.unchecked_transaction().unwrap();
        let found = devices(&transaction, &channel_id, at).unwrap();
        let mut found: Vec<_> = found
            .iter()
            .map(|device| device["device_id"].as_str().unwrap().to_owned())
            .collect();
        found.sort();
        expected.sort();
        assert_eq!(found, expected);
    }

    /// Change a policy the way a person does: ask, approve, then ask again.
    fn approved_change(
        connection: &mut Connection,
        context: &AuthContext,
        input: &PolicyInput,
        now: SystemTime,
    ) -> Result<PolicyOutcome, AuthError> {
        let config = LifecycleConfig::default();
        let asked = policy_change(connection, context, input, now, &config);
        match approvals::record(connection, asked, now) {
            Err(AuthError::ApprovalRequired(request)) => {
                approvals::approve(connection, &request.approval_id, None, now).expect("approve");
                policy_change(connection, context, input, now, &config)
            }
            other => other,
        }
    }

    fn granted_policy(
        connection: &mut Connection,
        channel_id: &str,
        context: &AuthContext,
        now: SystemTime,
    ) -> String {
        let name: String = connection
            .query_row(
                "SELECT name FROM channels WHERE channel_id = ?1",
                params![channel_id],
                |row| row.get(0),
            )
            .expect("channel name");
        let phrase = policy_phrase(&name, channel_id, 86_400, "grant").expect("phrase");
        let input = PolicyInput {
            channel_id: channel_id.to_owned(),
            operation_id: Uuid::new_v4().to_string(),
            action: "grant".to_owned(),
            min_age_seconds: Some(86_400),
            max_batch_threads: Some(10),
            max_batch_bytes: Some(1_000_000),
            interval_seconds: Some(3_600),
            expires_in_seconds: Some(86_400),
            confirm: phrase.clone(),
        };
        approved_change(connection, context, &input, now).expect("grant");
        phrase
    }

    #[test]
    fn an_administrator_with_another_agent_still_qualifies() {
        let (mut connection, channel_id, org_id, _context, now) = fixture();
        let now_text = rfc3339_utc(now);
        connection
            .execute_batch(&format!(
                "UPDATE org_memberships SET role = 'member';
                 INSERT INTO channel_agents (agent_id, channel_id, account_id, state, created_at)
                 VALUES ('00000000-0000-4000-8000-000000000001', '{channel_id}', '{ACCOUNT}',
                         'active', '{now_text}');
                 UPDATE channel_memberships SET role = 'member';
                 INSERT INTO channel_memberships
                 (channel_id, agent_id, account_id, device_id, role, visible_from_seq, state,
                  joined_at)
                 VALUES ('{channel_id}', '00000000-0000-4000-8000-000000000001', '{ACCOUNT}',
                         '{DEVICE}', 'member', 1, 'active', '{now_text}');"
            ))
            .expect("a second agent");
        let agents: Vec<String> = connection
            .prepare("SELECT agent_id FROM channel_memberships")
            .expect("agents")
            .query_map([], |row| row.get(0))
            .expect("rows")
            .collect::<Result<_, _>>()
            .expect("ids");
        assert_eq!(agents.len(), 2);
        // Whichever of the two rows comes first, one administrator is enough.
        for admin in &agents {
            connection
                .execute(
                    "UPDATE channel_memberships
                     SET role = CASE agent_id WHEN ?1 THEN 'admin' ELSE 'member' END",
                    params![admin],
                )
                .expect("roles");
            let transaction = connection.transaction().expect("transaction");
            assert!(
                operator_qualifies(&transaction, &org_id, &channel_id, ACCOUNT).expect("qualifies")
            );
        }
    }

    #[test]
    fn a_policy_grant_requires_an_approval() {
        let (mut connection, channel_id, _, context, now) = fixture();
        let name: String = connection
            .query_row(
                "SELECT name FROM channels WHERE channel_id = ?1",
                params![channel_id],
                |row| row.get(0),
            )
            .expect("channel name");
        let phrase = policy_phrase(&name, &channel_id, 86_400, "grant").expect("phrase");
        let error = policy_change(
            &mut connection,
            &context,
            &PolicyInput {
                channel_id: channel_id.clone(),
                operation_id: Uuid::new_v4().to_string(),
                action: "grant".to_owned(),
                min_age_seconds: Some(86_400),
                max_batch_threads: Some(10),
                max_batch_bytes: Some(1_000_000),
                interval_seconds: Some(3_600),
                expires_in_seconds: Some(86_400),
                confirm: phrase,
            },
            now,
            &LifecycleConfig::default(),
        )
        .expect_err("approval required");
        assert_eq!(error.code(), "approval_required");
        let row: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM retention_policies WHERE channel_id = ?1",
                params![channel_id],
                |row| row.get(0),
            )
            .expect("policy count");
        assert_eq!(row, 0, "a refused grant writes no policy");
    }

    #[test]
    fn a_due_policy_pauses_when_its_grant_expires() {
        let (mut connection, channel_id, _, context, now) = fixture();
        granted_policy(&mut connection, &channel_id, &context, now);
        connection
            .execute(
                "UPDATE retention_policies SET expires_at = ?2, next_due_at = ?2
                 WHERE channel_id = ?1",
                params![channel_id, rfc3339_utc(now - Duration::from_secs(3_600))],
            )
            .expect("expired grant");
        let outcome = policy_run(
            &mut connection,
            &channel_id,
            now,
            &LifecycleConfig::default(),
            None,
        )
        .expect("run");
        assert_eq!(outcome, PolicyRunOutcome::Skipped);
        let (pause, last): (Option<String>, Option<String>) = connection
            .query_row(
                "SELECT pause_reason, last_outcome FROM retention_policies
                 WHERE channel_id = ?1",
                params![channel_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("policy");
        assert_eq!(pause.as_deref(), Some("grant_expired"));
        assert_eq!(last.as_deref(), Some("paused"));
        let jobs: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM trim_jobs WHERE channel_id = ?1",
                params![channel_id],
                |row| row.get(0),
            )
            .expect("jobs");
        assert_eq!(jobs, 0, "an expired grant creates no job");
        let pauses: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM retention_audit
                 WHERE channel_id = ?1 AND action = 'policy_pause'",
                params![channel_id],
                |row| row.get(0),
            )
            .expect("pause audit");
        assert_eq!(pauses, 1);
    }

    #[test]
    fn a_due_policy_pauses_when_the_grantor_is_revoked() {
        let (mut connection, channel_id, org_id, context, now) = fixture();
        granted_policy(&mut connection, &channel_id, &context, now);
        connection
            .execute(
                "UPDATE org_memberships SET state = 'disabled'
                 WHERE org_id = ?1 AND account_id = ?2",
                params![org_id, ACCOUNT],
            )
            .expect("revoke grantor");
        connection
            .execute(
                "UPDATE retention_policies SET next_due_at = ?2 WHERE channel_id = ?1",
                params![channel_id, rfc3339_utc(now - Duration::from_secs(3_600))],
            )
            .expect("due slot");
        let outcome = policy_run(
            &mut connection,
            &channel_id,
            now,
            &LifecycleConfig::default(),
            None,
        )
        .expect("run");
        assert_eq!(outcome, PolicyRunOutcome::Skipped);
        let pause: Option<String> = connection
            .query_row(
                "SELECT pause_reason FROM retention_policies WHERE channel_id = ?1",
                params![channel_id],
                |row| row.get(0),
            )
            .expect("policy");
        assert_eq!(pause.as_deref(), Some("operator_revoked"));
        let jobs: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM trim_jobs WHERE channel_id = ?1",
                params![channel_id],
                |row| row.get(0),
            )
            .expect("jobs");
        assert_eq!(jobs, 0, "a revoked grantor creates no job");
    }

    /// Finding 2: a running policy job whose grantor stops qualifying records
    /// the documented `operator_revoked` class, and the policy pauses with the
    /// same documented word.
    #[test]
    fn a_running_policy_job_records_the_documented_operator_revoked_class() {
        let (mut connection, channel_id, org_id, context, now) = fixture();
        let now_text = rfc3339_utc(now);
        granted_policy(&mut connection, &channel_id, &context, now);
        connection
            .execute(
                "INSERT INTO channel_lifecycle
                 (channel_id, phase, preview_revision, updated_at)
                 VALUES (?1, 'open', 0, ?2)",
                params![channel_id, now_text],
            )
            .expect("channel lifecycle");
        let job_id = Uuid::new_v4().to_string();
        insert_trim_job_from(
            &connection,
            &job_id,
            &channel_id,
            &org_id,
            "policy",
            "retiring",
            &now_text,
        );
        connection
            .execute(
                "UPDATE retention_policies SET last_job_id = ?2 WHERE channel_id = ?1",
                params![channel_id, job_id],
            )
            .expect("policy job");
        connection
            .execute(
                "INSERT INTO trim_items (job_id, thread_id, state) VALUES (?1, ?2, 'pending')",
                params![job_id, Uuid::new_v4().to_string()],
            )
            .expect("something to delete");
        connection
            .execute(
                "UPDATE org_memberships SET state = 'disabled'
                 WHERE org_id = ?1 AND account_id = ?2",
                params![org_id, ACCOUNT],
            )
            .expect("revoke grantor");
        let action = trim_step(&mut connection, &job_id, now, false, None).expect("step");
        assert_eq!(action, TrimStepAction::Failed);
        let (phase, outcome, error_class): (String, Option<String>, Option<String>) = connection
            .query_row(
                "SELECT phase, outcome, error_class FROM trim_jobs WHERE job_id = ?1",
                params![job_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("job");
        assert_eq!(phase, "failed");
        assert_eq!(outcome.as_deref(), Some("failed"));
        assert_eq!(error_class.as_deref(), Some("operator_revoked"));
        let pause: Option<String> = connection
            .query_row(
                "SELECT pause_reason FROM retention_policies WHERE channel_id = ?1",
                params![channel_id],
                |row| row.get(0),
            )
            .expect("policy");
        assert_eq!(pause.as_deref(), Some("operator_revoked"));
    }

    #[test]
    fn a_cancelled_policy_job_records_its_outcome_on_the_policy() {
        let (mut connection, channel_id, org_id, context, now) = fixture();
        granted_policy(&mut connection, &channel_id, &context, now);
        let job_id = Uuid::new_v4().to_string();
        insert_trim_job_from(
            &connection,
            &job_id,
            &channel_id,
            &org_id,
            "policy",
            "retiring",
            &rfc3339_utc(now),
        );
        connection
            .execute(
                "UPDATE retention_policies SET last_job_id = ?2, enabled = 1
                 WHERE channel_id = ?1",
                params![channel_id, job_id],
            )
            .expect("policy job");
        let outcome = trim_cancel(
            &mut connection,
            &context,
            &TrimCancelInput {
                job_id: job_id.clone(),
                operation_id: Uuid::new_v4().to_string(),
            },
            now,
            None,
        )
        .expect("cancel");
        assert_eq!(outcome.phase, "cancelled");
        let (last, pause, report): (Option<String>, Option<String>, String) = connection
            .query_row(
                "SELECT last_outcome, pause_reason, last_report_json
                 FROM retention_policies WHERE channel_id = ?1",
                params![channel_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("policy");
        assert_eq!(last.as_deref(), Some("cancelled"));
        assert_eq!(pause, None);
        assert!(
            report.contains("\"outcome\":\"cancelled\""),
            "the policy report carries the cancel outcome: {report}"
        );
        let audits: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM retention_audit
                 WHERE channel_id = ?1 AND action = 'trim_cancel'",
                params![channel_id],
                |row| row.get(0),
            )
            .expect("cancel audit");
        assert_eq!(audits, 1);
    }

    /// Finding 1 (pass 3): an update keeps the grantor, so when that grantor no
    /// longer qualifies the update is refused `operator_revoked` (S8-R4) and the
    /// administrator must issue a new grant, which records the new grantor.
    #[test]
    fn an_update_is_refused_when_the_grantor_is_revoked_and_a_new_grant_resumes() {
        let (mut connection, channel_id, org_id, context, now) = fixture();
        granted_policy(&mut connection, &channel_id, &context, now);
        connection
            .execute(
                "UPDATE org_memberships SET role = 'member'
                 WHERE org_id = ?1 AND account_id = ?2",
                params![org_id, ACCOUNT],
            )
            .expect("revoke the grantor's organisation admin role");
        connection
            .execute(
                "UPDATE channel_memberships SET role = 'member'
                 WHERE channel_id = ?1 AND account_id = ?2",
                params![channel_id, ACCOUNT],
            )
            .expect("revoke the grantor's channel admin role");
        let second = second_admin(&connection, &org_id, now);
        let name: String = connection
            .query_row(
                "SELECT name FROM channels WHERE channel_id = ?1",
                params![channel_id],
                |row| row.get(0),
            )
            .expect("channel name");
        let phrase = policy_phrase(&name, &channel_id, 86_400, "update").expect("phrase");
        let error = policy_change(
            &mut connection,
            &second,
            &PolicyInput {
                channel_id: channel_id.clone(),
                operation_id: Uuid::new_v4().to_string(),
                action: "update".to_owned(),
                min_age_seconds: Some(86_400),
                max_batch_threads: Some(20),
                max_batch_bytes: None,
                interval_seconds: Some(3_600),
                expires_in_seconds: None,
                confirm: phrase.clone(),
            },
            now,
            &LifecycleConfig::default(),
        )
        .expect_err("an update cannot resume a revoked grantor");
        match error {
            AuthError::RetentionBlocked { reason } => {
                assert_eq!(reason, "operator_revoked");
            }
            other => panic!("expected retention_blocked, got {other:?}"),
        }
        let (grantor, threads, pause): (String, i64, Option<String>) = connection
            .query_row(
                "SELECT granted_by_account_id, max_batch_threads, pause_reason
                 FROM retention_policies WHERE channel_id = ?1",
                params![channel_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("policy");
        assert_eq!(grantor, ACCOUNT, "a refused update changes nothing");
        assert_eq!(threads, 10);
        assert_eq!(pause, None);
        let updates: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM retention_audit
                 WHERE channel_id = ?1 AND action = 'policy_update'",
                params![channel_id],
                |row| row.get(0),
            )
            .expect("update audits");
        assert_eq!(updates, 0, "a refused update writes no audit row");

        // A grant from the second administrator resumes the policy and records
        // that administrator as the grantor.
        let outcome = approved_change(
            &mut connection,
            &second,
            &PolicyInput {
                channel_id: channel_id.clone(),
                operation_id: Uuid::new_v4().to_string(),
                action: "grant".to_owned(),
                min_age_seconds: Some(86_400),
                max_batch_threads: Some(20),
                max_batch_bytes: None,
                interval_seconds: Some(3_600),
                expires_in_seconds: Some(86_400),
                confirm: phrase,
            },
            now,
        )
        .expect("the new administrator grants");
        assert!(outcome.enabled);
        let (grantor, threads, pause): (String, i64, Option<String>) = connection
            .query_row(
                "SELECT granted_by_account_id, max_batch_threads, pause_reason
                 FROM retention_policies WHERE channel_id = ?1",
                params![channel_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("policy");
        assert_eq!(grantor, SECOND_ACCOUNT);
        assert_eq!(threads, 20);
        assert_eq!(pause, None);
        let grants: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM retention_audit
                 WHERE channel_id = ?1 AND action = 'policy_grant'",
                params![channel_id],
                |row| row.get(0),
            )
            .expect("grant audits");
        assert_eq!(grants, 2, "the new grant is audited");
    }

    /// Finding 2 (pass 3): grant and update keep the last run, job, outcome and
    /// report. A running policy job still records its cancellation, and a report
    /// present at a volume pause survives an update that clears the pause.
    #[test]
    fn an_update_keeps_the_last_report_and_a_running_policy_job() {
        let (mut connection, channel_id, org_id, context, now) = fixture();
        granted_policy(&mut connection, &channel_id, &context, now);
        let now_text = rfc3339_utc(now);
        // An empty run writes a content-free report with zero counts.
        connection
            .execute(
                "UPDATE retention_policies SET next_due_at = ?2
                 WHERE channel_id = ?1",
                params![channel_id, rfc3339_utc(now - Duration::from_secs(3_600))],
            )
            .expect("due slot");
        let outcome = policy_run(
            &mut connection,
            &channel_id,
            now,
            &LifecycleConfig::default(),
            None,
        )
        .expect("empty run");
        assert_eq!(
            outcome,
            PolicyRunOutcome::Created {
                job_id: String::new(),
                threads: 0,
                messages: 0,
                bytes: 0,
            }
        );
        let completed_report: String = connection
            .query_row(
                "SELECT last_report_json FROM retention_policies WHERE channel_id = ?1",
                params![channel_id],
                |row| row.get(0),
            )
            .expect("completed report");
        assert!(
            completed_report.contains("\"counts\""),
            "the empty run writes its report: {completed_report}"
        );

        // Two eligible threads exceed a one-thread batch, so the next run pauses.
        insert_old_status(&connection, &channel_id, 1);
        insert_old_status(&connection, &channel_id, 2);
        connection
            .execute(
                "UPDATE retention_policies
                 SET max_batch_threads = 1, next_due_at = ?2
                 WHERE channel_id = ?1",
                params![channel_id, rfc3339_utc(now - Duration::from_secs(3_600))],
            )
            .expect("volume fixture");
        let outcome = policy_run(
            &mut connection,
            &channel_id,
            now,
            &LifecycleConfig::default(),
            None,
        )
        .expect("volume run");
        assert_eq!(outcome, PolicyRunOutcome::Skipped);
        let (pause, last, report): (Option<String>, Option<String>, String) = connection
            .query_row(
                "SELECT pause_reason, last_outcome, last_report_json
                 FROM retention_policies WHERE channel_id = ?1",
                params![channel_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("paused policy");
        assert_eq!(pause.as_deref(), Some("volume_exceeded"));
        assert_eq!(last.as_deref(), Some("paused"));
        assert_eq!(
            report, completed_report,
            "a pause leaves the last content-free report in place"
        );

        // A policy job is running when the administrator updates the bounds.
        let job_id = Uuid::new_v4().to_string();
        insert_trim_job_from(
            &connection,
            &job_id,
            &channel_id,
            &org_id,
            "policy",
            "retiring",
            &now_text,
        );
        connection
            .execute(
                "UPDATE retention_policies SET last_job_id = ?2, last_run_at = ?3
                 WHERE channel_id = ?1",
                params![channel_id, job_id, now_text],
            )
            .expect("running policy job");
        let name: String = connection
            .query_row(
                "SELECT name FROM channels WHERE channel_id = ?1",
                params![channel_id],
                |row| row.get(0),
            )
            .expect("channel name");
        let phrase = policy_phrase(&name, &channel_id, 86_400, "update").expect("phrase");
        let outcome = approved_change(
            &mut connection,
            &context,
            &PolicyInput {
                channel_id: channel_id.clone(),
                operation_id: Uuid::new_v4().to_string(),
                action: "update".to_owned(),
                min_age_seconds: Some(86_400),
                max_batch_threads: Some(10),
                max_batch_bytes: None,
                interval_seconds: Some(3_600),
                expires_in_seconds: None,
                confirm: phrase,
            },
            now,
        )
        .expect("update");
        assert!(outcome.enabled);
        let (pause, last, report, last_job, last_run): (
            Option<String>,
            Option<String>,
            String,
            Option<String>,
            Option<String>,
        ) = connection
            .query_row(
                "SELECT pause_reason, last_outcome, last_report_json, last_job_id,
                        last_run_at
                 FROM retention_policies WHERE channel_id = ?1",
                params![channel_id],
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
            .expect("updated policy");
        assert_eq!(pause, None, "an update clears the pause");
        assert_eq!(last.as_deref(), Some("paused"), "the last outcome is kept");
        assert_eq!(report, completed_report, "the last report is kept");
        assert_eq!(
            last_job.as_deref(),
            Some(job_id.as_str()),
            "the job is kept"
        );
        assert_eq!(
            last_run.as_deref(),
            Some(now_text.as_str()),
            "the run is kept"
        );

        // The running job is cancelled and its outcome reaches the policy row.
        let outcome = trim_cancel(
            &mut connection,
            &context,
            &TrimCancelInput {
                job_id: job_id.clone(),
                operation_id: Uuid::new_v4().to_string(),
            },
            now,
            None,
        )
        .expect("cancel");
        assert_eq!(outcome.phase, "cancelled");
        let (last, pause, report): (Option<String>, Option<String>, String) = connection
            .query_row(
                "SELECT last_outcome, pause_reason, last_report_json
                 FROM retention_policies WHERE channel_id = ?1",
                params![channel_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("cancelled policy");
        assert_eq!(last.as_deref(), Some("cancelled"));
        assert_eq!(pause, None);
        assert!(
            report.contains("\"outcome\":\"cancelled\""),
            "the kept job records the cancellation report: {report}"
        );
    }

    fn step_to_end(connection: &mut Connection, job_id: &str, now: SystemTime) -> TrimStepAction {
        for _ in 0..20 {
            match trim_step(connection, job_id, now, false, None).expect("step") {
                TrimStepAction::Continue => {}
                TrimStepAction::ScanFiles { .. } => {
                    trim_scan_done(connection, job_id, &TrimScanReport::default(), now)
                        .expect("scan");
                }
                done => return done,
            }
        }
        panic!("the job never ended");
    }

    /// A trim that failed, another that finished, and a computer that already
    /// applied the second one's revision.
    #[test]
    fn a_trim_that_resumes_after_another_uses_a_new_revision() {
        let (mut connection, channel_id, org_id, context, now) = fixture();
        connection
            .execute(
                "INSERT INTO channel_lifecycle (channel_id, phase, updated_at)
                 VALUES (?1, 'open', '2026-01-01T00:00:00Z')
                 ON CONFLICT(channel_id) DO UPDATE SET phase = 'open'",
                params![channel_id],
            )
            .unwrap();
        for seq in 1..=3 {
            insert_old_status(&connection, &channel_id, seq);
        }
        let threads: Vec<String> = connection
            .prepare("SELECT thread_id FROM messages ORDER BY rowid")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let start = |connection: &Connection, threads: &[String], phase: &str| -> String {
            let job_id = Uuid::new_v4().to_string();
            let revision = connection
                .query_row(
                    "SELECT COALESCE((SELECT revision FROM channel_retention), 0)",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap();
            insert_trim_job(
                connection,
                &job_id,
                &channel_id,
                &org_id,
                phase,
                &rfc3339_utc(now),
            );
            connection
                .execute(
                    "UPDATE trim_jobs SET high_water_seq = 9, retention_revision = ?2
                     WHERE job_id = ?1",
                    params![job_id, revision],
                )
                .unwrap();
            for thread in threads {
                connection
                    .execute(
                        "INSERT INTO trim_items (job_id, thread_id, state) VALUES (?1, ?2, 'pending')",
                        params![job_id, thread],
                    )
                    .unwrap();
            }
            job_id
        };
        let first = start(&connection, &threads[..2], "failed");
        let second = start(&connection, &threads[2..], "requested");
        // The first waits while the second is running.
        assert_eq!(
            trim_step(&mut connection, &first, now, false, None),
            Ok(TrimStepAction::Failed)
        );
        assert_eq!(
            step_to_end(&mut connection, &second, now),
            TrimStepAction::Completed
        );
        let feed = |connection: &Connection, after| {
            retirements_feed(connection, &context, &channel_id, after, None).expect("feed")
        };
        let applied = feed(&connection, 0)["retention_revision"].as_i64().unwrap();
        assert_eq!(
            step_to_end(&mut connection, &first, now),
            TrimStepAction::Completed
        );
        let later = feed(&connection, applied);
        assert_eq!(later["retention_revision"].as_i64(), Some(applied + 1));
        assert_eq!(
            later["records"].as_array().map(Vec::len),
            Some(2),
            "the computer learns about both threads: {later}"
        );
        // One that is cancelled halfway tells about what it already deleted.
        let head: i64 = connection
            .query_row("SELECT head_seq FROM channels", [], |row| row.get(0))
            .unwrap();
        insert_old_status(&connection, &channel_id, head + 1);
        let thread: String = connection
            .query_row("SELECT thread_id FROM messages", [], |row| row.get(0))
            .unwrap();
        let halfway = start(&connection, &[thread], "requested");
        for _ in 0..2 {
            let step = trim_step(&mut connection, &halfway, now, false, None);
            assert_eq!(step, Ok(TrimStepAction::Continue));
        }
        let hub = StreamHub::new();
        let mut hints = hub.subscribe(&context.org.org_id);
        let cancel = TrimCancelInput {
            job_id: halfway,
            operation_id: Uuid::new_v4().to_string(),
        };
        let cancelled = trim_cancel(&mut connection, &context, &cancel, now, Some(&hub));
        assert_eq!(cancelled.expect("cancel").committed.messages, 1);
        assert_eq!(
            hints.try_recv().map(|hint| hint.channel_id),
            Ok(channel_id.clone())
        );
        let last = feed(&connection, applied + 1);
        assert_eq!(last["retention_revision"].as_i64(), Some(applied + 2));
        assert_eq!(
            last["complete_through_revision"].as_i64(),
            Some(applied + 2)
        );
        assert_eq!(last["records"].as_array().map(Vec::len), Some(1));
        // So does one that fails halfway, once, and it can still finish later.
        let head: i64 = connection
            .query_row("SELECT head_seq FROM channels", [], |row| row.get(0))
            .unwrap();
        insert_old_status(&connection, &channel_id, head + 1);
        let thread: String = connection
            .query_row("SELECT thread_id FROM messages", [], |row| row.get(0))
            .unwrap();
        let broken = start(&connection, &[thread], "requested");
        for _ in 0..2 {
            let step = trim_step(&mut connection, &broken, now, false, None);
            assert_eq!(step, Ok(TrimStepAction::Continue));
        }
        for _ in 0..2 {
            let report = json!({"live_rows": null});
            trim_fail(
                &mut connection,
                &broken,
                "step_failed",
                &report,
                now,
                Some(&hub),
            )
            .expect("fail");
        }
        assert!(hints.try_recv().is_ok());
        assert!(hints.try_recv().is_err(), "it is told once");
        let last = feed(&connection, applied + 2);
        assert_eq!(
            last["complete_through_revision"].as_i64(),
            Some(applied + 3)
        );
        assert_eq!(last["records"].as_array().map(Vec::len), Some(1));
        assert_eq!(
            step_to_end(&mut connection, &broken, now),
            TrimStepAction::Completed
        );
        // One approved before the channel was archived and restored removes nothing more.
        let head: i64 = connection
            .query_row("SELECT head_seq FROM channels", [], |row| row.get(0))
            .unwrap();
        insert_old_status(&connection, &channel_id, head + 1);
        let thread: String = connection
            .query_row("SELECT thread_id FROM messages", [], |row| row.get(0))
            .unwrap();
        let stale = start(&connection, &[thread], "failed");
        connection
            .execute("UPDATE channels SET generation = generation + 1", [])
            .unwrap();
        assert_eq!(
            step_to_end(&mut connection, &stale, now),
            TrimStepAction::Completed
        );
        let left: i64 = connection
            .query_row("SELECT count(*) FROM messages", [], |row| row.get(0))
            .unwrap();
        assert_eq!(left, 1);
    }

    #[test]
    fn an_approval_covers_only_the_end_date_that_was_shown() {
        let (mut connection, channel_id, _, context, now) = fixture();
        granted_policy(&mut connection, &channel_id, &context, now);
        let config = LifecycleConfig::default();
        let name: String = connection
            .query_row("SELECT name FROM channels", [], |row| row.get(0))
            .unwrap();
        let update = |min_age: Option<i64>, age: i64, expires: Option<i64>| PolicyInput {
            channel_id: channel_id.clone(),
            operation_id: Uuid::new_v4().to_string(),
            action: "update".to_owned(),
            min_age_seconds: min_age,
            max_batch_threads: None,
            max_batch_bytes: None,
            interval_seconds: None,
            expires_in_seconds: expires,
            confirm: policy_phrase(&name, &channel_id, age, "update").expect("phrase"),
        };
        let ask = |connection: &mut Connection, input: &PolicyInput, now| {
            let asked = policy_change(connection, &context, input, now, &config);
            match approvals::record(connection, asked, now) {
                Err(AuthError::ApprovalRequired(request)) => *request,
                other => panic!("no approval was needed: {other:?}"),
            }
        };
        // Someone extends the policy between the approval and the change.
        let shorter = update(Some(172_800), 172_800, None);
        let request = ask(&mut connection, &shorter, now);
        approvals::approve(&mut connection, &request.approval_id, None, now).unwrap();
        let longer = update(None, 86_400, Some(864_000));
        approved_change(&mut connection, &context, &longer, now).expect("extended");
        let again = policy_change(&mut connection, &context, &shorter, now, &config);
        assert_eq!(again.expect_err("asks again").code(), "approval_required");

        // A new end date is the one on the page, however late it is applied.
        let dated = update(None, 86_400, Some(432_000));
        let request = ask(&mut connection, &dated, now);
        approvals::approve(&mut connection, &request.approval_id, None, now).unwrap();
        let later = now + Duration::from_secs(300);
        let outcome = policy_change(&mut connection, &context, &dated, later, &config).unwrap();
        assert_eq!(
            Some(outcome.expires_at.as_str()),
            request.summary["expires_at"].as_str()
        );
        let stored: String = connection
            .query_row("SELECT expires_at FROM retention_policies", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(stored, outcome.expires_at);
    }

    /// Ending a policy ends its job as well, and also one that has failed and
    /// waits to be tried again can be stopped.
    #[test]
    fn a_job_removes_nothing_more_once_its_policy_has_ended() {
        for change in [
            "UPDATE retention_policies SET enabled = 0, revoked_at = granted_at",
            "UPDATE retention_policies SET granted_at = '2099-01-01T00:00:00.000Z'",
            "DELETE FROM retention_policies",
            // A longer age protects what the job had found.
            "UPDATE retention_policies SET min_age_seconds = 3000000000",
            "UPDATE retention_policies SET expires_at = granted_at",
        ] {
            let (mut connection, channel_id, org_id, context, now) = fixture();
            granted_policy(&mut connection, &channel_id, &context, now);
            let now_text = rfc3339_utc(now);
            let job_id = Uuid::new_v4().to_string();
            connection
                .execute(
                    "INSERT INTO channel_lifecycle
                     (channel_id, phase, preview_revision, updated_at)
                     VALUES (?1, 'open', 0, ?2)",
                    params![channel_id, now_text],
                )
                .expect("lifecycle");
            insert_trim_job_from(
                &connection,
                &job_id,
                &channel_id,
                &org_id,
                "policy",
                "retiring",
                &now_text,
            );
            connection
                .execute(
                    "INSERT INTO trim_items (job_id, thread_id, state) VALUES (?1, ?2, 'pending')",
                    params![job_id, Uuid::new_v4().to_string()],
                )
                .expect("item");
            connection.execute(change, []).expect("change");
            step_to_end(&mut connection, &job_id, now);
            let reason: String = connection
                .query_row("SELECT state || ' ' || reason FROM trim_items", [], |row| {
                    row.get(0)
                })
                .expect("item");
            assert_eq!(reason, "skipped policy_ended", "{change}");
            // Nor does the end of its job let a paused policy go on.
            connection
                .execute(
                    "UPDATE retention_policies SET last_job_id = ?1, pause_reason = 'restored'",
                    params![job_id],
                )
                .expect("pause");
            let transaction = connection.transaction().expect("transaction");
            let job = load_trim_job(&transaction, &job_id).expect("job");
            record_policy_job_outcome(&transaction, &job, "completed", "{}", None, &now_text)
                .expect("outcome");
            let ended: i64 = transaction
                .query_row(
                    "SELECT count(*) FROM retention_policies WHERE pause_reason IS NULL",
                    [],
                    |row| row.get(0),
                )
                .expect("policy");
            assert_eq!(ended, 0, "{change}");
            transaction.commit().expect("commit");
        }
    }

    /// The rights of whoever approved it come back, but not the approval.
    #[test]
    fn a_job_removes_nothing_more_once_its_grantor_lost_their_rights() {
        for source in ["policy", "operator"] {
            let (mut connection, channel_id, org_id, context, now) = fixture();
            granted_policy(&mut connection, &channel_id, &context, now);
            let now_text = rfc3339_utc(now);
            let job_id = Uuid::new_v4().to_string();
            connection
                .execute(
                    "INSERT INTO channel_lifecycle
                     (channel_id, phase, preview_revision, updated_at)
                     VALUES (?1, 'open', 0, ?2)",
                    params![channel_id, now_text],
                )
                .expect("lifecycle");
            insert_trim_job_from(
                &connection,
                &job_id,
                &channel_id,
                &org_id,
                source,
                "retiring",
                &now_text,
            );
            connection
                .execute(
                    "INSERT INTO trim_items (job_id, thread_id, state) VALUES (?1, ?2, 'pending')",
                    params![job_id, Uuid::new_v4().to_string()],
                )
                .expect("item");
            let member = |connection: &Connection, state: &str| {
                connection
                    .execute("UPDATE org_memberships SET state = ?1", params![state])
                    .expect("member");
            };
            // Somebody else granted a policy since. The old job does not end it.
            connection
                .execute(
                    "UPDATE retention_policies SET last_job_id = ?1, granted_at = ?2",
                    params![job_id, rfc3339_utc(now + Duration::from_secs(60))],
                )
                .expect("a newer grant");
            member(&connection, "disabled");
            let step = trim_step(&mut connection, &job_id, now, false, None).expect("step");
            assert_eq!(step, TrimStepAction::Failed);
            let paused: i64 = connection
                .query_row(
                    "SELECT (SELECT count(*) FROM retention_policies
                             WHERE pause_reason IS NOT NULL)
                          + (SELECT count(*) FROM retention_audit
                             WHERE action = 'policy_pause')",
                    [],
                    |row| row.get(0),
                )
                .expect("policy");
            assert_eq!(paused, 0, "{source}");
            // What is left deletes nothing, so it needs nobody's rights.
            let step = trim_step(&mut connection, &job_id, now, false, None).expect("step");
            assert_ne!(step, TrimStepAction::Failed, "{source}");
            let step = trim_step(&mut connection, &job_id, now, false, None).expect("step");
            assert_ne!(step, TrimStepAction::Failed, "{source}");
            step_to_end(&mut connection, &job_id, now);
            let reason: String = connection
                .query_row("SELECT state || ' ' || reason FROM trim_items", [], |row| {
                    row.get(0)
                })
                .expect("item");
            assert_eq!(reason, "skipped operator_revoked", "{source}");
        }
    }

    #[test]
    fn a_failed_trim_can_be_cancelled_before_it_is_tried_again() {
        let (mut connection, channel_id, org_id, context, now) = fixture();
        let now_text = rfc3339_utc(now);
        for (class, expected) in [("step_failed", true), ("restore_superseded", false)] {
            let job_id = Uuid::new_v4().to_string();
            insert_trim_job(
                &connection,
                &job_id,
                &channel_id,
                &org_id,
                "failed",
                &now_text,
            );
            connection
                .execute(
                    "UPDATE trim_jobs SET error_class = ?2, outcome = 'failed', completed_at = ?3
                     WHERE job_id = ?1",
                    params![job_id, class, now_text],
                )
                .expect("failed");
            let input = TrimCancelInput {
                job_id: job_id.clone(),
                operation_id: Uuid::new_v4().to_string(),
            };
            let cancelled = trim_cancel(&mut connection, &context, &input, now, None);
            assert_eq!(cancelled.is_ok(), expected, "{class}: {cancelled:?}");
        }
    }

    #[test]
    fn a_removed_file_leaves_neither_its_name_nor_its_checksum() {
        let (mut connection, channel_id, org_id, _, now) = fixture();
        let now_text = rfc3339_utc(now);
        let directory = tempfile::tempdir().expect("directory");
        let job_id = Uuid::new_v4().to_string();
        insert_trim_job(
            &connection,
            &job_id,
            &channel_id,
            &org_id,
            "reclaiming",
            &now_text,
        );
        let blob = retired_blob_fixture(
            &connection,
            directory.path(),
            &channel_id,
            &org_id,
            &job_id,
            &now_text,
        );
        let report = TrimFileReport {
            handled: vec![blob],
            removed: 1,
            bytes: 4,
            ..TrimFileReport::default()
        };
        trim_files_done(&mut connection, &job_id, &report, now).expect("files");
        let left: (String, String) = connection
            .query_row("SELECT name, sha256 FROM uploads", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .expect("upload");
        assert_eq!(left, ("deleted".to_owned(), "0".repeat(64)));
    }

    /// An action whose outcome a person settled no longer keeps its thread or
    /// inflates `active_effects` (3SM41-002).
    #[test]
    fn a_settled_action_does_not_protect_a_thread() {
        for source in [
            include_str!("retention.rs"),
            include_str!("../retention.rs"),
        ] {
            let production = source.split("#[cfg(test)]").next().expect("code");
            for (at, _) in production.match_indices("phase = 'uncertain'") {
                assert!(
                    production[at..].starts_with("phase = 'uncertain' AND resolution IS NULL"),
                    "{}",
                    &production[at..at + 60]
                );
            }
            for (at, _) in production.match_indices("phase IN ('intent', 'started', 'uncertain')") {
                let window = &production[at..(at + 90).min(production.len())];
                assert!(
                    window.contains("AND resolution IS NULL"),
                    "claim_effects query matching 'uncertain' must filter resolution IS NULL: {window}"
                );
            }
        }
    }

    #[test]
    fn cycle40_trim_indexes_and_reader_prepare_regressions() {
        let (mut connection, channel_id, org_id, context, now) = fixture();
        let now_text = rfc3339_utc(now);

        // ARCH40-001: message_retirements_by_job and uploads_retired_pending
        // are used by EXPLAIN QUERY PLAN (no full table SCAN on message_retirements
        // or blobs).
        let plan = |conn: &Connection, sql: &str| -> String {
            let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            let rows: Vec<String> = stmt
                .query_map([], |row| row.get::<_, String>(3))
                .unwrap()
                .map(Result::unwrap)
                .collect();
            rows.join(" | ")
        };
        let p_job = plan(
            &connection,
            "SELECT COUNT(*) FROM message_retirements WHERE job_id = '00000000-0000-4000-8000-000000000001'",
        );
        assert!(
            p_job.contains("message_retirements_by_job"),
            "expected message_retirements_by_job index: {p_job}"
        );
        let p_reclaim = plan(
            &connection,
            "SELECT DISTINCT b.blob_id, b.size_bytes
             FROM uploads u INDEXED BY uploads_retired_pending
             JOIN blobs b ON b.channel_id = u.channel_id AND b.blob_id = u.blob_id
             JOIN message_retirements r ON r.channel_id = u.channel_id AND r.message_id = u.message_id
             WHERE u.channel_id = 'c' AND u.state = 'complete' AND u.retired_at IS NOT NULL
               AND u.blob_id IS NOT NULL
               AND NOT EXISTS (SELECT 1 FROM message_attachments a WHERE a.channel_id = b.channel_id AND a.blob_id = b.blob_id)
             ORDER BY b.blob_id LIMIT 100",
        );
        assert!(
            p_reclaim.contains("uploads_retired_pending") && !p_reclaim.contains("SCAN blobs"),
            "expected uploads_retired_pending without SCAN blobs: {p_reclaim}"
        );

        // ARCH40-002 part A: full-channel load_input(..., None) uses message_receipts
        // join rather than scanning all events with json_extract.
        let old_at = rfc3339_utc(now - Duration::from_secs(10 * 86_400));
        let msg_id = Uuid::new_v4().to_string();
        let ev_id = Uuid::new_v4().to_string();
        let seq: i64 = connection
            .query_row(
                "SELECT head_seq + 1 FROM channels WHERE channel_id = ?1",
                params![&channel_id],
                |row| row.get(0),
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO events (channel_id, seq, event_id, kind, payload, created_at, actor_account_id)
                 VALUES (?1, ?2, ?3, 'message_published', ?4, ?5, ?6)",
                params![
                    &channel_id,
                    seq,
                    &ev_id,
                    json!({"message_id": msg_id}).to_string(),
                    &old_at,
                    ACCOUNT
                ],
            )
            .unwrap();
        connection
            .execute(
                "UPDATE channels SET head_seq = ?2 WHERE channel_id = ?1",
                params![&channel_id, seq],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  kind, subject, body, requires_response, created_at)
                 VALUES (?1, ?2, ?2, NULL, ?3, 'status', 'done', 'ok', 0, ?4)",
                params![&channel_id, &msg_id, AGENT, &old_at],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO message_receipts
                 (channel_id, sender_agent_id, operation_id, digest, message_id, seq, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    &channel_id,
                    AGENT,
                    Uuid::new_v4().to_string(),
                    "0".repeat(64),
                    &msg_id,
                    seq,
                    &old_at
                ],
            )
            .unwrap();
        let p_receipt = plan(
            &connection,
            "SELECT m.message_id, e.seq, e.actor_account_id
             FROM messages m CROSS JOIN message_receipts r
             CROSS JOIN events e
                  ON e.channel_id = r.channel_id AND e.seq = r.seq AND e.kind = 'message_published'
             WHERE r.channel_id = m.channel_id AND r.message_id = m.message_id
               AND m.channel_id = 'c' AND NULL IS NULL AND e.seq <= 10",
        );
        assert!(
            !p_receipt.contains("SCAN events"),
            "full-channel receipt join must not SCAN events: {p_receipt}"
        );

        // ARCH40-002 part B: prepare_preview -> preview_with_prepared,
        // prepare_trim_request -> trim_request_with_prepared, and stale ChannelStamp
        // fallback when a concurrent mutation lands between reader and writer.
        let settings = LifecycleConfig::default();
        let empty_input = HistoryPreviewInput {
            channel_id: channel_id.clone(),
            scope: "server".to_owned(),
            before: Some("1970-01-01T00:00:01Z".to_owned()),
            older_than_seconds: None,
        };
        let empty_prep = prepare_preview(&connection, &context, &empty_input, now, &settings, None)
            .expect("empty");
        assert!(
            matches!(empty_prep, PreviewPreparation::Empty(ref v) if v["empty"] == true),
            "empty preview must short-circuit on reader without writer: {empty_prep:?}"
        );

        let full_input = HistoryPreviewInput {
            channel_id: channel_id.clone(),
            scope: "server".to_owned(),
            before: None,
            older_than_seconds: Some(86_400),
        };
        let prepared =
            match prepare_preview(&connection, &context, &full_input, now, &settings, None)
                .expect("prepare")
            {
                PreviewPreparation::Ready(prepared) => *prepared,
                other => panic!("expected Ready, got {other:?}"),
            };
        let mut forged = prepared.clone();
        let forged_digest = "f".repeat(64);
        forged.result.digest = forged_digest.clone();
        // When stamp matches, writer uses the precomputed reader result (proving
        // it did not re-run load_input inside BEGIN IMMEDIATE).
        let fast = preview_with_prepared(
            &mut connection,
            &context,
            &full_input,
            now,
            &settings,
            Some(forged.clone()),
            None,
        )
        .expect("fast preview");
        assert_eq!(fast["digest"].as_str(), Some(forged_digest.as_str()));
        // When the channel mutates concurrently (stamp mismatch), writer safely
        // falls back and recomputes the true digest.
        let mut stale_prep = forged;
        stale_prep.stamp.as_mut().expect("stamp").digest[0] ^= 0xff;
        let recomputed = preview_with_prepared(
            &mut connection,
            &context,
            &full_input,
            now,
            &settings,
            Some(stale_prep),
            None,
        )
        .expect("fallback preview");
        assert_eq!(
            recomputed["digest"].as_str(),
            Some(prepared.result.digest.as_str())
        );

        // Policy prepare + commit fast path.
        let policy_due = rfc3339_utc(now - Duration::from_secs(60));
        let policy_exp = rfc3339_utc(now + Duration::from_secs(86_400));
        connection
            .execute(
                "INSERT INTO retention_policies
                 (channel_id, org_id, enabled, min_age_seconds, max_batch_threads,
                  max_batch_bytes, interval_seconds, granted_by_account_id, granted_at,
                  expires_at, next_due_at, last_report_json, updated_at)
                 VALUES (?1, ?2, 1, 86400, 100, 1048576, 3600, ?3, ?4, ?5, ?6, '{}', ?4)",
                params![
                    &channel_id,
                    &org_id,
                    ACCOUNT,
                    &now_text,
                    &policy_exp,
                    &policy_due
                ],
            )
            .unwrap();
        let prep_policy = prepare_policy_run(&connection, &channel_id, now, &settings, None)
            .expect("prepare policy")
            .expect("some prepared policy");
        let outcome = policy_run_with_prepared(
            &mut connection,
            &channel_id,
            now,
            &settings,
            None,
            Some(prep_policy),
            None,
        )
        .expect("policy commit");
        assert!(matches!(
            outcome,
            PolicyRunOutcome::Created { threads: 1, .. }
        ));
    }

    #[test]
    fn cycle41_retention_stamp_and_active_effects_regressions() {
        let (mut connection, channel_id, _org_id, context, now) = fixture();
        let now_text = rfc3339_utc(now);
        let old_at = rfc3339_utc(now - Duration::from_secs(10 * 86_400));
        let settings = LifecycleConfig::default();

        let add_thread = |conn: &Connection, subject: &str| -> String {
            let msg_id = Uuid::new_v4().to_string();
            let ev_id = Uuid::new_v4().to_string();
            let seq: i64 = conn
                .query_row(
                    "SELECT head_seq + 1 FROM channels WHERE channel_id = ?1",
                    params![&channel_id],
                    |row| row.get(0),
                )
                .unwrap();
            conn.execute(
                "INSERT INTO events (channel_id, seq, event_id, kind, payload, created_at, actor_account_id)
                 VALUES (?1, ?2, ?3, 'message_published', ?4, ?5, ?6)",
                params![
                    &channel_id,
                    seq,
                    &ev_id,
                    json!({"message_id": msg_id}).to_string(),
                    &old_at,
                    ACCOUNT
                ],
            )
            .unwrap();
            conn.execute(
                "UPDATE channels SET head_seq = ?2 WHERE channel_id = ?1",
                params![&channel_id, seq],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  kind, requires_response, subject, body, created_at)
                 VALUES (?1, ?2, ?2, NULL, ?3, 'status', 0, ?4, 'body', ?5)",
                params![&channel_id, &msg_id, AGENT, subject, &old_at],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO message_receipts
                 (channel_id, sender_agent_id, operation_id, message_id, digest, seq, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?7, ?5, ?6)",
                params![
                    &channel_id,
                    AGENT,
                    Uuid::new_v4().to_string(),
                    &msg_id,
                    seq,
                    &old_at,
                    "d".repeat(64),
                ],
            )
            .unwrap();
            msg_id
        };

        let t1 = add_thread(&connection, "t1");
        let t2 = add_thread(&connection, "t2");
        let t3 = add_thread(&connection, "t3");
        let t4 = add_thread(&connection, "t4");

        // 3SM41-002: resolved uncertain effect must NOT inflate counts.active_effects.
        let eff_id = Uuid::new_v4().to_string();
        let lease_id = "00000000-0000-4000-8000-000000000001";
        let session_id = Uuid::new_v4().to_string();
        let exp = rfc3339_utc(now + Duration::from_secs(3600));
        connection
            .execute(
                "INSERT INTO agent_sessions
                 (session_id, org_id, channel_id, agent_id, account_id, device_id,
                  hostname_label, started_at, last_seen)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'host', ?7, ?7)",
                params![
                    &session_id,
                    &_org_id,
                    &channel_id,
                    AGENT,
                    ACCOUNT,
                    DEVICE,
                    &now_text
                ],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO claims
                 (channel_id, message_id, lease_id, holder_agent_id, session_id,
                  device_id, fencing, state, granted_at, expires_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, 'released', ?7, ?8)",
                params![
                    &channel_id,
                    &t1,
                    lease_id,
                    AGENT,
                    &session_id,
                    DEVICE,
                    &now_text,
                    &exp
                ],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO claim_effects
                 (channel_id, message_id, effect_id, lease_id, fencing, holder_agent_id,
                  effect_ref, phase, resolution, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 1, ?5, 'ref-1', 'uncertain', NULL, ?6, ?6)",
                params![&channel_id, &t1, &eff_id, lease_id, AGENT, &now_text],
            )
            .unwrap();
        let preview_input = HistoryPreviewInput {
            channel_id: channel_id.clone(),
            scope: "server".to_owned(),
            before: None,
            older_than_seconds: Some(86_400),
        };
        let p_before = preview(&mut connection, &context, &preview_input, now, &settings).unwrap();
        assert_eq!(p_before["active_effects"].as_i64(), Some(1));
        connection
            .execute(
                "UPDATE claim_effects
                 SET resolution = 'completed',
                     resolved_by_agent_id = ?2,
                     resolved_by_account_id = ?3,
                     resolved_at = ?4
                 WHERE effect_id = ?1",
                params![&eff_id, AGENT, ACCOUNT, &now_text],
            )
            .unwrap();
        let p_after = preview(&mut connection, &context, &preview_input, now, &settings).unwrap();
        assert_eq!(
            p_after["active_effects"].as_i64(),
            Some(0),
            "resolved uncertain effect must not be counted in active_effects"
        );

        // 4SS41-001 / 3SM41-001 / ARCH41-001 (a): interior active-claim swap
        // between prepare_trim_request and trim_request_with_prepared MUST
        // invalidate ChannelStamp and return StalePreview("candidate_changed").
        let l_min = "00000000-0000-4000-8000-000000000010";
        let l_mid = "00000000-0000-4000-8000-555555555555";
        let l_new = "00000000-0000-4000-8000-777777777777";
        let l_max = "00000000-0000-4000-8000-ffffffffffff";
        for (msg, lid) in [(&t1, l_min), (&t2, l_mid), (&t3, l_max)] {
            connection
                .execute(
                    "INSERT INTO claims
                     (channel_id, message_id, lease_id, holder_agent_id, session_id,
                      device_id, fencing, state, granted_at, expires_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, 'active', ?7, ?8)",
                    params![
                        &channel_id,
                        msg,
                        lid,
                        AGENT,
                        &session_id,
                        DEVICE,
                        &now_text,
                        &exp
                    ],
                )
                .unwrap();
        }
        let ticket = preview(&mut connection, &context, &preview_input, now, &settings).unwrap();
        let preview_id = ticket["preview_id"].as_str().unwrap().to_owned();
        let phrase = ticket["phrase"].as_str().unwrap().to_owned();
        let trim_in = TrimRequest {
            channel_id: channel_id.clone(),
            operation_id: Uuid::new_v4().to_string(),
            preview_id: preview_id.clone(),
            confirm: phrase,
        };
        let prepared_trim =
            prepare_trim_request(&connection, &context, &trim_in, now, &settings, None)
                .unwrap()
                .expect("prepared trim");
        // Release l_mid on t2 and claim eligible t4 with l_new (l_min < l_new < l_max,
        // same COUNT=3, SUM(fencing)=3, MIN=l_min, MAX=l_max).
        connection
            .execute(
                "UPDATE claims SET state = 'released' WHERE lease_id = ?1",
                params![l_mid],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO claims
                 (channel_id, message_id, lease_id, holder_agent_id, session_id,
                  device_id, fencing, state, granted_at, expires_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, 'active', ?7, ?8)",
                params![
                    &channel_id,
                    &t4,
                    l_new,
                    AGENT,
                    &session_id,
                    DEVICE,
                    &now_text,
                    &exp
                ],
            )
            .unwrap();
        let trim_err = trim_request_with_prepared(
            &mut connection,
            &context,
            &trim_in,
            now,
            &settings,
            None,
            Some(prepared_trim),
            None,
        )
        .expect_err("interior claim swap must invalidate prepared trim");
        assert!(
            matches!(
                trim_err,
                AuthError::StalePreview {
                    reason: "candidate_changed"
                }
            ),
            "expected candidate_changed, got {trim_err:?}"
        );

        // 4SS41-001 / 3SM41-001 / ARCH41-001 (b): writer_epoch fast path reuses
        // prepared preview when unchanged and recomputes when writer_epoch advances;
        // devices are always computed fresh inside preview_with_prepared.
        let fixed_input = HistoryPreviewInput {
            channel_id: channel_id.clone(),
            scope: "server".to_owned(),
            before: Some(rfc3339_utc(now - Duration::from_secs(86_400))),
            older_than_seconds: None,
        };
        let mut epoch_prep = match prepare_preview(
            &connection,
            &context,
            &fixed_input,
            now,
            &settings,
            Some(10),
        )
        .unwrap()
        {
            PreviewPreparation::Ready(p) => *p,
            other => panic!("expected Ready, got {other:?}"),
        };
        let real_digest = epoch_prep.result.digest.clone();
        epoch_prep.result.digest = "e".repeat(64);
        let epoch_atomic = std::sync::atomic::AtomicU64::new(10);
        let mut last_dv: i64 = connection
            .pragma_query_value(None, "data_version", |row| row.get(0))
            .unwrap();
        let fast = preview_with_prepared(
            &mut connection,
            &context,
            &fixed_input,
            now,
            &settings,
            Some(epoch_prep.clone()),
            Some(WriterEpochGuard {
                epoch: &epoch_atomic,
                last_data_version: &mut last_dv,
            }),
        )
        .unwrap();
        assert_eq!(fast["digest"].as_str(), Some("e".repeat(64).as_str()));
        epoch_atomic.store(11, std::sync::atomic::Ordering::Release);
        let recomputed = preview_with_prepared(
            &mut connection,
            &context,
            &fixed_input,
            now,
            &settings,
            Some(epoch_prep),
            Some(WriterEpochGuard {
                epoch: &epoch_atomic,
                last_data_version: &mut last_dv,
            }),
        )
        .unwrap();
        assert_eq!(recomputed["digest"].as_str(), Some(real_digest.as_str()));

        // Same-second trim_jobs checkpoint update (simulating retire_batch)
        // invalidates ChannelStamp on direct-Connection callers.
        let job_id = Uuid::new_v4().to_string();
        let org_id: String = connection
            .query_row(
                "SELECT org_id FROM channels WHERE channel_id = ?1",
                params![&channel_id],
                |row| row.get(0),
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO trim_jobs
                 (job_id, channel_id, org_id, source, actor_account_id, generation,
                  retention_revision, cutoff, high_water_seq, eligible_digest, phase,
                  checkpoint_json, counts_json, report_json, created_at, updated_at)
                 VALUES (?1, ?2, ?3, 'operator', ?4, 1, 0, ?5, 1, ?6, 'retiring',
                         '{\"step\":1}', '{}', '{}', ?7, ?7)",
                params![
                    &job_id,
                    &channel_id,
                    &org_id,
                    ACCOUNT,
                    &now_text,
                    "a".repeat(64),
                    &now_text
                ],
            )
            .unwrap();
        let direct_prep =
            match prepare_preview(&connection, &context, &fixed_input, now, &settings, None)
                .unwrap()
            {
                PreviewPreparation::Ready(p) => *p,
                other => panic!("expected Ready, got {other:?}"),
            };
        let mut direct_forged = direct_prep.clone();
        direct_forged.result.digest = "d".repeat(64);
        connection
            .execute(
                "UPDATE trim_jobs SET checkpoint_json = '{\"step\":2}' WHERE job_id = ?1",
                params![&job_id],
            )
            .unwrap();
        let after_update = preview_with_prepared(
            &mut connection,
            &context,
            &fixed_input,
            now,
            &settings,
            Some(direct_forged),
            None,
        )
        .unwrap();
        assert_ne!(
            after_update["digest"].as_str(),
            Some("d".repeat(64).as_str()),
            "same-second trim_jobs checkpoint update must invalidate direct ChannelStamp"
        );
    }

    #[test]
    fn cycle42_cross_process_data_version_invalidates_prepared() {
        // 4SS42-001 / CLI42-001: an out-of-process SQLite commit (e.g.
        // `postquay server remove` or `server key revoke`) changes PRAGMA
        // data_version without touching postquay serve's in-process
        // write_epoch; WriterEpochGuard must detect it inside BEGIN IMMEDIATE
        // and invalidate stale WAL-reader preparations.
        let (dir, db_path, mut writer) = temp_database();
        let _keep = dir;
        let channel_id = fixture_channel(&writer);
        let org_id: String = writer
            .query_row(
                "SELECT org_id FROM channels WHERE channel_id = ?1",
                params![&channel_id],
                |row| row.get(0),
            )
            .expect("org");
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_760_000_000);
        let now_text = rfc3339_utc(now);
        let authenticated = rfc3339_utc(now - Duration::from_secs(60));
        let old_time = rfc3339_utc(now - Duration::from_secs(10 * 86_400));
        let exp = rfc3339_utc(now + Duration::from_secs(3600));
        let settings = LifecycleConfig::default();

        writer
            .execute_batch(&format!(
                "INSERT INTO accounts (account_id, issuer, subject, username, created_at, updated_at)
                 VALUES ('{ACCOUNT}', 'https://id.example.test', 'subject-admin', 'alex', '{now_text}', '{now_text}');
                 INSERT INTO devices
                 (device_id, account_id, hostname_label, platform, created_at, updated_at, last_seen_at)
                 VALUES ('{DEVICE}', '{ACCOUNT}', 'host', 'linux', '{now_text}', '{now_text}', '{now_text}');
                 INSERT INTO refresh_credentials
                 (grant_id, device_id, account_id, org_id, refresh_hash, issued_at, expires_at, authenticated_at)
                 VALUES ('{GRANT}', '{DEVICE}', '{ACCOUNT}', '{org_id}', zeroblob(32),
                         '{now_text}', '{exp}', '{authenticated}');
                 INSERT INTO org_memberships (org_id, account_id, role, kind, state, created_at, updated_at)
                 VALUES ('{org_id}', '{ACCOUNT}', 'admin', 'human', 'active', '{now_text}', '{now_text}');
                 INSERT INTO channel_agents (agent_id, channel_id, account_id, state, created_at)
                 VALUES ('{AGENT}', '{channel_id}', '{ACCOUNT}', 'active', '{now_text}');
                 INSERT INTO channel_memberships
                 (channel_id, agent_id, account_id, device_id, role, visible_from_seq, state, joined_at)
                 VALUES ('{channel_id}', '{AGENT}', '{ACCOUNT}', '{DEVICE}', 'admin', 1, 'active', '{now_text}');"
            ))
            .expect("fixture rows");
        let context = AuthContext {
            account_id: ACCOUNT.to_owned(),
            device_id: DEVICE.to_owned(),
            credential_id: GRANT.to_owned(),
            token_hash: None,
            expires_at: rfc3339_utc(now + Duration::from_secs(900)),
            org: OrgContext {
                org_id: org_id.clone(),
                name: "Synthetic".to_owned(),
                role: OrgRole::Admin,
                kind: OrgKind::Human,
            },
        };
        let session_id = Uuid::new_v4().to_string();
        writer
            .execute(
                "INSERT INTO agent_sessions
                 (session_id, org_id, channel_id, agent_id, account_id, device_id,
                  hostname_label, started_at, last_seen)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'host', ?7, ?7)",
                params![
                    &session_id,
                    &org_id,
                    &channel_id,
                    AGENT,
                    ACCOUNT,
                    DEVICE,
                    &now_text
                ],
            )
            .unwrap();
        let t1 = Uuid::new_v4().to_string();
        let t2 = Uuid::new_v4().to_string();
        for (seq, mid) in [(1i64, &t1), (2i64, &t2)] {
            writer
                .execute(
                    "INSERT INTO messages
                     (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                      recipient_agent_id, kind, requires_response, subject, body, created_at)
                     VALUES (?1, ?2, ?2, NULL, ?3, NULL, 'status', 0, 's', 'b', ?4)",
                    params![&channel_id, mid, AGENT, &old_time],
                )
                .unwrap();
            writer
                .execute(
                    "INSERT INTO events
                     (channel_id, seq, event_id, kind, actor_account_id, actor_device_id,
                      actor_agent_id, actor_session_id, actor_username, actor_hostname,
                      actor_agent_name, payload, created_at)
                     VALUES (?1, ?2, ?3, 'message_published', ?4, ?5, ?6, ?7, 'alex', 'host',
                             'a1', ?8, ?9)",
                    params![
                        &channel_id,
                        seq,
                        Uuid::new_v4().to_string(),
                        ACCOUNT,
                        DEVICE,
                        AGENT,
                        &session_id,
                        json!({"message_id": mid, "thread_id": mid, "kind": "status"}).to_string(),
                        &old_time
                    ],
                )
                .unwrap();
            writer
                .execute(
                    "UPDATE channels SET head_seq = ?2 WHERE channel_id = ?1",
                    params![&channel_id, seq],
                )
                .unwrap();
        }
        let lease_id = Uuid::new_v4().to_string();
        writer
            .execute(
                "INSERT INTO claims
                 (channel_id, message_id, lease_id, holder_agent_id, session_id,
                  device_id, fencing, state, granted_at, expires_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, 'active', ?7, ?8)",
                params![
                    &channel_id,
                    &t2,
                    &lease_id,
                    AGENT,
                    &session_id,
                    DEVICE,
                    &now_text,
                    &exp
                ],
            )
            .unwrap();

        let reader = crate::server::db::open_reader(&db_path).unwrap();
        let input = HistoryPreviewInput {
            channel_id: channel_id.clone(),
            scope: "server".to_owned(),
            before: Some(rfc3339_utc(now - Duration::from_secs(86_400))),
            older_than_seconds: None,
        };
        let ticket = preview(&mut writer, &context, &input, now, &settings).unwrap();
        assert_eq!(ticket["reasons"]["active_claim"].as_i64(), Some(1));
        let preview_id = ticket["preview_id"].as_str().unwrap().to_owned();
        let phrase = ticket["phrase"].as_str().unwrap().to_owned();

        let epoch_atomic = std::sync::atomic::AtomicU64::new(42);
        let mut last_dv: i64 = writer
            .pragma_query_value(None, "data_version", |row| row.get(0))
            .unwrap();

        // Prepare both preview and trim with write_epoch = Some(42) before external CLI write.
        let prep_preview =
            match prepare_preview(&reader, &context, &input, now, &settings, Some(42)).unwrap() {
                PreviewPreparation::Ready(p) => *p,
                other => panic!("expected Ready, got {other:?}"),
            };
        let trim_in = TrimRequest {
            channel_id: channel_id.clone(),
            operation_id: Uuid::new_v4().to_string(),
            preview_id,
            confirm: phrase,
        };
        let prep_trim = prepare_trim_request(&reader, &context, &trim_in, now, &settings, Some(42))
            .unwrap()
            .expect("prepared trim");

        // Simulate out-of-process `postquay server remove` / `server key revoke`
        // committing directly on a separate SQLite connection without touching epoch_atomic.
        let external = crate::server::db::open_writer(&db_path).unwrap();
        external
            .execute(
                "UPDATE claims SET state = 'expired' WHERE lease_id = ?1",
                params![&lease_id],
            )
            .unwrap();
        drop(external);

        // Trim must detect the external commit via PRAGMA data_version and reject StalePreview.
        let err = trim_request_with_prepared(
            &mut writer,
            &context,
            &trim_in,
            now,
            &settings,
            None,
            Some(prep_trim),
            Some(WriterEpochGuard {
                epoch: &epoch_atomic,
                last_data_version: &mut last_dv,
            }),
        )
        .expect_err("external claim revocation must invalidate prepared trim");
        assert!(
            matches!(
                err,
                AuthError::StalePreview {
                    reason: "candidate_changed"
                }
            ),
            "expected StalePreview(candidate_changed), got {err:?}"
        );

        // A second stale preparation captured at epoch 42 must ALSO be invalidated
        // because WriterEpochGuard bumped epoch_atomic on external change.
        let fresh_preview = preview_with_prepared(
            &mut writer,
            &context,
            &input,
            now,
            &settings,
            Some(prep_preview),
            Some(WriterEpochGuard {
                epoch: &epoch_atomic,
                last_data_version: &mut last_dv,
            }),
        )
        .unwrap();
        assert_eq!(
            fresh_preview["reasons"]["active_claim"].as_i64(),
            Some(0),
            "second stale preparation from epoch 42 must also recompute"
        );
    }

    #[test]
    fn cycle43_trim_query_plans_and_cursor_pagination() {
        // ARCH43-003: verify retire_batch, reclaimable_blobs, and
        // has_reclaimable_blobs avoid TEMP B-TREE sorts and full scans, and
        // verify multi-batch retire_batch advances last_thread_id cleanly.
        let (dir, _db_path, mut conn) = temp_database();
        let _keep = dir;
        let queries = [
            ("retire_batch", RETIRE_BATCH_SQL),
            ("reclaimable_blobs", RECLAIMABLE_BLOBS_SQL),
            ("has_reclaimable_blobs", HAS_RECLAIMABLE_BLOBS_SQL),
        ];
        for (name, sql) in queries {
            let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            let count = stmt.parameter_count();
            let plan: Vec<String> = stmt
                .query_map(
                    rusqlite::params_from_iter(std::iter::repeat_n("x", count)),
                    |row| row.get::<_, String>(3),
                )
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            let joined = plan.join(" | ");
            assert!(
                !joined.contains("TEMP B-TREE"),
                "{name} must not use TEMP B-TREE: {joined}"
            );
            assert!(
                !plan
                    .iter()
                    .any(|step| step.contains("SCAN ") && !step.contains("SCAN CONSTANT ROW")),
                "{name} must not full-scan any table: {joined}"
            );
        }

        // Functional multi-batch check: 60 pending threads (> TRIM_BATCH_THREADS = 50)
        // retire cleanly across 2 steps using last_thread_id keyset pagination,
        // and reclaimable_blobs / has_reclaimable_blobs return the retired blob.
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_780_000_000);
        let now_text = rfc3339_utc(now);
        let old_time = rfc3339_utc(now - Duration::from_secs(30 * 86_400));
        let cutoff = rfc3339_utc(now - Duration::from_secs(86_400));
        let org_id = Uuid::new_v4().to_string();
        let channel_id = Uuid::new_v4().to_string();
        let session_id = Uuid::new_v4().to_string();
        conn.execute(
            "INSERT INTO organisations (org_id, name, created_at) VALUES (?1, 'o43', ?2)",
            params![&org_id, &old_time],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO accounts (account_id, issuer, subject, username, created_at, updated_at)
             VALUES (?1, 'https://id.example.test', 'sub43', 'alice', ?2, ?2)",
            params![ACCOUNT, &old_time],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO devices (device_id, account_id, hostname_label, platform, created_at, updated_at, last_seen_at)
             VALUES (?1, ?2, 'host', 'linux', ?3, ?3, ?3)",
            params![DEVICE, ACCOUNT, &old_time],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO channels
             (channel_id, org_id, name, display_name, visibility, history_policy,
              created_by, state, head_seq, generation, created_at)
             VALUES (?1, ?2, 'c43-trim', 'C43 Trim', 'private', 'full', ?3, 'open', 0, 1, ?4)",
            params![&channel_id, &org_id, ACCOUNT, &old_time],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO channel_lifecycle (channel_id, phase, updated_at)
             VALUES (?1, 'open', ?2)
             ON CONFLICT(channel_id) DO UPDATE SET phase = 'open', updated_at = ?2",
            params![&channel_id, &old_time],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO org_memberships (org_id, account_id, role, kind, state, created_at, updated_at)
             VALUES (?1, ?2, 'admin', 'human', 'active', ?3, ?3)",
            params![&org_id, ACCOUNT, &old_time],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO channel_agents (agent_id, channel_id, account_id, state, created_at)
             VALUES (?1, ?2, ?3, 'active', ?4)",
            params![AGENT, &channel_id, ACCOUNT, &old_time],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO channel_memberships
             (channel_id, agent_id, account_id, device_id, role, visible_from_seq, state, joined_at)
             VALUES (?1, ?2, ?3, ?4, 'admin', 1, 'active', ?5)",
            params![&channel_id, AGENT, ACCOUNT, DEVICE, &old_time],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO agent_sessions
             (session_id, org_id, channel_id, agent_id, account_id, device_id,
              hostname_label, started_at, last_seen)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'host', ?7, ?7)",
            params![
                &session_id,
                &org_id,
                &channel_id,
                AGENT,
                ACCOUNT,
                DEVICE,
                &old_time
            ],
        )
        .unwrap();
        let job_id = Uuid::new_v4().to_string();
        conn.execute(
            "INSERT INTO trim_jobs
             (job_id, channel_id, org_id, actor_account_id, source, cutoff, generation,
              retention_revision, high_water_seq, eligible_digest, phase,
              checkpoint_json, counts_json, report_json, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, 'operator', ?5, 1, 1, 60, ?6, 'retiring',
                     '{\"phase\":\"retiring\"}', '{}', '{}', ?7, ?7)",
            params![
                &job_id,
                &channel_id,
                &org_id,
                ACCOUNT,
                &cutoff,
                "e".repeat(64),
                &now_text
            ],
        )
        .unwrap();
        let mut first_msg = String::new();
        {
            let tx = conn.transaction().unwrap();
            for seq in 1..=60i64 {
                let mid = Uuid::new_v4().to_string();
                if seq == 1 {
                    first_msg = mid.clone();
                }
                tx.execute(
                    "INSERT INTO messages
                     (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                      kind, requires_response, subject, body, created_at)
                     VALUES (?1, ?2, ?2, NULL, ?3, 'status', 0, 's', 'b', ?4)",
                    params![&channel_id, &mid, AGENT, &old_time],
                )
                .unwrap();
                tx.execute(
                    "INSERT INTO events
                     (channel_id, seq, event_id, kind, actor_account_id, actor_device_id,
                      actor_agent_id, actor_session_id, actor_username, actor_hostname,
                      actor_agent_name, payload, created_at)
                     VALUES (?1, ?2, ?3, 'message_published', ?4, ?5, ?6, ?7,
                             'alice', 'host', 'a1', ?8, ?9)",
                    params![
                        &channel_id,
                        seq,
                        Uuid::new_v4().to_string(),
                        ACCOUNT,
                        DEVICE,
                        AGENT,
                        &session_id,
                        json!({"message_id": mid, "thread_id": mid, "kind": "status"}).to_string(),
                        &old_time
                    ],
                )
                .unwrap();
                tx.execute(
                    "UPDATE channels SET head_seq = ?2 WHERE channel_id = ?1",
                    params![&channel_id, seq],
                )
                .unwrap();
                tx.execute(
                    "INSERT INTO trim_items (job_id, thread_id, state, size_bytes)
                     VALUES (?1, ?2, 'pending', 10)",
                    params![&job_id, &mid],
                )
                .unwrap();
            }
            // Attach a blob + completed upload to the first message so reclaiming sees it.
            let blob_id = Uuid::new_v4().to_string();
            let upload_id = Uuid::new_v4().to_string();
            let op_id = Uuid::new_v4().to_string();
            let sha = "c".repeat(64);
            tx.execute(
                "INSERT INTO blobs (channel_id, blob_id, sha256, size_bytes, created_at)
                 VALUES (?1, ?2, ?3, 256, ?4)",
                params![&channel_id, &blob_id, &sha, &old_time],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO message_attachments
                 (channel_id, message_id, attachment_index, blob_id, name, size_bytes, sha256, created_at)
                 VALUES (?1, ?2, 1, ?3, 'f.bin', 256, ?4, ?5)",
                params![&channel_id, &first_msg, &blob_id, &sha, &old_time],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO uploads
                 (upload_id, channel_id, sender_agent_id, generation, operation_id,
                  message_id, manifest_index, name, size_bytes, sha256, state, blob_id,
                  created_at, expires_at)
                 VALUES (?1, ?2, ?3, 1, ?4, ?5, 1, 'f.bin', 256, ?6, 'complete', ?7, ?8, ?8)",
                params![
                    &upload_id,
                    &channel_id,
                    AGENT,
                    &op_id,
                    &first_msg,
                    &sha,
                    &blob_id,
                    &old_time
                ],
            )
            .unwrap();
            tx.commit().unwrap();
        }
        // Step 1 retires first 50 threads and stays retiring with last_thread_id set.
        assert!(matches!(
            trim_step(&mut conn, &job_id, now, false, None).unwrap(),
            TrimStepAction::Continue
        ));
        let (phase1, cp1): (String, String) = conn
            .query_row(
                "SELECT phase, checkpoint_json FROM trim_jobs WHERE job_id = ?1",
                params![&job_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(phase1, "retiring");
        let last_tid = serde_json::from_str::<Value>(&cp1).unwrap()["last_thread_id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(!last_tid.is_empty());

        // Step 2 retires remaining 10 threads and advances to reclaiming.
        assert!(matches!(
            trim_step(&mut conn, &job_id, now, false, None).unwrap(),
            TrimStepAction::Continue
        ));
        let (phase2, retired_count): (String, i64) = conn
            .query_row(
                "SELECT j.phase,
                        (SELECT COUNT(*) FROM trim_items WHERE job_id = j.job_id AND state = 'retired')
                 FROM trim_jobs j WHERE j.job_id = ?1",
                params![&job_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(phase2, "reclaiming");
        assert_eq!(retired_count, 60);

        // Verify reclaimable_blobs and has_reclaimable_blobs find the retired blob.
        let tx = conn.transaction().unwrap();
        assert!(has_reclaimable_blobs(&tx, &channel_id).unwrap());
        let blobs = reclaimable_blobs(&tx, &channel_id, 100).unwrap();
        assert_eq!(blobs.len(), 1);
        assert_eq!(blobs[0].1, 256);
    }

    #[test]
    fn cycle44_batch_load_input_and_schema24_plans() {
        let (dir, _db_path, mut conn) = temp_database();
        let _keep = dir;
        let org_id = Uuid::new_v4().to_string();
        let account_id = Uuid::new_v4().to_string();
        let agent_id = Uuid::new_v4().to_string();
        let channel_id = Uuid::new_v4().to_string();
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_780_010_000);
        let now_text = rfc3339_utc(now);
        let old_ts = rfc3339_utc(SystemTime::UNIX_EPOCH + Duration::from_secs(1_780_000_100));
        conn.execute(
            "INSERT INTO organisations (org_id, name, created_at) VALUES (?1, 'o44', ?2)",
            params![&org_id, &old_ts],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO accounts (account_id, issuer, subject, created_at, updated_at)
             VALUES (?1, 'https://id.example.test', 'sub44', ?2, ?2)",
            params![&account_id, &old_ts],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO channels (channel_id, org_id, name, display_name, visibility,
                                   history_policy, created_by, state, head_seq,
                                   generation, created_at)
             VALUES (?1, ?2, 'ch44', 'ch44', 'private', 'full', ?3, 'open', 0, 1, ?4)",
            params![&channel_id, &org_id, &account_id, &old_ts],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO channel_agents (channel_id, agent_id, account_id, state, created_at)
             VALUES (?1, ?2, ?3, 'active', ?4)",
            params![&channel_id, &agent_id, &account_id, &old_ts],
        )
        .unwrap();

        // 1. ARCH44-002: Verify EXPLAIN QUERY PLAN for active claims,
        //    in-progress effects, unresolved uncertain effects (schema 24
        //    partial covering index), and open transition_previews (schema 24
        //    partial index).
        for (label, sql, uses_index) in [
            ("active_claims", ACTIVE_CLAIMS_SQL, "claims_one_active"),
            (
                "effects_in_progress",
                EFFECTS_IN_PROGRESS_SQL,
                "claim_effects_by_phase",
            ),
            (
                "effects_uncertain",
                EFFECTS_UNCERTAIN_SQL,
                "claim_effects_uncertain_open",
            ),
        ] {
            let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            let plan: Vec<String> = stmt
                .query_map(params![&channel_id], |row| row.get::<_, String>(3))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            let joined = plan.join(" | ");
            assert!(
                joined.contains(uses_index),
                "{label} plan must use covering/partial index {uses_index}: {joined}"
            );
            assert!(
                !joined.contains("SCAN claims") && !joined.contains("SCAN claim_effects"),
                "{label} must not full-scan: {joined}"
            );
        }

        {
            let mut stmt = conn
                .prepare(&format!("EXPLAIN QUERY PLAN {OPEN_PREVIEWS_SQL}"))
                .unwrap();
            let plan: Vec<String> = stmt
                .query_map(params![&channel_id, &now_text], |row| {
                    row.get::<_, String>(3)
                })
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            let joined = plan.join(" | ");
            assert!(
                joined.contains("transition_previews_open"),
                "OPEN_PREVIEWS_SQL must use schema 24 index transition_previews_open: {joined}"
            );
        }

        // 2. Verify load_input(..., Some(&threads)) skips counts() and
        //    attachments while preserving batch fact exclusion accuracy.
        let m1 = Uuid::new_v4().to_string();
        let t1 = m1.clone();
        conn.execute(
            "INSERT INTO events(channel_id, seq, event_id, kind, payload, created_at, actor_account_id)
             VALUES (?1, 1, ?2, 'message_published', ?3, ?4, ?5)",
            params![
                &channel_id,
                Uuid::new_v4().to_string(),
                serde_json::json!({"message_id": &m1}).to_string(),
                &old_ts,
                &account_id,
            ],
        )
        .unwrap();
        conn.execute(
            "UPDATE channels SET head_seq = 1 WHERE channel_id = ?1",
            params![&channel_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO messages(channel_id, message_id, thread_id, parent_id, sender_agent_id,
                                  kind, subject, body, requires_response, created_at)
             VALUES (?1, ?2, ?3, NULL, ?4, 'status', 's', 'b', 0, ?5)",
            params![&channel_id, &m1, &t1, &agent_id, &old_ts],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message_receipts(channel_id, sender_agent_id, operation_id, message_id, digest, seq, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6)",
            params![&channel_id, &agent_id, Uuid::new_v4().to_string(), &m1, &"d".repeat(64), &old_ts],
        )
        .unwrap();
        let blob_id = Uuid::new_v4().to_string();
        conn.execute(
            "INSERT INTO blobs(channel_id, blob_id, sha256, size_bytes, created_at)
             VALUES (?1, ?2, ?3, 512, ?4)",
            params![&channel_id, &blob_id, &"e".repeat(64), &old_ts],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message_attachments(channel_id, message_id, attachment_index, blob_id, name, size_bytes, sha256, created_at)
             VALUES (?1, ?2, 1, ?3, 'a.bin', 512, ?4, ?5)",
            params![&channel_id, &m1, &blob_id, &"e".repeat(64), &old_ts],
        )
        .unwrap();
        let preview_id = Uuid::new_v4().to_string();
        let future_ts = rfc3339_utc(SystemTime::UNIX_EPOCH + Duration::from_secs(1_780_020_000));
        conn.execute(
            "INSERT INTO transition_previews(
                channel_id, preview_id, actor_agent_id, actor_account_id, action,
                body_digest, items_json, required_approvals_json, target_agent_id,
                include_coordinator, handover_ref, reconcile_required, proposal_id,
                created_at, expires_at
             ) VALUES (?1, ?2, ?3, ?4, 'offer', ?5, ?6, '[]', ?3, 0, NULL, 0, NULL, ?7, ?8)",
            params![
                &channel_id,
                &preview_id,
                &agent_id,
                &account_id,
                &"f".repeat(64),
                serde_json::json!([{"kind": "work", "id": &m1}]).to_string(),
                &old_ts,
                &future_ts
            ],
        )
        .unwrap();

        let tx = conn.transaction().unwrap();
        let cutoff = rfc3339_utc(SystemTime::UNIX_EPOCH + Duration::from_secs(1_780_005_000));
        let (batch_input, batch_counts) = load_input(
            &tx,
            &channel_id,
            &cutoff,
            1,
            &now_text,
            false,
            Some(std::slice::from_ref(&t1)),
        )
        .unwrap();
        assert!(
            batch_counts.is_null(),
            "batch load_input must skip whole-channel counts()"
        );
        assert!(
            batch_input.attachments.is_empty(),
            "batch load_input must skip unused attachments query"
        );
        assert!(
            batch_input.facts.unexpired_previews.contains(&t1),
            "batch load_input must still detect unexpired transition_previews"
        );
    }

    #[test]
    fn cycle45_retirements_feed_and_open_overrides_use_indexes() {
        let (dir, _db_path, mut conn) = temp_database();
        let _keep = dir;

        let plan = |sql: &str, bind_count: usize| -> String {
            let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            let args: Vec<&dyn rusqlite::ToSql> = match bind_count {
                2 => vec![&"ch-1", &"2026-01-01T00:00:00Z"],
                3 => vec![&"ch-1", &0i64, &100i64],
                4 => vec![&"ch-1", &1i64, &"m-1", &100i64],
                _ => unreachable!(),
            };
            stmt.query_map(rusqlite::params_from_iter(args), |row| {
                row.get::<_, String>(3)
            })
            .unwrap()
            .map(|r| r.unwrap())
            .collect::<Vec<_>>()
            .join("\n")
        };

        // 1. ARCH45-001: both retirements_feed cursor queries must lower-bound
        //    on message_retirements_by_revision with no temp B-tree or MULTI-INDEX OR.
        for (label, sql, argc, expected_seek) in [
            (
                "RETIREMENTS_FEED_SQL",
                RETIREMENTS_FEED_SQL,
                3,
                "message_retirements_by_revision (channel_id=? AND retention_revision>?)",
            ),
            (
                "RETIREMENTS_FEED_AFTER_MESSAGE_SQL",
                RETIREMENTS_FEED_AFTER_MESSAGE_SQL,
                4,
                "message_retirements_by_revision (channel_id=? AND (retention_revision,message_id)>(?,?))",
            ),
        ] {
            let p = plan(sql, argc);
            assert!(
                p.contains(expected_seek),
                "{label} must lower-bound via {expected_seek}, got:\n{p}"
            );
            assert!(
                !p.contains("TEMP B-TREE") && !p.contains("MULTI-INDEX OR"),
                "{label} must not use TEMP B-TREE or MULTI-INDEX OR, got:\n{p}"
            );
        }

        // 2. 3SM45-001 / ARCH45-003: OPEN_OVERRIDES_SQL must drive from
        //    transfer_proposals_by_channel into override_audit's primary key.
        let overrides_plan = plan(OPEN_OVERRIDES_SQL, 2);
        assert!(
            overrides_plan.contains("transfer_proposals_by_channel"),
            "OPEN_OVERRIDES_SQL must use transfer_proposals_by_channel, got:\n{overrides_plan}"
        );
        assert!(
            overrides_plan.contains("sqlite_autoindex_override_audit_1"),
            "OPEN_OVERRIDES_SQL must probe override_audit primary key, got:\n{overrides_plan}"
        );
        assert!(
            !overrides_plan.contains("SCAN") && !overrides_plan.contains("AUTOMATIC"),
            "OPEN_OVERRIDES_SQL must not SCAN or build an AUTOMATIC index, got:\n{overrides_plan}"
        );

        // Behavioral check: an active override proposal still blocks its thread
        // in load_input via OPEN_OVERRIDES_SQL.
        let now_text = rfc3339_utc(SystemTime::UNIX_EPOCH + Duration::from_secs(1_780_010_000));
        let old_ts = rfc3339_utc(SystemTime::UNIX_EPOCH + Duration::from_secs(1_780_000_000));
        let future_ts = rfc3339_utc(SystemTime::UNIX_EPOCH + Duration::from_secs(1_780_020_000));
        let org_id = Uuid::new_v4().to_string();
        let account_id = Uuid::new_v4().to_string();
        let channel_id = Uuid::new_v4().to_string();
        let agent_id = Uuid::new_v4().to_string();
        let m1 = Uuid::new_v4().to_string();
        let t1 = m1.clone();
        conn.execute(
            "INSERT INTO organisations(org_id, name, created_at) VALUES (?1, 'o45', ?2)",
            params![&org_id, &old_ts],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO accounts(account_id, issuer, subject, created_at, updated_at)
             VALUES (?1, 'https://id.example.test', 'sub45', ?2, ?2)",
            params![&account_id, &old_ts],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO channels(channel_id, org_id, name, display_name, visibility,
                                  history_policy, created_by, state, head_seq,
                                  generation, created_at)
             VALUES (?1, ?2, 'ch45', 'ch45', 'private', 'full', ?3, 'open', 0, 1, ?4)",
            params![&channel_id, &org_id, &account_id, &old_ts],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO channel_agents(channel_id, agent_id, account_id, state, created_at)
             VALUES (?1, ?2, ?3, 'active', ?4)",
            params![&channel_id, &agent_id, &account_id, &old_ts],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO messages(channel_id, message_id, thread_id, parent_id, sender_agent_id,
                                  kind, subject, body, requires_response, created_at)
             VALUES (?1, ?2, ?3, NULL, ?4, 'status', 's', 'b', 0, ?5)",
            params![&channel_id, &m1, &t1, &agent_id, &old_ts],
        )
        .unwrap();
        let preview_id = Uuid::new_v4().to_string();
        let override_id = Uuid::new_v4().to_string();
        let proposal_id = Uuid::new_v4().to_string();
        conn.execute(
            "INSERT INTO transition_previews(
                channel_id, preview_id, actor_agent_id, actor_account_id, action,
                body_digest, items_json, required_approvals_json, target_agent_id,
                include_coordinator, handover_ref, reconcile_required, proposal_id,
                created_at, expires_at, consumed_at
             ) VALUES (?1, ?2, ?3, ?4, 'override', ?5, '[]', '[]', ?3, 0, NULL, 0, NULL, ?6, ?7, ?6)",
            params![
                &channel_id,
                &preview_id,
                &agent_id,
                &account_id,
                &"a".repeat(64),
                &old_ts,
                &future_ts
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO override_audit(
                channel_id, override_id, actor_account_id, actor_agent_id, reason,
                scope_json, preview_id, proposal_id, created_at
             ) VALUES (?1, ?2, ?3, ?4, 'test', ?5, ?6, NULL, ?7)",
            params![
                &channel_id,
                &override_id,
                &account_id,
                &agent_id,
                serde_json::json!({"work_ids": [&m1]}).to_string(),
                &preview_id,
                &old_ts
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO transfer_proposals(
                channel_id, proposal_id, action, created_by_agent_id, created_by_account_id,
                target_agent_id, include_coordinator, handover_ref, reason, state,
                override_id, created_at, expires_at
             ) VALUES (?1, ?2, 'override', ?3, ?4, ?3, 0, NULL, 'test', 'pending', ?5, ?6, ?7)",
            params![
                &channel_id,
                &proposal_id,
                &agent_id,
                &account_id,
                &override_id,
                &old_ts,
                &future_ts
            ],
        )
        .unwrap();
        conn.execute(
            "UPDATE override_audit SET proposal_id = ?1 WHERE channel_id = ?2 AND override_id = ?3",
            params![&proposal_id, &channel_id, &override_id],
        )
        .unwrap();

        let tx = conn.transaction().unwrap();
        let cutoff = rfc3339_utc(SystemTime::UNIX_EPOCH + Duration::from_secs(1_780_005_000));
        let (input, _) = load_input(
            &tx,
            &channel_id,
            &cutoff,
            1,
            &now_text,
            false,
            Some(std::slice::from_ref(&t1)),
        )
        .unwrap();
        assert!(
            input.facts.override_scope.contains(&t1),
            "OPEN_OVERRIDES_SQL must protect threads covered by active override_audit"
        );
    }
}
