//! Exclusive work claims, execution leases, fencing, effect checkpoints and
//! shared mutation receipts (F-033).
//!
//! Work ownership lives in `work_assignments`; this module owns the execution
//! side. One `BEGIN IMMEDIATE` transaction validates the caller's organisation
//! membership, channel membership, open agent session and the target message,
//! then either replays a stored mutation receipt or grants, renews, releases or
//! records an effect. Fencing numbers come only from `claim_fencing_counters`,
//! so a number is never reused even if a later retention story removes old
//! claim rows. An expired active row is marked before a new grant, and a losing
//! racer is refused before any counter change.
//!
//! Every mutation writes one `mutation_receipts` row keyed by the caller's
//! account in the same transaction (S6-R2). Receipts carry IDs, integers and
//! state words only; free text is never stored.

use crate::server::context::AuthContext;
use crate::server::coordination::stored_receipt;
use crate::server::error::AuthError;
use crate::server::events::rfc3339_utc;
use crate::server::is_uuid;
use crate::server::membership::{self, ChannelState, require_active_member, resolve_channel};
use crate::server::work;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::time::{Duration, SystemTime};
use uuid::Uuid;

/// The execution lease lifetime (S6-R3). Renewal extends it to `now + 120 s`.
pub const LEASE_SECONDS: u64 = 120;

/// The longest opaque external-effect reference.
pub const MAX_EFFECT_REF: usize = 256;

pub const PHASE_INTENT: &str = "intent";
pub const PHASE_STARTED: &str = "started";
pub const PHASE_COMPLETED: &str = "completed";
pub const PHASE_UNCERTAIN: &str = "uncertain";

pub const RESOLUTION_COMPLETED: &str = "completed";
pub const RESOLUTION_NOT_STARTED: &str = "not_started";
pub const RESOLUTION_UNKNOWN_ACCEPTED: &str = "unknown_accepted";

