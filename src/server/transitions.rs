//! Transfer proposals and consent (F-035).
//!
//! A preview is an expiring (15 minutes, S6-R3), actor-bound plan over exact
//! work, duty and coordinator items with the revisions observed when it was
//! created. Applying a preview whose revisions drifted, that expired or that was
//! already consumed is `stale_preview` and writes nothing. An offer or request
//! creates one durable proposal in the same transaction that consumes the
//! preview; accept, decline and cancel are bound to a proposal and never consume
//! a preview.
//!
//! Consent is side-specific: `proposal_approvals` holds at most one row per
//! side, so one party can never approve the other's side. The initiating party's
//! explicit request counts for their own side. Pending consent never moves
//! ownership, advances a revision or appends a `work_transferred` event; F-036
//! commits the transfer. A proposal expires after 24 hours (S6-R3): reads report
//! `expired` without a write, and a mutating route marks it, appends one
//! `proposal_closed` event and writes receipts to the parties.
//!
//! The operator override is a separate, admin-only, phrase-confirmed and
//! preview-bound route. It writes `override_audit` and creates an approved
//! proposal whose incoming consent is still required (S6-R8). A work or duty
//! transfer needs a committed `status` handover reference; an override may omit
//! it only with `reconcile_required`, which is stored in the audit scope and
//! later carried by F-036's `work_transferred` event.

use crate::server::claims;
use crate::server::context::AuthContext;
use crate::server::coordination::{
    self, caller_is_admin, digest, resolve_open_channel, stored_receipt, write_receipt,
    write_receipt_if_absent,
};
use crate::server::error::AuthError;
use crate::server::events::{self, AppendedEvent, append_in_transaction, rfc3339_utc};
use crate::server::is_uuid;
use crate::server::membership::{append_error, caller_channel_agent, require_active_member};
use crate::server::sessions;
use crate::server::stream::StreamHub;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

/// Preview lifetime in seconds (S6-R3).
pub const PREVIEW_SECONDS: u64 = 900;
/// Proposal lifetime in seconds (S6-R3).
pub const PROPOSAL_SECONDS: u64 = 86_400;
/// Maximum reason length in Unicode scalar values.
pub const MAX_REASON_CHARS: usize = 512;
/// Maximum selected items in one preview.
pub const MAX_ITEMS: usize = 50;

pub const ACTION_OFFER: &str = "offer";
pub const ACTION_REQUEST: &str = "request";
pub const ACTION_ACCEPT: &str = "accept";
pub const ACTION_DECLINE: &str = "decline";
pub const ACTION_CANCEL: &str = "cancel";
pub const ACTION_OVERRIDE: &str = "override";
/// F-037: self-service departure of the caller's own agent.
pub const ACTION_LEAVE: &str = "leave";

pub const SIDE_OUTGOING: &str = "outgoing";
pub const SIDE_INCOMING: &str = "incoming";

pub const ITEM_WORK: &str = "work";
pub const ITEM_DUTY: &str = "duty";
pub const ITEM_COORDINATOR: &str = "coordinator";

/// Receipt kinds for `GET /v1/operations/{operation_id}`.
pub const KIND_PROPOSAL: &str = "proposal";
pub const KIND_OVERRIDE: &str = "override";
/// F-036: the committed transfer receipt, readable by both parties' accounts.
pub const KIND_TRANSFER: &str = "transfer";
/// F-037: the committed departure receipt, readable by the departing account.
pub const KIND_LEAVE: &str = "leave";
/// What applying a preview may have recorded. Its digest names the action.
const APPLIED_KINDS: &[&str] = &[KIND_PROPOSAL, KIND_TRANSFER, KIND_LEAVE];
/// The most items a departure's receipt lists itself.
const MAX_RECEIPT_ITEMS: usize = 25;
/// How many items an answer lists. The counts beside them are always exact, and
/// the events of a departure name every item.
const MAX_LISTED_ITEMS: usize = 500;

/// The notice word for a work change (schema 009's fixed vocabulary).
pub const NOTICE_WORK_CHANGED: &str = "work_changed";

/// The generic notice state word used for a proposal closure. The notice
/// vocabulary is fixed by schema 009 (S6-R1); the proposal state is the durable
/// record and this receipt only tells the parties that it changed.
pub const NOTICE_PROPOSAL_CLOSED: &str = "change";

