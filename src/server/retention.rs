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
use crate::server::config::LifecycleConfig;
use crate::server::context::AuthContext;
use crate::server::coordination::{digest as coordination_digest, stored_receipt, write_receipt};
use crate::server::error::AuthError;
use crate::server::events::rfc3339_utc;
use crate::server::lifecycle::{load_phase, require_recent_sign_in};
use crate::server::membership::{
    require_active_member, require_channel_admin, require_human_member, resolve_channel_any,
};
use crate::server::sessions::{STALE_SECONDS, parse_rfc3339_seconds};
use crate::server::stream::StreamHub;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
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
    if Uuid::parse_str(&input.channel_id).is_err() {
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

/// Read one channel's ordered threads, files and exclusion facts inside the
/// caller's transaction.
fn load_input(
    transaction: &Transaction<'_>,
    channel_id: &str,
    cutoff: &str,
    high_water_seq: i64,
    now_text: &str,
    legal_hold: bool,
) -> Result<(RetentionInput, Value), AuthError> {
    // Read the published events once in sequence order, bounded by the
    // high-water mark, rather than joining every message to the event payload.
    // The event carries the server-assigned commit time and actor.
    let mut published: HashMap<String, (i64, Option<String>)> = HashMap::new();
    {
        let mut statement = transaction
            .prepare(
                "SELECT json_extract(payload, '$.message_id'), seq, actor_account_id
                 FROM events
                 WHERE channel_id = ?1 AND kind = 'message_published' AND seq <= ?2
                 ORDER BY seq",
            )
            .map_err(|_| AuthError::Internal)?;
        let rows = statement
            .query_map(params![channel_id, high_water_seq], |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            })
            .map_err(|_| AuthError::Internal)?;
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
            .prepare(
                "SELECT message_id, thread_id, parent_id, sender_agent_id,
                        kind, requires_response, created_at
                 FROM messages
                 WHERE channel_id = ?1
                 ORDER BY thread_id, message_id",
            )
            .map_err(|_| AuthError::Internal)?;
        let rows = statement
            .query_map(params![channel_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, String>(6)?,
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
        "SELECT message_id FROM claims WHERE channel_id = ?1 AND state = 'active'",
        &[],
        &thread_of_message,
        &mut facts.active_claims,
    )?;
    collect_fact(
        transaction,
        channel_id,
        "SELECT message_id FROM claim_effects
         WHERE channel_id = ?1 AND phase IN ('intent', 'started')",
        &[],
        &thread_of_message,
        &mut facts.effects_in_progress,
    )?;
    collect_fact(
        transaction,
        channel_id,
        "SELECT message_id FROM claim_effects WHERE channel_id = ?1 AND phase = 'uncertain'",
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
            .prepare(
                "SELECT items_json FROM transition_previews
                 WHERE channel_id = ?1 AND expires_at > ?2 AND consumed_at IS NULL",
            )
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
            .prepare(
                "SELECT o.scope_json
                 FROM override_audit o
                 JOIN transfer_proposals p ON p.channel_id = o.channel_id
                                         AND p.proposal_id = o.proposal_id
                 WHERE o.channel_id = ?1 AND p.state IN ('pending', 'approved')
                   AND p.expires_at > ?2",
            )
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
    // only when its message's thread is eligible.
    let mut attachments: Vec<RetentionAttachment> = Vec::new();
    {
        let mut statement = transaction
            .prepare(
                "SELECT a.blob_id, b.size_bytes, a.message_id
                 FROM message_attachments a
                 JOIN blobs b ON b.channel_id = a.channel_id AND b.blob_id = a.blob_id
                 WHERE a.channel_id = ?1",
            )
            .map_err(|_| AuthError::Internal)?;
        let rows = statement
            .query_map(params![channel_id], |row| {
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
    }

    let counts = counts(transaction, channel_id, now_text)?;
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
            "SELECT COUNT(*) FROM claim_effects
             WHERE channel_id = ?1 AND phase IN ('intent', 'started', 'uncertain')",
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

/// Devices that could still hold a copy. `unconfirmed` is true when the device
/// has not been seen within the server's presence window (`STALE_SECONDS`).
fn devices(
    transaction: &Transaction<'_>,
    channel_id: &str,
    presence_cutoff: &str,
) -> Result<Vec<Value>, AuthError> {
    let mut statement = transaction
        .prepare(
            "SELECT DISTINCT d.device_id, d.last_seen_at
             FROM devices d
             JOIN channel_memberships m ON m.account_id = d.account_id
             WHERE m.channel_id = ?1 AND m.state = 'active' AND d.revoked_at IS NULL
             ORDER BY d.last_seen_at, d.device_id LIMIT 100",
        )
        .map_err(|_| AuthError::Internal)?;
    let rows = statement
        .query_map(params![channel_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|_| AuthError::Internal)?;
    rows.map(|row| {
        let (device_id, last_seen_at) = row.map_err(|_| AuthError::Internal)?;
        Ok(json!({
            "device_id": device_id,
            "last_seen_at": last_seen_at,
            "unconfirmed": last_seen_at.as_str() < presence_cutoff,
        }))
    })
    .collect()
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

/// Mint one server preview ticket inside a single immediate transaction. The
/// ticket binds the actor, channel, generation, retention revision, high-water
/// mark, cutoff and eligible digest. An empty candidate set writes nothing.
pub fn preview(
    connection: &mut Connection,
    context: &AuthContext,
    input: &HistoryPreviewInput,
    now: SystemTime,
    settings: &LifecycleConfig,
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
    require_recent_sign_in(&transaction, context, now)?;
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
    let (retention_input, impact_counts) = load_input(
        &transaction,
        &channel.channel_id,
        &cutoff,
        high_water_seq,
        &now_text,
        settings.legal_hold,
    )?;
    let result = retention::evaluate(&retention_input);
    let reason_counts = result
        .reasons
        .iter()
        .map(|(reason, count)| ((*reason).to_owned(), json!(count)))
        .collect::<serde_json::Map<String, Value>>();
    let mut body = json!({
        "scope": "server",
        "channel_id": &channel.channel_id,
        "channel": &channel.name,
        "generation": channel.generation,
        "retention_revision": revision,
        "cutoff": &cutoff,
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
        "devices": devices(&transaction, &channel.channel_id, &presence_cutoff)?,
        "held_backups": 0,
        "backup_expiry": Value::Null,
        "backup_expiry_known": false,
        "legal_hold": settings.legal_hold,
        "active_claims": impact_counts.get("active_claims").cloned().unwrap_or(json!(0)),
        "active_effects": impact_counts.get("active_effects").cloned().unwrap_or(json!(0)),
        "pending_proposals": impact_counts.get("pending_proposals").cloned().unwrap_or(json!(0)),
        "unexpired_previews": impact_counts.get("unexpired_previews").cloned().unwrap_or(json!(0)),
        "active_duties": impact_counts.get("active_duties").cloned().unwrap_or(json!(0)),
        "preview_id": Value::Null,
        "expires_at": Value::Null,
        "phrase": Value::Null,
        "digest": &result.digest,
    });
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
    if Uuid::parse_str(channel_id).is_err() {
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
    transaction.commit().map_err(|_| AuthError::Internal)?;
    Ok(json!({
        "channel_id": channel.channel_id,
        "channel": channel.name,
        "revision": revision,
        "last_job_id": last_job_id,
        "last_trim_at": last_trim_at,
        "last_job": last_job,
        "policy": {
            "enabled": false,
            "minimum_age_seconds": Value::Null,
            "maximum_batch": Value::Null,
            "updated_at": Value::Null,
        },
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
    "policy_revoked",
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
             LIMIT 1",
            params![channel_id, account_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    Ok(membership.as_deref() == Some("admin"))
}

fn validate_trim(input: &TrimRequest) -> Result<(), AuthError> {
    if Uuid::parse_str(&input.channel_id).is_err()
        || Uuid::parse_str(&input.operation_id).is_err()
        || Uuid::parse_str(&input.preview_id).is_err()
    {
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

/// Request one authorised server trim. One `BEGIN IMMEDIATE` transaction binds
/// the preview, rechecks the candidate set at its cutoff and high-water mark,
/// compares the phrase, records the job and items and writes one content-free
/// audit row and one account-keyed receipt. Nothing is deleted here.
pub fn trim_request(
    connection: &mut Connection,
    context: &AuthContext,
    input: &TrimRequest,
    now: SystemTime,
    settings: &LifecycleConfig,
    hints: Option<&StreamHub>,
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
    require_recent_sign_in(&transaction, context, now)?;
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
    let (retention_input, _counts) = load_input(
        &transaction,
        &channel.channel_id,
        &preview.cutoff,
        preview.high_water_seq,
        &now_text,
        settings.legal_hold,
    )?;
    let result = retention::evaluate(&retention_input);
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

    // Per-thread reclaimable sizes, one row per unique blob.
    let mut sizes: BTreeMap<String, i64> = BTreeMap::new();
    for attachment in &retention_input.attachments {
        *sizes.entry(attachment.thread_id.clone()).or_insert(0) +=
            attachment.size_bytes.min(i64::MAX as u64) as i64;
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

/// Cancel one trim job. Purge jobs are never cancellable (S8-R10); the purge
/// path is unchanged.
pub fn trim_cancel(
    connection: &mut Connection,
    context: &AuthContext,
    input: &TrimCancelInput,
    now: SystemTime,
) -> Result<TrimCancelOutcome, AuthError> {
    if Uuid::parse_str(&input.job_id).is_err() || Uuid::parse_str(&input.operation_id).is_err() {
        return Err(AuthError::InvalidPayload);
    }
    let now_text = rfc3339_utc(now);
    let expected_digest = cancel_digest(input);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    let job: Option<(String, String, String)> = transaction
        .query_row(
            "SELECT channel_id, org_id, phase FROM trim_jobs WHERE job_id = ?1",
            params![&input.job_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let Some((channel_id, org_id, phase)) = job else {
        // A purge job exists but is never cancellable (S8-R10). An unknown job
        // is the uniform 404.
        let purge: bool = transaction
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM purge_jobs WHERE job_id = ?1)",
                params![&input.job_id],
                |row| row.get(0),
            )
            .map_err(|_| AuthError::Internal)?;
        return Err(if purge {
            AuthError::JobNotCancellable
        } else {
            AuthError::NotFound
        });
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
    require_recent_sign_in(&transaction, context, now)?;
    if matches!(phase.as_str(), "completed" | "failed" | "cancelled") {
        return Err(AuthError::JobNotCancellable);
    }
    let updated = transaction
        .execute(
            "UPDATE trim_jobs
             SET phase = 'cancelled', outcome = 'cancelled', completed_at = ?2,
                 updated_at = ?2
             WHERE job_id = ?1 AND phase IN
                 ('requested', 'retiring', 'reclaiming', 'verifying')",
            params![&input.job_id, &now_text],
        )
        .map_err(|_| AuthError::Internal)?;
    if updated != 1 {
        return Err(AuthError::JobNotCancellable);
    }
    let committed = trim_committed(&transaction, &input.job_id)?;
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
    // (b) effects, then claims, then the root's work assignment.
    transaction
        .execute(
            "DELETE FROM claim_effects
             WHERE channel_id = ?1 AND message_id IN (
                 SELECT message_id FROM messages
                 WHERE channel_id = ?1 AND thread_id = ?2
             )",
            params![&job.channel_id, thread_id],
        )
        .map_err(|_| AuthError::Internal)?;
    transaction
        .execute(
            "DELETE FROM claims
             WHERE channel_id = ?1 AND state <> 'active' AND message_id IN (
                 SELECT message_id FROM messages
                 WHERE channel_id = ?1 AND thread_id = ?2
             )",
            params![&job.channel_id, thread_id],
        )
        .map_err(|_| AuthError::Internal)?;
    transaction
        .execute(
            "DELETE FROM work_assignments WHERE channel_id = ?1 AND work_id = ?2",
            params![&job.channel_id, thread_id],
        )
        .map_err(|_| AuthError::Internal)?;
    // (b) attachments, then replies before the root.
    transaction
        .execute(
            "DELETE FROM message_attachments
             WHERE channel_id = ?1 AND message_id IN (
                 SELECT message_id FROM messages
                 WHERE channel_id = ?1 AND thread_id = ?2
             )",
            params![&job.channel_id, thread_id],
        )
        .map_err(|_| AuthError::Internal)?;
    let message_ids: Vec<String> = {
        let mut statement = transaction
            .prepare(
                "SELECT message_id FROM messages
                 WHERE channel_id = ?1 AND thread_id = ?2 ORDER BY rowid DESC",
            )
            .map_err(|_| AuthError::Internal)?;
        let rows = statement
            .query_map(params![&job.channel_id, thread_id], |row| {
                row.get::<_, String>(0)
            })
            .map_err(|_| AuthError::Internal)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|_| AuthError::Internal)?
    };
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
    if job.source == "operator" {
        let Some(actor) = job.actor_account_id.as_deref() else {
            fail_trim_job(
                transaction,
                job,
                "operator_revoked",
                "retiring",
                &json!({"live_rows": null, "reason": "operator_revoked"}),
                now_text,
            )?;
            return Ok(TrimStepAction::Failed);
        };
        if !operator_qualifies(transaction, &job.org_id, &job.channel_id, actor)? {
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
    let pending: Vec<(String, i64)> = {
        let mut statement = transaction
            .prepare(
                "SELECT thread_id, size_bytes FROM trim_items
                 WHERE job_id = ?1 AND state = 'pending'
                 ORDER BY thread_id LIMIT ?2",
            )
            .map_err(|_| AuthError::Internal)?;
        let rows = statement
            .query_map(params![&job.job_id, TRIM_BATCH_THREADS as i64], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })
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
    let (retention_input, _counts) = load_input(
        transaction,
        &job.channel_id,
        &job.cutoff,
        job.high_water_seq,
        now_text,
        legal_hold,
    )?;
    let result = retention::evaluate(&retention_input);
    let eligible: BTreeSet<&str> = result.eligible_threads.iter().map(String::as_str).collect();
    let checkpoint = trim_checkpoint(&job.checkpoint_json);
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
    let pending_left: i64 = transaction
        .query_row(
            "SELECT COUNT(*) FROM trim_items WHERE job_id = ?1 AND state = 'pending'",
            params![&job.job_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    let (next_phase, phase) = if pending_left > 0 {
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

/// The blobs a `reclaiming` job may hand to the file pool: one row per unique
/// blob that belongs to a retired message through its completed upload and has
/// no committed attachment reference any more. This is exactly the set the
/// `reclaiming` delete trigger permits.
fn reclaimable_blobs(
    transaction: &Transaction<'_>,
    channel_id: &str,
    limit: usize,
) -> Result<Vec<(String, i64)>, AuthError> {
    let mut statement = transaction
        .prepare(
            "SELECT DISTINCT b.blob_id, b.size_bytes
             FROM blobs b
             JOIN uploads u ON u.channel_id = b.channel_id AND u.blob_id = b.blob_id
             JOIN message_retirements r ON r.channel_id = u.channel_id
                                       AND r.message_id = u.message_id
             WHERE b.channel_id = ?1
               AND NOT EXISTS (
                   SELECT 1 FROM message_attachments a
                   WHERE a.channel_id = b.channel_id AND a.blob_id = b.blob_id
               )
             ORDER BY b.blob_id LIMIT ?2",
        )
        .map_err(|_| AuthError::Internal)?;
    let rows = statement
        .query_map(params![channel_id, limit as i64], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })
        .map_err(|_| AuthError::Internal)?;
    rows.collect::<Result<Vec<_>, _>>()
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
            "SELECT COUNT(*) FROM blobs b
             WHERE b.channel_id = ?1 AND EXISTS (
                 SELECT 1 FROM uploads u
                 JOIN message_retirements r ON r.channel_id = u.channel_id
                                           AND r.message_id = u.message_id
                 WHERE u.channel_id = b.channel_id AND u.blob_id = b.blob_id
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
    let revision = job.retention_revision + 1;
    transaction
        .execute(
            "UPDATE channel_retention
             SET revision = ?2, last_job_id = ?3, last_trim_at = ?4, updated_at = ?4
             WHERE channel_id = ?1",
            params![&job.channel_id, revision, &job.job_id, now_text],
        )
        .map_err(|_| AuthError::Internal)?;
    let payload = json!({
        "job_id": job.job_id,
        "retention_revision": revision,
        "cutoff": job.cutoff,
        "high_water_seq": job.high_water_seq,
        "threads": retired_threads,
        "messages": retired_messages,
        "bytes": bytes_reclaimed,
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
    let action = match job.phase.as_str() {
        "completed" | "cancelled" => TrimStepAction::Completed,
        "failed" => {
            // A restore-superseded job is terminal: the restore record already
            // applied the retirement and the worker must resume nothing for it.
            if job.error_class.as_deref() == Some("restore_superseded") {
                return Ok(TrimStepAction::Failed);
            }
            let next = trim_checkpoint_phase(&job.checkpoint_json)
                .filter(|phase| TRIM_RESUME_PHASES.contains(&phase.as_str()))
                .unwrap_or_else(|| "retiring".to_owned());
            transaction
                .execute(
                    "UPDATE trim_jobs
                     SET phase = ?2, outcome = NULL, error_class = NULL,
                         completed_at = NULL, report_json = '{}', updated_at = ?3
                     WHERE job_id = ?1",
                    params![job_id, next, now_text],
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
    // A completed trim appended one `history_retired` event; wake every client
    // once so it fetches the content-free marker (F-046).
    if matches!(action, TrimStepAction::Completed)
        && let Some(hints) = hints
        && let Ok(Some((org_id, head_seq, generation))) = connection
            .query_row(
                "SELECT org_id, head_seq, generation FROM channels WHERE channel_id = ?1",
                params![&channel_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                },
            )
            .optional()
    {
        hints.publish_hint(&org_id, &channel_id, head_seq, generation);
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
    if job.phase == "reclaiming" {
        // A file that is gone (removed now or already absent) no longer needs
        // its row. Expire the owning upload before deleting the blob, exactly
        // as the 014 comment requires.
        for blob_id in &report.handled {
            transaction
                .execute(
                    "UPDATE uploads SET state = 'expired', blob_id = NULL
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
                    "UPDATE uploads SET state = 'expired', blob_id = NULL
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
        // the owning uploads no longer name the blob.
        let remaining = reclaimable_blobs(&transaction, &job.channel_id, TRIM_BATCH_BLOBS)?;
        let next = if remaining.is_empty() {
            "verifying"
        } else {
            "reclaiming"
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
    Ok(())
}

/// One bounded control-plane read for a trim job, with the same shape as a
/// purge job and `kind:"trim"`.
pub fn trim_job_status(
    connection: &Connection,
    context: &AuthContext,
    job_id: &str,
) -> Result<Value, AuthError> {
    if Uuid::parse_str(job_id).is_err() {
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
        if context.org.role.is_admin() || recorded_operator {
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
        context.org.role.is_admin() || recorded_operator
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
fn pending_trim_jobs(database: &Path, include_failed: bool) -> Result<Vec<String>, AuthError> {
    let connection = crate::server::db::open_reader(database).map_err(|_| AuthError::Internal)?;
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

fn trim_job_channel(database: &Path, job_id: &str) -> Option<String> {
    let connection = crate::server::db::open_reader(database).ok()?;
    connection
        .query_row(
            "SELECT channel_id FROM trim_jobs WHERE job_id = ?1",
            params![job_id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .ok()
        .flatten()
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
        let (bytes_remaining, files_remaining) =
            crate::server::purge::remaining_channel_files(&directory, &channel);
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
    .unwrap_or((0, 0, 0, None, 0));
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

async fn record_trim_failure(
    state: &crate::server::AppState,
    writer: &crate::server::db::WriterClient,
    database: &Path,
    data_dir: &Path,
    job_id: &str,
    error_class: &str,
) {
    let Some(channel_id) = trim_job_channel(database, job_id) else {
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
                .unwrap_or((0, None));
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
                        crate::server::purge::remaining_channel_files(&directory, &channel);
                    let (held_backups, held_backup_latest) =
                        crate::server::purge::lease_state(&directory, now_seconds);
                    TrimScanReport {
                        held_backups,
                        held_backup_latest,
                        files_remaining,
                        bytes_remaining,
                        wal_bytes: crate::server::purge::wal_bytes(&database_path),
                        sweep_checkpoint: crate::server::purge::sweep_checkpoint(&directory),
                    }
                })
                .await;
                let report = match observed {
                    Ok(report) => report,
                    Err(_) => {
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
        let mut include_failed = true;
        loop {
            let jobs = match pending_trim_jobs(&database, include_failed) {
                Ok(jobs) => jobs,
                Err(_) => {
                    tracing::warn!("trim worker could not list pending jobs");
                    break;
                }
            };
            if jobs.is_empty() {
                break;
            }
            for job_id in &jobs {
                run_trim_job(&state, &database, &data_dir, job_id).await;
            }
            include_failed = false;
            match pending_trim_jobs(&database, false) {
                Ok(remaining) if !remaining.is_empty() => {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
                _ => break,
            }
        }
    }
}

/// The bound on one retirement feed page (F-047): 100 records or 512 KiB of
/// serialized records, whichever comes first. A page always finishes the
/// revision group it started, so `next_after_revision` is a whole-revision
/// boundary and the client's `retention_revision > next_after_revision` fetch
/// never skips a record retired by the same job.
pub const MAX_RETIREMENT_RECORDS: usize = 100;
pub const MAX_RETIREMENT_PAGE_BYTES: usize = 512 * 1024;

/// One member-only retirement feed page (F-047). It returns IDs and timestamps
/// only, ordered by `(retention_revision, message_id)`, and never content. A
/// non-member, another organisation or an unknown channel is the uniform 404.
pub fn retirements_feed(
    connection: &rusqlite::Connection,
    context: &AuthContext,
    channel_id: &str,
    after_revision: i64,
) -> Result<Value, AuthError> {
    if uuid::Uuid::parse_str(channel_id).is_err() || after_revision < 0 {
        return Err(if uuid::Uuid::parse_str(channel_id).is_err() {
            AuthError::NotFound
        } else {
            AuthError::InvalidRequest
        });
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
    let mut records: Vec<Value> = Vec::new();
    let mut serialized = 0usize;
    let mut next_after_revision = after_revision;
    let mut last_revision: Option<i64> = None;
    {
        let mut statement = transaction
            .prepare(
                "SELECT message_id, thread_id, retired_at, retention_revision
                 FROM message_retirements
                 WHERE channel_id = ?1 AND retention_revision > ?2
                 ORDER BY retention_revision, message_id",
            )
            .map_err(|_| AuthError::Internal)?;
        let rows = statement
            .query_map(rusqlite::params![channel_id, after_revision], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            })
            .map_err(|_| AuthError::Internal)?;
        for row in rows {
            let (message_id, thread_id, retired_at, revision) =
                row.map_err(|_| AuthError::Internal)?;
            let over =
                records.len() >= MAX_RETIREMENT_RECORDS || serialized >= MAX_RETIREMENT_PAGE_BYTES;
            if over && last_revision != Some(revision) {
                // Stop only at a revision boundary, so a same-job group is
                // never split across pages.
                break;
            }
            let record = serde_json::json!({
                "message_id": message_id,
                "thread_id": thread_id,
                "retired_at": retired_at,
            });
            serialized += record.to_string().len();
            next_after_revision = revision;
            last_revision = Some(revision);
            records.push(record);
        }
    }
    let has_more: bool = transaction
        .query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM message_retirements
                 WHERE channel_id = ?1 AND retention_revision > ?2
             )",
            rusqlite::params![channel_id, next_after_revision],
            |row| row.get::<_, bool>(0),
        )
        .map_err(|_| AuthError::Internal)?;
    transaction.commit().map_err(|_| AuthError::Internal)?;
    Ok(json!({
        "channel_id": channel_id,
        "retention_revision": retention_revision,
        "records": records,
        "next_after_revision": next_after_revision,
        "has_more": has_more,
    }))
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
        connection
            .execute(
                "INSERT INTO trim_jobs
                 (job_id, channel_id, org_id, source, actor_account_id, generation,
                  retention_revision, cutoff, high_water_seq, eligible_digest, phase,
                  checkpoint_json, counts_json, report_json, created_at, updated_at,
                  completed_at, outcome, error_class)
                 VALUES (?1, ?2, ?3, 'operator', ?4, 1, 0,
                         '2030-01-01T00:00:00Z', 0,
                         'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',
                         ?5, ?6, '{}', '{}', ?7, ?7, NULL, NULL, NULL)",
                params![
                    job_id,
                    channel_id,
                    org_id,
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
                job_id: purge,
                operation_id: Uuid::new_v4().to_string(),
            },
            now,
        )
        .expect_err("purge");
        assert_eq!(error.code(), "job_not_cancellable");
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

        let page = retirements_feed(&connection, &context, &channel_id, 0).expect("feed");
        assert_eq!(page["channel_id"].as_str(), Some(channel_id.as_str()));
        assert_eq!(page["retention_revision"].as_i64(), Some(0));
        assert_eq!(page["next_after_revision"].as_i64(), Some(2));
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
        let later = retirements_feed(&connection, &context, &channel_id, 1).expect("feed");
        assert_eq!(later["records"].as_array().unwrap().len(), 2);
        assert_eq!(later["next_after_revision"].as_i64(), Some(2));
        let empty = retirements_feed(&connection, &context, &channel_id, 2).expect("feed");
        assert_eq!(empty["records"].as_array().unwrap().len(), 0);
        assert_eq!(empty["has_more"].as_bool(), Some(false));

        // A non-member and another organisation get the uniform 404.
        let mut outsider = context.clone();
        outsider.account_id = Uuid::new_v4().to_string();
        assert!(matches!(
            retirements_feed(&connection, &outsider, &channel_id, 0),
            Err(AuthError::NotFound)
        ));
        let mut foreign = context.clone();
        foreign.org.org_id = Uuid::new_v4().to_string();
        assert!(matches!(
            retirements_feed(&connection, &foreign, &channel_id, 0),
            Err(AuthError::NotFound)
        ));
    }

    #[test]
    fn the_feed_never_splits_one_revision_group_across_pages() {
        let (connection, channel_id, org_id, context, _now) = fixture();
        for _ in 0..(MAX_RETIREMENT_RECORDS + 5) {
            retirement(
                &connection,
                &channel_id,
                &org_id,
                1,
                &Uuid::new_v4().to_string(),
            );
        }
        let next = Uuid::new_v4().to_string();
        retirement(&connection, &channel_id, &org_id, 2, &next);
        let page = retirements_feed(&connection, &context, &channel_id, 0).expect("feed");
        assert_eq!(
            page["records"].as_array().unwrap().len(),
            MAX_RETIREMENT_RECORDS + 5,
            "a same-job group is returned whole so the revision cursor skips nothing"
        );
        assert_eq!(page["next_after_revision"].as_i64(), Some(1));
        assert_eq!(page["has_more"].as_bool(), Some(true));
        let rest = retirements_feed(&connection, &context, &channel_id, 1).expect("feed");
        assert_eq!(rest["records"].as_array().unwrap().len(), 1);
        assert_eq!(rest["has_more"].as_bool(), Some(false));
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
                  durable_offset, blob_id, created_at, expires_at, completed_at)
                 VALUES (?1, ?2, ?3, 1, ?4, ?5, 1, 'report.bin', 4, ?6, 'complete',
                         4, ?7, ?8, ?8, ?8)",
                params![
                    Uuid::new_v4().to_string(),
                    channel_id,
                    AGENT,
                    Uuid::new_v4().to_string(),
                    message_id,
                    "d".repeat(64),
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
}