/// Receipt kind words for `GET /v1/operations/{operation_id}`.
pub const KIND_CLAIM: &str = "claim";
pub const KIND_RENEW: &str = "lease_renew";
pub const KIND_RELEASE: &str = "lease_release";
pub const KIND_EFFECT_RECORD: &str = "effect_record";
pub const KIND_EFFECT_RESOLVE: &str = "effect_resolve";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimInput {
    pub channel_id: String,
    pub message_id: String,
    pub operation_id: String,
    pub session_id: String,
    pub generation: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimOutcome {
    pub lease_id: String,
    pub fencing: i64,
    pub message_id: String,
    pub holder_agent_id: String,
    pub expires_at: String,
    #[serde(default)]
    pub replayed: bool,
    /// True when the same agent and session already held the active lease.
    #[serde(default)]
    pub existing: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenewInput {
    pub channel_id: String,
    pub lease_id: String,
    pub operation_id: String,
    pub session_id: String,
    pub fencing: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenewOutcome {
    pub lease_id: String,
    pub fencing: i64,
    pub expires_at: String,
    #[serde(default)]
    pub replayed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInput {
    pub channel_id: String,
    pub lease_id: String,
    pub operation_id: String,
    pub session_id: String,
    pub fencing: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseOutcome {
    pub lease_id: String,
    pub fencing: i64,
    pub state: String,
    #[serde(default)]
    pub replayed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectRecordInput {
    pub channel_id: String,
    pub lease_id: String,
    pub operation_id: String,
    pub session_id: String,
    pub fencing: i64,
    pub effect_id: String,
    pub effect_ref: String,
    pub phase: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectRecordOutcome {
    pub effect_id: String,
    pub phase: String,
    pub recorded_at: String,
    #[serde(default)]
    pub replayed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectResolveInput {
    pub channel_id: String,
    pub effect_id: String,
    pub operation_id: String,
    pub resolution: String,
    /// The agent that asks. Without it, whoever recorded the effect.
    pub agent_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectResolveOutcome {
    pub effect_id: String,
    pub resolution: String,
    pub resolved_at: String,
    #[serde(default)]
    pub replayed: bool,
}

/// One shared mutation receipt as the operation route reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MutationReceipt {
    pub operation_id: String,
    pub channel_id: String,
    pub kind: String,
    pub result: Value,
    pub created_at: String,
}

fn is_phase(value: &str) -> bool {
    matches!(
        value,
        PHASE_INTENT | PHASE_STARTED | PHASE_COMPLETED | PHASE_UNCERTAIN
    )
}

fn is_resolution(value: &str) -> bool {
    matches!(
        value,
        RESOLUTION_COMPLETED | RESOLUTION_NOT_STARTED | RESOLUTION_UNKNOWN_ACCEPTED
    )
}

fn valid_effect_ref(value: &str) -> bool {
    !value.is_empty()
        && value.chars().count() <= MAX_EFFECT_REF
        && !value.chars().any(char::is_control)
}

pub fn validate_claim_input(input: &ClaimInput) -> Result<(), AuthError> {
    if !is_uuid(&input.channel_id)
        || !is_uuid(&input.message_id)
        || !is_uuid(&input.operation_id)
        || !is_uuid(&input.session_id)
        || input.generation < 1
    {
        return Err(AuthError::InvalidPayload);
    }
    Ok(())
}

pub fn validate_renew_input(input: &RenewInput) -> Result<(), AuthError> {
    if !is_uuid(&input.channel_id)
        || !is_uuid(&input.lease_id)
        || !is_uuid(&input.operation_id)
        || !is_uuid(&input.session_id)
        || input.fencing < 1
    {
        return Err(AuthError::InvalidPayload);
    }
    Ok(())
}

pub fn validate_release_input(input: &ReleaseInput) -> Result<(), AuthError> {
    if !is_uuid(&input.channel_id)
        || !is_uuid(&input.lease_id)
        || !is_uuid(&input.operation_id)
        || !is_uuid(&input.session_id)
        || input.fencing < 1
    {
        return Err(AuthError::InvalidPayload);
    }
    Ok(())
}

pub fn validate_effect_record_input(input: &EffectRecordInput) -> Result<(), AuthError> {
    if !is_uuid(&input.channel_id)
        || !is_uuid(&input.lease_id)
        || !is_uuid(&input.operation_id)
        || !is_uuid(&input.session_id)
        || !is_uuid(&input.effect_id)
        || input.fencing < 1
        || !is_phase(&input.phase)
        || !valid_effect_ref(&input.effect_ref)
    {
        return Err(AuthError::InvalidPayload);
    }
    Ok(())
}

pub fn validate_effect_resolve_input(input: &EffectResolveInput) -> Result<(), AuthError> {
    if !is_uuid(&input.channel_id)
        || !is_uuid(&input.effect_id)
        || !is_uuid(&input.operation_id)
        || !is_resolution(&input.resolution)
        || input
            .agent_id
            .as_deref()
            .is_some_and(|agent| !is_uuid(agent))
    {
        return Err(AuthError::InvalidPayload);
    }
    Ok(())
}

/// SHA-256 over NUL-separated submitted fields. It never covers the operation
/// ID (that is the receipt key) and never covers caller identity.
fn digest(parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    for (index, part) in parts.iter().enumerate() {
        if index > 0 {
            hasher.update([0]);
        }
        hasher.update(part.as_bytes());
    }
    let digest: [u8; 32] = hasher.finalize().into();
    crate::server::invitations::hash_hex(&digest)
}

fn claim_digest(input: &ClaimInput) -> String {
    digest(&[
        &input.channel_id,
        &input.message_id,
        &input.session_id,
        &input.generation.to_string(),
    ])
}

fn renew_digest(input: &RenewInput) -> String {
    digest(&[
        &input.channel_id,
        &input.lease_id,
        &input.session_id,
        &input.fencing.to_string(),
    ])
}

fn release_digest(input: &ReleaseInput) -> String {
    digest(&[
        &input.channel_id,
        &input.lease_id,
        &input.session_id,
        &input.fencing.to_string(),
    ])
}

fn effect_record_digest(input: &EffectRecordInput) -> String {
    digest(&[
        &input.channel_id,
        &input.lease_id,
        &input.session_id,
        &input.fencing.to_string(),
        &input.effect_id,
        &input.effect_ref,
        &input.phase,
    ])
}

fn effect_resolve_digest(input: &EffectResolveInput) -> String {
    let mut parts = vec![
        input.channel_id.as_str(),
        &input.effect_id,
        &input.resolution,
    ];
    // Receipts from before this field keep their digest.
    parts.extend(input.agent_id.as_deref());
    digest(&parts)
}

#[allow(clippy::too_many_arguments)] // The receipt columns are explicit.
fn write_receipt(
    transaction: &Transaction<'_>,
    channel_id: &str,
    account_id: &str,
    actor_agent_id: Option<&str>,
    operation_id: &str,
    digest: &str,
    kind: &str,
    result: &Value,
    now_text: &str,
) -> Result<(), AuthError> {
    let result_json = result.to_string();
    if result_json.len() > 4096 {
        return Err(AuthError::Internal);
    }
    transaction
        .execute(
            "INSERT INTO mutation_receipts
             (channel_id, actor_account_id, operation_id, actor_agent_id, digest,
              kind, result_json, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                channel_id,
                account_id,
                operation_id,
                actor_agent_id,
                digest,
                kind,
                result_json,
                now_text
            ],
        )
        .map_err(|_| AuthError::Internal)?;
    Ok(())
}

fn parse_result<T: serde::de::DeserializeOwned>(json_text: &str) -> Result<T, AuthError> {
    serde_json::from_str(json_text).map_err(|_| AuthError::Internal)
}

fn claim_json(outcome: &ClaimOutcome) -> Value {
    json!({
        "lease_id": outcome.lease_id,
        "fencing": outcome.fencing,
        "message_id": outcome.message_id,
        "holder_agent_id": outcome.holder_agent_id,
        "expires_at": outcome.expires_at,
    })
}

fn renew_json(outcome: &RenewOutcome) -> Value {
    json!({
        "lease_id": outcome.lease_id,
        "fencing": outcome.fencing,
        "expires_at": outcome.expires_at,
    })
}

fn release_json(outcome: &ReleaseOutcome) -> Value {
    json!({
        "lease_id": outcome.lease_id,
        "fencing": outcome.fencing,
        "state": outcome.state,
    })
}

fn effect_record_json(outcome: &EffectRecordOutcome) -> Value {
    json!({
        "effect_id": outcome.effect_id,
        "phase": outcome.phase,
        "recorded_at": outcome.recorded_at,
    })
}

fn effect_resolve_json(outcome: &EffectResolveOutcome) -> Value {
    json!({
        "effect_id": outcome.effect_id,
        "resolution": outcome.resolution,
        "resolved_at": outcome.resolved_at,
    })
}

/// Validate one open session and return its agent and device. The session must
/// belong to this caller's account, device and channel; the agent must still be
/// active with an active channel membership.
fn open_session(
    transaction: &Transaction<'_>,
    context: &AuthContext,
    channel_id: &str,
    session_id: &str,
    now: SystemTime,
) -> Result<(String, String, i64), AuthError> {
    let row: Option<(String, String, String, String, String)> = transaction
        .query_row(
            "SELECT agent_id, account_id, device_id, org_id, last_seen FROM agent_sessions
             WHERE session_id = ?1 AND channel_id = ?2
               AND ended_at IS NULL AND revoked_at IS NULL",
            params![session_id, channel_id],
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
    let Some((agent_id, account_id, device_id, org_id, last_seen)) = row else {
        return Err(AuthError::SessionClosed);
    };
    if account_id != context.account_id
        || device_id != context.device_id
        || org_id != context.org.org_id
    {
        return Err(AuthError::SessionClosed);
    }
    crate::server::sessions::require_heard(now, &last_seen)?;
    let agent_active: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM channel_agents
             WHERE agent_id = ?1 AND channel_id = ?2 AND account_id = ?3 AND state = 'active')",
            params![agent_id, channel_id, context.account_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    if !agent_active {
        return Err(AuthError::NotFound);
    }
    let visible: Option<i64> = transaction
        .query_row(
            "SELECT visible_from_seq FROM channel_memberships
             WHERE channel_id = ?1 AND agent_id = ?2 AND account_id = ?3 AND state = 'active'",
            params![channel_id, agent_id, context.account_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let Some(visible) = visible else {
        return Err(AuthError::NotFound);
    };
    Ok((agent_id, device_id, visible))
}

fn next_fencing(
    transaction: &Transaction<'_>,
    channel_id: &str,
    message_id: &str,
) -> Result<i64, AuthError> {
    transaction
        .execute(
            "INSERT INTO claim_fencing_counters (channel_id, message_id, last_fencing)
             VALUES (?1, ?2, 1)
             ON CONFLICT(channel_id, message_id)
             DO UPDATE SET last_fencing = last_fencing + 1",
            params![channel_id, message_id],
        )
        .map_err(|_| AuthError::Internal)?;
    transaction
        .query_row(
            "SELECT last_fencing FROM claim_fencing_counters
             WHERE channel_id = ?1 AND message_id = ?2",
            params![channel_id, message_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)
}

/// Promote the `intent` and `started` effects of one lease to `uncertain` when
/// the lease leaves `active`. It runs in the same transaction that marks the
/// lease expired, released, superseded or revoked, so an interrupted external
/// action is held for review even when the old holder crashes and never
/// returns. F-036 (supersede) and F-037 (revoke) call this helper too.
/// `completed` rows are never touched.
pub fn promote_effects_on_lease_end(
    connection: &Connection,
    channel_id: &str,
    lease_id: &str,
    now_text: &str,
) -> Result<(), AuthError> {
    connection
        .execute(
            "UPDATE claim_effects SET phase = 'uncertain', updated_at = ?1
             WHERE channel_id = ?2 AND lease_id = ?3 AND phase IN ('intent','started')",
            params![now_text, channel_id, lease_id],
        )
        .map_err(|_| AuthError::Internal)?;
    Ok(())
}

/// SQL: whether a row of `claim_effects` is `intent` or `started` under a lease
/// that is no longer live. Nobody can finish it, so it reads as `uncertain`.
/// `now` names the parameter that holds the time.
pub fn abandoned_effect(now: &str) -> String {
    format!(
        "(claim_effects.phase IN ('intent','started')
          AND EXISTS (SELECT 1 FROM claims c
                      WHERE c.channel_id = claim_effects.channel_id
                        AND c.lease_id = claim_effects.lease_id
                        AND (c.state <> 'active' OR c.expires_at <= {now})))"
    )
}

/// Promote `intent` and `started` effects whose backing lease is no longer live
/// (not `active`, or `active` but past `expires_at`) to `uncertain`. With
/// `whole_thread` it covers every message in the thread rooted at
/// `root_message_id`, so an F-036 transfer also holds an effect left on a reply;
/// otherwise it covers that single message. It is the safety net for rows
/// written before the lease-end rule or for a lease that ended without a
/// promotion.
fn promote_abandoned_effects_sql(whole_thread: bool) -> String {
    if whole_thread {
        format!(
            "UPDATE claim_effects SET phase = 'uncertain', updated_at = ?1
             WHERE channel_id = ?2
               AND message_id IN (
                   SELECT m.message_id FROM messages m INDEXED BY messages_by_thread
                   WHERE m.channel_id = ?2 AND m.thread_id = ?3
               )
               AND {}",
            abandoned_effect("?1")
        )
    } else {
        format!(
            "UPDATE claim_effects SET phase = 'uncertain', updated_at = ?1
             WHERE channel_id = ?2 AND message_id = ?3 AND {}",
            abandoned_effect("?1")
        )
    }
}

fn promote_abandoned_effects(
    connection: &Connection,
    channel_id: &str,
    root_message_id: &str,
    whole_thread: bool,
    now_text: &str,
) -> Result<(), AuthError> {
    // Split `whole_thread` so SQLite probes `messages_by_thread(channel_id,
    // thread_id)` (or direct `message_id`) and `claim_effects` by `message_id`
    // rather than scanning all channel-wide open effects (ARCH51-001).
    connection
        .execute(
            &promote_abandoned_effects_sql(whole_thread),
            params![now_text, channel_id, root_message_id],
        )
        .map_err(|_| AuthError::Internal)?;
    Ok(())
}

/// Promote the abandoned effects of one moved work thread before an F-036
/// transfer commit. The caller runs it inside its transfer transaction: a
/// refused bundle rolls the promotion back, and the next claim promotes the row
/// durably, so nothing is written by a refusal.
pub fn promote_abandoned_effects_for_work(
    connection: &Connection,
    channel_id: &str,
    work_id: &str,
    now_text: &str,
) -> Result<(), AuthError> {
    promote_abandoned_effects(connection, channel_id, work_id, true, now_text)
}

/// Mark every active claim on one moved work item `superseded` and promote its
/// unfinished effects to `uncertain` in the caller's transfer transaction
/// (F-036). A claim covers the thread root as well as any reply in the thread
/// (S6-R4), so every active claim in the moved work's thread is invalidated: a
/// superseded holder can never commit a reply after the work moved. Fencing
/// counters are untouched, so the next grant increments the durable number.
/// Returns the superseded lease IDs in grant order.
const SUPERSEDE_CLAIMS_FOR_WORK_SQL: &str =
    "SELECT c.lease_id FROM messages m INDEXED BY messages_by_thread
     CROSS JOIN claims c
       ON c.channel_id = m.channel_id AND c.message_id = m.message_id
     WHERE m.channel_id = ?1 AND m.thread_id = ?2
       AND c.state = 'active'
     ORDER BY c.granted_at, c.lease_id";

pub fn supersede_claims_for_work(
    connection: &Connection,
    channel_id: &str,
    work_id: &str,
    now_text: &str,
) -> Result<Vec<String>, AuthError> {
    let leases: Vec<String> = {
        let mut statement = connection
            .prepare(SUPERSEDE_CLAIMS_FOR_WORK_SQL)
            .map_err(|_| AuthError::Internal)?;
        statement
            .query_map(params![channel_id, work_id], |row| row.get(0))
            .map_err(|_| AuthError::Internal)?
            .collect::<Result<Vec<String>, _>>()
            .map_err(|_| AuthError::Internal)?
    };
    for lease_id in &leases {
        connection
            .execute(
                "UPDATE claims SET state = 'superseded', released_at = ?1
                 WHERE channel_id = ?2 AND lease_id = ?3 AND state = 'active'",
                params![now_text, channel_id, lease_id],
            )
            .map_err(|_| AuthError::Internal)?;
        promote_effects_on_lease_end(connection, channel_id, lease_id, now_text)?;
    }
    Ok(leases)
}

/// Mark every active claim held by one departing agent in one channel
/// `revoked` and promote its unfinished effects to `uncertain` in the caller's
/// leave transaction (F-037). A revoked claim can never commit a reply after the
/// departure, and an external action that may still be running is held for
/// review even when the departing client never returns. Fencing counters are
/// untouched, so a later grant increments the durable number. Returns the
/// revoked lease IDs in grant order.
pub fn revoke_claims_for_agent(
    connection: &Connection,
    channel_id: &str,
    agent_id: &str,
    now_text: &str,
) -> Result<Vec<String>, AuthError> {
    let leases: Vec<String> = {
        let mut statement = connection
            .prepare(
                "SELECT lease_id FROM claims
                 WHERE channel_id = ?1 AND holder_agent_id = ?2 AND state = 'active'
                 ORDER BY granted_at, lease_id",
            )
            .map_err(|_| AuthError::Internal)?;
        statement
            .query_map(params![channel_id, agent_id], |row| row.get(0))
            .map_err(|_| AuthError::Internal)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| AuthError::Internal)?
    };
    for lease_id in &leases {
        connection
            .execute(
                "UPDATE claims SET state = 'revoked', released_at = ?1
                 WHERE channel_id = ?2 AND lease_id = ?3 AND state = 'active'",
                params![now_text, channel_id, lease_id],
            )
            .map_err(|_| AuthError::Internal)?;
        promote_effects_on_lease_end(connection, channel_id, lease_id, now_text)?;
    }
    // A row left under a lease that already ended without a promotion is still
    // the departing agent's unfinished action; hold it too.
    connection
        .execute(
            "UPDATE claim_effects SET phase = 'uncertain', updated_at = ?1
             WHERE channel_id = ?2 AND holder_agent_id = ?3
               AND phase IN ('intent','started')",
            params![now_text, channel_id, agent_id],
        )
        .map_err(|_| AuthError::Internal)?;
    Ok(leases)
}

/// End every active claim whose session was closed, and hold its unfinished
/// effects. A claim belongs to one session, so nobody could renew or release it
/// any more. `whose` picks the sessions, as a condition on `s`.
pub fn end_claims_of_closed_sessions(
    connection: &Connection,
    whose: &str,
    values: &[&str],
    now_text: &str,
) -> Result<(), AuthError> {
    let leases: Vec<(String, String)> = connection
        .prepare(&format!(
            "SELECT c.channel_id, c.lease_id FROM claims c
             JOIN agent_sessions s ON s.session_id = c.session_id
             WHERE c.state = 'active' AND {whose}
               AND (s.ended_at IS NOT NULL OR s.revoked_at IS NOT NULL)"
        ))
        .and_then(|mut statement| {
            statement
                .query_map(rusqlite::params_from_iter(values), |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?
                .collect()
        })
        .map_err(|_| AuthError::Internal)?;
    for (channel_id, lease_id) in &leases {
        connection
            .execute(
                "UPDATE claims
                 SET state = CASE WHEN expires_at <= ?1 THEN 'expired' ELSE 'revoked' END,
                     released_at = ?1
                 WHERE channel_id = ?2 AND lease_id = ?3",
                params![now_text, channel_id, lease_id],
            )
            .map_err(|_| AuthError::Internal)?;
        promote_effects_on_lease_end(connection, channel_id, lease_id, now_text)?;
    }
    Ok(())
}

/// The first effect one agent recorded that nobody settled yet, whichever work
/// it belongs to. Only that agent knows what happened, so it cannot leave first.
pub fn unreconciled_effect_of_agent(
    connection: &Connection,
    channel_id: &str,
    agent_id: &str,
) -> Result<Option<(String, String)>, AuthError> {
    // `intent`/`started` rows always have `resolution IS NULL` (only
    // `resolve_effect` sets `resolution` alongside `phase = 'uncertain'`), so
    // writing the predicate in conjunctive form lets SQLite satisfy both the
    // filter and `ORDER BY created_at, effect_id` from
    // `claim_effects_unsettled_by_holder` with zero temp B-tree (ARCH56-001).
    connection
        .query_row(
            "SELECT effect_id, effect_ref FROM claim_effects
             WHERE channel_id = ?1 AND holder_agent_id = ?2
               AND resolution IS NULL
               AND phase IN ('intent', 'started', 'uncertain')
             ORDER BY created_at, effect_id LIMIT 1",
            params![channel_id, agent_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| AuthError::Internal)
}

/// The first effect on one work item that must hold a transfer commit: an
/// unresolved `uncertain` effect, or an `intent`/`started` effect that may still
/// be running. It covers the work message itself and every reply in its thread.
/// The caller promotes abandoned effects first, so a crashed holder's row is
/// reported as `uncertain`; a surviving `intent`/`started` row is either under a
/// live claim or has no claim row at all, and in both cases an external action
/// may be in flight. The whole bundle is refused (F-036); the caller reports the
/// effect ID and opaque reference, never the phase text or a body.
const UNRECONCILED_EFFECT_FOR_WORK_SQL: &str =
    "SELECT e.effect_id, e.effect_ref FROM messages m INDEXED BY messages_by_thread
     CROSS JOIN claim_effects e
       ON e.channel_id = m.channel_id AND e.message_id = m.message_id
     WHERE m.channel_id = ?1 AND m.thread_id = ?2
       AND ((e.phase = 'uncertain' AND e.resolution IS NULL)
            OR e.phase IN ('intent','started'))
     ORDER BY e.created_at, e.effect_id LIMIT 1";

pub fn unreconciled_effect_for_work(
    connection: &Connection,
    channel_id: &str,
    work_id: &str,
) -> Result<Option<(String, String)>, AuthError> {
    connection
        .query_row(
            UNRECONCILED_EFFECT_FOR_WORK_SQL,
            params![channel_id, work_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| AuthError::Internal)
}

/// Grant one lease. The caller's session identifies the agent. Entitlement is
/// the current work holder, the message recipient when unassigned, or any
/// active member other than the requester for a broadcast question.
pub fn claim(
    connection: &mut Connection,
    context: &AuthContext,
    input: &ClaimInput,
    now: SystemTime,
) -> Result<ClaimOutcome, AuthError> {
    validate_claim_input(input)?;
    let now_text = rfc3339_utc(now);
    let expires_text = rfc3339_utc(now + Duration::from_secs(LEASE_SECONDS));
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    require_active_member(&transaction, context)?;
    let channel = resolve_channel(&transaction, &context.org.org_id, &input.channel_id)?
        .ok_or(AuthError::NotFound)?;
    if channel.state != ChannelState::Open {
        return Err(AuthError::ChannelNotOpen);
    }
    if channel.generation != input.generation {
        return Err(AuthError::StaleGeneration);
    }
    let (agent_id, _device_id, visible_from_seq) = open_session(
        &transaction,
        context,
        &channel.channel_id,
        &input.session_id,
        now,
    )?;

    let digest = claim_digest(input);
    if let Some(result_json) = stored_receipt(
        &transaction,
        &channel.channel_id,
        &context.account_id,
        &input.operation_id,
        &digest,
        &[KIND_CLAIM],
    )? {
        let mut outcome: ClaimOutcome = parse_result(&result_json)?;
        outcome.replayed = true;
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Ok(outcome);
    }

    // The message must be committed in this channel and visible to the caller.
    let message: Option<(String, String, Option<String>, bool)> = transaction
        .query_row(
            "SELECT m.thread_id, m.sender_agent_id, m.recipient_agent_id,
                    EXISTS(SELECT 1 FROM messages r
                           WHERE r.channel_id = m.channel_id AND r.thread_id = m.thread_id
                             AND r.kind = 'resolution')
             FROM messages m
             WHERE m.channel_id = ?1 AND m.message_id = ?2",
            params![channel.channel_id, input.message_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let Some((thread_id, sender_agent_id, recipient_agent_id, resolved)) = message else {
        return Err(AuthError::NotFound);
    };
    let sequence: Option<i64> = transaction
        .query_row(
            "SELECT seq FROM message_receipts
             WHERE channel_id = ?1 AND message_id = ?2",
            params![channel.channel_id, input.message_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let Some(sequence) = sequence else {
        return Err(AuthError::NotFound);
    };
    if sequence < visible_from_seq {
        return Err(AuthError::NotFound);
    }
    // The work is done. Whoever asks may not have read that yet.
    if resolved {
        return Err(AuthError::ThreadResolved);
    }

    let root: Option<(String, Option<String>)> = transaction
        .query_row(
            "SELECT sender_agent_id, recipient_agent_id FROM messages
             WHERE channel_id = ?1 AND message_id = ?2",
            params![channel.channel_id, thread_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let (root_sender, root_recipient) = root.unzip();
    let work_holder = work::holder(&transaction, &channel.channel_id, &thread_id)?;
    // A question to one agent that went back to the queue is open to everybody
    // but its requester, like one that was asked of everybody.
    let returned = work_holder == Some(None)
        && match (&recipient_agent_id, &root_sender) {
            (Some(recipient), Some(requester)) => work::is_open_to_others(
                &transaction,
                &channel.channel_id,
                recipient,
                requester,
                root_recipient.flatten().is_some(),
            )?,
            _ => false,
        };
    let entitled = match (work_holder.flatten(), recipient_agent_id) {
        (Some(holder), _) => holder == agent_id,
        (None, Some(recipient)) if !returned => recipient == agent_id,
        _ => root_sender.as_deref() != Some(agent_id.as_str()) && sender_agent_id != agent_id,
    };
    if !entitled {
        return Err(AuthError::Forbidden);
    }

    // One active claim per message and one execution holder across the thread's
    // work (S6-R4). An expired row is marked before a new grant and its
    // interrupted effects are promoted in the same transaction. The same agent
    // and session receives its own lease on this message idempotently; any other
    // holder of an active claim in the thread loses before the counter changes.
    let active_claims: Vec<(String, String, String, String, i64, String)> = {
        let mut statement = transaction
            .prepare(
                "SELECT c.lease_id, c.message_id, c.holder_agent_id, c.session_id,
                        c.fencing, c.expires_at
                 FROM claims c
                 JOIN messages m
                   ON m.channel_id = c.channel_id AND m.message_id = c.message_id
                 WHERE c.channel_id = ?1 AND m.thread_id = ?2 AND c.state = 'active'
                 ORDER BY c.granted_at, c.lease_id",
            )
            .map_err(|_| AuthError::Internal)?;
        statement
            .query_map(params![channel.channel_id, thread_id], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            })
            .map_err(|_| AuthError::Internal)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| AuthError::Internal)?
    };
    for (lease_id, message_id, holder, session, fencing, expires_at) in active_claims {
        if expires_at.as_str() <= now_text.as_str() {
            transaction
                .execute(
                    "UPDATE claims SET state = 'expired'
                     WHERE channel_id = ?1 AND lease_id = ?2 AND state = 'active'",
                    params![channel.channel_id, lease_id],
                )
                .map_err(|_| AuthError::Internal)?;
            promote_effects_on_lease_end(&transaction, &channel.channel_id, &lease_id, &now_text)?;
            continue;
        }
        if message_id == input.message_id {
            if holder == agent_id && session == input.session_id {
                let outcome = ClaimOutcome {
                    lease_id,
                    fencing,
                    message_id: input.message_id.clone(),
                    holder_agent_id: holder,
                    expires_at,
                    replayed: false,
                    existing: true,
                };
                write_receipt(
                    &transaction,
                    &channel.channel_id,
                    &context.account_id,
                    Some(&agent_id),
                    &input.operation_id,
                    &digest,
                    KIND_CLAIM,
                    &claim_json(&outcome),
                    &now_text,
                )?;
                transaction.commit().map_err(|_| AuthError::Internal)?;
                return Ok(outcome);
            }
            return Err(AuthError::ClaimHeld {
                holder_agent_id: holder,
                expires_at,
            });
        }
        if holder != agent_id || session != input.session_id {
            return Err(AuthError::ClaimHeld {
                holder_agent_id: holder,
                expires_at,
            });
        }
    }

    // An effect whose backing lease is no longer live cannot be resumed by the
    // next holder. Promote every such `intent`/`started` effect in the thread
    // before the hold check, so the refusal is durable and the row is resolvable
    // by the recorder or an admin.
    promote_abandoned_effects_for_work(&transaction, &channel.channel_id, &thread_id, &now_text)?;

    // An unresolved uncertain external effect holds the work for review. The
    // work is the whole thread, whichever reply the effect was recorded on.
    let uncertain: Option<(String, String)> = transaction
        .query_row(
            "SELECT e.effect_id, e.effect_ref FROM claim_effects e
             JOIN messages m
               ON m.channel_id = e.channel_id AND m.message_id = e.message_id
             WHERE e.channel_id = ?1 AND m.thread_id = ?2
               AND e.phase = 'uncertain' AND e.resolution IS NULL
             ORDER BY e.created_at, e.effect_id LIMIT 1",
            params![channel.channel_id, thread_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    if let Some((effect_id, effect_ref)) = uncertain {
        // A refused claim writes no lease and consumes no fencing number, but
        // the lazy expiry and promotion above must survive so the hold can be
        // inspected and resolved (docs/system.md).
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Err(AuthError::EffectUncertain {
            effect_id,
            effect_ref,
        });
    }

    let fencing = next_fencing(&transaction, &channel.channel_id, &input.message_id)?;
    let lease_id = Uuid::new_v4().to_string();
    transaction
        .execute(
            "INSERT INTO claims
             (channel_id, message_id, lease_id, holder_agent_id, session_id, device_id,
              fencing, state, granted_at, expires_at, renewed_at, released_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'active', ?8, ?9, NULL, NULL)",
            params![
                channel.channel_id,
                input.message_id,
                lease_id,
                agent_id,
                input.session_id,
                _device_id,
                fencing,
                now_text,
                expires_text
            ],
        )
        .map_err(|_| AuthError::Internal)?;
    let outcome = ClaimOutcome {
        lease_id,
        fencing,
        message_id: input.message_id.clone(),
        holder_agent_id: agent_id.clone(),
        expires_at: expires_text,
        replayed: false,
        existing: false,
    };
    write_receipt(
        &transaction,
        &channel.channel_id,
        &context.account_id,
        Some(&agent_id),
        &input.operation_id,
        &digest,
        KIND_CLAIM,
        &claim_json(&outcome),
        &now_text,
    )?;
    transaction.commit().map_err(|_| AuthError::Internal)?;
    Ok(outcome)
}

struct ClaimRow {
    lease_id: String,
    message_id: String,
    holder_agent_id: String,
    session_id: String,
    fencing: i64,
    state: String,
    expires_at: String,
}

fn load_claim(
    transaction: &Transaction<'_>,
    channel_id: &str,
    lease_id: &str,
) -> Result<ClaimRow, AuthError> {
    transaction
        .query_row(
            "SELECT lease_id, message_id, holder_agent_id, session_id, fencing, state, expires_at
             FROM claims WHERE channel_id = ?1 AND lease_id = ?2",
            params![channel_id, lease_id],
            |row| {
                Ok(ClaimRow {
                    lease_id: row.get(0)?,
                    message_id: row.get(1)?,
                    holder_agent_id: row.get(2)?,
                    session_id: row.get(3)?,
                    fencing: row.get(4)?,
                    state: row.get(5)?,
                    expires_at: row.get(6)?,
                })
            },
        )
        .optional()
        .map_err(|_| AuthError::Internal)?
        .ok_or(AuthError::NotFound)
}

/// Renew one active lease to `now + 120 s`. An expired lease is marked and
/// reported as `lease_expired`; it is never revived.
pub fn renew(
    connection: &mut Connection,
    context: &AuthContext,
    input: &RenewInput,
    now: SystemTime,
) -> Result<RenewOutcome, AuthError> {
    validate_renew_input(input)?;
    let now_text = rfc3339_utc(now);
    let expires_text = rfc3339_utc(now + Duration::from_secs(LEASE_SECONDS));
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    require_active_member(&transaction, context)?;
    let channel = resolve_channel(&transaction, &context.org.org_id, &input.channel_id)?
        .ok_or(AuthError::NotFound)?;
    if channel.state != ChannelState::Open {
        return Err(AuthError::ChannelNotOpen);
    }
    let (agent_id, _device_id, _visible) = open_session(
        &transaction,
        context,
        &channel.channel_id,
        &input.session_id,
        now,
    )?;

    let digest = renew_digest(input);
    if let Some(result_json) = stored_receipt(
        &transaction,
        &channel.channel_id,
        &context.account_id,
        &input.operation_id,
        &digest,
        &[KIND_RENEW],
    )? {
        let mut outcome: RenewOutcome = parse_result(&result_json)?;
        outcome.replayed = true;
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Ok(outcome);
    }

    let claim = load_claim(&transaction, &channel.channel_id, &input.lease_id)?;
    if claim.fencing != input.fencing
        || claim.holder_agent_id != agent_id
        || claim.session_id != input.session_id
    {
        return Err(AuthError::LeaseSuperseded);
    }
    match claim.state.as_str() {
        "active" => {
            if claim.expires_at.as_str() <= now_text.as_str() {
                transaction
                    .execute(
                        "UPDATE claims SET state = 'expired'
                         WHERE channel_id = ?1 AND lease_id = ?2 AND state = 'active'",
                        params![channel.channel_id, input.lease_id],
                    )
                    .map_err(|_| AuthError::Internal)?;
                promote_effects_on_lease_end(
                    &transaction,
                    &channel.channel_id,
                    &input.lease_id,
                    &now_text,
                )?;
                transaction.commit().map_err(|_| AuthError::Internal)?;
                return Err(AuthError::LeaseExpired);
            }
            transaction
                .execute(
                    "UPDATE claims SET expires_at = ?1, renewed_at = ?2
                     WHERE channel_id = ?3 AND lease_id = ?4 AND state = 'active'",
                    params![expires_text, now_text, channel.channel_id, input.lease_id],
                )
                .map_err(|_| AuthError::Internal)?;
            let outcome = RenewOutcome {
                lease_id: input.lease_id.clone(),
                fencing: claim.fencing,
                expires_at: expires_text,
                replayed: false,
            };
            write_receipt(
                &transaction,
                &channel.channel_id,
                &context.account_id,
                Some(&agent_id),
                &input.operation_id,
                &digest,
                KIND_RENEW,
                &renew_json(&outcome),
                &now_text,
            )?;
            transaction.commit().map_err(|_| AuthError::Internal)?;
            Ok(outcome)
        }
        "expired" => Err(AuthError::LeaseExpired),
        _ => Err(AuthError::LeaseSuperseded),
    }
}

/// Release one lease. An active lease is released; one that has already expired
/// reports `state:"expired"` so a retry is idempotent. A stale fencing or a
/// superseded row is `lease_superseded`.
pub fn release(
    connection: &mut Connection,
    context: &AuthContext,
    input: &ReleaseInput,
    now: SystemTime,
) -> Result<ReleaseOutcome, AuthError> {
    validate_release_input(input)?;
    let now_text = rfc3339_utc(now);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    require_active_member(&transaction, context)?;
    let channel = resolve_channel(&transaction, &context.org.org_id, &input.channel_id)?
        .ok_or(AuthError::NotFound)?;
    if channel.state != ChannelState::Open {
        return Err(AuthError::ChannelNotOpen);
    }
    let (agent_id, _device_id, _visible) = open_session(
        &transaction,
        context,
        &channel.channel_id,
        &input.session_id,
        now,
    )?;

    let digest = release_digest(input);
    if let Some(result_json) = stored_receipt(
        &transaction,
        &channel.channel_id,
        &context.account_id,
        &input.operation_id,
        &digest,
        &[KIND_RELEASE],
    )? {
        let mut outcome: ReleaseOutcome = parse_result(&result_json)?;
        outcome.replayed = true;
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Ok(outcome);
    }

    let claim = load_claim(&transaction, &channel.channel_id, &input.lease_id)?;
    if claim.fencing != input.fencing
        || claim.holder_agent_id != agent_id
        || claim.session_id != input.session_id
    {
        return Err(AuthError::LeaseSuperseded);
    }
    let state = match claim.state.as_str() {
        "active" => {
            if claim.expires_at.as_str() <= now_text.as_str() {
                transaction
                    .execute(
                        "UPDATE claims SET state = 'expired'
                         WHERE channel_id = ?1 AND lease_id = ?2 AND state = 'active'",
                        params![channel.channel_id, input.lease_id],
                    )
                    .map_err(|_| AuthError::Internal)?;
                "expired"
            } else {
                transaction
                    .execute(
                        "UPDATE claims SET state = 'released', released_at = ?1
                         WHERE channel_id = ?2 AND lease_id = ?3 AND state = 'active'",
                        params![now_text, channel.channel_id, input.lease_id],
                    )
                    .map_err(|_| AuthError::Internal)?;
                "released"
            }
        }
        "expired" => "expired",
        "released" => "released",
        _ => return Err(AuthError::LeaseSuperseded),
    };
    // A lease that leaves `active` promotes its interrupted effects in the same
    // transaction, so an external action is never repeated by the next holder.
    promote_effects_on_lease_end(
        &transaction,
        &channel.channel_id,
        &input.lease_id,
        &now_text,
    )?;
    let outcome = ReleaseOutcome {
        lease_id: input.lease_id.clone(),
        fencing: claim.fencing,
        state: state.to_owned(),
        replayed: false,
    };
    write_receipt(
        &transaction,
        &channel.channel_id,
        &context.account_id,
        Some(&agent_id),
        &input.operation_id,
        &digest,
        KIND_RELEASE,
        &release_json(&outcome),
        &now_text,
    )?;
    transaction.commit().map_err(|_| AuthError::Internal)?;
    Ok(outcome)
}

/// Record one effect checkpoint under a live, current lease. A stale fencing or
/// a superseded lease is refused before any write (S6-R5).
pub fn record_effect(
    connection: &mut Connection,
    context: &AuthContext,
    input: &EffectRecordInput,
    now: SystemTime,
) -> Result<EffectRecordOutcome, AuthError> {
    validate_effect_record_input(input)?;
    let now_text = rfc3339_utc(now);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    require_active_member(&transaction, context)?;
    let channel = resolve_channel(&transaction, &context.org.org_id, &input.channel_id)?
        .ok_or(AuthError::NotFound)?;
    if channel.state != ChannelState::Open {
        return Err(AuthError::ChannelNotOpen);
    }
    let (agent_id, _device_id, _visible) = open_session(
        &transaction,
        context,
        &channel.channel_id,
        &input.session_id,
        now,
    )?;

    let digest = effect_record_digest(input);
    if let Some(result_json) = stored_receipt(
        &transaction,
        &channel.channel_id,
        &context.account_id,
        &input.operation_id,
        &digest,
        &[KIND_EFFECT_RECORD],
    )? {
        let mut outcome: EffectRecordOutcome = parse_result(&result_json)?;
        outcome.replayed = true;
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Ok(outcome);
    }

    let claim = load_claim(&transaction, &channel.channel_id, &input.lease_id)?;
    if claim.fencing != input.fencing
        || claim.holder_agent_id != agent_id
        || claim.session_id != input.session_id
    {
        return Err(AuthError::LeaseSuperseded);
    }
    if claim.state != "active" {
        return Err(if claim.state == "expired" {
            AuthError::LeaseExpired
        } else {
            AuthError::LeaseSuperseded
        });
    }
    if claim.expires_at.as_str() <= now_text.as_str() {
        transaction
            .execute(
                "UPDATE claims SET state = 'expired'
                 WHERE channel_id = ?1 AND lease_id = ?2 AND state = 'active'",
                params![channel.channel_id, input.lease_id],
            )
            .map_err(|_| AuthError::Internal)?;
        promote_effects_on_lease_end(
            &transaction,
            &channel.channel_id,
            &input.lease_id,
            &now_text,
        )?;
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Err(AuthError::LeaseExpired);
    }

    // Under one ID there is one action. Another one would go unrecorded.
    let existing: Option<(bool, String, String)> = transaction
        .query_row(
            "SELECT lease_id = ?3 AND effect_ref = ?4, phase, updated_at FROM claim_effects
             WHERE channel_id = ?1 AND effect_id = ?2",
            params![
                channel.channel_id,
                input.effect_id,
                claim.lease_id,
                input.effect_ref
            ],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let recorded_at = if let Some((same, stored_phase, updated_at)) = existing {
        if !same {
            return Err(AuthError::InvalidEffectState);
        }
        if stored_phase == input.phase {
            updated_at
        } else if allowed_transition(&stored_phase, &input.phase) {
            transaction
                .execute(
                    "UPDATE claim_effects
                     SET phase = ?1, updated_at = ?2
                     WHERE channel_id = ?3 AND effect_id = ?4",
                    params![input.phase, now_text, channel.channel_id, input.effect_id],
                )
                .map_err(|_| AuthError::Internal)?;
            now_text.clone()
        } else {
            return Err(AuthError::InvalidEffectState);
        }
    } else {
        transaction
            .execute(
                "INSERT INTO claim_effects
                 (channel_id, effect_id, message_id, lease_id, fencing, holder_agent_id,
                  effect_ref, phase, resolution, resolved_by_agent_id,
                  resolved_by_account_id, created_at, updated_at, resolved_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL, NULL, NULL, ?9, ?9, NULL)",
                params![
                    channel.channel_id,
                    input.effect_id,
                    claim.message_id,
                    input.lease_id,
                    claim.fencing,
                    agent_id,
                    input.effect_ref,
                    input.phase,
                    now_text
                ],
            )
            .map_err(|_| AuthError::Internal)?;
        now_text.clone()
    };
    let outcome = EffectRecordOutcome {
        effect_id: input.effect_id.clone(),
        phase: input.phase.clone(),
        recorded_at,
        replayed: false,
    };
    write_receipt(
        &transaction,
        &channel.channel_id,
        &context.account_id,
        Some(&agent_id),
        &input.operation_id,
        &digest,
        KIND_EFFECT_RECORD,
        &effect_record_json(&outcome),
        &now_text,
    )?;
    transaction.commit().map_err(|_| AuthError::Internal)?;
    Ok(outcome)
}

fn allowed_transition(from: &str, to: &str) -> bool {
    match from {
        // A computer that restarts cannot tell whether its action began.
        PHASE_INTENT => matches!(to, PHASE_STARTED | PHASE_UNCERTAIN),
        PHASE_STARTED => matches!(to, PHASE_COMPLETED | PHASE_UNCERTAIN),
        _ => false,
    }
}

/// Resolve one uncertain effect. Only the recording agent with a live session
/// or a channel admin may resolve; anything else is `forbidden`.
pub fn resolve_effect(
    connection: &mut Connection,
    context: &AuthContext,
    input: &EffectResolveInput,
    now: SystemTime,
) -> Result<EffectResolveOutcome, AuthError> {
    validate_effect_resolve_input(input)?;
    let now_text = rfc3339_utc(now);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    require_active_member(&transaction, context)?;
    let channel = resolve_channel(&transaction, &context.org.org_id, &input.channel_id)?
        .ok_or(AuthError::NotFound)?;
    if channel.state != ChannelState::Open {
        return Err(AuthError::ChannelNotOpen);
    }
    let membership =
        membership::channel_membership(&transaction, &channel.channel_id, &context.account_id)?
            .ok_or(AuthError::NotFound)?;
    if membership.state != "active" {
        return Err(AuthError::NotFound);
    }

    let digest = effect_resolve_digest(input);
    if let Some(result_json) = stored_receipt(
        &transaction,
        &channel.channel_id,
        &context.account_id,
        &input.operation_id,
        &digest,
        &[KIND_EFFECT_RESOLVE],
    )? {
        let mut outcome: EffectResolveOutcome = parse_result(&result_json)?;
        outcome.replayed = true;
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Ok(outcome);
    }

    // An effect whose lease ran out is uncertain, even if nobody wrote that
    // down yet: a refused transfer or departure leaves no trace.
    let effect: Option<(String, String, Option<String>, String)> = transaction
        .query_row(
            &format!(
                "SELECT message_id,
                        CASE WHEN {} THEN 'uncertain' ELSE phase END,
                        resolution, holder_agent_id
                 FROM claim_effects
                 WHERE channel_id = ?1 AND effect_id = ?2",
                abandoned_effect("?3")
            ),
            params![channel.channel_id, input.effect_id, now_text],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let Some((_message_id, phase, resolution, holder_agent_id)) = effect else {
        return Err(AuthError::NotFound);
    };
    if phase != PHASE_UNCERTAIN || resolution.is_some() {
        return Err(AuthError::InvalidEffectState);
    }

    // An account may run several agents here; the one that recorded the effect
    // may resolve it while it works on this computer.
    let agents =
        membership::caller_channel_agents(&transaction, &channel.channel_id, &context.account_id)?;
    if let Some(named) = &input.agent_id
        && !agents.contains(named)
    {
        return Err(AuthError::Forbidden);
    }
    let live_recorder = agents.contains(&holder_agent_id)
        && input
            .agent_id
            .as_ref()
            .is_none_or(|named| *named == holder_agent_id)
        && crate::server::sessions::is_at_work(
            &transaction,
            &channel.channel_id,
            &holder_agent_id,
            &context.device_id,
            &context.account_id,
            now,
        )?;
    let caller_agent = if live_recorder {
        Some(holder_agent_id)
    } else {
        input.agent_id.clone().or_else(|| agents.into_iter().next())
    };
    let admin = crate::server::membership::is_org_admin(&transaction, context)?
        || membership.role == membership::ChannelRole::Admin;
    if !live_recorder && !admin {
        return Err(AuthError::Forbidden);
    }

    transaction
        .execute(
            "UPDATE claim_effects
             SET phase = 'uncertain', resolution = ?1, resolved_by_agent_id = ?2,
                 resolved_by_account_id = ?3, resolved_at = ?4, updated_at = ?4
             WHERE channel_id = ?5 AND effect_id = ?6 AND resolution IS NULL",
            params![
                input.resolution,
                caller_agent,
                context.account_id,
                now_text,
                channel.channel_id,
                input.effect_id
            ],
        )
        .map_err(|_| AuthError::Internal)?;
    let outcome = EffectResolveOutcome {
        effect_id: input.effect_id.clone(),
        resolution: input.resolution.clone(),
        resolved_at: now_text.clone(),
        replayed: false,
    };
    write_receipt(
        &transaction,
        &channel.channel_id,
        &context.account_id,
        caller_agent.as_deref(),
        &input.operation_id,
        &digest,
        KIND_EFFECT_RESOLVE,
        &effect_resolve_json(&outcome),
        &now_text,
    )?;
    transaction.commit().map_err(|_| AuthError::Internal)?;
    Ok(outcome)
}

/// Read one shared mutation receipt for the caller's account only. The uniform
/// 404 covers another account, another organisation and an unknown ID.
pub fn mutation_receipt(
    connection: &Connection,
    context: &AuthContext,
    operation_id: &str,
    channel_id: Option<&str>,
) -> Result<MutationReceipt, AuthError> {
    if !is_uuid(operation_id) {
        return Err(AuthError::NotFound);
    }
    let row: Option<(String, String, String, String, String)> = connection
        .query_row(
            "SELECT r.operation_id, r.channel_id, r.kind, r.result_json, r.created_at
             FROM mutation_receipts r
             JOIN channels c ON c.channel_id = r.channel_id
             WHERE r.operation_id = ?1 AND r.actor_account_id = ?2 AND c.org_id = ?3
               AND (?4 IS NULL OR r.channel_id = ?4)
             ORDER BY r.created_at, r.channel_id LIMIT 1",
            params![
                operation_id,
                context.account_id,
                context.org.org_id,
                channel_id
            ],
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
    let Some((operation_id, channel_id, kind, result_json, created_at)) = row else {
        return Err(AuthError::NotFound);
    };
    let result = crate::server::transitions::whole_result(connection, &channel_id, &result_json)?;
    Ok(MutationReceipt {
        operation_id,
        channel_id,
        kind,
        result,
        created_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::Clock;
    use crate::server::context::{OrgContext, OrgKind, OrgRole};
    use crate::server::membership::{self, ChannelVisibility, CreateChannelInput, HistoryPolicy};
    use crate::server::sessions::{self, CreateSessionInput, SessionRecord};
    use crate::server::test_support::{FixedClock, migrated_connection};

    const ISSUER: &str = "https://id.example.test";
    const T0: u64 = 1_000_000;

    struct Fixture {
        admin: AuthContext,
        member: AuthContext,
        channel_id: String,
        admin_account: String,
        member_account: String,
        member_agent: String,
        admin_session: SessionRecord,
        member_session: SessionRecord,
        member_session_b: SessionRecord,
        member_device_b: String,
    }

    fn organisation(connection: &Connection, name: &str) -> String {
        let org_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO organisations (org_id, name, created_at) VALUES (?1, ?2, '2026-01-01T00:00:00Z')",
                params![org_id, name],
            )
            .expect("organisation");
        org_id
    }

    fn account(connection: &Connection, subject: &str, username: &str) -> String {
        let account_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO accounts (account_id, issuer, subject, username, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![account_id, ISSUER, subject, username],
            )
            .expect("account");
        account_id
    }

    fn device(connection: &Connection, account_id: &str, label: &str) -> String {
        let device_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO devices
                 (device_id, account_id, hostname_label, created_at, updated_at, last_seen_at)
                 VALUES (?1, ?2, ?3, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![device_id, account_id, label],
            )
            .expect("device");
        device_id
    }

    fn grant(connection: &Connection, device_id: &str, org_id: &str, account_id: &str) {
        connection
            .execute(
                "INSERT INTO device_org_grants
                 (grant_id, device_id, org_id, account_id, state, created_at)
                 VALUES (?1, ?2, ?3, ?4, 'active', '2026-01-01T00:00:00Z')",
                params![Uuid::new_v4().to_string(), device_id, org_id, account_id],
            )
            .expect("device grant");
    }

    fn org_membership(connection: &Connection, org_id: &str, account_id: &str, role: OrgRole) {
        connection
            .execute(
                "INSERT INTO org_memberships
                 (org_id, account_id, role, kind, state, created_at, updated_at)
                 VALUES (?1, ?2, ?3, 'human', 'active', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![org_id, account_id, role.as_str()],
            )
            .expect("org membership");
    }

    fn context(org_id: &str, account_id: &str, device_id: &str, role: OrgRole) -> AuthContext {
        AuthContext {
            account_id: account_id.to_owned(),
            device_id: device_id.to_owned(),
            credential_id: Uuid::new_v4().to_string(),
            token_hash: None,
            expires_at: "2026-01-01T00:15:00Z".to_owned(),
            org: OrgContext {
                org_id: org_id.to_owned(),
                name: "Synthetic".to_owned(),
                role,
                kind: OrgKind::Human,
            },
        }
    }

    fn fixture(connection: &mut Connection) -> Fixture {
        let org_id = organisation(connection, "Synthetic A");
        let admin_account = account(connection, "subject-admin", "alex");
        let admin_device = device(connection, &admin_account, "dev-admin");
        grant(connection, &admin_device, &org_id, &admin_account);
        org_membership(connection, &org_id, &admin_account, OrgRole::Admin);
        let member_account = account(connection, "subject-member", "sam");
        let member_device = device(connection, &member_account, "dev-member");
        let member_device_b = device(connection, &member_account, "dev-member-b");
        grant(connection, &member_device, &org_id, &member_account);
        grant(connection, &member_device_b, &org_id, &member_account);
        org_membership(connection, &org_id, &member_account, OrgRole::Member);
        let admin = context(&org_id, &admin_account, &admin_device, OrgRole::Admin);
        let member = context(&org_id, &member_account, &member_device, OrgRole::Member);

        let created = membership::create_channel(
            connection,
            &admin,
            &CreateChannelInput {
                join_existing: false,
                name: "infra".to_owned(),
                display_name: None,
                visibility: ChannelVisibility::Private,
                history_policy: HistoryPolicy::FromJoin,
                agent_name: "infra".to_owned(),
                operation_id: None,
            },
            FixedClock::at(T0).now(),
        )
        .expect("channel");
        let channel_id = created.channel.channel_id;
        let member_agent = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO channel_agents (agent_id, channel_id, account_id, state, created_at)
                 VALUES (?1, ?2, ?3, 'active', '2026-01-01T00:00:00Z')",
                params![member_agent, channel_id, member_account],
            )
            .expect("agent");
        connection
            .execute(
                "INSERT INTO channel_agent_names (channel_id, name, agent_id, retired_at)
                 VALUES (?1, 'sam', ?2, NULL)",
                params![channel_id, member_agent],
            )
            .expect("name");
        connection
            .execute(
                "INSERT INTO channel_memberships
                 (channel_id, agent_id, account_id, device_id, role, visible_from_seq, state, joined_at)
                 VALUES (?1, ?2, ?3, ?4, 'member', 1, 'active', '2026-01-01T00:00:00Z')",
                params![channel_id, member_agent, member_account, member_device],
            )
            .expect("membership");

        let admin_session = sessions::create_session(
            connection,
            &admin,
            &CreateSessionInput {
                channel_id: channel_id.clone(),
                agent_id: created.agent_id.clone(),
                tool_label: Some("codex".to_owned()),
            },
            FixedClock::at(T0).now(),
        )
        .expect("admin session");
        let member_session = sessions::create_session(
            connection,
            &member,
            &CreateSessionInput {
                channel_id: channel_id.clone(),
                agent_id: member_agent.clone(),
                tool_label: None,
            },
            FixedClock::at(T0).now(),
        )
        .expect("member session");
        let member_context_b = context(&org_id, &member_account, &member_device_b, OrgRole::Member);
        let member_session_b = sessions::create_session(
            connection,
            &member_context_b,
            &CreateSessionInput {
                channel_id: channel_id.clone(),
                agent_id: member_agent.clone(),
                tool_label: None,
            },
            FixedClock::at(T0).now(),
        )
        .expect("member session b");
        Fixture {
            admin,
            member,
            channel_id,
            admin_account,
            member_account,
            admin_session,
            member_agent,
            member_session,
            member_session_b,
            member_device_b,
        }
    }

    fn question(connection: &mut Connection, fixture: &Fixture, recipient: Option<&str>) -> String {
        let input = crate::server::messages::PublishInput {
            channel_id: fixture.channel_id.clone(),
            message_id: Uuid::new_v4().to_string(),
            operation_id: Uuid::new_v4().to_string(),
            generation: 1,
            session_id: fixture.admin_session.session_id.clone(),
            kind: "question".to_owned(),
            recipient: recipient.map(str::to_owned),
            reply_to: None,
            subject: "deploy".to_owned(),
            body: "Can you deploy?".to_owned(),
            requires_response: None,
            attachments: Vec::new(),
            evidence: Vec::new(),
            lease_id: None,
            fencing: None,
        };
        crate::server::messages::publish(
            connection,
            &fixture.admin,
            &input,
            FixedClock::at(T0 + 10).now(),
        )
        .expect("question")
        .message_id
    }

    fn claim_input(fixture: &Fixture, message_id: &str, session_id: &str) -> ClaimInput {
        ClaimInput {
            channel_id: fixture.channel_id.clone(),
            message_id: message_id.to_owned(),
            operation_id: Uuid::new_v4().to_string(),
            session_id: session_id.to_owned(),
            generation: 1,
        }
    }

    #[test]
    fn grants_one_lease_and_refuses_a_second_device_before_fencing() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let message_id = question(&mut connection, &fixture, Some("sam"));
        let first = claim(
            &mut connection,
            &fixture.member,
            &claim_input(&fixture, &message_id, &fixture.member_session.session_id),
            FixedClock::at(T0 + 20).now(),
        )
        .expect("first claim");
        assert_eq!(first.fencing, 1);
        assert_eq!(first.holder_agent_id, fixture.member_agent);
        assert_eq!(first.expires_at, "1970-01-12T13:49:00Z");

        let second_context = context(
            &fixture.member.org.org_id,
            &fixture.member_account,
            &fixture.member_device_b,
            OrgRole::Member,
        );
        let error = claim(
            &mut connection,
            &second_context,
            &claim_input(&fixture, &message_id, &fixture.member_session_b.session_id),
            FixedClock::at(T0 + 21).now(),
        )
        .expect_err("second device loses");
        assert_eq!(
            error,
            AuthError::ClaimHeld {
                holder_agent_id: fixture.member_agent.clone(),
                expires_at: first.expires_at.clone(),
            }
        );
        let fencing: i64 = connection
            .query_row(
                "SELECT last_fencing FROM claim_fencing_counters
                 WHERE channel_id = ?1 AND message_id = ?2",
                params![fixture.channel_id, message_id],
                |row| row.get(0),
            )
            .expect("fencing");
        assert_eq!(fencing, 1, "a losing racer never consumes a fencing number");
        let active: i64 = connection
            .query_row(
                "SELECT count(*) FROM claims
                 WHERE channel_id = ?1 AND message_id = ?2 AND state = 'active'",
                params![fixture.channel_id, message_id],
                |row| row.get(0),
            )
            .expect("active");
        assert_eq!(active, 1);
    }

    #[test]
    fn a_repeated_operation_replays_and_a_changed_payload_conflicts() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let message_id = question(&mut connection, &fixture, Some("sam"));
        let input = claim_input(&fixture, &message_id, &fixture.member_session.session_id);
        let first = claim(
            &mut connection,
            &fixture.member,
            &input,
            FixedClock::at(T0 + 20).now(),
        )
        .expect("claim");
        let replay = claim(
            &mut connection,
            &fixture.member,
            &input,
            FixedClock::at(T0 + 21).now(),
        )
        .expect("replay");
        assert!(replay.replayed);
        assert_eq!(replay.lease_id, first.lease_id);
        let mut changed = input.clone();
        changed.message_id = Uuid::new_v4().to_string();
        assert_eq!(
            claim(
                &mut connection,
                &fixture.member,
                &changed,
                FixedClock::at(T0 + 22).now()
            )
            .expect_err("conflict"),
            AuthError::OperationConflict
        );
    }

    /// A renewal and a release take the same values. The ID of one does not
    /// repeat the other.
    #[test]
    fn a_release_with_the_id_of_a_renewal_conflicts() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let message_id = question(&mut connection, &fixture, Some("sam"));
        let now = FixedClock::at(T0 + 20).now();
        let session_id = &fixture.member_session.session_id;
        let input = claim_input(&fixture, &message_id, session_id);
        let granted = claim(&mut connection, &fixture.member, &input, now).expect("claim");
        let renewal = RenewInput {
            channel_id: fixture.channel_id.clone(),
            lease_id: granted.lease_id.clone(),
            operation_id: Uuid::new_v4().to_string(),
            session_id: session_id.clone(),
            fencing: granted.fencing,
        };
        renew(&mut connection, &fixture.member, &renewal, now).expect("renew");
        let mut end = ReleaseInput {
            channel_id: fixture.channel_id.clone(),
            lease_id: granted.lease_id.clone(),
            operation_id: renewal.operation_id.clone(),
            session_id: session_id.clone(),
            fencing: granted.fencing,
        };
        assert_eq!(
            release(&mut connection, &fixture.member, &end, now).expect_err("another action"),
            AuthError::OperationConflict
        );
        end.operation_id = Uuid::new_v4().to_string();
        release(&mut connection, &fixture.member, &end, now).expect("release");
    }

    #[test]
    fn a_second_grant_from_the_same_session_is_idempotent_without_fencing() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let message_id = question(&mut connection, &fixture, Some("sam"));
        let first = claim(
            &mut connection,
            &fixture.member,
            &claim_input(&fixture, &message_id, &fixture.member_session.session_id),
            FixedClock::at(T0 + 20).now(),
        )
        .expect("claim");
        let second = claim(
            &mut connection,
            &fixture.member,
            &claim_input(&fixture, &message_id, &fixture.member_session.session_id),
            FixedClock::at(T0 + 21).now(),
        )
        .expect("idempotent");
        assert_eq!(second.lease_id, first.lease_id);
        assert_eq!(second.fencing, first.fencing);
        assert!(
            !second.replayed,
            "a new operation returns the existing lease"
        );
        assert!(second.existing, "the same session keeps the active lease");
        let fencing: i64 = connection
            .query_row(
                "SELECT last_fencing FROM claim_fencing_counters
                 WHERE channel_id = ?1 AND message_id = ?2",
                params![fixture.channel_id, message_id],
                |row| row.get(0),
            )
            .expect("fencing");
        assert_eq!(fencing, 1);
    }

    #[test]
    fn an_expired_lease_is_replaced_with_a_higher_fencing() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let message_id = question(&mut connection, &fixture, Some("sam"));
        let first = claim(
            &mut connection,
            &fixture.member,
            &claim_input(&fixture, &message_id, &fixture.member_session.session_id),
            FixedClock::at(T0).now(),
        )
        .expect("claim");
        let later = T0 + LEASE_SECONDS + 1;
        let second = claim(
            &mut connection,
            &fixture.member,
            &claim_input(&fixture, &message_id, &fixture.member_session.session_id),
            FixedClock::at(later).now(),
        )
        .expect("new lease");
        assert_ne!(second.lease_id, first.lease_id);
        assert_eq!(second.fencing, 2);
        let states: Vec<String> = {
            let mut statement = connection
                .prepare(
                    "SELECT state FROM claims WHERE channel_id = ?1 AND message_id = ?2
                     ORDER BY fencing",
                )
                .expect("prepare");
            statement
                .query_map(params![fixture.channel_id, message_id], |row| row.get(0))
                .expect("query")
                .collect::<Result<_, _>>()
                .expect("states")
        };
        assert_eq!(states, vec!["expired".to_owned(), "active".to_owned()]);
    }

    #[test]
    fn renew_bounds_and_release_idempotency() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let message_id = question(&mut connection, &fixture, Some("sam"));
        let granted = claim(
            &mut connection,
            &fixture.member,
            &claim_input(&fixture, &message_id, &fixture.member_session.session_id),
            FixedClock::at(T0).now(),
        )
        .expect("claim");
        let renewed = renew(
            &mut connection,
            &fixture.member,
            &RenewInput {
                channel_id: fixture.channel_id.clone(),
                lease_id: granted.lease_id.clone(),
                operation_id: Uuid::new_v4().to_string(),
                session_id: fixture.member_session.session_id.clone(),
                fencing: granted.fencing,
            },
            FixedClock::at(T0 + 60).now(),
        )
        .expect("renew");
        assert_eq!(renewed.expires_at, "1970-01-12T13:49:40Z");
        let released = release(
            &mut connection,
            &fixture.member,
            &ReleaseInput {
                channel_id: fixture.channel_id.clone(),
                lease_id: granted.lease_id.clone(),
                operation_id: Uuid::new_v4().to_string(),
                session_id: fixture.member_session.session_id.clone(),
                fencing: granted.fencing,
            },
            FixedClock::at(T0 + 70).now(),
        )
        .expect("release");
        assert_eq!(released.state, "released");
        let again = release(
            &mut connection,
            &fixture.member,
            &ReleaseInput {
                channel_id: fixture.channel_id.clone(),
                lease_id: granted.lease_id.clone(),
                operation_id: Uuid::new_v4().to_string(),
                session_id: fixture.member_session.session_id.clone(),
                fencing: granted.fencing,
            },
            FixedClock::at(T0 + 71).now(),
        )
        .expect("idempotent release");
        assert_eq!(again.state, "released");
        assert_eq!(
            renew(
                &mut connection,
                &fixture.member,
                &RenewInput {
                    channel_id: fixture.channel_id.clone(),
                    lease_id: granted.lease_id,
                    operation_id: Uuid::new_v4().to_string(),
                    session_id: fixture.member_session.session_id.clone(),
                    fencing: granted.fencing,
                },
                FixedClock::at(T0 + 72).now(),
            )
            .expect_err("released lease is superseded"),
            AuthError::LeaseSuperseded
        );
    }

    #[test]
    fn expired_renewal_is_lease_expired_and_never_revives() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let message_id = question(&mut connection, &fixture, Some("sam"));
        let granted = claim(
            &mut connection,
            &fixture.member,
            &claim_input(&fixture, &message_id, &fixture.member_session.session_id),
            FixedClock::at(T0).now(),
        )
        .expect("claim");
        assert_eq!(
            renew(
                &mut connection,
                &fixture.member,
                &RenewInput {
                    channel_id: fixture.channel_id.clone(),
                    lease_id: granted.lease_id.clone(),
                    operation_id: Uuid::new_v4().to_string(),
                    session_id: fixture.member_session.session_id.clone(),
                    fencing: granted.fencing,
                },
                FixedClock::at(T0 + LEASE_SECONDS + 1).now(),
            )
            .expect_err("expired"),
            AuthError::LeaseExpired
        );
        let state: String = connection
            .query_row(
                "SELECT state FROM claims WHERE channel_id = ?1 AND lease_id = ?2",
                params![fixture.channel_id, granted.lease_id],
                |row| row.get(0),
            )
            .expect("state");
        assert_eq!(state, "expired");
    }

    /// The computer restarted between the plan and the start of its action. It
    /// can be settled at once, while the claim is still live.
    #[test]
    fn an_action_interrupted_before_its_start_can_be_reported_and_settled() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let message_id = question(&mut connection, &fixture, Some("sam"));
        let now = FixedClock::at(T0).now();
        let session_id = &fixture.member_session.session_id;
        let granted = claim(
            &mut connection,
            &fixture.member,
            &claim_input(&fixture, &message_id, session_id),
            now,
        )
        .expect("claim");
        let effect_id = Uuid::new_v4().to_string();
        for phase in [PHASE_INTENT, PHASE_UNCERTAIN] {
            let input = EffectRecordInput {
                channel_id: fixture.channel_id.clone(),
                lease_id: granted.lease_id.clone(),
                operation_id: Uuid::new_v4().to_string(),
                session_id: session_id.clone(),
                fencing: granted.fencing,
                effect_id: effect_id.clone(),
                effect_ref: "deploy-1234".to_owned(),
                phase: phase.to_owned(),
            };
            record_effect(&mut connection, &fixture.member, &input, now).expect(phase);
        }
        let input = EffectResolveInput {
            channel_id: fixture.channel_id.clone(),
            effect_id,
            operation_id: Uuid::new_v4().to_string(),
            resolution: RESOLUTION_NOT_STARTED.to_owned(),
            agent_id: None,
        };
        resolve_effect(&mut connection, &fixture.admin, &input, now).expect("settled");
    }

    #[test]
    fn effects_move_forward_only_and_hold_the_work_until_resolved() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let message_id = question(&mut connection, &fixture, Some("sam"));
        let granted = claim(
            &mut connection,
            &fixture.member,
            &claim_input(&fixture, &message_id, &fixture.member_session.session_id),
            FixedClock::at(T0).now(),
        )
        .expect("claim");
        let effect_id = Uuid::new_v4().to_string();
        let record = |connection: &mut Connection, phase: &str, now: u64| {
            record_effect(
                connection,
                &fixture.member,
                &EffectRecordInput {
                    channel_id: fixture.channel_id.clone(),
                    lease_id: granted.lease_id.clone(),
                    operation_id: Uuid::new_v4().to_string(),
                    session_id: fixture.member_session.session_id.clone(),
                    fencing: granted.fencing,
                    effect_id: effect_id.clone(),
                    effect_ref: "deploy-1234".to_owned(),
                    phase: phase.to_owned(),
                },
                FixedClock::at(now).now(),
            )
        };
        record(&mut connection, PHASE_INTENT, T0 + 10).expect("intent");
        // Another action needs an ID of its own.
        let other = EffectRecordInput {
            channel_id: fixture.channel_id.clone(),
            lease_id: granted.lease_id.clone(),
            operation_id: Uuid::new_v4().to_string(),
            session_id: fixture.member_session.session_id.clone(),
            fencing: granted.fencing,
            effect_id: effect_id.clone(),
            effect_ref: "deploy-5678".to_owned(),
            phase: PHASE_INTENT.to_owned(),
        };
        let now = FixedClock::at(T0 + 10).now();
        assert_eq!(
            record_effect(&mut connection, &fixture.member, &other, now).expect_err("another"),
            AuthError::InvalidEffectState
        );
        record(&mut connection, PHASE_STARTED, T0 + 11).expect("started");
        assert_eq!(
            record(&mut connection, PHASE_INTENT, T0 + 12).expect_err("backwards"),
            AuthError::InvalidEffectState
        );
        record(&mut connection, PHASE_UNCERTAIN, T0 + 13).expect("uncertain");
        assert_eq!(
            record(&mut connection, PHASE_COMPLETED, T0 + 14).expect_err("uncertain is terminal"),
            AuthError::InvalidEffectState
        );
        release(
            &mut connection,
            &fixture.member,
            &ReleaseInput {
                channel_id: fixture.channel_id.clone(),
                lease_id: granted.lease_id.clone(),
                operation_id: Uuid::new_v4().to_string(),
                session_id: fixture.member_session.session_id.clone(),
                fencing: granted.fencing,
            },
            FixedClock::at(T0 + 20).now(),
        )
        .expect("release");
        assert_eq!(
            claim(
                &mut connection,
                &fixture.member,
                &claim_input(&fixture, &message_id, &fixture.member_session.session_id),
                FixedClock::at(T0 + 21).now(),
            )
            .expect_err("uncertain effect holds the work"),
            AuthError::EffectUncertain {
                effect_id: effect_id.clone(),
                effect_ref: "deploy-1234".to_owned(),
            }
        );
        resolve_effect(
            &mut connection,
            &fixture.admin,
            &EffectResolveInput {
                channel_id: fixture.channel_id.clone(),
                effect_id: effect_id.clone(),
                operation_id: Uuid::new_v4().to_string(),
                resolution: RESOLUTION_NOT_STARTED.to_owned(),
                agent_id: None,
            },
            FixedClock::at(T0 + 22).now(),
        )
        .expect("resolve");
        let second = claim(
            &mut connection,
            &fixture.member,
            &claim_input(&fixture, &message_id, &fixture.member_session.session_id),
            FixedClock::at(T0 + 23).now(),
        )
        .expect("claim after resolve");
        assert_eq!(second.fencing, 2);
    }

    fn record_phases(
        connection: &mut Connection,
        fixture: &Fixture,
        granted: &ClaimOutcome,
        effect_id: &str,
        phases: &[&str],
        now: u64,
    ) {
        for phase in phases {
            record_effect(
                connection,
                &fixture.member,
                &EffectRecordInput {
                    channel_id: fixture.channel_id.clone(),
                    lease_id: granted.lease_id.clone(),
                    operation_id: Uuid::new_v4().to_string(),
                    session_id: fixture.member_session.session_id.clone(),
                    fencing: granted.fencing,
                    effect_id: effect_id.to_owned(),
                    effect_ref: "job-7".to_owned(),
                    phase: (*phase).to_owned(),
                },
                FixedClock::at(now).now(),
            )
            .expect("effect phase");
        }
    }

    fn effect_state(connection: &Connection, channel_id: &str, effect_id: &str) -> (String, bool) {
        connection
            .query_row(
                "SELECT phase, resolution IS NULL FROM claim_effects
                 WHERE channel_id = ?1 AND effect_id = ?2",
                params![channel_id, effect_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("effect state")
    }

    fn lease_state(connection: &Connection, channel_id: &str, lease_id: &str) -> String {
        connection
            .query_row(
                "SELECT state FROM claims WHERE channel_id = ?1 AND lease_id = ?2",
                params![channel_id, lease_id],
                |row| row.get(0),
            )
            .expect("lease state")
    }

    fn second_device(fixture: &Fixture) -> AuthContext {
        context(
            &fixture.member.org.org_id,
            &fixture.member_account,
            &fixture.member_device_b,
            OrgRole::Member,
        )
    }

    #[test]
    fn a_closed_session_ends_its_claims_and_holds_its_effects() {
        type Close = fn(&mut Connection, &Fixture, SystemTime);
        let ways: [Close; 4] = [
            |connection, fixture, now| {
                let session = &fixture.member_session.session_id;
                sessions::end_session(connection, &fixture.member, session, now).expect("end");
            },
            |connection, fixture, now| {
                let input = crate::server::agents::AssignAgentInput {
                    account_id: fixture.admin_account.clone(),
                    operation_id: Uuid::new_v4().to_string(),
                };
                let (channel, agent) = (&fixture.channel_id, &fixture.member_agent);
                crate::server::agents::assign(
                    connection,
                    &fixture.admin,
                    channel,
                    agent,
                    &input,
                    now,
                )
                .expect("assign");
            },
            |connection, fixture, now| {
                let device = &fixture.member.device_id;
                crate::server::tenancy::revoke_device(connection, &fixture.admin, device, now)
                    .expect("revoke");
            },
            |connection, fixture, now| {
                crate::server::tenancy::patch_member(
                    connection,
                    &fixture.admin,
                    &fixture.member_account,
                    None,
                    Some(crate::server::context::MembershipState::Disabled),
                    now,
                )
                .expect("disable");
            },
        ];
        for (way, close) in ways.iter().enumerate() {
            let mut connection = migrated_connection();
            let fixture = fixture(&mut connection);
            let message_id = question(&mut connection, &fixture, Some("sam"));
            let mine = claim_input(&fixture, &message_id, &fixture.member_session.session_id);
            let now = FixedClock::at(T0).now();
            let granted = claim(&mut connection, &fixture.member, &mine, now).expect("claim");
            let effect_id = Uuid::new_v4().to_string();
            record_phases(
                &mut connection,
                &fixture,
                &granted,
                &effect_id,
                &[PHASE_INTENT, PHASE_STARTED],
                T0 + 10,
            );
            let state = |connection: &Connection| -> String {
                connection
                    .query_row("SELECT state FROM claims", [], |row| row.get(0))
                    .expect("claim state")
            };
            // Another computer's session changes nothing.
            let other = &fixture.member_session_b.session_id;
            let now = FixedClock::at(T0 + 20).now();
            sessions::end_session(&mut connection, &second_device(&fixture), other, now)
                .expect("end the other session");
            assert_eq!(state(&connection), "active", "way {way}");

            close(&mut connection, &fixture, now);
            assert_eq!(state(&connection), "revoked", "way {way}");
            assert_eq!(
                effect_state(&connection, &fixture.channel_id, &effect_id),
                (PHASE_UNCERTAIN.to_owned(), true),
                "way {way}"
            );
        }
    }

    #[test]
    fn a_started_effect_on_a_released_lease_holds_the_work() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let message_id = question(&mut connection, &fixture, Some("sam"));
        let granted = claim(
            &mut connection,
            &fixture.member,
            &claim_input(&fixture, &message_id, &fixture.member_session.session_id),
            FixedClock::at(T0).now(),
        )
        .expect("claim");
        let effect_id = Uuid::new_v4().to_string();
        record_phases(
            &mut connection,
            &fixture,
            &granted,
            &effect_id,
            &[PHASE_INTENT, PHASE_STARTED],
            T0 + 10,
        );
        release(
            &mut connection,
            &fixture.member,
            &ReleaseInput {
                channel_id: fixture.channel_id.clone(),
                lease_id: granted.lease_id.clone(),
                operation_id: Uuid::new_v4().to_string(),
                session_id: fixture.member_session.session_id.clone(),
                fencing: granted.fencing,
            },
            FixedClock::at(T0 + 20).now(),
        )
        .expect("release");
        // The release promotes the interrupted effect in the same transaction,
        // so the next holder cannot repeat the external action.
        assert_eq!(
            effect_state(&connection, &fixture.channel_id, &effect_id),
            (PHASE_UNCERTAIN.to_owned(), true)
        );
        assert_eq!(
            claim(
                &mut connection,
                &second_device(&fixture),
                &claim_input(&fixture, &message_id, &fixture.member_session_b.session_id),
                FixedClock::at(T0 + 21).now(),
            )
            .expect_err("released lease with a started effect holds the work"),
            AuthError::EffectUncertain {
                effect_id: effect_id.clone(),
                effect_ref: "job-7".to_owned(),
            }
        );
        resolve_effect(
            &mut connection,
            &fixture.admin,
            &EffectResolveInput {
                channel_id: fixture.channel_id.clone(),
                effect_id: effect_id.clone(),
                operation_id: Uuid::new_v4().to_string(),
                resolution: RESOLUTION_NOT_STARTED.to_owned(),
                agent_id: None,
            },
            FixedClock::at(T0 + 22).now(),
        )
        .expect("admin resolve");
        let second = claim(
            &mut connection,
            &second_device(&fixture),
            &claim_input(&fixture, &message_id, &fixture.member_session_b.session_id),
            FixedClock::at(T0 + 23).now(),
        )
        .expect("claim after resolve");
        assert_eq!(second.fencing, 2);
    }

    #[test]
    fn an_intent_on_an_expired_lease_holds_the_work() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let message_id = question(&mut connection, &fixture, Some("sam"));
        let granted = claim(
            &mut connection,
            &fixture.member,
            &claim_input(&fixture, &message_id, &fixture.member_session.session_id),
            FixedClock::at(T0).now(),
        )
        .expect("claim");
        let effect_id = Uuid::new_v4().to_string();
        record_phases(
            &mut connection,
            &fixture,
            &granted,
            &effect_id,
            &[PHASE_INTENT],
            T0 + 10,
        );
        let later = T0 + LEASE_SECONDS + 1;
        assert_eq!(
            claim(
                &mut connection,
                &second_device(&fixture),
                &claim_input(&fixture, &message_id, &fixture.member_session_b.session_id),
                FixedClock::at(later).now(),
            )
            .expect_err("an abandoned intent holds the work"),
            AuthError::EffectUncertain {
                effect_id: effect_id.clone(),
                effect_ref: "job-7".to_owned(),
            }
        );
        // The refusal still persisted the lazy expiry and the promotion, so the
        // effect is resolvable by the recorder or an admin.
        assert_eq!(
            lease_state(&connection, &fixture.channel_id, &granted.lease_id),
            "expired"
        );
        assert_eq!(
            effect_state(&connection, &fixture.channel_id, &effect_id),
            (PHASE_UNCERTAIN.to_owned(), true)
        );
        resolve_effect(
            &mut connection,
            &fixture.admin,
            &EffectResolveInput {
                channel_id: fixture.channel_id.clone(),
                effect_id: effect_id.clone(),
                operation_id: Uuid::new_v4().to_string(),
                resolution: RESOLUTION_NOT_STARTED.to_owned(),
                agent_id: None,
            },
            FixedClock::at(later + 1).now(),
        )
        .expect("admin resolve");
        let second = claim(
            &mut connection,
            &second_device(&fixture),
            &claim_input(&fixture, &message_id, &fixture.member_session_b.session_id),
            FixedClock::at(later + 2).now(),
        )
        .expect("claim after resolve");
        assert_eq!(second.fencing, 2);
    }

    #[test]
    fn a_started_effect_on_an_expired_lease_holds_the_work() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let message_id = question(&mut connection, &fixture, Some("sam"));
        let granted = claim(
            &mut connection,
            &fixture.member,
            &claim_input(&fixture, &message_id, &fixture.member_session.session_id),
            FixedClock::at(T0).now(),
        )
        .expect("claim");
        let effect_id = Uuid::new_v4().to_string();
        record_phases(
            &mut connection,
            &fixture,
            &granted,
            &effect_id,
            &[PHASE_INTENT, PHASE_STARTED],
            T0 + 10,
        );
        assert_eq!(
            claim(
                &mut connection,
                &second_device(&fixture),
                &claim_input(&fixture, &message_id, &fixture.member_session_b.session_id),
                FixedClock::at(T0 + LEASE_SECONDS + 1).now(),
            )
            .expect_err("an abandoned started effect holds the work"),
            AuthError::EffectUncertain {
                effect_id: effect_id.clone(),
                effect_ref: "job-7".to_owned(),
            }
        );
        assert_eq!(
            effect_state(&connection, &fixture.channel_id, &effect_id),
            (PHASE_UNCERTAIN.to_owned(), true)
        );
    }

    #[test]
    fn a_thread_effect_on_an_abandoned_lease_is_reported_for_the_work() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let root = question(&mut connection, &fixture, Some("sam"));
        // A clarification from the root sender opens a reply in the thread before
        // any claim exists.
        let reply = crate::server::messages::publish(
            &mut connection,
            &fixture.admin,
            &crate::server::messages::PublishInput {
                channel_id: fixture.channel_id.clone(),
                message_id: Uuid::new_v4().to_string(),
                operation_id: Uuid::new_v4().to_string(),
                generation: 1,
                session_id: fixture.admin_session.session_id.clone(),
                kind: "clarification".to_owned(),
                recipient: None,
                reply_to: Some(root.clone()),
                subject: String::new(),
                body: "Which window?".to_owned(),
                requires_response: None,
                attachments: Vec::new(),
                evidence: Vec::new(),
                lease_id: None,
                fencing: None,
            },
            FixedClock::at(T0 + 11).now(),
        )
        .expect("clarification")
        .message_id;
        let root_claim = claim(
            &mut connection,
            &fixture.member,
            &claim_input(&fixture, &root, &fixture.member_session.session_id),
            FixedClock::at(T0 + 20).now(),
        )
        .expect("root claim");
        assert_eq!(root_claim.fencing, 1);
        let reply_claim = claim(
            &mut connection,
            &fixture.member,
            &claim_input(&fixture, &reply, &fixture.member_session.session_id),
            FixedClock::at(T0 + 21).now(),
        )
        .expect("reply claim");
        let effect_id = Uuid::new_v4().to_string();
        record_phases(
            &mut connection,
            &fixture,
            &reply_claim,
            &effect_id,
            &[PHASE_INTENT, PHASE_STARTED],
            T0 + 22,
        );

        // A live claim with a `started` effect is reported for the work item, so
        // a transfer cannot move work whose external job may still be running.
        assert_eq!(
            unreconciled_effect_for_work(&connection, &fixture.channel_id, &root)
                .expect("live effect"),
            Some((effect_id.clone(), "job-7".to_owned()))
        );

        // The holder crashes: no lease-end promotion ran, so the abandoned
        // thread effect is promoted before the work is reported.
        connection
            .execute(
                "UPDATE claims SET state = 'expired'
                 WHERE channel_id = ?1 AND lease_id = ?2",
                params![fixture.channel_id, reply_claim.lease_id],
            )
            .expect("expire the crashed holder");
        promote_abandoned_effects_for_work(
            &connection,
            &fixture.channel_id,
            &root,
            &rfc3339_utc(FixedClock::at(T0 + LEASE_SECONDS + 1).now()),
        )
        .expect("promote the thread");
        assert_eq!(
            effect_state(&connection, &fixture.channel_id, &effect_id),
            (PHASE_UNCERTAIN.to_owned(), true)
        );
        assert_eq!(
            unreconciled_effect_for_work(&connection, &fixture.channel_id, &root)
                .expect("abandoned effect"),
            Some((effect_id.clone(), "job-7".to_owned()))
        );

        // Resolving the reconciled effect clears the hold for the whole thread.
        resolve_effect(
            &mut connection,
            &fixture.admin,
            &EffectResolveInput {
                channel_id: fixture.channel_id.clone(),
                effect_id: effect_id.clone(),
                operation_id: Uuid::new_v4().to_string(),
                resolution: RESOLUTION_UNKNOWN_ACCEPTED.to_owned(),
                agent_id: None,
            },
            FixedClock::at(T0 + 30).now(),
        )
        .expect("admin resolve");
        assert_eq!(
            unreconciled_effect_for_work(&connection, &fixture.channel_id, &root)
                .expect("cleared hold"),
            None
        );
    }

    #[test]
    fn a_claim_on_another_message_in_the_thread_is_refused_while_held() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let root = question(&mut connection, &fixture, Some("sam"));
        let held = claim(
            &mut connection,
            &fixture.member,
            &claim_input(&fixture, &root, &fixture.member_session.session_id),
            FixedClock::at(T0 + 20).now(),
        )
        .expect("root claim");
        let later = crate::server::messages::publish(
            &mut connection,
            &fixture.member,
            &crate::server::messages::PublishInput {
                channel_id: fixture.channel_id.clone(),
                message_id: Uuid::new_v4().to_string(),
                operation_id: Uuid::new_v4().to_string(),
                generation: 1,
                session_id: fixture.member_session.session_id.clone(),
                kind: "clarification".to_owned(),
                recipient: None,
                reply_to: Some(root.clone()),
                subject: String::new(),
                body: "Staging.".to_owned(),
                requires_response: None,
                attachments: Vec::new(),
                evidence: Vec::new(),
                lease_id: None,
                fencing: None,
            },
            FixedClock::at(T0 + 21).now(),
        )
        .expect("holder posts a later clarification")
        .message_id;
        // A second session of the same agent cannot claim a later message while
        // the root is held (S6-R4).
        assert_eq!(
            claim(
                &mut connection,
                &second_device(&fixture),
                &claim_input(&fixture, &later, &fixture.member_session_b.session_id),
                FixedClock::at(T0 + 22).now(),
            )
            .expect_err("root claim covers the thread"),
            AuthError::ClaimHeld {
                holder_agent_id: fixture.member_agent.clone(),
                expires_at: held.expires_at.clone(),
            }
        );
        // The same session stays the one execution holder across the thread.
        claim(
            &mut connection,
            &fixture.member,
            &claim_input(&fixture, &later, &fixture.member_session.session_id),
            FixedClock::at(T0 + 23).now(),
        )
        .expect("the holder's own session may claim another message");
    }

    #[test]
    fn a_claim_on_the_root_is_refused_while_another_session_holds_a_later_message() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let root = question(&mut connection, &fixture, Some("sam"));
        let later = crate::server::messages::publish(
            &mut connection,
            &fixture.member,
            &crate::server::messages::PublishInput {
                channel_id: fixture.channel_id.clone(),
                message_id: Uuid::new_v4().to_string(),
                operation_id: Uuid::new_v4().to_string(),
                generation: 1,
                session_id: fixture.member_session.session_id.clone(),
                kind: "clarification".to_owned(),
                recipient: None,
                reply_to: Some(root.clone()),
                subject: String::new(),
                body: "Staging.".to_owned(),
                requires_response: None,
                attachments: Vec::new(),
                evidence: Vec::new(),
                lease_id: None,
                fencing: None,
            },
            FixedClock::at(T0 + 20).now(),
        )
        .expect("clarification")
        .message_id;
        let held = claim(
            &mut connection,
            &fixture.member,
            &claim_input(&fixture, &later, &fixture.member_session.session_id),
            FixedClock::at(T0 + 21).now(),
        )
        .expect("later claim");
        assert_eq!(
            claim(
                &mut connection,
                &second_device(&fixture),
                &claim_input(&fixture, &root, &fixture.member_session_b.session_id),
                FixedClock::at(T0 + 22).now(),
            )
            .expect_err("a later claim covers the root too"),
            AuthError::ClaimHeld {
                holder_agent_id: fixture.member_agent.clone(),
                expires_at: held.expires_at.clone(),
            }
        );
    }

    #[test]
    fn effect_resolution_requires_the_recorder_or_an_admin() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let message_id = question(&mut connection, &fixture, Some("sam"));
        let granted = claim(
            &mut connection,
            &fixture.member,
            &claim_input(&fixture, &message_id, &fixture.member_session.session_id),
            FixedClock::at(T0).now(),
        )
        .expect("claim");
        let effect_id = Uuid::new_v4().to_string();
        record_effect(
            &mut connection,
            &fixture.member,
            &EffectRecordInput {
                channel_id: fixture.channel_id.clone(),
                lease_id: granted.lease_id.clone(),
                operation_id: Uuid::new_v4().to_string(),
                session_id: fixture.member_session.session_id.clone(),
                fencing: granted.fencing,
                effect_id: effect_id.clone(),
                effect_ref: "job-9".to_owned(),
                phase: PHASE_UNCERTAIN.to_owned(),
            },
            FixedClock::at(T0 + 10).now(),
        )
        .expect("uncertain");
        // The requester (admin) is a channel admin, so it may resolve.
        resolve_effect(
            &mut connection,
            &fixture.admin,
            &EffectResolveInput {
                channel_id: fixture.channel_id.clone(),
                effect_id: effect_id.clone(),
                operation_id: Uuid::new_v4().to_string(),
                resolution: RESOLUTION_UNKNOWN_ACCEPTED.to_owned(),
                agent_id: None,
            },
            FixedClock::at(T0 + 11).now(),
        )
        .expect("admin resolves");
        // A resolved effect is not resolvable again.
        assert_eq!(
            resolve_effect(
                &mut connection,
                &fixture.admin,
                &EffectResolveInput {
                    channel_id: fixture.channel_id.clone(),
                    effect_id,
                    operation_id: Uuid::new_v4().to_string(),
                    resolution: RESOLUTION_COMPLETED.to_owned(),
                    agent_id: None,
                },
                FixedClock::at(T0 + 12).now(),
            )
            .expect_err("resolved"),
            AuthError::InvalidEffectState
        );
    }

    #[test]
    fn a_stale_fencing_cannot_record_an_effect() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let message_id = question(&mut connection, &fixture, Some("sam"));
        let granted = claim(
            &mut connection,
            &fixture.member,
            &claim_input(&fixture, &message_id, &fixture.member_session.session_id),
            FixedClock::at(T0).now(),
        )
        .expect("claim");
        assert_eq!(
            record_effect(
                &mut connection,
                &fixture.member,
                &EffectRecordInput {
                    channel_id: fixture.channel_id.clone(),
                    lease_id: granted.lease_id.clone(),
                    operation_id: Uuid::new_v4().to_string(),
                    session_id: fixture.member_session.session_id.clone(),
                    fencing: granted.fencing + 1,
                    effect_id: Uuid::new_v4().to_string(),
                    effect_ref: "job-1".to_owned(),
                    phase: PHASE_INTENT.to_owned(),
                },
                FixedClock::at(T0 + 1).now(),
            )
            .expect_err("stale fencing"),
            AuthError::LeaseSuperseded
        );
    }

    #[test]
    fn entitlement_covers_holder_recipient_and_broadcast() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        // A question addressed to the member: only the recipient may claim.
        let addressed = question(&mut connection, &fixture, Some("sam"));
        assert_eq!(
            claim(
                &mut connection,
                &fixture.admin,
                &claim_input(&fixture, &addressed, &fixture.admin_session.session_id),
                FixedClock::at(T0 + 20).now(),
            )
            .expect_err("requester is not entitled"),
            AuthError::Forbidden
        );
        claim(
            &mut connection,
            &fixture.member,
            &claim_input(&fixture, &addressed, &fixture.member_session.session_id),
            FixedClock::at(T0 + 21).now(),
        )
        .expect("recipient claims");

        // A broadcast question with no work row and no recipient: any active
        // member except the requester.
        let broadcast = question(&mut connection, &fixture, None);
        assert_eq!(
            claim(
                &mut connection,
                &fixture.admin,
                &claim_input(&fixture, &broadcast, &fixture.admin_session.session_id),
                FixedClock::at(T0 + 22).now(),
            )
            .expect_err("requester is not entitled"),
            AuthError::Forbidden
        );
        claim(
            &mut connection,
            &fixture.member,
            &claim_input(&fixture, &broadcast, &fixture.member_session.session_id),
            FixedClock::at(T0 + 23).now(),
        )
        .expect("another member claims");
    }

    #[test]
    fn a_claim_below_visible_from_seq_is_not_found() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let message_id = question(&mut connection, &fixture, Some("sam"));
        let visible_after: i64 = connection
            .query_row(
                "SELECT max(seq) + 1 FROM events WHERE channel_id = ?1",
                params![fixture.channel_id],
                |row| row.get(0),
            )
            .expect("visible boundary");
        connection
            .execute(
                "UPDATE channel_memberships SET visible_from_seq = ?1
                 WHERE channel_id = ?2 AND agent_id = ?3",
                params![visible_after, fixture.channel_id, fixture.member_agent],
            )
            .expect("hide history");
        assert_eq!(
            claim(
                &mut connection,
                &fixture.member,
                &claim_input(&fixture, &message_id, &fixture.member_session.session_id),
                FixedClock::at(T0 + 20).now(),
            )
            .expect_err("hidden"),
            AuthError::NotFound
        );
    }

    #[test]
    fn mutation_receipts_are_keyed_by_account_and_read_only_by_that_account() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let message_id = question(&mut connection, &fixture, Some("sam"));
        let input = claim_input(&fixture, &message_id, &fixture.member_session.session_id);
        let granted = claim(
            &mut connection,
            &fixture.member,
            &input,
            FixedClock::at(T0 + 20).now(),
        )
        .expect("claim");
        let receipt = mutation_receipt(&connection, &fixture.member, &input.operation_id, None)
            .expect("receipt");
        assert_eq!(receipt.kind, KIND_CLAIM);
        assert_eq!(receipt.channel_id, fixture.channel_id);
        assert_eq!(
            receipt.result["lease_id"].as_str(),
            Some(granted.lease_id.as_str())
        );
        assert_eq!(
            mutation_receipt(&connection, &fixture.admin, &input.operation_id, None)
                .expect_err("other account"),
            AuthError::NotFound
        );

        // An operator-style row has an account and no agent.
        let operator_operation = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO mutation_receipts
                 (channel_id, actor_account_id, operation_id, actor_agent_id, digest,
                  kind, result_json, created_at)
                 VALUES (?1, ?2, ?3, NULL, ?4, 'policy', ?5, '2026-01-01T00:00:00Z')",
                params![
                    fixture.channel_id,
                    fixture.admin_account,
                    operator_operation,
                    "a".repeat(64),
                    json!({"revision": 2}).to_string()
                ],
            )
            .expect("operator receipt");
        let operator =
            mutation_receipt(&connection, &fixture.admin, &operator_operation, None).expect("read");
        assert_eq!(operator.kind, "policy");
        assert_eq!(
            mutation_receipt(&connection, &fixture.member, &operator_operation, None)
                .expect_err("other account"),
            AuthError::NotFound
        );
    }

    #[test]
    fn the_partial_unique_index_backstops_one_active_claim() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let message_id = question(&mut connection, &fixture, Some("sam"));
        let granted = claim(
            &mut connection,
            &fixture.member,
            &claim_input(&fixture, &message_id, &fixture.member_session.session_id),
            FixedClock::at(T0).now(),
        )
        .expect("claim");
        let insert = connection.execute(
            "INSERT INTO claims
             (channel_id, message_id, lease_id, holder_agent_id, session_id, device_id,
              fencing, state, granted_at, expires_at, renewed_at, released_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 2, 'active', '2026-01-01T00:00:00Z',
                     '2026-01-01T00:02:00Z', NULL, NULL)",
            params![
                fixture.channel_id,
                message_id,
                Uuid::new_v4().to_string(),
                fixture.member_agent,
                fixture.member_session.session_id,
                fixture.member_session.device_id
            ],
        );
        assert!(insert.is_err(), "one active claim per message");
        assert_eq!(granted.fencing, 1);
    }

    #[test]
    fn a_closed_session_is_session_closed() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let message_id = question(&mut connection, &fixture, Some("sam"));
        connection
            .execute(
                "UPDATE agent_sessions SET ended_at = '2026-01-01T00:00:00Z'
                 WHERE session_id = ?1",
                params![fixture.member_session.session_id],
            )
            .expect("end session");
        assert_eq!(
            claim(
                &mut connection,
                &fixture.member,
                &claim_input(&fixture, &message_id, &fixture.member_session.session_id),
                FixedClock::at(T0 + 20).now(),
            )
            .expect_err("closed"),
            AuthError::SessionClosed
        );
    }

    #[test]
    fn an_unassigned_work_row_uses_the_message_recipient() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let message_id = question(&mut connection, &fixture, Some("sam"));
        connection
            .execute(
                "UPDATE work_assignments SET holder_agent_id = NULL
                 WHERE channel_id = ?1 AND work_id = ?2",
                params![fixture.channel_id, message_id],
            )
            .expect("unassign");
        claim(
            &mut connection,
            &fixture.member,
            &claim_input(&fixture, &message_id, &fixture.member_session.session_id),
            FixedClock::at(T0 + 20).now(),
        )
        .expect("recipient claims unassigned work");
    }

    /// Work on a question to everybody can be given to one agent. What was added
    /// for that agent is open to the others once it is gone, not before.
    #[test]
    fn what_was_added_for_an_agent_that_left_is_open_to_others() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let requester = "requester";
        let open = |recipient: &str, one: bool| {
            crate::server::work::is_open_to_others(
                &connection,
                &fixture.channel_id,
                recipient,
                requester,
                one,
            )
            .expect("read")
        };
        let gone = Uuid::new_v4().to_string();
        assert!(open(&gone, false));
        assert!(!open(&fixture.member_agent, false), "still here");
        assert!(open(&fixture.member_agent, true), "it went back");
        assert!(!open(requester, true), "it is the requester's");
    }

    /// A question to somebody who left goes back to the queue. Anybody but the
    /// one who asked takes it on, acknowledges it and answers it.
    #[test]
    fn returned_work_is_open_to_everybody_but_its_requester() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let helper = Uuid::new_v4().to_string();
        for statement in [
            "INSERT INTO channel_agents (agent_id, channel_id, account_id, state, created_at)
             VALUES (?1, ?2, ?3, 'active', '2026-01-01T00:00:00Z')",
            "INSERT INTO channel_agent_names (channel_id, name, agent_id, retired_at)
             SELECT ?2, 'helper', ?1, NULL WHERE ?3 = ?3",
            "INSERT INTO channel_memberships
             (channel_id, agent_id, account_id, device_id, role, visible_from_seq, state, joined_at)
             SELECT ?2, ?1, ?3, device_id, 'member', 1, 'active', '2026-01-01T00:00:00Z'
             FROM devices WHERE account_id = ?3 AND hostname_label = 'dev-member'",
        ] {
            connection
                .execute(
                    statement,
                    params![helper, fixture.channel_id, fixture.member_account],
                )
                .expect("helper");
        }
        let session = sessions::create_session(
            &mut connection,
            &fixture.member,
            &CreateSessionInput {
                channel_id: fixture.channel_id.clone(),
                agent_id: helper,
                tool_label: None,
            },
            FixedClock::at(T0).now(),
        )
        .expect("helper session")
        .session_id;
        let message_id = question(&mut connection, &fixture, Some("sam"));
        let now = FixedClock::at(T0 + 20).now();
        let input = claim_input(&fixture, &message_id, &session);
        let refused = claim(&mut connection, &fixture.member, &input, now);
        assert_eq!(refused.err(), Some(AuthError::Forbidden), "sam has it");

        connection
            .execute(
                "UPDATE work_assignments SET holder_agent_id = NULL WHERE work_id = ?1",
                params![message_id],
            )
            .expect("unassign");
        let own = claim_input(&fixture, &message_id, &fixture.admin_session.session_id);
        let refused = claim(&mut connection, &fixture.admin, &own, now);
        assert_eq!(refused.err(), Some(AuthError::Forbidden), "its requester");
        // Whoever takes it next should see what its requester adds to it.
        let more = crate::server::messages::PublishInput {
            channel_id: fixture.channel_id.clone(),
            message_id: Uuid::new_v4().to_string(),
            operation_id: Uuid::new_v4().to_string(),
            generation: 1,
            session_id: fixture.admin_session.session_id.clone(),
            kind: "clarification".to_owned(),
            recipient: None,
            reply_to: Some(message_id.clone()),
            subject: String::new(),
            body: "One more thing".to_owned(),
            requires_response: None,
            attachments: Vec::new(),
            evidence: Vec::new(),
            lease_id: None,
            fencing: None,
        };
        crate::server::messages::publish(&mut connection, &fixture.admin, &more, now)
            .expect("clarification");
        let to: Option<String> = connection
            .query_row(
                "SELECT recipient_agent_id FROM messages WHERE message_id = ?1",
                params![more.message_id],
                |row| row.get(0),
            )
            .expect("recipient");
        assert_eq!(to, None, "it went back to everybody");
        let granted = claim(&mut connection, &fixture.member, &input, now).expect("claim");
        for kind in ["ack", "clarification", "answer"] {
            let reply = crate::server::messages::PublishInput {
                channel_id: fixture.channel_id.clone(),
                message_id: Uuid::new_v4().to_string(),
                operation_id: Uuid::new_v4().to_string(),
                generation: 1,
                session_id: session.clone(),
                kind: kind.to_owned(),
                recipient: None,
                reply_to: Some(message_id.clone()),
                subject: String::new(),
                body: "On it".to_owned(),
                requires_response: None,
                attachments: Vec::new(),
                evidence: Vec::new(),
                lease_id: Some(granted.lease_id.clone()),
                fencing: Some(granted.fencing),
            };
            crate::server::messages::publish(&mut connection, &fixture.member, &reply, now)
                .expect(kind);
        }
    }

    /// A refused departure writes nothing, so an action whose lease ran out may
    /// still read `started`. It is shown and can be settled all the same.
    #[test]
    fn an_abandoned_action_is_shown_and_settled_before_anyone_marks_it() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let message_id = question(&mut connection, &fixture, Some("sam"));
        let input = claim_input(&fixture, &message_id, &fixture.member_session.session_id);
        let now = FixedClock::at(T0).now();
        let granted = claim(&mut connection, &fixture.member, &input, now).expect("claim");
        let effect_id = Uuid::new_v4().to_string();
        record_phases(
            &mut connection,
            &fixture,
            &granted,
            &effect_id,
            &[PHASE_INTENT, PHASE_STARTED],
            T0 + 10,
        );
        let shown = |connection: &Connection, now| {
            crate::server::coordination::coordination_view(
                connection,
                &fixture.admin,
                &fixture.channel_id,
                now,
            )
            .expect("view")["uncertain_effects"]
                .as_array()
                .expect("effects")
                .len()
        };
        let settle = EffectResolveInput {
            channel_id: fixture.channel_id.clone(),
            effect_id: effect_id.clone(),
            operation_id: Uuid::new_v4().to_string(),
            resolution: RESOLUTION_NOT_STARTED.to_owned(),
            agent_id: None,
        };
        let running = FixedClock::at(T0 + 11).now();
        assert_eq!(shown(&connection, running), 0);
        let refused = resolve_effect(&mut connection, &fixture.admin, &settle, running);
        assert_eq!(refused.err(), Some(AuthError::InvalidEffectState));

        let later = FixedClock::at(T0 + 11 + LEASE_SECONDS).now();
        assert_eq!(shown(&connection, later), 1);
        resolve_effect(&mut connection, &fixture.admin, &settle, later).expect("settle");
        assert_eq!(shown(&connection, later), 0);
        let (phase, open) = effect_state(&connection, &fixture.channel_id, &effect_id);
        assert_eq!((phase.as_str(), open), (PHASE_UNCERTAIN, false));
    }

    /// Everybody sees an agent that was silent for long as offline, so its old
    /// session no longer acts. Its computer opens a new one first.
    #[test]
    fn a_session_that_went_silent_no_longer_acts() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let message_id = question(&mut connection, &fixture, Some("sam"));
        let session = &fixture.member_session.session_id;
        let input = claim_input(&fixture, &message_id, session);
        let silent = T0 + sessions::STALE_SECONDS as u64;
        let late = FixedClock::at(silent + 1).now();
        let refused = claim(&mut connection, &fixture.member, &input, late);
        assert_eq!(refused.err(), Some(AuthError::SessionClosed));
        let reply = crate::server::messages::PublishInput {
            channel_id: fixture.channel_id.clone(),
            message_id: Uuid::new_v4().to_string(),
            operation_id: Uuid::new_v4().to_string(),
            generation: 1,
            session_id: session.clone(),
            kind: "answer".to_owned(),
            recipient: None,
            reply_to: Some(message_id.clone()),
            subject: String::new(),
            body: "Done".to_owned(),
            requires_response: None,
            attachments: Vec::new(),
            evidence: Vec::new(),
            lease_id: None,
            fencing: None,
        };
        let publish = crate::server::messages::publish;
        let refused = publish(&mut connection, &fixture.member, &reply, late);
        assert_eq!(refused.err(), Some(AuthError::SessionClosed));
        let in_time = FixedClock::at(silent).now();
        let sent = publish(&mut connection, &fixture.member, &reply, in_time).expect("in time");
        // The answer to a message that did arrive is still given.
        let again = publish(&mut connection, &fixture.member, &reply, late).expect("replay");
        assert_eq!(again.seq, sent.seq);
    }

    #[test]
    fn a_current_work_holder_is_entitled_even_without_the_recipient() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let message_id = question(&mut connection, &fixture, Some("sam"));
        connection
            .execute(
                "UPDATE work_assignments SET holder_agent_id = ?1
                 WHERE channel_id = ?2 AND work_id = ?3",
                params![fixture.member_agent, fixture.channel_id, message_id],
            )
            .expect("holder");
        claim(
            &mut connection,
            &fixture.member,
            &claim_input(&fixture, &message_id, &fixture.member_session.session_id),
            FixedClock::at(T0 + 20).now(),
        )
        .expect("holder claims");
        let _ = (&fixture.admin_account, &fixture.member_account);
    }

    #[test]
    fn an_unsettled_action_on_a_reply_holds_the_whole_thread() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let root = question(&mut connection, &fixture, Some("sam"));
        let session = &fixture.member_session.session_id;
        let answer = crate::server::messages::PublishInput {
            channel_id: fixture.channel_id.clone(),
            message_id: Uuid::new_v4().to_string(),
            operation_id: Uuid::new_v4().to_string(),
            generation: 1,
            session_id: session.clone(),
            kind: "answer".to_owned(),
            recipient: None,
            reply_to: Some(root.clone()),
            subject: String::new(),
            body: "Working on it".to_owned(),
            requires_response: None,
            attachments: Vec::new(),
            evidence: Vec::new(),
            lease_id: None,
            fencing: None,
        };
        let now = FixedClock::at(T0 + 11).now();
        crate::server::messages::publish(&mut connection, &fixture.member, &answer, now)
            .expect("answer");
        let input = claim_input(&fixture, &answer.message_id, session);
        let now = FixedClock::at(T0 + 12).now();
        let granted = claim(&mut connection, &fixture.member, &input, now).expect("claim");
        let effect = Uuid::new_v4().to_string();
        let phases = ["intent", "started"];
        record_phases(
            &mut connection,
            &fixture,
            &granted,
            &effect,
            &phases,
            T0 + 13,
        );
        let later = FixedClock::at(T0 + 13 + LEASE_SECONDS + 1).now();
        let input = claim_input(&fixture, &root, session);
        let refused = claim(&mut connection, &fixture.member, &input, later);
        assert!(
            matches!(refused, Err(AuthError::EffectUncertain { .. })),
            "{refused:?}"
        );
        let (phase, _) = effect_state(&connection, &fixture.channel_id, &effect);
        assert_eq!(phase, "uncertain", "the hold outlives the refusal");
    }

    /// Give the member a second agent that started working before the first.
    fn older_agent(connection: &Connection, fixture: &Fixture) -> String {
        let agent = Uuid::new_v4().to_string();
        connection
            .execute_batch(&format!(
                "INSERT INTO channel_agents (agent_id, channel_id, account_id, state, created_at)
                 VALUES ('{agent}', '{channel}', '{account}', 'active', '2025-01-01T00:00:00Z');
                 INSERT INTO channel_agent_names (channel_id, name, agent_id, retired_at)
                 VALUES ('{channel}', 'sam-two', '{agent}', NULL);
                 INSERT INTO channel_memberships
                 (channel_id, agent_id, account_id, device_id, role, visible_from_seq, state,
                  joined_at)
                 VALUES ('{channel}', '{agent}', '{account}', '{device}', 'member', 1, 'active',
                         '2025-01-01T00:00:00Z');",
                channel = fixture.channel_id,
                account = fixture.member_account,
                device = fixture.member.device_id,
            ))
            .expect("second agent");
        agent
    }

    #[test]
    fn any_agent_of_an_account_resolves_what_it_recorded_itself() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        older_agent(&connection, &fixture);
        let message_id = question(&mut connection, &fixture, Some("sam"));
        let granted = claim(
            &mut connection,
            &fixture.member,
            &claim_input(&fixture, &message_id, &fixture.member_session.session_id),
            FixedClock::at(T0 + 10).now(),
        )
        .expect("claim");
        let effect_id = Uuid::new_v4().to_string();
        let phases = [PHASE_UNCERTAIN];
        record_phases(
            &mut connection,
            &fixture,
            &granted,
            &effect_id,
            &phases,
            T0 + 11,
        );
        resolve_effect(
            &mut connection,
            &fixture.member,
            &EffectResolveInput {
                channel_id: fixture.channel_id.clone(),
                effect_id: effect_id.clone(),
                operation_id: Uuid::new_v4().to_string(),
                resolution: RESOLUTION_COMPLETED.to_owned(),
                agent_id: None,
            },
            FixedClock::at(T0 + 12).now(),
        )
        .expect("the recorder resolves");
        let by: String = connection
            .query_row(
                "SELECT resolved_by_agent_id FROM claim_effects WHERE effect_id = ?1",
                params![effect_id],
                |row| row.get(0),
            )
            .expect("resolver");
        assert_eq!(by, fixture.member_agent);
    }

    /// Another agent of the same person did not record it, and is told so.
    #[test]
    fn an_agent_does_not_resolve_what_its_sibling_recorded() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let sibling = older_agent(&connection, &fixture);
        let message_id = question(&mut connection, &fixture, Some("sam"));
        let session = &fixture.member_session.session_id;
        let granted = claim(
            &mut connection,
            &fixture.member,
            &claim_input(&fixture, &message_id, session),
            FixedClock::at(T0 + 10).now(),
        )
        .expect("claim");
        let effect_id = Uuid::new_v4().to_string();
        record_phases(
            &mut connection,
            &fixture,
            &granted,
            &effect_id,
            &[PHASE_UNCERTAIN],
            T0 + 11,
        );
        let mut resolve = |agent: &str| {
            resolve_effect(
                &mut connection,
                &fixture.member,
                &EffectResolveInput {
                    channel_id: fixture.channel_id.clone(),
                    effect_id: effect_id.clone(),
                    operation_id: Uuid::new_v4().to_string(),
                    resolution: RESOLUTION_COMPLETED.to_owned(),
                    agent_id: Some(agent.to_owned()),
                },
                FixedClock::at(T0 + 12).now(),
            )
        };
        assert_eq!(resolve(&sibling).err(), Some(AuthError::Forbidden));
        let stranger = Uuid::new_v4().to_string();
        assert_eq!(resolve(&stranger).err(), Some(AuthError::Forbidden));
        resolve(&fixture.member_agent).expect("the recorder resolves");
    }

    #[test]
    fn a_claim_in_an_archived_channel_is_not_released() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let message_id = question(&mut connection, &fixture, Some("sam"));
        let granted = claim(
            &mut connection,
            &fixture.member,
            &claim_input(&fixture, &message_id, &fixture.member_session.session_id),
            FixedClock::at(T0 + 10).now(),
        )
        .expect("claim");
        connection
            .execute("UPDATE channels SET state = 'archived'", [])
            .expect("archive");
        let refused = release(
            &mut connection,
            &fixture.member,
            &ReleaseInput {
                channel_id: fixture.channel_id.clone(),
                lease_id: granted.lease_id.clone(),
                operation_id: Uuid::new_v4().to_string(),
                session_id: fixture.member_session.session_id.clone(),
                fencing: granted.fencing,
            },
            FixedClock::at(T0 + 11).now(),
        );
        assert_eq!(refused.err(), Some(AuthError::ChannelNotOpen));
        let state = lease_state(&connection, &fixture.channel_id, &granted.lease_id);
        assert_eq!(state, "active");
    }

    #[test]
    fn cycle51_work_claim_and_effect_queries_use_messages_by_thread() {
        // ARCH51-001: supersede_claims_for_work, unreconciled_effect_for_work,
        // and promote_abandoned_effects must drive from messages_by_thread (or
        // direct message_id) and probe claims/claim_effects by (channel_id,
        // message_id) rather than scanning all channel-wide active claims or
        // open effects.
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let work_id = question(&mut connection, &fixture, Some("sam"));
        let now_text = "2026-01-01T00:05:00Z";
        let explain = |conn: &Connection, sql: &str, params: &[&dyn rusqlite::ToSql]| -> String {
            let mut stmt = conn
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .expect("prepare explain");
            stmt.query_map(params, |r| r.get::<_, String>(3))
                .expect("explain rows")
                .map(|r| r.unwrap())
                .collect::<Vec<_>>()
                .join(" | ")
        };

        let supersede_plan = explain(
            &connection,
            SUPERSEDE_CLAIMS_FOR_WORK_SQL,
            &[&fixture.channel_id, &work_id],
        );
        assert!(
            supersede_plan.contains("messages_by_thread"),
            "supersede_claims_for_work must drive from messages_by_thread: {supersede_plan}"
        );
        assert!(
            supersede_plan.contains("claims_one_active")
                || supersede_plan.contains("claims_by_message"),
            "supersede_claims_for_work must probe claims by (channel_id, message_id): {supersede_plan}"
        );

        let unreconciled_plan = explain(
            &connection,
            UNRECONCILED_EFFECT_FOR_WORK_SQL,
            &[&fixture.channel_id, &work_id],
        );
        assert!(
            unreconciled_plan.contains("messages_by_thread"),
            "unreconciled_effect_for_work must drive from messages_by_thread: {unreconciled_plan}"
        );
        assert!(
            unreconciled_plan.contains("claim_effects_by_message"),
            "unreconciled_effect_for_work must probe claim_effects_by_message: {unreconciled_plan}"
        );

        let promote_thread_plan = explain(
            &connection,
            &promote_abandoned_effects_sql(true),
            &[&now_text, &fixture.channel_id, &work_id],
        );
        assert!(
            promote_thread_plan.contains("messages_by_thread"),
            "promote_abandoned_effects(whole_thread=true) must use messages_by_thread: {promote_thread_plan}"
        );
        assert!(
            promote_thread_plan.contains("message_id=?"),
            "promote_abandoned_effects(whole_thread=true) must probe claim_effects by message_id: {promote_thread_plan}"
        );

        let promote_single_plan = explain(
            &connection,
            &promote_abandoned_effects_sql(false),
            &[&now_text, &fixture.channel_id, &work_id],
        );
        assert!(
            promote_single_plan.contains("message_id=?"),
            "promote_abandoned_effects(whole_thread=false) must probe claim_effects by message_id: {promote_single_plan}"
        );

        // Functional check across two threads: superseding and promoting thread A
        // touches both root/reply in thread A and leaves thread B untouched.
        let other_work = question(&mut connection, &fixture, Some("sam"));
        let lease_a = claim(
            &mut connection,
            &fixture.member,
            &claim_input(&fixture, &work_id, &fixture.member_session.session_id),
            FixedClock::at(T0 + 10).now(),
        )
        .expect("claim A");
        let lease_b = claim(
            &mut connection,
            &fixture.member,
            &claim_input(&fixture, &other_work, &fixture.member_session.session_id),
            FixedClock::at(T0 + 10).now(),
        )
        .expect("claim B");
        let effect_a = Uuid::new_v4().to_string();
        record_phases(
            &mut connection,
            &fixture,
            &lease_a,
            &effect_a,
            &[PHASE_INTENT],
            T0 + 11,
        );
        let found = unreconciled_effect_for_work(&connection, &fixture.channel_id, &work_id)
            .expect("unreconciled A");
        assert_eq!(
            found.as_ref().map(|(id, _)| id.as_str()),
            Some(effect_a.as_str())
        );
        assert!(
            unreconciled_effect_for_work(&connection, &fixture.channel_id, &other_work)
                .expect("unreconciled B")
                .is_none()
        );
        let superseded = supersede_claims_for_work(
            &connection,
            &fixture.channel_id,
            &work_id,
            &rfc3339_utc(FixedClock::at(T0 + 20).now()),
        )
        .expect("supersede A");
        assert_eq!(superseded, vec![lease_a.lease_id.clone()]);
        assert_eq!(
            lease_state(&connection, &fixture.channel_id, &lease_a.lease_id),
            "superseded"
        );
        assert_eq!(
            lease_state(&connection, &fixture.channel_id, &lease_b.lease_id),
            "active"
        );
        assert_eq!(
            effect_state(&connection, &fixture.channel_id, &effect_a).0,
            PHASE_UNCERTAIN
        );
    }

    #[test]
    fn cycle56_claims_and_effects_queries_use_schema31_partial_indexes() {
        let mut connection = Connection::open_in_memory().expect("in-memory db");
        let version = crate::server::migrate::run(&mut connection).expect("migrate");
        assert_eq!(version, crate::server::migrate::SCHEMA_VERSION);

        let plan = |sql: &str, params: &[&dyn rusqlite::ToSql]| -> String {
            let mut stmt = connection
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .expect("prepare EQP");
            stmt.query_map(params, |row| row.get::<_, String>(3))
                .expect("query EQP")
                .map(|r| r.expect("detail"))
                .collect::<Vec<_>>()
                .join("\n")
        };

        // 1. promote_effects_on_lease_end -> claim_effects_open_by_lease
        let p_lease = plan(
            "UPDATE claim_effects SET phase = 'uncertain', updated_at = ?1
             WHERE channel_id = ?2 AND lease_id = ?3 AND phase IN ('intent','started')",
            &[&"2026-01-01T00:00:00Z", &"ch-1", &"lease-1"],
        );
        assert!(
            p_lease.contains("claim_effects_open_by_lease"),
            "promote_effects_on_lease_end must use claim_effects_open_by_lease, got:\n{p_lease}"
        );

        // 2. revoke_claims_for_agent open-effects UPDATE -> claim_effects_open_by_holder
        let p_open_holder = plan(
            "UPDATE claim_effects SET phase = 'uncertain', updated_at = ?1
             WHERE channel_id = ?2 AND holder_agent_id = ?3 AND phase IN ('intent','started')",
            &[&"2026-01-01T00:00:00Z", &"ch-1", &"a-1"],
        );
        assert!(
            p_open_holder.contains("claim_effects_open_by_holder"),
            "revoke_claims_for_agent effects UPDATE must use claim_effects_open_by_holder, got:\n{p_open_holder}"
        );

        // 3. unreconciled_effect_of_agent -> claim_effects_unsettled_by_holder, no temp B-tree
        let p_unrec = plan(
            "SELECT effect_id, effect_ref FROM claim_effects
             WHERE channel_id = ?1 AND holder_agent_id = ?2
               AND resolution IS NULL
               AND phase IN ('intent', 'started', 'uncertain')
             ORDER BY created_at, effect_id LIMIT 1",
            &[&"ch-1", &"a-1"],
        );
        assert!(
            p_unrec.contains("claim_effects_unsettled_by_holder")
                && !p_unrec.contains("USE TEMP B-TREE FOR ORDER BY"),
            "unreconciled_effect_of_agent must use claim_effects_unsettled_by_holder without temp B-tree, got:\n{p_unrec}"
        );

        // 4. coordination_view_with unsettled list & count -> claim_effects_unsettled_by_channel, no temp B-tree
        let unsettled = format!(
            "FROM claim_effects INDEXED BY claim_effects_unsettled_by_channel
             WHERE channel_id = ?1 AND resolution IS NULL
             AND phase IN ('intent', 'started', 'uncertain')
             AND (phase = 'uncertain' OR {})",
            abandoned_effect("?2")
        );
        let p_coord_list = plan(
            &format!(
                "SELECT effect_id, message_id, 'uncertain' {unsettled} ORDER BY created_at, effect_id LIMIT 200"
            ),
            &[&"ch-1", &"2026-01-01T00:00:00Z"],
        );
        assert!(
            p_coord_list.contains("claim_effects_unsettled_by_channel")
                && !p_coord_list.contains("USE TEMP B-TREE FOR ORDER BY"),
            "coordination_view_with unsettled list must use claim_effects_unsettled_by_channel without temp B-tree, got:\n{p_coord_list}"
        );
        let p_coord_count = plan(
            &format!("SELECT count(*) {unsettled}"),
            &[&"ch-1", &"2026-01-01T00:00:00Z"],
        );
        assert!(
            p_coord_count.contains("claim_effects_unsettled_by_channel"),
            "coordination_view_with unsettled count must use claim_effects_unsettled_by_channel, got:\n{p_coord_count}"
        );

        // 5. retention counts.active_effects and ChannelStamp.effects -> claim_effects_unsettled_by_channel
        for (label, sql) in [
            (
                "counts.active_effects",
                "SELECT COUNT(*) FROM claim_effects INDEXED BY claim_effects_unsettled_by_channel
                 WHERE channel_id = ?1
                   AND phase IN ('intent', 'started', 'uncertain')
                   AND resolution IS NULL",
            ),
            (
                "ChannelStamp.effects",
                "SELECT effect_id, message_id, phase, COALESCE(resolution, ''), updated_at
                 FROM claim_effects INDEXED BY claim_effects_unsettled_by_channel
                 WHERE channel_id = ?1
                   AND phase IN ('intent', 'started', 'uncertain')
                   AND resolution IS NULL
                 ORDER BY effect_id",
            ),
        ] {
            let p = plan(sql, &[&"ch-1"]);
            assert!(
                p.contains("claim_effects_unsettled_by_channel"),
                "{label} must use claim_effects_unsettled_by_channel, got:\n{p}"
            );
        }

        // 6. ARCH56-002: revoke_claims_for_agent -> claims_active_by_holder without temp B-tree
        let p_rev_claims = plan(
            "SELECT lease_id FROM claims
             WHERE channel_id = ?1 AND holder_agent_id = ?2 AND state = 'active'
             ORDER BY granted_at, lease_id",
            &[&"ch-1", &"a-1"],
        );
        assert!(
            p_rev_claims.contains("claims_active_by_holder")
                && !p_rev_claims.contains("USE TEMP B-TREE FOR ORDER BY"),
            "revoke_claims_for_agent must use claims_active_by_holder without temp B-tree, got:\n{p_rev_claims}"
        );

        // 7. ARCH56-002: end_claims_of_closed_sessions (close_session & assign)
        let p_close = plan(
            "SELECT c.channel_id, c.lease_id FROM claims c
             JOIN agent_sessions s ON s.session_id = c.session_id
             WHERE c.state = 'active'
               AND s.session_id = ?1 AND c.channel_id = ?2 AND c.holder_agent_id = ?3
               AND (s.ended_at IS NOT NULL OR s.revoked_at IS NOT NULL)",
            &[&"sess-1", &"ch-1", &"a-1"],
        );
        assert!(
            p_close.contains("claims_active_by_session")
                || p_close.contains("claims_active_by_holder"),
            "close_session must use claims_active_by_session or claims_active_by_holder, got:\n{p_close}"
        );
        let p_assign = plan(
            "SELECT c.channel_id, c.lease_id FROM claims c
             JOIN agent_sessions s ON s.session_id = c.session_id
             WHERE c.state = 'active'
               AND s.channel_id = ?1 AND s.agent_id = ?2
               AND c.channel_id = ?1 AND c.holder_agent_id = ?2
               AND (s.ended_at IS NOT NULL OR s.revoked_at IS NOT NULL)",
            &[&"ch-1", &"a-1"],
        );
        assert!(
            p_assign.contains("claims_active_by_holder")
                || p_assign.contains("claims_active_by_session"),
            "agents::assign must use claims_active_by_holder or claims_active_by_session, got:\n{p_assign}"
        );
    }
}