pub const WARNING_PREDECESSOR_UNAVAILABLE: &str = "predecessor_unavailable";
pub const WARNING_HANDOVER_MISSING: &str = "handover_missing";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewInput {
    pub channel_id: String,
    pub action: String,
    pub session_id: Option<String>,
    pub target_agent_id: Option<String>,
    pub work_ids: Vec<String>,
    pub duty_ids: Vec<String>,
    pub include_coordinator: bool,
    pub handover_ref: Option<String>,
    pub reconcile_required: bool,
    pub proposal_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewItem {
    pub kind: String,
    pub id: String,
    pub revision: i64,
    pub current_holder_agent_id: Option<String>,
    pub agent_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Impact {
    pub work_count: i64,
    pub duty_count: i64,
    pub coordinator: bool,
    pub requester_agent_ids: Vec<String>,
}

/// The coordinator disposition a departure will commit (F-037/S6-R9). A
/// departing holder either transfers the role to a successor that accepted it
/// in a transfer proposal, or clears it to vacant. The role never moves to an
/// agent that did not accept it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaveCoordinatorView {
    pub held: bool,
    pub revision: i64,
    pub disposition: String,
    pub successor_agent_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewOutcome {
    pub preview_id: String,
    pub action: String,
    pub expires_at: String,
    pub channel_id: String,
    pub generation: i64,
    pub actor_agent_id: Option<String>,
    pub target_agent_id: Option<String>,
    pub items: Vec<PreviewItem>,
    pub required_approvals: Vec<String>,
    pub preapproved: Vec<String>,
    pub warnings: Vec<String>,
    pub impact: Impact,
    /// F-037: the departing agent, derived from the session, never the body.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// F-037: work and duty IDs that return to the unassigned queue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub will_be_unassigned: Option<Vec<String>>,
    /// How many there are, also when the list above is cut short.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unassigned_count: Option<i64>,
    /// F-037: the coordinator disposition, present only when the caller holds
    /// the role.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coordinator: Option<LeaveCoordinatorView>,
    /// F-037: the consenting transfer proposal the leave completes, when any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposal_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyInput {
    pub channel_id: String,
    pub operation_id: String,
    pub preview_id: String,
    pub action: String,
    pub session_id: Option<String>,
    pub proposal_id: Option<String>,
    /// F-037: the successor named by a departure (leave only).
    pub successor_agent_id: Option<String>,
    /// F-037: the transfer scope a departure applies (leave only).
    pub work_ids: Vec<String>,
    pub duty_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalView {
    pub side: String,
    pub agent_id: Option<String>,
    pub kind: String,
    pub approved_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplyOutcome {
    /// The transfer proposal this outcome belongs to. A departure has no
    /// proposal of its own (it may complete one), so the field is absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposal_id: Option<String>,
    pub state: String,
    pub preview_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required_approvals: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preapproved: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approvals: Option<Vec<ApprovalView>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    /// The committed work, duty and coordinator revisions (F-036).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revisions: Option<TransferRevisions>,
    /// The `work_transferred` event, or the `coordinator_changed` event for a
    /// coordinator-only commit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_id: Option<String>,
    /// The recorded handover reference, present as `null` when none was used.
    #[serde(default)]
    pub handover_ref: Option<String>,
    #[serde(default)]
    pub replayed: bool,
    /// F-037: the departed agent, derived from the session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// F-037: the consenting successor, or null when the responsibilities
    /// returned to the unassigned queue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub successor_agent_id: Option<String>,
    /// F-037: `transfer` or `vacant` when the caller held the role.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coordinator_disposition: Option<String>,
    /// F-037: how much a departure returned or moved. `revisions` may list less.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_count: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duty_count: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkRevisionView {
    pub work_id: String,
    pub revision: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DutyRevisionView {
    pub duty_id: String,
    pub revision: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoordinatorRevisionView {
    pub revision: i64,
}

/// The revisions one committed transfer produced. IDs and integers only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferRevisions {
    pub work: Vec<WorkRevisionView>,
    pub duties: Vec<DutyRevisionView>,
    pub coordinator: Option<CoordinatorRevisionView>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverrideInput {
    pub channel_id: String,
    pub operation_id: String,
    pub preview_id: String,
    pub reason: String,
    pub confirm: String,
    pub reconcile_required: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverrideOutcome {
    pub override_id: String,
    pub proposal_id: String,
    pub state: String,
    pub required_approvals: Vec<String>,
    pub expires_at: String,
    pub preview_id: String,
    #[serde(default)]
    pub replayed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredItem {
    kind: String,
    id: String,
    revision: i64,
    /// The holder recorded when the proposal was created (F-036 re-checks it).
    #[serde(default)]
    holder_agent_id: Option<String>,
}

struct ItemSnapshot {
    kind: String,
    id: String,
    revision: i64,
    holder: Option<String>,
    name: Option<String>,
}

struct PreviewRow {
    action: String,
    actor_agent_id: Option<String>,
    actor_account_id: String,
    items_json: String,
    target_agent_id: Option<String>,
    include_coordinator: bool,
    handover_ref: Option<String>,
    reconcile_required: bool,
    proposal_id: Option<String>,
    expires_at: String,
    consumed_at: Option<String>,
}

struct ProposalRow {
    proposal_id: String,
    action: String,
    created_by_agent_id: Option<String>,
    created_by_account_id: String,
    target_agent_id: String,
    include_coordinator: bool,
    handover_ref: Option<String>,
    state: String,
    expires_at: String,
    override_id: Option<String>,
}

fn is_agent_action(action: &str) -> bool {
    matches!(
        action,
        ACTION_OFFER
            | ACTION_REQUEST
            | ACTION_ACCEPT
            | ACTION_DECLINE
            | ACTION_CANCEL
            | ACTION_LEAVE
    )
}

fn valid_reason(reason: &str) -> bool {
    let chars = reason.chars().count();
    (1..=MAX_REASON_CHARS).contains(&chars) && !reason.chars().any(char::is_control)
}

pub fn validate_preview_input(input: &PreviewInput) -> Result<(), AuthError> {
    if !is_uuid(&input.channel_id)
        || !is_agent_action(&input.action) && input.action != ACTION_OVERRIDE
    {
        return Err(AuthError::InvalidPayload);
    }
    if input.work_ids.len() + input.duty_ids.len() > MAX_ITEMS {
        return Err(AuthError::InvalidPayload);
    }
    if input.work_ids.iter().any(|id| !is_uuid(id))
        || input.duty_ids.iter().any(|id| !is_uuid(id))
        || input
            .target_agent_id
            .as_deref()
            .is_some_and(|id| !is_uuid(id))
        || input.handover_ref.as_deref().is_some_and(|id| !is_uuid(id))
        || input.proposal_id.as_deref().is_some_and(|id| !is_uuid(id))
    {
        return Err(AuthError::InvalidPayload);
    }
    if has_duplicates(&input.work_ids) || has_duplicates(&input.duty_ids) {
        return Err(AuthError::InvalidPayload);
    }
    match input.action.as_str() {
        ACTION_OFFER | ACTION_REQUEST => {
            if input.session_id.is_none()
                || input.target_agent_id.is_none()
                || input.proposal_id.is_some()
                || input.reconcile_required
            {
                return Err(AuthError::InvalidPayload);
            }
        }
        ACTION_OVERRIDE => {
            if input.session_id.is_some() {
                return Err(AuthError::OperatorForbidden);
            }
            if input.target_agent_id.is_none() || input.proposal_id.is_some() {
                return Err(AuthError::InvalidPayload);
            }
        }
        ACTION_ACCEPT | ACTION_DECLINE | ACTION_CANCEL => {
            if input.session_id.is_none()
                || input.target_agent_id.is_some()
                || input.proposal_id.is_none()
                || input.include_coordinator
                || !input.work_ids.is_empty()
                || !input.duty_ids.is_empty()
                || input.handover_ref.is_some()
                || input.reconcile_required
            {
                return Err(AuthError::InvalidPayload);
            }
        }
        ACTION_LEAVE => {
            // The departing agent comes from the session. The optional target
            // is the named successor, never the leaver; the role disposition is
            // derived from a consenting proposal, so `include_coordinator` is
            // not a caller choice.
            if input.session_id.is_none() || input.include_coordinator || input.reconcile_required {
                return Err(AuthError::InvalidPayload);
            }
        }
        _ => return Err(AuthError::InvalidPayload),
    }
    Ok(())
}

pub fn validate_apply_input(input: &ApplyInput) -> Result<(), AuthError> {
    if !is_uuid(&input.channel_id)
        || !is_uuid(&input.operation_id)
        || !is_uuid(&input.preview_id)
        || !is_agent_action(&input.action)
        || input.session_id.is_none()
    {
        return Err(AuthError::InvalidPayload);
    }
    if input.work_ids.iter().any(|id| !is_uuid(id))
        || input.duty_ids.iter().any(|id| !is_uuid(id))
        || input
            .successor_agent_id
            .as_deref()
            .is_some_and(|id| !is_uuid(id))
        || input.proposal_id.as_deref().is_some_and(|id| !is_uuid(id))
        || has_duplicates(&input.work_ids)
        || has_duplicates(&input.duty_ids)
    {
        return Err(AuthError::InvalidPayload);
    }
    match input.action.as_str() {
        ACTION_OFFER | ACTION_REQUEST => {
            if input.proposal_id.is_some()
                || input.successor_agent_id.is_some()
                || !input.work_ids.is_empty()
                || !input.duty_ids.is_empty()
            {
                return Err(AuthError::InvalidPayload);
            }
        }
        ACTION_ACCEPT | ACTION_DECLINE | ACTION_CANCEL => {
            if input.proposal_id.as_deref().is_none_or(|id| !is_uuid(id))
                || input.successor_agent_id.is_some()
                || !input.work_ids.is_empty()
                || !input.duty_ids.is_empty()
            {
                return Err(AuthError::InvalidPayload);
            }
        }
        ACTION_LEAVE => {}
        _ => return Err(AuthError::InvalidPayload),
    }
    Ok(())
}

pub fn validate_override_input(input: &OverrideInput) -> Result<(), AuthError> {
    if !is_uuid(&input.channel_id)
        || !is_uuid(&input.operation_id)
        || !is_uuid(&input.preview_id)
        || !valid_reason(&input.reason)
        || input.confirm.is_empty()
    {
        return Err(AuthError::InvalidPayload);
    }
    Ok(())
}

fn has_duplicates(values: &[String]) -> bool {
    let mut seen = std::collections::HashSet::new();
    values.iter().any(|value| !seen.insert(value))
}

fn preview_digest(input: &PreviewInput) -> String {
    let mut work = input.work_ids.clone();
    work.sort();
    let mut duty = input.duty_ids.clone();
    duty.sort();
    let mut parts = vec![
        input.channel_id.clone(),
        input.action.clone(),
        input.target_agent_id.clone().unwrap_or_default(),
        input.include_coordinator.to_string(),
        input.handover_ref.clone().unwrap_or_default(),
        input.reconcile_required.to_string(),
        input.proposal_id.clone().unwrap_or_default(),
    ];
    parts.extend(work);
    parts.extend(duty);
    let refs: Vec<&str> = parts.iter().map(String::as_str).collect();
    digest(&refs)
}

fn apply_digest(input: &ApplyInput) -> String {
    let mut work = input.work_ids.clone();
    work.sort();
    let mut duty = input.duty_ids.clone();
    duty.sort();
    let mut parts = vec![
        input.channel_id.clone(),
        input.action.clone(),
        input.preview_id.clone(),
        input.session_id.clone().unwrap_or_default(),
        input.proposal_id.clone().unwrap_or_default(),
        input.successor_agent_id.clone().unwrap_or_default(),
        // Two fields that no longer exist. An operation that was recorded
        // before an upgrade must still be recognised when it is repeated.
        String::new(),
        "0".to_owned(),
    ];
    parts.extend(work);
    parts.extend(duty);
    let refs: Vec<&str> = parts.iter().map(String::as_str).collect();
    digest(&refs)
}

fn override_digest(input: &OverrideInput) -> String {
    digest(&[
        &input.channel_id,
        &input.preview_id,
        &input.reason,
        &input.confirm,
        &input.reconcile_required.to_string(),
    ])
}

fn required_sides(action: &str) -> Vec<String> {
    match action {
        ACTION_OFFER | ACTION_REQUEST => {
            vec![SIDE_OUTGOING.to_owned(), SIDE_INCOMING.to_owned()]
        }
        ACTION_OVERRIDE => vec![SIDE_INCOMING.to_owned()],
        _ => Vec::new(),
    }
}

fn creation_preapproved(action: &str) -> Vec<String> {
    match action {
        ACTION_OFFER => vec![SIDE_OUTGOING.to_owned()],
        ACTION_REQUEST => vec![SIDE_INCOMING.to_owned()],
        ACTION_OVERRIDE => vec![SIDE_OUTGOING.to_owned()],
        _ => Vec::new(),
    }
}

fn items_json(items: &[ItemSnapshot]) -> String {
    let stored: Vec<StoredItem> = items
        .iter()
        .map(|item| StoredItem {
            kind: item.kind.clone(),
            id: item.id.clone(),
            revision: item.revision,
            holder_agent_id: item.holder.clone(),
        })
        .collect();
    serde_json::to_string(&stored).unwrap_or_else(|_| "[]".to_owned())
}

fn parse_items(json_text: &str) -> Result<Vec<StoredItem>, AuthError> {
    serde_json::from_str(json_text).map_err(|_| AuthError::Internal)
}

fn load_work(
    connection: &Connection,
    channel_id: &str,
    work_id: &str,
) -> Result<ItemSnapshot, AuthError> {
    let row: Option<(Option<String>, i64)> = connection
        .query_row(
            "SELECT holder_agent_id, revision FROM work_assignments
             WHERE channel_id = ?1 AND work_id = ?2",
            params![channel_id, work_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let Some((holder, revision)) = row else {
        return Err(AuthError::NotFound);
    };
    let name = match holder.as_deref() {
        Some(agent) => holder_name(connection, channel_id, agent)?,
        None => None,
    };
    Ok(ItemSnapshot {
        kind: ITEM_WORK.to_owned(),
        id: work_id.to_owned(),
        revision,
        holder,
        name,
    })
}

fn load_duty(
    connection: &Connection,
    channel_id: &str,
    duty_id: &str,
) -> Result<ItemSnapshot, AuthError> {
    let row: Option<(Option<String>, i64)> = connection
        .query_row(
            "SELECT holder_agent_id, revision FROM named_duties
             WHERE channel_id = ?1 AND duty_id = ?2 AND state = 'active'",
            params![channel_id, duty_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let Some((holder, revision)) = row else {
        return Err(AuthError::NotFound);
    };
    let name = match holder.as_deref() {
        Some(agent) => holder_name(connection, channel_id, agent)?,
        None => None,
    };
    Ok(ItemSnapshot {
        kind: ITEM_DUTY.to_owned(),
        id: duty_id.to_owned(),
        revision,
        holder,
        name,
    })
}

fn load_coordinator(connection: &Connection, channel_id: &str) -> Result<ItemSnapshot, AuthError> {
    let row: (Option<String>, i64) = connection
        .query_row(
            "SELECT holder_agent_id, revision FROM channel_coordinators
             WHERE channel_id = ?1",
            params![channel_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?
        .ok_or(AuthError::Internal)?;
    let (holder, revision) = row;
    let Some(holder) = holder else {
        return Err(AuthError::CoordinatorVacant);
    };
    Ok(ItemSnapshot {
        kind: ITEM_COORDINATOR.to_owned(),
        id: channel_id.to_owned(),
        revision,
        name: holder_name(connection, channel_id, &holder)?,
        holder: Some(holder),
    })
}

fn holder_name(
    connection: &Connection,
    channel_id: &str,
    agent_id: &str,
) -> Result<Option<String>, AuthError> {
    connection
        .query_row(
            "SELECT name FROM channel_agent_names
             WHERE channel_id = ?1 AND agent_id = ?2 AND retired_at IS NULL",
            params![channel_id, agent_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)
}

fn select_items(
    transaction: &Transaction<'_>,
    channel_id: &str,
    input: &PreviewInput,
) -> Result<Vec<ItemSnapshot>, AuthError> {
    if input.work_ids.is_empty() && input.duty_ids.is_empty() && !input.include_coordinator {
        return Err(AuthError::InvalidPayload);
    }
    let mut items = Vec::with_capacity(input.work_ids.len() + input.duty_ids.len() + 1);
    for work_id in &input.work_ids {
        items.push(load_work(transaction, channel_id, work_id)?);
    }
    for duty_id in &input.duty_ids {
        items.push(load_duty(transaction, channel_id, duty_id)?);
    }
    if input.include_coordinator {
        items.push(load_coordinator(transaction, channel_id)?);
    }
    Ok(items)
}

fn unique_outgoing(items: &[ItemSnapshot]) -> Result<Option<String>, AuthError> {
    let mut holder: Option<String> = None;
    for item in items {
        let Some(current) = item.holder.as_deref() else {
            return Err(AuthError::InvalidPayload);
        };
        match holder.as_deref() {
            None => holder = Some(current.to_owned()),
            Some(existing) if existing == current => {}
            Some(_) => return Err(AuthError::InvalidPayload),
        }
    }
    Ok(holder)
}

fn target_active(
    transaction: &Transaction<'_>,
    channel_id: &str,
    agent_id: &str,
) -> Result<bool, AuthError> {
    crate::server::membership::can_take_work(transaction, channel_id, agent_id)
}

/// Refuse to hand over work its new holder could not finish. An agent cannot
/// answer its own question, and can close it only once somebody else has
/// answered. Nor can it read a question or a handover note from before its
/// history in the channel begins.
fn require_can_answer<'a>(
    transaction: &Transaction<'_>,
    channel_id: &str,
    target: &str,
    work_ids: impl Iterator<Item = &'a str>,
    handover_ref: Option<&str>,
) -> Result<(), AuthError> {
    let hidden = |message_id: &str, own_counts: bool| -> Result<bool, AuthError> {
        transaction
            .query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM message_receipts r
                     JOIN channel_memberships m
                       ON m.channel_id = r.channel_id AND m.agent_id = ?3
                     WHERE r.channel_id = ?1 AND r.message_id = ?2
                       AND (r.seq < m.visible_from_seq
                            OR (?4 AND r.sender_agent_id = ?3 AND NOT EXISTS(
                                SELECT 1 FROM messages a
                                WHERE a.channel_id = ?1 AND a.thread_id = ?2
                                  AND a.kind = 'answer' AND a.sender_agent_id <> ?3))))",
                params![channel_id, message_id, target, own_counts],
                |row| row.get(0),
            )
            .map_err(|_| AuthError::Internal)
    };
    for work_id in work_ids {
        if hidden(work_id, true)? {
            return Err(AuthError::SuccessorCannotAnswer);
        }
    }
    if let Some(reference) = handover_ref
        && hidden(reference, false)?
    {
        return Err(AuthError::SuccessorCannotAnswer);
    }
    Ok(())
}

fn has_open_session(
    transaction: &Transaction<'_>,
    channel_id: &str,
    agent_id: &str,
    now: SystemTime,
) -> Result<bool, AuthError> {
    let open = sessions::newest_open(transaction, channel_id, agent_id)?;
    Ok(open.is_some_and(|open| {
        sessions::status_at(now, &open.last_seen, None, None, None)
            == sessions::SessionStatus::Active
    }))
}

fn is_committed_status(
    transaction: &Transaction<'_>,
    channel_id: &str,
    message_id: &str,
    work_ids: &[String],
) -> Result<bool, AuthError> {
    let row: Option<(Option<String>, String)> = transaction
        .query_row(
            "SELECT parent_id, thread_id FROM messages
             WHERE channel_id = ?1 AND message_id = ?2 AND kind = 'status'",
            params![channel_id, message_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let Some((parent_id, thread_id)) = row else {
        return Ok(false);
    };
    // A standalone status covers a bundle; a status reply only covers a
    // transfer when it lives in one of the selected work threads.
    Ok(parent_id.is_none() || work_ids.iter().any(|work_id| work_id == &thread_id))
}

fn open_session_lenient(
    transaction: &Transaction<'_>,
    context: &AuthContext,
    channel_id: &str,
    session_id: &str,
    now: SystemTime,
) -> Result<coordination::SessionRow, AuthError> {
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
        return Err(AuthError::NotFound);
    };
    if account_id != context.account_id
        || device_id != context.device_id
        || org_id != context.org.org_id
    {
        return Err(AuthError::NotFound);
    }
    sessions::require_heard(now, &last_seen)?;
    Ok(coordination::SessionRow {
        agent_id,
        device_id,
        last_seen,
    })
}

fn load_preview(
    transaction: &Transaction<'_>,
    channel_id: &str,
    preview_id: &str,
) -> Result<PreviewRow, AuthError> {
    let row: Option<PreviewRow> = transaction
        .query_row(
            "SELECT action, actor_agent_id, actor_account_id, items_json,
                    target_agent_id, include_coordinator, handover_ref, reconcile_required,
                    proposal_id, expires_at, consumed_at
             FROM transition_previews
             WHERE channel_id = ?1 AND preview_id = ?2",
            params![channel_id, preview_id],
            |row| {
                Ok(PreviewRow {
                    action: row.get(0)?,
                    actor_agent_id: row.get(1)?,
                    actor_account_id: row.get(2)?,
                    items_json: row.get(3)?,
                    target_agent_id: row.get(4)?,
                    include_coordinator: row.get::<_, i64>(5)? == 1,
                    handover_ref: row.get(6)?,
                    reconcile_required: row.get::<_, i64>(7)? == 1,
                    proposal_id: row.get(8)?,
                    expires_at: row.get(9)?,
                    consumed_at: row.get(10)?,
                })
            },
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    row.ok_or(AuthError::StalePreview { reason: "expired" })
}

fn load_proposal(
    transaction: &Transaction<'_>,
    channel_id: &str,
    proposal_id: &str,
) -> Result<ProposalRow, AuthError> {
    let row: Option<ProposalRow> = transaction
        .query_row(
            "SELECT proposal_id, action, created_by_agent_id, created_by_account_id,
                    target_agent_id, include_coordinator, handover_ref, state, expires_at,
                    override_id
             FROM transfer_proposals
             WHERE channel_id = ?1 AND proposal_id = ?2",
            params![channel_id, proposal_id],
            |row| {
                Ok(ProposalRow {
                    proposal_id: row.get(0)?,
                    action: row.get(1)?,
                    created_by_agent_id: row.get(2)?,
                    created_by_account_id: row.get(3)?,
                    target_agent_id: row.get(4)?,
                    include_coordinator: row.get::<_, i64>(5)? == 1,
                    handover_ref: row.get(6)?,
                    state: row.get(7)?,
                    expires_at: row.get(8)?,
                    override_id: row.get(9)?,
                })
            },
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    row.ok_or(AuthError::NotFound)
}

/// The sides whose consent still counts. Consent is a person's: it ends when
/// the agent is given to somebody else or its owner leaves the organisation.
fn approved_sides(
    connection: &Connection,
    channel_id: &str,
    proposal_id: &str,
) -> Result<Vec<String>, AuthError> {
    let mut statement = connection
        .prepare(
            "SELECT p.side FROM proposal_approvals p
             WHERE p.channel_id = ?1 AND p.proposal_id = ?2
               AND (p.kind = 'override' OR EXISTS(
                    SELECT 1 FROM channel_agents a
                    JOIN channels c ON c.channel_id = a.channel_id
                    JOIN org_memberships o
                      ON o.org_id = c.org_id AND o.account_id = a.account_id
                     AND o.state = 'active'
                    WHERE a.agent_id = p.agent_id AND a.account_id = p.account_id))
             ORDER BY p.side",
        )
        .map_err(|_| AuthError::Internal)?;
    statement
        .query_map(params![channel_id, proposal_id], |row| row.get(0))
        .map_err(|_| AuthError::Internal)?
        .collect::<Result<Vec<String>, _>>()
        .map_err(|_| AuthError::Internal)
}

fn approvals(
    connection: &Connection,
    channel_id: &str,
    proposal_id: &str,
) -> Result<Vec<ApprovalView>, AuthError> {
    let mut statement = connection
        .prepare(
            "SELECT side, agent_id, kind, approved_at FROM proposal_approvals
             WHERE channel_id = ?1 AND proposal_id = ?2 ORDER BY side",
        )
        .map_err(|_| AuthError::Internal)?;
    statement
        .query_map(params![channel_id, proposal_id], |row| {
            Ok(ApprovalView {
                side: row.get(0)?,
                agent_id: row.get(1)?,
                kind: row.get(2)?,
                approved_at: row.get(3)?,
            })
        })
        .map_err(|_| AuthError::Internal)?
        .collect::<Result<Vec<ApprovalView>, _>>()
        .map_err(|_| AuthError::Internal)
}

fn load_proposal_items(
    connection: &Connection,
    channel_id: &str,
    proposal_id: &str,
) -> Result<Vec<StoredItem>, AuthError> {
    let mut statement = connection
        .prepare(
            "SELECT item_kind, item_id, expected_revision, holder_agent_id
             FROM proposal_items
             WHERE channel_id = ?1 AND proposal_id = ?2 ORDER BY item_kind, item_id",
        )
        .map_err(|_| AuthError::Internal)?;
    statement
        .query_map(params![channel_id, proposal_id], |row| {
            Ok(StoredItem {
                kind: row.get(0)?,
                id: row.get(1)?,
                revision: row.get(2)?,
                holder_agent_id: row.get(3)?,
            })
        })
        .map_err(|_| AuthError::Internal)?
        .collect::<Result<Vec<StoredItem>, _>>()
        .map_err(|_| AuthError::Internal)
}

fn reload_item(
    connection: &Connection,
    channel_id: &str,
    stored: &StoredItem,
) -> Result<ItemSnapshot, AuthError> {
    match stored.kind.as_str() {
        ITEM_WORK => load_work(connection, channel_id, &stored.id),
        ITEM_DUTY => load_duty(connection, channel_id, &stored.id),
        ITEM_COORDINATOR => load_coordinator(connection, channel_id),
        _ => Err(AuthError::Internal),
    }
}

/// An item of a proposal that is to be closed. Nothing moves, so it may be gone
/// or held by nobody by now; then it is shown as it was recorded.
fn item_to_close(
    connection: &Connection,
    channel_id: &str,
    stored: &StoredItem,
) -> Result<ItemSnapshot, AuthError> {
    match reload_item(connection, channel_id, stored) {
        Err(AuthError::CoordinatorVacant | AuthError::NotFound) => Ok(ItemSnapshot {
            kind: stored.kind.clone(),
            id: stored.id.clone(),
            revision: stored.revision,
            holder: None,
            name: None,
        }),
        current => current,
    }
}

fn proposal_outgoing(
    connection: &Connection,
    channel_id: &str,
    proposal_id: &str,
) -> Result<Option<String>, AuthError> {
    let mut holders = proposal_holders(connection, channel_id, proposal_id)?;
    // Several of them cannot consent as one side.
    Ok(holders.pop().filter(|_| holders.is_empty()))
}

/// Everyone who held an item when the proposal was made. An override may take
/// items from several agents.
fn proposal_holders(
    connection: &Connection,
    channel_id: &str,
    proposal_id: &str,
) -> Result<Vec<String>, AuthError> {
    // The outgoing side is the holder recorded when the proposal was created.
    // A party that acquires an item later is never treated as its approver.
    connection
        .prepare(
            "SELECT DISTINCT holder_agent_id FROM proposal_items
             WHERE channel_id = ?1 AND proposal_id = ?2 AND holder_agent_id IS NOT NULL
             ORDER BY holder_agent_id",
        )
        .map_err(|_| AuthError::Internal)?
        .query_map(params![channel_id, proposal_id], |row| row.get(0))
        .map_err(|_| AuthError::Internal)?
        .collect::<Result<Vec<String>, _>>()
        .map_err(|_| AuthError::Internal)
}

fn terminal_state(state: &str) -> Option<&'static str> {
    match state {
        "declined" => Some("declined"),
        "cancelled" => Some("cancelled"),
        "expired" => Some("expired"),
        "committed" => Some("committed"),
        "superseded" => Some("superseded"),
        _ => None,
    }
}

/// The raw work row without the preview-only name lookup, so a commit can tell
/// a vanished or moved row from an unknown one and report it as a stale item.
fn raw_work(
    connection: &Connection,
    channel_id: &str,
    work_id: &str,
) -> Result<Option<(Option<String>, i64)>, AuthError> {
    connection
        .query_row(
            "SELECT holder_agent_id, revision FROM work_assignments
             WHERE channel_id = ?1 AND work_id = ?2",
            params![channel_id, work_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| AuthError::Internal)
}

/// The raw active duty row for a commit re-check.
fn raw_duty(
    connection: &Connection,
    channel_id: &str,
    duty_id: &str,
) -> Result<Option<(Option<String>, i64)>, AuthError> {
    connection
        .query_row(
            "SELECT holder_agent_id, revision FROM named_duties
             WHERE channel_id = ?1 AND duty_id = ?2 AND state = 'active'",
            params![channel_id, duty_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| AuthError::Internal)
}

/// The raw coordinator row for a commit re-check; a vacant role is reported as
/// a stale item rather than as `coordinator_vacant`.
fn raw_coordinator(
    connection: &Connection,
    channel_id: &str,
) -> Result<Option<(Option<String>, i64)>, AuthError> {
    connection
        .query_row(
            "SELECT holder_agent_id, revision FROM channel_coordinators
             WHERE channel_id = ?1",
            params![channel_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| AuthError::Internal)
}

/// The `reconcile_required` flag an operator recorded in the override audit
/// scope (S6-R8). A proposal not created by an override reads false.
fn override_reconcile_required(
    connection: &Connection,
    channel_id: &str,
    override_id: &str,
) -> Result<bool, AuthError> {
    let scope: Option<String> = connection
        .query_row(
            "SELECT scope_json FROM override_audit
             WHERE channel_id = ?1 AND override_id = ?2",
            params![channel_id, override_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    Ok(scope
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| value.get("reconcile_required").and_then(Value::as_bool))
        .unwrap_or(false))
}

/// The sender agent of one moved root question, used for its `work_changed`
/// notice.
fn root_sender(
    connection: &Connection,
    channel_id: &str,
    work_id: &str,
) -> Result<Option<String>, AuthError> {
    connection
        .query_row(
            "SELECT sender_agent_id FROM messages
             WHERE channel_id = ?1 AND message_id = ?2",
            params![channel_id, work_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)
}

fn agent_account(
    connection: &Connection,
    channel_id: &str,
    agent_id: &str,
) -> Result<Option<String>, AuthError> {
    connection
        .query_row(
            "SELECT account_id FROM channel_agents
             WHERE channel_id = ?1 AND agent_id = ?2",
            params![channel_id, agent_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)
}

/// The most items one `work_transferred` event names. An agent may leave more
/// work than one event can hold; then the channel gets several.
const TRANSFER_EVENT_ITEMS: usize = 500;

/// Say in the channel what a departing agent handed over, or gave back when
/// there is no successor, and tell everybody it concerns.
#[allow(clippy::too_many_arguments)]
fn append_transfers(
    transaction: &Transaction<'_>,
    channel_id: &str,
    attribution: &events::AttributionSnapshot,
    from_agent_id: &str,
    to_agent_id: Option<&str>,
    work: &[WorkRevisionView],
    duties: &[DutyRevisionView],
    coordinator_revision: Option<i64>,
    reconcile_required: bool,
    now_text: &str,
    seqs: &mut Vec<i64>,
) -> Result<(), AuthError> {
    let items: Vec<(&str, &str, i64)> = work
        .iter()
        .map(|item| (ITEM_WORK, item.work_id.as_str(), item.revision))
        .chain(
            duties
                .iter()
                .map(|item| (ITEM_DUTY, item.duty_id.as_str(), item.revision)),
        )
        .collect();
    for items in items.chunks(TRANSFER_EVENT_ITEMS) {
        let payload = json!({
            "to_agent_id": to_agent_id,
            "items": items
                .iter()
                .map(|(kind, id, revision)| json!({
                    "kind": kind,
                    "id": id,
                    "revision": revision,
                }))
                .collect::<Vec<Value>>(),
            "coordinator_revision": coordinator_revision,
            "reconcile_required": reconcile_required,
        })
        .to_string();
        let event = append_in_transaction(
            transaction,
            channel_id,
            events::WORK_TRANSFERRED,
            &payload,
            Some(attribution),
            now_text,
        )
        .map_err(append_error)?;
        seqs.push(event.seq);
        let mut recipients: Vec<String> = to_agent_id.map(str::to_owned).into_iter().collect();
        recipients.push(from_agent_id.to_owned());
        for (_, work_id, _) in items.iter().filter(|(kind, _, _)| *kind == ITEM_WORK) {
            if let Some(sender) = root_sender(transaction, channel_id, work_id)?
                && !recipients.contains(&sender)
            {
                recipients.push(sender);
            }
        }
        for recipient in recipients {
            insert_work_notice(
                transaction,
                channel_id,
                &event.event_id,
                &recipient,
                now_text,
            )?;
        }
    }
    Ok(())
}

fn insert_work_notice(
    transaction: &Transaction<'_>,
    channel_id: &str,
    event_id: &str,
    recipient_agent_id: &str,
    now_text: &str,
) -> Result<(), AuthError> {
    transaction
        .execute(
            "INSERT INTO notice_receipts
             (channel_id, event_id, recipient_agent_id, revision, notice,
              delivered_at, acknowledged_at, created_at)
             VALUES (?1, ?2, ?3, 0, ?4, NULL, NULL, ?5)",
            params![
                channel_id,
                event_id,
                recipient_agent_id,
                NOTICE_WORK_CHANGED,
                now_text
            ],
        )
        .map_err(|_| AuthError::Internal)?;
    Ok(())
}

/// Commit one fully approved proposal: re-check every recorded revision and
/// holder, require a committed handover reference exactly when work or duties
/// move, refuse unresolved uncertain effects, move the items, supersede old
/// claims, move the role and its lease, append the events and notices, and
/// write one account-keyed transfer receipt per party. It runs inside the
/// caller's `BEGIN IMMEDIATE` transaction; a refusal writes nothing. Returns
/// the committed outcome and the event sequences to publish as hints after the
/// commit.
#[allow(clippy::too_many_arguments)] // The transaction inputs are explicit.
fn commit_transfer(
    transaction: &Transaction<'_>,
    context: &AuthContext,
    channel_id: &str,
    proposal: &ProposalRow,
    session: &coordination::SessionRow,
    input: &ApplyInput,
    digest: &str,
    now: SystemTime,
    now_text: &str,
) -> Result<(ApplyOutcome, Vec<i64>), AuthError> {
    let stored = load_proposal_items(transaction, channel_id, &proposal.proposal_id)?;
    let mut work_items: Vec<(String, i64)> = Vec::new();
    let mut duty_items: Vec<(String, i64)> = Vec::new();
    let mut coordinator_expected: Option<i64> = None;
    let mut stale: Vec<String> = Vec::new();

    for item in &stored {
        match item.kind.as_str() {
            ITEM_WORK => match raw_work(transaction, channel_id, &item.id)? {
                Some((holder, revision))
                    if revision == item.revision && holder == item.holder_agent_id =>
                {
                    work_items.push((item.id.clone(), revision));
                }
                _ => stale.push(item.id.clone()),
            },
            ITEM_DUTY => match raw_duty(transaction, channel_id, &item.id)? {
                Some((holder, revision))
                    if revision == item.revision && holder == item.holder_agent_id =>
                {
                    duty_items.push((item.id.clone(), revision));
                }
                _ => stale.push(item.id.clone()),
            },
            ITEM_COORDINATOR => match raw_coordinator(transaction, channel_id)? {
                Some((Some(holder), revision))
                    if revision == item.revision
                        && item.holder_agent_id.as_deref() == Some(holder.as_str()) =>
                {
                    coordinator_expected = Some(revision);
                }
                _ => stale.push(item.id.clone()),
            },
            _ => return Err(AuthError::Internal),
        }
    }
    if !stale.is_empty() {
        stale.sort();
        stale.dedup();
        return Err(AuthError::StaleRevisionItems { items: stale });
    }

    let work_ids: Vec<String> = work_items.iter().map(|(id, _)| id.clone()).collect();
    let moves_work_or_duty = !work_items.is_empty() || !duty_items.is_empty();
    let reconcile_required = match proposal.override_id.as_deref() {
        Some(override_id) => override_reconcile_required(transaction, channel_id, override_id)?,
        None => false,
    };
    if moves_work_or_duty {
        match proposal.handover_ref.as_deref() {
            Some(reference) => {
                if !is_committed_status(transaction, channel_id, reference, &work_ids)? {
                    return Err(AuthError::HandoverRequired);
                }
            }
            None if !reconcile_required => return Err(AuthError::HandoverRequired),
            None => {}
        }
    }

    require_can_answer(
        transaction,
        channel_id,
        &proposal.target_agent_id,
        work_ids.iter().map(String::as_str),
        proposal.handover_ref.as_deref(),
    )?;

    // An external action that may still be running holds the moved work: first
    // promote every abandoned `intent`/`started` effect in each moved thread
    // (the crashed-holder safety net), then refuse the whole bundle while any
    // effect in a moved thread is an unresolved `uncertain` row or is still
    // `intent`/`started` under a live claim. The promotion is part of this
    // transaction, so a refusal writes nothing and the next claim promotes the
    // abandoned row durably (F-036).
    for work_id in &work_ids {
        claims::promote_abandoned_effects_for_work(transaction, channel_id, work_id, now_text)?;
        if let Some((effect_id, effect_ref)) =
            claims::unreconciled_effect_for_work(transaction, channel_id, work_id)?
        {
            return Err(AuthError::EffectUncertain {
                effect_id,
                effect_ref,
            });
        }
    }

    let target = proposal.target_agent_id.clone();
    let mut work_revisions = Vec::with_capacity(work_items.len());
    for (work_id, expected) in &work_items {
        let updated = transaction
            .execute(
                "UPDATE work_assignments
                 SET holder_agent_id = ?1, revision = revision + 1,
                     reconcile_required = ?2, updated_at = ?3
                 WHERE channel_id = ?4 AND work_id = ?5 AND revision = ?6",
                params![
                    target,
                    i64::from(reconcile_required),
                    now_text,
                    channel_id,
                    work_id,
                    expected
                ],
            )
            .map_err(|_| AuthError::Internal)?;
        if updated != 1 {
            return Err(AuthError::StaleRevisionItems {
                items: vec![work_id.clone()],
            });
        }
        work_revisions.push(WorkRevisionView {
            work_id: work_id.clone(),
            revision: expected + 1,
        });
    }
    let mut duty_revisions = Vec::with_capacity(duty_items.len());
    for (duty_id, expected) in &duty_items {
        let updated = transaction
            .execute(
                "UPDATE named_duties
                 SET holder_agent_id = ?1, revision = revision + 1, updated_at = ?2
                 WHERE channel_id = ?3 AND duty_id = ?4 AND revision = ?5
                   AND state = 'active'",
                params![target, now_text, channel_id, duty_id, expected],
            )
            .map_err(|_| AuthError::Internal)?;
        if updated != 1 {
            return Err(AuthError::StaleRevisionItems {
                items: vec![duty_id.clone()],
            });
        }
        duty_revisions.push(DutyRevisionView {
            duty_id: duty_id.clone(),
            revision: expected + 1,
        });
    }

    let mut coordinator_revision = None;
    let mut role_from: Option<String> = None;
    let mut role_old_revision = 0;
    if let Some(expected) = coordinator_expected {
        let (holder, _) = raw_coordinator(transaction, channel_id)?.ok_or(AuthError::Internal)?;
        role_from = holder;
        role_old_revision = expected;
        let (revision, _lease) = coordination::move_role(
            transaction,
            context,
            channel_id,
            &target,
            expected,
            now,
            now_text,
        )?;
        coordinator_revision = Some(CoordinatorRevisionView { revision });
    }

    for work_id in &work_ids {
        claims::supersede_claims_for_work(transaction, channel_id, work_id, now_text)?;
    }

    let closed = transaction
        .execute(
            "UPDATE transfer_proposals SET state = 'committed', resolved_at = ?1
             WHERE channel_id = ?2 AND proposal_id = ?3
               AND state IN ('pending', 'approved')",
            params![now_text, channel_id, proposal.proposal_id],
        )
        .map_err(|_| AuthError::Internal)?;
    if closed != 1 {
        return Err(AuthError::Internal);
    }

    let mut seqs = Vec::new();
    let mut event_id: Option<String> = None;
    if moves_work_or_duty {
        let items: Vec<Value> = work_revisions
            .iter()
            .map(|item| {
                json!({
                    "kind": ITEM_WORK,
                    "id": item.work_id,
                    "revision": item.revision,
                })
            })
            .chain(duty_revisions.iter().map(|item| {
                json!({
                    "kind": ITEM_DUTY,
                    "id": item.duty_id,
                    "revision": item.revision,
                })
            }))
            .collect();
        let payload = json!({
            "to_agent_id": target,
            "items": items,
            "coordinator_revision": coordinator_revision.as_ref().map(|value| value.revision),
            "reconcile_required": reconcile_required,
        })
        .to_string();
        let attribution =
            sessions::attribution_as(transaction, context, channel_id, Some(&session.agent_id))?;
        let event = append_in_transaction(
            transaction,
            channel_id,
            events::WORK_TRANSFERRED,
            &payload,
            Some(&attribution),
            now_text,
        )
        .map_err(append_error)?;
        seqs.push(event.seq);
        event_id = Some(event.event_id.clone());

        let mut recipients = vec![target.clone()];
        for outgoing in proposal_holders(transaction, channel_id, &proposal.proposal_id)? {
            if !recipients.contains(&outgoing) {
                recipients.push(outgoing);
            }
        }
        for work_id in &work_ids {
            if let Some(sender) = root_sender(transaction, channel_id, work_id)?
                && !recipients.contains(&sender)
            {
                recipients.push(sender);
            }
        }
        for recipient in recipients {
            insert_work_notice(
                transaction,
                channel_id,
                &event.event_id,
                &recipient,
                now_text,
            )?;
        }
    }
    if let Some(from) = role_from.as_deref()
        && let Some(revision) = coordinator_revision.as_ref()
    {
        let (changed_event, seq) = coordination::append_role_change(
            transaction,
            context,
            channel_id,
            Some(&session.agent_id),
            from,
            &target,
            role_old_revision,
            revision.revision,
            now_text,
        )?;
        seqs.push(seq);
        if event_id.is_none() {
            event_id = Some(changed_event);
        }
    }

    let outcome = ApplyOutcome {
        proposal_id: Some(proposal.proposal_id.clone()),
        state: "committed".to_owned(),
        preview_id: input.preview_id.clone(),
        required_approvals: None,
        preapproved: None,
        approvals: None,
        expires_at: None,
        revisions: Some(TransferRevisions {
            work: work_revisions,
            duties: duty_revisions,
            coordinator: coordinator_revision,
        }),
        event_id: event_id.clone(),
        handover_ref: proposal.handover_ref.clone(),
        replayed: false,
        agent_id: None,
        successor_agent_id: None,
        coordinator_disposition: None,
        work_count: None,
        duty_count: None,
    };
    let result = json!({
        "proposal_id": outcome.proposal_id,
        "state": outcome.state,
        "preview_id": outcome.preview_id,
        "revisions": outcome.revisions,
        "event_id": outcome.event_id,
        "handover_ref": outcome.handover_ref,
    });

    // One account-keyed receipt per party, so either side can settle a lost
    // response with `GET /v1/operations/{operation_id}` (S6-R2).
    let mut accounts: Vec<String> = Vec::new();
    if let Some(account) = agent_account(transaction, channel_id, &target)? {
        accounts.push(account);
    }
    for outgoing in proposal_holders(transaction, channel_id, &proposal.proposal_id)? {
        accounts.extend(agent_account(transaction, channel_id, &outgoing)?);
    }
    accounts.sort();
    accounts.dedup();
    for account in accounts {
        if account == context.account_id {
            write_receipt(
                transaction,
                channel_id,
                &account,
                Some(&session.agent_id),
                &input.operation_id,
                digest,
                KIND_TRANSFER,
                &result,
                now_text,
            )?;
        } else {
            write_receipt_if_absent(
                transaction,
                channel_id,
                &account,
                Some(&session.agent_id),
                &input.operation_id,
                digest,
                KIND_TRANSFER,
                &result,
                now_text,
            )?;
        }
    }

    Ok((outcome, seqs))
}

/// Mark a proposal expired, append one `proposal_closed` event and write a
/// receipt to each party in the caller's transaction. Returns the new head
/// sequence when an event was appended.
fn mark_expired(
    transaction: &Transaction<'_>,
    context: &AuthContext,
    channel_id: &str,
    actor_agent_id: Option<&str>,
    proposal: &ProposalRow,
    now_text: &str,
) -> Result<i64, AuthError> {
    transaction
        .execute(
            "UPDATE transfer_proposals SET state = 'expired', resolved_at = ?1
             WHERE channel_id = ?2 AND proposal_id = ?3
               AND state IN ('pending', 'approved')",
            params![now_text, channel_id, proposal.proposal_id],
        )
        .map_err(|_| AuthError::Internal)?;
    let attribution = sessions::attribution_as(transaction, context, channel_id, actor_agent_id)?;
    let payload = json!({
        "proposal_id": proposal.proposal_id,
        "state": "expired",
    })
    .to_string();
    let event: AppendedEvent = append_in_transaction(
        transaction,
        channel_id,
        events::PROPOSAL_CLOSED,
        &payload,
        Some(&attribution),
        now_text,
    )
    .map_err(append_error)?;

    let mut recipients: Vec<String> = Vec::new();
    if target_active(transaction, channel_id, &proposal.target_agent_id)? {
        recipients.push(proposal.target_agent_id.clone());
    }
    for outgoing in proposal_holders(transaction, channel_id, &proposal.proposal_id)? {
        if !recipients.contains(&outgoing) && target_active(transaction, channel_id, &outgoing)? {
            recipients.push(outgoing);
        }
    }
    for recipient in recipients {
        transaction
            .execute(
                "INSERT INTO notice_receipts
                 (channel_id, event_id, recipient_agent_id, revision, notice,
                  delivered_at, acknowledged_at, created_at)
                 VALUES (?1, ?2, ?3, 0, ?4, NULL, NULL, ?5)",
                params![
                    channel_id,
                    event.event_id,
                    recipient,
                    NOTICE_PROPOSAL_CLOSED,
                    now_text
                ],
            )
            .map_err(|_| AuthError::Internal)?;
    }
    Ok(event.seq)
}

/// End every open transfer when a channel is archived or restored. Consent and
/// previews were given for the channel as it was; nothing agreed before may be
/// completed after it reopens. The parties are told, as for any expiry.
pub(crate) fn close_open_proposals(
    transaction: &Transaction<'_>,
    context: &AuthContext,
    channel_id: &str,
    now_text: &str,
) -> Result<(), AuthError> {
    let open: Vec<String> = {
        let mut statement = transaction
            .prepare(
                "SELECT proposal_id FROM transfer_proposals
                 WHERE channel_id = ?1 AND state IN ('pending', 'approved')
                 ORDER BY created_at, proposal_id",
            )
            .map_err(|_| AuthError::Internal)?;
        statement
            .query_map(params![channel_id], |row| row.get(0))
            .map_err(|_| AuthError::Internal)?
            .collect::<Result<_, _>>()
            .map_err(|_| AuthError::Internal)?
    };
    for proposal_id in open {
        let proposal = load_proposal(transaction, channel_id, &proposal_id)?;
        mark_expired(transaction, context, channel_id, None, &proposal, now_text)?;
    }
    transaction
        .execute(
            "UPDATE transition_previews SET consumed_at = ?2
             WHERE channel_id = ?1 AND consumed_at IS NULL",
            params![channel_id, now_text],
        )
        .map_err(|_| AuthError::Internal)?;
    Ok(())
}

fn publish_if_event(
    hints: Option<&StreamHub>,
    context: &AuthContext,
    channel_id: &str,
    head_seq: Option<i64>,
    generation: i64,
) {
    if let (Some(hints), Some(head_seq)) = (hints, head_seq) {
        hints.publish_hint(&context.org.org_id, channel_id, head_seq, generation);
    }
}

fn party_authority(
    transaction: &Transaction<'_>,
    _context: &AuthContext,
    channel_id: &str,
    proposal: &ProposalRow,
    caller_agent: &str,
) -> Result<bool, AuthError> {
    if proposal.target_agent_id == caller_agent {
        return Ok(true);
    }
    if proposal.created_by_agent_id.as_deref() == Some(caller_agent) {
        return Ok(true);
    }
    if proposal_outgoing(transaction, channel_id, &proposal.proposal_id)?.as_deref()
        == Some(caller_agent)
    {
        return Ok(true);
    }
    Ok(false)
}

fn proposal_is_expired(proposal: &ProposalRow, now_text: &str) -> bool {
    proposal.expires_at.as_str() <= now_text
}

/// Create an expiring, actor-bound preview. The transaction writes only the
/// preview row unless a referenced proposal is past its expiry, in which case it
/// is marked expired in the same transaction (reads never write).
/// The responsibilities one departing agent holds in a channel (F-037).
struct LeaveScope {
    work: Vec<ItemSnapshot>,
    duty: Vec<ItemSnapshot>,
    coordinator: Option<ItemSnapshot>,
}

/// The approved transfer proposal a departure completes, when one applies.
struct LeaveProposal {
    proposal: ProposalRow,
    items: Vec<StoredItem>,
}

fn epoch_millis(now: SystemTime) -> u64 {
    now.duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

fn hex_value(byte: u8) -> u8 {
    match byte {
        b'0'..=b'9' => byte - b'0',
        b'a'..=b'f' => byte - b'a' + 10,
        b'A'..=b'F' => byte - b'A' + 10,
        _ => 0,
    }
}

fn hex_bytes(hex: &str) -> [u8; 32] {
    let mut out = [0u8; 32];
    let source = hex.as_bytes();
    for (index, slot) in out.iter_mut().enumerate() {
        let high = hex_value(source.get(index * 2).copied().unwrap_or(b'0'));
        let low = hex_value(source.get(index * 2 + 1).copied().unwrap_or(b'0'));
        *slot = (high << 4) | low;
    }
    out
}

/// The 74 bits of a UUIDv7-layout preview token that are not the creation
/// timestamp, the version nibble or the variant bits. They carry a truncated
/// SHA-256 digest of the preview binding, so a stateless leave preview can still
/// refuse a drifted scope without a database row (S6-R1 forbids a migration).
fn leave_free_position(index: usize) -> u32 {
    if index < 4 {
        75 - index as u32
    } else if index < 12 {
        71 - (index - 4) as u32
    } else if index < 18 {
        61 - (index - 12) as u32
    } else {
        55 - (index - 18) as u32
    }
}

fn leave_digest_bits(digest_hex: &str) -> u128 {
    let bytes = hex_bytes(digest_hex);
    let mut value = 0u128;
    for index in 0..74 {
        let bit = (bytes[index / 8] >> (7 - (index % 8))) & 1;
        value |= (bit as u128) << leave_free_position(index);
    }
    value
}

fn leave_free_mask() -> u128 {
    let mut mask = 0u128;
    for index in 0..74 {
        mask |= 1u128 << leave_free_position(index);
    }
    mask
}

fn leave_preview_id(now: SystemTime, digest_hex: &str) -> String {
    let millis = epoch_millis(now) & ((1u64 << 48) - 1);
    let token = ((millis as u128) << 80)
        | (0x7u128 << 76)
        | (0b10u128 << 62)
        | leave_digest_bits(digest_hex);
    Uuid::from_u128(token).to_string()
}

/// Parse a leave preview token, returning its creation milliseconds and the
/// raw 128-bit value. A malformed or non-v7 token is `invalid_payload`.
fn parse_leave_token(token: &str) -> Result<(u64, u128), AuthError> {
    let uuid = Uuid::parse_str(token).map_err(|_| AuthError::InvalidPayload)?;
    let value = uuid.as_u128();
    if ((value >> 76) & 0xF) != 7 || ((value >> 62) & 0x3) != 0b10 {
        return Err(AuthError::InvalidPayload);
    }
    Ok((((value >> 80) & ((1u128 << 48) - 1)) as u64, value))
}

fn leave_scope(
    transaction: &Transaction<'_>,
    channel_id: &str,
    agent_id: &str,
) -> Result<LeaveScope, AuthError> {
    let name = holder_name(transaction, channel_id, agent_id)?;
    let mut work = Vec::new();
    {
        let mut statement = transaction
            .prepare(
                "SELECT work_id, revision FROM work_assignments
                 WHERE channel_id = ?1 AND holder_agent_id = ?2 AND holder_agent_id IS NOT NULL
                 ORDER BY work_id",
            )
            .map_err(|_| AuthError::Internal)?;
        let rows = statement
            .query_map(params![channel_id, agent_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })
            .map_err(|_| AuthError::Internal)?;
        for row in rows {
            let (id, revision) = row.map_err(|_| AuthError::Internal)?;
            work.push(ItemSnapshot {
                kind: ITEM_WORK.to_owned(),
                id,
                revision,
                holder: Some(agent_id.to_owned()),
                name: name.clone(),
            });
        }
    }
    let mut duty = Vec::new();
    {
        let mut statement = transaction
            .prepare(
                "SELECT duty_id, revision FROM named_duties
                 WHERE channel_id = ?1 AND holder_agent_id = ?2 AND state = 'active'
                 ORDER BY duty_id",
            )
            .map_err(|_| AuthError::Internal)?;
        let rows = statement
            .query_map(params![channel_id, agent_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })
            .map_err(|_| AuthError::Internal)?;
        for row in rows {
            let (id, revision) = row.map_err(|_| AuthError::Internal)?;
            duty.push(ItemSnapshot {
                kind: ITEM_DUTY.to_owned(),
                id,
                revision,
                holder: Some(agent_id.to_owned()),
                name: name.clone(),
            });
        }
    }
    let coordinator = match raw_coordinator(transaction, channel_id)? {
        Some((Some(holder), revision)) if holder == agent_id => Some(ItemSnapshot {
            kind: ITEM_COORDINATOR.to_owned(),
            id: channel_id.to_owned(),
            revision,
            holder: Some(agent_id.to_owned()),
            name: name.clone(),
        }),
        _ => None,
    };
    Ok(LeaveScope {
        work,
        duty,
        coordinator,
    })
}

fn item_ids(items: &[StoredItem], kind: &str) -> Vec<String> {
    items
        .iter()
        .filter(|item| item.kind == kind)
        .map(|item| item.id.clone())
        .collect()
}

/// The same IDs in the order the database lists them.
fn in_order(ids: &[String]) -> Vec<String> {
    let mut ids = ids.to_vec();
    ids.sort();
    ids
}

/// Resolve the approved transfer proposal a departure completes. A named
/// successor must be backed by an approved, unexpired proposal whose work and
/// duty items exactly cover the requested transfer scope; a proposal may also
/// include the coordinator role (S6-R9). Without a proposal the departure
/// unassigns everything the caller holds.
#[allow(clippy::too_many_arguments)]
fn resolve_leave_proposal(
    transaction: &Transaction<'_>,
    channel_id: &str,
    agent_id: &str,
    proposal_id: Option<&str>,
    successor: Option<&str>,
    requested_work: &[String],
    requested_duty: &[String],
    scope: &LeaveScope,
    now_text: &str,
) -> Result<Option<LeaveProposal>, AuthError> {
    let (requested_work, requested_duty) = (in_order(requested_work), in_order(requested_duty));
    let held_work: Vec<String> = scope.work.iter().map(|item| item.id.clone()).collect();
    let held_duty: Vec<String> = scope.duty.iter().map(|item| item.id.clone()).collect();
    let wanted_work = if requested_work.is_empty() {
        held_work.clone()
    } else {
        requested_work.clone()
    };
    let wanted_duty = if requested_duty.is_empty() {
        held_duty.clone()
    } else {
        requested_duty.clone()
    };

    let proposal = match proposal_id {
        Some(id) => Some(load_proposal(transaction, channel_id, id)?),
        None => match successor {
            Some(target) => find_matching_leave_proposal(
                transaction,
                channel_id,
                agent_id,
                target,
                &wanted_work,
                &wanted_duty,
                scope,
                now_text,
            )?,
            None => None,
        },
    };

    let Some(proposal) = proposal else {
        if successor.is_some() {
            return Err(AuthError::ConsentRequired);
        }
        // A caller-selected scope without a proposal must be the complete set
        // of held responsibilities: leaving ends the membership, so nothing
        // may be silently left behind.
        if (!requested_work.is_empty() && wanted_work != held_work)
            || (!requested_duty.is_empty() && wanted_duty != held_duty)
        {
            return Err(AuthError::InvalidPayload);
        }
        return Ok(None);
    };

    if proposal.target_agent_id == agent_id || successor == Some(agent_id) {
        return Err(AuthError::InvalidPayload);
    }
    if terminal_state(&proposal.state).is_some() || proposal_is_expired(&proposal, now_text) {
        return Err(AuthError::ConsentRequired);
    }
    // The successor's consent is the incoming approval recorded when it
    // requested the responsibilities. The departure supplies the outgoing
    // acceptance in its own transaction, so a pending request is usable while
    // an offer whose incoming side never accepted is not (S6-R9).
    let approved = approved_sides(transaction, channel_id, &proposal.proposal_id)?;
    if !approved.iter().any(|side| side == SIDE_INCOMING) {
        return Err(AuthError::ConsentRequired);
    }
    if proposal_outgoing(transaction, channel_id, &proposal.proposal_id)?.as_deref()
        != Some(agent_id)
    {
        return Err(AuthError::ConsentRequired);
    }
    if let Some(named) = successor
        && named != proposal.target_agent_id
    {
        return Err(AuthError::ConsentRequired);
    }
    if !target_active(transaction, channel_id, &proposal.target_agent_id)? {
        return Err(AuthError::SuccessorRevoked);
    }

    let items = load_proposal_items(transaction, channel_id, &proposal.proposal_id)?;
    let proposal_work = item_ids(&items, ITEM_WORK);
    let proposal_duty = item_ids(&items, ITEM_DUTY);
    if proposal_id.is_some() {
        // An explicit proposal defines the transfer scope. Caller-supplied IDs,
        // when present, must match it exactly.
        if (!requested_work.is_empty() && proposal_work != requested_work)
            || (!requested_duty.is_empty() && proposal_duty != requested_duty)
        {
            return Err(AuthError::ConsentRequired);
        }
    } else if proposal_work != wanted_work || proposal_duty != wanted_duty {
        return Err(AuthError::ConsentRequired);
    }

    require_can_answer(
        transaction,
        channel_id,
        &proposal.target_agent_id,
        proposal_work.iter().map(String::as_str),
        proposal.handover_ref.as_deref(),
    )?;

    let mut stale = Vec::new();
    for item in &items {
        match item.kind.as_str() {
            ITEM_WORK => match raw_work(transaction, channel_id, &item.id)? {
                Some((holder, revision))
                    if holder.as_deref() == Some(agent_id) && revision == item.revision => {}
                _ => stale.push(item.id.clone()),
            },
            ITEM_DUTY => match raw_duty(transaction, channel_id, &item.id)? {
                Some((holder, revision))
                    if holder.as_deref() == Some(agent_id) && revision == item.revision => {}
                _ => stale.push(item.id.clone()),
            },
            ITEM_COORDINATOR => {
                if scope.coordinator.is_none() {
                    return Err(AuthError::ConsentRequired);
                }
                match raw_coordinator(transaction, channel_id)? {
                    Some((Some(holder), revision))
                        if holder == agent_id && revision == item.revision => {}
                    _ => stale.push(item.id.clone()),
                }
            }
            _ => return Err(AuthError::Internal),
        }
    }
    if !stale.is_empty() {
        stale.sort();
        stale.dedup();
        return Err(AuthError::StaleRevisionItems { items: stale });
    }
    Ok(Some(LeaveProposal { proposal, items }))
}

/// Find an unexpired proposal to one successor whose incoming side already
/// consented and whose work and duty items exactly match the requested transfer
/// scope. A proposal that includes the coordinator role is preferred when the
/// caller holds it.
#[allow(clippy::too_many_arguments)]
fn find_matching_leave_proposal(
    transaction: &Transaction<'_>,
    channel_id: &str,
    agent_id: &str,
    target: &str,
    wanted_work: &[String],
    wanted_duty: &[String],
    scope: &LeaveScope,
    now_text: &str,
) -> Result<Option<ProposalRow>, AuthError> {
    let mut candidates: Vec<(i64, String, String)> = {
        let mut statement = transaction
            .prepare(
                "SELECT include_coordinator, created_at, proposal_id FROM transfer_proposals
                 WHERE channel_id = ?1 AND target_agent_id = ?2
                   AND state IN ('pending', 'approved')
                 ORDER BY include_coordinator DESC, created_at DESC, proposal_id DESC",
            )
            .map_err(|_| AuthError::Internal)?;
        statement
            .query_map(params![channel_id, target], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(|_| AuthError::Internal)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| AuthError::Internal)?
    };
    candidates.sort_by(|left, right| {
        right
            .0
            .cmp(&left.0)
            .then_with(|| right.1.cmp(&left.1))
            .then_with(|| right.2.cmp(&left.2))
    });
    for (include_coordinator, _, proposal_id) in candidates {
        if include_coordinator == 1 && scope.coordinator.is_none() {
            continue;
        }
        let proposal = load_proposal(transaction, channel_id, &proposal_id)?;
        if proposal_is_expired(&proposal, now_text) {
            continue;
        }
        let approved = approved_sides(transaction, channel_id, &proposal.proposal_id)?;
        if !approved.iter().any(|side| side == SIDE_INCOMING) {
            continue;
        }
        if proposal_outgoing(transaction, channel_id, &proposal.proposal_id)?.as_deref()
            != Some(agent_id)
        {
            continue;
        }
        let items = load_proposal_items(transaction, channel_id, &proposal.proposal_id)?;
        if item_ids(&items, ITEM_WORK) == wanted_work && item_ids(&items, ITEM_DUTY) == wanted_duty
        {
            return Ok(Some(proposal));
        }
    }
    Ok(None)
}

/// The canonical binding a stateless leave preview token commits to: the actor
/// session, the resolved proposal and successor, the requested transfer scope
/// and every held item revision. A drift in any of them invalidates the token.
#[allow(clippy::too_many_arguments)]
fn leave_binding_digest(
    channel_id: &str,
    generation: i64,
    session_id: &str,
    agent_id: &str,
    proposal_id: Option<&str>,
    successor: Option<&str>,
    requested_work: &[String],
    requested_duty: &[String],
    scope: &LeaveScope,
) -> String {
    let mut work = requested_work.to_vec();
    work.sort();
    let mut duty = requested_duty.to_vec();
    duty.sort();
    let mut parts = vec![
        channel_id.to_owned(),
        ACTION_LEAVE.to_owned(),
        generation.to_string(),
        session_id.to_owned(),
        agent_id.to_owned(),
        proposal_id.unwrap_or_default().to_owned(),
        successor.unwrap_or_default().to_owned(),
    ];
    parts.extend(work);
    parts.extend(duty);
    for item in &scope.work {
        parts.push(format!("{}:{}:{}", item.kind, item.id, item.revision));
    }
    for item in &scope.duty {
        parts.push(format!("{}:{}:{}", item.kind, item.id, item.revision));
    }
    match &scope.coordinator {
        Some(item) => parts.push(format!("{}:{}:{}", item.kind, item.id, item.revision)),
        None => parts.push("coordinator:-".to_owned()),
    }
    let refs: Vec<&str> = parts.iter().map(String::as_str).collect();
    digest(&refs)
}

/// A receipt's result with the lists that were too long to store in it. Such a
/// receipt names the events that hold them. An event that retention has since
/// removed leaves its items out.
pub(crate) fn whole_result(
    connection: &Connection,
    channel_id: &str,
    result_json: &str,
) -> Result<Value, AuthError> {
    let mut result: Value = serde_json::from_str(result_json).map_err(|_| AuthError::Internal)?;
    let event = |seq: i64| -> Result<Value, AuthError> {
        let payload: Option<String> = connection
            .query_row(
                "SELECT payload FROM events WHERE channel_id = ?1 AND seq = ?2",
                params![channel_id, seq],
                |row| row.get(0),
            )
            .optional()
            .map_err(|_| AuthError::Internal)?;
        Ok(payload
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default())
    };
    let Some(fields) = result.as_object_mut() else {
        return Ok(result);
    };
    if let Some(seq) = fields.remove("agents_event").and_then(|seq| seq.as_i64()) {
        let agents = event(seq)?["agent_ids"].take();
        if agents.is_array() {
            result["revoked_agents"] = agents;
        }
        return Ok(result);
    }
    if let Some(Value::Array(seqs)) = fields.remove("revision_events") {
        let (mut work, mut duties) = (Vec::new(), Vec::new());
        for seq in seqs.iter().filter_map(Value::as_i64) {
            for item in event(seq)?["items"].as_array().into_iter().flatten() {
                let (id, revision) = (&item["id"], &item["revision"]);
                if item["kind"] == ITEM_WORK {
                    work.push(json!({ "work_id": id, "revision": revision }));
                } else {
                    duties.push(json!({ "duty_id": id, "revision": revision }));
                }
            }
        }
        work.truncate(MAX_LISTED_ITEMS);
        duties.truncate(MAX_LISTED_ITEMS);
        result["revisions"]["work"] = work.into();
        result["revisions"]["duties"] = duties.into();
    }
    Ok(result)
}

/// Stateless read-only voluntary departure preview (F-037, ARCH50-003).
/// Runs on a pooled WAL reader inside an `unchecked_transaction()` snapshot so
/// leave previews never queue behind or contend with the single SQLite writer.
pub fn leave_preview(
    connection: &Connection,
    context: &AuthContext,
    input: &PreviewInput,
    now: SystemTime,
) -> Result<PreviewOutcome, AuthError> {
    validate_preview_input(input)?;
    let now_text = rfc3339_utc(now);
    let transaction = connection
        .unchecked_transaction()
        .map_err(|_| AuthError::Internal)?;
    require_active_member(&transaction, context)?;
    let channel = resolve_open_channel(&transaction, context, &input.channel_id)?;
    let session_id = input
        .session_id
        .as_deref()
        .ok_or(AuthError::InvalidPayload)?;
    let session = coordination::open_session_strict(
        &transaction,
        context,
        &channel.channel_id,
        session_id,
        now,
    )?;
    let agent_id = session.agent_id.clone();
    let scope = leave_scope(&transaction, &channel.channel_id, &agent_id)?;
    let resolved = resolve_leave_proposal(
        &transaction,
        &channel.channel_id,
        &agent_id,
        input.proposal_id.as_deref(),
        input.target_agent_id.as_deref(),
        &input.work_ids,
        &input.duty_ids,
        &scope,
        &now_text,
    )?;
    let proposal = resolved.as_ref();
    let successor = proposal.map(|value| value.proposal.target_agent_id.clone());
    let transferred_work: Vec<String> = proposal
        .map(|value| item_ids(&value.items, ITEM_WORK))
        .unwrap_or_default();
    let transferred_duty: Vec<String> = proposal
        .map(|value| item_ids(&value.items, ITEM_DUTY))
        .unwrap_or_default();
    let mut will_be_unassigned: Vec<String> = scope
        .work
        .iter()
        .filter(|item| !transferred_work.iter().any(|id| id == &item.id))
        .map(|item| item.id.clone())
        .chain(
            scope
                .duty
                .iter()
                .filter(|item| !transferred_duty.iter().any(|id| id == &item.id))
                .map(|item| item.id.clone()),
        )
        .collect();
    will_be_unassigned.sort();
    let unassigned_count = will_be_unassigned.len() as i64;
    will_be_unassigned.truncate(MAX_LISTED_ITEMS);

    let coordinator = scope.coordinator.as_ref().map(|item| {
        let transfer = proposal.is_some_and(|value| value.proposal.include_coordinator);
        LeaveCoordinatorView {
            held: true,
            revision: item.revision,
            disposition: if transfer { "transfer" } else { "vacant" }.to_owned(),
            successor_agent_id: if transfer { successor.clone() } else { None },
        }
    });

    let mut warnings = Vec::new();
    let moves_work_or_duty = !transferred_work.is_empty() || !transferred_duty.is_empty();
    if moves_work_or_duty {
        let handover_ok = match proposal.and_then(|value| value.proposal.handover_ref.as_deref()) {
            Some(reference) => is_committed_status(
                &transaction,
                &channel.channel_id,
                reference,
                &transferred_work,
            )?,
            None => false,
        };
        if !handover_ok {
            warnings.push(WARNING_HANDOVER_MISSING.to_owned());
        }
    }

    let binding = leave_binding_digest(
        &channel.channel_id,
        channel.generation,
        session_id,
        &agent_id,
        proposal.map(|value| value.proposal.proposal_id.as_str()),
        successor.as_deref(),
        &input.work_ids,
        &input.duty_ids,
        &scope,
    );
    let preview_id = leave_preview_id(now, &binding);
    let expires_at = rfc3339_utc(now + Duration::from_secs(PREVIEW_SECONDS));

    let items: Vec<PreviewItem> = scope
        .work
        .iter()
        .chain(scope.duty.iter())
        .take(MAX_LISTED_ITEMS)
        .chain(scope.coordinator.iter())
        .map(|item| PreviewItem {
            kind: item.kind.clone(),
            id: item.id.clone(),
            revision: item.revision,
            current_holder_agent_id: item.holder.clone(),
            agent_name: item.name.clone(),
        })
        .collect();

    let outcome = PreviewOutcome {
        preview_id,
        action: ACTION_LEAVE.to_owned(),
        expires_at,
        channel_id: channel.channel_id.clone(),
        generation: channel.generation,
        actor_agent_id: Some(agent_id.clone()),
        target_agent_id: successor.clone(),
        items,
        required_approvals: Vec::new(),
        preapproved: Vec::new(),
        warnings,
        impact: Impact {
            work_count: scope.work.len() as i64,
            duty_count: scope.duty.len() as i64,
            coordinator: scope.coordinator.is_some(),
            requester_agent_ids: vec![agent_id.clone()],
        },
        agent_id: Some(agent_id),
        will_be_unassigned: Some(will_be_unassigned),
        unassigned_count: Some(unassigned_count),
        coordinator,
        proposal_id: proposal.map(|value| value.proposal.proposal_id.clone()),
    };
    transaction.commit().map_err(|_| AuthError::Internal)?;
    Ok(outcome)
}

/// Commit one voluntary departure. The caller's own agent is derived from its
/// open session, never from the body. Everything the agent holds is resolved in
/// this transaction: the approved proposal's items move to the consenting
/// successor, everything else returns to the unassigned queue, the role moves
/// only with a consenting proposal that includes it and is otherwise cleared to
/// vacant (S6-R9), and no step writes the channel `admin` role (S6-R10).
#[allow(clippy::too_many_arguments)]
fn commit_leave(
    transaction: &Transaction<'_>,
    context: &AuthContext,
    channel: &crate::server::membership::ChannelRow,
    session: &coordination::SessionRow,
    input: &ApplyInput,
    digest: &str,
    now: SystemTime,
    now_text: &str,
) -> Result<(ApplyOutcome, Vec<i64>), AuthError> {
    let channel_id = channel.channel_id.as_str();
    let agent_id = session.agent_id.as_str();
    let scope = leave_scope(transaction, channel_id, agent_id)?;
    let resolved = resolve_leave_proposal(
        transaction,
        channel_id,
        agent_id,
        input.proposal_id.as_deref(),
        input.successor_agent_id.as_deref(),
        &input.work_ids,
        &input.duty_ids,
        &scope,
        now_text,
    )?;
    let proposal = resolved.as_ref();
    let successor = proposal.map(|value| value.proposal.target_agent_id.clone());
    let transferred_work: Vec<(String, i64)> = proposal
        .map(|value| {
            value
                .items
                .iter()
                .filter(|item| item.kind == ITEM_WORK)
                .map(|item| (item.id.clone(), item.revision))
                .collect()
        })
        .unwrap_or_default();
    let transferred_duty: Vec<(String, i64)> = proposal
        .map(|value| {
            value
                .items
                .iter()
                .filter(|item| item.kind == ITEM_DUTY)
                .map(|item| (item.id.clone(), item.revision))
                .collect()
        })
        .unwrap_or_default();
    let transferred_work_ids: Vec<String> =
        transferred_work.iter().map(|(id, _)| id.clone()).collect();
    let transferred_duty_ids: Vec<String> =
        transferred_duty.iter().map(|(id, _)| id.clone()).collect();
    let unassigned_work: Vec<(String, i64)> = scope
        .work
        .iter()
        .filter(|item| !transferred_work_ids.iter().any(|id| id == &item.id))
        .map(|item| (item.id.clone(), item.revision))
        .collect();
    let unassigned_duty: Vec<(String, i64)> = scope
        .duty
        .iter()
        .filter(|item| !transferred_duty_ids.iter().any(|id| id == &item.id))
        .map(|item| (item.id.clone(), item.revision))
        .collect();
    let coordinator_transfer = proposal.is_some_and(|value| value.proposal.include_coordinator);

    // The stateless preview token binds the session, the resolved proposal, the
    // requested scope and every held revision. A stale token refuses the whole
    // departure before any write.
    let (created_millis, token_value) = parse_leave_token(&input.preview_id)?;
    let now_millis = epoch_millis(now);
    if created_millis > now_millis.saturating_add(60_000)
        || now_millis.saturating_sub(created_millis) > PREVIEW_SECONDS * 1_000
    {
        return Err(AuthError::StalePreview { reason: "expired" });
    }
    let binding = leave_binding_digest(
        channel_id,
        channel.generation,
        input.session_id.as_deref().unwrap_or_default(),
        agent_id,
        proposal.map(|value| value.proposal.proposal_id.as_str()),
        successor.as_deref(),
        &input.work_ids,
        &input.duty_ids,
        &scope,
    );
    if (token_value & leave_free_mask()) != leave_digest_bits(&binding) {
        let mut stale: Vec<String> = scope
            .work
            .iter()
            .map(|item| item.id.clone())
            .chain(scope.duty.iter().map(|item| item.id.clone()))
            .chain(input.work_ids.iter().cloned())
            .chain(input.duty_ids.iter().cloned())
            .collect();
        if scope.coordinator.is_some() {
            stale.push(channel_id.to_owned());
        }
        stale.sort();
        stale.dedup();
        return Err(AuthError::StaleRevisionItems { items: stale });
    }

    // Every held work thread is checked before anything moves. An abandoned
    // effect is promoted first (the crashed-holder safety net), then any
    // unresolved uncertain effect refuses the whole departure.
    for item in &scope.work {
        claims::promote_abandoned_effects_for_work(transaction, channel_id, &item.id, now_text)?;
        if let Some((effect_id, effect_ref)) =
            claims::unreconciled_effect_for_work(transaction, channel_id, &item.id)?
        {
            return Err(AuthError::EffectUncertain {
                effect_id,
                effect_ref,
            });
        }
    }
    if let Some((effect_id, effect_ref)) =
        claims::unreconciled_effect_of_agent(transaction, channel_id, agent_id)?
    {
        return Err(AuthError::EffectUncertain {
            effect_id,
            effect_ref,
        });
    }

    let reconcile_required = proposal
        .and_then(|value| value.proposal.override_id.as_deref())
        .map(|override_id| override_reconcile_required(transaction, channel_id, override_id))
        .transpose()?
        .unwrap_or(false);
    if !transferred_work.is_empty() || !transferred_duty.is_empty() {
        match proposal.and_then(|value| value.proposal.handover_ref.as_deref()) {
            Some(reference) => {
                if !is_committed_status(transaction, channel_id, reference, &transferred_work_ids)?
                {
                    return Err(AuthError::HandoverRequired);
                }
            }
            None if !reconcile_required => return Err(AuthError::HandoverRequired),
            None => {}
        }
    }

    // The departure supplies the outgoing acceptance for the successor's
    // request and closes the proposal in this transaction. An offer whose
    // outgoing side was already recorded keeps its approval row.
    if let Some(value) = proposal {
        let approved = approved_sides(transaction, channel_id, &value.proposal.proposal_id)?;
        if !approved.iter().any(|side| side == SIDE_OUTGOING) {
            transaction
                .execute(
                    "INSERT INTO proposal_approvals
                     (channel_id, proposal_id, side, agent_id, account_id, kind, approved_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, 'self', ?6)
                         ON CONFLICT(channel_id, proposal_id, side) DO UPDATE SET
                             agent_id = excluded.agent_id, account_id = excluded.account_id,
                             kind = excluded.kind, approved_at = excluded.approved_at",
                    params![
                        channel_id,
                        value.proposal.proposal_id,
                        SIDE_OUTGOING,
                        agent_id,
                        context.account_id,
                        now_text
                    ],
                )
                .map_err(|_| AuthError::Internal)?;
        }
        transaction
            .execute(
                "UPDATE transfer_proposals SET state = 'committed', resolved_at = ?1
                 WHERE channel_id = ?2 AND proposal_id = ?3
                   AND state IN ('pending', 'approved')",
                params![now_text, channel_id, value.proposal.proposal_id],
            )
            .map_err(|_| AuthError::Internal)?;
    }

    let mut work_revisions = Vec::with_capacity(scope.work.len());
    let mut duty_revisions = Vec::with_capacity(scope.duty.len());
    let mut work_transfer_revisions = Vec::with_capacity(transferred_work.len());
    let mut duty_transfer_revisions = Vec::with_capacity(transferred_duty.len());
    let mut work_unassign_revisions = Vec::with_capacity(unassigned_work.len());
    let mut duty_unassign_revisions = Vec::with_capacity(unassigned_duty.len());

    if let Some(target) = successor.as_deref() {
        for (work_id, expected) in &transferred_work {
            let updated = transaction
                .execute(
                    "UPDATE work_assignments
                     SET holder_agent_id = ?1, revision = revision + 1,
                         reconcile_required = ?2, updated_at = ?3
                     WHERE channel_id = ?4 AND work_id = ?5 AND revision = ?6",
                    params![
                        target,
                        i64::from(reconcile_required),
                        now_text,
                        channel_id,
                        work_id,
                        expected
                    ],
                )
                .map_err(|_| AuthError::Internal)?;
            if updated != 1 {
                return Err(AuthError::StaleRevisionItems {
                    items: vec![work_id.clone()],
                });
            }
            work_transfer_revisions.push(WorkRevisionView {
                work_id: work_id.clone(),
                revision: expected + 1,
            });
            work_revisions.push(WorkRevisionView {
                work_id: work_id.clone(),
                revision: expected + 1,
            });
        }
        for (duty_id, expected) in &transferred_duty {
            let updated = transaction
                .execute(
                    "UPDATE named_duties
                     SET holder_agent_id = ?1, revision = revision + 1, updated_at = ?2
                     WHERE channel_id = ?3 AND duty_id = ?4 AND revision = ?5
                       AND state = 'active'",
                    params![target, now_text, channel_id, duty_id, expected],
                )
                .map_err(|_| AuthError::Internal)?;
            if updated != 1 {
                return Err(AuthError::StaleRevisionItems {
                    items: vec![duty_id.clone()],
                });
            }
            duty_transfer_revisions.push(DutyRevisionView {
                duty_id: duty_id.clone(),
                revision: expected + 1,
            });
            duty_revisions.push(DutyRevisionView {
                duty_id: duty_id.clone(),
                revision: expected + 1,
            });
        }
    }

    for (work_id, expected) in &unassigned_work {
        let updated = transaction
            .execute(
                "UPDATE work_assignments
                 SET holder_agent_id = NULL, revision = revision + 1, updated_at = ?1
                 WHERE channel_id = ?2 AND work_id = ?3 AND revision = ?4",
                params![now_text, channel_id, work_id, expected],
            )
            .map_err(|_| AuthError::Internal)?;
        if updated != 1 {
            return Err(AuthError::StaleRevisionItems {
                items: vec![work_id.clone()],
            });
        }
        work_unassign_revisions.push(WorkRevisionView {
            work_id: work_id.clone(),
            revision: expected + 1,
        });
        work_revisions.push(WorkRevisionView {
            work_id: work_id.clone(),
            revision: expected + 1,
        });
    }
    for (duty_id, expected) in &unassigned_duty {
        let updated = transaction
            .execute(
                "UPDATE named_duties
                 SET holder_agent_id = NULL, revision = revision + 1, updated_at = ?1
                 WHERE channel_id = ?2 AND duty_id = ?3 AND revision = ?4
                   AND state = 'active'",
                params![now_text, channel_id, duty_id, expected],
            )
            .map_err(|_| AuthError::Internal)?;
        if updated != 1 {
            return Err(AuthError::StaleRevisionItems {
                items: vec![duty_id.clone()],
            });
        }
        duty_unassign_revisions.push(DutyRevisionView {
            duty_id: duty_id.clone(),
            revision: expected + 1,
        });
        duty_revisions.push(DutyRevisionView {
            duty_id: duty_id.clone(),
            revision: expected + 1,
        });
    }

    let mut coordinator_revision = None;
    let mut coordinator_disposition = None;
    let mut role_old_revision = 0;
    if let Some(coordinator) = &scope.coordinator {
        role_old_revision = coordinator.revision;
        if coordinator_transfer {
            let target = successor.as_deref().ok_or(AuthError::Internal)?;
            let (revision, _lease) = coordination::move_role(
                transaction,
                context,
                channel_id,
                target,
                coordinator.revision,
                now,
                now_text,
            )?;
            coordinator_revision = Some(CoordinatorRevisionView { revision });
            coordinator_disposition = Some("transfer".to_owned());
        } else {
            let revision = coordination::clear_role(
                transaction,
                context,
                channel_id,
                agent_id,
                coordinator.revision,
                now_text,
            )?;
            coordinator_revision = Some(CoordinatorRevisionView { revision });
            coordinator_disposition = Some("vacant".to_owned());
        }
    }

    // The departing agent's own claims are revoked first, so they are reported
    // as `revoked` rather than `superseded`; any other agent's claim on a
    // returned or transferred work item is superseded by the ownership change.
    claims::revoke_claims_for_agent(transaction, channel_id, agent_id, now_text)?;
    for item in &scope.work {
        claims::supersede_claims_for_work(transaction, channel_id, &item.id, now_text)?;
    }

    let mut seqs = Vec::new();
    let attribution = sessions::attribution_as(transaction, context, channel_id, Some(agent_id))?;
    let role_revision = coordinator_revision.as_ref().map(|value| value.revision);
    append_transfers(
        transaction,
        channel_id,
        &attribution,
        agent_id,
        successor.as_deref(),
        &work_transfer_revisions,
        &duty_transfer_revisions,
        role_revision,
        reconcile_required,
        now_text,
        &mut seqs,
    )?;
    // Nobody has checked the work that this agent took over and did not finish.
    // Whoever takes it next still has to.
    let mut unchecked = Vec::new();
    let mut checked = Vec::new();
    for item in work_unassign_revisions.iter().cloned() {
        // This return advanced the revision by one.
        let moved_before = item.revision > crate::server::work::INITIAL_REVISION + 1;
        if moved_before && reconcile_required_for_work(transaction, channel_id, &item.work_id)? {
            unchecked.push(item);
        } else {
            checked.push(item);
        }
    }
    let no_duties: &[DutyRevisionView] = &[];
    for (returned, duties, reconcile_required) in [
        (&unchecked, no_duties, true),
        (&checked, duty_unassign_revisions.as_slice(), false),
    ] {
        append_transfers(
            transaction,
            channel_id,
            &attribution,
            agent_id,
            None,
            returned,
            duties,
            role_revision,
            reconcile_required,
            now_text,
            &mut seqs,
        )?;
    }

    let transfer_events = seqs.len();
    if let Some(disposition) = coordinator_disposition.as_deref()
        && let Some(revision) = coordinator_revision.as_ref()
    {
        let (event_id, seq) = if disposition == "transfer" {
            coordination::append_role_change(
                transaction,
                context,
                channel_id,
                Some(agent_id),
                agent_id,
                successor.as_deref().ok_or(AuthError::Internal)?,
                role_old_revision,
                revision.revision,
                now_text,
            )?
        } else {
            coordination::append_role_cleared(
                transaction,
                context,
                channel_id,
                Some(agent_id),
                agent_id,
                role_old_revision,
                revision.revision,
                now_text,
            )?
        };
        seqs.push(seq);
        coordination::acknowledge_stand_down(
            transaction,
            channel_id,
            &event_id,
            agent_id,
            now_text,
        )?;
    }

    // The departing membership is revoked only after the coordinator change has
    // written its stand-down receipt, so the voluntary departure can acknowledge
    // it in the same transaction (docs/coordination.md step 5).
    transaction
        .execute(
            "UPDATE agent_sessions SET ended_at = ?1
             WHERE channel_id = ?2 AND agent_id = ?3
               AND ended_at IS NULL AND revoked_at IS NULL",
            params![now_text, channel_id, agent_id],
        )
        .map_err(|_| AuthError::Internal)?;
    transaction
        .execute(
            "UPDATE channel_agents SET state = 'retired'
             WHERE channel_id = ?1 AND agent_id = ?2",
            params![channel_id, agent_id],
        )
        .map_err(|_| AuthError::Internal)?;
    transaction
        .execute(
            "UPDATE channel_memberships SET state = 'revoked'
             WHERE channel_id = ?1 AND agent_id = ?2",
            params![channel_id, agent_id],
        )
        .map_err(|_| AuthError::Internal)?;
    transaction
        .execute(
            "UPDATE channel_agent_names SET retired_at = ?1
             WHERE channel_id = ?2 AND agent_id = ?3 AND retired_at IS NULL",
            params![now_text, channel_id, agent_id],
        )
        .map_err(|_| AuthError::Internal)?;

    let transfer_seqs = seqs[..transfer_events].to_vec();
    let member_payload = json!({
        "agent_id": agent_id,
        "successor_agent_id": successor,
        "work_count": scope.work.len() as i64,
        "duty_count": scope.duty.len() as i64,
        "coordinator_cleared": coordinator_disposition.as_deref() == Some("vacant"),
        "coordinator_transferred": coordinator_disposition.as_deref() == Some("transfer"),
    })
    .to_string();
    let member_event = append_in_transaction(
        transaction,
        channel_id,
        events::MEMBER_LEFT,
        &member_payload,
        Some(&attribution),
        now_text,
    )
    .map_err(append_error)?;
    seqs.push(member_event.seq);
    let remaining: Vec<String> = {
        let mut statement = transaction
            .prepare(
                "SELECT m.agent_id FROM channel_memberships m
                 JOIN channel_agents a ON a.agent_id = m.agent_id AND a.state = 'active'
                 WHERE m.channel_id = ?1 AND m.state = 'active'
                 ORDER BY m.agent_id",
            )
            .map_err(|_| AuthError::Internal)?;
        statement
            .query_map(params![channel_id], |row| row.get(0))
            .map_err(|_| AuthError::Internal)?
            .collect::<Result<Vec<String>, _>>()
            .map_err(|_| AuthError::Internal)?
    };
    for recipient in remaining {
        transaction
            .execute(
                "INSERT INTO notice_receipts
                 (channel_id, event_id, recipient_agent_id, revision, notice,
                  delivered_at, acknowledged_at, created_at)
                 VALUES (?1, ?2, ?3, 0, ?4, NULL, NULL, ?5)",
                params![
                    channel_id,
                    member_event.event_id,
                    recipient,
                    coordination::NOTICE_CHANGE,
                    now_text
                ],
            )
            .map_err(|_| AuthError::Internal)?;
    }

    let outcome = ApplyOutcome {
        proposal_id: proposal.map(|value| value.proposal.proposal_id.clone()),
        state: "left".to_owned(),
        preview_id: input.preview_id.clone(),
        required_approvals: None,
        preapproved: None,
        approvals: None,
        expires_at: None,
        revisions: Some(TransferRevisions {
            work: work_revisions.into_iter().take(MAX_LISTED_ITEMS).collect(),
            duties: duty_revisions.into_iter().take(MAX_LISTED_ITEMS).collect(),
            coordinator: coordinator_revision,
        }),
        event_id: Some(member_event.event_id.clone()),
        handover_ref: proposal.and_then(|value| value.proposal.handover_ref.clone()),
        replayed: false,
        agent_id: Some(agent_id.to_owned()),
        successor_agent_id: successor.clone(),
        coordinator_disposition: coordinator_disposition.clone(),
        work_count: Some(scope.work.len() as i64),
        duty_count: Some(scope.duty.len() as i64),
    };
    let mut result = json!({
        "proposal_id": outcome.proposal_id,
        "state": outcome.state,
        "preview_id": outcome.preview_id,
        "revisions": outcome.revisions,
        "event_id": outcome.event_id,
        "handover_ref": outcome.handover_ref,
        "agent_id": outcome.agent_id,
        "successor_agent_id": outcome.successor_agent_id,
        "coordinator_disposition": outcome.coordinator_disposition,
        "work_count": scope.work.len() as i64,
        "duty_count": scope.duty.len() as i64,
        "coordinator_cleared": coordinator_disposition.as_deref() == Some("vacant"),
        "coordinator_transferred": coordinator_disposition.as_deref() == Some("transfer"),
    });
    if scope.work.len() + scope.duty.len() > MAX_RECEIPT_ITEMS {
        // A long list does not fit in a receipt. The events of this departure
        // hold it, so the receipt names them and a retry reads it back.
        result["revisions"]["work"] = json!([]);
        result["revisions"]["duties"] = json!([]);
        result["revision_events"] = json!(transfer_seqs);
    }
    write_receipt(
        transaction,
        channel_id,
        &context.account_id,
        Some(agent_id),
        &input.operation_id,
        digest,
        KIND_LEAVE,
        &result,
        now_text,
    )?;
    Ok((outcome, seqs))
}

pub fn preview(
    connection: &mut Connection,
    context: &AuthContext,
    input: &PreviewInput,
    now: SystemTime,
    hints: Option<&StreamHub>,
) -> Result<PreviewOutcome, AuthError> {
    validate_preview_input(input)?;
    if input.action == ACTION_LEAVE {
        return leave_preview(connection, context, input, now);
    }
    let now_text = rfc3339_utc(now);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    require_active_member(&transaction, context)?;
    let channel = resolve_open_channel(&transaction, context, &input.channel_id)?;

    let is_override = input.action == ACTION_OVERRIDE;
    let actor_agent = if is_override {
        if input.session_id.is_some() {
            return Err(AuthError::OperatorForbidden);
        }
        if !caller_is_admin(&transaction, context, &channel.channel_id)? {
            return Err(AuthError::Forbidden);
        }
        caller_channel_agent(&transaction, &channel.channel_id, &context.account_id)?.0
    } else if input.action == ACTION_ACCEPT {
        let session_id = input
            .session_id
            .as_deref()
            .ok_or(AuthError::InvalidPayload)?;
        Some(
            open_session_lenient(&transaction, context, &channel.channel_id, session_id, now)?
                .agent_id,
        )
    } else {
        let session_id = input
            .session_id
            .as_deref()
            .ok_or(AuthError::InvalidPayload)?;
        Some(
            coordination::open_session(
                &transaction,
                context,
                &channel.channel_id,
                session_id,
                now,
            )?
            .agent_id,
        )
    };

    let mut head_seq = None;
    let (
        items,
        target_agent_id,
        include_coordinator,
        handover_ref,
        reconcile_required,
        proposal_id,
        required_approvals,
        preapproved,
    ) = if matches!(
        input.action.as_str(),
        ACTION_ACCEPT | ACTION_DECLINE | ACTION_CANCEL
    ) {
        let proposal_id = input.proposal_id.clone().ok_or(AuthError::InvalidPayload)?;
        let proposal = load_proposal(&transaction, &channel.channel_id, &proposal_id)?;
        if let Some(reason) = terminal_state(&proposal.state) {
            return Err(AuthError::ProposalClosed { reason });
        }
        if proposal_is_expired(&proposal, &now_text) {
            head_seq = Some(mark_expired(
                &transaction,
                context,
                &channel.channel_id,
                actor_agent.as_deref(),
                &proposal,
                &now_text,
            )?);
            transaction.commit().map_err(|_| AuthError::Internal)?;
            publish_if_event(
                hints,
                context,
                &channel.channel_id,
                head_seq,
                channel.generation,
            );
            return Err(AuthError::ProposalClosed { reason: "expired" });
        }
        let caller_agent = actor_agent.as_deref().ok_or(AuthError::NotFound)?;
        let allowed = match input.action.as_str() {
            ACTION_ACCEPT => {
                proposal.target_agent_id == caller_agent
                    || proposal_outgoing(&transaction, &channel.channel_id, &proposal.proposal_id)?
                        .as_deref()
                        == Some(caller_agent)
            }
            ACTION_DECLINE => party_authority(
                &transaction,
                context,
                &channel.channel_id,
                &proposal,
                caller_agent,
            )?,
            _ => {
                proposal.created_by_account_id == context.account_id
                    || caller_is_admin(&transaction, context, &channel.channel_id)?
            }
        };
        if !allowed {
            return Err(AuthError::Forbidden);
        }
        if input.action == ACTION_ACCEPT
            && !target_active(&transaction, &channel.channel_id, &proposal.target_agent_id)?
        {
            return Err(AuthError::SuccessorRevoked);
        }
        let stored = load_proposal_items(&transaction, &channel.channel_id, &proposal.proposal_id)?;
        let mut items = Vec::with_capacity(stored.len());
        for item in stored {
            let current = if input.action == ACTION_ACCEPT {
                reload_item(&transaction, &channel.channel_id, &item)?
            } else {
                item_to_close(&transaction, &channel.channel_id, &item)?
            };
            // Accepting binds to the exact scope and revisions the proposal
            // recorded. Decline and cancel may still close a drifted proposal.
            if input.action == ACTION_ACCEPT && current.revision != item.revision {
                return Err(AuthError::StalePreview {
                    reason: "revision_changed",
                });
            }
            items.push(current);
        }
        let required = required_sides(&proposal.action);
        let approved = approved_sides(&transaction, &channel.channel_id, &proposal.proposal_id)?;
        (
            items,
            Some(proposal.target_agent_id.clone()),
            proposal.include_coordinator,
            proposal.handover_ref.clone(),
            false,
            Some(proposal.proposal_id.clone()),
            required,
            approved,
        )
    } else {
        let items = select_items(&transaction, &channel.channel_id, input)?;
        let target = input
            .target_agent_id
            .clone()
            .ok_or(AuthError::InvalidPayload)?;
        if is_override {
            if Some(target.as_str()) == actor_agent.as_deref() {
                return Err(AuthError::InvalidPayload);
            }
        } else if input.action == ACTION_REQUEST {
            if Some(target.as_str()) != actor_agent.as_deref() {
                return Err(AuthError::InvalidPayload);
            }
        } else if Some(target.as_str()) == actor_agent.as_deref() {
            return Err(AuthError::InvalidPayload);
        }
        if !target_active(&transaction, &channel.channel_id, &target)? {
            return Err(AuthError::SuccessorRevoked);
        }
        if input.action == ACTION_OFFER {
            let actor = actor_agent.as_deref().ok_or(AuthError::NotFound)?;
            if items
                .iter()
                .any(|item| item.holder.as_deref() != Some(actor))
            {
                return Err(AuthError::Forbidden);
            }
        } else if input.action == ACTION_REQUEST {
            let actor = actor_agent.as_deref().ok_or(AuthError::NotFound)?;
            let outgoing = unique_outgoing(&items)?;
            if outgoing.as_deref().is_none() || outgoing.as_deref() == Some(actor) {
                return Err(AuthError::InvalidPayload);
            }
        }
        let required = required_sides(&input.action);
        let preapproved = creation_preapproved(&input.action);
        (
            items,
            Some(target),
            input.include_coordinator,
            input.handover_ref.clone(),
            input.reconcile_required,
            None,
            required,
            preapproved,
        )
    };

    let moves_work_or_duty = items
        .iter()
        .any(|item| item.kind == ITEM_WORK || item.kind == ITEM_DUTY);
    let work_ids: Vec<String> = items
        .iter()
        .filter(|item| item.kind == ITEM_WORK)
        .map(|item| item.id.clone())
        .collect();
    if !matches!(input.action.as_str(), ACTION_DECLINE | ACTION_CANCEL)
        && let Some(target) = target_agent_id.as_deref()
    {
        require_can_answer(
            &transaction,
            &channel.channel_id,
            target,
            work_ids.iter().map(String::as_str),
            handover_ref.as_deref(),
        )?;
    }
    let handover_ok = match handover_ref.as_deref() {
        Some(reference) => {
            is_committed_status(&transaction, &channel.channel_id, reference, &work_ids)?
        }
        None => false,
    };
    if is_override && moves_work_or_duty && handover_ref.is_none() && !reconcile_required {
        return Err(AuthError::HandoverRequired);
    }
    let mut warnings = Vec::new();
    if moves_work_or_duty && !handover_ok {
        warnings.push(WARNING_HANDOVER_MISSING.to_owned());
    }
    let mut requester_agent_ids: Vec<String> = Vec::new();
    for item in &items {
        if let Some(holder) = item.holder.as_deref()
            && !requester_agent_ids.iter().any(|id| id == holder)
        {
            requester_agent_ids.push(holder.to_owned());
        }
    }
    for holder in &requester_agent_ids {
        if !has_open_session(&transaction, &channel.channel_id, holder, now)? {
            warnings.push(WARNING_PREDECESSOR_UNAVAILABLE.to_owned());
            break;
        }
    }

    let preview_id = Uuid::new_v4().to_string();
    let expires_at = rfc3339_utc(
        UNIX_EPOCH + Duration::from_secs(sessions::epoch_seconds(now) as u64 + PREVIEW_SECONDS),
    );
    let required_json =
        serde_json::to_string(&required_approvals).map_err(|_| AuthError::Internal)?;
    transaction
        .execute(
            "INSERT INTO transition_previews
             (channel_id, preview_id, actor_agent_id, actor_account_id, action, body_digest,
              items_json, required_approvals_json, target_agent_id, include_coordinator,
              handover_ref, reconcile_required, proposal_id, created_at, expires_at, consumed_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, NULL)",
            params![
                channel.channel_id,
                preview_id,
                actor_agent,
                context.account_id,
                input.action,
                preview_digest(input),
                items_json(&items),
                required_json,
                target_agent_id,
                i64::from(include_coordinator),
                handover_ref,
                i64::from(reconcile_required),
                proposal_id,
                now_text,
                expires_at
            ],
        )
        .map_err(|_| AuthError::Internal)?;

    let outcome = PreviewOutcome {
        preview_id,
        action: input.action.clone(),
        expires_at,
        channel_id: channel.channel_id.clone(),
        generation: channel.generation,
        actor_agent_id: actor_agent,
        target_agent_id,
        items: items
            .iter()
            .map(|item| PreviewItem {
                kind: item.kind.clone(),
                id: item.id.clone(),
                revision: item.revision,
                current_holder_agent_id: item.holder.clone(),
                agent_name: item.name.clone(),
            })
            .collect(),
        required_approvals,
        preapproved,
        warnings,
        impact: Impact {
            work_count: items.iter().filter(|item| item.kind == ITEM_WORK).count() as i64,
            duty_count: items.iter().filter(|item| item.kind == ITEM_DUTY).count() as i64,
            coordinator: include_coordinator,
            requester_agent_ids,
        },
        agent_id: None,
        will_be_unassigned: None,
        unassigned_count: None,
        coordinator: None,
        proposal_id: None,
    };
    transaction.commit().map_err(|_| AuthError::Internal)?;
    publish_if_event(
        hints,
        context,
        &channel.channel_id,
        head_seq,
        channel.generation,
    );
    Ok(outcome)
}

/// Apply one preview. Offer and request create one pending proposal and consume
/// the preview; accept, decline and cancel are bound to a proposal and do not
/// consume it. Every refusal writes nothing.
pub fn apply(
    connection: &mut Connection,
    context: &AuthContext,
    input: &ApplyInput,
    now: SystemTime,
    hints: Option<&StreamHub>,
) -> Result<ApplyOutcome, AuthError> {
    validate_apply_input(input)?;
    let now_text = rfc3339_utc(now);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    let expected_digest = apply_digest(input);
    // A departure ends the caller's session, so an identical retry after a
    // lost response cannot open it again. Settle it from the account-keyed
    // receipt before the membership and session checks; another organisation
    // still gets the uniform 404 and a changed payload is `operation_conflict`.
    if input.action == ACTION_LEAVE {
        let org: Option<String> = transaction
            .query_row(
                "SELECT org_id FROM channels WHERE channel_id = ?1",
                params![input.channel_id],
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
            APPLIED_KINDS,
        )? {
            let result = whole_result(&transaction, &input.channel_id, &result_json)?;
            let mut outcome: ApplyOutcome =
                serde_json::from_value(result).map_err(|_| AuthError::Internal)?;
            outcome.replayed = true;
            transaction.commit().map_err(|_| AuthError::Internal)?;
            return Ok(outcome);
        }
    }
    require_active_member(&transaction, context)?;
    let channel = resolve_open_channel(&transaction, context, &input.channel_id)?;
    let session_id = input
        .session_id
        .as_deref()
        .ok_or(AuthError::InvalidPayload)?;
    let session = if input.action == ACTION_ACCEPT {
        open_session_lenient(&transaction, context, &channel.channel_id, session_id, now)?
    } else if input.action == ACTION_LEAVE {
        coordination::open_session_strict(
            &transaction,
            context,
            &channel.channel_id,
            session_id,
            now,
        )?
    } else {
        coordination::open_session(&transaction, context, &channel.channel_id, session_id, now)?
    };

    if let Some(result_json) = stored_receipt(
        &transaction,
        &channel.channel_id,
        &context.account_id,
        &input.operation_id,
        &expected_digest,
        APPLIED_KINDS,
    )? {
        let mut outcome: ApplyOutcome =
            serde_json::from_str(&result_json).map_err(|_| AuthError::Internal)?;
        outcome.replayed = true;
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Ok(outcome);
    }

    if input.action == ACTION_LEAVE {
        // A departure naming a proposal that is past its expiry marks it now,
        // exactly as the F-035 accept path does: one `proposal_closed` event
        // and receipts to the parties in this transaction, then the documented
        // `proposal_closed {reason:"expired"}` refusal. An expired pending
        // proposal is marked only by the next mutating route that touches it
        // (docs/coordination.md step 2).
        if let Some(proposal_id) = input.proposal_id.as_deref() {
            let proposal = load_proposal(&transaction, &channel.channel_id, proposal_id)?;
            if terminal_state(&proposal.state).is_none()
                && proposal_is_expired(&proposal, &now_text)
            {
                let head_seq = mark_expired(
                    &transaction,
                    context,
                    &channel.channel_id,
                    Some(&session.agent_id),
                    &proposal,
                    &now_text,
                )?;
                transaction.commit().map_err(|_| AuthError::Internal)?;
                publish_if_event(
                    hints,
                    context,
                    &channel.channel_id,
                    Some(head_seq),
                    channel.generation,
                );
                return Err(AuthError::ProposalClosed { reason: "expired" });
            }
        }
        let (outcome, seqs) = commit_leave(
            &transaction,
            context,
            &channel,
            &session,
            input,
            &expected_digest,
            now,
            &now_text,
        )?;
        transaction.commit().map_err(|_| AuthError::Internal)?;
        for seq in seqs {
            publish_if_event(
                hints,
                context,
                &channel.channel_id,
                Some(seq),
                channel.generation,
            );
        }
        return Ok(outcome);
    }

    let preview = load_preview(&transaction, &channel.channel_id, &input.preview_id)?;
    if preview.actor_account_id != context.account_id
        || preview.actor_agent_id.as_deref() != Some(session.agent_id.as_str())
    {
        return Err(AuthError::Forbidden);
    }
    if preview.action != input.action {
        return Err(AuthError::InvalidPayload);
    }
    if preview.consumed_at.is_some() {
        return Err(AuthError::StalePreview { reason: "consumed" });
    }
    if preview.expires_at.as_str() <= now_text.as_str() {
        return Err(AuthError::StalePreview { reason: "expired" });
    }
    let stored = parse_items(&preview.items_json)?;
    let mut items = Vec::with_capacity(stored.len());
    // An accept binds to the proposal's recorded items, not to the accept
    // preview's display snapshot: the commit re-checks every recorded revision
    // and holder, so a scope that drifted after the accept preview is reported
    // as `stale_revision` with the item IDs (F-036). Offer, request, decline and
    // cancel keep the F-035 preview snapshot rule.
    if matches!(input.action.as_str(), ACTION_DECLINE | ACTION_CANCEL) {
        // The proposal decides here, not what became of its items since.
        for item in &stored {
            items.push(item_to_close(&transaction, &channel.channel_id, item)?);
        }
    } else if input.action != ACTION_ACCEPT {
        for item in &stored {
            let current = reload_item(&transaction, &channel.channel_id, item)?;
            if current.revision != item.revision {
                return Err(AuthError::StalePreview {
                    reason: "revision_changed",
                });
            }
            items.push(current);
        }
    }

    match input.action.as_str() {
        ACTION_OFFER | ACTION_REQUEST => {
            if preview.proposal_id.is_some() {
                return Err(AuthError::StalePreview { reason: "consumed" });
            }
            let target = preview.target_agent_id.clone().ok_or(AuthError::Internal)?;
            if !target_active(&transaction, &channel.channel_id, &target)? {
                return Err(AuthError::SuccessorRevoked);
            }
            if input.action == ACTION_OFFER {
                let actor = session.agent_id.as_str();
                if items
                    .iter()
                    .any(|item| item.holder.as_deref() != Some(actor))
                {
                    return Err(AuthError::StalePreview {
                        reason: "revision_changed",
                    });
                }
            } else {
                unique_outgoing(&items)?
                    .filter(|holder| holder != &session.agent_id)
                    .ok_or(AuthError::StalePreview {
                        reason: "revision_changed",
                    })?;
            }
            require_can_answer(
                &transaction,
                &channel.channel_id,
                &target,
                items
                    .iter()
                    .filter(|item| item.kind == ITEM_WORK)
                    .map(|item| item.id.as_str()),
                preview.handover_ref.as_deref(),
            )?;
            let proposal_id = Uuid::new_v4().to_string();
            let expires_at = rfc3339_utc(
                UNIX_EPOCH
                    + Duration::from_secs(sessions::epoch_seconds(now) as u64 + PROPOSAL_SECONDS),
            );
            transaction
                .execute(
                    "INSERT INTO transfer_proposals
                     (channel_id, proposal_id, action, created_by_agent_id,
                      created_by_account_id, target_agent_id, include_coordinator,
                      handover_ref, reason, state, override_id, created_at, expires_at,
                      resolved_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL, 'pending', NULL, ?9, ?10, NULL)",
                    params![
                        channel.channel_id,
                        proposal_id,
                        input.action,
                        session.agent_id,
                        context.account_id,
                        target,
                        i64::from(preview.include_coordinator),
                        preview.handover_ref,
                        now_text,
                        expires_at
                    ],
                )
                .map_err(|_| AuthError::Internal)?;
            for item in &items {
                transaction
                    .execute(
                        "INSERT INTO proposal_items
                         (channel_id, proposal_id, item_kind, item_id, expected_revision,
                          holder_agent_id)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                        params![
                            channel.channel_id,
                            proposal_id,
                            item.kind,
                            item.id,
                            item.revision,
                            item.holder
                        ],
                    )
                    .map_err(|_| AuthError::Internal)?;
            }
            let side = if input.action == ACTION_OFFER {
                SIDE_OUTGOING
            } else {
                SIDE_INCOMING
            };
            transaction
                .execute(
                    "INSERT INTO proposal_approvals
                     (channel_id, proposal_id, side, agent_id, account_id, kind, approved_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, 'self', ?6)",
                    params![
                        channel.channel_id,
                        proposal_id,
                        side,
                        session.agent_id,
                        context.account_id,
                        now_text
                    ],
                )
                .map_err(|_| AuthError::Internal)?;
            transaction
                .execute(
                    "UPDATE transition_previews SET consumed_at = ?1, proposal_id = ?2
                     WHERE channel_id = ?3 AND preview_id = ?4 AND consumed_at IS NULL",
                    params![now_text, &proposal_id, channel.channel_id, input.preview_id],
                )
                .map_err(|_| AuthError::Internal)?;
            let outcome = ApplyOutcome {
                proposal_id: Some(proposal_id.clone()),
                state: "pending".to_owned(),
                preview_id: input.preview_id.clone(),
                required_approvals: Some(required_sides(&input.action)),
                preapproved: Some(creation_preapproved(&input.action)),
                approvals: None,
                expires_at: Some(expires_at),
                revisions: None,
                event_id: None,
                handover_ref: preview.handover_ref.clone(),
                replayed: false,
                agent_id: None,
                successor_agent_id: None,
                coordinator_disposition: None,
                work_count: None,
                duty_count: None,
            };
            write_receipt(
                &transaction,
                &channel.channel_id,
                &context.account_id,
                Some(&session.agent_id),
                &input.operation_id,
                &expected_digest,
                KIND_PROPOSAL,
                &json!({
                    "proposal_id": outcome.proposal_id,
                    "state": outcome.state,
                    "required_approvals": outcome.required_approvals,
                    "preapproved": outcome.preapproved,
                    "expires_at": outcome.expires_at,
                    "preview_id": outcome.preview_id,
                }),
                &now_text,
            )?;
            transaction.commit().map_err(|_| AuthError::Internal)?;
            Ok(outcome)
        }
        ACTION_ACCEPT => {
            let proposal_id = input.proposal_id.clone().ok_or(AuthError::InvalidPayload)?;
            if preview.proposal_id.as_deref() != Some(proposal_id.as_str()) {
                return Err(AuthError::InvalidPayload);
            }
            let proposal = load_proposal(&transaction, &channel.channel_id, &proposal_id)?;
            if let Some(reason) = terminal_state(&proposal.state) {
                return Err(AuthError::ProposalClosed { reason });
            }
            if proposal_is_expired(&proposal, &now_text) {
                let head_seq = mark_expired(
                    &transaction,
                    context,
                    &channel.channel_id,
                    Some(&session.agent_id),
                    &proposal,
                    &now_text,
                )?;
                transaction.commit().map_err(|_| AuthError::Internal)?;
                publish_if_event(
                    hints,
                    context,
                    &channel.channel_id,
                    Some(head_seq),
                    channel.generation,
                );
                return Err(AuthError::ProposalClosed { reason: "expired" });
            }
            let outgoing =
                proposal_outgoing(&transaction, &channel.channel_id, &proposal.proposal_id)?;
            // A revoked successor is refused for every accepting party, not only
            // when it tries to accept its own side.
            if !target_active(&transaction, &channel.channel_id, &proposal.target_agent_id)? {
                return Err(AuthError::SuccessorRevoked);
            }
            let side = if proposal.target_agent_id == session.agent_id {
                SIDE_INCOMING
            } else if outgoing.as_deref() == Some(session.agent_id.as_str()) {
                if !target_active(&transaction, &channel.channel_id, &session.agent_id)? {
                    return Err(AuthError::Forbidden);
                }
                SIDE_OUTGOING
            } else {
                return Err(AuthError::Forbidden);
            };
            let approved =
                approved_sides(&transaction, &channel.channel_id, &proposal.proposal_id)?;
            if !approved.iter().any(|existing| existing == side) {
                transaction
                    .execute(
                        "INSERT INTO proposal_approvals
                         (channel_id, proposal_id, side, agent_id, account_id, kind, approved_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, 'self', ?6)
                         ON CONFLICT(channel_id, proposal_id, side) DO UPDATE SET
                             agent_id = excluded.agent_id, account_id = excluded.account_id,
                             kind = excluded.kind, approved_at = excluded.approved_at",
                        params![
                            channel.channel_id,
                            proposal.proposal_id,
                            side,
                            session.agent_id,
                            context.account_id,
                            now_text
                        ],
                    )
                    .map_err(|_| AuthError::Internal)?;
            }
            let approved =
                approved_sides(&transaction, &channel.channel_id, &proposal.proposal_id)?;
            let required = required_sides(&proposal.action);
            let complete = required.iter().all(|side| approved.contains(side));
            if complete {
                // F-036: this accept completes both sides, so it commits the
                // whole bundle in the same transaction that records the consent.
                let (outcome, seqs) = commit_transfer(
                    &transaction,
                    context,
                    &channel.channel_id,
                    &proposal,
                    &session,
                    input,
                    &expected_digest,
                    now,
                    &now_text,
                )?;
                transaction.commit().map_err(|_| AuthError::Internal)?;
                for seq in seqs {
                    publish_if_event(
                        hints,
                        context,
                        &channel.channel_id,
                        Some(seq),
                        channel.generation,
                    );
                }
                return Ok(outcome);
            }
            // A non-committing accept still binds to the item revisions the
            // proposal recorded (F-035): a drifted scope writes nothing.
            for item in
                load_proposal_items(&transaction, &channel.channel_id, &proposal.proposal_id)?
            {
                let current = reload_item(&transaction, &channel.channel_id, &item)?;
                if current.revision != item.revision {
                    return Err(AuthError::StalePreview {
                        reason: "revision_changed",
                    });
                }
            }
            let state = if proposal.action == ACTION_OVERRIDE {
                "approved"
            } else {
                "pending"
            };
            transaction
                .execute(
                    "UPDATE transfer_proposals SET state = ?1
                     WHERE channel_id = ?2 AND proposal_id = ?3
                       AND state IN ('pending', 'approved')",
                    params![state, channel.channel_id, proposal.proposal_id],
                )
                .map_err(|_| AuthError::Internal)?;
            let outcome = ApplyOutcome {
                proposal_id: Some(proposal.proposal_id.clone()),
                state: state.to_owned(),
                preview_id: input.preview_id.clone(),
                required_approvals: Some(required),
                preapproved: Some(approved),
                approvals: Some(approvals(
                    &transaction,
                    &channel.channel_id,
                    &proposal.proposal_id,
                )?),
                expires_at: Some(proposal.expires_at.clone()),
                revisions: None,
                event_id: None,
                handover_ref: proposal.handover_ref.clone(),
                replayed: false,
                agent_id: None,
                successor_agent_id: None,
                coordinator_disposition: None,
                work_count: None,
                duty_count: None,
            };
            write_receipt(
                &transaction,
                &channel.channel_id,
                &context.account_id,
                Some(&session.agent_id),
                &input.operation_id,
                &expected_digest,
                KIND_PROPOSAL,
                &json!({
                    "proposal_id": outcome.proposal_id,
                    "state": outcome.state,
                    "required_approvals": outcome.required_approvals,
                    "preapproved": outcome.preapproved,
                    "approvals": outcome.approvals,
                    "expires_at": outcome.expires_at,
                    "preview_id": outcome.preview_id,
                }),
                &now_text,
            )?;
            transaction.commit().map_err(|_| AuthError::Internal)?;
            Ok(outcome)
        }
        ACTION_DECLINE | ACTION_CANCEL => {
            let proposal_id = input.proposal_id.clone().ok_or(AuthError::InvalidPayload)?;
            if preview.proposal_id.as_deref() != Some(proposal_id.as_str()) {
                return Err(AuthError::InvalidPayload);
            }
            let proposal = load_proposal(&transaction, &channel.channel_id, &proposal_id)?;
            if let Some(reason) = terminal_state(&proposal.state) {
                return Err(AuthError::ProposalClosed { reason });
            }
            if proposal_is_expired(&proposal, &now_text) {
                let head_seq = mark_expired(
                    &transaction,
                    context,
                    &channel.channel_id,
                    Some(&session.agent_id),
                    &proposal,
                    &now_text,
                )?;
                transaction.commit().map_err(|_| AuthError::Internal)?;
                publish_if_event(
                    hints,
                    context,
                    &channel.channel_id,
                    Some(head_seq),
                    channel.generation,
                );
                return Err(AuthError::ProposalClosed { reason: "expired" });
            }
            let allowed = if input.action == ACTION_DECLINE {
                party_authority(
                    &transaction,
                    context,
                    &channel.channel_id,
                    &proposal,
                    &session.agent_id,
                )?
            } else {
                proposal.created_by_account_id == context.account_id
                    || proposal.created_by_agent_id.as_deref() == Some(session.agent_id.as_str())
                    || caller_is_admin(&transaction, context, &channel.channel_id)?
            };
            if !allowed {
                return Err(AuthError::Forbidden);
            }
            let state = if input.action == ACTION_DECLINE {
                "declined"
            } else {
                "cancelled"
            };
            transaction
                .execute(
                    "UPDATE transfer_proposals SET state = ?1, resolved_at = ?2
                     WHERE channel_id = ?3 AND proposal_id = ?4
                       AND state IN ('pending', 'approved')",
                    params![state, now_text, channel.channel_id, proposal.proposal_id],
                )
                .map_err(|_| AuthError::Internal)?;
            let outcome = ApplyOutcome {
                proposal_id: Some(proposal.proposal_id.clone()),
                state: state.to_owned(),
                preview_id: input.preview_id.clone(),
                required_approvals: None,
                preapproved: None,
                approvals: None,
                expires_at: None,
                revisions: None,
                event_id: None,
                handover_ref: proposal.handover_ref.clone(),
                replayed: false,
                agent_id: None,
                successor_agent_id: None,
                coordinator_disposition: None,
                work_count: None,
                duty_count: None,
            };
            write_receipt(
                &transaction,
                &channel.channel_id,
                &context.account_id,
                Some(&session.agent_id),
                &input.operation_id,
                &expected_digest,
                KIND_PROPOSAL,
                &json!({
                    "proposal_id": outcome.proposal_id,
                    "state": outcome.state,
                    "preview_id": outcome.preview_id,
                }),
                &now_text,
            )?;
            transaction.commit().map_err(|_| AuthError::Internal)?;
            Ok(outcome)
        }
        _ => Err(AuthError::InvalidPayload),
    }
}

/// Apply an operator override. Admin-only, phrase-confirmed and preview-bound.
/// The route is refused inside an approved agent session; the CLI exposes only
/// the operator command.
pub fn override_proposal(
    connection: &mut Connection,
    context: &AuthContext,
    input: &OverrideInput,
    now: SystemTime,
    hints: Option<&StreamHub>,
) -> Result<OverrideOutcome, AuthError> {
    validate_override_input(input)?;
    let now_text = rfc3339_utc(now);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    require_active_member(&transaction, context)?;
    let channel = resolve_open_channel(&transaction, context, &input.channel_id)?;
    if !caller_is_admin(&transaction, context, &channel.channel_id)? {
        return Err(AuthError::Forbidden);
    }
    let (actor_agent, _) =
        caller_channel_agent(&transaction, &channel.channel_id, &context.account_id)?;

    let expected_digest = override_digest(input);
    if let Some(result_json) = stored_receipt(
        &transaction,
        &channel.channel_id,
        &context.account_id,
        &input.operation_id,
        &expected_digest,
        &[KIND_OVERRIDE],
    )? {
        let mut outcome: OverrideOutcome =
            serde_json::from_str(&result_json).map_err(|_| AuthError::Internal)?;
        outcome.replayed = true;
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Ok(outcome);
    }

    let preview = load_preview(&transaction, &channel.channel_id, &input.preview_id)?;
    if preview.action != ACTION_OVERRIDE {
        return Err(AuthError::InvalidPayload);
    }
    if preview.actor_account_id != context.account_id || preview.actor_agent_id != actor_agent {
        return Err(AuthError::Forbidden);
    }
    if preview.consumed_at.is_some() {
        return Err(AuthError::StalePreview { reason: "consumed" });
    }
    if preview.expires_at.as_str() <= now_text.as_str() {
        return Err(AuthError::StalePreview { reason: "expired" });
    }
    if preview.reconcile_required != input.reconcile_required {
        return Err(AuthError::InvalidPayload);
    }
    let stored = parse_items(&preview.items_json)?;
    let mut items = Vec::with_capacity(stored.len());
    for item in &stored {
        let current = reload_item(&transaction, &channel.channel_id, item)?;
        if current.revision != item.revision {
            return Err(AuthError::StalePreview {
                reason: "revision_changed",
            });
        }
        items.push(current);
    }
    let target = preview.target_agent_id.clone().ok_or(AuthError::Internal)?;
    if !target_active(&transaction, &channel.channel_id, &target)? {
        return Err(AuthError::SuccessorRevoked);
    }
    let moves_work_or_duty = items
        .iter()
        .any(|item| item.kind == ITEM_WORK || item.kind == ITEM_DUTY);
    if moves_work_or_duty && preview.handover_ref.is_none() && !input.reconcile_required {
        return Err(AuthError::HandoverRequired);
    }
    let expected_phrase = format!("OVERRIDE {}", &channel.channel_id[..8]);
    if input.confirm != expected_phrase {
        return Err(AuthError::ConfirmationRequired);
    }

    require_can_answer(
        &transaction,
        &channel.channel_id,
        &target,
        items
            .iter()
            .filter(|item| item.kind == ITEM_WORK)
            .map(|item| item.id.as_str()),
        preview.handover_ref.as_deref(),
    )?;
    let override_id = Uuid::new_v4().to_string();
    let proposal_id = Uuid::new_v4().to_string();
    let expires_at = rfc3339_utc(
        UNIX_EPOCH + Duration::from_secs(sessions::epoch_seconds(now) as u64 + PROPOSAL_SECONDS),
    );
    let scope_json = json!({
        "target_agent_id": target.clone(),
        "work_ids": items
            .iter()
            .filter(|item| item.kind == ITEM_WORK)
            .map(|item| item.id.clone())
            .collect::<Vec<_>>(),
        "duty_ids": items
            .iter()
            .filter(|item| item.kind == ITEM_DUTY)
            .map(|item| item.id.clone())
            .collect::<Vec<_>>(),
        "include_coordinator": preview.include_coordinator,
        "reconcile_required": input.reconcile_required,
    })
    .to_string();
    transaction
        .execute(
            "INSERT INTO override_audit
             (channel_id, override_id, actor_account_id, actor_agent_id, reason, scope_json,
              preview_id, proposal_id, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, ?8)",
            params![
                channel.channel_id,
                override_id,
                context.account_id,
                actor_agent,
                input.reason,
                scope_json,
                input.preview_id,
                now_text
            ],
        )
        .map_err(|_| AuthError::Internal)?;
    transaction
        .execute(
            "INSERT INTO transfer_proposals
             (channel_id, proposal_id, action, created_by_agent_id, created_by_account_id,
              target_agent_id, include_coordinator, handover_ref, reason, state, override_id,
              created_at, expires_at, resolved_at)
             VALUES (?1, ?2, 'override', ?3, ?4, ?5, ?6, ?7, ?8, 'approved', ?9, ?10, ?11, NULL)",
            params![
                channel.channel_id,
                proposal_id,
                actor_agent,
                context.account_id,
                target,
                i64::from(preview.include_coordinator),
                preview.handover_ref,
                input.reason,
                override_id,
                now_text,
                expires_at
            ],
        )
        .map_err(|_| AuthError::Internal)?;
    for item in &items {
        transaction
            .execute(
                "INSERT INTO proposal_items
                 (channel_id, proposal_id, item_kind, item_id, expected_revision,
                  holder_agent_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    channel.channel_id,
                    proposal_id,
                    item.kind,
                    item.id,
                    item.revision,
                    item.holder
                ],
            )
            .map_err(|_| AuthError::Internal)?;
    }
    transaction
        .execute(
            "INSERT INTO proposal_approvals
             (channel_id, proposal_id, side, agent_id, account_id, kind, approved_at)
             VALUES (?1, ?2, 'outgoing', ?3, ?4, 'override', ?5)",
            params![
                channel.channel_id,
                proposal_id,
                actor_agent,
                context.account_id,
                now_text
            ],
        )
        .map_err(|_| AuthError::Internal)?;
    transaction
        .execute(
            "UPDATE override_audit SET proposal_id = ?1
             WHERE channel_id = ?2 AND override_id = ?3",
            params![proposal_id, channel.channel_id, override_id],
        )
        .map_err(|_| AuthError::Internal)?;
    transaction
        .execute(
            "UPDATE transition_previews SET consumed_at = ?1, proposal_id = ?2
             WHERE channel_id = ?3 AND preview_id = ?4 AND consumed_at IS NULL",
            params![now_text, &proposal_id, channel.channel_id, input.preview_id],
        )
        .map_err(|_| AuthError::Internal)?;
    let outcome = OverrideOutcome {
        override_id: override_id.clone(),
        proposal_id: proposal_id.clone(),
        state: "approved".to_owned(),
        required_approvals: vec![SIDE_INCOMING.to_owned()],
        expires_at: expires_at.clone(),
        preview_id: input.preview_id.clone(),
        replayed: false,
    };
    write_receipt(
        &transaction,
        &channel.channel_id,
        &context.account_id,
        actor_agent.as_deref(),
        &input.operation_id,
        &expected_digest,
        KIND_OVERRIDE,
        &json!({
            "override_id": outcome.override_id,
            "proposal_id": outcome.proposal_id,
            "state": outcome.state,
            "required_approvals": outcome.required_approvals,
            "expires_at": outcome.expires_at,
            "preview_id": outcome.preview_id,
        }),
        &now_text,
    )?;
    transaction.commit().map_err(|_| AuthError::Internal)?;
    publish_if_event(
        hints,
        context,
        &channel.channel_id,
        None,
        channel.generation,
    );
    Ok(outcome)
}

/// The bounded read additions for `GET .../coordination`. Returns the pending
/// proposals, active duties, per-work `reconcile_required` and proposal
/// permissions without any reason, handover body or free text.
/// Whether the successor must reconcile before acting on one work item
/// (S6-R8), read in O(1) directly from `work_assignments.reconcile_required`
/// without scanning append-only `work_transferred` event payloads (ARCH51-002).
const RECONCILE_REQUIRED_SQL: &str = "SELECT reconcile_required FROM work_assignments
     WHERE channel_id = ?1 AND work_id = ?2";

pub(crate) fn reconcile_required_for_work(
    connection: &Connection,
    channel_id: &str,
    work_id: &str,
) -> Result<bool, AuthError> {
    let required: Option<i64> = connection
        .query_row(
            RECONCILE_REQUIRED_SQL,
            params![channel_id, work_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    Ok(required == Some(1))
}

/// How long the coordination view lists a proposal after it ran out.
const EXPIRED_SHOWN: std::time::Duration = std::time::Duration::from_secs(86_400);

/// The duties and open proposals of a channel for its coordination view, and how
/// many proposals did not fit.
pub(crate) fn read_state(
    connection: &Connection,
    channel_id: &str,
    caller_agents: &[String],
    now: SystemTime,
) -> Result<(Value, i64), AuthError> {
    let now_text = rfc3339_utc(now);
    let own = json!(caller_agents).to_string();

    let mut duties = Vec::new();
    {
        let mut statement = connection
            .prepare(
                "SELECT duty_id, name, holder_agent_id, revision FROM named_duties
                 WHERE channel_id = ?1 AND state = 'active'
                 -- The caller's own come first.
                 ORDER BY holder_agent_id IS NULL
                              OR holder_agent_id NOT IN (SELECT value FROM json_each(?2)),
                          name_key, duty_id LIMIT 50",
            )
            .map_err(|_| AuthError::Internal)?;
        let rows = statement
            .query_map(params![channel_id, own], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            })
            .map_err(|_| AuthError::Internal)?;
        for row in rows {
            let (duty_id, name, holder, revision) = row.map_err(|_| AuthError::Internal)?;
            duties.push(json!({
                "duty_id": duty_id,
                "name": name,
                "holder_agent_id": holder,
                "revision": revision,
            }));
        }
    }

    let mut proposals = Vec::new();
    let mut can_accept = false;
    let mut total = 0;
    // One that ran out is shown for a day, so that nobody wonders where it went.
    let shown_since = rfc3339_utc(now - EXPIRED_SHOWN);
    {
        let mut statement = connection
            .prepare(
                "SELECT p.proposal_id, p.action, p.target_agent_id, p.include_coordinator,
                        p.state, p.expires_at, p.handover_ref, p.override_id,
                        (SELECT count(*) FROM proposal_items i
                         WHERE i.channel_id = p.channel_id AND i.proposal_id = p.proposal_id),
                        count(*) OVER ()
                 FROM transfer_proposals p
                 WHERE p.channel_id = ?1
                   AND p.state IN ('pending', 'approved', 'expired')
                   AND p.expires_at > ?4
                 -- What waits for the caller, what is the caller's, what is
                 -- still open, and then what ran out.
                 ORDER BY CASE
                     WHEN p.state = 'expired' OR p.expires_at <= ?2 THEN 3
                     WHEN (p.target_agent_id IN (SELECT value FROM json_each(?3))
                           AND NOT EXISTS(
                               SELECT 1 FROM proposal_approvals a
                               WHERE a.channel_id = p.channel_id
                                 AND a.proposal_id = p.proposal_id AND a.side = 'incoming'))
                       OR (EXISTS(
                               SELECT 1 FROM proposal_items i
                               WHERE i.channel_id = p.channel_id
                                 AND i.proposal_id = p.proposal_id
                                 AND i.holder_agent_id IN (SELECT value FROM json_each(?3)))
                           AND NOT EXISTS(
                               SELECT 1 FROM proposal_approvals a
                               WHERE a.channel_id = p.channel_id
                                 AND a.proposal_id = p.proposal_id AND a.side = 'outgoing'))
                         THEN 0
                     WHEN p.target_agent_id IN (SELECT value FROM json_each(?3))
                       OR p.created_by_agent_id IN (SELECT value FROM json_each(?3)) THEN 1
                     ELSE 2 END,
                     p.created_at DESC, p.proposal_id LIMIT 20",
            )
            .map_err(|_| AuthError::Internal)?;
        let rows = statement
            .query_map(params![channel_id, now_text, own, shown_since], |row| {
                total = row.get(9)?;
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)? == 1,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, Option<String>>(7)?,
                    row.get::<_, i64>(8)?,
                ))
            })
            .map_err(|_| AuthError::Internal)?;
        for row in rows {
            let (
                proposal_id,
                action,
                target_agent_id,
                include_coordinator,
                state,
                expires_at,
                handover_ref,
                override_id,
                item_count,
            ) = row.map_err(|_| AuthError::Internal)?;
            let derived = if matches!(state.as_str(), "pending" | "approved")
                && expires_at.as_str() <= now_text.as_str()
            {
                "expired".to_owned()
            } else {
                state.clone()
            };
            let approved = approved_sides(connection, channel_id, &proposal_id)?;
            let required = required_sides(&action);
            let outgoing = proposal_outgoing(connection, channel_id, &proposal_id)?;
            let reconcile_required = match override_id.as_deref() {
                Some(override_id) => {
                    let scope: Option<String> = connection
                        .query_row(
                            "SELECT scope_json FROM override_audit
                             WHERE channel_id = ?1 AND override_id = ?2",
                            params![channel_id, override_id],
                            |row| row.get(0),
                        )
                        .optional()
                        .map_err(|_| AuthError::Internal)?;
                    scope
                        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                        .and_then(|value| value.get("reconcile_required").and_then(Value::as_bool))
                        .unwrap_or(false)
                }
                None => false,
            };
            let live = !matches!(
                derived.as_str(),
                "expired" | "declined" | "cancelled" | "committed" | "superseded"
            );
            // One account may stand on both sides with different agents.
            let answers = [
                (SIDE_INCOMING, Some(&target_agent_id)),
                (SIDE_OUTGOING, outgoing.as_ref()),
            ]
            .into_iter()
            .any(|(side, agent)| {
                agent.is_some_and(|agent| caller_agents.contains(agent))
                    && !approved.iter().any(|existing| existing == side)
            });
            can_accept |= live && answers;
            proposals.push(json!({
                "proposal_id": proposal_id,
                "action": action,
                "target_agent_id": target_agent_id,
                "include_coordinator": include_coordinator,
                "item_count": item_count,
                "state": derived,
                "required_approvals": required,
                "approved": approved,
                "expires_at": expires_at,
                "handover_ref": handover_ref,
                "reconcile_required": reconcile_required,
            }));
        }
    }

    let omitted = total - proposals.len() as i64;
    let state = json!({
        "pending_proposals": proposals,
        "duties": duties,
        "permissions": {
            "can_offer": !caller_agents.is_empty(),
            "can_accept": can_accept,
        },
    });
    Ok((state, omitted))
}

#[cfg(test)]
mod tests {
    use super::preview as make_preview;
    use super::*;
    use crate::server::Clock;
    use crate::server::context::{OrgContext, OrgKind, OrgRole};
    use crate::server::membership::{self, ChannelVisibility, CreateChannelInput, HistoryPolicy};
    use crate::server::sessions::{CreateSessionInput, SessionRecord};
    use crate::server::test_support::{FixedClock, migrated_connection};

    const ISSUER: &str = "https://id.example.test";
    const T0: u64 = 1_000_000;

    struct Fixture {
        admin: AuthContext,
        member: AuthContext,
        third: AuthContext,
        channel_id: String,
        admin_agent: String,
        member_agent: String,
        third_agent: String,
        admin_session: SessionRecord,
        member_session: SessionRecord,
        third_session: SessionRecord,
    }

    fn organisation(connection: &Connection, name: &str) -> String {
        let org_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO organisations (org_id, name, created_at)
                 VALUES (?1, ?2, '2026-01-01T00:00:00Z')",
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
                 VALUES (?1, ?2, ?3, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z',
                         '2026-01-01T00:00:00Z')",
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
            .expect("grant");
    }

    fn org_membership(connection: &Connection, org_id: &str, account_id: &str, role: OrgRole) {
        connection
            .execute(
                "INSERT INTO org_memberships
                 (org_id, account_id, role, kind, state, created_at, updated_at)
                 VALUES (?1, ?2, ?3, 'human', 'active', '2026-01-01T00:00:00Z',
                         '2026-01-01T00:00:00Z')",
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

    fn add_member_agent(
        connection: &Connection,
        channel_id: &str,
        account_id: &str,
        device_id: &str,
        name: &str,
    ) -> String {
        let agent_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO channel_agents (agent_id, channel_id, account_id, state, created_at)
                 VALUES (?1, ?2, ?3, 'active', '2026-01-01T00:00:00Z')",
                params![agent_id, channel_id, account_id],
            )
            .expect("agent");
        connection
            .execute(
                "INSERT INTO channel_agent_names (channel_id, name, agent_id, retired_at)
                 VALUES (?1, ?2, ?3, NULL)",
                params![channel_id, name, agent_id],
            )
            .expect("name");
        connection
            .execute(
                "INSERT INTO channel_memberships
                 (channel_id, agent_id, account_id, device_id, role, visible_from_seq, state,
                  joined_at)
                 VALUES (?1, ?2, ?3, ?4, 'member', 1, 'active', '2026-01-01T00:00:00Z')",
                params![channel_id, agent_id, account_id, device_id],
            )
            .expect("membership");
        agent_id
    }

    fn fixture(connection: &mut Connection) -> Fixture {
        let org_id = organisation(connection, "Synthetic");
        let admin_account = account(connection, "subject-admin", "alex");
        let admin_device = device(connection, &admin_account, "dev-admin");
        grant(connection, &admin_device, &org_id, &admin_account);
        org_membership(connection, &org_id, &admin_account, OrgRole::Admin);
        let member_account = account(connection, "subject-member", "sam");
        let member_device = device(connection, &member_account, "dev-member");
        grant(connection, &member_device, &org_id, &member_account);
        org_membership(connection, &org_id, &member_account, OrgRole::Member);
        let third_account = account(connection, "subject-third", "jules");
        let third_device = device(connection, &third_account, "dev-third");
        grant(connection, &third_device, &org_id, &third_account);
        org_membership(connection, &org_id, &third_account, OrgRole::Member);
        let admin = context(&org_id, &admin_account, &admin_device, OrgRole::Admin);
        let member = context(&org_id, &member_account, &member_device, OrgRole::Member);
        let third = context(&org_id, &third_account, &third_device, OrgRole::Member);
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
        let member_agent = add_member_agent(
            connection,
            &channel_id,
            &member_account,
            &member_device,
            "sam",
        );
        let third_agent = add_member_agent(
            connection,
            &channel_id,
            &third_account,
            &third_device,
            "jules",
        );
        let admin_session = sessions::create_session(
            connection,
            &admin,
            &CreateSessionInput {
                channel_id: channel_id.clone(),
                agent_id: created.agent_id.clone(),
                tool_label: None,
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
        let third_session = sessions::create_session(
            connection,
            &third,
            &CreateSessionInput {
                channel_id: channel_id.clone(),
                agent_id: third_agent.clone(),
                tool_label: None,
            },
            FixedClock::at(T0).now(),
        )
        .expect("third session");
        Fixture {
            admin,
            member,
            third,
            channel_id,
            admin_agent: created.agent_id,
            member_agent,
            third_agent,
            admin_session,
            member_session,
            third_session,
        }
    }

    fn question(connection: &mut Connection, fixture: &Fixture, recipient: Option<&str>) -> String {
        let message_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  recipient_agent_id, kind, requires_response, subject, body, created_at)
                 VALUES (?1, ?2, ?2, NULL, ?3, ?4, 'question', 1, 'q', 'b',
                         '2026-01-01T00:00:00Z')",
                params![
                    fixture.channel_id,
                    message_id,
                    fixture.admin_agent,
                    recipient
                ],
            )
            .expect("message");
        connection
            .execute(
                "INSERT INTO work_assignments
                 (channel_id, work_id, holder_agent_id, revision, created_at, updated_at)
                 VALUES (?1, ?2, ?3, 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![fixture.channel_id, message_id, recipient],
            )
            .expect("work");
        message_id
    }

    fn status_message(connection: &mut Connection, fixture: &Fixture) -> String {
        let message_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  recipient_agent_id, kind, requires_response, subject, body, created_at)
                 VALUES (?1, ?2, ?2, NULL, ?3, NULL, 'status', 0, 's', 'b',
                         '2026-01-01T00:00:00Z')",
                params![fixture.channel_id, message_id, fixture.admin_agent],
            )
            .expect("status message");
        message_id
    }

    fn status_reply(
        connection: &mut Connection,
        fixture: &Fixture,
        thread_root: &str,
        sender: &str,
    ) -> String {
        let message_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  recipient_agent_id, kind, requires_response, subject, body, created_at)
                 VALUES (?1, ?2, ?3, ?3, ?4, NULL, 'status', 0, 'open', 'b',
                         '2026-01-01T00:00:00Z')",
                params![fixture.channel_id, message_id, thread_root, sender],
            )
            .expect("status reply");
        message_id
    }

    fn duty(connection: &mut Connection, fixture: &Fixture, holder: &str) -> String {
        let duty_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO named_duties
                 (channel_id, duty_id, name, name_key, holder_agent_id, revision, state,
                  created_at, updated_at)
                 VALUES (?1, ?2, 'build lead', 'build lead', ?3, 1, 'active',
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![fixture.channel_id, duty_id, holder],
            )
            .expect("duty");
        duty_id
    }

    fn coordinator(connection: &mut Connection, fixture: &Fixture, holder: &str) {
        connection
            .execute(
                "UPDATE channel_coordinators SET holder_agent_id = ?1, revision = 1
                 WHERE channel_id = ?2",
                params![holder, fixture.channel_id],
            )
            .expect("coordinator");
    }

    fn preview_input(
        fixture: &Fixture,
        action: &str,
        target: Option<&str>,
        work: Vec<&str>,
        duties: Vec<&str>,
        coordinator: bool,
        handover: Option<&str>,
    ) -> PreviewInput {
        PreviewInput {
            channel_id: fixture.channel_id.clone(),
            action: action.to_owned(),
            session_id: Some(fixture.member_session.session_id.clone()),
            target_agent_id: target.map(str::to_owned),
            work_ids: work.into_iter().map(str::to_owned).collect(),
            duty_ids: duties.into_iter().map(str::to_owned).collect(),
            include_coordinator: coordinator,
            handover_ref: handover.map(str::to_owned),
            reconcile_required: false,
            proposal_id: None,
        }
    }

    fn apply_input(
        fixture: &Fixture,
        action: &str,
        preview_id: &str,
        proposal_id: Option<&str>,
    ) -> ApplyInput {
        ApplyInput {
            channel_id: fixture.channel_id.clone(),
            operation_id: Uuid::new_v4().to_string(),
            preview_id: preview_id.to_owned(),
            action: action.to_owned(),
            session_id: Some(fixture.member_session.session_id.clone()),
            proposal_id: proposal_id.map(str::to_owned),
            successor_agent_id: None,
            work_ids: Vec::new(),
            duty_ids: Vec::new(),
        }
    }

    #[test]
    fn a_request_previews_the_absent_predecessor_and_creates_a_pending_proposal() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let work_id = question(&mut connection, &fixture, Some(&fixture.admin_agent));
        coordinator(&mut connection, &fixture, &fixture.admin_agent);
        // The predecessor has no open session.
        connection
            .execute(
                "UPDATE agent_sessions SET ended_at = '2026-01-01T00:00:00Z'
                 WHERE agent_id = ?1",
                params![fixture.admin_agent],
            )
            .expect("end admin session");
        let input = preview_input(
            &fixture,
            ACTION_REQUEST,
            Some(&fixture.member_agent),
            vec![&work_id],
            vec![],
            true,
            None,
        );
        let preview = make_preview(
            &mut connection,
            &fixture.member,
            &input,
            FixedClock::at(T0 + 20).now(),
            None,
        )
        .expect("preview");
        assert_eq!(preview.items.len(), 2);
        assert_eq!(preview.items[0].revision, 1);
        assert_eq!(preview.items[1].revision, 1);
        assert!(
            preview
                .warnings
                .iter()
                .any(|warning| warning == WARNING_PREDECESSOR_UNAVAILABLE)
        );
        assert!(
            preview
                .warnings
                .iter()
                .any(|warning| warning == WARNING_HANDOVER_MISSING)
        );
        assert_eq!(
            preview.required_approvals,
            vec![SIDE_OUTGOING.to_owned(), SIDE_INCOMING.to_owned()]
        );
        assert_eq!(preview.preapproved, vec![SIDE_INCOMING.to_owned()]);

        let applied = apply(
            &mut connection,
            &fixture.member,
            &apply_input(&fixture, ACTION_REQUEST, &preview.preview_id, None),
            FixedClock::at(T0 + 30).now(),
            None,
        )
        .expect("proposal");
        assert_eq!(applied.state, "pending");
        let (state, target): (String, String) = connection
            .query_row(
                "SELECT state, target_agent_id FROM transfer_proposals
                 WHERE channel_id = ?1 AND proposal_id = ?2",
                params![fixture.channel_id, applied.proposal_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("proposal row");
        assert_eq!(state, "pending");
        assert_eq!(target, fixture.member_agent);
        // Ownership and revisions are untouched and no transfer event exists.
        let (holder, revision): (Option<String>, i64) = connection
            .query_row(
                "SELECT holder_agent_id, revision FROM work_assignments
                 WHERE channel_id = ?1 AND work_id = ?2",
                params![fixture.channel_id, work_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("work");
        assert_eq!(holder.as_deref(), Some(fixture.admin_agent.as_str()));
        assert_eq!(revision, 1);
        let (coordinator_holder, coordinator_revision): (Option<String>, i64) = connection
            .query_row(
                "SELECT holder_agent_id, revision FROM channel_coordinators
                 WHERE channel_id = ?1",
                params![fixture.channel_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("coordinator");
        assert_eq!(
            coordinator_holder.as_deref(),
            Some(fixture.admin_agent.as_str())
        );
        assert_eq!(coordinator_revision, 1);
        let transferred: i64 = connection
            .query_row(
                "SELECT count(*) FROM events
                 WHERE channel_id = ?1 AND kind = 'work_transferred'",
                params![fixture.channel_id],
                |row| row.get(0),
            )
            .expect("events");
        assert_eq!(transferred, 0);
    }

    #[test]
    fn a_stale_preview_is_refused_and_writes_nothing() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let work_id = question(&mut connection, &fixture, Some(&fixture.admin_agent));
        let input = preview_input(
            &fixture,
            ACTION_REQUEST,
            Some(&fixture.member_agent),
            vec![&work_id],
            vec![],
            false,
            None,
        );
        let preview = make_preview(
            &mut connection,
            &fixture.member,
            &input,
            FixedClock::at(T0 + 20).now(),
            None,
        )
        .expect("preview");
        connection
            .execute(
                "UPDATE work_assignments SET revision = 2
                 WHERE channel_id = ?1 AND work_id = ?2",
                params![fixture.channel_id, work_id],
            )
            .expect("advance revision");
        let error = apply(
            &mut connection,
            &fixture.member,
            &apply_input(&fixture, ACTION_REQUEST, &preview.preview_id, None),
            FixedClock::at(T0 + 30).now(),
            None,
        )
        .expect_err("stale");
        assert_eq!(
            error,
            AuthError::StalePreview {
                reason: "revision_changed"
            }
        );
        let proposals: i64 = connection
            .query_row(
                "SELECT count(*) FROM transfer_proposals WHERE channel_id = ?1",
                params![fixture.channel_id],
                |row| row.get(0),
            )
            .expect("count");
        assert_eq!(proposals, 0);
    }

    /// As if the session had sent its heartbeats all along.
    fn heard_until(connection: &Connection, session_id: &str, now: SystemTime) {
        connection
            .execute(
                "UPDATE agent_sessions SET last_seen = ?1 WHERE session_id = ?2",
                params![rfc3339_utc(now), session_id],
            )
            .expect("heartbeats");
    }

    #[test]
    fn an_expired_preview_is_refused_without_a_write() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let work_id = question(&mut connection, &fixture, Some(&fixture.admin_agent));
        let input = preview_input(
            &fixture,
            ACTION_REQUEST,
            Some(&fixture.member_agent),
            vec![&work_id],
            vec![],
            false,
            None,
        );
        let preview = make_preview(
            &mut connection,
            &fixture.member,
            &input,
            FixedClock::at(T0 + 20).now(),
            None,
        )
        .expect("preview");
        let later = FixedClock::at(T0 + 20 + PREVIEW_SECONDS + 1).now();
        let session = &fixture.member_session.session_id;
        heard_until(&connection, session, later);
        let error = apply(
            &mut connection,
            &fixture.member,
            &apply_input(&fixture, ACTION_REQUEST, &preview.preview_id, None),
            later,
            None,
        )
        .expect_err("expired");
        assert_eq!(error, AuthError::StalePreview { reason: "expired" });
        let proposals: i64 = connection
            .query_row(
                "SELECT count(*) FROM transfer_proposals WHERE channel_id = ?1",
                params![fixture.channel_id],
                |row| row.get(0),
            )
            .expect("count");
        assert_eq!(proposals, 0);
    }

    #[test]
    fn a_second_apply_of_one_preview_is_consumed() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let work_id = question(&mut connection, &fixture, Some(&fixture.admin_agent));
        let input = preview_input(
            &fixture,
            ACTION_OFFER,
            Some(&fixture.third_agent),
            vec![&work_id],
            vec![],
            false,
            None,
        );
        // The member does not hold the work, so the offer is forbidden.
        assert_eq!(
            make_preview(
                &mut connection,
                &fixture.member,
                &input,
                FixedClock::at(T0 + 20).now(),
                None,
            )
            .expect_err("offer requires holding"),
            AuthError::Forbidden
        );
        let mut offer = input;
        offer.session_id = Some(fixture.admin_session.session_id.clone());
        let preview = make_preview(
            &mut connection,
            &fixture.admin,
            &offer,
            FixedClock::at(T0 + 21).now(),
            None,
        )
        .expect("offer preview");
        let first = apply(
            &mut connection,
            &fixture.admin,
            &ApplyInput {
                session_id: Some(fixture.admin_session.session_id.clone()),
                ..apply_input(&fixture, ACTION_OFFER, &preview.preview_id, None)
            },
            FixedClock::at(T0 + 30).now(),
            None,
        )
        .expect("first");
        assert_eq!(first.state, "pending");
        let linked: Option<String> = connection
            .query_row(
                "SELECT proposal_id FROM transition_previews
                 WHERE channel_id = ?1 AND preview_id = ?2",
                params![fixture.channel_id, preview.preview_id],
                |row| row.get(0),
            )
            .expect("preview link");
        assert_eq!(linked.as_deref(), first.proposal_id.as_deref());
        let second = apply(
            &mut connection,
            &fixture.admin,
            &ApplyInput {
                session_id: Some(fixture.admin_session.session_id.clone()),
                ..apply_input(&fixture, ACTION_OFFER, &preview.preview_id, None)
            },
            FixedClock::at(T0 + 31).now(),
            None,
        )
        .expect_err("consumed");
        assert_eq!(second, AuthError::StalePreview { reason: "consumed" });
        let proposals: i64 = connection
            .query_row(
                "SELECT count(*) FROM transfer_proposals WHERE channel_id = ?1",
                params![fixture.channel_id],
                |row| row.get(0),
            )
            .expect("count");
        assert_eq!(proposals, 1);
    }

    #[test]
    fn accept_is_side_specific_and_the_second_accept_commits() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let work_id = question(&mut connection, &fixture, Some(&fixture.admin_agent));
        let handover = status_message(&mut connection, &fixture);
        let input = preview_input(
            &fixture,
            ACTION_REQUEST,
            Some(&fixture.member_agent),
            vec![&work_id],
            vec![],
            false,
            Some(&handover),
        );
        let preview = make_preview(
            &mut connection,
            &fixture.member,
            &input,
            FixedClock::at(T0 + 20).now(),
            None,
        )
        .expect("preview");
        let applied = apply(
            &mut connection,
            &fixture.member,
            &apply_input(&fixture, ACTION_REQUEST, &preview.preview_id, None),
            FixedClock::at(T0 + 30).now(),
            None,
        )
        .expect("proposal");
        let proposal_id = applied.proposal_id.clone();

        // A third agent is not a party and cannot accept.
        let accept_input = PreviewInput {
            channel_id: fixture.channel_id.clone(),
            action: ACTION_ACCEPT.to_owned(),
            session_id: Some(fixture.third_session.session_id.clone()),
            target_agent_id: None,
            work_ids: vec![],
            duty_ids: vec![],
            include_coordinator: false,
            handover_ref: None,
            reconcile_required: false,
            proposal_id: proposal_id.clone(),
        };
        assert_eq!(
            make_preview(
                &mut connection,
                &fixture.third,
                &accept_input,
                FixedClock::at(T0 + 40).now(),
                None,
            )
            .expect_err("not a party"),
            AuthError::Forbidden
        );

        // The outgoing holder accepts; the state becomes approved.
        let holder_accept = PreviewInput {
            session_id: Some(fixture.admin_session.session_id.clone()),
            ..accept_input.clone()
        };
        let holder_preview = make_preview(
            &mut connection,
            &fixture.admin,
            &holder_accept,
            FixedClock::at(T0 + 40).now(),
            None,
        )
        .expect("holder accept preview");
        let accepted = apply(
            &mut connection,
            &fixture.admin,
            &ApplyInput {
                session_id: Some(fixture.admin_session.session_id.clone()),
                ..apply_input(
                    &fixture,
                    ACTION_ACCEPT,
                    &holder_preview.preview_id,
                    proposal_id.as_deref(),
                )
            },
            FixedClock::at(T0 + 41).now(),
            None,
        )
        .expect("accept");
        assert_eq!(accepted.state, "committed");
        let revisions = accepted.revisions.expect("revisions");
        assert_eq!(revisions.work.len(), 1);
        assert_eq!(revisions.work[0].work_id, work_id);
        assert_eq!(revisions.work[0].revision, 2);
        assert!(revisions.coordinator.is_none());
        assert_eq!(accepted.handover_ref.as_deref(), Some(handover.as_str()));
        assert!(accepted.event_id.is_some());
        // Ownership moved in the same transaction as the consent.
        let holder: Option<String> = connection
            .query_row(
                "SELECT holder_agent_id FROM work_assignments
                 WHERE channel_id = ?1 AND work_id = ?2",
                params![fixture.channel_id, work_id],
                |row| row.get(0),
            )
            .expect("holder");
        assert_eq!(holder.as_deref(), Some(fixture.member_agent.as_str()));
    }

    #[test]
    fn an_accept_is_refused_when_a_bound_work_revision_changed() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let work_id = question(&mut connection, &fixture, Some(&fixture.admin_agent));
        let request = preview_input(
            &fixture,
            ACTION_REQUEST,
            Some(&fixture.member_agent),
            vec![&work_id],
            vec![],
            false,
            None,
        );
        let preview = make_preview(
            &mut connection,
            &fixture.member,
            &request,
            FixedClock::at(T0 + 20).now(),
            None,
        )
        .expect("preview");
        let applied = apply(
            &mut connection,
            &fixture.member,
            &apply_input(&fixture, ACTION_REQUEST, &preview.preview_id, None),
            FixedClock::at(T0 + 30).now(),
            None,
        )
        .expect("proposal");
        let accept_input = PreviewInput {
            channel_id: fixture.channel_id.clone(),
            action: ACTION_ACCEPT.to_owned(),
            session_id: Some(fixture.member_session.session_id.clone()),
            target_agent_id: None,
            work_ids: vec![],
            duty_ids: vec![],
            include_coordinator: false,
            handover_ref: None,
            reconcile_required: false,
            proposal_id: applied.proposal_id.clone(),
        };
        let accept_preview = make_preview(
            &mut connection,
            &fixture.member,
            &accept_input,
            FixedClock::at(T0 + 35).now(),
            None,
        )
        .expect("accept preview");
        // Another commit advances the work revision after the proposal was
        // created, so the proposal's expected revision no longer matches.
        connection
            .execute(
                "UPDATE work_assignments SET revision = 2
                 WHERE channel_id = ?1 AND work_id = ?2",
                params![fixture.channel_id, work_id],
            )
            .expect("advance revision");
        assert_eq!(
            apply(
                &mut connection,
                &fixture.member,
                &apply_input(
                    &fixture,
                    ACTION_ACCEPT,
                    &accept_preview.preview_id,
                    applied.proposal_id.as_deref(),
                ),
                FixedClock::at(T0 + 36).now(),
                None,
            )
            .expect_err("the proposal's bound revision drifted"),
            AuthError::StalePreview {
                reason: "revision_changed"
            }
        );
        // A fresh accept preview compares the proposal's expected revision, not
        // the current holder's snapshot.
        assert_eq!(
            make_preview(
                &mut connection,
                &fixture.member,
                &accept_input,
                FixedClock::at(T0 + 37).now(),
                None,
            )
            .expect_err("stale accept preview"),
            AuthError::StalePreview {
                reason: "revision_changed"
            }
        );
        let (state, approvals): (String, i64) = connection
            .query_row(
                "SELECT p.state,
                        (SELECT count(*) FROM proposal_approvals a
                         WHERE a.channel_id = p.channel_id
                           AND a.proposal_id = p.proposal_id)
                 FROM transfer_proposals p
                 WHERE p.channel_id = ?1 AND p.proposal_id = ?2",
                params![fixture.channel_id, applied.proposal_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("proposal");
        assert_eq!(state, "pending");
        assert_eq!(approvals, 1);
    }

    #[test]
    fn an_accept_is_refused_when_the_role_revision_changed() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        coordinator(&mut connection, &fixture, &fixture.admin_agent);
        let request = preview_input(
            &fixture,
            ACTION_REQUEST,
            Some(&fixture.member_agent),
            vec![],
            vec![],
            true,
            None,
        );
        let preview = make_preview(
            &mut connection,
            &fixture.member,
            &request,
            FixedClock::at(T0 + 20).now(),
            None,
        )
        .expect("coordinator request preview");
        let applied = apply(
            &mut connection,
            &fixture.member,
            &apply_input(&fixture, ACTION_REQUEST, &preview.preview_id, None),
            FixedClock::at(T0 + 30).now(),
            None,
        )
        .expect("proposal");
        // A committed role change moves the coordinator to a third agent at
        // revision 2.
        connection
            .execute(
                "UPDATE channel_coordinators
                 SET holder_agent_id = ?1, revision = 2
                 WHERE channel_id = ?2",
                params![fixture.third_agent, fixture.channel_id],
            )
            .expect("advance role revision");
        let member_accept = PreviewInput {
            channel_id: fixture.channel_id.clone(),
            action: ACTION_ACCEPT.to_owned(),
            session_id: Some(fixture.member_session.session_id.clone()),
            target_agent_id: None,
            work_ids: vec![],
            duty_ids: vec![],
            include_coordinator: false,
            handover_ref: None,
            reconcile_required: false,
            proposal_id: applied.proposal_id.clone(),
        };
        assert_eq!(
            make_preview(
                &mut connection,
                &fixture.member,
                &member_accept,
                FixedClock::at(T0 + 32).now(),
                None,
            )
            .expect_err("the role revision drifted"),
            AuthError::StalePreview {
                reason: "revision_changed"
            }
        );
        // The new holder became outgoing only after the proposal was created, so
        // it is not a party and cannot approve the outgoing side.
        let third_accept = PreviewInput {
            session_id: Some(fixture.third_session.session_id.clone()),
            ..member_accept
        };
        assert_eq!(
            make_preview(
                &mut connection,
                &fixture.third,
                &third_accept,
                FixedClock::at(T0 + 33).now(),
                None,
            )
            .expect_err("new holder is not the recorded outgoing side"),
            AuthError::Forbidden
        );
        let (state, approvals): (String, i64) = connection
            .query_row(
                "SELECT p.state,
                        (SELECT count(*) FROM proposal_approvals a
                         WHERE a.channel_id = p.channel_id
                           AND a.proposal_id = p.proposal_id)
                 FROM transfer_proposals p
                 WHERE p.channel_id = ?1 AND p.proposal_id = ?2",
                params![fixture.channel_id, applied.proposal_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("proposal");
        assert_eq!(state, "pending");
        assert_eq!(approvals, 1);
    }

    #[test]
    fn a_holder_that_changed_after_creation_cannot_approve_the_outgoing_side() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let work_id = question(&mut connection, &fixture, Some(&fixture.admin_agent));
        let request = preview_input(
            &fixture,
            ACTION_REQUEST,
            Some(&fixture.member_agent),
            vec![&work_id],
            vec![],
            false,
            None,
        );
        let preview = make_preview(
            &mut connection,
            &fixture.member,
            &request,
            FixedClock::at(T0 + 20).now(),
            None,
        )
        .expect("preview");
        let applied = apply(
            &mut connection,
            &fixture.member,
            &apply_input(&fixture, ACTION_REQUEST, &preview.preview_id, None),
            FixedClock::at(T0 + 30).now(),
            None,
        )
        .expect("proposal");
        // The work row now names a different holder without a revision change
        // (a direct fixture edit). The proposal keeps the holder recorded at
        // creation, so the new holder is not a party.
        connection
            .execute(
                "UPDATE work_assignments SET holder_agent_id = ?1
                 WHERE channel_id = ?2 AND work_id = ?3",
                params![fixture.third_agent, fixture.channel_id, work_id],
            )
            .expect("change holder");
        let third_accept = PreviewInput {
            channel_id: fixture.channel_id.clone(),
            action: ACTION_ACCEPT.to_owned(),
            session_id: Some(fixture.third_session.session_id.clone()),
            target_agent_id: None,
            work_ids: vec![],
            duty_ids: vec![],
            include_coordinator: false,
            handover_ref: None,
            reconcile_required: false,
            proposal_id: applied.proposal_id.clone(),
        };
        assert_eq!(
            make_preview(
                &mut connection,
                &fixture.third,
                &third_accept,
                FixedClock::at(T0 + 35).now(),
                None,
            )
            .expect_err("a new holder is not the recorded outgoing side"),
            AuthError::Forbidden
        );
        // The holder recorded at creation can still accept.
        let admin_accept = PreviewInput {
            session_id: Some(fixture.admin_session.session_id.clone()),
            ..third_accept
        };
        let admin_preview = make_preview(
            &mut connection,
            &fixture.admin,
            &admin_accept,
            FixedClock::at(T0 + 36).now(),
            None,
        )
        .expect("recorded outgoing accept preview");
        let accepted = apply(
            &mut connection,
            &fixture.admin,
            &ApplyInput {
                session_id: Some(fixture.admin_session.session_id.clone()),
                ..apply_input(
                    &fixture,
                    ACTION_ACCEPT,
                    &admin_preview.preview_id,
                    applied.proposal_id.as_deref(),
                )
            },
            FixedClock::at(T0 + 37).now(),
            None,
        );
        // The recorded outgoing holder may approve its side, but the commit
        // re-checks the holder as well as the revision: a holder changed behind
        // the proposal refuses the whole bundle (F-036).
        assert_eq!(
            accepted.expect_err("stale holder"),
            AuthError::StaleRevisionItems {
                items: vec![work_id.clone()],
            }
        );
        let holder: Option<String> = connection
            .query_row(
                "SELECT holder_agent_id FROM work_assignments
                 WHERE channel_id = ?1 AND work_id = ?2",
                params![fixture.channel_id, work_id],
                |row| row.get(0),
            )
            .expect("holder");
        assert_eq!(holder.as_deref(), Some(fixture.third_agent.as_str()));
    }

    #[test]
    fn a_revoked_successor_is_refused_on_accept() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let work_id = question(&mut connection, &fixture, Some(&fixture.admin_agent));
        let input = preview_input(
            &fixture,
            ACTION_REQUEST,
            Some(&fixture.member_agent),
            vec![&work_id],
            vec![],
            false,
            None,
        );
        let preview = make_preview(
            &mut connection,
            &fixture.member,
            &input,
            FixedClock::at(T0 + 20).now(),
            None,
        )
        .expect("preview");
        let applied = apply(
            &mut connection,
            &fixture.member,
            &apply_input(&fixture, ACTION_REQUEST, &preview.preview_id, None),
            FixedClock::at(T0 + 30).now(),
            None,
        )
        .expect("proposal");
        // An outgoing accept preview is created before the successor is revoked,
        // so the apply itself must refuse the revoked successor.
        let outgoing_accept = PreviewInput {
            channel_id: fixture.channel_id.clone(),
            action: ACTION_ACCEPT.to_owned(),
            session_id: Some(fixture.admin_session.session_id.clone()),
            target_agent_id: None,
            work_ids: vec![],
            duty_ids: vec![],
            include_coordinator: false,
            handover_ref: None,
            reconcile_required: false,
            proposal_id: applied.proposal_id.clone(),
        };
        let outgoing_preview = make_preview(
            &mut connection,
            &fixture.admin,
            &outgoing_accept,
            FixedClock::at(T0 + 35).now(),
            None,
        )
        .expect("outgoing accept preview");
        // Revoke the successor's channel membership before its accept.
        connection
            .execute(
                "UPDATE channel_memberships SET state = 'revoked'
                 WHERE channel_id = ?1 AND agent_id = ?2",
                params![fixture.channel_id, fixture.member_agent],
            )
            .expect("revoke");
        assert_eq!(
            apply(
                &mut connection,
                &fixture.admin,
                &ApplyInput {
                    session_id: Some(fixture.admin_session.session_id.clone()),
                    ..apply_input(
                        &fixture,
                        ACTION_ACCEPT,
                        &outgoing_preview.preview_id,
                        applied.proposal_id.as_deref(),
                    )
                },
                FixedClock::at(T0 + 41).now(),
                None,
            )
            .expect_err("outgoing accept must refuse a revoked successor"),
            AuthError::SuccessorRevoked
        );
        let accept_input = PreviewInput {
            channel_id: fixture.channel_id.clone(),
            action: ACTION_ACCEPT.to_owned(),
            session_id: Some(fixture.member_session.session_id.clone()),
            target_agent_id: None,
            work_ids: vec![],
            duty_ids: vec![],
            include_coordinator: false,
            handover_ref: None,
            reconcile_required: false,
            proposal_id: applied.proposal_id.clone(),
        };
        assert_eq!(
            make_preview(
                &mut connection,
                &fixture.member,
                &accept_input,
                FixedClock::at(T0 + 40).now(),
                None,
            )
            .expect_err("revoked successor"),
            AuthError::SuccessorRevoked
        );
    }

    /// Whoever has to answer finds the proposal, however many came after it.
    #[test]
    fn a_proposal_that_waits_for_the_caller_is_listed_first() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let add = |target: &str, state: &str, created: u64, expires: u64| {
            let id = Uuid::new_v4().to_string();
            connection
                .execute(
                    "INSERT INTO transfer_proposals
                     (channel_id, proposal_id, action, created_by_agent_id,
                      created_by_account_id, target_agent_id, include_coordinator, state,
                      created_at, expires_at)
                     VALUES (?1, ?2, 'offer', ?3, ?4, ?5, 1, ?6, ?7, ?8)",
                    params![
                        fixture.channel_id,
                        id,
                        fixture.admin_agent,
                        fixture.admin.account_id,
                        target,
                        state,
                        rfc3339_utc(FixedClock::at(created).now()),
                        rfc3339_utc(FixedClock::at(expires).now()),
                    ],
                )
                .expect("proposal");
            id
        };
        let day = 86_400;
        let now = T0 + 10 * day;
        let waiting = add(&fixture.member_agent, "pending", now - 50, now + 100);
        for index in 0..25 {
            add(&fixture.admin_agent, "pending", now - 40 + index, now + 100);
            add(&fixture.member_agent, "expired", T0 + index, T0 + day);
        }
        add(&fixture.member_agent, "expired", now - 60, now - 10);
        let read = |agents: &[String]| {
            read_state(
                &connection,
                &fixture.channel_id,
                agents,
                FixedClock::at(now).now(),
            )
            .expect("read")
        };
        let (view, omitted) = read(std::slice::from_ref(&fixture.member_agent));
        assert_eq!(view["pending_proposals"][0]["proposal_id"], waiting);
        assert_eq!(view["permissions"]["can_accept"], true);
        assert_eq!(view["pending_proposals"].as_array().map(Vec::len), Some(20));
        // 26 are open, one ran out today, and the old ones are history.
        assert_eq!(omitted, 7);

        for index in 0..60 {
            connection
                .execute(
                    "INSERT INTO named_duties
                     (channel_id, duty_id, name, name_key, holder_agent_id, revision, state,
                      created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?3, ?4, 1, 'active',
                             '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                    params![
                        fixture.channel_id,
                        Uuid::new_v4().to_string(),
                        format!("duty-{index:02}"),
                        (index == 59).then_some(&fixture.member_agent),
                    ],
                )
                .expect("duty");
        }
        let (view, _) = read(std::slice::from_ref(&fixture.member_agent));
        assert_eq!(view["duties"][0]["name"], "duty-59");
    }

    #[test]
    fn an_expired_proposal_reads_expired_without_a_write_and_is_marked_on_touch() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let work_id = question(&mut connection, &fixture, Some(&fixture.admin_agent));
        let input = preview_input(
            &fixture,
            ACTION_REQUEST,
            Some(&fixture.member_agent),
            vec![&work_id],
            vec![],
            false,
            None,
        );
        let preview = make_preview(
            &mut connection,
            &fixture.member,
            &input,
            FixedClock::at(T0 + 20).now(),
            None,
        )
        .expect("preview");
        let applied = apply(
            &mut connection,
            &fixture.member,
            &apply_input(&fixture, ACTION_REQUEST, &preview.preview_id, None),
            FixedClock::at(T0 + 30).now(),
            None,
        )
        .expect("proposal");
        let later = FixedClock::at(T0 + 30 + PROPOSAL_SECONDS + 1);
        let view = coordination::coordination_view(
            &connection,
            &fixture.member,
            &fixture.channel_id,
            later.now(),
        )
        .expect("view");
        let listed = view["pending_proposals"]
            .as_array()
            .expect("proposals")
            .iter()
            .find(|proposal| proposal["proposal_id"].as_str() == applied.proposal_id.as_deref())
            .expect("listed");
        assert_eq!(listed["state"].as_str(), Some("expired"));
        let stored: String = connection
            .query_row(
                "SELECT state FROM transfer_proposals
                 WHERE channel_id = ?1 AND proposal_id = ?2",
                params![fixture.channel_id, applied.proposal_id],
                |row| row.get(0),
            )
            .expect("state");
        assert_eq!(stored, "pending", "a read never writes");
        let session = &fixture.member_session.session_id;
        heard_until(&connection, session, later.now());
        let events_before: i64 = connection
            .query_row(
                "SELECT count(*) FROM events WHERE channel_id = ?1",
                params![fixture.channel_id],
                |row| row.get(0),
            )
            .expect("events");
        let accept_input = PreviewInput {
            channel_id: fixture.channel_id.clone(),
            action: ACTION_ACCEPT.to_owned(),
            session_id: Some(fixture.member_session.session_id.clone()),
            target_agent_id: None,
            work_ids: vec![],
            duty_ids: vec![],
            include_coordinator: false,
            handover_ref: None,
            reconcile_required: false,
            proposal_id: applied.proposal_id.clone(),
        };
        assert_eq!(
            make_preview(
                &mut connection,
                &fixture.member,
                &accept_input,
                later.now(),
                None,
            )
            .expect_err("closed"),
            AuthError::ProposalClosed { reason: "expired" }
        );
        let stored: String = connection
            .query_row(
                "SELECT state FROM transfer_proposals
                 WHERE channel_id = ?1 AND proposal_id = ?2",
                params![fixture.channel_id, applied.proposal_id],
                |row| row.get(0),
            )
            .expect("state");
        assert_eq!(stored, "expired");
        let events_after: i64 = connection
            .query_row(
                "SELECT count(*) FROM events WHERE channel_id = ?1",
                params![fixture.channel_id],
                |row| row.get(0),
            )
            .expect("events");
        assert_eq!(events_after, events_before + 1);
        let closed: i64 = connection
            .query_row(
                "SELECT count(*) FROM events
                 WHERE channel_id = ?1 AND kind = 'proposal_closed'",
                params![fixture.channel_id],
                |row| row.get(0),
            )
            .expect("closed events");
        assert_eq!(closed, 1);
        let receipts: i64 = connection
            .query_row(
                "SELECT count(*) FROM notice_receipts WHERE channel_id = ?1",
                params![fixture.channel_id],
                |row| row.get(0),
            )
            .expect("receipts");
        assert_eq!(receipts, 2, "one receipt for each party");
    }

    #[test]
    fn decline_and_cancel_preserve_ownership_and_respect_authority() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let work_id = question(&mut connection, &fixture, Some(&fixture.admin_agent));
        let input = preview_input(
            &fixture,
            ACTION_REQUEST,
            Some(&fixture.member_agent),
            vec![&work_id],
            vec![],
            false,
            None,
        );
        let preview = make_preview(
            &mut connection,
            &fixture.member,
            &input,
            FixedClock::at(T0 + 20).now(),
            None,
        )
        .expect("preview");
        let applied = apply(
            &mut connection,
            &fixture.member,
            &apply_input(&fixture, ACTION_REQUEST, &preview.preview_id, None),
            FixedClock::at(T0 + 30).now(),
            None,
        )
        .expect("proposal");
        let decline_input = PreviewInput {
            channel_id: fixture.channel_id.clone(),
            action: ACTION_DECLINE.to_owned(),
            session_id: Some(fixture.third_session.session_id.clone()),
            target_agent_id: None,
            work_ids: vec![],
            duty_ids: vec![],
            include_coordinator: false,
            handover_ref: None,
            reconcile_required: false,
            proposal_id: applied.proposal_id.clone(),
        };
        assert_eq!(
            make_preview(
                &mut connection,
                &fixture.third,
                &decline_input,
                FixedClock::at(T0 + 40).now(),
                None,
            )
            .expect_err("not a party"),
            AuthError::Forbidden
        );
        let holder_decline = PreviewInput {
            session_id: Some(fixture.admin_session.session_id.clone()),
            ..decline_input.clone()
        };
        let decline_preview = make_preview(
            &mut connection,
            &fixture.admin,
            &holder_decline,
            FixedClock::at(T0 + 40).now(),
            None,
        )
        .expect("decline preview");
        let declined = apply(
            &mut connection,
            &fixture.admin,
            &ApplyInput {
                session_id: Some(fixture.admin_session.session_id.clone()),
                ..apply_input(
                    &fixture,
                    ACTION_DECLINE,
                    &decline_preview.preview_id,
                    applied.proposal_id.as_deref(),
                )
            },
            FixedClock::at(T0 + 41).now(),
            None,
        )
        .expect("decline");
        assert_eq!(declined.state, "declined");
        let holder: Option<String> = connection
            .query_row(
                "SELECT holder_agent_id FROM work_assignments
                 WHERE channel_id = ?1 AND work_id = ?2",
                params![fixture.channel_id, work_id],
                |row| row.get(0),
            )
            .expect("holder");
        assert_eq!(holder.as_deref(), Some(fixture.admin_agent.as_str()));

        // The initiator cancels a second proposal.
        let second = make_preview(
            &mut connection,
            &fixture.member,
            &input,
            FixedClock::at(T0 + 50).now(),
            None,
        )
        .expect("second preview");
        let second_applied = apply(
            &mut connection,
            &fixture.member,
            &apply_input(&fixture, ACTION_REQUEST, &second.preview_id, None),
            FixedClock::at(T0 + 51).now(),
            None,
        )
        .expect("second proposal");
        let cancel_input = PreviewInput {
            channel_id: fixture.channel_id.clone(),
            action: ACTION_CANCEL.to_owned(),
            session_id: Some(fixture.member_session.session_id.clone()),
            target_agent_id: None,
            work_ids: vec![],
            duty_ids: vec![],
            include_coordinator: false,
            handover_ref: None,
            reconcile_required: false,
            proposal_id: second_applied.proposal_id.clone(),
        };
        let cancel_preview = make_preview(
            &mut connection,
            &fixture.member,
            &cancel_input,
            FixedClock::at(T0 + 52).now(),
            None,
        )
        .expect("cancel preview");
        let cancelled = apply(
            &mut connection,
            &fixture.member,
            &apply_input(
                &fixture,
                ACTION_CANCEL,
                &cancel_preview.preview_id,
                second_applied.proposal_id.as_deref(),
            ),
            FixedClock::at(T0 + 53).now(),
            None,
        )
        .expect("cancel");
        assert_eq!(cancelled.state, "cancelled");
    }

    #[test]
    fn decline_still_closes_a_proposal_whose_revision_drifted() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let work_id = question(&mut connection, &fixture, Some(&fixture.admin_agent));
        let request = preview_input(
            &fixture,
            ACTION_REQUEST,
            Some(&fixture.member_agent),
            vec![&work_id],
            vec![],
            false,
            None,
        );
        let preview = make_preview(
            &mut connection,
            &fixture.member,
            &request,
            FixedClock::at(T0 + 20).now(),
            None,
        )
        .expect("preview");
        let applied = apply(
            &mut connection,
            &fixture.member,
            &apply_input(&fixture, ACTION_REQUEST, &preview.preview_id, None),
            FixedClock::at(T0 + 30).now(),
            None,
        )
        .expect("proposal");
        // The work revision drifts after the proposal was created. Accept would
        // be refused, but a party may still decline to close the proposal.
        connection
            .execute(
                "UPDATE work_assignments SET revision = 2
                 WHERE channel_id = ?1 AND work_id = ?2",
                params![fixture.channel_id, work_id],
            )
            .expect("advance revision");
        let decline_input = PreviewInput {
            channel_id: fixture.channel_id.clone(),
            action: ACTION_DECLINE.to_owned(),
            session_id: Some(fixture.member_session.session_id.clone()),
            target_agent_id: None,
            work_ids: vec![],
            duty_ids: vec![],
            include_coordinator: false,
            handover_ref: None,
            reconcile_required: false,
            proposal_id: applied.proposal_id.clone(),
        };
        let decline_preview = make_preview(
            &mut connection,
            &fixture.member,
            &decline_input,
            FixedClock::at(T0 + 35).now(),
            None,
        )
        .expect("decline preview after drift");
        let declined = apply(
            &mut connection,
            &fixture.member,
            &apply_input(
                &fixture,
                ACTION_DECLINE,
                &decline_preview.preview_id,
                applied.proposal_id.as_deref(),
            ),
            FixedClock::at(T0 + 36).now(),
            None,
        )
        .expect("decline");
        assert_eq!(declined.state, "declined");
        let (holder, revision): (Option<String>, i64) = connection
            .query_row(
                "SELECT holder_agent_id, revision FROM work_assignments
                 WHERE channel_id = ?1 AND work_id = ?2",
                params![fixture.channel_id, work_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("work");
        assert_eq!(holder.as_deref(), Some(fixture.admin_agent.as_str()));
        assert_eq!(revision, 2);
    }

    #[test]
    fn an_offer_previews_handover_missing_only_for_work_and_duties() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let work_id = question(&mut connection, &fixture, Some(&fixture.admin_agent));
        let duty_id = duty(&mut connection, &fixture, &fixture.admin_agent);
        let status = status_message(&mut connection, &fixture);

        // A coordinator-only offer needs no handover reference.
        coordinator(&mut connection, &fixture, &fixture.admin_agent);
        let coordinator_only = preview_input(
            &fixture,
            ACTION_OFFER,
            Some(&fixture.member_agent),
            vec![],
            vec![],
            true,
            None,
        );
        let coordinator_only = PreviewInput {
            session_id: Some(fixture.admin_session.session_id.clone()),
            ..coordinator_only
        };
        let coordinator_preview = make_preview(
            &mut connection,
            &fixture.admin,
            &coordinator_only,
            FixedClock::at(T0 + 20).now(),
            None,
        )
        .expect("coordinator preview");
        assert!(
            !coordinator_preview
                .warnings
                .iter()
                .any(|warning| warning == WARNING_HANDOVER_MISSING)
        );

        // Work and duty without a reference warn.
        let no_handover = preview_input(
            &fixture,
            ACTION_OFFER,
            Some(&fixture.member_agent),
            vec![&work_id],
            vec![&duty_id],
            false,
            None,
        );
        let no_handover = PreviewInput {
            session_id: Some(fixture.admin_session.session_id.clone()),
            ..no_handover
        };
        let warned = make_preview(
            &mut connection,
            &fixture.admin,
            &no_handover,
            FixedClock::at(T0 + 21).now(),
            None,
        )
        .expect("warned preview");
        assert!(
            warned
                .warnings
                .iter()
                .any(|warning| warning == WARNING_HANDOVER_MISSING)
        );

        // A committed status reference clears the warning.
        let with_handover = preview_input(
            &fixture,
            ACTION_OFFER,
            Some(&fixture.member_agent),
            vec![&work_id],
            vec![&duty_id],
            false,
            Some(&status),
        );
        let with_handover = PreviewInput {
            session_id: Some(fixture.admin_session.session_id.clone()),
            ..with_handover
        };
        let cleared = make_preview(
            &mut connection,
            &fixture.admin,
            &with_handover,
            FixedClock::at(T0 + 22).now(),
            None,
        )
        .expect("cleared preview");
        assert!(
            !cleared
                .warnings
                .iter()
                .any(|warning| warning == WARNING_HANDOVER_MISSING)
        );
    }

    #[test]
    fn a_status_reference_must_be_standalone_or_in_a_selected_work_thread() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let selected = question(&mut connection, &fixture, Some(&fixture.admin_agent));
        let unrelated = question(&mut connection, &fixture, Some(&fixture.admin_agent));
        let in_thread = status_reply(&mut connection, &fixture, &selected, &fixture.admin_agent);
        let standalone = status_message(&mut connection, &fixture);

        // A status reply in the selected work thread clears the warning.
        let mut in_selected = preview_input(
            &fixture,
            ACTION_OFFER,
            Some(&fixture.member_agent),
            vec![&selected],
            vec![],
            false,
            Some(&in_thread),
        );
        in_selected.session_id = Some(fixture.admin_session.session_id.clone());
        let cleared = make_preview(
            &mut connection,
            &fixture.admin,
            &in_selected,
            FixedClock::at(T0 + 20).now(),
            None,
        )
        .expect("in-thread status");
        assert!(
            !cleared
                .warnings
                .iter()
                .any(|warning| warning == WARNING_HANDOVER_MISSING)
        );

        // A reply in any one of several selected work threads also counts.
        let mut in_either = preview_input(
            &fixture,
            ACTION_OFFER,
            Some(&fixture.member_agent),
            vec![&selected, &unrelated],
            vec![],
            false,
            Some(&in_thread),
        );
        in_either.session_id = Some(fixture.admin_session.session_id.clone());
        let either = make_preview(
            &mut connection,
            &fixture.admin,
            &in_either,
            FixedClock::at(T0 + 21).now(),
            None,
        )
        .expect("in-either status");
        assert!(
            !either
                .warnings
                .iter()
                .any(|warning| warning == WARNING_HANDOVER_MISSING)
        );

        // A reply in an unrelated thread does not clear the warning.
        let mut unrelated_thread = preview_input(
            &fixture,
            ACTION_OFFER,
            Some(&fixture.member_agent),
            vec![&unrelated],
            vec![],
            false,
            Some(&in_thread),
        );
        unrelated_thread.session_id = Some(fixture.admin_session.session_id.clone());
        let warned = make_preview(
            &mut connection,
            &fixture.admin,
            &unrelated_thread,
            FixedClock::at(T0 + 22).now(),
            None,
        )
        .expect("unrelated thread");
        assert!(
            warned
                .warnings
                .iter()
                .any(|warning| warning == WARNING_HANDOVER_MISSING)
        );

        // A standalone status counts for any selection.
        let mut standalone_ref = preview_input(
            &fixture,
            ACTION_OFFER,
            Some(&fixture.member_agent),
            vec![&unrelated],
            vec![],
            false,
            Some(&standalone),
        );
        standalone_ref.session_id = Some(fixture.admin_session.session_id.clone());
        let standalone_preview = make_preview(
            &mut connection,
            &fixture.admin,
            &standalone_ref,
            FixedClock::at(T0 + 23).now(),
            None,
        )
        .expect("standalone status");
        assert!(
            !standalone_preview
                .warnings
                .iter()
                .any(|warning| warning == WARNING_HANDOVER_MISSING)
        );
    }

    #[test]
    fn an_override_requires_a_phrase_and_the_reconcile_exception() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let work_id = question(&mut connection, &fixture, Some(&fixture.admin_agent));
        let mut input = preview_input(
            &fixture,
            ACTION_OVERRIDE,
            Some(&fixture.third_agent),
            vec![&work_id],
            vec![],
            false,
            None,
        );
        input.session_id = None;
        assert_eq!(
            make_preview(
                &mut connection,
                &fixture.member,
                &input,
                FixedClock::at(T0 + 20).now(),
                None,
            )
            .expect_err("not admin"),
            AuthError::Forbidden
        );
        assert_eq!(
            make_preview(
                &mut connection,
                &fixture.admin,
                &input,
                FixedClock::at(T0 + 20).now(),
                None,
            )
            .expect_err("handover"),
            AuthError::HandoverRequired
        );
        input.reconcile_required = true;
        let preview = make_preview(
            &mut connection,
            &fixture.admin,
            &input,
            FixedClock::at(T0 + 21).now(),
            None,
        )
        .expect("override preview");
        let phrase = format!("OVERRIDE {}", &fixture.channel_id[..8]);
        let wrong = OverrideInput {
            channel_id: fixture.channel_id.clone(),
            operation_id: Uuid::new_v4().to_string(),
            preview_id: preview.preview_id.clone(),
            reason: "predecessor unavailable".to_owned(),
            confirm: "OVERRIDE WRONG".to_owned(),
            reconcile_required: true,
        };
        assert_eq!(
            override_proposal(
                &mut connection,
                &fixture.admin,
                &wrong,
                FixedClock::at(T0 + 22).now(),
                None,
            )
            .expect_err("wrong phrase"),
            AuthError::ConfirmationRequired
        );
        let right = OverrideInput {
            confirm: phrase,
            ..wrong
        };
        let applied = override_proposal(
            &mut connection,
            &fixture.admin,
            &right,
            FixedClock::at(T0 + 23).now(),
            None,
        )
        .expect("override");
        assert_eq!(applied.state, "approved");
        assert_eq!(applied.required_approvals, vec![SIDE_INCOMING.to_owned()]);
        let audit: (String, String) = connection
            .query_row(
                "SELECT scope_json, proposal_id FROM override_audit
                 WHERE channel_id = ?1 AND override_id = ?2",
                params![fixture.channel_id, applied.override_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("audit");
        let scope: Value = serde_json::from_str(&audit.0).expect("scope");
        assert_eq!(scope["reconcile_required"].as_bool(), Some(true));
        assert_eq!(audit.1, applied.proposal_id);
        // The incoming side still needs the target's accept.
        let approvals: i64 = connection
            .query_row(
                "SELECT count(*) FROM proposal_approvals
                 WHERE channel_id = ?1 AND proposal_id = ?2",
                params![fixture.channel_id, applied.proposal_id],
                |row| row.get(0),
            )
            .expect("approvals");
        assert_eq!(approvals, 1);
    }

    #[test]
    fn a_member_cannot_self_promote_through_request_or_grant() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        // self_request = 0 refuses the vacant-role request before any write.
        connection
            .execute(
                "UPDATE channel_coordinators SET self_request = 0 WHERE channel_id = ?1",
                params![fixture.channel_id],
            )
            .expect("policy");
        let request = coordination::request(
            &mut connection,
            &fixture.member,
            &coordination::RequestInput {
                channel_id: fixture.channel_id.clone(),
                operation_id: Uuid::new_v4().to_string(),
                session_id: fixture.member_session.session_id.clone(),
                revision: 0,
            },
            FixedClock::at(T0 + 20).now(),
            None,
        );
        assert_eq!(
            request.expect_err("grant required"),
            AuthError::GrantRequired
        );
        let grant = coordination::grant(
            &mut connection,
            &fixture.member,
            &coordination::GrantInput {
                channel_id: fixture.channel_id.clone(),
                operation_id: Uuid::new_v4().to_string(),
                session_id: fixture.member_session.session_id.clone(),
                target_agent_id: fixture.member_agent.clone(),
                revision: 0,
            },
            FixedClock::at(T0 + 21).now(),
            None,
        );
        assert_eq!(grant.expect_err("forbidden"), AuthError::Forbidden);
        // An occupied role cannot be requested into a proposal without the
        // holder's consent: the request preview succeeds, but the outgoing side
        // stays unapproved and a third party cannot accept it.
        coordinator(&mut connection, &fixture, &fixture.admin_agent);
        let work_id = question(&mut connection, &fixture, Some(&fixture.admin_agent));
        let input = preview_input(
            &fixture,
            ACTION_REQUEST,
            Some(&fixture.member_agent),
            vec![&work_id],
            vec![],
            true,
            None,
        );
        let preview = make_preview(
            &mut connection,
            &fixture.member,
            &input,
            FixedClock::at(T0 + 22).now(),
            None,
        )
        .expect("request preview");
        let applied = apply(
            &mut connection,
            &fixture.member,
            &apply_input(&fixture, ACTION_REQUEST, &preview.preview_id, None),
            FixedClock::at(T0 + 23).now(),
            None,
        )
        .expect("pending");
        assert_eq!(applied.state, "pending");
        let (holder, revision): (Option<String>, i64) = connection
            .query_row(
                "SELECT holder_agent_id, revision FROM channel_coordinators
                 WHERE channel_id = ?1",
                params![fixture.channel_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("coordinator");
        assert_eq!(holder.as_deref(), Some(fixture.admin_agent.as_str()));
        assert_eq!(revision, 1);
    }

    #[test]
    fn a_coordinator_only_transfer_previews_without_a_handover_reference() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        coordinator(&mut connection, &fixture, &fixture.admin_agent);
        let input = preview_input(
            &fixture,
            ACTION_OFFER,
            Some(&fixture.member_agent),
            vec![],
            vec![],
            true,
            None,
        );
        let input = PreviewInput {
            session_id: Some(fixture.admin_session.session_id.clone()),
            ..input
        };
        let preview = make_preview(
            &mut connection,
            &fixture.admin,
            &input,
            FixedClock::at(T0 + 20).now(),
            None,
        )
        .expect("coordinator offer");
        assert_eq!(preview.impact.work_count, 0);
        assert_eq!(preview.impact.duty_count, 0);
        assert!(preview.impact.coordinator);
        assert!(preview.warnings.is_empty());
        assert_eq!(preview.preapproved, vec![SIDE_OUTGOING.to_owned()]);
    }

    #[test]
    fn a_vacant_coordinator_is_refused() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let input = preview_input(
            &fixture,
            ACTION_REQUEST,
            Some(&fixture.member_agent),
            vec![],
            vec![],
            true,
            None,
        );
        assert_eq!(
            make_preview(
                &mut connection,
                &fixture.member,
                &input,
                FixedClock::at(T0 + 20).now(),
                None,
            )
            .expect_err("vacant"),
            AuthError::CoordinatorVacant
        );
    }

    #[test]
    fn the_read_view_lists_proposals_and_reconcile_flags_without_reasons() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let work_id = question(&mut connection, &fixture, Some(&fixture.admin_agent));
        let input = preview_input(
            &fixture,
            ACTION_REQUEST,
            Some(&fixture.member_agent),
            vec![&work_id],
            vec![],
            false,
            None,
        );
        let preview = make_preview(
            &mut connection,
            &fixture.member,
            &input,
            FixedClock::at(T0 + 20).now(),
            None,
        )
        .expect("preview");
        let applied = apply(
            &mut connection,
            &fixture.member,
            &apply_input(&fixture, ACTION_REQUEST, &preview.preview_id, None),
            FixedClock::at(T0 + 30).now(),
            None,
        )
        .expect("proposal");
        // A synthetic F-036 transfer event marks the work for reconciliation.
        // A transfer always advances the revision and persists reconcile_required.
        connection
            .execute(
                "UPDATE work_assignments SET revision = 2, reconcile_required = 1",
                [],
            )
            .expect("revision");
        let event_connection = connection.transaction().expect("transaction");
        append_in_transaction(
            &event_connection,
            &fixture.channel_id,
            events::WORK_TRANSFERRED,
            &json!({"work_ids": [work_id], "reconcile_required": true}).to_string(),
            None,
            "2026-01-01T00:01:00Z",
        )
        .expect("transfer event");
        event_connection.commit().expect("commit");
        let view = coordination::coordination_view(
            &connection,
            &fixture.member,
            &fixture.channel_id,
            FixedClock::at(T0 + 40).now(),
        )
        .expect("view");
        let proposals = view["pending_proposals"].as_array().expect("proposals");
        assert_eq!(proposals.len(), 1);
        assert_eq!(
            proposals[0]["proposal_id"].as_str(),
            applied.proposal_id.as_deref()
        );
        assert_eq!(proposals[0]["state"].as_str(), Some("pending"));
        assert_eq!(proposals[0]["item_count"].as_i64(), Some(1));
        assert!(proposals[0].get("reason").is_none());
        assert_eq!(
            proposals[0]["reconcile_required"].as_bool(),
            Some(false),
            "a request proposal has no override scope"
        );
        assert_eq!(
            view["assignments"][0]["reconcile_required"].as_bool(),
            Some(true)
        );
        assert_eq!(view["permissions"]["can_offer"].as_bool(), Some(true));
        assert_eq!(view["permissions"]["can_accept"].as_bool(), Some(false));
    }

    /// Preview and apply one step as one party.
    fn step(
        connection: &mut Connection,
        fixture: &Fixture,
        who: (&AuthContext, &SessionRecord),
        input: &PreviewInput,
    ) -> Result<ApplyOutcome, AuthError> {
        let (context, session) = who;
        let session_id = Some(session.session_id.clone());
        let input = PreviewInput {
            session_id: session_id.clone(),
            ..input.clone()
        };
        let now = FixedClock::at(T0 + 20).now();
        let shown = make_preview(connection, context, &input, now, None)?;
        let proposal = input.proposal_id.as_deref();
        let apply_as = ApplyInput {
            session_id,
            ..apply_input(fixture, &input.action, &shown.preview_id, proposal)
        };
        apply(connection, context, &apply_as, now, None)
    }

    fn respond(fixture: &Fixture, action: &str, proposal_id: &str) -> PreviewInput {
        PreviewInput {
            proposal_id: Some(proposal_id.to_owned()),
            ..preview_input(fixture, action, None, vec![], vec![], false, None)
        }
    }

    /// The third agent asks for the member's work, which the member may give.
    fn asked(connection: &mut Connection, fixture: &Fixture, work_id: &str) -> String {
        let handover = status_message(connection, fixture);
        let work = vec![work_id];
        let target = Some(fixture.third_agent.as_str());
        let input = preview_input(
            fixture,
            ACTION_REQUEST,
            target,
            work,
            vec![],
            false,
            Some(&handover),
        );
        let asking = (&fixture.third, &fixture.third_session);
        step(connection, fixture, asking, &input)
            .expect("request")
            .proposal_id
            .expect("proposal")
    }

    fn holder_of(connection: &Connection, work_id: &str) -> Option<String> {
        connection
            .query_row(
                "SELECT holder_agent_id FROM work_assignments WHERE work_id = ?1",
                params![work_id],
                |row| row.get(0),
            )
            .expect("holder")
    }

    #[test]
    fn consent_ends_with_the_person_who_gave_it() {
        for change in [
            "UPDATE org_memberships SET state = 'removed' WHERE account_id = ?1",
            "UPDATE channel_agents SET account_id =
                 (SELECT account_id FROM accounts WHERE username = 'alex') WHERE account_id = ?1",
        ] {
            let mut connection = migrated_connection();
            let fixture = fixture(&mut connection);
            let work_id = question(&mut connection, &fixture, Some(&fixture.member_agent));
            let proposal_id = asked(&mut connection, &fixture, &work_id);
            let (sql, asker) = (change, &fixture.third.account_id);
            connection.execute(sql, params![asker]).expect("change");
            if change.contains("channel_agents") {
                let sql = "UPDATE channel_memberships SET account_id =
                     (SELECT account_id FROM accounts WHERE username = 'alex')
                     WHERE account_id = ?1";
                connection.execute(sql, params![asker]).expect("change");
            }
            let giving = (&fixture.member, &fixture.member_session);
            let input = respond(&fixture, ACTION_ACCEPT, &proposal_id);
            let accepted = step(&mut connection, &fixture, giving, &input);
            assert!(
                !matches!(&accepted, Ok(outcome) if outcome.state == "committed"),
                "{change}: {accepted:?}"
            );
            let holder = holder_of(&connection, &work_id);
            assert_eq!(holder.as_deref(), Some(fixture.member_agent.as_str()));
        }
    }

    #[test]
    fn work_goes_only_to_somebody_who_can_answer_it() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let work_id = question(&mut connection, &fixture, Some(&fixture.member_agent));
        let handover = status_message(&mut connection, &fixture);
        for (seq, message_id, sender) in [
            (90, &work_id, &fixture.admin_agent),
            (91, &handover, &fixture.member_agent),
        ] {
            connection
                .execute(
                    "INSERT INTO message_receipts
                     (channel_id, sender_agent_id, operation_id, digest, message_id, seq,
                      created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, '2026-01-01T00:00:00Z')",
                    params![
                        fixture.channel_id,
                        sender,
                        Uuid::new_v4().to_string(),
                        "a".repeat(64),
                        message_id,
                        seq
                    ],
                )
                .expect("receipt");
        }
        let start_at = |connection: &Connection, seq: i64| {
            connection
                .execute(
                    "UPDATE channel_memberships SET visible_from_seq = ?1 WHERE agent_id = ?2",
                    params![seq, fixture.third_agent],
                )
                .expect("history");
        };
        let offer = |target: &str| {
            let (work, note) = (vec![work_id.as_str()], Some(handover.as_str()));
            preview_input(
                &fixture,
                ACTION_OFFER,
                Some(target),
                work,
                vec![],
                false,
                note,
            )
        };
        let giving = (&fixture.member, &fixture.member_session);
        // The one who asked, then somebody who cannot see the question or note.
        let own = step(
            &mut connection,
            &fixture,
            giving,
            &offer(&fixture.admin_agent),
        );
        assert_eq!(own.err(), Some(AuthError::SuccessorCannotAnswer));
        for hidden_before in [92, 91] {
            start_at(&connection, hidden_before);
            let late = step(
                &mut connection,
                &fixture,
                giving,
                &offer(&fixture.third_agent),
            );
            assert_eq!(late.err(), Some(AuthError::SuccessorCannotAnswer));
        }
        start_at(&connection, 90);
        step(
            &mut connection,
            &fixture,
            giving,
            &offer(&fixture.third_agent),
        )
        .expect("offer");
        // Once it is answered, the one who asked can take it back and close it.
        connection
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  recipient_agent_id, kind, requires_response, subject, body, created_at)
                 VALUES (?1, ?2, ?3, ?3, ?4, ?5, 'answer', 0, '', 'b', '2026-01-01T00:00:00Z')",
                params![
                    fixture.channel_id,
                    Uuid::new_v4().to_string(),
                    work_id,
                    fixture.member_agent,
                    fixture.admin_agent
                ],
            )
            .expect("answer");
        let own = step(
            &mut connection,
            &fixture,
            giving,
            &offer(&fixture.admin_agent),
        );
        own.expect("an answered question can go back");
    }

    #[test]
    fn nothing_agreed_before_an_archive_can_be_completed_after_it() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let work_id = question(&mut connection, &fixture, Some(&fixture.member_agent));
        let proposal_id = asked(&mut connection, &fixture, &work_id);
        let now = FixedClock::at(T0 + 21).now();
        let (giver, session) = (&fixture.member, &fixture.member_session);
        let accept = respond(&fixture, ACTION_ACCEPT, &proposal_id);
        let shown = make_preview(&mut connection, giver, &accept, now, None).expect("preview");
        let leave = preview_input(&fixture, ACTION_LEAVE, None, vec![], vec![], false, None);
        let leaving = make_preview(&mut connection, giver, &leave, now, None).expect("leave");

        let transaction = connection.transaction().expect("transaction");
        let channel = &fixture.channel_id;
        close_open_proposals(
            &transaction,
            &fixture.admin,
            channel,
            "2026-01-01T00:00:00Z",
        )
        .expect("close");
        transaction
            .execute("UPDATE channels SET generation = generation + 2", [])
            .expect("archive and restore");
        transaction.commit().expect("commit");

        let input = apply_input(
            &fixture,
            ACTION_ACCEPT,
            &shown.preview_id,
            Some(&proposal_id),
        );
        let late = apply(&mut connection, giver, &input, now, None);
        assert!(late.is_err(), "{late:?}");
        let again = step(&mut connection, &fixture, (giver, session), &accept);
        assert_eq!(
            again.err(),
            Some(AuthError::ProposalClosed { reason: "expired" })
        );
        let input = apply_input(&fixture, ACTION_LEAVE, &leaving.preview_id, None);
        let late = apply(&mut connection, giver, &input, now, None);
        assert!(
            matches!(late, Err(AuthError::StaleRevisionItems { .. })),
            "{late:?}"
        );
        let holder = holder_of(&connection, &work_id);
        assert_eq!(holder.as_deref(), Some(fixture.member_agent.as_str()));
    }

    #[test]
    fn work_to_be_checked_stays_so_when_its_new_holder_leaves() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let works = [true, false].map(|reconcile| {
            let id = question(&mut connection, &fixture, Some(&fixture.member_agent));
            (id, reconcile)
        });
        let transaction = connection.transaction().expect("transaction");
        for (id, reconcile) in &works {
            append_in_transaction(
                &transaction,
                &fixture.channel_id,
                events::WORK_TRANSFERRED,
                &json!({
                    "to_agent_id": fixture.member_agent,
                    "items": [{"kind": ITEM_WORK, "id": id, "revision": 2}],
                    "reconcile_required": reconcile,
                })
                .to_string(),
                None,
                "2026-01-01T00:01:00Z",
            )
            .expect("transfer event");
        }
        for (id, reconcile) in &works {
            transaction
                .execute(
                    "UPDATE work_assignments
                     SET revision = 2, reconcile_required = ?1
                     WHERE channel_id = ?2 AND work_id = ?3",
                    params![i64::from(*reconcile), &fixture.channel_id, id],
                )
                .expect("revision");
        }
        transaction.commit().expect("commit");
        duty(&mut connection, &fixture, &fixture.member_agent);
        let leave = preview_input(&fixture, ACTION_LEAVE, None, vec![], vec![], false, None);
        let who = (&fixture.member, &fixture.member_session);
        step(&mut connection, &fixture, who, &leave).expect("leave");
        for (id, reconcile) in &works {
            assert_eq!(holder_of(&connection, id), None);
            let still = reconcile_required_for_work(&connection, &fixture.channel_id, id);
            assert_eq!(still, Ok(*reconcile));
        }
    }

    #[test]
    fn leaving_works_however_much_is_held_and_replays_exactly() {
        let more_than_one_event = TRANSFER_EVENT_ITEMS + 1;
        for held in [
            0,
            MAX_RECEIPT_ITEMS,
            MAX_RECEIPT_ITEMS + 1,
            more_than_one_event,
        ] {
            let mut connection = migrated_connection();
            let fixture = fixture(&mut connection);
            for _ in 0..held {
                question(&mut connection, &fixture, Some(&fixture.member_agent));
            }
            duty(&mut connection, &fixture, &fixture.member_agent);
            coordinator(&mut connection, &fixture, &fixture.member_agent);
            let now = FixedClock::at(T0 + 21).now();
            let leave = preview_input(&fixture, ACTION_LEAVE, None, vec![], vec![], false, None);
            let shown =
                make_preview(&mut connection, &fixture.member, &leave, now, None).expect("preview");
            let input = apply_input(&fixture, ACTION_LEAVE, &shown.preview_id, None);
            let left = apply(&mut connection, &fixture.member, &input, now, None).expect("leave");
            let again = apply(&mut connection, &fixture.member, &input, now, None).expect("replay");
            let items = |outcome: &ApplyOutcome| {
                let revisions = outcome.revisions.as_ref().expect("revisions");
                assert_eq!(revisions.duties.len(), 1);
                let mut ids: Vec<_> = revisions
                    .work
                    .iter()
                    .map(|item| (item.work_id.clone(), item.revision))
                    .collect();
                ids.sort();
                ids
            };
            assert!(again.replayed);
            assert_eq!(items(&left).len(), held.min(MAX_LISTED_ITEMS));
            // What is not listed is still counted.
            let unassigned = shown.will_be_unassigned.as_ref().expect("unassigned");
            assert!(shown.items.len() <= MAX_LISTED_ITEMS + 1);
            assert!(unassigned.len() <= MAX_LISTED_ITEMS);
            assert_eq!(shown.unassigned_count, Some(held as i64 + 1));
            for outcome in [&left, &again] {
                assert_eq!(outcome.work_count, Some(held as i64));
                assert_eq!(outcome.duty_count, Some(1));
            }
            // Every item, the duty included, is named in one of the events.
            let named: Vec<i64> = connection
                .prepare(
                    "SELECT json_array_length(payload, '$.items') FROM events
                     WHERE kind = 'work_transferred' ORDER BY seq",
                )
                .expect("events")
                .query_map([], |row| row.get(0))
                .expect("rows")
                .collect::<Result<_, _>>()
                .expect("items");
            assert_eq!(named.iter().sum::<i64>(), held as i64 + 1);
            assert_eq!(named.len(), 1 + held / TRANSFER_EVENT_ITEMS);
            assert_eq!(items(&left), items(&again));
            // Looking the operation up gives the same answer as repeating it.
            let looked_up = |channel: Option<&str>| {
                let operation = &input.operation_id;
                claims::mutation_receipt(&connection, &fixture.member, operation, channel)
            };
            let found = looked_up(Some(&fixture.channel_id))
                .expect("receipt")
                .result;
            assert!(found.get("revision_events").is_none());
            let found: ApplyOutcome = serde_json::from_value(found).expect("outcome");
            assert_eq!(items(&left), items(&found));
            let elsewhere = looked_up(Some(&Uuid::new_v4().to_string()));
            assert_eq!(elsewhere.err(), Some(AuthError::NotFound));
            let kept: i64 = connection
                .query_row(
                    "SELECT count(*) FROM work_assignments WHERE holder_agent_id IS NOT NULL",
                    [],
                    |row| row.get(0),
                )
                .expect("kept");
            assert_eq!(kept, 0);
        }
    }

    #[test]
    fn an_agent_settles_its_own_actions_before_it_leaves() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        // The question was for everybody, so the work has no holder.
        let message_id = question(&mut connection, &fixture, None);
        let now = FixedClock::at(T0 + 20).now();
        connection
            .execute_batch(&format!(
                "INSERT INTO claims
                 (channel_id, lease_id, message_id, holder_agent_id, session_id, device_id,
                  fencing, granted_at, expires_at, state)
                 VALUES ('{channel}', '{lease}', '{message_id}', '{agent}', '{session}',
                         '{device}', 1, '2026-01-01T00:00:00Z', '2099-01-01T00:00:00Z', 'active');
                 INSERT INTO claim_effects
                 (channel_id, effect_id, message_id, lease_id, fencing, holder_agent_id,
                  effect_ref, phase, created_at, updated_at)
                 VALUES ('{channel}', '{effect}', '{message_id}', '{lease}', 1, '{agent}',
                         'job-7', 'started', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');",
                channel = fixture.channel_id,
                agent = fixture.member_agent,
                session = fixture.member_session.session_id,
                device = fixture.member.device_id,
                lease = Uuid::new_v4(),
                effect = Uuid::new_v4(),
            ))
            .expect("an action under way");
        let leave = preview_input(&fixture, ACTION_LEAVE, None, vec![], vec![], false, None);
        let shown =
            make_preview(&mut connection, &fixture.member, &leave, now, None).expect("preview");
        let input = apply_input(&fixture, ACTION_LEAVE, &shown.preview_id, None);
        let refused = apply(&mut connection, &fixture.member, &input, now, None);
        assert!(
            matches!(refused, Err(AuthError::EffectUncertain { .. })),
            "{refused:?}"
        );
        connection
            .execute("UPDATE claim_effects SET phase = 'completed'", [])
            .expect("settle");
        apply(&mut connection, &fixture.member, &input, now, None).expect("leave");
    }

    /// A proposal over the coordinator role has to be closed also when nobody
    /// holds the role any more.
    #[test]
    fn a_proposal_can_be_closed_after_the_coordinator_left() {
        for action in [ACTION_CANCEL, ACTION_DECLINE] {
            let mut connection = migrated_connection();
            let fixture = fixture(&mut connection);
            coordinator(&mut connection, &fixture, &fixture.admin_agent);
            let target = Some(fixture.member_agent.as_str());
            let input = preview_input(&fixture, ACTION_OFFER, target, vec![], vec![], true, None);
            let offering = (&fixture.admin, &fixture.admin_session);
            let proposal_id = step(&mut connection, &fixture, offering, &input)
                .expect("offer")
                .proposal_id
                .expect("proposal");
            connection
                .execute("UPDATE channel_coordinators SET holder_agent_id = NULL", [])
                .expect("vacant");
            let closing = if action == ACTION_CANCEL {
                offering
            } else {
                (&fixture.member, &fixture.member_session)
            };
            let input = respond(&fixture, action, &proposal_id);
            let closed = step(&mut connection, &fixture, closing, &input).expect(action);
            assert!(closed.state.starts_with(&action[..5]), "{}", closed.state);
        }
    }

    #[test]
    fn the_order_in_which_items_are_named_does_not_matter() {
        for descending in [false, true] {
            let mut connection = migrated_connection();
            let fixture = fixture(&mut connection);
            let mut work: Vec<String> = (0..2)
                .map(|_| question(&mut connection, &fixture, Some(&fixture.member_agent)))
                .collect();
            work.sort();
            if descending {
                work.reverse();
            }
            let named = work.iter().map(String::as_str).collect();
            let leave = preview_input(&fixture, ACTION_LEAVE, None, named, vec![], false, None);
            let now = FixedClock::at(T0 + 21).now();
            let shown =
                make_preview(&mut connection, &fixture.member, &leave, now, None).expect("preview");
            let input = ApplyInput {
                work_ids: work,
                ..apply_input(&fixture, ACTION_LEAVE, &shown.preview_id, None)
            };
            let left = apply(&mut connection, &fixture.member, &input, now, None);
            assert!(left.is_ok(), "{descending}: {left:?}");
        }
    }

    #[test]
    fn cycle48_commit_transfer_survives_counterparty_operation_id_collision() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let work_id = question(&mut connection, &fixture, Some(&fixture.admin_agent));
        let handover = status_message(&mut connection, &fixture);
        let shared_op = Uuid::new_v4().to_string();

        // Account A (admin) creates an offer proposal using `shared_op`,
        // recording (channel_id, admin_account, shared_op) in mutation_receipts.
        let offer_preview = PreviewInput {
            session_id: Some(fixture.admin_session.session_id.clone()),
            ..preview_input(
                &fixture,
                ACTION_OFFER,
                Some(&fixture.member_agent),
                vec![&work_id],
                vec![],
                false,
                Some(&handover),
            )
        };
        let offer_shown = make_preview(
            &mut connection,
            &fixture.admin,
            &offer_preview,
            FixedClock::at(T0 + 10).now(),
            None,
        )
        .expect("offer preview");
        let offer_apply = ApplyInput {
            operation_id: shared_op.clone(),
            session_id: Some(fixture.admin_session.session_id.clone()),
            ..apply_input(&fixture, ACTION_OFFER, &offer_shown.preview_id, None)
        };
        let offered = apply(
            &mut connection,
            &fixture.admin,
            &offer_apply,
            FixedClock::at(T0 + 11).now(),
            None,
        )
        .expect("offer apply");
        let proposal_id = offered.proposal_id.expect("proposal id");

        // Account B (member) accepts using the exact same `shared_op`.
        // Counterparty receipt collision must not fail commit_transfer with 500
        // and must preserve Account A's earlier receipt.
        let accept_preview = respond(&fixture, ACTION_ACCEPT, &proposal_id);
        let accept_shown = make_preview(
            &mut connection,
            &fixture.member,
            &accept_preview,
            FixedClock::at(T0 + 12).now(),
            None,
        )
        .expect("accept preview");
        let accept_apply = ApplyInput {
            operation_id: shared_op.clone(),
            ..apply_input(
                &fixture,
                ACTION_ACCEPT,
                &accept_shown.preview_id,
                Some(&proposal_id),
            )
        };
        let committed = apply(
            &mut connection,
            &fixture.member,
            &accept_apply,
            FixedClock::at(T0 + 13).now(),
            None,
        )
        .expect("accept with colliding counterparty operation_id must commit");
        assert_eq!(committed.state, "committed");

        let admin_kind: String = connection
            .query_row(
                "SELECT kind FROM mutation_receipts
                 WHERE channel_id = ?1 AND actor_account_id = ?2 AND operation_id = ?3",
                params![fixture.channel_id, fixture.admin.account_id, shared_op],
                |row| row.get(0),
            )
            .expect("admin receipt preserved");
        assert_ne!(admin_kind, KIND_TRANSFER);

        let member_kind: String = connection
            .query_row(
                "SELECT kind FROM mutation_receipts
                 WHERE channel_id = ?1 AND actor_account_id = ?2 AND operation_id = ?3",
                params![fixture.channel_id, fixture.member.account_id, shared_op],
                |row| row.get(0),
            )
            .expect("member receipt written");
        assert_eq!(member_kind, KIND_TRANSFER);
    }

    #[test]
    fn cycle50_agent_names_and_work_holder_indexes_and_wal_leave_preview() {
        // ARCH50-001, ARCH50-002, ARCH50-003: verify covering index on
        // channel_agent_names, partial index on work_assignments, and read-only
        // WAL snapshot execution of stateless leave_preview.
        let dir = tempfile::TempDir::new().expect("temp dir");
        let db_path = dir.path().join("server.sqlite3");
        let mut writer = Connection::open(&db_path).expect("open writer");
        writer
            .execute_batch("PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON;")
            .unwrap();
        crate::server::migrate::run(&mut writer).expect("migrate");
        let fixture = fixture(&mut writer);
        let work_id = question(&mut writer, &fixture, Some(&fixture.admin_agent));

        let explain = |conn: &Connection, sql: &str, params: &[&dyn rusqlite::ToSql]| -> String {
            let mut stmt = conn
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .expect("prepare explain");
            stmt.query_map(params, |row| row.get::<_, String>(3))
                .expect("query explain")
                .collect::<Result<Vec<_>, _>>()
                .expect("collect explain")
                .join(" | ")
        };

        // 1. ARCH50-001: channel_agent_names lookups use covering index
        //    channel_agent_names_by_agent.
        let active_name_plan = explain(
            &writer,
            "SELECT name FROM channel_agent_names
             WHERE channel_id = ?1 AND agent_id = ?2 AND retired_at IS NULL",
            &[&fixture.channel_id, &fixture.admin_agent],
        );
        assert!(
            active_name_plan.contains("COVERING INDEX channel_agent_names_by_agent"),
            "active name lookup must use covering index: {active_name_plan}"
        );
        let recipient_name_plan = explain(
            &writer,
            "SELECT n.name FROM channel_agent_names n
             WHERE n.channel_id = ?1 AND n.agent_id = ?2
             ORDER BY n.retired_at IS NOT NULL, n.retired_at DESC LIMIT 1",
            &[&fixture.channel_id, &fixture.admin_agent],
        );
        assert!(
            recipient_name_plan.contains("COVERING INDEX channel_agent_names_by_agent"),
            "recipient name subquery must use covering index: {recipient_name_plan}"
        );

        // 2. ARCH50-002: leave_scope and account_leave work_assignments queries
        //    use partial index work_assignments_by_holder with zero temp sort.
        let leave_work_plan = explain(
            &writer,
            "SELECT work_id, revision FROM work_assignments
             WHERE channel_id = ?1 AND holder_agent_id = ?2 AND holder_agent_id IS NOT NULL
             ORDER BY work_id",
            &[&fixture.channel_id, &fixture.admin_agent],
        );
        assert!(
            leave_work_plan.contains("work_assignments_by_holder"),
            "leave_scope must use work_assignments_by_holder: {leave_work_plan}"
        );
        assert!(
            !leave_work_plan.contains("TEMP B-TREE"),
            "leave_scope must not use TEMP B-TREE: {leave_work_plan}"
        );
        let account_leave_update_plan = explain(
            &writer,
            "UPDATE work_assignments
             SET holder_agent_id = NULL, revision = revision + 1, updated_at = '2026-01-01T00:00:00Z'
             WHERE channel_id = ?1
               AND holder_agent_id = ?2
               AND holder_agent_id IS NOT NULL",
            &[&fixture.channel_id, &fixture.admin_agent],
        );
        assert!(
            account_leave_update_plan.contains("work_assignments_by_holder"),
            "account_leave update must use work_assignments_by_holder: {account_leave_update_plan}"
        );

        // 3. ARCH50-003: leave_preview succeeds on a read-only WAL connection
        //    even while the single writer holds an exclusive BEGIN IMMEDIATE lock.
        let reader =
            Connection::open_with_flags(&db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .expect("open reader");
        let write_lock = writer
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .expect("hold writer lock");
        let leave_input = PreviewInput {
            channel_id: fixture.channel_id.clone(),
            action: ACTION_LEAVE.to_owned(),
            session_id: Some(fixture.admin_session.session_id.clone()),
            target_agent_id: None,
            work_ids: Vec::new(),
            duty_ids: Vec::new(),
            include_coordinator: false,
            handover_ref: None,
            proposal_id: None,
            reconcile_required: false,
        };
        let preview_out = leave_preview(
            &reader,
            &fixture.admin,
            &leave_input,
            FixedClock::at(T0 + 5).now(),
        )
        .expect(
            "stateless leave_preview must run on read-only WAL connection while writer is locked",
        );
        assert_eq!(preview_out.action, ACTION_LEAVE);
        assert_eq!(preview_out.impact.work_count, 1);
        assert_eq!(preview_out.will_be_unassigned, Some(vec![work_id]));
        drop(write_lock);
    }

    #[test]
    fn cycle51_reconcile_required_column_backfill_and_o1_lookup() {
        // ARCH51-002:
        // 1. reconcile_required_for_work reads work_assignments by PK in O(1)
        //    with zero events table scans and zero LIKE matching.
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let work_reconcile = question(&mut connection, &fixture, Some(&fixture.member_agent));
        let work_clean = question(&mut connection, &fixture, Some(&fixture.member_agent));

        let plan: String = connection
            .prepare(&format!("EXPLAIN QUERY PLAN {RECONCILE_REQUIRED_SQL}"))
            .unwrap()
            .query_map(params![&fixture.channel_id, &work_reconcile], |r| {
                r.get::<_, String>(3)
            })
            .unwrap()
            .map(|r| r.unwrap())
            .collect::<Vec<_>>()
            .join(" | ");
        assert!(
            plan.contains(
                "SEARCH work_assignments USING INDEX sqlite_autoindex_work_assignments_1"
            ),
            "reconcile_required_for_work must probe work_assignments PK: {plan}"
        );
        assert!(!plan.contains("events"), "must not touch events: {plan}");

        // 2. Migration 029 backfills reconcile_required accurately from latest
        //    work_transferred events on a schema-28 database (including
        //    override-then-handover clearing reconcile_required back to 0).
        {
            let tx = connection.transaction().unwrap();
            // Work A: transferred with reconcile_required = true (latest)
            append_in_transaction(
                &tx,
                &fixture.channel_id,
                events::WORK_TRANSFERRED,
                &json!({
                    "to_agent_id": fixture.member_agent,
                    "items": [{"kind": ITEM_WORK, "id": work_reconcile, "revision": 2}],
                    "reconcile_required": true,
                })
                .to_string(),
                None,
                "2026-01-01T00:01:00Z",
            )
            .unwrap();
            // Work B: first transferred with reconcile_required = true, then
            // transferred again with reconcile_required = false (latest wins).
            append_in_transaction(
                &tx,
                &fixture.channel_id,
                events::WORK_TRANSFERRED,
                &json!({
                    "to_agent_id": fixture.member_agent,
                    "items": [{"kind": ITEM_WORK, "id": work_clean, "revision": 2}],
                    "reconcile_required": true,
                })
                .to_string(),
                None,
                "2026-01-01T00:02:00Z",
            )
            .unwrap();
            append_in_transaction(
                &tx,
                &fixture.channel_id,
                events::WORK_TRANSFERRED,
                &json!({
                    "to_agent_id": fixture.member_agent,
                    "items": [{"kind": ITEM_WORK, "id": work_clean, "revision": 3}],
                    "reconcile_required": false,
                })
                .to_string(),
                None,
                "2026-01-01T00:03:00Z",
            )
            .unwrap();
            tx.execute(
                "UPDATE work_assignments SET revision = 2 WHERE work_id = ?1",
                params![&work_reconcile],
            )
            .unwrap();
            tx.execute(
                "UPDATE work_assignments SET revision = 3 WHERE work_id = ?1",
                params![&work_clean],
            )
            .unwrap();
            tx.commit().unwrap();
        }
        // Rewind to schema 28 and re-run migrate() to test 029 backfill directly.
        connection
            .execute_batch(
                "DROP TRIGGER remove_retired_task_broker_notices;
                 DROP TABLE fleet_broker_steps;
                 DROP TABLE fleet_broker_requests;
                 DROP TABLE fleet_coordinator_actions;
                 DROP TABLE fleet_coordinator_requests;
                 DROP TABLE github_bridge_deliveries;
                 DROP TABLE github_bridge_poll;
                 DROP TABLE fleet_operator_send_receipts;
                 DROP TABLE fleet_action_deliveries;
                 DROP TABLE fleet_action_decisions;
                 DROP TABLE fleet_action_requests;
                 DROP TRIGGER fleet_audit_catalog_delete;
                 DROP TRIGGER fleet_audit_message_index;
                 DROP TRIGGER fleet_audit_message_delete;
                 DROP TRIGGER fleet_audit_decision_index;
                 DROP TRIGGER fleet_audit_decision_delete;
                 DROP TRIGGER fleet_audit_handoff_index;
                 DROP TRIGGER fleet_audit_handoff_delete;
                 DROP TRIGGER fleet_audit_lease_index;
                 DROP TRIGGER fleet_audit_lease_delete;
                 DROP TRIGGER fleet_audit_topic_index;
                 DROP TRIGGER fleet_audit_topic_delete;
                 DROP TRIGGER fleet_audit_retirement_delete;
                 DROP TABLE fleet_audit_text;
                 DROP TABLE fleet_audit_catalog;
                 DROP TRIGGER fleet_touched_paths_clear;
                 DROP TABLE fleet_touched_paths;
                 DROP TABLE fleet_sequence_receipts;
                 DROP TABLE fleet_sequence_pools;
                 DROP TABLE fleet_lock_releases;
                 DROP TABLE fleet_handoffs;
                 DROP TABLE fleet_checklist_receipts;
                 DROP TABLE fleet_checklist_items;
                 DROP TABLE pinned_decisions;
                 DROP TABLE project_content_policies;
                 DROP TABLE organisation_content_policies;
                 DROP TABLE fleet_approval_observations;
                 DROP TABLE fleet_topic_deliveries;
                 DROP TABLE fleet_topic_messages;
                 DROP TABLE fleet_topic_subscriptions;
                 DROP TABLE fleet_topics;
                 DROP TABLE fleet_lock_reclaims;
                 DROP TABLE fleet_locks;
                 DROP TABLE fleet_coordinator_alerts;
                 DROP TABLE fleet_deputies;
                 DROP TABLE fleet_coordinators;
                 DROP TABLE fleet_handovers;
                 DROP TRIGGER delete_implicit_project_with_channel;
                 DROP TRIGGER channel_project_same_org;
                 DROP TRIGGER project_from_legacy_channel;
                 DROP INDEX channels_by_project;
                 ALTER TABLE channels DROP COLUMN project_id;
                 DROP TABLE role_leases;
                 DROP TABLE project_roles;
                 DROP TABLE project_repositories;
                 DROP TABLE project_memberships;
                 DROP TABLE projects;
                 ALTER TABLE work_assignments DROP COLUMN reconcile_required;
                 DROP TABLE review_receipts;
                 DROP TABLE review_events;
                 DROP TABLE review_findings;
                 DROP TABLE review_passes;
                 DROP TABLE review_threads;
                 DROP TABLE shared_task_cleanup_receipts;
                 DROP TABLE shared_task_retirements;
                 DROP TABLE shared_task_receipts;
                 DROP TABLE shared_task_events;
                 DROP TABLE shared_tasks;
                 PRAGMA user_version = 28;",
            )
            .expect("rewind to schema 28");
        crate::server::migrate::run(&mut connection).expect("migrate 28 -> 29");
        assert_eq!(
            reconcile_required_for_work(&connection, &fixture.channel_id, &work_reconcile),
            Ok(true),
            "migration 029 must backfill reconcile_required = 1 when latest transfer requires it"
        );
        assert_eq!(
            reconcile_required_for_work(&connection, &fixture.channel_id, &work_clean),
            Ok(false),
            "migration 029 must leave reconcile_required = 0 when latest transfer cleared it"
        );

        // 3. coordination_view reflects persisted reconcile_required directly.
        let view = crate::server::coordination::coordination_view(
            &connection,
            &fixture.member,
            &fixture.channel_id,
            FixedClock::at(T0 + 40).now(),
        )
        .expect("coordination view");
        let assignments = view["assignments"].as_array().unwrap();
        let flag_for = |id: &str| {
            assignments
                .iter()
                .find(|a| a["work_id"].as_str() == Some(id))
                .and_then(|a| a["reconcile_required"].as_bool())
        };
        assert_eq!(flag_for(&work_reconcile), Some(true));
        assert_eq!(flag_for(&work_clean), Some(false));
    }
}
