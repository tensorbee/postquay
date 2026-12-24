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
use crate::server::error::AuthError;
use crate::server::events::rfc3339_utc;
use crate::server::lifecycle::{load_phase, require_recent_sign_in};
use crate::server::membership::{
    require_active_member, require_channel_admin, require_human_member, resolve_channel_any,
};
use crate::server::sessions::{STALE_SECONDS, parse_rfc3339_seconds};
use rusqlite::{Connection, Transaction, TransactionBehavior, params};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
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
