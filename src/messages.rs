//! Local question and answer delivery with sender-scoped receipts.
//!
//! Messages, events and outbox rows commit in one SQLite transaction. The
//! service derives author and channel from the binding context. Payloads are
//! plaintext and local only; there is no lease, attachment or encryption yet.

use crate::attachments::{self, ManifestEntry};
use crate::bindings::Context;
use crate::domain::ErrorBody;
use crate::spool;
use crate::threads::{self, ThreadMessage};
use base64::Engine;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

const MAX_BODY: usize = crate::contract::BODY_BYTES;
const MAX_SUBJECT: usize = crate::contract::SUBJECT_BYTES;
const MAX_INBOX: usize = crate::contract::INBOX_MAX;
const MAX_THREAD: usize = crate::contract::THREAD_MAX;
/// What the messages of one page of a thread or inbox may take, so that it stays
/// below the limit for one answer. The longest message fits several times.
const PAGE_BYTES: usize = crate::ipc::RESPONSE_LIMIT / 4 * 3;

const SEND_FIELDS: &[&str] = &[
    "operation_id",
    "to",
    "kind",
    "subject",
    "body",
    "requires_response",
    "allow_queue",
];

const REPLY_FIELDS: &[&str] = &[
    "operation_id",
    "parent_id",
    "kind",
    "subject",
    "body",
    "requires_response",
    "allow_queue",
];

/// A remote reply additionally carries the optional named lease (F-033). The
/// local parser keeps `REPLY_FIELDS` and refuses the lease fields.
const REMOTE_REPLY_FIELDS: &[&str] = &[
    "operation_id",
    "parent_id",
    "kind",
    "subject",
    "body",
    "requires_response",
    "allow_queue",
    "lease_id",
    "fencing",
];

const RESOLVE_FIELDS: &[&str] = &[
    "operation_id",
    "parent_id",
    "body",
    "requires_response",
    "allow_queue",
    "evidence",
];

/// A consented queued send expires after 24 hours (resolved decision 3). Expiry
/// is evaluated on start, reconnect and the queue commands, never by a timer
/// that could race an in-flight send.
pub const QUEUE_EXPIRY_HOURS: i64 = 24;

/// The verified send-time snapshot copied from an approved session grant. It is
/// written in the same transaction as the message, event and outbox rows and is
/// never refreshed from a later membership or rename.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MessageAttribution {
    pub agent_name: String,
    pub account_id: String,
    pub username: String,
    pub hostname: String,
    pub device_id: String,
    pub session_id: String,
}

pub fn send(
    connection: &mut Connection,
    context: &Context,
    attribution: &MessageAttribution,
    fields: &Map<String, Value>,
) -> Result<Value, ErrorBody> {
    let prepared = prepare_send(connection, context, fields)?;
    publish(connection, context, attribution, &prepared, &[])
}

pub(crate) fn send_in_transaction(
    transaction: &rusqlite::Transaction<'_>,
    context: &Context,
    attribution: &MessageAttribution,
    fields: &Map<String, Value>,
) -> Result<Value, ErrorBody> {
    let prepared = prepare_send(transaction, context, fields)?;
    publish_in_transaction(transaction, context, attribution, &prepared, &[])
}

/// Publish a local message with already-copied spool files. The caller reserved
/// and staged them; this one transaction moves the rows to `staged`, writes the
/// message, event, outbox and local attachment rows, and commits.
pub fn send_with_attachments(
    connection: &mut Connection,
    context: &Context,
    attribution: &MessageAttribution,
    fields: &Map<String, Value>,
    staged: &[ManifestEntry],
) -> Result<Value, ErrorBody> {
    let prepared = prepare_send(connection, context, fields)?;
    publish(connection, context, attribution, &prepared, staged)
}

fn prepare_send(
    connection: &Connection,
    context: &Context,
    fields: &Map<String, Value>,
) -> Result<Prepared, ErrorBody> {
    reject_unknown(fields, SEND_FIELDS)?;
    let _ = optional_bool(fields, "allow_queue")?;
    let operation_id = operation_id(fields)?;
    let kind = string(fields, "kind")?;
    if !threads::is_kind(kind) {
        return Err(invalid_kind());
    }
    match kind {
        threads::QUESTION => {
            let recipient = string(fields, "to")?;
            let subject = optional_string(fields, "subject")?.unwrap_or_default();
            let body = string(fields, "body")?;
            bound_text(subject, MAX_SUBJECT)?;
            bound_text(body, MAX_BODY)?;
            let requires_response = optional_bool(fields, "requires_response")?.unwrap_or(true);
            if !requires_response {
                return Err(wrong_field(
                    "requires_response",
                    "is always true for a question",
                ));
            }
            let recipient_id = recipient_id(connection, context, recipient)?;
            let digest = sha256(
                json!({
                    "to": recipient,
                    "kind": kind,
                    "subject": subject,
                    "body": body,
                    "requires_response": requires_response,
                })
                .to_string(),
            );
            Ok(Prepared {
                operation_id,
                kind: kind.to_owned(),
                subject: subject.to_owned(),
                body: body.to_owned(),
                requires_response,
                parent_id: None,
                thread_id: None,
                recipient_id: Some(recipient_id),
                digest,
                evidence: Vec::new(),
                evidence_verified_at: None,
            })
        }
        threads::STATUS => {
            if optional_string(fields, "to")?.is_some() {
                return Err(wrong_field("to", "is not used for a status"));
            }
            let subject = optional_string(fields, "subject")?.unwrap_or_default();
            if subject.chars().count() > threads::MAX_STATUS_MARKER {
                return Err(wrong_field("subject", "is too long for a status"));
            }
            let body = string(fields, "body")?;
            bound_text(body, MAX_BODY)?;
            if optional_bool(fields, "requires_response")?.unwrap_or(false) {
                return Err(wrong_field("requires_response", "is only for a question"));
            }
            let digest = sha256(
                json!({
                    "to": "",
                    "kind": kind,
                    "subject": subject,
                    "body": body,
                    "requires_response": false,
                })
                .to_string(),
            );
            Ok(Prepared {
                operation_id,
                kind: kind.to_owned(),
                subject: subject.to_owned(),
                body: body.to_owned(),
                requires_response: false,
                parent_id: None,
                thread_id: None,
                recipient_id: None,
                digest,
                evidence: Vec::new(),
                evidence_verified_at: None,
            })
        }
        _ => Err(wrong_field("kind", "needs a message to reply to")),
    }
}

pub fn reply(
    connection: &mut Connection,
    context: &Context,
    attribution: &MessageAttribution,
    fields: &Map<String, Value>,
) -> Result<Value, ErrorBody> {
    let prepared = prepare_reply(connection, context, attribution, fields)?;
    publish(connection, context, attribution, &prepared, &[])
}

pub(crate) fn reply_in_transaction(
    transaction: &rusqlite::Transaction<'_>,
    context: &Context,
    attribution: &MessageAttribution,
    fields: &Map<String, Value>,
) -> Result<Value, ErrorBody> {
    let prepared = prepare_reply(transaction, context, attribution, fields)?;
    publish_in_transaction(transaction, context, attribution, &prepared, &[])
}

pub fn reply_with_attachments(
    connection: &mut Connection,
    context: &Context,
    attribution: &MessageAttribution,
    fields: &Map<String, Value>,
    staged: &[ManifestEntry],
) -> Result<Value, ErrorBody> {
    let prepared = prepare_reply(connection, context, attribution, fields)?;
    publish(connection, context, attribution, &prepared, staged)
}

fn prepare_reply(
    connection: &Connection,
    context: &Context,
    attribution: &MessageAttribution,
    fields: &Map<String, Value>,
) -> Result<Prepared, ErrorBody> {
    reject_unknown(fields, REPLY_FIELDS)?;
    let _ = optional_bool(fields, "allow_queue")?;
    let operation_id = operation_id(fields)?;
    let parent_id = operation_id_from(fields, "parent_id")?;
    let kind = string(fields, "kind")?;
    if !threads::is_kind(kind) {
        return Err(invalid_kind());
    }
    if !matches!(
        kind,
        threads::CLARIFICATION | threads::ACK | threads::ANSWER | threads::STATUS
    ) {
        return Err(wrong_field("kind", "cannot be used for a reply"));
    }
    let subject = optional_string(fields, "subject")?.unwrap_or_default();
    match kind {
        threads::STATUS => {
            if subject.chars().count() > threads::MAX_STATUS_MARKER {
                return Err(wrong_field("subject", "is too long for a status"));
            }
        }
        _ => {
            if !subject.is_empty() {
                return Err(wrong_field("subject", "is only for a question or a status"));
            }
        }
    }
    let body = string(fields, "body")?;
    bound_text(body, MAX_BODY)?;
    if optional_bool(fields, "requires_response")?.unwrap_or(false) {
        return Err(wrong_field("requires_response", "is only for a question"));
    }
    let (thread_id, recipient_id) = validate_local_reply(
        connection,
        context,
        attribution,
        &operation_id,
        &parent_id,
        kind,
        subject,
    )?;
    // Keep the F-012 reply digest for the original kinds so a committed retry
    // still replays; a status marker is part of its own digest.
    let digest = if kind == threads::STATUS {
        sha256(
            json!({
                "parent_id": parent_id,
                "kind": kind,
                "subject": subject,
                "body": body,
                "requires_response": false,
            })
            .to_string(),
        )
    } else {
        sha256(
            json!({
                "parent_id": parent_id,
                "kind": kind,
                "body": body,
                "requires_response": false,
            })
            .to_string(),
        )
    };
    Ok(Prepared {
        operation_id,
        kind: kind.to_owned(),
        subject: subject.to_owned(),
        body: body.to_owned(),
        requires_response: false,
        parent_id: Some(parent_id),
        thread_id: Some(thread_id),
        recipient_id,
        digest,
        evidence: Vec::new(),
        evidence_verified_at: None,
    })
}

/// Resolve one local thread. This is the only local path that writes a
/// `resolution`; the shared reply table binds it to the root question's sender
/// agent and attribution-snapshot account. `evidence` is the already re-hashed
/// explicit reference list (S5-R5); the service checks it on the file thread
/// before calling here.
pub fn resolve(
    connection: &mut Connection,
    context: &Context,
    attribution: &MessageAttribution,
    fields: &Map<String, Value>,
    evidence: &[attachments::EvidenceRef],
    evidence_verified_at: Option<String>,
) -> Result<Value, ErrorBody> {
    reject_unknown(fields, RESOLVE_FIELDS)?;
    let _ = optional_bool(fields, "allow_queue")?;
    let operation_id = operation_id(fields)?;
    let parent_id = operation_id_from(fields, "parent_id")?;
    let body = optional_string(fields, "body")?.unwrap_or_default();
    bound_text(body, MAX_BODY)?;
    if optional_bool(fields, "requires_response")?.unwrap_or(false) {
        return Err(wrong_field("requires_response", "is only for a question"));
    }
    let (thread_id, recipient_id) = validate_local_reply(
        connection,
        context,
        attribution,
        &operation_id,
        &parent_id,
        threads::RESOLUTION,
        "",
    )?;
    let base = sha256(
        json!({
            "parent_id": parent_id,
            "kind": threads::RESOLUTION,
            "body": body,
            "requires_response": false,
        })
        .to_string(),
    );
    let digest = attachments::evidence_digest(&base, evidence);
    let prepared = Prepared {
        operation_id,
        kind: threads::RESOLUTION.to_owned(),
        subject: String::new(),
        body: body.to_owned(),
        requires_response: false,
        parent_id: Some(parent_id),
        thread_id: Some(thread_id),
        recipient_id,
        digest,
        evidence: evidence.to_vec(),
        evidence_verified_at,
    };
    publish(connection, context, attribution, &prepared, &[])
}

/// One validated remote message staged in the outbox. The service hands this to
/// the profile worker; only the worker talks to the server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteMessage {
    pub channel_id: String,
    pub remote_channel_id: String,
    pub message_id: String,
    pub operation_id: String,
    pub generation: i64,
    pub kind: String,
    pub recipient: Option<String>,
    pub reply_to: Option<String>,
    pub subject: String,
    pub body: String,
    pub allow_queue: bool,
    /// The named execution lease of a reply (F-033). Both fields are present or
    /// absent together; an S04 reply carries neither.
    pub lease_id: Option<String>,
    pub fencing: Option<i64>,
    /// The ordered attachment manifest committed with the outbox row (F-029).
    /// Empty for an S04 send.
    pub attachments: Vec<ManifestEntry>,
    /// The explicit evidence references of a remote resolution (F-030). Empty
    /// for every other kind and for a resolution without evidence.
    pub evidence: Vec<attachments::EvidenceRef>,
    /// The validated JSON used to replay this send after a crash. It carries no
    /// secret and is never returned by a queue listing.
    pub payload: String,
}

/// Validate and stage a remote top-level message (`question` or `status`). The
/// outbox row commits with `state='queued'` and no message row: the message
/// exists only once the server commits it. A repeated operation ID with the
/// same digest returns the same client `message_id` without a second row.
pub fn send_remote(
    connection: &mut Connection,
    context: &Context,
    fields: &Map<String, Value>,
) -> Result<RemoteMessage, ErrorBody> {
    send_remote_with_attachments(connection, context, fields, &[])
}

/// Stage a remote send that references already-copied spool files (F-029). The
/// outbox row, the staged spool rows and one `upload_progress` row per manifest
/// entry commit together; the server reservation and transfer run afterwards.
pub fn send_remote_with_attachments(
    connection: &mut Connection,
    context: &Context,
    fields: &Map<String, Value>,
    staged: &[ManifestEntry],
) -> Result<RemoteMessage, ErrorBody> {
    reject_unknown(fields, SEND_FIELDS)?;
    let _ = optional_bool(fields, "allow_queue")?;
    let operation_id = operation_id(fields)?;
    let kind = string(fields, "kind")?;
    if !threads::is_kind(kind) {
        return Err(invalid_kind());
    }
    let allow_queue = optional_bool(fields, "allow_queue")?.unwrap_or(false);
    match kind {
        threads::QUESTION => {
            let recipient = string(fields, "to")?;
            let subject = optional_string(fields, "subject")?.unwrap_or_default();
            let body = string(fields, "body")?;
            bound_text(subject, MAX_SUBJECT)?;
            bound_text(body, MAX_BODY)?;
            // The server derives `requires_response` from the kind; the field is
            // accepted for a uniform request shape and validated, then ignored.
            let requires_response = optional_bool(fields, "requires_response")?.unwrap_or(true);
            if !requires_response {
                return Err(wrong_field(
                    "requires_response",
                    "is always true for a question",
                ));
            }
            if !crate::names::is_valid_short_name(recipient) || recipient == context.agent {
                return Err(unknown_recipient());
            }
            stage_remote(
                connection,
                context,
                &operation_id,
                kind,
                Some(recipient.to_owned()),
                None,
                subject.to_owned(),
                body.to_owned(),
                allow_queue,
                None,
                None,
                staged,
                &[],
            )
        }
        threads::STATUS => {
            if optional_string(fields, "to")?.is_some() {
                return Err(wrong_field("to", "is not used for a status"));
            }
            let subject = optional_string(fields, "subject")?.unwrap_or_default();
            if subject.chars().count() > threads::MAX_STATUS_MARKER {
                return Err(wrong_field("subject", "is too long for a status"));
            }
            let body = string(fields, "body")?;
            bound_text(body, MAX_BODY)?;
            if optional_bool(fields, "requires_response")?.unwrap_or(false) {
                return Err(wrong_field("requires_response", "is only for a question"));
            }
            stage_remote(
                connection,
                context,
                &operation_id,
                kind,
                None,
                None,
                subject.to_owned(),
                body.to_owned(),
                allow_queue,
                None,
                None,
                staged,
                &[],
            )
        }
        _ => Err(wrong_field("kind", "needs a message to reply to")),
    }
}

/// Validate and stage a remote reply (`clarification`, `ack`, `answer` or
/// `status`). The server derives the thread and recipient from the parent and
/// enforces the parent/actor table inside its commit.
pub fn reply_remote(
    connection: &mut Connection,
    context: &Context,
    fields: &Map<String, Value>,
) -> Result<RemoteMessage, ErrorBody> {
    reply_remote_with_attachments(connection, context, fields, &[])
}

/// Stage a remote reply that references already-copied spool files (F-029).
pub fn reply_remote_with_attachments(
    connection: &mut Connection,
    context: &Context,
    fields: &Map<String, Value>,
    staged: &[ManifestEntry],
) -> Result<RemoteMessage, ErrorBody> {
    reject_unknown(fields, REMOTE_REPLY_FIELDS)?;
    let operation_id = operation_id(fields)?;
    let parent_id = operation_id_from(fields, "parent_id")?;
    let kind = string(fields, "kind")?;
    if !threads::is_kind(kind) {
        return Err(invalid_kind());
    }
    if !matches!(
        kind,
        threads::CLARIFICATION | threads::ACK | threads::ANSWER | threads::STATUS
    ) {
        return Err(wrong_field("kind", "cannot be used for a reply"));
    }
    let subject = optional_string(fields, "subject")?.unwrap_or_default();
    match kind {
        threads::STATUS => {
            if subject.chars().count() > threads::MAX_STATUS_MARKER {
                return Err(wrong_field("subject", "is too long for a status"));
            }
        }
        _ => {
            if !subject.is_empty() {
                return Err(wrong_field("subject", "is only for a question or a status"));
            }
        }
    }
    let body = string(fields, "body")?;
    bound_text(body, MAX_BODY)?;
    if optional_bool(fields, "requires_response")?.unwrap_or(false) {
        return Err(wrong_field("requires_response", "is only for a question"));
    }
    let allow_queue = optional_bool(fields, "allow_queue")?.unwrap_or(false);
    let lease_id = optional_string(fields, "lease_id")?
        .map(|id| Uuid::parse_str(id).map_or_else(|_| id.to_owned(), |id| id.to_string()));
    let fencing = optional_i64(fields, "fencing")?;
    match (&lease_id, fencing) {
        (None, None) => {}
        (Some(lease_id), Some(fencing)) if Uuid::parse_str(lease_id).is_ok() && fencing >= 1 => {}
        _ => {
            return Err(wrong_field(
                "lease_id",
                "and `fencing` must be given together, as the claim returned them",
            ));
        }
    }
    stage_remote(
        connection,
        context,
        &operation_id,
        kind,
        None,
        Some(parent_id),
        subject.to_owned(),
        body.to_owned(),
        allow_queue,
        lease_id,
        fencing,
        staged,
        &[],
    )
}

/// Validate and stage a remote resolution. The body is a bounded optional note;
/// `evidence` is the explicit reference list already checked against this
/// client's journal (S5-R5). An empty list keeps F-027's normal resolution.
pub fn resolve_remote(
    connection: &mut Connection,
    context: &Context,
    fields: &Map<String, Value>,
    evidence: &[attachments::EvidenceRef],
) -> Result<RemoteMessage, ErrorBody> {
    reject_unknown(fields, RESOLVE_FIELDS)?;
    let _ = optional_bool(fields, "allow_queue")?;
    let operation_id = operation_id(fields)?;
    let parent_id = operation_id_from(fields, "parent_id")?;
    let body = optional_string(fields, "body")?.unwrap_or_default();
    bound_text(body, MAX_BODY)?;
    if optional_bool(fields, "requires_response")?.unwrap_or(false) {
        return Err(wrong_field("requires_response", "is only for a question"));
    }
    let allow_queue = optional_bool(fields, "allow_queue")?.unwrap_or(false);
    stage_remote(
        connection,
        context,
        &operation_id,
        threads::RESOLUTION,
        None,
        Some(parent_id),
        String::new(),
        body.to_owned(),
        allow_queue,
        None,
        None,
        &[],
        evidence,
    )
}

#[allow(clippy::too_many_arguments)] // The staged fields mirror the route body exactly.
fn stage_remote(
    connection: &mut Connection,
    context: &Context,
    operation_id: &str,
    kind: &str,
    recipient: Option<String>,
    reply_to: Option<String>,
    subject: String,
    body: String,
    allow_queue: bool,
    lease_id: Option<String>,
    fencing: Option<i64>,
    staged: &[ManifestEntry],
    evidence: &[attachments::EvidenceRef],
) -> Result<RemoteMessage, ErrorBody> {
    let remote_channel_id = context
        .remote_channel_id
        .clone()
        .ok_or_else(ErrorBody::unsupported_remote)?;
    let mut payload = json!({
        "kind": kind,
        "recipient": recipient,
        "reply_to": reply_to,
        "subject": subject,
        "body": body,
    });
    if let Some(lease_id) = &lease_id {
        payload["lease_id"] = json!(lease_id);
        payload["fencing"] = json!(fencing.unwrap_or(1));
    }
    if !evidence.is_empty() {
        payload["evidence"] = attachments::evidence_json(evidence);
    }
    let payload = payload.to_string();
    let transaction = connection.transaction().map_err(|_| journal_error())?;
    // A client that observed the channel archived refuses a new send before any
    // outbox write. The server is still the authority; this is the local
    // fail-closed copy of the same rule (F-040).
    let observed: Option<String> = transaction
        .query_row(
            "SELECT observed_state FROM channels WHERE channel_id = ?1",
            params![&context.channel_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| journal_error())?;
    if observed.as_deref() == Some("archived") {
        return Err(ErrorBody::channel_not_open());
    }
    let existing: Option<(String, String, bool, Option<String>, String)> = transaction
        .query_row(
            "SELECT message_id, digest, allow_queue, payload, staged_files FROM outbox
             WHERE channel_id = ?1 AND sender_agent_id = ?2 AND operation_id = ?3",
            params![&context.channel_id, &context.agent_id, operation_id],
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
    let digest_as = |message_id: &str| {
        let base = remote_digest(
            message_id,
            kind,
            recipient.as_deref(),
            reply_to.as_deref(),
            &subject,
            &body,
        );
        let base = match (&lease_id, fencing) {
            (Some(lease_id), Some(fencing)) => {
                crate::server::messages::lease_digest(&base, lease_id, fencing)
            }
            _ => base,
        };
        let base = attachments::evidence_digest(&base, evidence);
        attachments::outbox_digest(&base, staged)
    };
    if let Some((message_id, stored_digest, stored_allow_queue, stored_payload, stored_files)) =
        existing
    {
        if stored_digest != digest_as(&message_id) {
            return Err(operation_conflict());
        }
        let stored_manifest = manifest_from_json(&stored_files);
        transaction.commit().map_err(|_| journal_error())?;
        return Ok(RemoteMessage {
            channel_id: context.channel_id.clone(),
            remote_channel_id,
            message_id,
            operation_id: operation_id.to_owned(),
            generation: context.generation,
            kind: kind.to_owned(),
            recipient,
            reply_to,
            subject,
            body,
            // A repeated operation keeps the consent recorded on the first
            // send; a later retry cannot silently turn a plain send into a
            // queued one.
            allow_queue: stored_allow_queue,
            lease_id: lease_id.clone(),
            fencing,
            attachments: stored_manifest,
            evidence: evidence.to_vec(),
            payload: stored_payload.unwrap_or(payload),
        });
    }

    if let Some(waiting) = set_aside(&transaction, context, operation_id)? {
        return Err(if waiting.digest == digest_as(&waiting.message_id) {
            send_held(&waiting)
        } else {
            operation_conflict()
        });
    }

    // Commands such as resubmit and discard name a send by this ID alone, and so
    // does the queue. It may therefore stand for one send on this computer.
    if operation_in_use(&transaction, operation_id)? {
        return Err(operation_conflict());
    }

    if let Some(parent) = &reply_to
        && attachments::message_thread(&transaction, &context.channel_id, parent)?.is_none()
        && is_held(&transaction, &context.channel_id, parent)?
    {
        return Err(ErrorBody::new(
            "invalid_parent",
            false,
            "The message this answers was not sent and waits for a person. Answer it once it was sent.",
        ));
    }

    let message_id = Uuid::new_v4().to_string();
    let digest = digest_as(&message_id);
    let staged_files = attachments::staged_files(staged);
    if !staged.is_empty() {
        spool::stage_rows(
            &transaction,
            staged,
            &context.channel_id,
            context.profile_id.as_deref(),
        )
        .map_err(|_| local_record_failed())?;
    }
    transaction
        .execute(
            &format!(
                "INSERT INTO outbox
             (rowid, channel_id, sender_agent_id, operation_id, message_id, generation,
              digest, staged_files, state, allow_queue, queued_at, expires_at,
              payload, created_at, updated_at)
             VALUES ({NEXT_PLACE}, ?1, ?2, ?3, ?4, ?5, ?6, ?7, 'queued', ?8,
                     CASE WHEN ?8 = 1
                          THEN strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
                          ELSE NULL END,
                     CASE WHEN ?8 = 1
                          THEN strftime('%Y-%m-%dT%H:%M:%SZ', 'now', ?9)
                          ELSE NULL END,
                     ?10,
                     strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
                     strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))"
            ),
            params![
                &context.channel_id,
                &context.agent_id,
                operation_id,
                &message_id,
                context.generation,
                digest,
                staged_files,
                allow_queue as i64,
                format!("+{QUEUE_EXPIRY_HOURS} hours"),
                &payload,
            ],
        )
        .map_err(|_| journal_error())?;
    for entry in staged {
        transaction
            .execute(
                "INSERT INTO upload_progress
                 (channel_id, sender_agent_id, operation_id, manifest_index, upload_id,
                  spool_id, name, size_bytes, sha256, offset, state, expires_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, NULL, ?5, ?6, ?7, ?8, 0, 'reserved', NULL,
                         strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))",
                params![
                    &context.channel_id,
                    &context.agent_id,
                    operation_id,
                    entry.index as i64,
                    &entry.spool_id,
                    &entry.name,
                    entry.size_bytes as i64,
                    &entry.sha256,
                ],
            )
            .map_err(|_| local_record_failed())?;
    }
    transaction.commit().map_err(|_| journal_error())?;
    Ok(RemoteMessage {
        channel_id: context.channel_id.clone(),
        remote_channel_id,
        message_id,
        operation_id: operation_id.to_owned(),
        generation: context.generation,
        kind: kind.to_owned(),
        recipient,
        reply_to,
        subject,
        body,
        allow_queue,
        lease_id,
        fencing,
        attachments: staged.to_vec(),
        evidence: evidence.to_vec(),
        payload,
    })
}

/// Parse the ordered manifest stored on an outbox row. A malformed value is
/// treated as an empty manifest; the server receipt still settles the row.
fn manifest_from_json(value: &str) -> Vec<ManifestEntry> {
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(value) else {
        return Vec::new();
    };
    items
        .into_iter()
        .filter_map(|item| {
            Some(ManifestEntry::new(
                item.get("spool_id")?.as_str()?.to_owned(),
                item.get("index")?.as_u64()? as u32,
                item.get("name")?.as_str()?.to_owned(),
                item.get("size_bytes")?.as_u64()?,
                item.get("sha256")?.as_str()?.to_owned(),
            ))
        })
        .collect()
}

/// One queued operation with unfinished uploads. The daemon resumes these
/// while the profile is signed in, after a restart or a broken link (S5-R2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingUploadOperation {
    pub channel_id: String,
    pub sender_agent_id: String,
    pub operation_id: String,
    pub message_id: String,
    pub generation: i64,
    pub profile_id: String,
    pub remote_channel_id: String,
}

pub fn pending_upload_operations(
    connection: &Connection,
) -> Result<Vec<PendingUploadOperation>, ErrorBody> {
    let mut statement = connection
        .prepare_cached(
            "SELECT o.channel_id, o.sender_agent_id, o.operation_id, o.message_id,
                    o.generation, c.profile_id, c.remote_channel_id
             FROM outbox o
             JOIN channels c ON c.channel_id = o.channel_id
             WHERE (o.state = 'queued'
                    OR (o.state = 'uncertain' AND EXISTS (
                        SELECT 1 FROM upload_progress up
                        WHERE up.channel_id = o.channel_id
                          AND up.sender_agent_id = o.sender_agent_id
                          AND up.operation_id = o.operation_id
                          AND (up.state IN ('reserved','uploading')
                               OR up.upload_id IS NULL))))
               AND EXISTS (
                   SELECT 1 FROM upload_progress up
                   WHERE up.channel_id = o.channel_id
                     AND up.sender_agent_id = o.sender_agent_id
                     AND up.operation_id = o.operation_id)
             ORDER BY o.rowid",
        )
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map([], |row| {
            Ok(PendingUploadOperation {
                channel_id: row.get(0)?,
                sender_agent_id: row.get(1)?,
                operation_id: row.get(2)?,
                message_id: row.get(3)?,
                generation: row.get(4)?,
                profile_id: row.get(5)?,
                remote_channel_id: row.get(6)?,
            })
        })
        .map_err(|_| journal_error())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|_| journal_error())
}

/// One durable client-side upload offset (F-029).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UploadProgress {
    pub manifest_index: i64,
    pub spool_id: String,
    pub name: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub upload_id: Option<String>,
    pub offset: u64,
    pub state: String,
    pub expires_at: Option<String>,
}

/// Load the ordered upload progress of one operation. The rows are created with
/// the outbox commit and advanced one chunk at a time.
pub fn upload_progress_rows(
    connection: &Connection,
    channel_id: &str,
    agent_id: &str,
    operation_id: &str,
) -> Result<Vec<UploadProgress>, ErrorBody> {
    let mut statement = connection
        .prepare(
            "SELECT manifest_index, spool_id, name, size_bytes, sha256, upload_id,
                    offset, state, expires_at
             FROM upload_progress
             WHERE channel_id = ?1 AND sender_agent_id = ?2 AND operation_id = ?3
             ORDER BY manifest_index",
        )
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map(params![channel_id, agent_id, operation_id], |row| {
            Ok(UploadProgress {
                manifest_index: row.get(0)?,
                spool_id: row.get(1)?,
                name: row.get(2)?,
                size_bytes: row.get::<_, i64>(3)? as u64,
                sha256: row.get(4)?,
                upload_id: row.get(5)?,
                offset: row.get::<_, i64>(6)? as u64,
                state: row.get(7)?,
                expires_at: row.get(8)?,
            })
        })
        .map_err(|_| journal_error())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|_| journal_error())
}

/// Persist one reserved upload id and the server-reported offset. The state is
/// `uploading` until completion.
#[allow(clippy::too_many_arguments)] // One manifest entry is explicit.
pub fn reserve_progress(
    connection: &Connection,
    channel_id: &str,
    agent_id: &str,
    operation_id: &str,
    manifest_index: i64,
    upload_id: &str,
    offset: u64,
    expires_at: Option<&str>,
) -> Result<(), ErrorBody> {
    connection
        .execute(
            "UPDATE upload_progress
             SET upload_id = ?5, offset = ?6, state = 'uploading', expires_at = ?7,
                 updated_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
             WHERE channel_id = ?1 AND sender_agent_id = ?2 AND operation_id = ?3
               AND manifest_index = ?4",
            params![
                channel_id,
                agent_id,
                operation_id,
                manifest_index,
                upload_id,
                offset as i64,
                expires_at,
            ],
        )
        .map_err(|_| journal_error())?;
    Ok(())
}

/// Persist the durable offset after an accepted chunk.
pub fn advance_progress(
    connection: &Connection,
    channel_id: &str,
    agent_id: &str,
    operation_id: &str,
    manifest_index: i64,
    offset: u64,
) -> Result<(), ErrorBody> {
    connection
        .execute(
            "UPDATE upload_progress
             SET offset = ?5, state = 'uploading',
                 updated_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
             WHERE channel_id = ?1 AND sender_agent_id = ?2 AND operation_id = ?3
               AND manifest_index = ?4",
            params![
                channel_id,
                agent_id,
                operation_id,
                manifest_index,
                offset as i64
            ],
        )
        .map_err(|_| journal_error())?;
    Ok(())
}

/// Reset one manifest entry after the server reported its reservation expired.
/// The next reservation replays the same operation and index at offset zero, so
/// the entry keeps its identity while the offset and stage restart.
pub fn reset_progress(
    connection: &Connection,
    channel_id: &str,
    agent_id: &str,
    operation_id: &str,
    manifest_index: i64,
) -> Result<(), ErrorBody> {
    connection
        .execute(
            "UPDATE upload_progress
             SET upload_id = NULL, offset = 0, state = 'reserved', expires_at = NULL,
                 updated_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
             WHERE channel_id = ?1 AND sender_agent_id = ?2 AND operation_id = ?3
               AND manifest_index = ?4",
            params![channel_id, agent_id, operation_id, manifest_index],
        )
        .map_err(|_| journal_error())?;
    Ok(())
}

/// Whether the outbox row of one operation has already expired or failed. An
/// expired row is never re-reserved: its spool copy and progress are released
/// and the send fails (S5-R4).
pub fn queue_expired(connection: &Connection, operation_id: &str) -> Result<bool, ErrorBody> {
    let expired: Option<i64> = connection
        .query_row(
            "SELECT CASE
                 WHEN state = 'failed' THEN 1
                 WHEN expires_at IS NULL THEN 0
                 WHEN expires_at <= strftime('%Y-%m-%dT%H:%M:%SZ', 'now') THEN 1
                 ELSE 0
             END
             FROM outbox WHERE operation_id = ?1",
            params![operation_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| journal_error())?;
    // A missing row cannot be re-reserved either.
    Ok(expired != Some(0))
}

/// Record that the server holds one whole file. The other files of the message
/// keep their own state: a message is published only when all of them are here.
pub fn complete_progress(
    connection: &Connection,
    channel_id: &str,
    agent_id: &str,
    operation_id: &str,
    manifest_index: i64,
) -> Result<(), ErrorBody> {
    connection
        .execute(
            "UPDATE upload_progress
             SET state = 'complete', offset = size_bytes,
                 updated_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
             WHERE channel_id = ?1 AND sender_agent_id = ?2 AND operation_id = ?3
               AND manifest_index = ?4",
            params![channel_id, agent_id, operation_id, manifest_index],
        )
        .map_err(|_| journal_error())?;
    Ok(())
}

/// Remove the progress rows after an accepted publish; the spool copies are
/// deleted separately by the service.
pub fn clear_progress(
    connection: &Connection,
    channel_id: &str,
    agent_id: &str,
    operation_id: &str,
) -> Result<(), ErrorBody> {
    connection
        .execute(
            "DELETE FROM upload_progress
             WHERE channel_id = ?1 AND sender_agent_id = ?2 AND operation_id = ?3",
            params![channel_id, agent_id, operation_id],
        )
        .map_err(|_| journal_error())?;
    Ok(())
}

/// Record the server sequence after an accepted remote send. The stored replay
/// payload is cleared: delivery has settled the row, so a second plaintext copy
/// of the subject and body is no longer needed. If a concurrent channel-scoped
/// hold (`detach --keep-held`, `account-leave`, `leave`, `restore`, tombstone)
/// moved this in-flight operation into `held_drafts` while it was publishing,
/// atomically reconcile it back into `outbox` as `accepted` so receipts stay
/// accurate and plaintext/spool copies are not stranded (LC41D-004).
pub fn mark_accepted(
    connection: &Connection,
    channel_id: &str,
    agent_id: &str,
    operation_id: &str,
    remote_seq: i64,
) -> Result<(), ErrorBody> {
    let updated = connection
        .execute(
            "UPDATE outbox
             SET state = 'accepted', remote_seq = ?4, result = NULL,
                 uncertain_since = NULL, payload = NULL,
                 updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             WHERE channel_id = ?1 AND sender_agent_id = ?2 AND operation_id = ?3",
            params![channel_id, agent_id, operation_id, remote_seq],
        )
        .map_err(|_| journal_error())?;
    if updated > 0 {
        return Ok(());
    }
    connection
        .execute_batch("SAVEPOINT mark_accepted_held")
        .map_err(|_| journal_error())?;
    let reconcile = (|| -> Result<(), ErrorBody> {
        let held: Option<(Option<i64>, String, i64, String)> = connection
            .query_row(
                "DELETE FROM held_drafts
                 WHERE channel_id = ?1 AND sender_agent_id = ?2 AND operation_id = ?3
                 RETURNING rowid, message_id, generation, digest",
                params![channel_id, agent_id, operation_id],
                |row| Ok((Some(row.get(0)?), row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()
            .map_err(|_| journal_error())?;
        // Also reconcile rows concurrently moved to `sync_quarantine` by
        // `quarantine_rows` (LC42-001).
        let moved = match held {
            Some(row) => Some(row),
            None => connection
                .query_row(
                    "DELETE FROM sync_quarantine
                     WHERE channel_id = ?1 AND sender_agent_id = ?2 AND operation_id = ?3
                     RETURNING message_id, generation, digest",
                    params![channel_id, agent_id, operation_id],
                    |row| Ok((None, row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()
                .map_err(|_| journal_error())?,
        };
        if let Some((place, message_id, generation, digest)) = moved {
            let insert_sql = format!(
                "INSERT INTO outbox
                 (rowid, channel_id, sender_agent_id, operation_id, message_id, generation,
                  digest, staged_files, state, allow_queue, remote_seq, result,
                  created_at, updated_at)
                 VALUES (COALESCE(?8, {NEXT_PLACE}), ?1, ?2, ?3, ?4, ?5, ?6, '[]', 'accepted', 1, ?7, NULL,
                         strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                         strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
                 ON CONFLICT (channel_id, sender_agent_id, operation_id) DO UPDATE
                 SET state = 'accepted', remote_seq = excluded.remote_seq, result = NULL,
                     uncertain_since = NULL, payload = NULL, updated_at = excluded.updated_at"
            );
            connection
                .execute(
                    &insert_sql,
                    params![
                        channel_id,
                        agent_id,
                        operation_id,
                        message_id,
                        generation,
                        digest,
                        remote_seq,
                        place,
                    ],
                )
                .map_err(|_| journal_error())?;
        }
        Ok(())
    })();
    match reconcile {
        Ok(()) => {
            connection
                .execute_batch("RELEASE SAVEPOINT mark_accepted_held")
                .map_err(|_| journal_error())?;
            Ok(())
        }
        Err(error) => {
            let _ = connection.execute_batch(
                "ROLLBACK TO SAVEPOINT mark_accepted_held; RELEASE SAVEPOINT mark_accepted_held",
            );
            Err(error)
        }
    }
}

/// Record a non-accepted outbox state. `uncertain` records when the outcome
/// became unknown; `failed` stores the server error code without any message
/// content and clears the replay payload, because a failed row is never
/// replayed or resubmitted. A queued row keeps its consent, expiry and payload.
/// An accepted row stays accepted: the server has the message.
pub fn mark_state(
    connection: &Connection,
    channel_id: &str,
    agent_id: &str,
    operation_id: &str,
    state: &str,
    detail: Option<&str>,
) -> Result<(), ErrorBody> {
    let updated = connection
        .execute(
            "UPDATE outbox
             SET state = ?4, result = ?5,
                 payload = CASE WHEN ?4 = 'failed' THEN NULL ELSE payload END,
                 staged_files = CASE WHEN ?4 = 'failed' THEN '[]' ELSE staged_files END,
                 uncertain_since = CASE WHEN ?4 = 'uncertain'
                     THEN strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
                     ELSE NULL END,
                 updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             WHERE channel_id = ?1 AND sender_agent_id = ?2 AND operation_id = ?3
               AND state != 'accepted'",
            params![channel_id, agent_id, operation_id, state, detail],
        )
        .map_err(|_| journal_error())?;
    if updated == 0 && state == "uncertain" {
        // Reconcile delivery doubt when a concurrent channel-scoped hold or
        // regression quarantine already moved the in-flight row (LC41D-004,
        // LC42-001).
        let held_updated = connection
            .execute(
                "UPDATE held_drafts
                 SET may_have_arrived = 1
                 WHERE channel_id = ?1 AND sender_agent_id = ?2 AND operation_id = ?3",
                params![channel_id, agent_id, operation_id],
            )
            .map_err(|_| journal_error())?;
        if held_updated == 0 {
            connection
                .execute(
                    "UPDATE sync_quarantine
                     SET may_have_arrived = 1
                     WHERE channel_id = ?1 AND sender_agent_id = ?2 AND operation_id = ?3",
                    params![channel_id, agent_id, operation_id],
                )
                .map_err(|_| journal_error())?;
        }
    }
    Ok(())
}

/// Record that the server refused a send, or could not be asked. One in doubt
/// stays so: an earlier attempt may have arrived, and only its receipt tells.
/// Returns whether that receipt is still to be asked for.
pub fn mark_refused(
    connection: &Connection,
    channel_id: &str,
    agent_id: &str,
    operation_id: &str,
    code: &str,
) -> Result<bool, ErrorBody> {
    let waiting = waiting_upload(connection, channel_id, agent_id, operation_id)?;
    if waiting.is_some_and(|waiting| waiting.uncertain) {
        return Ok(true);
    }
    let in_doubt = waiting.is_some_and(|waiting| waiting.may_have_arrived);
    let (state, code) = if in_doubt {
        ("uncertain", "uncertain_outcome")
    } else {
        ("failed", code)
    };
    mark_state(
        connection,
        channel_id,
        agent_id,
        operation_id,
        state,
        Some(code),
    )?;
    Ok(in_doubt)
}

/// Record that a send got no answer in time, unless it was settled meanwhile.
pub fn mark_unanswered(
    connection: &Connection,
    channel_id: &str,
    agent_id: &str,
    operation_id: &str,
) -> Result<(), ErrorBody> {
    let updated = connection
        .execute(
            "UPDATE outbox
             SET state = 'uncertain', result = 'uncertain_outcome',
                 uncertain_since = strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
                 updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             WHERE channel_id = ?1 AND sender_agent_id = ?2 AND operation_id = ?3
               AND (state = 'queued' OR (state = 'failed' AND result = 'queue_expired'))",
            params![channel_id, agent_id, operation_id],
        )
        .map_err(|_| journal_error())?;
    if updated == 0 {
        let held_updated = connection
            .execute(
                "UPDATE held_drafts
                 SET may_have_arrived = 1
                 WHERE channel_id = ?1 AND sender_agent_id = ?2 AND operation_id = ?3",
                params![channel_id, agent_id, operation_id],
            )
            .map_err(|_| journal_error())?;
        if held_updated == 0 {
            connection
                .execute(
                    "UPDATE sync_quarantine
                     SET may_have_arrived = 1
                     WHERE channel_id = ?1 AND sender_agent_id = ?2 AND operation_id = ?3",
                    params![channel_id, agent_id, operation_id],
                )
                .map_err(|_| journal_error())?;
        }
    }
    Ok(())
}

/// A send that still waits for its files.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WaitingUpload {
    /// Its sender agreed to have it queued.
    pub allow_queue: bool,
    /// It was sent once without an answer, so only its receipt may settle it.
    pub uncertain: bool,
    /// An earlier run of the service may have sent it.
    pub may_have_arrived: bool,
}

/// `None` means the send was discarded, held or settled.
pub fn waiting_upload(
    connection: &Connection,
    channel_id: &str,
    agent_id: &str,
    operation_id: &str,
) -> Result<Option<WaitingUpload>, ErrorBody> {
    connection
        .query_row(
            "SELECT allow_queue, state = 'uncertain',
                    may_have_arrived = 1 AND NOT EXISTS(
                        SELECT 1 FROM upload_progress up
                        WHERE up.channel_id = outbox.channel_id
                          AND up.sender_agent_id = outbox.sender_agent_id
                          AND up.operation_id = outbox.operation_id
                          AND (up.state <> 'complete' OR up.upload_id IS NULL))
             FROM outbox
             WHERE channel_id = ?1 AND sender_agent_id = ?2 AND operation_id = ?3
               AND state IN ('queued', 'uncertain')",
            params![channel_id, agent_id, operation_id],
            |row| {
                Ok(WaitingUpload {
                    allow_queue: row.get(0)?,
                    uncertain: row.get(1)?,
                    may_have_arrived: row.get(2)?,
                })
            },
        )
        .optional()
        .map_err(|_| journal_error())
}

/// The current outbox state for one operation, or `None` when unknown.
pub fn outbox_state(
    connection: &Connection,
    context: &Context,
    operation_id: &str,
) -> Result<Option<String>, ErrorBody> {
    connection
        .query_row(
            "SELECT state FROM outbox
             WHERE channel_id = ?1 AND sender_agent_id = ?2 AND operation_id = ?3",
            params![&context.channel_id, &context.agent_id, operation_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| journal_error())
}

/// The message one of this agent's own operations sent.
pub fn sent_message_id(
    connection: &Connection,
    context: &Context,
    operation_id: &str,
) -> Result<String, ErrorBody> {
    connection
        .query_row(
            "SELECT message_id FROM outbox
             WHERE channel_id = ?1 AND sender_agent_id = ?2 AND operation_id = ?3",
            params![&context.channel_id, &context.agent_id, operation_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| journal_error())?
        .ok_or_else(unknown_receipt)
}

/// A send of this agent that left the queue and waits for a person to decide.
struct SetAside {
    operation_id: String,
    message_id: String,
    generation: i64,
    digest: String,
    state: String,
    reason: String,
}

fn set_aside(
    connection: &Connection,
    context: &Context,
    operation_id: &str,
) -> Result<Option<SetAside>, ErrorBody> {
    connection
        .query_row(
            "SELECT operation_id, message_id, generation, digest, 'held', reason
             FROM held_drafts
             WHERE channel_id = ?1 AND sender_agent_id = ?2 AND operation_id = ?3
             UNION ALL
             SELECT operation_id, message_id, generation, digest, 'quarantined', reason
             FROM sync_quarantine
             WHERE channel_id = ?1 AND sender_agent_id = ?2 AND operation_id = ?3
             LIMIT 1",
            params![&context.channel_id, &context.agent_id, operation_id],
            |row| {
                Ok(SetAside {
                    operation_id: row.get(0)?,
                    message_id: row.get(1)?,
                    generation: row.get(2)?,
                    digest: row.get(3)?,
                    state: row.get(4)?,
                    reason: row.get(5)?,
                })
            },
        )
        .optional()
        .map_err(|_| journal_error())
}

fn send_held(waiting: &SetAside) -> ErrorBody {
    ErrorBody::new(
        "send_held",
        false,
        "This message was not sent and waits for a person, who sends it with `postquay queue resubmit OPERATION_ID` or drops it with `postquay queue discard OPERATION_ID`. Do not send it again with another ID.",
    )
    .with_details(json!({
        "operation_id": waiting.operation_id,
        "message_id": waiting.message_id,
        "state": waiting.state,
        "reason": waiting.reason,
    }))
}

/// The place of a new message behind all others that were sent or set aside. A
/// message keeps its place when it moves between the two tables.
const NEXT_PLACE: &str = "(SELECT 1 + MAX(
     (SELECT COALESCE(MAX(rowid), 0) FROM outbox),
     (SELECT COALESCE(MAX(rowid), 0) FROM held_drafts)))";

const OPERATION_IN_USE: &str = "SELECT EXISTS(SELECT 1 FROM outbox WHERE operation_id = ?1)
     OR EXISTS(SELECT 1 FROM held_drafts WHERE operation_id = ?1)
     OR EXISTS(SELECT 1 FROM sync_quarantine WHERE operation_id = ?1)";

fn is_held(connection: &Connection, channel_id: &str, message_id: &str) -> Result<bool, ErrorBody> {
    connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM held_drafts WHERE channel_id = ?1 AND message_id = ?2)",
            params![channel_id, message_id],
            |row| row.get(0),
        )
        .map_err(|_| journal_error())
}

/// Whether any send on this computer, in any channel, has used this ID.
fn operation_in_use(connection: &Connection, operation_id: &str) -> Result<bool, ErrorBody> {
    connection
        .query_row(OPERATION_IN_USE, params![operation_id], |row| row.get(0))
        .map_err(|_| journal_error())
}

/// One queued or uncertain row, joined with the channel and profile it belongs
/// to. `payload` is kept private for replay and never returned by a listing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueueEntry {
    pub channel_id: String,
    pub remote_channel_id: String,
    pub profile_id: String,
    pub sender_agent_id: String,
    pub operation_id: String,
    pub message_id: String,
    /// The conversation it belongs to, see [`name_threads`].
    pub thread_id: String,
    pub generation: i64,
    pub digest: String,
    pub staged_files: String,
    pub payload: Option<String>,
    pub allow_queue: bool,
    pub state: String,
    pub queued_at: Option<String>,
    pub expires_at: Option<String>,
    pub uncertain_since: Option<String>,
    pub remote_seq: Option<i64>,
}

impl QueueEntry {
    /// Its time to be sent is over. Only its receipt still matters.
    pub fn is_expired(&self) -> bool {
        let now = crate::server::events::rfc3339_utc(std::time::SystemTime::now());
        self.expires_at.as_ref().is_some_and(|at| *at <= now)
    }
}

/// Every queued or uncertain row for one profile, in the order they were queued.
/// `created_at` has whole seconds and follows the clock, so it cannot tell. Reconciliation reads this on
/// the service thread; the worker only receives the validated payload.
pub fn reconciliation_entries(
    connection: &Connection,
    profile_id: &str,
) -> Result<Vec<QueueEntry>, ErrorBody> {
    let mut statement = connection
        .prepare(
            "SELECT o.channel_id, c.remote_channel_id, c.profile_id,
                    o.sender_agent_id, o.operation_id, o.message_id, o.generation,
                    o.digest, o.staged_files, o.payload, o.allow_queue, o.state,
                    o.queued_at, o.expires_at, o.uncertain_since, o.remote_seq
             FROM outbox o
             JOIN channels c ON c.channel_id = o.channel_id
             WHERE c.profile_id = ?1 AND o.state IN ('queued','uncertain')
             ORDER BY o.rowid",
        )
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map(params![profile_id], |row| {
            Ok(QueueEntry {
                channel_id: row.get(0)?,
                remote_channel_id: row.get(1)?,
                profile_id: row.get(2)?,
                sender_agent_id: row.get(3)?,
                operation_id: row.get(4)?,
                message_id: row.get(5)?,
                thread_id: String::new(),
                generation: row.get(6)?,
                digest: row.get(7)?,
                staged_files: row.get(8)?,
                payload: row.get(9)?,
                allow_queue: row.get::<_, i64>(10)? != 0,
                state: row.get(11)?,
                queued_at: row.get(12)?,
                expires_at: row.get(13)?,
                uncertain_since: row.get(14)?,
                remote_seq: row.get(15)?,
            })
        })
        .map_err(|_| journal_error())?;
    let mut entries = rows
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| journal_error())?;
    name_threads(connection, &mut entries)?;
    Ok(entries)
}

/// Profiles that have at least one queued or uncertain row, used to schedule
/// the first reconciliation pass after readiness.
pub fn profiles_with_queue(connection: &Connection) -> Result<Vec<String>, ErrorBody> {
    let mut statement = connection
        .prepare(
            "SELECT DISTINCT c.profile_id
             FROM outbox o
             JOIN channels c ON c.channel_id = o.channel_id
             WHERE o.state IN ('queued','uncertain')
               AND c.profile_id IS NOT NULL
             ORDER BY c.profile_id",
        )
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|_| journal_error())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|_| journal_error())
}

/// Every channel that still holds queued, uncertain or held rows. A tombstone
/// probe runs for each before any replay (F-042, S7-R8).
pub fn channels_with_pending(connection: &Connection) -> Result<Vec<String>, ErrorBody> {
    let mut statement = connection
        .prepare(
            "SELECT DISTINCT channel_id FROM (
                 SELECT channel_id FROM outbox WHERE state IN ('queued','uncertain')
                 UNION SELECT channel_id FROM held_drafts
             ) ORDER BY channel_id",
        )
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|_| journal_error())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|_| journal_error())
}

/// Say which conversation each of these rows belongs to. They are in the order
/// of the queue. A reply may answer a message that itself still waits, and is
/// therefore not among the messages yet.
fn name_threads(connection: &Connection, entries: &mut [QueueEntry]) -> Result<(), ErrorBody> {
    let mut waiting: HashMap<String, String> = HashMap::new();
    for entry in entries {
        entry.thread_id = match reply_to(entry.payload.as_deref()) {
            None => entry.message_id.clone(),
            Some(parent) => thread_of(connection, &entry.channel_id, parent, &waiting)?,
        };
        waiting.insert(entry.message_id.clone(), entry.thread_id.clone());
    }
    Ok(())
}

/// What a stored message that was not sent yet answers.
fn reply_to(payload: Option<&str>) -> Option<String> {
    let payload: Value = serde_json::from_str(payload?).ok()?;
    payload["reply_to"].as_str().map(str::to_owned)
}

fn thread_of(
    connection: &Connection,
    channel_id: &str,
    parent: String,
    waiting: &HashMap<String, String>,
) -> Result<String, ErrorBody> {
    let mut parent = parent;
    loop {
        if let Some(thread_id) = waiting.get(&parent) {
            return Ok(thread_id.clone());
        }
        if let Some(thread_id) = attachments::message_thread(connection, channel_id, &parent)? {
            return Ok(thread_id);
        }
        // It may be set aside, and answer another one in turn.
        let held: Option<String> = connection
            .query_row(
                "SELECT payload FROM held_drafts WHERE channel_id = ?1 AND message_id = ?2",
                params![channel_id, &parent],
                |row| row.get(0),
            )
            .optional()
            .map_err(|_| journal_error())?;
        match reply_to(held.as_deref()) {
            Some(older) if older != parent => parent = older,
            _ => return Ok(parent),
        }
    }
}

/// Whether an older message of the same conversation still waits to be sent. A
/// younger one must not overtake it: the server refuses a reply to a thread
/// that is resolved, or to a message it does not have. One whose sender waits
/// for the answer does not count, since the sender learns what became of it.
/// `parent` is what the operation answers, when it is not stored yet.
pub fn waits_behind(
    connection: &Connection,
    channel_id: &str,
    operation_id: &str,
    parent: Option<&str>,
) -> Result<bool, ErrorBody> {
    let mut entries = channel_queue_entries(connection, channel_id)?;
    let own = entries
        .iter()
        .position(|entry| entry.operation_id == operation_id);
    let thread_id = match (own, parent) {
        (Some(own), _) => {
            entries.truncate(own + 1);
            entries.pop().expect("the own row").thread_id
        }
        (None, Some(parent)) => {
            let waiting = entries
                .iter()
                .map(|entry| (entry.message_id.clone(), entry.thread_id.clone()))
                .collect();
            thread_of(connection, channel_id, parent.to_owned(), &waiting)?
        }
        (None, None) => return Ok(false),
    };
    Ok(entries.iter().any(|entry| {
        entry.thread_id == thread_id && (entry.allow_queue || entry.staged_files != "[]")
    }))
}

/// Resolve `(channel_id, sender_agent_id, message_id)` for an operation ID
/// across `outbox`, `held_drafts`, and `sync_quarantine` so `QueueReconcile`
/// can reconcile rows moved concurrently by a channel-scoped hold or
/// regression quarantine (LC42-001 / LC42D-001 / SC42-003).
pub fn operation_target(
    connection: &Connection,
    operation_id: &str,
) -> Result<Option<(String, String, String)>, ErrorBody> {
    for table in ["outbox", "held_drafts", "sync_quarantine"] {
        let found: Option<(String, String, String)> = connection
            .query_row(
                &format!(
                    "SELECT channel_id, sender_agent_id, message_id
                     FROM {table}
                     WHERE operation_id = ?1
                     LIMIT 1"
                ),
                params![operation_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(|_| journal_error())?;
        if found.is_some() {
            return Ok(found);
        }
    }
    Ok(None)
}

/// One stored queued or uncertain row by operation ID, or `None`.
pub fn queue_entry(
    connection: &Connection,
    operation_id: &str,
) -> Result<Option<QueueEntry>, ErrorBody> {
    connection
        .query_row(
            "SELECT o.channel_id, c.remote_channel_id, c.profile_id,
                    o.sender_agent_id, o.operation_id, o.message_id, o.generation,
                    o.digest, o.staged_files, o.payload, o.allow_queue, o.state,
                    o.queued_at, o.expires_at, o.uncertain_since, o.remote_seq
             FROM outbox o
             JOIN channels c ON c.channel_id = o.channel_id
             WHERE o.operation_id = ?1",
            params![operation_id],
            |row| {
                Ok(QueueEntry {
                    channel_id: row.get(0)?,
                    remote_channel_id: row.get(1)?,
                    profile_id: row.get(2)?,
                    sender_agent_id: row.get(3)?,
                    operation_id: row.get(4)?,
                    message_id: row.get(5)?,
                    thread_id: String::new(),
                    generation: row.get(6)?,
                    digest: row.get(7)?,
                    staged_files: row.get(8)?,
                    payload: row.get(9)?,
                    allow_queue: row.get::<_, i64>(10)? != 0,
                    state: row.get(11)?,
                    queued_at: row.get(12)?,
                    expires_at: row.get(13)?,
                    uncertain_since: row.get(14)?,
                    remote_seq: row.get(15)?,
                })
            },
        )
        .optional()
        .map_err(|_| journal_error())
}

/// The validated send fields kept for a replay. They are recovered from the
/// stored payload, never rebuilt from defaults.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplayFields {
    pub kind: String,
    pub recipient: Option<String>,
    pub reply_to: Option<String>,
    pub subject: String,
    pub body: String,
    pub evidence: Vec<attachments::EvidenceRef>,
    pub lease_id: Option<String>,
    pub fencing: Option<i64>,
}

/// How many files a queued message has. `None` when the row is damaged.
pub fn staged_file_count(entry: &QueueEntry) -> Option<usize> {
    serde_json::from_str::<Vec<Value>>(&entry.staged_files)
        .ok()
        .map(|files| files.len())
}

/// Recover the exact send fields of a queued row for a replay. Returns `None`
/// when the payload is missing, unparseable, lacks the fields required by its
/// kind, or no longer matches the recorded digest. A row without replay fields
/// is reconciled by receipt only and is never published with default content.
pub fn replay_fields(entry: &QueueEntry) -> Option<ReplayFields> {
    let value: Value = serde_json::from_str(entry.payload.as_deref()?).ok()?;
    let object = value.as_object()?;
    let kind = object.get("kind")?.as_str()?;
    let (recipient, reply_to) = match kind {
        threads::QUESTION => {
            let recipient = object.get("recipient")?.as_str()?;
            if !crate::names::is_valid_short_name(recipient)
                || object.get("reply_to").is_some_and(|value| !value.is_null())
            {
                return None;
            }
            (Some(recipient.to_owned()), None)
        }
        threads::STATUS => {
            if object
                .get("recipient")
                .is_some_and(|value| !value.is_null())
            {
                return None;
            }
            let reply_to = match object.get("reply_to") {
                None | Some(Value::Null) => None,
                Some(Value::String(value)) => {
                    Uuid::parse_str(value).ok()?;
                    Some(value.clone())
                }
                Some(_) => return None,
            };
            (None, reply_to)
        }
        threads::CLARIFICATION | threads::ACK | threads::ANSWER | threads::RESOLUTION => {
            let reply_to = object.get("reply_to")?.as_str()?;
            Uuid::parse_str(reply_to).ok()?;
            if object
                .get("recipient")
                .is_some_and(|value| !value.is_null())
            {
                return None;
            }
            (None, Some(reply_to.to_owned()))
        }
        _ => return None,
    };
    let subject = match object.get("subject") {
        Some(Value::String(text)) => text.clone(),
        Some(_) => return None,
        None => String::new(),
    };
    match kind {
        threads::QUESTION => {
            if subject.chars().count() > MAX_SUBJECT {
                return None;
            }
        }
        threads::STATUS => {
            if subject.chars().count() > threads::MAX_STATUS_MARKER {
                return None;
            }
        }
        _ => {
            if !subject.is_empty() {
                return None;
            }
        }
    }
    let body = object.get("body")?.as_str()?.to_owned();
    let evidence = match object.get("evidence") {
        None | Some(Value::Null) => Vec::new(),
        Some(value) => attachments::parse_evidence(value).ok()?,
    };
    if !evidence.is_empty() && kind != threads::RESOLUTION {
        return None;
    }
    let lease_id = match object.get("lease_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) if Uuid::parse_str(value).is_ok() => Some(value.clone()),
        Some(_) => return None,
    };
    let fencing = match object.get("fencing") {
        None | Some(Value::Null) => None,
        Some(Value::Number(value)) => match value.as_i64() {
            Some(fencing) if fencing >= 1 => Some(fencing),
            _ => return None,
        },
        Some(_) => return None,
    };
    match (&lease_id, fencing) {
        (None, None) | (Some(_), Some(_)) => {}
        _ => return None,
    }
    let base = remote_digest(
        &entry.message_id,
        kind,
        recipient.as_deref(),
        reply_to.as_deref(),
        &subject,
        &body,
    );
    let base = match (&lease_id, fencing) {
        (Some(lease_id), Some(fencing)) => {
            crate::server::messages::lease_digest(&base, lease_id, fencing)
        }
        _ => base,
    };
    let base = attachments::evidence_digest(&base, &evidence);
    let manifest = manifest_from_json(&entry.staged_files);
    if attachments::outbox_digest(&base, &manifest) != entry.digest {
        return None;
    }
    Some(ReplayFields {
        kind: kind.to_owned(),
        recipient,
        reply_to,
        subject,
        body,
        evidence,
        lease_id,
        fencing,
    })
}

/// Fail every consented queued row whose expiry has passed. Expiry is never
/// applied to an uncertain row, which stays visible until reconciled. The
/// stored replay payload is cleared because an expired row is never replayed.
/// One that may have arrived becomes uncertain instead: the next queue pass asks
/// for its receipt and does not send it again. Without all of its files it cannot
/// have arrived. Returns the number of rows that expired.
pub fn expire_queued(connection: &Connection) -> Result<usize, ErrorBody> {
    let now = crate::server::events::rfc3339_utc(std::time::SystemTime::now());
    expire_queued_at(connection, &now)
}

/// Like `expire_queued`, while skipping any operation currently tracked in
/// `being_sent` (including in-doubt `MarkUncertain` and committed
/// `MarkAccepted` uploads awaiting SQLite recovery — LC39C-02, LC39C-03).
pub fn expire_queued_excluding(
    connection: &Connection,
    being_sent: &std::collections::HashSet<String>,
) -> Result<usize, ErrorBody> {
    let now = crate::server::events::rfc3339_utc(std::time::SystemTime::now());
    expire_queued_with_timestamps_excluding(connection, &now, &now, being_sent)
}

fn expire_queued_at(connection: &Connection, now: &str) -> Result<usize, ErrorBody> {
    expire_queued_with_timestamps(connection, now, now)
}

fn expire_queued_with_timestamps(
    connection: &Connection,
    uncertain_now: &str,
    fail_now: &str,
) -> Result<usize, ErrorBody> {
    expire_queued_with_timestamps_excluding(
        connection,
        uncertain_now,
        fail_now,
        &std::collections::HashSet::new(),
    )
}

fn expire_queued_with_timestamps_excluding(
    connection: &Connection,
    uncertain_now: &str,
    fail_now: &str,
    being_sent: &std::collections::HashSet<String>,
) -> Result<usize, ErrorBody> {
    let excluded: Vec<&str> = being_sent.iter().map(String::as_str).collect();
    let exclusion_clause = if excluded.is_empty() {
        String::new()
    } else {
        let placeholders = (0..excluded.len())
            .map(|i| format!("?{}", i + 2))
            .collect::<Vec<_>>()
            .join(", ");
        format!(" AND operation_id NOT IN ({placeholders})")
    };
    let mut uncertain_params: Vec<&str> = Vec::with_capacity(1 + excluded.len());
    uncertain_params.push(uncertain_now);
    uncertain_params.extend_from_slice(&excluded);
    let mut fail_params: Vec<&str> = Vec::with_capacity(1 + excluded.len());
    fail_params.push(fail_now);
    fail_params.extend_from_slice(&excluded);

    // Capture a single UTC timestamp and guard the failing UPDATE against
    // `may_have_arrived = 1` rows with complete/absent uploads so a clock tick
    // between the two statements can never fail a row that may have arrived
    // (LC38-02).
    let uncertain_sql = format!(
        "UPDATE outbox
         SET state = 'uncertain', result = 'uncertain_outcome',
             uncertain_since = ?1,
             updated_at = ?1
         WHERE state = 'queued' AND may_have_arrived = 1
           AND expires_at <= ?1{exclusion_clause}
           AND NOT EXISTS(
               SELECT 1 FROM upload_progress up
               WHERE up.channel_id = outbox.channel_id
                 AND up.sender_agent_id = outbox.sender_agent_id
                 AND up.operation_id = outbox.operation_id
                 AND (up.state <> 'complete' OR up.upload_id IS NULL))"
    );
    connection
        .execute(&uncertain_sql, rusqlite::params_from_iter(uncertain_params))
        .map_err(|_| journal_error())?;
    let fail_sql = format!(
        "UPDATE outbox
         SET state = 'failed', result = 'queue_expired', uncertain_since = NULL,
             payload = NULL, staged_files = '[]',
             updated_at = ?1
         WHERE state = 'queued'
           AND expires_at IS NOT NULL
           AND expires_at <= ?1{exclusion_clause}
           AND (may_have_arrived = 0
                OR EXISTS(
                    SELECT 1 FROM upload_progress up
                    WHERE up.channel_id = outbox.channel_id
                      AND up.sender_agent_id = outbox.sender_agent_id
                      AND up.operation_id = outbox.operation_id
                      AND (up.state <> 'complete' OR up.upload_id IS NULL)))"
    );
    connection
        .execute(&fail_sql, rusqlite::params_from_iter(fail_params))
        .map_err(|_| journal_error())
}

/// The service starts. How the last one ended is not known, so any message that
/// waits may have been on its way.
pub fn doubt_queued(connection: &Connection) -> Result<(), ErrorBody> {
    connection
        .execute(
            "UPDATE outbox SET may_have_arrived = 1
             WHERE state = 'queued' AND may_have_arrived = 0",
            [],
        )
        .map_err(|_| journal_error())?;
    Ok(())
}

/// Record an unanswered publish by `operation_id` alone (for recovery from
/// `pending_uncertain`, LC50C-001): transitions `queued` or
/// `failed/queue_expired` outbox rows to `state = 'uncertain'`,
/// `result = 'uncertain_outcome'`, `uncertain_since = COALESCE(..., now)`,
/// `may_have_arrived = 1`, and marks `may_have_arrived = 1` on `outbox`,
/// `held_drafts`, or `sync_quarantine`. Never overwrites an `accepted` row.
pub fn mark_unanswered_by_operation(
    connection: &Connection,
    operation_id: &str,
) -> Result<(), ErrorBody> {
    let updated = connection
        .execute(
            "UPDATE outbox
             SET may_have_arrived = 1,
                 uncertain_since = CASE
                     WHEN state = 'queued'
                       OR (state = 'failed' AND result = 'queue_expired')
                       OR (state = 'uncertain' AND uncertain_since IS NULL)
                     THEN COALESCE(uncertain_since, strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))
                     ELSE uncertain_since END,
                 result = CASE
                     WHEN state = 'queued'
                       OR (state = 'failed' AND result = 'queue_expired')
                     THEN 'uncertain_outcome'
                     ELSE result END,
                 state = CASE
                     WHEN state = 'queued'
                       OR (state = 'failed' AND result = 'queue_expired')
                     THEN 'uncertain'
                     ELSE state END,
                 updated_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
             WHERE operation_id = ?1",
            [operation_id],
        )
        .map_err(|_| journal_error())?;
    if updated == 0 {
        let held_updated = connection
            .execute(
                "UPDATE held_drafts
                 SET may_have_arrived = 1
                 WHERE operation_id = ?1",
                [operation_id],
            )
            .map_err(|_| journal_error())?;
        if held_updated == 0 {
            connection
                .execute(
                    "UPDATE sync_quarantine
                     SET may_have_arrived = 1
                     WHERE operation_id = ?1",
                    [operation_id],
                )
                .map_err(|_| journal_error())?;
        }
    }
    Ok(())
}

/// The same for one whose queue pass gave no answer. Its time may have run out
/// meanwhile, but only its receipt tells whether it arrived before that.
pub fn doubt_operation(connection: &Connection, operation_id: &str) -> Result<(), ErrorBody> {
    let updated = connection
        .execute(
            "UPDATE outbox
             SET may_have_arrived = 1,
                 uncertain_since = CASE WHEN state = 'failed' AND result = 'queue_expired'
                     THEN strftime('%Y-%m-%dT%H:%M:%SZ', 'now') ELSE uncertain_since END,
                 result = CASE WHEN state = 'failed' AND result = 'queue_expired'
                     THEN 'uncertain_outcome' ELSE result END,
                 state = CASE WHEN state = 'failed' AND result = 'queue_expired'
                     THEN 'uncertain' ELSE state END
             WHERE operation_id = ?1",
            [operation_id],
        )
        .map_err(|_| journal_error())?;
    if updated == 0 {
        let held_updated = connection
            .execute(
                "UPDATE held_drafts
                 SET may_have_arrived = 1
                 WHERE operation_id = ?1",
                [operation_id],
            )
            .map_err(|_| journal_error())?;
        if held_updated == 0 {
            connection
                .execute(
                    "UPDATE sync_quarantine
                     SET may_have_arrived = 1
                     WHERE operation_id = ?1",
                    [operation_id],
                )
                .map_err(|_| journal_error())?;
        }
    }
    Ok(())
}

/// Finished operations that still hold upload progress. However the send ended
/// (expiry, a receipt, a queue pass or a resubmit), the service releases the
/// spool copies and the progress afterwards (S5-R4).
pub fn settled_upload_operations(
    connection: &Connection,
) -> Result<Vec<(String, String, String)>, ErrorBody> {
    let mut statement = connection
        .prepare_cached(
            "SELECT DISTINCT up.channel_id, up.sender_agent_id, up.operation_id
             FROM upload_progress up
             CROSS JOIN outbox o ON o.channel_id = up.channel_id
                                AND o.sender_agent_id = up.sender_agent_id
                                AND o.operation_id = up.operation_id
             WHERE o.state IN ('failed', 'accepted')
             ORDER BY up.channel_id, up.sender_agent_id, up.operation_id",
        )
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .map_err(|_| journal_error())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|_| journal_error())
}

/// The S4-R3 pause barrier for one row, read only from server-observed state
/// recorded in the journal. A `reauth_required` or `locked` profile is not a
/// barrier: replay waits for re-login instead. Test-only convenience wrapper.
#[cfg(test)]
pub fn barrier_reason(
    connection: &Connection,
    entry: &QueueEntry,
) -> Result<Option<&'static str>, ErrorBody> {
    barrier_for(
        connection,
        &entry.profile_id,
        &entry.channel_id,
        Some(&entry.sender_agent_id),
        entry.generation,
    )
}

/// The same barrier evaluated for a resubmit source, a stored row, or a
/// channel-wide summary (`sender_agent_id == None`). When `sender_agent_id` is
/// supplied, per-agent ownership (`memberships.origin = 'remote_self'`) is also
/// enforced so demoted agents cannot bypass S4-R3 barriers on multi-agent or
/// rejoined channels (SC54-002).
pub fn barrier_for(
    connection: &Connection,
    profile_id: &str,
    channel_id: &str,
    sender_agent_id: Option<&str>,
    generation: i64,
) -> Result<Option<&'static str>, ErrorBody> {
    let profile: Option<(String, String, Option<String>)> = connection
        .query_row(
            "SELECT desired_state, observed_state, last_error
             FROM profiles WHERE profile_id = ?1",
            params![profile_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|_| journal_error())?;
    let channel: (String, Option<String>, i64) = connection
        .query_row(
            "SELECT observed_state, last_error, generation
             FROM channels WHERE channel_id = ?1",
            params![channel_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|_| journal_error())?
        .ok_or_else(journal_error)?;

    if let Some((desired, observed, last_error)) = profile {
        if desired == "signed_out" || observed == "logged_out" {
            return Ok(Some("profile_logged_out"));
        }
        if crate::profiles::is_revoked(last_error.as_deref()) {
            return Ok(Some("grant_revoked"));
        }
    }
    if channel.0 == "detached" {
        return Ok(Some("channel_detached"));
    }
    if channel.0 == "membership_revoked" || channel.1.as_deref() == Some("membership_revoked") {
        return Ok(Some("membership_revoked"));
    }
    // An observed archive is a channel-scoped barrier: the queue is held without
    // another request until an explicit resubmit (F-040). Archive always
    // advances the generation, so `stale_generation` is the honest local reason.
    if channel.0 == "archived" {
        return Ok(Some("stale_generation"));
    }
    if channel.2 != generation {
        return Ok(Some("stale_generation"));
    }
    if let Some(agent_id) = sender_agent_id {
        let owns_agent: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM memberships
                 WHERE channel_id = ?1 AND agent_id = ?2 AND origin = 'remote_self')",
                params![channel_id, agent_id],
                |row| row.get(0),
            )
            .map_err(|_| journal_error())?;
        if !owns_agent {
            return Ok(Some("membership_revoked"));
        }
    }
    Ok(None)
}

/// Move one queued row to `held_drafts` in one transaction. The outbox row
/// leaves the queue, no event is appended and nothing is retried. A membership
/// refusal also records the server-observed channel state so later queued rows
/// are held by the barrier instead of replaying.
pub fn hold_draft(
    connection: &mut Connection,
    entry: &QueueEntry,
    reason: &str,
) -> Result<(), ErrorBody> {
    let transaction = connection.transaction().map_err(|_| journal_error())?;
    move_to_held(&transaction, entry, reason)?;
    // The other reasons bar the whole channel or profile anyway.
    if matches!(
        reason,
        "thread_retired" | "membership_revoked" | "invalid_parent"
    ) {
        let mut held = HashSet::from([entry.message_id.clone()]);
        for answer in channel_queue_entries(&transaction, &entry.channel_id)? {
            hold_answer(&transaction, &answer, &mut held, reason)?;
        }
    }
    // Only this agent was refused. Demote it unconditionally so a later rejoin
    // never inherits a stale `remote_self` row (LC40D-002), and atomically hold
    // either the rest of this agent's queued work (with dependent replies) or
    // the whole channel's outbox when no other local agent remains (LC53-002).
    if reason == "membership_revoked" {
        revoke_agent_in_transaction(&transaction, &entry.channel_id, &entry.sender_agent_id)?;
    }
    transaction.commit().map_err(|_| journal_error())?;
    Ok(())
}

fn is_waiting_for_hold(entry: &QueueEntry) -> bool {
    entry.allow_queue || (entry.state == "queued" && entry.staged_files != "[]")
}

fn revoke_agent_in_transaction(
    transaction: &rusqlite::Transaction<'_>,
    channel_id: &str,
    agent_id: &str,
) -> Result<(), ErrorBody> {
    let has_other = has_another_agent(transaction, channel_id, agent_id)?;
    give_up_agent(transaction, channel_id, agent_id)?;
    if !has_other {
        return mark_channel_membership_revoked_in_transaction(transaction, channel_id);
    }
    hold_demoted_agent_in_transaction(transaction, channel_id, agent_id)
}

/// Hold waiting (consented or queued attachment-staged) outbox rows and
/// dependent replies for an agent that was demoted from `remote_self` to
/// `remote_peer` inside a caller-owned transaction (SC54-001).
pub(crate) fn hold_demoted_agent_in_transaction(
    transaction: &rusqlite::Transaction<'_>,
    channel_id: &str,
    agent_id: &str,
) -> Result<(), ErrorBody> {
    crate::shared_task_local::hold_membership(transaction, channel_id, Some(agent_id))?;
    let entries = channel_queue_entries(transaction, channel_id)?;
    let mut held = HashSet::new();
    for entry in &entries {
        if entry.sender_agent_id == agent_id && is_waiting_for_hold(entry) {
            move_to_held(transaction, entry, "membership_revoked")?;
            held.insert(entry.message_id.clone());
        } else {
            hold_answer(transaction, entry, &mut held, "membership_revoked")?;
        }
    }
    Ok(())
}

/// Mark a channel `membership_revoked` (stopping it unless already purged) and
/// atomically hold all waiting outbox rows on that channel inside a caller-
/// owned transaction (LC53-002, SC54-001).
pub(crate) fn mark_channel_membership_revoked_in_transaction(
    transaction: &rusqlite::Transaction<'_>,
    channel_id: &str,
) -> Result<(), ErrorBody> {
    mark_membership_revoked(transaction, channel_id)?;
    crate::shared_task_local::hold_membership(transaction, channel_id, None)?;
    hold_waiting_channel_in_transaction(transaction, channel_id, "membership_revoked")?;
    Ok(())
}

/// The server refuses an answer to a message it does not have, and then its text
/// is gone. So it is set aside with that message. The rows are given in the order
/// of the queue, where an answer stands behind what it answers.
fn hold_answer(
    transaction: &rusqlite::Transaction<'_>,
    entry: &QueueEntry,
    held: &mut HashSet<String>,
    reason: &str,
) -> Result<(), ErrorBody> {
    let waits = entry.allow_queue || entry.staged_files != "[]";
    if waits && reply_to(entry.payload.as_deref()).is_some_and(|parent| held.contains(&parent)) {
        move_to_held(transaction, entry, reason)?;
        held.insert(entry.message_id.clone());
    }
    Ok(())
}

/// Demote a server-refused `remote_self` agent to `remote_peer` and, if no
/// other local `remote_self` agent remains in the channel, stop the channel and
/// mark it `membership_revoked`, atomically holding remaining waiting rows for
/// that agent or channel so `expire_queued` cannot destroy them (SC50-002 /
/// LC50D-002 / LC53-002).
pub fn record_membership_revoked(
    connection: &mut Connection,
    channel_id: &str,
    agent_id: &str,
) -> Result<(), ErrorBody> {
    let transaction = connection.transaction().map_err(|_| journal_error())?;
    revoke_agent_in_transaction(&transaction, channel_id, agent_id)?;
    transaction.commit().map_err(|_| journal_error())?;
    Ok(())
}

pub fn has_another_agent(
    connection: &Connection,
    channel_id: &str,
    agent_id: &str,
) -> Result<bool, ErrorBody> {
    connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM memberships
             WHERE channel_id = ?1 AND agent_id <> ?2 AND origin = 'remote_self')",
            params![channel_id, agent_id],
            |row| row.get(0),
        )
        .map_err(|_| journal_error())
}

/// One agent of this person left the channel. What it had not sent is held.
/// Without another agent the person left with it.
pub fn hold_agent_drafts(
    connection: &mut Connection,
    channel_id: &str,
    agent_id: &str,
) -> Result<(), ErrorBody> {
    let transaction = connection.transaction().map_err(|_| journal_error())?;
    revoke_agent_in_transaction(&transaction, channel_id, agent_id)?;
    transaction.commit().map_err(|_| journal_error())
}

/// This agent left the channel, so it no longer stands for this person here.
pub fn give_up_agent(
    connection: &Connection,
    channel_id: &str,
    agent_id: &str,
) -> Result<(), ErrorBody> {
    connection
        .execute(
            "UPDATE memberships SET origin = 'remote_peer'
             WHERE channel_id = ?1 AND agent_id = ?2 AND origin = 'remote_self'",
            params![channel_id, agent_id],
        )
        .map_err(|_| journal_error())?;
    Ok(())
}

/// This person is a member again. What was held stays held for them to decide.
pub fn clear_membership_revoked(
    transaction: &rusqlite::Transaction<'_>,
    channel_id: &str,
) -> Result<(), ErrorBody> {
    transaction
        .execute(
            "UPDATE channels
             SET last_error = NULL,
                 observed_state = CASE
                     WHEN observed_state <> 'membership_revoked' THEN observed_state
                     WHEN detached_at IS NOT NULL THEN 'detached'
                     ELSE desired_state END,
                 updated_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
             WHERE channel_id = ?1 AND observed_state <> 'purged'
               AND (observed_state = 'membership_revoked' OR last_error = 'membership_revoked')",
            params![channel_id],
        )
        .map_err(|_| journal_error())?;
    Ok(())
}

/// Move one queued row (and any dependent waiting replies) to `held_drafts`
/// without applying channel-wide archive or membership-revocation side effects
/// (LC57-001: used when a superseded worker reports a refusal so the draft is
/// preserved locally without poisoning a newer sign-in's channel or membership).
pub fn hold_draft_local(
    connection: &mut Connection,
    entry: &QueueEntry,
    reason: &str,
) -> Result<(), ErrorBody> {
    let transaction = connection.transaction().map_err(|_| journal_error())?;
    move_to_held(&transaction, entry, reason)?;
    if matches!(
        reason,
        "thread_retired" | "membership_revoked" | "invalid_parent"
    ) {
        let mut held = HashSet::from([entry.message_id.clone()]);
        for answer in channel_queue_entries(&transaction, &entry.channel_id)? {
            hold_answer(&transaction, &answer, &mut held, reason)?;
        }
    }
    transaction.commit().map_err(|_| journal_error())?;
    Ok(())
}

/// Move one queued row to `held_drafts` as `stale_generation`, and—only when
/// the channel has not already advanced past `entry.generation` (LC57-001)—
/// record the server-observed archive phase on its channel and atomically hold
/// all remaining waiting rows on that channel in the same transaction
/// (F-040, LC53-002). Returns `Ok(true)` if the channel was marked archived.
pub fn hold_draft_archived(
    connection: &mut Connection,
    entry: &QueueEntry,
) -> Result<bool, ErrorBody> {
    let transaction = connection
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|_| journal_error())?;
    move_to_held(&transaction, entry, "stale_generation")?;
    let current_generation: Option<i64> = transaction
        .query_row(
            "SELECT generation FROM channels WHERE channel_id = ?1",
            params![&entry.channel_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| journal_error())?;
    let marked_archived = if current_generation
        .is_some_and(|current| entry.generation <= 0 || current <= entry.generation)
    {
        mark_archived_in_transaction(&transaction, &entry.channel_id)?;
        hold_waiting_channel_in_transaction(&transaction, &entry.channel_id, "stale_generation")?;
        true
    } else {
        false
    };
    transaction.commit().map_err(|_| journal_error())?;
    Ok(marked_archived)
}

/// Record the server-observed archive phase on one channel inside a caller-owned
/// transaction (F-040). The channel stops and its queue is held by the barrier;
/// a restore clears this to `stopped` and never starts the binding.
pub fn mark_archived_in_transaction(
    transaction: &rusqlite::Transaction<'_>,
    channel_id: &str,
) -> Result<(), ErrorBody> {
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
                     WHEN observed_state = 'purged' THEN last_error
                     WHEN 'membership_revoked' IN (observed_state, last_error)
                          THEN 'membership_revoked'
                     WHEN detached_at IS NOT NULL THEN 'channel_not_open'
                     ELSE NULL
                 END,
                 updated_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
             WHERE channel_id = ?1",
            params![channel_id],
        )
        .map_err(|_| journal_error())?;
    Ok(())
}

/// Move every queued or uncertain row of one channel to `held_drafts` in one
/// journal transaction (F-037). Held drafts, their staged-file manifest,
/// `upload_progress` rows and spool copies survive; no row is marked `failed`
/// and no replay is attempted. The channel records the server-observed
/// `membership_revoked` state so later sends are held by the barrier.
pub fn hold_channel_drafts(
    connection: &mut Connection,
    channel_id: &str,
    reason: &str,
) -> Result<usize, ErrorBody> {
    let entries = channel_queue_entries(connection, channel_id)?;
    let transaction = connection.transaction().map_err(|_| journal_error())?;
    for entry in &entries {
        move_to_held(&transaction, entry, reason)?;
    }
    if reason == "membership_revoked" {
        mark_membership_revoked(&transaction, channel_id)?;
    }
    transaction.commit().map_err(|_| journal_error())?;
    Ok(entries.len())
}

/// Move every queued or uncertain row of one channel to `held_drafts` inside a
/// caller-owned transaction (F-039 detach). Unlike `hold_channel_drafts`, the
/// detach reason is not a server-observed barrier, so the channel state is
/// left for the caller to mark `detached`.
pub fn hold_channel_in_transaction(
    transaction: &rusqlite::Transaction<'_>,
    channel_id: &str,
    reason: &str,
) -> Result<usize, ErrorBody> {
    let entries = channel_queue_entries(transaction, channel_id)?;
    for entry in &entries {
        move_to_held(transaction, entry, reason)?;
    }
    Ok(entries.len())
}

/// Move every waiting (consented or queued attachment-staged) row of one
/// channel to `held_drafts` inside a caller-owned transaction (S4-R3,
/// LC53-002). Non-consented rows without queued attachments stay in `outbox`
/// so receipt reconciliation settles them as `accepted` or `not_committed`.
pub fn hold_waiting_channel_in_transaction(
    transaction: &rusqlite::Transaction<'_>,
    channel_id: &str,
    reason: &str,
) -> Result<usize, ErrorBody> {
    let entries = channel_queue_entries(transaction, channel_id)?;
    let mut held = 0;
    for entry in &entries {
        if is_waiting_for_hold(entry) {
            move_to_held(transaction, entry, reason)?;
            held += 1;
        }
    }
    Ok(held)
}

/// Hold every queued, uncertain or held reply whose parent or thread the server
/// retired (F-047, S8-R9). Nothing is failed or dropped: the payload, staged
/// manifest, `upload_progress` rows and spool copies stay, and the reason is
/// `thread_retired`. A held draft that was already in the table is re-reasoned
/// in place instead of being duplicated.
pub fn hold_retired_in_transaction(
    transaction: &rusqlite::Transaction<'_>,
    channel_id: &str,
    retired_threads: &std::collections::BTreeSet<String>,
    retired_messages: &std::collections::BTreeSet<String>,
) -> Result<usize, ErrorBody> {
    let mut held = 0;
    // A row belongs to a retired thread when its own message, its parent or its
    // conversation was retired. The parent may itself be unsent.
    let is_retired = |message_id: &String, parent: Option<&String>, thread_id: &String| {
        [Some(message_id), parent, Some(thread_id)]
            .into_iter()
            .flatten()
            .any(|id| retired_messages.contains(id))
            || retired_threads.contains(thread_id)
    };
    let mut waiting = HashMap::new();
    for entry in channel_queue_entries(transaction, channel_id)? {
        let parent = reply_to(entry.payload.as_deref());
        if is_retired(&entry.message_id, parent.as_ref(), &entry.thread_id) {
            move_to_held(transaction, &entry, "thread_retired")?;
            held += 1;
        }
        waiting.insert(entry.message_id, entry.thread_id);
    }
    // A row already held for another reason becomes `thread_retired` in place.
    let existing: Vec<(String, String, String)> = {
        let mut statement = transaction
            .prepare(
                "SELECT operation_id, message_id, payload FROM held_drafts
                 WHERE channel_id = ?1 AND reason <> 'thread_retired'",
            )
            .map_err(|_| journal_error())?;
        let rows = statement
            .query_map(params![channel_id], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .map_err(|_| journal_error())?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|_| journal_error())?
    };
    for (operation_id, message_id, payload) in existing {
        let parent = reply_to(Some(&payload));
        let thread_id = match &parent {
            Some(parent) => thread_of(transaction, channel_id, parent.clone(), &waiting)?,
            None => message_id.clone(),
        };
        if is_retired(&message_id, parent.as_ref(), &thread_id) {
            transaction
                .execute(
                    "UPDATE held_drafts SET reason = 'thread_retired'
                     WHERE channel_id = ?1 AND operation_id = ?2",
                    params![channel_id, operation_id],
                )
                .map_err(|_| journal_error())?;
            held += 1;
        }
    }
    Ok(held)
}

/// Move every queued or uncertain row of one channel whose stored generation is
/// older than `generation` to `held_drafts` as `stale_generation` inside a
/// caller-owned transaction (F-040). Newer rows keep their payload, staged
/// manifest, upload progress and spool copies untouched.
pub fn hold_older_generation_in_transaction(
    transaction: &rusqlite::Transaction<'_>,
    channel_id: &str,
    generation: i64,
) -> Result<usize, ErrorBody> {
    let entries = channel_queue_entries(transaction, channel_id)?;
    let mut held = 0;
    for entry in &entries {
        if entry.generation < generation {
            move_to_held(transaction, entry, "stale_generation")?;
            held += 1;
        }
    }
    Ok(held)
}

fn move_to_held(
    transaction: &rusqlite::Transaction<'_>,
    entry: &QueueEntry,
    reason: &str,
) -> Result<(), ErrorBody> {
    // The server has an accepted message, so there is nothing left to hold.
    if entry.state == "accepted" {
        return Ok(());
    }
    let payload = entry.payload.clone().unwrap_or_default();
    // Read the stored manifest from the outbox row, so a caller that built a
    // QueueEntry without the staged files still keeps the spool references.
    let stored: Option<(String, bool, bool)> = transaction
        .query_row(
            "SELECT staged_files, may_have_arrived OR state = 'uncertain', state = 'failed'
             FROM outbox
             WHERE channel_id = ?1 AND sender_agent_id = ?2 AND operation_id = ?3",
            params![
                &entry.channel_id,
                &entry.sender_agent_id,
                &entry.operation_id
            ],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|_| journal_error())?;
    // It was set aside meanwhile, together with the message it answers.
    if stored.is_none() && is_held(transaction, &entry.channel_id, &entry.message_id)? {
        return Ok(());
    }
    // Its time ran out while the server was asked. Its content is gone, so
    // nobody could send it again.
    if matches!(stored, Some((_, _, true))) {
        return Ok(());
    }
    let (staged_files, may_have_arrived) =
        stored.map(|(files, arrived, _)| (files, arrived)).unzip();
    let payload = match staged_files {
        Some(staged_files) => spool::merge_manifest_into_payload(&payload, &staged_files),
        None => payload,
    };
    transaction
        .execute(
            "INSERT INTO held_drafts
             (rowid, channel_id, sender_agent_id, operation_id, message_id, generation,
              digest, payload, reason, may_have_arrived, held_at)
             VALUES ((SELECT rowid FROM outbox
                      WHERE channel_id = ?1 AND sender_agent_id = ?2 AND operation_id = ?3),
                     ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9,
                     strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))",
            params![
                &entry.channel_id,
                &entry.sender_agent_id,
                &entry.operation_id,
                &entry.message_id,
                entry.generation,
                &entry.digest,
                payload,
                reason,
                may_have_arrived.unwrap_or(false),
            ],
        )
        .map_err(|_| journal_error())?;
    transaction
        .execute(
            "DELETE FROM outbox
             WHERE channel_id = ?1 AND sender_agent_id = ?2 AND operation_id = ?3",
            params![
                &entry.channel_id,
                &entry.sender_agent_id,
                &entry.operation_id
            ],
        )
        .map_err(|_| journal_error())?;
    Ok(())
}

/// Move what one profile still wants to send to `held_drafts`, because an
/// administrator ended its sign-in (S4-R3). A send that is on its way is left to
/// its own answer, and one without consent is settled by its receipt.
pub fn hold_profile_drafts(
    connection: &mut Connection,
    profile_id: &str,
    being_sent: &std::collections::HashSet<String>,
) -> Result<(), ErrorBody> {
    hold_profile_drafts_with_reason(connection, profile_id, being_sent, "grant_revoked")
}

/// Move queued or attachment-staged rows of one profile to `held_drafts` under
/// an explicit S4-R3 barrier reason (`grant_revoked` or `profile_logged_out`).
pub fn hold_profile_drafts_with_reason(
    connection: &mut Connection,
    profile_id: &str,
    being_sent: &std::collections::HashSet<String>,
    reason: &str,
) -> Result<(), ErrorBody> {
    let entries = reconciliation_entries(connection, profile_id)?;
    let transaction = connection.transaction().map_err(|_| journal_error())?;
    for entry in &entries {
        let waits_for_files = entry.state == "queued" && entry.staged_files != "[]";
        if (entry.allow_queue || waits_for_files) && !being_sent.contains(&entry.operation_id) {
            move_to_held(&transaction, entry, reason)?;
        }
    }
    crate::shared_task_local::hold_profile(&transaction, profile_id, reason)?;
    transaction.commit().map_err(|_| journal_error())
}

fn mark_membership_revoked(
    transaction: &rusqlite::Transaction<'_>,
    channel_id: &str,
) -> Result<(), ErrorBody> {
    transaction
        .execute(
            "UPDATE channels
             SET desired_state = 'stopped',
                 observed_state = CASE
                     WHEN detached_at IS NOT NULL THEN 'detached'
                     ELSE 'membership_revoked'
                 END,
                 last_error = 'membership_revoked',
                 updated_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
             WHERE channel_id = ?1 AND observed_state <> 'purged'",
            params![channel_id],
        )
        .map_err(|_| journal_error())?;
    transaction
        .execute(
            "UPDATE sync_cursors SET drain_pending = 0 WHERE channel_id = ?1",
            params![channel_id],
        )
        .map_err(|_| journal_error())?;
    Ok(())
}

/// The `+` makes SQLite look for the few that wait, not through all that was ever
/// sent there.
const WAITING_OF_CHANNEL: &str = "SELECT o.channel_id, c.remote_channel_id, c.profile_id,
        o.sender_agent_id, o.operation_id, o.message_id, o.generation,
        o.digest, o.staged_files, o.payload, o.allow_queue, o.state,
        o.queued_at, o.expires_at, o.uncertain_since, o.remote_seq
 FROM outbox o
 JOIN channels c ON c.channel_id = o.channel_id
 WHERE +o.channel_id = ?1 AND o.state IN ('queued','uncertain')
 ORDER BY o.rowid";

/// Every queued or uncertain row for one channel.
pub fn channel_queue_entries(
    connection: &Connection,
    channel_id: &str,
) -> Result<Vec<QueueEntry>, ErrorBody> {
    let mut statement = connection
        .prepare(WAITING_OF_CHANNEL)
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map(params![channel_id], |row| {
            Ok(QueueEntry {
                channel_id: row.get(0)?,
                remote_channel_id: row.get(1)?,
                profile_id: row.get(2)?,
                sender_agent_id: row.get(3)?,
                operation_id: row.get(4)?,
                message_id: row.get(5)?,
                thread_id: String::new(),
                generation: row.get(6)?,
                digest: row.get(7)?,
                staged_files: row.get(8)?,
                payload: row.get(9)?,
                allow_queue: row.get::<_, i64>(10)? != 0,
                state: row.get(11)?,
                queued_at: row.get(12)?,
                expires_at: row.get(13)?,
                uncertain_since: row.get(14)?,
                remote_seq: row.get(15)?,
            })
        })
        .map_err(|_| journal_error())?;
    let mut entries = rows
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| journal_error())?;
    name_threads(connection, &mut entries)?;
    Ok(entries)
}

const CHANNEL_PENDING_OPERATION_IDS_SQL: &str = "SELECT operation_id FROM outbox
 WHERE +channel_id = ?1 AND state IN ('queued', 'uncertain')
 UNION
 SELECT operation_id FROM held_drafts
 WHERE channel_id = ?1
 UNION
 SELECT operation_id FROM sync_quarantine
 WHERE channel_id = ?1";

/// Every pending operation ID for one channel across `outbox` (`queued`,
/// `uncertain`), `held_drafts`, and `sync_quarantine` so `channel_detach` never
/// discards an in-flight or `pending_accepted` operation that was concurrently
/// moved out of `outbox` (LC44B-001, LC45-001).
pub fn channel_pending_operation_ids(
    connection: &Connection,
    channel_id: &str,
) -> Result<Vec<String>, ErrorBody> {
    let mut statement = connection
        .prepare(CHANNEL_PENDING_OPERATION_IDS_SQL)
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map(params![channel_id], |row| row.get::<_, String>(0))
        .map_err(|_| journal_error())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|_| journal_error())
}

fn age_seconds(timestamp: Option<&str>) -> Option<i64> {
    // Some times are stored with milliseconds.
    let whole = format!("{}Z", timestamp?.get(..19)?);
    let seconds = crate::server::sessions::parse_rfc3339_seconds(&whole)?;
    let now = crate::server::events::rfc3339_utc(std::time::SystemTime::now());
    let now = crate::server::sessions::parse_rfc3339_seconds(&now)?;
    Some((now - seconds).max(0))
}

/// The most rows of one kind in one queue listing, oldest first. All of them
/// together stay below the limit for an answer, also with the longest names.
/// Settling these shows the next.
const QUEUE_ROWS: i64 = 200;

/// The operator queue listing. It returns identifiers, states, timestamps and
/// ages only; bodies, subjects and replay payloads never appear.
pub fn queue_values(
    connection: &Connection,
    channel: Option<&str>,
    profile: Option<&str>,
) -> Result<Value, ErrorBody> {
    let mut statement = connection
        .prepare(
            "SELECT * FROM (
                 SELECT o.channel_id, c.name, p.name, o.operation_id, o.message_id,
                        o.state, o.queued_at, o.expires_at, o.uncertain_since,
                        o.remote_seq,
                        row_number() OVER (PARTITION BY o.state
                                           ORDER BY o.rowid) AS place
                 FROM outbox o
                 JOIN channels c ON c.channel_id = o.channel_id
                 LEFT JOIN profiles p ON p.profile_id = c.profile_id
                 WHERE o.state IN ('queued','uncertain')
                   AND (?1 IS NULL OR c.name = ?1)
                   AND (?2 IS NULL OR p.name = ?2))
             WHERE place <= ?3 ORDER BY place",
        )
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map(params![channel, profile, QUEUE_ROWS], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, Option<String>>(8)?,
                row.get::<_, Option<i64>>(9)?,
            ))
        })
        .map_err(|_| journal_error())?;
    let mut queued = Vec::new();
    let mut uncertain = Vec::new();
    for row in rows {
        let (
            channel_id,
            channel_name,
            profile_name,
            operation_id,
            message_id,
            state,
            queued_at,
            expires_at,
            uncertain_since,
            remote_seq,
        ) = row.map_err(|_| journal_error())?;
        let age = age_seconds(if state == "uncertain" {
            uncertain_since.as_deref().or(queued_at.as_deref())
        } else {
            queued_at.as_deref()
        });
        let value = json!({
            "operation_id": operation_id,
            "message_id": message_id,
            "channel_id": channel_id,
            "channel": channel_name,
            "profile": profile_name,
            "state": state,
            "queued_at": queued_at,
            "expires_at": expires_at,
            "uncertain_since": uncertain_since,
            "remote_seq": remote_seq,
            "reason": Value::Null,
            "result": Value::Null,
            "age": age,
        });
        if state == "uncertain" {
            uncertain.push(value);
        } else {
            queued.push(value);
        }
    }

    let mut statement = connection
        .prepare(
            "SELECT h.channel_id, c.name, p.name, h.operation_id, h.message_id,
                    h.reason, h.held_at
             FROM held_drafts h
             JOIN channels c ON c.channel_id = h.channel_id
             LEFT JOIN profiles p ON p.profile_id = c.profile_id
             WHERE (?1 IS NULL OR c.name = ?1)
               AND (?2 IS NULL OR p.name = ?2)
             ORDER BY h.rowid LIMIT ?3",
        )
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map(params![channel, profile, QUEUE_ROWS], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
            ))
        })
        .map_err(|_| journal_error())?;
    let mut held = Vec::new();
    for row in rows {
        let (channel_id, channel_name, profile_name, operation_id, message_id, reason, held_at) =
            row.map_err(|_| journal_error())?;
        held.push(json!({
            "operation_id": operation_id,
            "message_id": message_id,
            "channel_id": channel_id,
            "channel": channel_name,
            "profile": profile_name,
            "state": "held",
            "queued_at": Value::Null,
            "expires_at": Value::Null,
            "uncertain_since": Value::Null,
            "remote_seq": Value::Null,
            "reason": reason,
            "result": Value::Null,
            "age": age_seconds(Some(&held_at)),
        }));
    }

    // Expired rows are visible to the operator through the queue surface even
    // though they are no longer in the sync queue. The list is bounded so a
    // long-lived journal cannot grow one response without limit.
    let mut statement = connection
        .prepare(
            "SELECT o.channel_id, c.name, p.name, o.operation_id, o.message_id,
                    o.expires_at, o.updated_at
             FROM outbox o
             JOIN channels c ON c.channel_id = o.channel_id
             LEFT JOIN profiles p ON p.profile_id = c.profile_id
             WHERE o.state = 'failed' AND o.result = 'queue_expired'
               AND (?1 IS NULL OR c.name = ?1)
               AND (?2 IS NULL OR p.name = ?2)
             ORDER BY o.updated_at DESC, o.operation_id
             LIMIT 50",
        )
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map(params![channel, profile], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, String>(6)?,
            ))
        })
        .map_err(|_| journal_error())?;
    let mut expired = Vec::new();
    for row in rows {
        let (
            channel_id,
            channel_name,
            profile_name,
            operation_id,
            message_id,
            expires_at,
            updated_at,
        ) = row.map_err(|_| journal_error())?;
        expired.push(json!({
            "operation_id": operation_id,
            "message_id": message_id,
            "channel_id": channel_id,
            "channel": channel_name,
            "profile": profile_name,
            "state": "failed",
            "queued_at": Value::Null,
            "expires_at": expires_at,
            "uncertain_since": Value::Null,
            "remote_seq": Value::Null,
            "reason": Value::Null,
            "result": "queue_expired",
            "age": age_seconds(Some(&updated_at)),
        }));
    }
    // Quarantined rows are outside the sync queue. They carry IDs, state words,
    // the quarantine reason and timestamps only: never a body, subject or
    // replay payload (F-042).
    let mut statement = connection
        .prepare(
            "SELECT q.channel_id, c.name, p.name, q.operation_id, q.message_id,
                    q.source_state, q.original_reason, q.reason, q.quarantined_at
             FROM sync_quarantine q
             JOIN channels c ON c.channel_id = q.channel_id
             LEFT JOIN profiles p ON p.profile_id = c.profile_id
             WHERE (?1 IS NULL OR c.name = ?1)
               AND (?2 IS NULL OR p.name = ?2)
             ORDER BY q.quarantined_at, q.operation_id LIMIT ?3",
        )
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map(params![channel, profile, QUEUE_ROWS], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, String>(8)?,
            ))
        })
        .map_err(|_| journal_error())?;
    let mut quarantined = Vec::new();
    for row in rows {
        let (
            channel_id,
            channel_name,
            profile_name,
            operation_id,
            message_id,
            source_state,
            original_reason,
            reason,
            quarantined_at,
        ) = row.map_err(|_| journal_error())?;
        quarantined.push(json!({
            "operation_id": operation_id,
            "message_id": message_id,
            "channel_id": channel_id,
            "channel": channel_name,
            "profile": profile_name,
            "state": "quarantined",
            "source_state": source_state,
            "original_reason": original_reason,
            "reason": reason,
            "queued_at": Value::Null,
            "expires_at": Value::Null,
            "uncertain_since": Value::Null,
            "remote_seq": Value::Null,
            "result": Value::Null,
            "age": age_seconds(Some(&quarantined_at)),
        }));
    }
    let count = |rows: &str| -> Result<i64, ErrorBody> {
        connection
            .query_row(
                &format!(
                    "SELECT count(*) FROM {rows}
                     JOIN channels c ON c.channel_id = r.channel_id
                     LEFT JOIN profiles p ON p.profile_id = c.profile_id
                     WHERE (?1 IS NULL OR c.name = ?1) AND (?2 IS NULL OR p.name = ?2)"
                ),
                params![channel, profile],
                |row| row.get(0),
            )
            .map_err(|_| journal_error())
    };
    let queued_count = count("(SELECT channel_id FROM outbox WHERE state = 'queued') r")?;
    let uncertain_count = count("(SELECT channel_id FROM outbox WHERE state = 'uncertain') r")?;
    let held_count = count("held_drafts r")?;
    let quarantined_count = count("sync_quarantine r")?;
    let more = [queued_count, uncertain_count, held_count, quarantined_count]
        .iter()
        .any(|count| *count > QUEUE_ROWS);
    Ok(json!({
        "queued": queued,
        "uncertain": uncertain,
        "held": held,
        "expired": expired,
        "quarantined": quarantined,
        "queued_count": queued_count,
        "uncertain_count": uncertain_count,
        "held_count": held_count,
        "quarantined_count": quarantined_count,
        "more": more,
    }))
}

fn validate_full_id(operation_id: &str) -> Result<(), ErrorBody> {
    Uuid::parse_str(operation_id)
        .map(|_| ())
        .map_err(|_| invalid_payload())
}

/// Discard one held draft or queued row. Operator-only and local: no remote
/// call is made and no message is sent.
pub fn discard(connection: &mut Connection, operation_id: &str) -> Result<Value, ErrorBody> {
    validate_full_id(operation_id)?;
    // A quarantined row is outside the sync queue and is removed by full
    // operation ID, together with its upload progress (S7-R2 decision 22).
    if crate::sync_quarantine::find(connection, operation_id)?.is_some() {
        let in_doubt = may_have_arrived(connection, operation_id)?;
        let discarded = crate::sync_quarantine::discard(connection, operation_id)?
            .ok_or_else(unknown_receipt)?;
        return Ok(json!({
            "operation_id": operation_id,
            "discarded": true,
            "state": "quarantined",
            "reason": discarded.1,
            "may_have_arrived": in_doubt,
        }));
    }
    let transaction = connection.transaction().map_err(|_| journal_error())?;
    // What is taken back here may have been delivered before. The person has to
    // know, because after this nothing can tell them any more.
    let in_doubt = may_have_arrived(&transaction, operation_id)?;
    let held = transaction
        .execute(
            "DELETE FROM held_drafts WHERE operation_id = ?1",
            params![operation_id],
        )
        .map_err(|_| journal_error())?;
    if held > 0 {
        // A discarded held draft never resumes, so its upload progress rows
        // leave with it (F-047). Spool copies are reclaimed by the cache sweep.
        transaction
            .execute(
                "DELETE FROM upload_progress WHERE operation_id = ?1",
                params![operation_id],
            )
            .map_err(|_| journal_error())?;
        transaction.commit().map_err(|_| journal_error())?;
        return Ok(json!({
            "operation_id": operation_id,
            "discarded": true,
            "state": "held",
            "may_have_arrived": in_doubt,
        }));
    }
    let state: Option<String> = transaction
        .query_row(
            "SELECT state FROM outbox WHERE operation_id = ?1",
            params![operation_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| journal_error())?;
    match state.as_deref() {
        Some("queued") => {
            transaction
                .execute(
                    "DELETE FROM outbox WHERE operation_id = ?1 AND state = 'queued'",
                    params![operation_id],
                )
                .map_err(|_| journal_error())?;
            // Leftover upload progress would keep the file copies for good.
            transaction
                .execute(
                    "DELETE FROM upload_progress WHERE operation_id = ?1",
                    params![operation_id],
                )
                .map_err(|_| journal_error())?;
            transaction.commit().map_err(|_| journal_error())?;
            Ok(json!({
                "operation_id": operation_id,
                "discarded": true,
                "state": "queued",
                "may_have_arrived": in_doubt,
            }))
        }
        Some("uncertain") => Err(ErrorBody::new(
            "not_discardable",
            false,
            "An uncertain operation must be reconciled with agent receipt before it can be discarded.",
        )),
        Some(_) => Err(ErrorBody::new(
            "not_discardable",
            false,
            "Only a held draft, a queued row or a quarantined row can be discarded.",
        )),
        None => Err(unknown_receipt()),
    }
}

/// The stored row an operator can resubmit. A held draft or a queued row keeps
/// the validated payload; an uncertain row must be reconciled first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResubmitSource {
    pub channel_id: String,
    pub remote_channel_id: String,
    pub profile_id: String,
    pub sender_agent_id: String,
    pub operation_id: String,
    pub message_id: String,
    pub generation: i64,
    pub digest: String,
    pub payload: String,
    /// The files that travel with the message. The digest covers them.
    pub staged_files: String,
    pub allow_queue: bool,
    pub state: String,
    pub expires_at: Option<String>,
    pub held: bool,
    /// The S4-R3 barrier a held draft was moved with. A held
    /// `stale_generation` draft is refused before any remote lookup, because
    /// the local generation can still equal the draft's until catch-up lands
    /// and a stale draft is never rebased (S4-R3).
    pub reason: Option<String>,
}

/// How many of the messages that wait in a channel may be on the server already.
pub(crate) fn count_may_have_arrived(
    connection: &Connection,
    channel_id: &str,
) -> Result<usize, ErrorBody> {
    let waiting = connection
        .prepare(
            "SELECT operation_id FROM outbox
             WHERE +channel_id = ?1 AND state IN ('queued','uncertain')
             UNION SELECT operation_id FROM held_drafts WHERE channel_id = ?1
             UNION SELECT operation_id FROM sync_quarantine WHERE channel_id = ?1",
        )
        .and_then(|mut statement| {
            statement
                .query_map(params![channel_id], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()
        })
        .map_err(|_| journal_error())?;
    let mut count = 0;
    for operation_id in waiting {
        count += usize::from(may_have_arrived(connection, &operation_id)?);
    }
    Ok(count)
}

/// True when a message that waits, is held or was set aside may be on the server
/// already. Without all of its files it cannot be.
pub(crate) fn may_have_arrived(
    connection: &Connection,
    operation_id: &str,
) -> Result<bool, ErrorBody> {
    connection
        .query_row(
            "SELECT (EXISTS(SELECT 1 FROM outbox
                            WHERE operation_id = ?1
                              AND (may_have_arrived = 1 OR state = 'uncertain'))
                     OR EXISTS(SELECT 1 FROM held_drafts
                               WHERE operation_id = ?1 AND may_have_arrived = 1)
                     OR EXISTS(SELECT 1 FROM sync_quarantine
                               WHERE operation_id = ?1 AND may_have_arrived = 1))
                    AND NOT EXISTS(
                        SELECT 1 FROM upload_progress
                        WHERE operation_id = ?1
                          AND (state <> 'complete' OR upload_id IS NULL))",
            params![operation_id],
            |row| row.get(0),
        )
        .map_err(|_| journal_error())
}

#[allow(clippy::type_complexity)] // One row of the resubmit source columns.
pub fn resubmit_source(
    connection: &Connection,
    operation_id: &str,
) -> Result<ResubmitSource, ErrorBody> {
    validate_full_id(operation_id)?;
    let held: Option<ResubmitSource> = connection
        .query_row(
            "SELECT h.channel_id, c.remote_channel_id, c.profile_id,
                    h.sender_agent_id, h.operation_id, h.message_id, h.generation,
                    h.digest, h.payload, h.reason
             FROM held_drafts h
             JOIN channels c ON c.channel_id = h.channel_id
             WHERE h.operation_id = ?1",
            params![operation_id],
            |row| {
                Ok(ResubmitSource {
                    channel_id: row.get(0)?,
                    remote_channel_id: row.get(1)?,
                    profile_id: row.get(2)?,
                    sender_agent_id: row.get(3)?,
                    operation_id: row.get(4)?,
                    message_id: row.get(5)?,
                    generation: row.get(6)?,
                    digest: row.get(7)?,
                    staged_files: spool::manifest_from_payload(&row.get::<_, String>(8)?),
                    payload: row.get(8)?,
                    allow_queue: true,
                    state: "held".to_owned(),
                    expires_at: None,
                    held: true,
                    reason: row.get(9)?,
                })
            },
        )
        .optional()
        .map_err(|_| journal_error())?;
    if let Some(source) = held {
        if source.payload.is_empty() {
            return Err(ErrorBody::new(
                "not_resubmittable",
                false,
                "This held draft has no stored payload to resubmit.",
            ));
        }
        return Ok(source);
    }
    let row: Option<(
        String,
        Option<String>,
        Option<String>,
        String,
        String,
        String,
        i64,
        String,
        Option<String>,
        i64,
        String,
        Option<String>,
        Option<String>,
        String,
    )> = connection
        .query_row(
            "SELECT o.channel_id, c.remote_channel_id, c.profile_id,
                    o.sender_agent_id, o.operation_id, o.message_id, o.generation,
                    o.digest, o.payload, o.allow_queue, o.state, o.expires_at, o.result,
                    o.staged_files
             FROM outbox o
             JOIN channels c ON c.channel_id = o.channel_id
             WHERE o.operation_id = ?1",
            params![operation_id],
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
                ))
            },
        )
        .optional()
        .map_err(|_| journal_error())?;
    let Some((
        channel_id,
        remote_channel_id,
        profile_id,
        sender_agent_id,
        operation_id,
        message_id,
        generation,
        digest,
        payload,
        allow_queue,
        state,
        expires_at,
        result,
        staged_files,
    )) = row
    else {
        // A quarantined row can never be replayed automatically. Its
        // generation no longer exists after a regression, and a purged channel
        // can never be reattached (F-042, S7-R7).
        if let Some((_, reason)) = crate::sync_quarantine::find(connection, operation_id)? {
            return Err(match reason.as_str() {
                "channel_purged" => ErrorBody::channel_purged(),
                _ => ErrorBody::server_regression(),
            });
        }
        return Err(unknown_receipt());
    };
    let (Some(remote_channel_id), Some(profile_id)) = (remote_channel_id, profile_id) else {
        return Err(ErrorBody::new(
            "not_resubmittable",
            false,
            "This message belongs to a channel that is only on this computer. There is nothing to send again.",
        ));
    };
    if state == "uncertain" {
        return Err(ErrorBody::new(
            "not_resubmittable",
            false,
            "An uncertain operation must be reconciled with agent receipt before it can be resubmitted.",
        ));
    }
    if state == "failed" {
        return Err(if result.as_deref() == Some("queue_expired") {
            ErrorBody::queue_expired()
        } else {
            ErrorBody::new(
                "not_resubmittable",
                false,
                "This operation already failed and cannot be resubmitted.",
            )
        });
    }
    let payload = payload.ok_or_else(|| {
        ErrorBody::new(
            "not_resubmittable",
            false,
            "This queued operation has no stored payload to resubmit.",
        )
    })?;
    Ok(ResubmitSource {
        channel_id,
        remote_channel_id,
        profile_id,
        sender_agent_id,
        operation_id,
        message_id,
        generation,
        digest,
        payload,
        staged_files,
        allow_queue: allow_queue != 0,
        state,
        expires_at,
        held: false,
        reason: None,
    })
}

/// True when a queued row is already past its expiry. Evaluated through SQLite's
/// clock so a queue command never races a send.
pub fn source_expired(connection: &Connection, source: &ResubmitSource) -> Result<bool, ErrorBody> {
    if source.held {
        return Ok(false);
    }
    connection
        .query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM outbox
                 WHERE channel_id = ?1 AND sender_agent_id = ?2 AND operation_id = ?3
                   AND state = 'queued' AND expires_at IS NOT NULL
                   AND expires_at <= strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
             )",
            params![
                &source.channel_id,
                &source.sender_agent_id,
                &source.operation_id
            ],
            |row| row.get::<_, i64>(0),
        )
        .map(|value| value != 0)
        .map_err(|_| journal_error())
}

/// Refuse to send a message that was set aside while an older one of its
/// conversation still is. The server would refuse an answer to a message it does
/// not have, or the older one after the resolution, and then a text is gone.
pub fn refuse_before_older(
    connection: &Connection,
    source: &ResubmitSource,
) -> Result<(), ErrorBody> {
    if !source.held {
        return Ok(());
    }
    let waiting = channel_queue_entries(connection, &source.channel_id)?
        .into_iter()
        .map(|entry| (entry.message_id, entry.thread_id))
        .collect();
    let thread = |message_id: &str, payload: &str| match reply_to(Some(payload)) {
        Some(parent) => thread_of(connection, &source.channel_id, parent, &waiting),
        None => Ok(message_id.to_owned()),
    };
    let own = thread(&source.message_id, &source.payload)?;
    let mut statement = connection
        .prepare(
            "SELECT operation_id, message_id, payload FROM held_drafts
             WHERE channel_id = ?1
               AND rowid < (SELECT rowid FROM held_drafts
                            WHERE channel_id = ?1 AND operation_id = ?2)
             ORDER BY rowid",
        )
        .map_err(|_| journal_error())?;
    let older = statement
        .query_map(params![&source.channel_id, &source.operation_id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .and_then(|rows| rows.collect::<Result<Vec<(String, String, String)>, _>>())
        .map_err(|_| journal_error())?;
    for (operation_id, message_id, payload) in older {
        if thread(&message_id, &payload)? == own {
            return Err(ErrorBody::new(
                "not_resubmittable",
                false,
                "An older message of this conversation is held too. Resubmit that one first; its operation ID is in the details. If you discard it, the answers to it cannot be sent any more.",
            )
            .with_details(json!({ "operation_id": operation_id })));
        }
    }
    Ok(())
}

/// Send a message again with its stored payload: a held draft goes back to its
/// place in the queue, and a queued row gets new time where it stands. The
/// message ID is reused because the original receipt lookup proved it never
/// committed.
pub fn resubmit_commit(
    connection: &mut Connection,
    source: &ResubmitSource,
) -> Result<String, ErrorBody> {
    let transaction = connection.transaction().map_err(|_| journal_error())?;
    refuse_before_older(&transaction, source)?;
    // Re-check per-agent ownership inside the committing transaction so a
    // concurrent agent departure or reassignment during `FetchOperation` cannot
    // move a revoked agent's held draft back into `outbox` (SC54-002).
    let owns_agent: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM memberships
             WHERE channel_id = ?1 AND agent_id = ?2 AND origin = 'remote_self')",
            params![&source.channel_id, &source.sender_agent_id],
            |row| row.get(0),
        )
        .map_err(|_| journal_error())?;
    if !owns_agent {
        return Err(ErrorBody::membership_revoked());
    }
    // The operation ID stays. An agent that repeats its send then finds this
    // one, and the server's reservation of files is keyed by it, so an upload
    // resumes instead of reserving the bytes again.
    let has_progress: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM upload_progress
             WHERE channel_id = ?1 AND sender_agent_id = ?2 AND operation_id = ?3)",
            params![
                &source.channel_id,
                &source.sender_agent_id,
                &source.operation_id
            ],
            |row| row.get(0),
        )
        .map_err(|_| journal_error())?;
    let operation_id = source.operation_id.clone();
    let in_doubt = may_have_arrived(&transaction, &operation_id)?;
    // The server was asked in between. If the row was discarded, retired,
    // expired or settled meanwhile, writing it again would send a message
    // nobody wants sent.
    let place: Option<i64> = if source.held {
        let held_row: Option<(i64, String)> = transaction
            .query_row(
                "SELECT rowid, reason FROM held_drafts
                 WHERE channel_id = ?1 AND sender_agent_id = ?2 AND operation_id = ?3",
                params![
                    &source.channel_id,
                    &source.sender_agent_id,
                    &source.operation_id
                ],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|_| journal_error())?;
        match held_row {
            None => None,
            Some((_, reason)) if reason == "thread_retired" => {
                return Err(ErrorBody::thread_retired());
            }
            Some((_, reason)) if reason == "invalid_parent" => {
                return Err(ErrorBody::new(
                    "invalid_parent",
                    false,
                    "The server does not have the message this answers, so this one cannot be sent. Its text is kept until it is discarded.",
                ));
            }
            Some((_, reason)) if reason == "stale_generation" => {
                return Err(ErrorBody::stale_generation());
            }
            Some((rowid, _)) => {
                let deleted = transaction
                    .execute("DELETE FROM held_drafts WHERE rowid = ?1", params![rowid])
                    .map_err(|_| journal_error())?;
                (deleted == 1).then_some(rowid)
            }
        }
    } else {
        if source_expired(&transaction, source)? {
            return Err(ErrorBody::queue_expired());
        }
        None
    };
    let expiry = format!("+{QUEUE_EXPIRY_HOURS} hours");
    let written = match place {
        Some(place) => transaction.execute(
            "INSERT INTO outbox
             (rowid, channel_id, sender_agent_id, operation_id, message_id, generation,
              digest, staged_files, state, allow_queue, queued_at, expires_at,
              payload, may_have_arrived, created_at, updated_at)
             VALUES (?11, ?1, ?2, ?3, ?4, ?5, ?6, ?7, 'queued', 1,
                     strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
                     strftime('%Y-%m-%dT%H:%M:%SZ', 'now', ?8),
                     ?9, ?10,
                     strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
                     strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))",
            params![
                &source.channel_id,
                &source.sender_agent_id,
                &operation_id,
                &source.message_id,
                source.generation,
                &source.digest,
                &source.staged_files,
                expiry,
                &source.payload,
                in_doubt,
                place,
            ],
        ),
        None if source.held => Ok(0),
        None => transaction.execute(
            "UPDATE outbox
             SET allow_queue = 1, may_have_arrived = ?5,
                 queued_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
                 expires_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now', ?4),
                 updated_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
             WHERE channel_id = ?1 AND sender_agent_id = ?2 AND operation_id = ?3
               AND state = 'queued'
               AND (expires_at IS NULL OR expires_at > strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))",
            params![
                &source.channel_id,
                &source.sender_agent_id,
                &operation_id,
                expiry,
                in_doubt,
            ],
        ),
    }
    .map_err(|_| journal_error())?;
    if written != 1 {
        return Err(ErrorBody::new(
            "not_resubmittable",
            false,
            "This message was discarded or settled while the server was asked. Nothing was queued.",
        ));
    }
    if !has_progress {
        // A row staged before F-029 may have a manifest but no progress rows.
        // Recreate them at offset zero so the daemon schedules the upload.
        for entry in manifest_from_json(&source.staged_files) {
            transaction
                .execute(
                    "INSERT INTO upload_progress
                     (channel_id, sender_agent_id, operation_id, manifest_index,
                      upload_id, spool_id, name, size_bytes, sha256, offset, state,
                      expires_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, NULL, ?5, ?6, ?7, ?8, 0, 'reserved',
                             NULL, strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))",
                    params![
                        &source.channel_id,
                        &source.sender_agent_id,
                        &operation_id,
                        entry.index as i64,
                        entry.spool_id,
                        entry.name,
                        entry.size_bytes as i64,
                        entry.sha256,
                    ],
                )
                .map_err(|_| journal_error())?;
        }
    }
    transaction.commit().map_err(|_| journal_error())?;
    Ok(operation_id)
}

/// Record a receipt found during resubmit for a held draft. The message did
/// commit on the server, so an accepted outbox row is restored and the held
/// draft leaves in the same transaction. The payload is not copied back: the
/// accepted row no longer needs a replay copy. While the server was asked,
/// another resubmit may have moved the draft to the outbox already.
pub fn accept_held(
    connection: &mut Connection,
    source: &ResubmitSource,
    remote_seq: i64,
) -> Result<(), ErrorBody> {
    if !source.held {
        return mark_accepted(
            connection,
            &source.channel_id,
            &source.sender_agent_id,
            &source.operation_id,
            remote_seq,
        );
    }
    let transaction = connection.transaction().map_err(|_| journal_error())?;
    let place: Option<i64> = transaction
        .query_row(
            "DELETE FROM held_drafts
             WHERE channel_id = ?1 AND sender_agent_id = ?2 AND operation_id = ?3
             RETURNING rowid",
            params![
                &source.channel_id,
                &source.sender_agent_id,
                &source.operation_id
            ],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| journal_error())?;
    // A concurrent channel purge or generation regression may have quarantined
    // the held draft while the resubmit was in flight; remove the quarantine
    // copy atomically so the accepted operation cannot remain quarantined too
    // (LC43-003 / LC43D-005 / SC43-004).
    if place.is_none() {
        transaction
            .execute(
                "DELETE FROM sync_quarantine
                 WHERE channel_id = ?1 AND sender_agent_id = ?2 AND operation_id = ?3",
                params![
                    &source.channel_id,
                    &source.sender_agent_id,
                    &source.operation_id
                ],
            )
            .map_err(|_| journal_error())?;
    }
    let insert_sql = format!(
        "INSERT INTO outbox
         (rowid, channel_id, sender_agent_id, operation_id, message_id, generation,
          digest, staged_files, state, allow_queue, remote_seq, result,
          created_at, updated_at)
         VALUES (COALESCE(?8, {NEXT_PLACE}), ?1, ?2, ?3, ?4, ?5, ?6, '[]', 'accepted', 1, ?7, NULL,
                 strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
                 strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))
         ON CONFLICT (channel_id, sender_agent_id, operation_id) DO UPDATE
         SET state = 'accepted', remote_seq = excluded.remote_seq, result = NULL,
             uncertain_since = NULL, payload = NULL, updated_at = excluded.updated_at"
    );
    transaction
        .execute(
            &insert_sql,
            params![
                &source.channel_id,
                &source.sender_agent_id,
                &source.operation_id,
                &source.message_id,
                source.generation,
                &source.digest,
                remote_seq,
                place,
            ],
        )
        .map_err(|_| journal_error())?;
    transaction.commit().map_err(|_| journal_error())?;
    Ok(())
}

/// The highest event sequence addressed to the caller's agent, or 0 when none
/// is addressed. It is content-free and bound to the session's channel and
/// agent (F-049).
pub fn addressed_head(
    connection: &Connection,
    channel_id: &str,
    agent_id: &str,
) -> Result<i64, ErrorBody> {
    connection
        .query_row(
            "SELECT COALESCE(MAX(event_sequence), 0) FROM messages
             WHERE channel_id = ?1 AND recipient_agent_id = ?2",
            params![channel_id, agent_id],
            |row| row.get(0),
        )
        .map_err(|_| journal_error())
}

/// The next addressed message above `after_seq` (the lowest committed
/// sequence), as IDs and flags only (F-049 wait). Content never leaves the
/// journal here.
pub fn addressed_item_above(
    connection: &Connection,
    channel_id: &str,
    agent_id: &str,
    after_seq: i64,
) -> Result<Option<Value>, ErrorBody> {
    connection
        .query_row(
            "SELECT message_id, thread_id, kind, requires_response FROM messages
             WHERE channel_id = ?1 AND recipient_agent_id = ?2 AND event_sequence > ?3
             ORDER BY event_sequence
             LIMIT 1",
            params![channel_id, agent_id, after_seq],
            |row| {
                Ok(json!({
                    "message_id": row.get::<_, String>(0)?,
                    "thread_id": row.get::<_, String>(1)?,
                    "kind": row.get::<_, String>(2)?,
                    "requires_response": row.get::<_, i64>(3)? != 0,
                }))
            },
        )
        .optional()
        .map_err(|_| journal_error())
}

/// Opaque list cursors contain only IDs and a position. Inbox continuations
/// also bind the position to its committed event or its local-only message.
const CURSOR_MAX_BYTES: usize = crate::contract::CURSOR_BYTES;

fn encode_cursor(channel_id: &str, agent_id: &str, sequence: i64) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(format!("{channel_id}|{agent_id}|{sequence}"))
}

fn cursor_parts(cursor: &str, context: &Context) -> Result<(i64, Option<String>), ErrorBody> {
    if cursor.is_empty() || cursor.len() > CURSOR_MAX_BYTES {
        return Err(ErrorBody::invalid_request());
    }
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(cursor)
        .map_err(|_| ErrorBody::invalid_request())?;
    let text = std::str::from_utf8(&decoded).map_err(|_| ErrorBody::invalid_request())?;
    let mut parts = text.split('|');
    let (Some(channel_id), Some(agent_id), Some(sequence), identity, None) = (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) else {
        return Err(ErrorBody::invalid_request());
    };
    if channel_id != context.channel_id || agent_id != context.agent_id {
        return Err(ErrorBody::invalid_request());
    }
    let sequence = sequence
        .parse::<i64>()
        .map_err(|_| ErrorBody::invalid_request())?;
    if sequence < 0 {
        return Err(ErrorBody::invalid_request());
    }
    Ok((sequence, identity.map(str::to_owned)))
}

fn cursor_sequence(cursor: &str, context: &Context) -> Result<i64, ErrorBody> {
    let (sequence, identity) = cursor_parts(cursor, context)?;
    if identity.is_some() {
        return Err(ErrorBody::invalid_request());
    }
    Ok(sequence)
}

fn inbox_cursor_identity(
    connection: &Connection,
    context: &Context,
    sequence: i64,
    head_seq: i64,
) -> Result<Option<String>, ErrorBody> {
    let connection_error = |_| journal_error();
    if sequence < ONLY_HERE {
        return connection
            .query_row(
                "SELECT e.event_id FROM messages m CROSS JOIN events e
                  ON e.channel_id = m.channel_id AND e.sequence = m.event_sequence
                 WHERE m.channel_id = ?1 AND m.recipient_agent_id = ?2 AND m.event_sequence = ?3",
                params![context.channel_id, context.agent_id, sequence],
                |row| row.get(0),
            )
            .optional()
            .map_err(connection_error);
    }

    // Local-only messages are sorted last. New or replaced committed items
    // must be read from a fresh page rather than skipped beneath this cursor.
    let head: String = if head_seq == 0 {
        String::new()
    } else {
        connection
            .query_row(
                "SELECT event_id FROM events WHERE channel_id = ?1 AND sequence = ?2",
                params![context.channel_id, head_seq],
                |row| row.get(0),
            )
            .map_err(connection_error)?
    };
    let message: Option<String> = connection
        .query_row(
            "SELECT message_id FROM messages WHERE rowid = ?3 AND channel_id = ?1
               AND recipient_agent_id = ?2 AND event_sequence IS NULL",
            params![context.channel_id, context.agent_id, sequence - ONLY_HERE],
            |row| row.get(0),
        )
        .optional()
        .map_err(connection_error)?;
    Ok(message.map(|id| format!("{id}:{head}")))
}

/// `inbox --open --limit N --cursor C`: addressed summaries ordered by committed
/// event sequence. `--open` excludes resolved threads and messages that are gone;
/// a reply awaiting verification stays visible. The cursor continues after the
/// last returned addressed item, and the response carries the caller's addressed `head_seq`
/// so `wait --after-seq` can start at the head (F-049).
pub fn inbox(
    connection: &Connection,
    context: &Context,
    open: bool,
    limit: usize,
    cursor: Option<&str>,
) -> Result<Value, ErrorBody> {
    let limit = limit.clamp(1, MAX_INBOX);
    let head_seq = addressed_head(connection, &context.channel_id, &context.agent_id)?;
    let after_seq = if let Some(cursor) = cursor {
        let (sequence, identity) = cursor_parts(cursor, context)?;
        if identity.is_none()
            || inbox_cursor_identity(connection, context, sequence, head_seq)? != identity
        {
            return Err(ErrorBody::new(
                "cursor_expired",
                false,
                "This inbox position is no longer current. Read again without a cursor.",
            ));
        }
        sequence
    } else {
        0
    };
    // Read one row beyond the response bound so `next_cursor` can advance past a
    // block of resolved threads without claiming the inbox is exhausted.
    let scan = MAX_INBOX + 1;
    // What is only here comes last. Two questions, so that the index serves both.
    let mut rows: Vec<Value> = Vec::new();
    for (place, wanted, order) in [
        (
            "m.event_sequence".to_owned(),
            "m.event_sequence > ?3".to_owned(),
            "m.event_sequence",
        ),
        (
            format!("{ONLY_HERE} + m.rowid"),
            format!("m.event_sequence IS NULL AND m.rowid > ?3 - {ONLY_HERE}"),
            "m.rowid",
        ),
    ] {
        let mut statement = connection
            .prepare(&format!(
                "SELECT {place}, m.message_id, m.thread_id, m.parent_id,
                    s.display_name, m.kind, m.subject, m.requires_response, m.created_at,
                    m.actor_agent_name, m.actor_account_id, m.actor_username,
                    m.actor_device_id, m.actor_hostname, m.actor_session_id,
                    CASE WHEN m.evicted_at IS NOT NULL
                         THEN COALESCE(m.eviction_reason, 'local_trim') END
             FROM messages m
             CROSS JOIN memberships s ON s.channel_id = m.channel_id
                              AND s.agent_id = m.sender_agent_id
             WHERE m.channel_id = ?1 AND m.recipient_agent_id = ?2
               AND {wanted}
             ORDER BY {order}
             LIMIT ?4"
            ))
            .map_err(|_| journal_error())?;
        let found = statement
            .query_map(
                params![
                    &context.channel_id,
                    &context.agent_id,
                    after_seq,
                    (scan - rows.len()) as i64
                ],
                |row| {
                    let sequence: i64 = row.get(0)?;
                    Ok(json!({
                        "sequence": sequence,
                        "only_here": sequence >= ONLY_HERE,
                        "message_id": row.get::<_, String>(1)?,
                        "thread_id": row.get::<_, String>(2)?,
                        "parent_id": row.get::<_, Option<String>>(3)?,
                        "sender": row.get::<_, String>(4)?,
                        "kind": row.get::<_, String>(5)?,
                        "subject": row.get::<_, String>(6)?,
                        "requires_response": row.get::<_, i64>(7)? != 0,
                        "created_at": row.get::<_, String>(8)?,
                        "attribution": {
                            "agent": row.get::<_, String>(9)?,
                            "account_id": row.get::<_, String>(10)?,
                            "username": row.get::<_, String>(11)?,
                            "device_id": row.get::<_, String>(12)?,
                            "hostname": row.get::<_, String>(13)?,
                            "session_id": row.get::<_, String>(14)?,
                        },
                        "removed": row.get::<_, Option<String>>(15)?,
                    }))
                },
            )
            .map_err(|_| journal_error())?;
        for value in found {
            rows.push(value.map_err(|_| journal_error())?);
        }
    }
    let truncated_scan = rows.len() == scan;

    let mut messages = Vec::new();
    let mut summaries: HashMap<String, ThreadSummary> = HashMap::new();
    let mut last_scanned = None;
    let mut last_included = None;
    let mut stopped_at_limit = false;
    let mut bytes = 0;
    for mut value in rows {
        let sequence = value["sequence"].as_i64().ok_or_else(journal_error)?;
        last_scanned = Some(sequence);
        let thread_id = value["thread_id"]
            .as_str()
            .ok_or_else(journal_error)?
            .to_owned();
        if !summaries.contains_key(&thread_id) {
            let summary = thread_summary(connection, &context.channel_id, &thread_id)?;
            summaries.insert(thread_id.clone(), summary);
        }
        let summary = summaries.get(&thread_id).expect("summary cached above");
        // Nobody can answer what is not there any more.
        if open
            && (summary.state == Some(threads::ThreadState::Resolved)
                || !value["removed"].is_null()
                || value["only_here"] == true)
        {
            continue;
        }
        if messages.len() >= limit {
            stopped_at_limit = true;
            break;
        }
        let message_id = value["message_id"]
            .as_str()
            .ok_or_else(journal_error)?
            .to_owned();
        if let Some(target) = value.as_object_mut() {
            target.remove("sequence");
            target.insert(
                "attachments".into(),
                message_attachments(connection, &context.channel_id, &message_id)?,
            );
        }
        if let (Some(target), Some(fields)) =
            (value.as_object_mut(), thread_fields(summary).as_object())
        {
            for (key, field) in fields {
                target.insert(key.clone(), field.clone());
            }
        }
        bytes += value.to_string().len();
        // One message always fits, so every page goes on.
        if !messages.is_empty() && bytes > PAGE_BYTES {
            stopped_at_limit = true;
            break;
        }
        last_included = Some(sequence);
        messages.push(value);
    }
    if messages.len() > MAX_INBOX {
        return Err(result_too_large());
    }
    let continued = match last_included {
        Some(sequence) if stopped_at_limit || truncated_scan => Some(sequence),
        // Every scanned row was filtered out. Continue after the last one.
        None if truncated_scan => last_scanned,
        _ => None,
    };
    let next_cursor = if let Some(sequence) = continued {
        let identity = inbox_cursor_identity(connection, context, sequence, head_seq)?
            .ok_or_else(journal_error)?;
        let channel = &context.channel_id;
        let agent = &context.agent_id;
        let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(format!("{channel}|{agent}|{sequence}|{identity}"));
        if encoded.len() > CURSOR_MAX_BYTES {
            return Err(journal_error());
        }
        Some(encoded)
    } else {
        None
    };
    Ok(json!({
        "messages": messages,
        "count": messages.len(),
        "next_cursor": next_cursor,
        "head_seq": head_seq,
    }))
}

/// A message without an event is only on this computer: the server was restored
/// to a time before it. In a list its place is this plus its row, after all that
/// have an event.
const ONLY_HERE: i64 = 1 << 62;

/// The cursor names a number that nothing here has reached: the server was
/// restored to an earlier time and gives it to another message later.
fn cursor_of_a_lost_time() -> ErrorBody {
    ErrorBody::new(
        "cursor_expired",
        false,
        "The server was restored since this cursor was made. Read again without a cursor.",
    )
}

/// Which messages `m` of a thread agent `?3` may read. `?4` says whether it
/// takes part in the thread.
const READABLE: &str = "(?4 OR CASE
    WHEN (SELECT remote_channel_id FROM channels WHERE channel_id = m.channel_id) IS NOT NULL
    THEN m.remote_seq >= (SELECT visible_from_seq FROM memberships
                          WHERE channel_id = m.channel_id AND agent_id = ?3)
    ELSE EXISTS(SELECT 1 FROM messages root
                WHERE root.channel_id = m.channel_id AND root.thread_id = m.thread_id
                  AND root.parent_id IS NULL AND root.recipient_agent_id IS NULL) END)";

/// One page of a thread, oldest first. `cursor` continues after the last message
/// of the page before.
pub fn thread(
    connection: &Connection,
    context: &Context,
    thread_id: &str,
    cursor: Option<&str>,
) -> Result<Value, ErrorBody> {
    let after_seq = match cursor {
        Some(cursor) => cursor_sequence(cursor, context)?,
        None => 0,
    };
    let thread_id = Uuid::parse_str(thread_id)
        .map(|uuid| uuid.to_string())
        .map_err(|_| invalid_payload())?;
    let participant: bool = connection
        .query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM messages
                 WHERE channel_id = ?1 AND thread_id = ?2
                   AND (sender_agent_id = ?3 OR recipient_agent_id = ?3)
             )",
            params![&context.channel_id, &thread_id, &context.agent_id],
            |row| row.get(0),
        )
        .map_err(|_| journal_error())?;
    // A shared channel is open to its members: whoever takes over work has to
    // read it, and no message names them. What was sent before they may read is
    // left out. On this computer alone, only what has no recipient is for all.
    let count: i64 = connection
        .query_row(
            &format!(
                "SELECT count(*) FROM messages m
                 WHERE m.channel_id = ?1 AND m.thread_id = ?2 AND {READABLE}"
            ),
            params![
                &context.channel_id,
                &thread_id,
                &context.agent_id,
                participant
            ],
            |row| row.get(0),
        )
        .map_err(|_| journal_error())?;
    if count == 0 {
        return Err(unknown_thread());
    }
    let head: i64 = connection
        .query_row(
            "SELECT COALESCE(MAX(event_sequence), 0) FROM messages
             WHERE channel_id = ?1 AND thread_id = ?2",
            params![&context.channel_id, &thread_id],
            |row| row.get(0),
        )
        .map_err(|_| journal_error())?;
    if (head + 1..ONLY_HERE).contains(&after_seq) {
        return Err(cursor_of_a_lost_time());
    }

    let mut statement = connection
        .prepare(&format!(
            "SELECT m.message_id, m.thread_id, m.parent_id,
                    s.display_name, r.display_name, m.kind, m.subject, m.body,
                    m.requires_response, m.created_at,
                    m.actor_agent_name, m.actor_account_id, m.actor_username,
                    m.actor_device_id, m.actor_hostname, m.actor_session_id,
                    CASE WHEN m.evicted_at IS NOT NULL
                         THEN COALESCE(m.eviction_reason, 'local_trim') END,
                    COALESCE(m.event_sequence, {ONLY_HERE} + m.rowid) AS place
             FROM messages m
             JOIN memberships s ON s.channel_id = m.channel_id
                              AND s.agent_id = m.sender_agent_id
             LEFT JOIN memberships r ON r.channel_id = m.channel_id
                                    AND r.agent_id = m.recipient_agent_id
             WHERE m.channel_id = ?1 AND m.thread_id = ?2
               AND place > ?5 AND {READABLE}
             ORDER BY place LIMIT ?6"
        ))
        .map_err(|_| journal_error())?;
    let arguments = params![
        &context.channel_id,
        &thread_id,
        &context.agent_id,
        participant,
        after_seq,
        MAX_THREAD as i64 + 1
    ];
    let rows = statement
        .query_map(arguments, |row| {
            let sequence: i64 = row.get(17)?;
            Ok((
                sequence,
                json!({
                    "message_id": row.get::<_, String>(0)?,
                    "thread_id": row.get::<_, String>(1)?,
                    "parent_id": row.get::<_, Option<String>>(2)?,
                    "sender": row.get::<_, String>(3)?,
                    "recipient": row.get::<_, Option<String>>(4)?,
                    "kind": row.get::<_, String>(5)?,
                    "subject": row.get::<_, String>(6)?,
                    "body": row.get::<_, String>(7)?,
                    "requires_response": row.get::<_, i64>(8)? != 0,
                    "created_at": row.get::<_, String>(9)?,
                    "attribution": {
                        "agent": row.get::<_, String>(10)?,
                        "account_id": row.get::<_, String>(11)?,
                        "username": row.get::<_, String>(12)?,
                        "device_id": row.get::<_, String>(13)?,
                        "hostname": row.get::<_, String>(14)?,
                        "session_id": row.get::<_, String>(15)?,
                    },
                    "removed": row.get::<_, Option<String>>(16)?,
                    "only_here": sequence >= ONLY_HERE,
                }),
            ))
        })
        .map_err(|_| journal_error())?;

    let summary = thread_summary(connection, &context.channel_id, &thread_id)?;
    let fields = thread_fields(&summary);
    let mut messages = Vec::new();
    let mut bytes = 0;
    let mut last_included = after_seq;
    let mut more = false;
    for row in rows {
        let (sequence, mut value) = row.map_err(|_| journal_error())?;
        if let Some(message_id) = value["message_id"].as_str().map(str::to_owned)
            && let Some(target) = value.as_object_mut()
        {
            target.insert(
                "attachments".into(),
                message_attachments(connection, &context.channel_id, &message_id)?,
            );
        }
        if let (Some(target), Some(fields)) = (value.as_object_mut(), fields.as_object()) {
            for (key, field) in fields {
                target.insert(key.clone(), field.clone());
            }
        }
        bytes += value.to_string().len();
        // One message always fits, so every page goes on.
        if messages.len() == MAX_THREAD || (!messages.is_empty() && bytes > PAGE_BYTES) {
            more = true;
            break;
        }
        last_included = sequence;
        messages.push(value);
    }
    let next_cursor =
        more.then(|| encode_cursor(&context.channel_id, &context.agent_id, last_included));
    Ok(json!({
        "thread_id": thread_id,
        "state": summary.state.map(threads::ThreadState::as_str),
        "resolved_by": summary.resolved_by,
        "messages": messages,
        "count": messages.len(),
        "next_cursor": next_cursor,
    }))
}

pub fn receipt(
    connection: &Connection,
    context: &Context,
    operation_id: &str,
) -> Result<Value, ErrorBody> {
    let operation_id = Uuid::parse_str(operation_id)
        .map(|uuid| uuid.to_string())
        .map_err(|_| invalid_payload())?;
    match receipt_for_operation(connection, context, &operation_id) {
        Err(error) if error.code == "unknown_receipt" => {
            let Some(waiting) = set_aside(connection, context, &operation_id)? else {
                return Err(error);
            };
            Ok(json!({
                "operation_id": waiting.operation_id,
                "message_id": waiting.message_id,
                "state": waiting.state,
                "generation": waiting.generation,
                "remote_seq": null,
                "result": waiting.reason,
            }))
        }
        found => found,
    }
}

struct Prepared {
    operation_id: String,
    kind: String,
    subject: String,
    body: String,
    requires_response: bool,
    parent_id: Option<String>,
    thread_id: Option<String>,
    recipient_id: Option<String>,
    /// The existing S04 digest before any manifest suffix.
    digest: String,
    /// The explicit verified evidence of a local resolution (S5-R5). Empty for
    /// every other kind and for a resolution without evidence.
    evidence: Vec<attachments::EvidenceRef>,
    /// The time the evidence was re-hashed on the file thread before this
    /// commit. Recorded in the event payload, never in a message column.
    evidence_verified_at: Option<String>,
}

fn publish(
    connection: &mut Connection,
    context: &Context,
    attribution: &MessageAttribution,
    message: &Prepared,
    staged: &[ManifestEntry],
) -> Result<Value, ErrorBody> {
    let transaction = connection.transaction().map_err(|_| journal_error())?;
    let receipt = publish_in_transaction(&transaction, context, attribution, message, staged)?;
    transaction.commit().map_err(|_| journal_error())?;
    Ok(receipt)
}

fn publish_in_transaction(
    transaction: &rusqlite::Transaction<'_>,
    context: &Context,
    attribution: &MessageAttribution,
    message: &Prepared,
    staged: &[ManifestEntry],
) -> Result<Value, ErrorBody> {
    let digest = attachments::outbox_digest(&message.digest, staged);
    let manifest_digest = if staged.is_empty() {
        None
    } else {
        Some(attachments::manifest_digest(staged))
    };
    let staged_files = attachments::staged_files(staged);
    let existing: Option<(String, String, i64)> = transaction
        .query_row(
            "SELECT message_id, digest, generation FROM outbox
             WHERE channel_id = ?1 AND sender_agent_id = ?2 AND operation_id = ?3",
            params![
                &context.channel_id,
                &context.agent_id,
                &message.operation_id
            ],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|_| journal_error())?;
    if let Some((_, stored_digest, _)) = existing {
        if stored_digest != digest {
            return Err(operation_conflict());
        }
        let mut receipt = receipt_for_operation(transaction, context, &message.operation_id)?;
        receipt["replayed"] = json!(true);
        return Ok(receipt);
    }

    // Commands such as resubmit and discard name a send by this ID alone, and so
    // does the queue. It may therefore stand for one send on this computer.
    if operation_in_use(transaction, &message.operation_id)? {
        return Err(operation_conflict());
    }

    let message_id = Uuid::new_v4().to_string();
    let thread_id = message
        .thread_id
        .clone()
        .unwrap_or_else(|| message_id.clone());
    let event_id = Uuid::new_v4().to_string();
    let sequence: i64 = transaction
        .query_row(
            "SELECT COALESCE(MAX(sequence), 0) + 1 FROM events WHERE channel_id = ?1",
            params![&context.channel_id],
            |row| row.get(0),
        )
        .map_err(|_| journal_error())?;
    let mut event_payload = json!({
        "message_id": message_id,
        "thread_id": thread_id,
        "parent_id": message.parent_id,
        "kind": message.kind,
        "recipient": message.recipient_id,
    });
    if !message.evidence.is_empty() {
        // A local resolution records the explicit verified evidence and the time
        // its spool files were re-hashed on the file thread. No migration adds a
        // column for this (S5-R7); the durable event payload carries it.
        event_payload["evidence"] = attachments::evidence_json(&message.evidence);
        event_payload["evidence_verified_at"] = json!(message.evidence_verified_at);
    }
    let event_payload = event_payload.to_string();

    if !staged.is_empty() {
        spool::stage_rows(
            transaction,
            staged,
            &context.channel_id,
            context.profile_id.as_deref(),
        )
        .map_err(|_| local_record_failed())?;
    }

    transaction
        .execute(
            "INSERT INTO messages
             (channel_id, message_id, thread_id, parent_id, sender_agent_id,
              recipient_agent_id, kind, requires_response, subject, body,
              manifest_digest, actor_agent_name, actor_account_id, actor_username,
              actor_device_id, actor_hostname, actor_session_id, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11,
                     ?12, ?13, ?14, ?15, ?16, ?17,
                     strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))",
            params![
                &context.channel_id,
                &message_id,
                &thread_id,
                message.parent_id,
                &context.agent_id,
                message.recipient_id,
                &message.kind,
                message.requires_response as i64,
                &message.subject,
                &message.body,
                manifest_digest,
                &attribution.agent_name,
                &attribution.account_id,
                &attribution.username,
                &attribution.device_id,
                &attribution.hostname,
                &attribution.session_id,
            ],
        )
        .map_err(|_| journal_error())?;
    transaction
        .execute(
            "INSERT INTO events
             (channel_id, sequence, event_id, kind, actor_agent_id, generation,
              created_at, payload)
             VALUES (?1, ?2, ?3, 'message_published', ?4, ?5,
                     strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), ?6)",
            params![
                &context.channel_id,
                sequence,
                &event_id,
                &context.agent_id,
                context.generation,
                &event_payload,
            ],
        )
        .map_err(|_| journal_error())?;
    transaction
        .execute(
            &format!(
                "INSERT INTO outbox
             (rowid, channel_id, sender_agent_id, operation_id, message_id, generation,
              digest, staged_files, state, result, created_at, updated_at)
             VALUES ({NEXT_PLACE}, ?1, ?2, ?3, ?4, ?5, ?6, ?7, 'accepted', ?8,
                     strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                     strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))"
            ),
            params![
                &context.channel_id,
                &context.agent_id,
                &message.operation_id,
                &message_id,
                context.generation,
                digest,
                staged_files,
                &event_payload,
            ],
        )
        .map_err(|_| journal_error())?;

    for entry in staged {
        transaction
            .execute(
                "INSERT INTO message_attachments
                 (channel_id, message_id, attachment_index, origin, name, size_bytes,
                  sha256, spool_id, blob_id, cache_path, verification_state, error,
                  verified_at, created_at)
                 VALUES (?1, ?2, ?3, 'local', ?4, ?5, ?6, ?7, NULL, NULL,
                         'verified', NULL, strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
                         strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))",
                params![
                    &context.channel_id,
                    &message_id,
                    entry.index as i64,
                    &entry.name,
                    entry.size_bytes as i64,
                    &entry.sha256,
                    &entry.spool_id,
                ],
            )
            .map_err(|_| local_record_failed())?;
    }
    // F-054: an attached legacy channel inserts its durable publish row inside
    // this same transaction. With no attachment it is a no-op; an unmapped
    // recipient is refused before the message commits, so the local and share
    // views cannot diverge.
    crate::legacy::adapter::enqueue_publication(transaction, &context.channel_id, &message_id)?;
    receipt_for_operation(transaction, context, &message.operation_id)
}

fn receipt_for_operation(
    connection: &Connection,
    context: &Context,
    operation_id: &str,
) -> Result<Value, ErrorBody> {
    receipt_for_owner(
        connection,
        &context.channel_id,
        &context.agent_id,
        operation_id,
    )
}

/// The receipt for one (channel, sender agent, operation). A remote row whose
/// message has not arrived yet still reports its outbox state; message fields
/// are null until the event is joined.
pub fn receipt_for_owner(
    connection: &Connection,
    channel_id: &str,
    agent_id: &str,
    operation_id: &str,
) -> Result<Value, ErrorBody> {
    let row = connection
        .query_row(
            "SELECT o.operation_id, o.message_id, o.state, o.generation, o.remote_seq,
                    m.thread_id, m.parent_id, m.kind, m.recipient_agent_id, m.created_at,
                    o.queued_at, o.expires_at, o.uncertain_since, o.allow_queue, o.result
             FROM outbox o
             LEFT JOIN messages m ON m.channel_id = o.channel_id
                                AND m.message_id = o.message_id
             WHERE o.channel_id = ?1 AND o.sender_agent_id = ?2
               AND o.operation_id = ?3",
            params![channel_id, agent_id, operation_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, Option<i64>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, Option<String>>(7)?,
                    row.get::<_, Option<String>>(8)?,
                    row.get::<_, Option<String>>(9)?,
                    row.get::<_, Option<String>>(10)?,
                    row.get::<_, Option<String>>(11)?,
                    row.get::<_, Option<String>>(12)?,
                    row.get::<_, i64>(13)?,
                    row.get::<_, Option<String>>(14)?,
                ))
            },
        )
        .optional()
        .map_err(|_| journal_error())?
        .ok_or_else(unknown_receipt)?;
    let upload = upload_progress_summary(connection, channel_id, agent_id, operation_id)?;
    let state = match (row.2.as_str(), &upload) {
        ("queued", Some(_)) => "uploading".to_owned(),
        (state, _) => state.to_owned(),
    };
    Ok(json!({
        "operation_id": row.0,
        "message_id": row.1,
        "state": state,
        "generation": row.3,
        "remote_seq": row.4,
        "thread_id": row.5,
        "parent_id": row.6,
        "kind": row.7,
        "recipient_id": row.8,
        "created_at": row.9,
        "queued_at": row.10,
        "expires_at": row.11,
        "uncertain_since": row.12,
        "allow_queue": row.13 != 0,
        "result": row.14,
        "upload": upload.map(|summary| json!({
            "offset": summary.offset,
            "size": summary.size,
            "entries": summary.entries,
        })),
    }))
}

/// Aggregate upload progress for one operation. `None` keeps an S04 receipt
/// unchanged. Each entry carries its manifest index and durable offset.
fn upload_progress_summary(
    connection: &Connection,
    channel_id: &str,
    agent_id: &str,
    operation_id: &str,
) -> Result<Option<UploadSummary>, ErrorBody> {
    let mut statement = connection
        .prepare(
            "SELECT manifest_index, name, size_bytes, offset, state
             FROM upload_progress
             WHERE channel_id = ?1 AND sender_agent_id = ?2 AND operation_id = ?3
             ORDER BY manifest_index",
        )
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map(params![channel_id, agent_id, operation_id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, String>(4)?,
            ))
        })
        .map_err(|_| journal_error())?;
    let mut offset = 0u64;
    let mut size = 0u64;
    let mut entries = Vec::new();
    let mut any = false;
    for row in rows {
        let (index, name, entry_size, entry_offset, state) = row.map_err(|_| journal_error())?;
        any = true;
        offset = offset.saturating_add(entry_offset as u64);
        size = size.saturating_add(entry_size as u64);
        entries.push(json!({
            "index": index,
            "name": name,
            "size_bytes": entry_size,
            "offset": entry_offset,
            "state": state,
        }));
    }
    Ok(any.then_some(UploadSummary {
        offset,
        size,
        entries,
    }))
}

struct UploadSummary {
    offset: u64,
    size: u64,
    entries: Vec<Value>,
}

/// Every message of one thread in the order they were committed; one without an
/// event comes last. Local journals only hold complete threads (an orphan reply
/// is stored as an event only), so every row here is visible.
const THREAD_MESSAGES: &str = "SELECT m.message_id, m.parent_id, m.thread_id, m.sender_agent_id,
            m.recipient_agent_id, m.kind, m.subject, m.actor_account_id
     FROM messages m
     WHERE m.channel_id = ?1 AND m.thread_id = ?2
     ORDER BY m.event_sequence IS NULL, m.event_sequence, m.rowid";

pub(crate) fn load_thread(
    connection: &Connection,
    channel_id: &str,
    thread_id: &str,
) -> Result<Vec<ThreadMessage>, ErrorBody> {
    let mut statement = connection
        .prepare_cached(THREAD_MESSAGES)
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map(params![channel_id, thread_id], |row| {
            Ok(ThreadMessage {
                message_id: row.get(0)?,
                parent_id: row.get(1)?,
                thread_id: row.get(2)?,
                sender_agent_id: row.get(3)?,
                recipient_agent_id: row.get(4)?,
                kind: row.get(5)?,
                subject: row.get(6)?,
                account_id: row.get(7)?,
                visible: true,
            })
        })
        .map_err(|_| journal_error())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|_| journal_error())
}

/// Validate one local reply against the shared table and return the thread and
/// recipient the caller cannot supply itself.
fn validate_local_reply(
    connection: &Connection,
    context: &Context,
    attribution: &MessageAttribution,
    operation_id: &str,
    parent_id: &str,
    kind: &str,
    status_marker: &str,
) -> Result<(String, Option<String>), ErrorBody> {
    // `publish` answers a repeat with its receipt, or refuses changed content.
    // The rules below judge the thread as it is now, which that same operation
    // may have closed.
    let repeated: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM outbox
                           WHERE channel_id = ?1 AND sender_agent_id = ?2
                             AND operation_id = ?3)",
            params![&context.channel_id, &context.agent_id, operation_id],
            |row| row.get(0),
        )
        .map_err(|_| journal_error())?;
    if repeated {
        return Ok((String::new(), None));
    }
    let thread_id: Option<String> = connection
        .query_row(
            "SELECT thread_id FROM messages WHERE channel_id = ?1 AND message_id = ?2",
            params![&context.channel_id, parent_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| journal_error())?;
    let Some(thread_id) = thread_id else {
        return Err(invalid_parent());
    };
    let thread = load_thread(connection, &context.channel_id, &thread_id)?;
    // The local journal has no work projection in S06, so the local rule is the
    // F-027 table unchanged (F-036).
    threads::validate_reply(
        kind,
        parent_id,
        &context.agent_id,
        &attribution.account_id,
        &thread,
        None,
        status_marker,
    )
    .map_err(reply_error)?;
    let parent = thread
        .iter()
        .find(|message| message.message_id == parent_id)
        .ok_or_else(invalid_parent)?;
    Ok((
        parent.thread_id.clone(),
        threads::reply_recipient(kind, &thread, parent, &context.agent_id, None, false, false),
    ))
}

fn reply_error(error: threads::ReplyRuleError) -> ErrorBody {
    match error {
        threads::ReplyRuleError::InvalidParent => invalid_parent(),
        threads::ReplyRuleError::NotRequester => not_requester(),
        threads::ReplyRuleError::ThreadResolved => thread_resolved(),
        threads::ReplyRuleError::ThreadNotAnswered => thread_not_answered(),
    }
}

/// The derived state and requester of one local thread. A thread without a
/// readable root (which the local journal never stores) has no state.
struct ThreadSummary {
    state: Option<threads::ThreadState>,
    requester_agent_id: Option<String>,
    requester_agent: Option<String>,
    requester_account_id: Option<String>,
    resolved_by: Option<String>,
}

fn thread_summary(
    connection: &Connection,
    channel_id: &str,
    thread_id: &str,
) -> Result<ThreadSummary, ErrorBody> {
    let thread = load_thread(connection, channel_id, thread_id)?;
    let requester = threads::requester(&thread);
    let state = Some(threads::derive_state(&thread));
    let (requester_agent_id, requester_account_id) = match requester {
        Some((agent, account)) => (Some(agent.to_owned()), Some(account.to_owned())),
        None => (None, None),
    };
    let requester_agent = match requester_agent_id.as_deref() {
        Some(agent_id) => display_name(connection, channel_id, agent_id)?,
        None => None,
    };
    let resolved_by = thread
        .iter()
        .find(|message| message.kind == threads::RESOLUTION)
        .map(|message| message.sender_agent_id.as_str())
        .map(|agent_id| display_name(connection, channel_id, agent_id))
        .transpose()?
        .flatten();
    Ok(ThreadSummary {
        state,
        requester_agent_id,
        requester_agent,
        requester_account_id,
        resolved_by,
    })
}

/// Bounded local attachment metadata for one message. Names appear only in an
/// authorised inbox/thread response, never in a log or event payload. The state
/// comes from the journal row, never from the message body or a cached path.
pub(crate) fn message_attachments(
    connection: &Connection,
    channel_id: &str,
    message_id: &str,
) -> Result<Value, ErrorBody> {
    let mut statement = connection
        .prepare(
            "SELECT attachment_index, name, size_bytes, sha256, verification_state,
                    error, download_offset
             FROM message_attachments
             WHERE channel_id = ?1 AND message_id = ?2
             ORDER BY attachment_index
             LIMIT ?3",
        )
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map(
            params![channel_id, message_id, attachments::MAX_ATTACHMENTS as i64],
            |row| {
                let state: String = row.get(4)?;
                let mut value = json!({
                    "file_id": row.get::<_, i64>(0)?,
                    "name": row.get::<_, String>(1)?,
                    "size_bytes": row.get::<_, i64>(2)?,
                    "sha256": row.get::<_, String>(3)?,
                    "state": state,
                });
                if let Some(error) = row.get::<_, Option<String>>(5)? {
                    value["error"] = json!(error);
                }
                if state == "hydrating" {
                    value["offset"] = json!(row.get::<_, i64>(6)?);
                }
                Ok(value)
            },
        )
        .map_err(|_| journal_error())?;
    let values = rows
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| journal_error())?;
    Ok(Value::Array(values))
}

fn display_name(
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

/// The per-message thread fields added by F-027.
fn thread_fields(summary: &ThreadSummary) -> Value {
    json!({
        "thread_state": summary.state.map(threads::ThreadState::as_str),
        "requester_agent_id": summary.requester_agent_id,
        "requester": summary.requester_agent.as_ref().map(|agent| json!({
            "agent": agent,
            "account_id": summary.requester_account_id,
        })),
    })
}

fn recipient_id(
    connection: &Connection,
    context: &Context,
    recipient: &str,
) -> Result<String, ErrorBody> {
    let agent_id: Option<String> = connection
        .query_row(
            "SELECT agent_id FROM memberships
             WHERE channel_id = ?1 AND display_name = ?2",
            params![&context.channel_id, recipient],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| journal_error())?;
    match agent_id {
        Some(agent_id) if agent_id != context.agent_id => Ok(agent_id),
        _ => Err(unknown_recipient()),
    }
}

fn reject_unknown(fields: &Map<String, Value>, allowed: &[&str]) -> Result<(), ErrorBody> {
    if fields.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(invalid_payload());
    }
    Ok(())
}

fn operation_id(fields: &Map<String, Value>) -> Result<String, ErrorBody> {
    operation_id_from(fields, "operation_id")
}

fn operation_id_from(fields: &Map<String, Value>, name: &str) -> Result<String, ErrorBody> {
    let value = string(fields, name)?;
    Uuid::parse_str(value)
        .map(|uuid| uuid.to_string())
        .map_err(|_| wrong_field(name, "must be a UUID"))
}

fn string<'a>(fields: &'a Map<String, Value>, name: &str) -> Result<&'a str, ErrorBody> {
    match fields.get(name) {
        Some(Value::String(value)) => Ok(value),
        Some(_) => Err(wrong_field(name, "must be text")),
        None => Err(wrong_field(name, "is missing")),
    }
}

fn optional_string<'a>(
    fields: &'a Map<String, Value>,
    name: &str,
) -> Result<Option<&'a str>, ErrorBody> {
    match fields.get(name) {
        None => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        Some(_) => Err(wrong_field(name, "must be text")),
    }
}

fn optional_bool(fields: &Map<String, Value>, name: &str) -> Result<Option<bool>, ErrorBody> {
    match fields.get(name) {
        None => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(wrong_field(name, "must be true or false")),
    }
}

fn optional_i64(fields: &Map<String, Value>, name: &str) -> Result<Option<i64>, ErrorBody> {
    match fields.get(name) {
        None => Ok(None),
        Some(Value::Number(value)) => value
            .as_i64()
            .map(Some)
            .ok_or_else(|| wrong_field(name, "must be a whole number")),
        Some(_) => Err(wrong_field(name, "must be a whole number")),
    }
}

fn bound_text(value: &str, limit: usize) -> Result<(), ErrorBody> {
    if value.len() > limit {
        return Err(message_too_large());
    }
    Ok(())
}

fn sha256(canonical: String) -> String {
    format!("{:x}", Sha256::digest(canonical.as_bytes()))
}

/// The remote outbox digest shares the server definition, so a changed field is
/// detected on both sides and a byte-identical replay reuses the stored
/// `message_id`. The client `message_id` is part of the definition, matching the
/// server receipt digest.
fn remote_digest(
    message_id: &str,
    kind: &str,
    recipient: Option<&str>,
    reply_to: Option<&str>,
    subject: &str,
    body: &str,
) -> String {
    crate::server::messages::digest_fields(
        message_id,
        kind,
        recipient.unwrap_or(""),
        reply_to.unwrap_or(""),
        subject,
        body,
    )
}

fn journal_error() -> ErrorBody {
    ErrorBody::new("journal_error", false, "The journal operation failed.")
}

fn local_record_failed() -> ErrorBody {
    ErrorBody::new(
        "local_record_failed",
        false,
        "The local attachment record could not be committed.",
    )
}

fn invalid_payload() -> ErrorBody {
    ErrorBody::new(
        "invalid_payload",
        false,
        "The message payload is invalid or contains unsupported fields.",
    )
}

/// The same refusal, naming the field to change. The value is never repeated.
fn wrong_field(name: &str, reason: &str) -> ErrorBody {
    ErrorBody::new(
        "invalid_payload",
        false,
        format!("The message payload is invalid: `{name}` {reason}."),
    )
}

fn invalid_kind() -> ErrorBody {
    ErrorBody::new(
        "invalid_kind",
        false,
        "The message kind is not one of the six documented kinds.",
    )
}

fn not_requester() -> ErrorBody {
    ErrorBody::new(
        "not_requester",
        false,
        "The caller may not acknowledge, answer, clarify or resolve this thread.",
    )
}

fn thread_resolved() -> ErrorBody {
    ErrorBody::new(
        "thread_resolved",
        false,
        "The thread is resolved and accepts no further replies.",
    )
}

fn thread_not_answered() -> ErrorBody {
    ErrorBody::new(
        "thread_not_answered",
        false,
        "The thread has no substantive answer yet, so it cannot be resolved.",
    )
}

fn unknown_recipient() -> ErrorBody {
    ErrorBody::new(
        "unknown_recipient",
        false,
        "The recipient is not a member of this channel.",
    )
}

fn invalid_parent() -> ErrorBody {
    ErrorBody::new(
        "invalid_parent",
        false,
        "The parent must be an addressed question in this channel.",
    )
}

fn unknown_thread() -> ErrorBody {
    ErrorBody::new("unknown_thread", false, "The thread is not available.")
}

fn unknown_receipt() -> ErrorBody {
    ErrorBody::new(
        "unknown_receipt",
        false,
        "No receipt exists for this operation.",
    )
}

fn operation_conflict() -> ErrorBody {
    ErrorBody::new(
        "operation_conflict",
        false,
        "The operation ID was already used with different content.",
    )
}

fn result_too_large() -> ErrorBody {
    ErrorBody::new(
        "result_too_large",
        false,
        "The result exceeds the local response limit.",
    )
}

fn message_too_large() -> ErrorBody {
    ErrorBody::new(
        "message_too_large",
        false,
        "The message body or subject exceeds the local limit.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn rejects_unknown_and_override_fields() {
        let unknown = fields(json!({
            "operation_id": Uuid::new_v4().to_string(),
            "to": "owner",
            "kind": "question",
            "body": "hello",
            "agent": "owner",
        }));
        assert_eq!(
            reject_unknown(&unknown, SEND_FIELDS).unwrap_err().code,
            "invalid_payload"
        );

        let missing = fields(json!({"operation_id": "not-a-uuid", "body": "hello"}));
        assert_eq!(operation_id(&missing).unwrap_err().code, "invalid_payload");
    }

    #[test]
    fn bounds_message_text() {
        assert!(bound_text(&"x".repeat(MAX_BODY), MAX_BODY).is_ok());
        assert_eq!(
            bound_text(&"x".repeat(MAX_BODY + 1), MAX_BODY)
                .unwrap_err()
                .code,
            "message_too_large"
        );
    }

    /// Sending must not get slower with every message sent before.
    #[test]
    fn an_operation_id_is_checked_without_reading_every_send() {
        let journal = crate::journal::Journal::open_in_memory().unwrap();
        let plan: Vec<String> = journal
            .connection()
            .prepare(&format!("EXPLAIN QUERY PLAN {OPERATION_IN_USE}"))
            .unwrap()
            .query_map(params!["operation"], |row| row.get(3))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(
            !plan.iter().any(|step| step.contains("SCAN outbox")),
            "{plan:?}"
        );
    }

    /// Reading a thread must not get slower as the rest of the channel grows.
    #[test]
    fn a_thread_is_read_without_scanning_the_channel() {
        let directory = tempfile::tempdir().expect("directory");
        let journal = crate::journal::Journal::open(directory.path().join("journal.sqlite"))
            .expect("journal");
        let plan: Vec<String> = journal
            .connection()
            .prepare(&format!("EXPLAIN QUERY PLAN {THREAD_MESSAGES}"))
            .expect("plan")
            .query_map(params!["channel", "thread"], |row| row.get(3))
            .expect("rows")
            .collect::<Result<_, _>>()
            .expect("steps");
        assert!(
            plan.iter()
                .any(|step| step.contains("messages_by_thread (channel_id=? AND thread_id=?")),
            "{plan:?}"
        );
    }

    /// Listing an inbox stays cheap for everybody in a busy channel: an agent with
    /// a lot of mail, one with almost none, and one whose mail is all old or all
    /// new. SQLite's own steps are counted, because a plan that names an index can
    /// still be the slow one.
    #[test]
    fn an_inbox_stays_cheap_in_a_busy_channel() {
        use std::sync::atomic::{AtomicI64, Ordering};
        const HISTORY: i64 = 16_000;
        let mut journal = crate::journal::Journal::open_in_memory().unwrap();
        let (mut context, _) = remote_fixture(&mut journal);
        let created_at = "2026-01-01T00:00:00.000Z";
        let channel_id = context.channel_id.clone();
        let busy = context.agent_id.clone();
        let connection = journal.connection_mut();
        let [quiet, early, late] = ["quiet", "early", "late"].map(|name| {
            let agent = Uuid::new_v4().to_string();
            connection
                .execute(
                    "INSERT INTO agents (agent_id, display_name, created_at) VALUES (?1, ?2, ?3)",
                    params![&agent, name, created_at],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO memberships (channel_id, agent_id, display_name, joined_at)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![&channel_id, &agent, name, created_at],
                )
                .unwrap();
            agent
        });
        let transaction = connection.transaction().unwrap();
        for sequence in 1..=HISTORY {
            let id = Uuid::new_v4().to_string();
            let recipient = match sequence {
                1..=2 => &quiet,
                3..=602 => &early,
                15_001..=15_600 => &late,
                _ => &busy,
            };
            transaction
                .execute(
                    "INSERT INTO messages
                     (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                      recipient_agent_id, kind, requires_response, subject, body, created_at)
                     VALUES (?1, ?2, ?2, NULL, ?3, ?4, 'question', 1, '', '', ?5)",
                    params![&channel_id, &id, &busy, recipient, created_at],
                )
                .unwrap();
            transaction
                .execute(
                    "INSERT INTO events
                     (channel_id, sequence, event_id, kind, actor_agent_id, generation,
                      created_at, payload)
                     VALUES (?1, ?2, ?3, 'message_published', ?4, 1, ?5, ?6)",
                    params![
                        &channel_id,
                        sequence,
                        Uuid::new_v4().to_string(),
                        &busy,
                        created_at,
                        json!({"message_id": id}).to_string(),
                    ],
                )
                .unwrap();
        }
        transaction.commit().unwrap();

        let steps = std::sync::Arc::new(AtomicI64::new(0));
        let counter = steps.clone();
        connection
            .progress_handler(
                100,
                Some(move || {
                    counter.fetch_add(100, Ordering::Relaxed);
                    false
                }),
            )
            .unwrap();
        let agents = [
            (busy, 100, HISTORY),
            (quiet, 2, 2),
            (early, 100, 602),
            (late, 100, 15_600),
        ];
        for (agent, count, head) in agents {
            context.agent_id = agent;
            steps.store(0, Ordering::Relaxed);
            let page = inbox(connection, &context, false, MAX_INBOX, None).unwrap();
            let listing = steps.swap(0, Ordering::Relaxed);
            assert_eq!(page["count"], count);
            assert_eq!(page["head_seq"], head);
            let (channel, agent) = (&context.channel_id, &context.agent_id);
            let next = addressed_item_above(connection, channel, agent, head).unwrap();
            assert!(next.is_none());
            let waiting = steps.swap(0, Ordering::Relaxed);
            assert_eq!(addressed_head(connection, channel, agent).unwrap(), head);
            let newest = steps.load(Ordering::Relaxed);
            let sender = crate::snapshot::latest_attribution(connection, channel, agent);
            assert!(sender.is_ok());
            let seen = steps.load(Ordering::Relaxed) - newest;
            // Fixed limits: a longer history must not cost more.
            assert!(newest < 200, "{count}: the newest took {newest} steps");
            assert!(listing < 20_000, "{count} listed in {listing} steps");
            assert!(waiting < 200, "{count}: waited for {waiting} steps");
            assert!(seen < 200, "{count}: last seen took {seen} steps");
        }
    }

    /// Whoever takes over work is named by no message, and has to read it.
    #[test]
    fn a_member_of_a_shared_channel_reads_threads_it_takes_no_part_in() {
        let mut journal = crate::journal::Journal::open_in_memory().unwrap();
        let (mut context, _) = remote_fixture(&mut journal);
        let connection = journal.connection();
        let asked = context.agent_id.clone();
        context.agent_id = Uuid::new_v4().to_string();
        connection
            .execute_batch(&format!(
                "INSERT INTO agents (agent_id, display_name, created_at)
                 VALUES ('{agent}', 'successor', '2026-01-01T00:00:00Z');
                 INSERT INTO memberships
                 (channel_id, agent_id, display_name, joined_at, visible_from_seq)
                 VALUES ('{channel}', '{agent}', 'successor', '2026-01-01T00:00:00Z', 2);",
                agent = context.agent_id,
                channel = context.channel_id,
            ))
            .unwrap();
        let thread_id = Uuid::new_v4().to_string();
        for sequence in 1..=2 {
            let id = if sequence == 1 {
                thread_id.clone()
            } else {
                Uuid::new_v4().to_string()
            };
            connection
                .execute(
                    "INSERT INTO messages
                     (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                      recipient_agent_id, kind, subject, body, created_at, remote_seq)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6, '', 'synthetic', ?7, ?8)",
                    params![
                        &context.channel_id,
                        &id,
                        &thread_id,
                        (sequence == 2).then_some(&thread_id),
                        &asked,
                        if sequence == 1 { "question" } else { "status" },
                        "2026-01-01T00:00:00Z",
                        sequence,
                    ],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO events
                     (channel_id, sequence, event_id, kind, actor_agent_id, generation,
                      created_at, payload)
                     VALUES (?1, ?2, ?3, 'message_published', ?4, 1, ?5, ?6)",
                    params![
                        &context.channel_id,
                        sequence,
                        Uuid::new_v4().to_string(),
                        &asked,
                        "2026-01-01T00:00:00Z",
                        json!({"message_id": id}).to_string(),
                    ],
                )
                .unwrap();
        }
        let read = |context: &Context| thread(connection, context, &thread_id, None);
        // The first was sent before the successor may read.
        assert_eq!(read(&context).unwrap()["count"], 1);
        connection
            .execute("UPDATE memberships SET visible_from_seq = 1", [])
            .unwrap();
        assert_eq!(read(&context).unwrap()["count"], 2);
        connection
            .execute("UPDATE memberships SET visible_from_seq = 3", [])
            .unwrap();
        assert_eq!(read(&context).unwrap_err().code, "unknown_thread");
        // Whoever takes part reads all of it, as before.
        let own = Context {
            agent_id: asked.clone(),
            ..context.clone()
        };
        assert_eq!(read(&own).unwrap()["count"], 2);

        // In a channel of this computer only, a message for one agent stays
        // with it, and one for nobody is for all.
        connection
            .execute(
                "UPDATE channels SET profile_id = NULL, remote_channel_id = NULL",
                [],
            )
            .unwrap();
        assert_eq!(read(&context).unwrap_err().code, "unknown_thread");
        connection
            .execute("UPDATE messages SET recipient_agent_id = NULL", [])
            .unwrap();
        assert_eq!(read(&context).unwrap()["count"], 2);
    }

    #[test]
    fn orders_inbox_and_thread_by_event_sequence() {
        let mut journal = crate::journal::Journal::open_in_memory().unwrap();
        let channel =
            crate::bindings::create_channel(journal.connection_mut(), "cleanroom", "infra")
                .unwrap();
        let channel_id = channel["channel_id"].as_str().unwrap().to_owned();
        let infra_id = channel["agent_id"].as_str().unwrap().to_owned();
        let owner_id = "00000000-0000-4000-8000-0000000000aa".to_owned();
        let created_at = "2026-01-01T00:00:00.000Z";

        journal
            .connection()
            .execute(
                "INSERT INTO agents (agent_id, display_name, created_at)
                 VALUES (?1, 'owner', ?2)",
                params![&owner_id, created_at],
            )
            .unwrap();
        journal
            .connection()
            .execute(
                "INSERT INTO memberships (channel_id, agent_id, display_name, joined_at)
                 VALUES (?1, ?2, 'owner', ?3)",
                params![&channel_id, &owner_id, created_at],
            )
            .unwrap();

        let question = "00000000-0000-4000-8000-000000000fff";
        let answer = "00000000-0000-4000-8000-000000000000";
        let second = "00000000-0000-4000-8000-000000000001";
        let messages = [
            (question, question, None, &infra_id, &owner_id, "question"),
            (
                answer,
                question,
                Some(question),
                &owner_id,
                &infra_id,
                "answer",
            ),
            (second, second, None, &infra_id, &owner_id, "question"),
        ];
        for (message_id, thread_id, parent_id, sender, recipient, kind) in messages {
            journal
                .connection()
                .execute(
                    "INSERT INTO messages
                     (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                      recipient_agent_id, kind, requires_response, subject, body, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, '', '', ?8)",
                    params![
                        &channel_id,
                        message_id,
                        thread_id,
                        parent_id,
                        sender,
                        recipient,
                        kind,
                        created_at,
                    ],
                )
                .unwrap();
        }
        for (sequence, message_id) in [(1, question), (2, answer), (3, second)] {
            journal
                .connection()
                .execute(
                    "INSERT INTO events
                     (channel_id, sequence, event_id, kind, actor_agent_id, generation,
                      created_at, payload)
                     VALUES (?1, ?2, ?3, 'message_published', ?4, 1, ?5, ?6)",
                    params![
                        &channel_id,
                        sequence,
                        format!("00000000-0000-4000-8000-00000000010{sequence}"),
                        &infra_id,
                        created_at,
                        json!({"message_id": message_id}).to_string(),
                    ],
                )
                .unwrap();
        }

        let context = Context {
            channel_id: channel_id.clone(),
            channel: "cleanroom".into(),
            generation: 1,
            agent_id: owner_id.clone(),
            agent: "owner".into(),
            binding: "cleanroom-owner".into(),
            desired: "running".into(),
            root: "/workspace".into(),
            profile: None,
            profile_id: None,
            remote_channel_id: None,
            organisation_id: None,
            connection: None,
        };

        let inbox = inbox(
            journal.connection(),
            &context,
            false,
            crate::contract::INBOX_MAX,
            None,
        )
        .unwrap();
        assert_eq!(inbox["messages"][0]["message_id"].as_str(), Some(question));
        assert_eq!(inbox["messages"][1]["message_id"].as_str(), Some(second));

        let thread = thread(journal.connection(), &context, question, None).unwrap();
        assert_eq!(thread["messages"][0]["message_id"].as_str(), Some(question));
        assert_eq!(thread["messages"][1]["message_id"].as_str(), Some(answer));
    }

    /// The server was restored to a time before them, so their events are gone.
    #[test]
    fn messages_that_are_only_here_are_listed_last() {
        let mut journal = crate::journal::Journal::open_in_memory().unwrap();
        let (_, infra, owner, attribution, _) = local_pair(&mut journal);
        let mut sent = Vec::new();
        for body in ["one", "two", "three"] {
            let fields = send_fields(&Uuid::new_v4().to_string(), false, body);
            let value = send(journal.connection_mut(), &infra, &attribution, &fields).unwrap();
            sent.push(value["message_id"].as_str().unwrap().to_owned());
        }
        journal
            .connection()
            .execute("DELETE FROM events WHERE sequence < 3", [])
            .unwrap();
        let connection = journal.connection();
        let (mut cursor, mut seen) = (None::<String>, Vec::new());
        loop {
            let page = inbox(connection, &owner, false, 1, cursor.as_deref()).unwrap();
            let message = &page["messages"][0];
            seen.push((
                message["message_id"].as_str().unwrap().to_owned(),
                message["only_here"].as_bool().unwrap(),
            ));
            cursor = page["next_cursor"].as_str().map(str::to_owned);
            if cursor.is_none() {
                break;
            }
        }
        let expected =
            [(2, false), (0, true), (1, true)].map(|(at, here)| (sent[at].clone(), here));
        assert_eq!(seen, expected);
        // A position from before that is no position any more.
        let lost = encode_cursor(&owner.channel_id, &owner.agent_id, 9);
        let refused = inbox(connection, &owner, false, 9, Some(&lost)).unwrap_err();
        assert_eq!(refused.code, "cursor_expired");
        let refused = thread(connection, &owner, &sent[0], Some(&lost)).unwrap_err();
        assert_eq!(refused.code, "cursor_expired");
        // Nobody can answer them there.
        let open = inbox(connection, &owner, true, 9, None).unwrap();
        assert_eq!(open["count"], 1);
        let page = thread(connection, &owner, &sent[0], None).unwrap();
        assert_eq!(page["count"], 1, "{page}");
        assert_eq!(page["messages"][0]["only_here"], true);
        assert_eq!(page["messages"][0]["body"], "one");
    }

    /// Names somebody made as long as they can be must not keep the rest away.
    #[test]
    fn a_page_of_the_inbox_stays_below_the_limit_for_an_answer() {
        const SENT: usize = 100;
        let mut journal = crate::journal::Journal::open_in_memory().unwrap();
        let (_, infra, owner, attribution, _) = local_pair(&mut journal);
        for number in 0..SENT {
            send(
                journal.connection_mut(),
                &infra,
                &attribution,
                &send_fields(&Uuid::new_v4().to_string(), false, &number.to_string()),
            )
            .unwrap();
        }
        journal
            .connection()
            .execute(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?1)
                 INSERT INTO message_attachments
                 (channel_id, message_id, attachment_index, origin, name, size_bytes,
                  sha256, blob_id, verification_state, created_at)
                 SELECT channel_id, message_id, i, 'remote', ?2, 1, ?3, 'blob', 'remote', 'now'
                 FROM messages, n",
                params![
                    attachments::MAX_ATTACHMENTS as i64,
                    "\"".repeat(255),
                    "a".repeat(64)
                ],
            )
            .unwrap();
        let mut seen = HashSet::new();
        let mut cursor: Option<String> = None;
        loop {
            let page = inbox(journal.connection(), &owner, false, SENT, cursor.as_deref()).unwrap();
            assert!(page.to_string().len() < crate::ipc::RESPONSE_LIMIT * 9 / 10);
            for message in page["messages"].as_array().unwrap() {
                assert!(seen.insert(message["message_id"].to_string()), "only once");
            }
            cursor = page["next_cursor"].as_str().map(str::to_owned);
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(seen.len(), SENT);
    }

    #[test]
    fn an_inbox_cursor_expires_when_restored_history_reuses_its_position() {
        let mut journal = crate::journal::Journal::open_in_memory().unwrap();
        let (channel, sender, recipient, attribution, _) = local_pair(&mut journal);
        let publish = |journal: &mut crate::journal::Journal, subjects: [&str; 2]| {
            subjects.map(|subject| {
                send(
                    journal.connection_mut(),
                    &sender,
                    &attribution,
                    &send_fields(&Uuid::new_v4().to_string(), false, subject),
                )
                .unwrap()["message_id"]
                    .clone()
            })
        };
        publish(&mut journal, ["old first", "old second"]);
        let before = inbox(journal.connection(), &recipient, false, 1, None).unwrap();
        let old_cursor = before["next_cursor"].as_str().unwrap();
        crate::sync_quarantine::quarantine_regression(
            journal.connection_mut(),
            &channel,
            &attribution.device_id,
            0,
            sender.generation,
            crate::sync_quarantine::SERVER_REGRESSION,
        )
        .unwrap();
        let local_only = inbox(journal.connection(), &recipient, false, 1, None).unwrap();
        assert_eq!(local_only["messages"][0]["only_here"], true);
        let local_cursor = local_only["next_cursor"].as_str().unwrap();
        let new = publish(&mut journal, ["new first", "new second"]);
        let fresh = inbox(journal.connection(), &recipient, true, 20, None).unwrap();
        assert_eq!(fresh["messages"][0]["message_id"], new[0]);
        assert_eq!(fresh["messages"][1]["message_id"], new[1]);
        assert_eq!(fresh["head_seq"], before["head_seq"]);
        for cursor in [old_cursor, local_cursor] {
            assert_eq!(
                inbox(journal.connection(), &recipient, false, 20, Some(cursor))
                    .unwrap_err()
                    .code,
                "cursor_expired",
            );
        }
    }

    #[test]
    fn inbox_open_limit_cursor_and_head_are_session_bound() {
        let mut journal = crate::journal::Journal::open_in_memory().unwrap();
        let (channel_id, infra, owner, infra_attribution, owner_attribution) =
            local_pair(&mut journal);

        let mut roots = Vec::new();
        for body in ["one", "two", "three"] {
            let sent = send(
                journal.connection_mut(),
                &infra,
                &infra_attribution,
                &send_fields(&Uuid::new_v4().to_string(), false, body),
            )
            .unwrap();
            roots.push(sent["message_id"].as_str().unwrap().to_owned());
        }
        assert_eq!(
            addressed_head(journal.connection(), &channel_id, &owner.agent_id).unwrap(),
            3
        );

        let first = inbox(journal.connection(), &owner, false, 2, None).unwrap();
        assert_eq!(first["count"].as_u64(), Some(2));
        assert_eq!(
            first["messages"][0]["message_id"].as_str(),
            Some(&roots[0][..])
        );
        assert_eq!(
            first["messages"][1]["message_id"].as_str(),
            Some(&roots[1][..])
        );
        assert_eq!(first["head_seq"].as_i64(), Some(3));
        let cursor = first["next_cursor"]
            .as_str()
            .expect("next cursor")
            .to_owned();

        let second = inbox(journal.connection(), &owner, false, 2, Some(&cursor)).unwrap();
        assert_eq!(second["count"].as_u64(), Some(1));
        assert_eq!(
            second["messages"][0]["message_id"].as_str(),
            Some(&roots[2][..])
        );
        assert!(second["next_cursor"].is_null(), "the page is exhausted");

        // A foreign or malformed cursor is refused, never paged.
        let foreign = encode_cursor(&channel_id, "00000000-0000-4000-8000-0000000000ff", 1);
        assert_eq!(
            inbox(journal.connection(), &owner, false, 20, Some(&foreign))
                .unwrap_err()
                .code,
            "invalid_request"
        );
        assert_eq!(
            inbox(
                journal.connection(),
                &owner,
                false,
                20,
                Some("not-a-cursor")
            )
            .unwrap_err()
            .code,
            "invalid_request"
        );

        // The wait hint above an older sequence returns the next item, with
        // only IDs and flags.
        let item = addressed_item_above(journal.connection(), &channel_id, &owner.agent_id, 1)
            .unwrap()
            .expect("a newer addressed item");
        assert_eq!(item["message_id"].as_str(), Some(&roots[1][..]));
        assert_eq!(item["thread_id"].as_str(), Some(&roots[1][..]));
        assert_eq!(item["kind"].as_str(), Some("question"));
        assert_eq!(item["requires_response"].as_bool(), Some(true));
        assert!(item.get("body").is_none());
        assert!(item.get("subject").is_none());

        // The owner answers the second thread and the requester resolves it, so
        // `--open` excludes only that resolved thread and keeps the other two.
        let answer = reply(
            journal.connection_mut(),
            &owner,
            &owner_attribution,
            &fields(json!({
                "operation_id": Uuid::new_v4().to_string(),
                "parent_id": roots[1],
                "kind": "answer",
                "body": "done",
            })),
        )
        .unwrap();
        let answer_id = answer["message_id"].as_str().unwrap().to_owned();
        resolve(
            journal.connection_mut(),
            &infra,
            &infra_attribution,
            &fields(json!({
                "operation_id": Uuid::new_v4().to_string(),
                "parent_id": answer_id,
                "body": "closed",
            })),
            &[],
            None,
        )
        .unwrap();

        let open = inbox(
            journal.connection(),
            &owner,
            true,
            crate::contract::INBOX_MAX,
            None,
        )
        .unwrap();
        assert_eq!(open["count"].as_u64(), Some(2));
        assert_eq!(
            open["messages"][0]["message_id"].as_str(),
            Some(&roots[0][..])
        );
        assert_eq!(
            open["messages"][1]["message_id"].as_str(),
            Some(&roots[2][..])
        );
        for message in open["messages"].as_array().expect("messages") {
            assert_ne!(message["thread_state"].as_str(), Some("resolved"));
            assert!(message["removed"].is_null());
        }

        // Nobody can answer a message that is gone, and it does not look empty.
        journal
            .connection()
            .execute(
                "UPDATE messages SET body = '', evicted_at = '2026-02-01T00:00:00Z',
                     eviction_reason = 'server_retirement' WHERE message_id = ?1",
                [&roots[0]],
            )
            .unwrap();
        let read = |open| inbox(journal.connection(), &owner, open, MAX_INBOX, None).unwrap();
        assert_eq!(read(true)["count"].as_u64(), Some(1));
        let all = read(false);
        assert_eq!(all["messages"][0]["removed"], "server_retirement");
        let thread = thread(journal.connection(), &owner, &roots[0], None).unwrap();
        assert_eq!(thread["messages"][0]["removed"], "server_retirement");
    }

    fn local_context(channel_id: &str, agent_id: &str, agent: &str) -> Context {
        Context {
            channel_id: channel_id.to_owned(),
            channel: "cleanroom".into(),
            generation: 1,
            agent_id: agent_id.to_owned(),
            agent: agent.to_owned(),
            binding: format!("cleanroom-{agent}"),
            desired: "running".into(),
            root: "/workspace".into(),
            profile: None,
            profile_id: None,
            remote_channel_id: None,
            organisation_id: None,
            connection: None,
        }
    }

    fn local_attribution(agent: &str, account: &str) -> MessageAttribution {
        MessageAttribution {
            agent_name: agent.to_owned(),
            account_id: account.to_owned(),
            username: "synthetic".to_owned(),
            hostname: "synthetic-host".to_owned(),
            device_id: "00000000-0000-4000-8000-0000000000d1".to_owned(),
            session_id: "00000000-0000-4000-8000-0000000000s1".to_owned(),
        }
    }

    fn local_pair(
        journal: &mut crate::journal::Journal,
    ) -> (
        String,
        Context,
        Context,
        MessageAttribution,
        MessageAttribution,
    ) {
        let channel =
            crate::bindings::create_channel(journal.connection_mut(), "cleanroom", "infra")
                .unwrap();
        let channel_id = channel["channel_id"].as_str().unwrap().to_owned();
        let infra_id = channel["agent_id"].as_str().unwrap().to_owned();
        let owner_id = "00000000-0000-4000-8000-0000000000aa".to_owned();
        let created_at = "2026-01-01T00:00:00.000Z";
        journal
            .connection()
            .execute(
                "INSERT INTO agents (agent_id, display_name, created_at)
                 VALUES (?1, 'owner', ?2)",
                params![&owner_id, created_at],
            )
            .unwrap();
        journal
            .connection()
            .execute(
                "INSERT INTO memberships (channel_id, agent_id, display_name, joined_at)
                 VALUES (?1, ?2, 'owner', ?3)",
                params![&channel_id, &owner_id, created_at],
            )
            .unwrap();
        (
            channel_id.clone(),
            local_context(&channel_id, &infra_id, "infra"),
            local_context(&channel_id, &owner_id, "owner"),
            local_attribution("infra", "account-a"),
            local_attribution("owner", "account-b"),
        )
    }

    #[test]
    fn local_reply_and_resolve_share_the_server_table() {
        let mut journal = crate::journal::Journal::open_in_memory().unwrap();
        let (channel_id, infra, owner, infra_attribution, owner_attribution) =
            local_pair(&mut journal);

        // The requester asks and cannot acknowledge or answer its own question.
        let root = send(
            journal.connection_mut(),
            &infra,
            &infra_attribution,
            &send_fields(&Uuid::new_v4().to_string(), false, "deploy?"),
        )
        .unwrap();
        let root_id = root["message_id"].as_str().unwrap().to_owned();
        let reply_fields = |kind: &str, parent: &str, body: &str| {
            fields(json!({
                "operation_id": Uuid::new_v4().to_string(),
                "parent_id": parent,
                "kind": kind,
                "body": body,
            }))
        };
        assert_eq!(
            reply(
                journal.connection_mut(),
                &infra,
                &infra_attribution,
                &reply_fields("ack", &root_id, ""),
            )
            .unwrap_err()
            .code,
            "not_requester"
        );
        assert_eq!(
            reply(
                journal.connection_mut(),
                &infra,
                &infra_attribution,
                &reply_fields("answer", &root_id, ""),
            )
            .unwrap_err()
            .code,
            "not_requester"
        );
        let ack = reply(
            journal.connection_mut(),
            &owner,
            &owner_attribution,
            &reply_fields("ack", &root_id, ""),
        )
        .unwrap();
        let ack_id = ack["message_id"].as_str().unwrap().to_owned();
        assert_eq!(
            reply(
                journal.connection_mut(),
                &owner,
                &owner_attribution,
                &reply_fields("ack", &ack_id, ""),
            )
            .unwrap_err()
            .code,
            "invalid_parent"
        );
        let answer = reply(
            journal.connection_mut(),
            &owner,
            &owner_attribution,
            &reply_fields("answer", &root_id, "deployed"),
        )
        .unwrap();
        let answer_id = answer["message_id"].as_str().unwrap().to_owned();
        assert_eq!(
            reply(
                journal.connection_mut(),
                &owner,
                &owner_attribution,
                &reply_fields("answer", &answer_id, ""),
            )
            .unwrap_err()
            .code,
            "invalid_parent"
        );
        assert_eq!(
            resolve(
                journal.connection_mut(),
                &owner,
                &owner_attribution,
                &fields(json!({
                    "operation_id": Uuid::new_v4().to_string(),
                    "parent_id": answer_id,
                })),
                &[],
                None,
            )
            .unwrap_err()
            .code,
            "not_requester"
        );
        // A requester's clarification on its own root addresses the answerer.
        let clarification = reply(
            journal.connection_mut(),
            &infra,
            &infra_attribution,
            &reply_fields("clarification", &root_id, "which environment?"),
        )
        .unwrap();
        let clarification_id = clarification["message_id"].as_str().unwrap().to_owned();
        let recipient: Option<String> = journal
            .connection()
            .query_row(
                "SELECT recipient_agent_id FROM messages
                 WHERE channel_id = ?1 AND message_id = ?2",
                params![&channel_id, &clarification_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(recipient.as_deref(), Some(owner.agent_id.as_str()));
        let second_answer = reply(
            journal.connection_mut(),
            &owner,
            &owner_attribution,
            &reply_fields("answer", &clarification_id, "staging"),
        )
        .unwrap();
        let second_answer_id = second_answer["message_id"].as_str().unwrap().to_owned();
        let resolution = resolve(
            journal.connection_mut(),
            &infra,
            &infra_attribution,
            &fields(json!({
                "operation_id": Uuid::new_v4().to_string(),
                "parent_id": second_answer_id,
                "body": "done",
            })),
            &[],
            None,
        )
        .unwrap();
        assert_eq!(resolution["kind"].as_str(), Some("resolution"));
        assert_eq!(
            reply(
                journal.connection_mut(),
                &owner,
                &owner_attribution,
                &reply_fields("ack", &second_answer_id, ""),
            )
            .unwrap_err()
            .code,
            "thread_resolved"
        );

        // Inbox and thread JSON derive the state and requester on both sides.
        let inbox = inbox(
            journal.connection(),
            &owner,
            false,
            crate::contract::INBOX_MAX,
            None,
        )
        .unwrap();
        assert_eq!(
            inbox["messages"][0]["thread_state"].as_str(),
            Some("resolved")
        );
        assert_eq!(
            inbox["messages"][0]["requester"]["agent"].as_str(),
            Some("infra")
        );
        let thread_json = thread(journal.connection(), &owner, &root_id, None).unwrap();
        assert_eq!(thread_json["state"].as_str(), Some("resolved"));
        assert_eq!(thread_json["resolved_by"].as_str(), Some("infra"));
        assert_eq!(
            thread_json["messages"][0]["kind"].as_str(),
            Some("question")
        );
        assert_eq!(
            thread_json["messages"][0]["requester_agent_id"].as_str(),
            Some(infra.agent_id.as_str())
        );
    }

    /// A repeat of a finished operation returns its receipt, even though the
    /// first attempt closed the thread it would now be refused by.
    #[test]
    fn repeating_a_reply_or_resolution_returns_the_first_receipt() {
        let mut journal = crate::journal::Journal::open_in_memory().unwrap();
        let (_, infra, owner, infra_attribution, owner_attribution) = local_pair(&mut journal);
        let root = send(
            journal.connection_mut(),
            &infra,
            &infra_attribution,
            &send_fields(&Uuid::new_v4().to_string(), false, "deploy?"),
        )
        .unwrap();
        let answer_fields = fields(json!({
            "operation_id": Uuid::new_v4().to_string(),
            "parent_id": root["message_id"],
            "kind": "answer",
            "body": "deployed",
        }));
        let answer = reply(
            journal.connection_mut(),
            &owner,
            &owner_attribution,
            &answer_fields,
        )
        .unwrap();
        let resolve_fields = fields(json!({
            "operation_id": Uuid::new_v4().to_string(),
            "parent_id": answer["message_id"],
            "body": "done",
        }));
        let mut resolve_again = |fields: &Map<String, Value>| {
            resolve(
                journal.connection_mut(),
                &infra,
                &infra_attribution,
                fields,
                &[],
                None,
            )
        };
        let first = resolve_again(&resolve_fields).unwrap();
        let second = resolve_again(&resolve_fields).unwrap();
        assert_eq!(second["message_id"], first["message_id"]);
        // The same operation with other content is still refused.
        let mut changed = resolve_fields.clone();
        changed.insert("body".to_owned(), json!("something else"));
        assert_eq!(
            resolve_again(&changed).unwrap_err().code,
            "operation_conflict"
        );
        let repeated = reply(
            journal.connection_mut(),
            &owner,
            &owner_attribution,
            &answer_fields,
        )
        .unwrap();
        assert_eq!(repeated["message_id"], answer["message_id"]);
        let messages: i64 = journal
            .connection()
            .query_row("SELECT count(*) FROM messages", [], |row| row.get(0))
            .unwrap();
        assert_eq!(messages, 3);
    }

    #[test]
    fn local_resolution_requires_an_answer_and_status_stays_bounded() {
        let mut journal = crate::journal::Journal::open_in_memory().unwrap();
        let (_, infra, owner, infra_attribution, owner_attribution) = local_pair(&mut journal);
        let root = send(
            journal.connection_mut(),
            &infra,
            &infra_attribution,
            &send_fields(&Uuid::new_v4().to_string(), false, "deploy?"),
        )
        .unwrap();
        let root_id = root["message_id"].as_str().unwrap().to_owned();
        // Silence never resolves work.
        assert_eq!(
            resolve(
                journal.connection_mut(),
                &infra,
                &infra_attribution,
                &fields(json!({
                    "operation_id": Uuid::new_v4().to_string(),
                    "parent_id": root_id,
                })),
                &[],
                None,
            )
            .unwrap_err()
            .code,
            "thread_not_answered"
        );
        // A blocked status derives blocked and carries no response request.
        let status = reply(
            journal.connection_mut(),
            &owner,
            &owner_attribution,
            &fields(json!({
                "operation_id": Uuid::new_v4().to_string(),
                "parent_id": root_id,
                "kind": "status",
                "subject": "blocked",
                "body": "waiting",
            })),
        )
        .unwrap();
        assert_eq!(status["kind"].as_str(), Some("status"));
        let thread_json = thread(journal.connection(), &infra, &root_id, None).unwrap();
        assert_eq!(thread_json["state"].as_str(), Some("blocked"));
        assert_eq!(
            reply(
                journal.connection_mut(),
                &owner,
                &owner_attribution,
                &fields(json!({
                    "operation_id": Uuid::new_v4().to_string(),
                    "parent_id": root_id,
                    "kind": "status",
                    "subject": "x".repeat(threads::MAX_STATUS_MARKER + 1),
                    "body": "",
                })),
            )
            .unwrap_err()
            .code,
            "invalid_payload"
        );
        assert_eq!(
            reply(
                journal.connection_mut(),
                &owner,
                &owner_attribution,
                &fields(json!({
                    "operation_id": Uuid::new_v4().to_string(),
                    "parent_id": root_id,
                    "kind": "bogus",
                    "body": "",
                })),
            )
            .unwrap_err()
            .code,
            "invalid_kind"
        );
        // A standalone status is informational and opens its own thread.
        let standalone = send(
            journal.connection_mut(),
            &infra,
            &infra_attribution,
            &fields(json!({
                "operation_id": Uuid::new_v4().to_string(),
                "kind": "status",
                "subject": "blocked",
                "body": "informational",
            })),
        )
        .unwrap();
        let standalone_id = standalone["message_id"].as_str().unwrap().to_owned();
        let thread_json = thread(journal.connection(), &infra, &standalone_id, None).unwrap();
        assert_eq!(thread_json["state"].as_str(), Some("open"));
        assert!(thread_json["requester"].is_null());
    }

    #[test]
    fn remote_reply_and_resolve_stage_every_kind() {
        let mut journal = crate::journal::Journal::open_in_memory().unwrap();
        let (context, _) = remote_fixture(&mut journal);
        let stage = |kind: &str, subject: &str, parent: Option<&str>| {
            let mut value = json!({
                "operation_id": Uuid::new_v4().to_string(),
                "kind": kind,
                "subject": subject,
                "body": "synthetic",
            });
            if let Some(parent) = parent {
                value["parent_id"] = json!(parent);
            }
            fields(value)
        };
        let parent = Uuid::new_v4().to_string();
        let question = send_remote(
            journal.connection_mut(),
            &context,
            &send_fields(&Uuid::new_v4().to_string(), false, "deploy?"),
        )
        .unwrap();
        assert_eq!(question.kind, "question");
        let status = send_remote(
            journal.connection_mut(),
            &context,
            &stage("status", "blocked", None),
        )
        .unwrap();
        assert_eq!(status.kind, "status");
        for kind in ["clarification", "ack", "answer", "status"] {
            let staged = reply_remote(
                journal.connection_mut(),
                &context,
                &stage(
                    kind,
                    if kind == "status" { "blocked" } else { "" },
                    Some(&parent),
                ),
            )
            .unwrap();
            assert_eq!(staged.kind, kind);
        }
        let resolved = resolve_remote(
            journal.connection_mut(),
            &context,
            &fields(json!({
                "operation_id": Uuid::new_v4().to_string(),
                "parent_id": parent,
                "body": "done",
            })),
            &[],
        )
        .unwrap();
        assert_eq!(resolved.kind, "resolution");
    }

    fn remote_fixture(journal: &mut crate::journal::Journal) -> (Context, String) {
        let profile_id = Uuid::new_v4().to_string();
        let channel_id = Uuid::new_v4().to_string();
        let remote_channel_id = Uuid::new_v4().to_string();
        let agent_id = Uuid::new_v4().to_string();
        let connection = journal.connection();
        connection
            .execute(
                "INSERT INTO profiles
                 (profile_id, name, origin, account_id, device_id, desired_state,
                  observed_state, created_at, updated_at)
                 VALUES (?1, 'engineering', 'https://comms.example.test',
                         'account-synthetic', '00000000-0000-4000-8000-0000000000d1',
                         'signed_in', 'connected',
                         strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
                         strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))",
                params![&profile_id],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO channels
                 (channel_id, generation, name, desired_state, observed_state,
                  policy_revision, profile_id, remote_channel_id, created_at, updated_at)
                 VALUES (?1, 1, 'cleanroom', 'running', 'connected', 0, ?2, ?3,
                         strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
                         strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))",
                params![&channel_id, &profile_id, &remote_channel_id],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO agents (agent_id, display_name, created_at)
                 VALUES (?1, 'infra', strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))",
                params![&agent_id],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO memberships
                 (channel_id, agent_id, display_name, joined_at, origin)
                 VALUES (?1, ?2, 'infra',
                         strftime('%Y-%m-%dT%H:%M:%SZ', 'now'), 'remote_self')",
                params![&channel_id, &agent_id],
            )
            .unwrap();
        let context = Context {
            channel_id: channel_id.clone(),
            channel: "cleanroom".into(),
            generation: 1,
            agent_id: agent_id.clone(),
            agent: "infra".into(),
            binding: "cleanroom-infra".into(),
            desired: "running".into(),
            root: "/workspace".into(),
            profile: Some("engineering".into()),
            profile_id: Some(profile_id.clone()),
            remote_channel_id: Some(remote_channel_id),
            organisation_id: Some("org-synthetic".into()),
            connection: Some("connected".into()),
        };
        (context, profile_id)
    }

    fn send_fields(operation_id: &str, allow_queue: bool, body: &str) -> Map<String, Value> {
        fields(json!({
            "operation_id": operation_id,
            "to": "owner",
            "kind": "question",
            "subject": "synthetic subject",
            "body": body,
            "allow_queue": allow_queue,
        }))
    }

    #[test]
    fn consent_is_stored_per_send_and_a_repeat_keeps_the_first_flag() {
        let mut journal = crate::journal::Journal::open_in_memory().unwrap();
        let (context, _) = remote_fixture(&mut journal);
        let operation_id = Uuid::new_v4().to_string();
        let staged = send_remote(
            journal.connection_mut(),
            &context,
            &send_fields(&operation_id, true, "one"),
        )
        .unwrap();
        assert!(staged.allow_queue);
        let (state, allow_queue, queued_at, expires_at, payload): (
            String,
            i64,
            Option<String>,
            Option<String>,
            Option<String>,
        ) = journal
            .connection()
            .query_row(
                "SELECT state, allow_queue, queued_at, expires_at, payload
                 FROM outbox WHERE operation_id = ?1",
                params![&operation_id],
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
        assert_eq!(state, "queued");
        assert_eq!(allow_queue, 1);
        assert!(queued_at.is_some());
        assert!(expires_at.is_some());
        assert!(payload.unwrap().contains("one"));

        // A retry with a different flag does not silently change consent.
        let repeated = send_remote(
            journal.connection_mut(),
            &context,
            &send_fields(&operation_id, false, "one"),
        )
        .unwrap();
        assert!(repeated.allow_queue);
        let allow_queue: i64 = journal
            .connection()
            .query_row(
                "SELECT allow_queue FROM outbox WHERE operation_id = ?1",
                params![&operation_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(allow_queue, 1);
    }

    #[test]
    fn a_quarantined_operation_id_is_not_free_for_another_send() {
        let mut journal = crate::journal::Journal::open_in_memory().unwrap();
        let (context, _) = remote_fixture(&mut journal);
        let operation_id = Uuid::new_v4().to_string();
        journal
            .connection()
            .execute(
                "INSERT INTO sync_quarantine
                 (channel_id, sender_agent_id, operation_id, message_id, generation,
                  digest, source_state, original_reason, reason, quarantined_at)
                 VALUES (?1, ?2, ?3, ?3, 1, 'digest', 'queued', '', 'server_regression',
                         '2026-01-01T00:00:00Z')",
                params![&context.channel_id, &context.agent_id, &operation_id],
            )
            .unwrap();
        let refused = send_remote(
            journal.connection_mut(),
            &context,
            &send_fields(&operation_id, true, "one"),
        )
        .unwrap_err();
        assert_eq!(refused.code, operation_conflict().code);
    }

    /// The agent does as the guide says: it asks for the receipt and repeats the
    /// same request. Neither may lead it to send the text under a new ID.
    #[test]
    fn a_held_send_says_that_it_waits_for_a_person() {
        let mut journal = crate::journal::Journal::open_in_memory().unwrap();
        let (context, _) = remote_fixture(&mut journal);
        let operation_id = Uuid::new_v4().to_string();
        let fields = send_fields(&operation_id, true, "one");
        send_remote(journal.connection_mut(), &context, &fields).unwrap();
        let entry = queue_entry(journal.connection(), &operation_id)
            .unwrap()
            .unwrap();
        hold_draft(journal.connection_mut(), &entry, "profile_logged_out").unwrap();

        let found = receipt(journal.connection(), &context, &operation_id).unwrap();
        assert_eq!(found["state"], "held");
        assert_eq!(found["result"], "profile_logged_out");
        assert_eq!(found["message_id"], entry.message_id.as_str());
        let repeated = send_remote(journal.connection_mut(), &context, &fields).unwrap_err();
        assert_eq!(repeated.code, "send_held");
        assert_eq!(repeated.details.unwrap()["reason"], "profile_logged_out");
        let other = send_fields(&operation_id, true, "two");
        let refused = send_remote(journal.connection_mut(), &context, &other).unwrap_err();
        assert_eq!(refused.code, "operation_conflict");
    }

    #[test]
    fn an_accepted_message_stays_accepted() {
        let mut journal = crate::journal::Journal::open_in_memory().unwrap();
        let (context, _) = remote_fixture(&mut journal);
        let operation_id = Uuid::new_v4().to_string();
        let fields = send_fields(&operation_id, true, "one");
        send_remote(journal.connection_mut(), &context, &fields).unwrap();
        let (channel, agent) = (&context.channel_id, &context.agent_id);
        mark_accepted(journal.connection(), channel, agent, &operation_id, 7).unwrap();
        for state in ["failed", "uncertain"] {
            mark_state(
                journal.connection(),
                channel,
                agent,
                &operation_id,
                state,
                Some("late"),
            )
            .unwrap();
        }
        let entry = queue_entry(journal.connection(), &operation_id)
            .unwrap()
            .unwrap();
        hold_draft(journal.connection_mut(), &entry, "stale_generation").unwrap();
        let receipt = receipt_for_owner(journal.connection(), channel, agent, &operation_id);
        let receipt = receipt.expect("it is still in the outbox");
        assert_eq!(receipt["state"], "accepted");
        assert_eq!(receipt["remote_seq"], 7);
    }

    #[test]
    fn a_plain_send_records_no_expiry_but_keeps_a_replay_payload() {
        let mut journal = crate::journal::Journal::open_in_memory().unwrap();
        let (context, _) = remote_fixture(&mut journal);
        let operation_id = Uuid::new_v4().to_string();
        send_remote(
            journal.connection_mut(),
            &context,
            &send_fields(&operation_id, false, "plain"),
        )
        .unwrap();
        let (allow_queue, queued_at, expires_at, payload): (
            i64,
            Option<String>,
            Option<String>,
            Option<String>,
        ) = journal
            .connection()
            .query_row(
                "SELECT allow_queue, queued_at, expires_at, payload FROM outbox
                 WHERE operation_id = ?1",
                params![&operation_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(allow_queue, 0);
        assert!(queued_at.is_none());
        assert!(expires_at.is_none());
        assert!(payload.is_some());
    }

    #[test]
    fn barriers_use_only_server_observed_state() {
        let mut journal = crate::journal::Journal::open_in_memory().unwrap();
        let (context, profile_id) = remote_fixture(&mut journal);
        let operation_id = Uuid::new_v4().to_string();
        send_remote(
            journal.connection_mut(),
            &context,
            &send_fields(&operation_id, true, "held"),
        )
        .unwrap();
        let entry = queue_entry(journal.connection(), &operation_id)
            .unwrap()
            .expect("queued row");
        assert_eq!(barrier_reason(journal.connection(), &entry).unwrap(), None);

        journal
            .connection()
            .execute(
                "UPDATE profiles SET desired_state = 'signed_out', observed_state = 'logged_out'
                 WHERE profile_id = ?1",
                params![&profile_id],
            )
            .unwrap();
        assert_eq!(
            barrier_reason(journal.connection(), &entry).unwrap(),
            Some("profile_logged_out")
        );

        journal
            .connection()
            .execute(
                "UPDATE profiles SET desired_state = 'signed_in', observed_state = 'offline',
                 last_error = 'device_revoked' WHERE profile_id = ?1",
                params![&profile_id],
            )
            .unwrap();
        assert_eq!(
            barrier_reason(journal.connection(), &entry).unwrap(),
            Some("grant_revoked")
        );

        journal
            .connection()
            .execute(
                "UPDATE profiles SET last_error = NULL WHERE profile_id = ?1",
                params![&profile_id],
            )
            .unwrap();
        journal
            .connection()
            .execute(
                "UPDATE channels SET observed_state = 'membership_revoked',
                 last_error = 'membership_revoked' WHERE channel_id = ?1",
                params![&context.channel_id],
            )
            .unwrap();
        assert_eq!(
            barrier_reason(journal.connection(), &entry).unwrap(),
            Some("membership_revoked")
        );

        journal
            .connection()
            .execute(
                "UPDATE channels SET observed_state = 'connected', last_error = NULL,
                 generation = 2 WHERE channel_id = ?1",
                params![&context.channel_id],
            )
            .unwrap();
        assert_eq!(
            barrier_reason(journal.connection(), &entry).unwrap(),
            Some("stale_generation")
        );
    }

    #[test]
    fn an_observed_archive_is_a_local_stale_generation_barrier() {
        // A device that learned `channel_not_open` or ingested the archive event
        // holds the rest of the channel's queue without another request (F-040).
        let mut journal = crate::journal::Journal::open_in_memory().unwrap();
        let (context, profile_id) = remote_fixture(&mut journal);
        let operation_id = Uuid::new_v4().to_string();
        send_remote(
            journal.connection_mut(),
            &context,
            &send_fields(&operation_id, true, "held while archived"),
        )
        .unwrap();
        let entry = queue_entry(journal.connection(), &operation_id)
            .unwrap()
            .expect("queued row");
        assert_eq!(barrier_reason(journal.connection(), &entry).unwrap(), None);

        journal
            .connection()
            .execute(
                "UPDATE channels SET desired_state = 'stopped', observed_state = 'archived'
                 WHERE channel_id = ?1",
                params![&context.channel_id],
            )
            .unwrap();
        assert_eq!(
            barrier_reason(journal.connection(), &entry).unwrap(),
            Some("stale_generation"),
            "an archived channel holds the queue before any request"
        );

        // The same refusal path records the archive phase and holds the row in
        // one transaction; the row is never failed.
        hold_draft_archived(journal.connection_mut(), &entry).unwrap();
        let (desired, observed): (String, String) = journal
            .connection()
            .query_row(
                "SELECT desired_state, observed_state FROM channels WHERE channel_id = ?1",
                params![&context.channel_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(desired, "stopped");
        assert_eq!(observed, "archived");
        let reason: String = journal
            .connection()
            .query_row(
                "SELECT reason FROM held_drafts WHERE operation_id = ?1",
                params![&operation_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(reason, "stale_generation");
        let outbox: i64 = journal
            .connection()
            .query_row("SELECT count(*) FROM outbox", [], |row| row.get(0))
            .unwrap();
        assert_eq!(
            outbox, 0,
            "no row is left queued and nothing is marked failed"
        );
        let failed: i64 = journal
            .connection()
            .query_row(
                "SELECT count(*) FROM outbox WHERE state = 'failed'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(failed, 0);

        // A restore keeps the row held: only an explicit resubmit may publish.
        journal
            .connection()
            .execute(
                "UPDATE channels SET desired_state = 'stopped', observed_state = 'stopped',
                 generation = 2 WHERE channel_id = ?1",
                params![&context.channel_id],
            )
            .unwrap();
        assert!(
            reconciliation_entries(journal.connection(), &profile_id)
                .unwrap()
                .is_empty(),
            "held drafts are never replayed by reconciliation"
        );
    }

    #[test]
    fn a_message_waits_behind_an_older_one_of_its_conversation() {
        let mut journal = crate::journal::Journal::open_in_memory().unwrap();
        let (context, _) = remote_fixture(&mut journal);
        let mut send = |parent: Option<&str>| {
            let operation_id = Uuid::new_v4().to_string();
            let mut fields = send_fields(&operation_id, true, "synthetic");
            let sent = match parent {
                None => send_remote(journal.connection_mut(), &context, &fields),
                Some(parent) => {
                    fields.remove("to");
                    fields.insert("parent_id".into(), json!(parent));
                    fields.insert("kind".into(), json!("status"));
                    fields.insert("subject".into(), json!("working"));
                    fields.insert("requires_response".into(), json!(false));
                    reply_remote(journal.connection_mut(), &context, &fields)
                }
            };
            sent.unwrap()
        };
        let question = send(None);
        let other = send(None);
        let reply = send(Some(&question.message_id));
        // It answers one that itself still waits.
        let last = send(Some(&reply.message_id));
        let connection = journal.connection();
        let behind = |operation_id: &str, parent: Option<&str>| {
            waits_behind(connection, &context.channel_id, operation_id, parent).unwrap()
        };
        assert!(!behind(&question.operation_id, None));
        assert!(!behind(&other.operation_id, None));
        assert!(behind(&reply.operation_id, None));
        assert!(behind(&last.operation_id, None));
        assert!(behind("new", Some(&last.message_id)));
        assert!(!behind("new", Some("somewhere else")));
        assert!(!behind("new", None));
        let threads: Vec<_> = channel_queue_entries(connection, &context.channel_id)
            .unwrap()
            .into_iter()
            .map(|entry| entry.thread_id)
            .collect();
        let (one, two) = (&question.message_id, &other.message_id);
        assert_eq!(threads.iter().collect::<Vec<_>>(), [one, two, one, one]);
        // The senders of these wait for the answer themselves.
        let consent = |allowed: i64| {
            connection
                .execute("UPDATE outbox SET allow_queue = ?1", [allowed])
                .unwrap()
        };
        consent(0);
        assert!(!behind(&last.operation_id, None));
        consent(1);
        // Once it is settled nothing waits for it.
        connection
            .execute("UPDATE outbox SET state = 'accepted'", [])
            .unwrap();
        assert!(!behind(&last.operation_id, Some(&reply.message_id)));
    }

    #[test]
    fn a_message_keeps_its_place_until_it_is_sent() {
        let mut journal = crate::journal::Journal::open_in_memory().unwrap();
        let (context, _) = remote_fixture(&mut journal);
        // Add a second local agent on the same channel so revoking `context`
        // holds `context`'s waiting work and dependent replies without holding
        // `other_context`'s unrelated queued row `zero` (LC53-002).
        let peer_id = Uuid::new_v4().to_string();
        journal
            .connection()
            .execute(
                "INSERT INTO agents (agent_id, display_name, created_at)
                 VALUES (?1, 'peer-agent', '2026-01-01T00:00:00Z')",
                params![&peer_id],
            )
            .unwrap();
        journal
            .connection()
            .execute(
                "INSERT INTO memberships (channel_id, agent_id, display_name, origin, joined_at)
                 VALUES (?1, ?2, 'peer-agent', 'remote_self', '2026-01-01T00:00:00Z')",
                params![&context.channel_id, &peer_id],
            )
            .unwrap();
        let peer_context = Context {
            agent_id: peer_id,
            agent: "peer-agent".into(),
            ..context.clone()
        };
        // Falling, so that no order by ID can pass.
        let mut next = 0xffff;
        let mut send_as =
            |journal: &mut crate::journal::Journal, ctx: &Context, parent: Option<&str>| {
                next -= 1;
                let operation_id = format!("{next:08x}-0000-4000-8000-000000000000");
                let mut fields = send_fields(&operation_id, true, "synthetic");
                let Some(parent) = parent else {
                    return send_remote(journal.connection_mut(), ctx, &fields);
                };
                fields.remove("to");
                fields.insert("parent_id".into(), json!(parent));
                fields.insert("kind".into(), json!("status"));
                fields.insert("subject".into(), json!("working"));
                fields.insert("requires_response".into(), json!(false));
                reply_remote(journal.connection_mut(), ctx, &fields)
            };
        let queued = |journal: &crate::journal::Journal| -> Vec<String> {
            channel_queue_entries(journal.connection(), &context.channel_id)
                .unwrap()
                .into_iter()
                .map(|entry| entry.operation_id)
                .collect()
        };
        let resubmit = |journal: &mut crate::journal::Journal, operation_id: &str| {
            let source = resubmit_source(journal.connection(), operation_id).unwrap();
            resubmit_commit(journal.connection_mut(), &source)
        };
        let zero = send_as(&mut journal, &peer_context, None)
            .unwrap()
            .operation_id;
        let question = send_as(&mut journal, &context, None).unwrap();
        let reply = send_as(&mut journal, &peer_context, Some(&question.message_id)).unwrap();
        let last = send_as(&mut journal, &peer_context, Some(&reply.message_id)).unwrap();
        let [one, two, three] = [&question, &reply, &last].map(|sent| sent.operation_id.clone());

        // One that still waits gets new time where it stands.
        let connection = journal.connection();
        connection
            .execute("UPDATE outbox SET allow_queue = 0, expires_at = NULL", [])
            .unwrap();
        resubmit(&mut journal, &one).unwrap();
        assert_eq!(
            queued(&journal),
            [&zero, &one, &two, &three].map(Clone::clone)
        );
        let renewed = queue_entry(journal.connection(), &one).unwrap().unwrap();
        assert!(renewed.allow_queue && renewed.expires_at.is_some());
        journal
            .connection()
            .execute("UPDATE outbox SET allow_queue = 1", [])
            .unwrap();

        // What answers a message is set aside with it.
        let entry = queue_entry(journal.connection(), &one).unwrap().unwrap();
        hold_draft(journal.connection_mut(), &entry, "membership_revoked").unwrap();
        assert_eq!(queued(&journal), [&*zero]);
        // Once more changes nothing.
        hold_draft(journal.connection_mut(), &entry, "membership_revoked").unwrap();
        let listed = queue_values(journal.connection(), None, None).unwrap();
        let held: Vec<_> = listed["held"].as_array().unwrap().iter().collect();
        let ids: Vec<_> = held
            .iter()
            .map(|row| row["operation_id"].as_str())
            .collect();
        assert_eq!(ids, [Some(&*one), Some(&*two), Some(&*three)]);

        // Meanwhile another one is sent, and nobody can answer what is held.
        let other = send_as(&mut journal, &peer_context, None)
            .unwrap()
            .operation_id;
        let refused = send_as(&mut journal, &peer_context, Some(&reply.message_id)).unwrap_err();
        assert_eq!(refused.code, "invalid_parent");

        // They go back in their order only, and to their places. While
        // `context` is still demoted (`remote_peer`), resubmitting `one` is
        // refused with `membership_revoked` (SC54-002); once `context` is owned
        // as `remote_self` again, ordered resubmission succeeds.
        for (younger, older) in [(&three, &one), (&two, &one)] {
            let refused = resubmit(&mut journal, younger).unwrap_err();
            assert_eq!(refused.code, "not_resubmittable");
            assert_eq!(refused.details.unwrap()["operation_id"], json!(older));
        }
        assert_eq!(
            resubmit(&mut journal, &one).unwrap_err().code,
            "membership_revoked"
        );
        journal
            .connection()
            .execute(
                "UPDATE memberships SET origin = 'remote_self'
                 WHERE channel_id = ?1 AND agent_id = ?2",
                params![&context.channel_id, &context.agent_id],
            )
            .unwrap();
        resubmit(&mut journal, &one).unwrap();
        assert_eq!(
            resubmit(&mut journal, &three).unwrap_err().code,
            "not_resubmittable"
        );
        resubmit(&mut journal, &two).unwrap();
        // One that had arrived keeps its number too.
        let source = resubmit_source(journal.connection(), &three).unwrap();
        accept_held(journal.connection_mut(), &source, 9).unwrap();
        assert_eq!(
            queued(&journal),
            [&zero, &one, &two, &other].map(Clone::clone)
        );
        let next = send_as(&mut journal, &peer_context, None)
            .unwrap()
            .operation_id;
        assert_eq!(queued(&journal), [zero, one, two, other, next]);
    }

    /// The server never got what the first of these answers.
    #[test]
    fn what_follows_a_refused_answer_is_kept_with_it() {
        let mut journal = crate::journal::Journal::open_in_memory().unwrap();
        let (context, _) = remote_fixture(&mut journal);
        let mut parent = None;
        let mut sent = Vec::new();
        for _ in 0..3 {
            let mut fields = send_fields(&Uuid::new_v4().to_string(), true, "synthetic");
            let stored = if let Some(parent) = parent.take() {
                fields.remove("to");
                fields.insert("parent_id".into(), json!(parent));
                fields.insert("kind".into(), json!("status"));
                fields.insert("subject".into(), json!("working"));
                fields.insert("requires_response".into(), json!(false));
                reply_remote(journal.connection_mut(), &context, &fields).unwrap()
            } else {
                send_remote(journal.connection_mut(), &context, &fields).unwrap()
            };
            parent = Some(stored.message_id);
            sent.push(stored.operation_id);
        }
        let entry = queue_entry(journal.connection(), &sent[1]).unwrap();
        hold_draft(journal.connection_mut(), &entry.unwrap(), "invalid_parent").unwrap();
        let listed = queue_values(journal.connection(), None, None).unwrap();
        let held: Vec<_> = listed["held"].as_array().unwrap().iter().collect();
        assert_eq!(held.len(), 2);
        for (row, operation_id) in held.iter().zip(&sent[1..]) {
            assert_eq!(row["operation_id"], json!(operation_id));
            assert_eq!(row["reason"], "invalid_parent");
        }
    }

    /// A trim on the server names messages, and an answer to one that was not sent
    /// yet belongs to the same conversation.
    #[test]
    fn a_retired_conversation_holds_what_answers_an_unsent_message() {
        for held_before in [false, true] {
            let mut journal = crate::journal::Journal::open_in_memory().unwrap();
            let (context, _) = remote_fixture(&mut journal);
            let retired = Uuid::new_v4().to_string();
            let mut parent = retired.clone();
            for _ in 0..3 {
                let mut fields = send_fields(&Uuid::new_v4().to_string(), true, "synthetic");
                fields.remove("to");
                fields.insert("parent_id".into(), json!(parent));
                fields.insert("kind".into(), json!("status"));
                fields.insert("subject".into(), json!("working"));
                fields.insert("requires_response".into(), json!(false));
                parent = reply_remote(journal.connection_mut(), &context, &fields)
                    .unwrap()
                    .message_id;
            }
            let fields = send_fields(&Uuid::new_v4().to_string(), true, "synthetic");
            send_remote(journal.connection_mut(), &context, &fields).unwrap();
            let transaction = journal.connection_mut().transaction().unwrap();
            if held_before {
                hold_channel_in_transaction(&transaction, &context.channel_id, "grant_revoked")
                    .unwrap();
            }
            let threads = std::collections::BTreeSet::from([retired]);
            let held = hold_retired_in_transaction(
                &transaction,
                &context.channel_id,
                &threads,
                &std::collections::BTreeSet::new(),
            )
            .unwrap();
            assert_eq!(held, 3);
            let count: i64 = transaction
                .query_row(
                    "SELECT count(*) FROM held_drafts WHERE reason = 'thread_retired'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(count, 3);
        }
    }

    /// Several in one second, and a clock that was set back in between.
    #[test]
    fn the_queue_keeps_the_order_of_the_sends() {
        let mut journal = crate::journal::Journal::open_in_memory().unwrap();
        let (context, profile_id) = remote_fixture(&mut journal);
        let sent: Vec<String> = (0..12)
            .map(|index| {
                // Falling, so that no order by ID can pass.
                let operation_id = format!("{:08x}-0000-4000-8000-000000000000", 0xffff - index);
                let fields = send_fields(&operation_id, true, "synthetic");
                send_remote(journal.connection_mut(), &context, &fields).unwrap();
                operation_id
            })
            .collect();
        let connection = journal.connection();
        connection
            .execute(
                "UPDATE outbox SET created_at = '2020-01-01T00:00:00Z' WHERE operation_id = ?1",
                [&sent[7]],
            )
            .unwrap();
        let ids = |entries: Vec<QueueEntry>| -> Vec<String> {
            entries
                .into_iter()
                .map(|entry| entry.operation_id)
                .collect()
        };
        assert_eq!(
            ids(reconciliation_entries(connection, &profile_id).unwrap()),
            sent
        );
        assert_eq!(
            ids(channel_queue_entries(connection, &context.channel_id).unwrap()),
            sent
        );
    }

    #[test]
    fn hold_draft_moves_the_row_in_one_transaction_and_listings_never_show_content() {
        let mut journal = crate::journal::Journal::open_in_memory().unwrap();
        let (context, _) = remote_fixture(&mut journal);
        let operation_id = Uuid::new_v4().to_string();
        send_remote(
            journal.connection_mut(),
            &context,
            &send_fields(&operation_id, true, "secret synthetic body"),
        )
        .unwrap();
        let entry = queue_entry(journal.connection(), &operation_id)
            .unwrap()
            .expect("queued row");
        hold_draft(journal.connection_mut(), &entry, "grant_revoked").unwrap();

        let outbox: i64 = journal
            .connection()
            .query_row("SELECT count(*) FROM outbox", [], |row| row.get(0))
            .unwrap();
        assert_eq!(outbox, 0, "the held row left the sync queue");
        let (reason, message_id, payload): (String, String, String) = journal
            .connection()
            .query_row(
                "SELECT reason, message_id, payload FROM held_drafts
                 WHERE operation_id = ?1",
                params![&operation_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(reason, "grant_revoked");
        assert_eq!(message_id, entry.message_id);
        assert!(payload.contains("secret synthetic body"));

        let listed = queue_values(journal.connection(), None, None).unwrap();
        let text = listed.to_string();
        assert_eq!(listed["held"].as_array().unwrap().len(), 1);
        assert_eq!(listed["held"][0]["reason"].as_str(), Some("grant_revoked"));
        assert_eq!(
            listed["held"][0]["operation_id"].as_str(),
            Some(operation_id.as_str())
        );
        assert!(!text.contains("secret synthetic body"), "{text}");
        assert!(!text.contains("synthetic subject"), "{text}");
        assert!(!text.contains("payload"), "{text}");
    }

    /// Finishing one file says nothing about the others. Were they marked too, a
    /// restart here would publish the message without them.
    #[test]
    fn finishing_one_file_leaves_the_others_to_upload() {
        let mut journal = crate::journal::Journal::open_in_memory().unwrap();
        let (context, _) = remote_fixture(&mut journal);
        let operation_id = Uuid::new_v4().to_string();
        let manifest: Vec<_> = (1..=3)
            .map(|index| {
                let spool_id = Uuid::new_v4().to_string();
                let name = format!("file-{index}.txt");
                let sha = "a".repeat(64);
                journal
                    .connection()
                    .execute(
                        "INSERT INTO spool_files
                         (spool_id, channel_id, profile_id, name, size_bytes, sha256,
                          state, created_at, staged_at)
                         VALUES (?1, ?2, ?3, ?4, 4, ?5, 'pending',
                                 strftime('%Y-%m-%dT%H:%M:%SZ', 'now'), NULL)",
                        params![
                            &spool_id,
                            &context.channel_id,
                            context.profile_id.as_deref(),
                            &name,
                            &sha
                        ],
                    )
                    .unwrap();
                ManifestEntry::new(spool_id, index, name, 4, sha)
            })
            .collect();
        send_remote_with_attachments(
            journal.connection_mut(),
            &context,
            &send_fields(&operation_id, true, "three files"),
            &manifest,
        )
        .unwrap();
        let connection = journal.connection();
        complete_progress(
            connection,
            &context.channel_id,
            &context.agent_id,
            &operation_id,
            1,
        )
        .unwrap();
        let states: Vec<_> = upload_progress_rows(
            connection,
            &context.channel_id,
            &context.agent_id,
            &operation_id,
        )
        .unwrap()
        .into_iter()
        .map(|row| (row.state, row.offset))
        .collect();
        let row = |state: &str, offset| (state.to_owned(), offset);
        assert_eq!(
            states,
            [row("complete", 4), row("reserved", 0), row("reserved", 0)]
        );
    }

    #[test]
    fn a_held_attachment_draft_keeps_its_spool_copy_and_upload_progress() {
        let mut journal = crate::journal::Journal::open_in_memory().unwrap();
        let (context, _) = remote_fixture(&mut journal);
        let operation_id = Uuid::new_v4().to_string();
        let spool_id = Uuid::new_v4().to_string();
        let sha = "a".repeat(64);
        journal
            .connection()
            .execute(
                "INSERT INTO spool_files
                 (spool_id, channel_id, profile_id, name, size_bytes, sha256,
                  state, created_at, staged_at)
                 VALUES (?1, ?2, ?3, 'evidence.bin', 4, ?4, 'pending',
                         strftime('%Y-%m-%dT%H:%M:%SZ', 'now'), NULL)",
                params![
                    &spool_id,
                    &context.channel_id,
                    context.profile_id.as_deref(),
                    &sha
                ],
            )
            .unwrap();
        let manifest =
            ManifestEntry::new(spool_id.clone(), 1, "evidence.bin".into(), 4, sha.clone());
        let staged = send_remote_with_attachments(
            journal.connection_mut(),
            &context,
            &send_fields(&operation_id, true, "held body"),
            std::slice::from_ref(&manifest),
        )
        .unwrap();
        assert_eq!(staged.attachments.len(), 1);
        journal
            .connection()
            .execute(
                "UPDATE upload_progress SET upload_id = ?4, offset = 2, state = 'uploading'
                 WHERE channel_id = ?1 AND sender_agent_id = ?2 AND operation_id = ?3",
                params![
                    &context.channel_id,
                    &context.agent_id,
                    &operation_id,
                    Uuid::new_v4().to_string()
                ],
            )
            .unwrap();
        let entry = queue_entry(journal.connection(), &operation_id)
            .unwrap()
            .expect("queued row");
        hold_draft(journal.connection_mut(), &entry, "profile_logged_out").unwrap();

        let (reason, payload): (String, String) = journal
            .connection()
            .query_row(
                "SELECT reason, payload FROM held_drafts WHERE operation_id = ?1",
                params![&operation_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("held draft");
        assert_eq!(reason, "profile_logged_out");
        assert!(
            payload.contains(&spool_id),
            "the held draft keeps the manifest"
        );
        let spool: i64 = journal
            .connection()
            .query_row("SELECT count(*) FROM spool_files", [], |row| row.get(0))
            .unwrap();
        assert_eq!(spool, 1, "the held draft keeps its spool copy (S5-R4)");
        let (offset, state): (i64, String) = journal
            .connection()
            .query_row(
                "SELECT offset, state FROM upload_progress WHERE operation_id = ?1",
                params![&operation_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("upload progress survives the hold");
        assert_eq!(offset, 2);
        assert_eq!(state, "uploading");

        // An attachment resubmit keeps its original operation ID because the
        // server reservation is keyed by it; the durable progress is untouched
        // so the daemon resumes from offset 2 instead of re-sending the bytes.
        let source = resubmit_source(journal.connection(), &operation_id).unwrap();
        let returned = resubmit_commit(journal.connection_mut(), &source).unwrap();
        assert_eq!(returned, operation_id);
        let (offset, upload, spool, state): (i64, Option<String>, String, String) = journal
            .connection()
            .query_row(
                "SELECT offset, upload_id, spool_id, state FROM upload_progress
                 WHERE operation_id = ?1",
                params![&operation_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("resumed progress");
        assert_eq!(offset, 2, "the durable offset survives a resubmit");
        assert!(upload.is_some());
        assert_eq!(spool, spool_id);
        assert_eq!(state, "uploading");
        let outbox: i64 = journal
            .connection()
            .query_row(
                "SELECT count(*) FROM outbox WHERE operation_id = ?1 AND state = 'queued'",
                params![&operation_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(outbox, 1);
    }

    #[test]
    fn a_channel_departure_holds_queued_rows_and_keeps_held_progress() {
        let mut journal = crate::journal::Journal::open_in_memory().unwrap();
        let (context, _) = remote_fixture(&mut journal);
        let queued = Uuid::new_v4().to_string();
        let spool_id = Uuid::new_v4().to_string();
        let sha = "c".repeat(64);
        journal
            .connection()
            .execute(
                "INSERT INTO spool_files
                 (spool_id, channel_id, profile_id, name, size_bytes, sha256,
                  state, created_at, staged_at)
                 VALUES (?1, ?2, ?3, 'departure.bin', 8, ?4, 'pending',
                         strftime('%Y-%m-%dT%H:%M:%SZ', 'now'), NULL)",
                params![
                    &spool_id,
                    &context.channel_id,
                    context.profile_id.as_deref(),
                    &sha
                ],
            )
            .unwrap();
        let manifest =
            ManifestEntry::new(spool_id.clone(), 1, "departure.bin".into(), 8, sha.clone());
        send_remote_with_attachments(
            journal.connection_mut(),
            &context,
            &send_fields(&queued, true, "queued body"),
            std::slice::from_ref(&manifest),
        )
        .unwrap();
        journal
            .connection()
            .execute(
                "UPDATE upload_progress SET upload_id = ?4, offset = 3, state = 'uploading'
                 WHERE channel_id = ?1 AND sender_agent_id = ?2 AND operation_id = ?3",
                params![
                    &context.channel_id,
                    &context.agent_id,
                    &queued,
                    Uuid::new_v4().to_string()
                ],
            )
            .unwrap();

        // Another agent of the same person was refused. That says nothing about
        // this one.
        let other = Uuid::new_v4().to_string();
        journal
            .connection()
            .execute_batch(&format!(
                "INSERT INTO agents (agent_id, display_name, created_at)
                 VALUES ('{other}', 'other', '2026');
                 INSERT INTO memberships (channel_id, agent_id, display_name, joined_at, origin)
                 VALUES ('{channel}', '{other}', 'other', '2026', 'remote_self');",
                channel = context.channel_id
            ))
            .unwrap();
        let others = Context {
            agent_id: other.clone(),
            agent: "other".into(),
            ..context.clone()
        };
        let barred = |journal: &crate::journal::Journal| {
            let profile = context.profile_id.as_deref().unwrap();
            barrier_for(journal.connection(), profile, &context.channel_id, None, 1).unwrap()
        };
        for left in [false, true] {
            let refused = Uuid::new_v4().to_string();
            let fields = send_fields(&refused, true, "refused body");
            send_remote(journal.connection_mut(), &others, &fields).unwrap();
            if left {
                hold_agent_drafts(journal.connection_mut(), &context.channel_id, &other).unwrap();
            } else {
                let entry = queue_entry(journal.connection(), &refused)
                    .unwrap()
                    .unwrap();
                hold_draft(journal.connection_mut(), &entry, "membership_revoked").unwrap();
            }
            assert_eq!(barred(&journal), None);
            let ours = "SET origin = 'remote_self' WHERE origin = 'remote_peer' AND agent_id = ?1";
            let changed = journal
                .connection()
                .execute(&format!("UPDATE memberships {ours}"), [&other]);
            assert_eq!(changed.unwrap(), 1, "it no longer stood for this person");
            assert!(
                queue_entry(journal.connection(), &refused)
                    .unwrap()
                    .is_none()
            );
            assert!(
                queue_entry(journal.connection(), &queued)
                    .unwrap()
                    .is_some()
            );
        }
        journal
            .connection()
            .execute("DELETE FROM held_drafts", [])
            .unwrap();

        // A draft held earlier by another barrier survives untouched.
        let held = Uuid::new_v4().to_string();
        send_remote(
            journal.connection_mut(),
            &context,
            &send_fields(&held, true, "held body"),
        )
        .unwrap();
        let entry = queue_entry(journal.connection(), &held)
            .unwrap()
            .expect("held source");
        hold_draft(journal.connection_mut(), &entry, "stale_generation").unwrap();

        let moved = hold_channel_drafts(
            journal.connection_mut(),
            &context.channel_id,
            "membership_revoked",
        )
        .unwrap();
        assert_eq!(moved, 1);

        let outbox: i64 = journal
            .connection()
            .query_row("SELECT count(*) FROM outbox", [], |row| row.get(0))
            .unwrap();
        assert_eq!(outbox, 0, "every queued row left the sync queue");
        let mut statement = journal
            .connection()
            .prepare("SELECT operation_id, reason FROM held_drafts ORDER BY operation_id")
            .unwrap();
        let rows: Vec<(String, String)> = statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert!(
            rows.iter().any(|(operation, reason)| {
                operation == &queued && reason == "membership_revoked"
            })
        );
        assert!(
            rows.iter()
                .any(|(operation, reason)| { operation == &held && reason == "stale_generation" })
        );
        let (offset, state): (i64, String) = journal
            .connection()
            .query_row(
                "SELECT offset, state FROM upload_progress WHERE operation_id = ?1",
                params![&queued],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("upload progress survives the departure");
        assert_eq!(offset, 3);
        assert_eq!(state, "uploading");
        let spool: i64 = journal
            .connection()
            .query_row("SELECT count(*) FROM spool_files", [], |row| row.get(0))
            .unwrap();
        assert_eq!(spool, 1, "the spool copy survives the departure");
        let (observed, last_error): (String, Option<String>) = journal
            .connection()
            .query_row(
                "SELECT observed_state, last_error FROM channels WHERE channel_id = ?1",
                params![&context.channel_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(observed, "membership_revoked");
        assert_eq!(last_error.as_deref(), Some("membership_revoked"));
    }

    #[test]
    fn expiry_fails_only_past_due_consented_rows() {
        let mut journal = crate::journal::Journal::open_in_memory().unwrap();
        let (context, _) = remote_fixture(&mut journal);
        let due = Uuid::new_v4().to_string();
        let future = Uuid::new_v4().to_string();
        send_remote(
            journal.connection_mut(),
            &context,
            &send_fields(&due, true, "due"),
        )
        .unwrap();
        send_remote(
            journal.connection_mut(),
            &context,
            &send_fields(&future, true, "future"),
        )
        .unwrap();
        journal
            .connection()
            .execute(
                "UPDATE outbox SET expires_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-1 hour')
                 WHERE operation_id = ?1",
                params![&due],
            )
            .unwrap();
        assert_eq!(expire_queued(journal.connection()).unwrap(), 1);
        let state = |id: &str| -> String {
            journal
                .connection()
                .query_row(
                    "SELECT state FROM outbox WHERE operation_id = ?1",
                    params![id],
                    |row| row.get(0),
                )
                .unwrap()
        };
        assert_eq!(state(&due), "failed");
        assert_eq!(state(&future), "queued");
        let result: Option<String> = journal
            .connection()
            .query_row(
                "SELECT result FROM outbox WHERE operation_id = ?1",
                params![&due],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(result.as_deref(), Some("queue_expired"));
        let payload: Option<String> = journal
            .connection()
            .query_row(
                "SELECT payload FROM outbox WHERE operation_id = ?1",
                params![&due],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(payload, None, "an expired row is never replayed");

        let listed = queue_values(journal.connection(), None, None).unwrap();
        assert_eq!(listed["expired"].as_array().unwrap().len(), 1);
        assert_eq!(
            listed["expired"][0]["operation_id"].as_str(),
            Some(due.as_str())
        );
        assert_eq!(listed["expired"][0]["state"].as_str(), Some("failed"));
        assert_eq!(
            listed["expired"][0]["result"].as_str(),
            Some("queue_expired")
        );
        assert!(!listed.to_string().contains("synthetic subject"));
        assert!(!listed.to_string().contains("payload"));
        assert_eq!(
            resubmit_source(journal.connection(), &due)
                .unwrap_err()
                .code,
            "queue_expired"
        );

        // However many there are, the oldest can always be seen and settled.
        journal
            .connection()
            .execute(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 4000)
                 INSERT INTO held_drafts
                 (channel_id, sender_agent_id, operation_id, message_id, generation, digest,
                  payload, reason, held_at)
                 SELECT o.channel_id, o.sender_agent_id,
                        printf('00000000-0000-4000-8000-%012d', i),
                        printf('00000000-0000-4000-9000-%012d', i),
                        1, o.digest, '', 'grant_revoked', '2026-01-01T00:00:00Z'
                 FROM n JOIN outbox o ON o.operation_id = ?1",
                params![&due],
            )
            .unwrap();
        let listed = queue_values(journal.connection(), None, None).unwrap();
        assert!(listed.to_string().len() < crate::ipc::RESPONSE_LIMIT / 2);
        assert_eq!(listed["held_count"], 4000);
        assert_eq!(listed["more"], true);
        assert_eq!(
            listed["held"][0]["operation_id"],
            "00000000-0000-4000-8000-000000000001"
        );
        journal
            .connection()
            .execute("DELETE FROM held_drafts", [])
            .unwrap();
        let listed = queue_values(journal.connection(), None, None).unwrap();
        assert_eq!(listed["more"], false);

        // The server was being asked meanwhile, and its refusal comes now.
        let late = queue_entry(journal.connection(), &due).unwrap().unwrap();
        hold_draft(journal.connection_mut(), &late, "stale_generation").unwrap();
        let listed = queue_values(journal.connection(), None, None).unwrap();
        assert_eq!(listed["held"].as_array().unwrap().len(), 0);
        assert_eq!(listed["expired"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn resubmit_keeps_the_payload_and_the_operation_id() {
        let mut journal = crate::journal::Journal::open_in_memory().unwrap();
        let (context, _) = remote_fixture(&mut journal);
        let operation_id = Uuid::new_v4().to_string();
        let staged = send_remote(
            journal.connection_mut(),
            &context,
            &send_fields(&operation_id, true, "resubmit me"),
        )
        .unwrap();
        let entry = queue_entry(journal.connection(), &operation_id)
            .unwrap()
            .expect("queued row");
        hold_draft(journal.connection_mut(), &entry, "profile_logged_out").unwrap();
        let source = resubmit_source(journal.connection(), &operation_id).unwrap();
        assert!(source.held);
        assert_eq!(source.message_id, staged.message_id);
        let kept = resubmit_commit(journal.connection_mut(), &source).unwrap();
        assert_eq!(kept, operation_id, "a repeated send finds this one");

        let (state, message_id, payload, allow_queue): (String, String, String, i64) = journal
            .connection()
            .query_row(
                "SELECT state, message_id, payload, allow_queue FROM outbox
                 WHERE operation_id = ?1",
                params![&operation_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(state, "queued");
        assert_eq!(message_id, staged.message_id);
        assert!(payload.contains("resubmit me"));
        assert_eq!(allow_queue, 1);
        let old: i64 = journal
            .connection()
            .query_row(
                "SELECT count(*) FROM held_drafts WHERE operation_id = ?1",
                params![&operation_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(old, 0, "the held draft left in the same transaction");
    }

    #[test]
    fn replay_fields_requires_an_exact_stored_payload() {
        let mut journal = crate::journal::Journal::open_in_memory().unwrap();
        let (context, _) = remote_fixture(&mut journal);
        let operation_id = Uuid::new_v4().to_string();
        let staged = send_remote(
            journal.connection_mut(),
            &context,
            &send_fields(&operation_id, true, "replayable body"),
        )
        .unwrap();
        let entry = queue_entry(journal.connection(), &operation_id)
            .unwrap()
            .expect("queued row");
        let fields = replay_fields(&entry).expect("a complete payload is replayable");
        assert_eq!(fields.kind, "question");
        assert_eq!(fields.recipient.as_deref(), Some("owner"));
        assert_eq!(fields.reply_to, None);
        assert_eq!(fields.subject, "synthetic subject");
        assert_eq!(fields.body, "replayable body");

        // A missing payload is never replayable.
        journal
            .connection()
            .execute(
                "UPDATE outbox SET payload = NULL WHERE operation_id = ?1",
                params![&operation_id],
            )
            .unwrap();
        let entry = queue_entry(journal.connection(), &operation_id)
            .unwrap()
            .expect("queued row");
        assert_eq!(replay_fields(&entry), None);

        // Unparseable JSON is never replayable.
        journal
            .connection()
            .execute(
                "UPDATE outbox SET payload = 'not json' WHERE operation_id = ?1",
                params![&operation_id],
            )
            .unwrap();
        let entry = queue_entry(journal.connection(), &operation_id)
            .unwrap()
            .expect("queued row");
        assert_eq!(replay_fields(&entry), None);

        // A kind that this client never stages is never replayable.
        journal
            .connection()
            .execute(
                "UPDATE outbox SET payload = ?2 WHERE operation_id = ?1",
                params![
                    &operation_id,
                    json!({
                        "kind": "resolution",
                        "recipient": "owner",
                        "reply_to": null,
                        "subject": "",
                        "body": "replayable body",
                    })
                    .to_string(),
                ],
            )
            .unwrap();
        let entry = queue_entry(journal.connection(), &operation_id)
            .unwrap()
            .expect("queued row");
        assert_eq!(replay_fields(&entry), None);

        // A payload that no longer matches the recorded digest is never
        // replayable: it cannot be published under the original message ID.
        journal
            .connection()
            .execute(
                "UPDATE outbox SET payload = ?2 WHERE operation_id = ?1",
                params![
                    &operation_id,
                    json!({
                        "kind": "question",
                        "recipient": "owner",
                        "reply_to": null,
                        "subject": "synthetic subject",
                        "body": "tampered body",
                    })
                    .to_string(),
                ],
            )
            .unwrap();
        let entry = queue_entry(journal.connection(), &operation_id)
            .unwrap()
            .expect("queued row");
        assert_eq!(replay_fields(&entry), None);
        assert_eq!(entry.message_id, staged.message_id);
    }

    #[test]
    fn accepted_and_failed_rows_do_not_keep_a_replay_payload() {
        let mut journal = crate::journal::Journal::open_in_memory().unwrap();
        let (context, _) = remote_fixture(&mut journal);

        let accepted_id = Uuid::new_v4().to_string();
        send_remote(
            journal.connection_mut(),
            &context,
            &send_fields(&accepted_id, false, "settled body"),
        )
        .unwrap();
        mark_accepted(
            journal.connection(),
            &context.channel_id,
            &context.agent_id,
            &accepted_id,
            12,
        )
        .unwrap();

        let failed_id = Uuid::new_v4().to_string();
        send_remote(
            journal.connection_mut(),
            &context,
            &send_fields(&failed_id, true, "failed body"),
        )
        .unwrap();
        mark_state(
            journal.connection(),
            &context.channel_id,
            &context.agent_id,
            &failed_id,
            "failed",
            Some("not_committed"),
        )
        .unwrap();

        let uncertain_id = Uuid::new_v4().to_string();
        send_remote(
            journal.connection_mut(),
            &context,
            &send_fields(&uncertain_id, true, "uncertain body"),
        )
        .unwrap();
        mark_state(
            journal.connection(),
            &context.channel_id,
            &context.agent_id,
            &uncertain_id,
            "uncertain",
            Some("uncertain_outcome"),
        )
        .unwrap();

        // A refusal of a later attempt does not say what became of the first.
        for (id, code) in [
            (&uncertain_id, "uncertain_outcome"),
            (&failed_id, "refused"),
        ] {
            mark_refused(
                journal.connection(),
                &context.channel_id,
                &context.agent_id,
                id,
                "refused",
            )
            .unwrap();
            let result: String = journal
                .connection()
                .query_row(
                    "SELECT result FROM outbox WHERE operation_id = ?1",
                    params![id],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(result, code);
        }

        fn stored_payload(journal: &crate::journal::Journal, id: &str) -> Option<String> {
            journal
                .connection()
                .query_row(
                    "SELECT payload FROM outbox WHERE operation_id = ?1",
                    params![id],
                    |row| row.get(0),
                )
                .unwrap()
        }
        assert_eq!(
            stored_payload(&journal, &accepted_id),
            None,
            "an accepted row is settled"
        );
        assert_eq!(
            stored_payload(&journal, &failed_id),
            None,
            "a failed row is never replayed"
        );
        assert!(
            stored_payload(&journal, &uncertain_id)
                .is_some_and(|text| text.contains("uncertain body")),
            "an uncertain row keeps its payload for a consented replay"
        );

        // A receipt found for a held draft restores an accepted row without a
        // replay copy.
        let held_id = Uuid::new_v4().to_string();
        send_remote(
            journal.connection_mut(),
            &context,
            &send_fields(&held_id, true, "held body"),
        )
        .unwrap();
        let entry = queue_entry(journal.connection(), &held_id)
            .unwrap()
            .expect("queued row");
        hold_draft(journal.connection_mut(), &entry, "stale_generation").unwrap();
        let source = resubmit_source(journal.connection(), &held_id).unwrap();
        accept_held(journal.connection_mut(), &source, 13).unwrap();
        assert_eq!(stored_payload(&journal, &held_id), None);
        let state: String = journal
            .connection()
            .query_row(
                "SELECT state FROM outbox WHERE operation_id = ?1",
                params![&held_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state, "accepted");
    }

    #[test]
    fn a_receipt_settles_a_draft_that_another_resubmit_moved() {
        let mut journal = crate::journal::Journal::open_in_memory().unwrap();
        let (context, _) = remote_fixture(&mut journal);
        let operation_id = Uuid::new_v4().to_string();
        let fields = send_fields(&operation_id, true, "twice");
        send_remote(journal.connection_mut(), &context, &fields).unwrap();
        let entry = queue_entry(journal.connection(), &operation_id)
            .unwrap()
            .expect("queued row");
        hold_draft(journal.connection_mut(), &entry, "profile_logged_out").unwrap();
        let source = resubmit_source(journal.connection(), &operation_id).unwrap();
        resubmit_commit(journal.connection_mut(), &source).unwrap();
        accept_held(journal.connection_mut(), &source, 13).unwrap();
        let settled: (String, i64, Option<String>) = journal
            .connection()
            .query_row("SELECT state, remote_seq, payload FROM outbox", [], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .unwrap();
        assert_eq!(settled, ("accepted".to_owned(), 13, None));
    }

    #[test]
    fn a_message_of_a_local_channel_cannot_be_resubmitted() {
        let mut journal = crate::journal::Journal::open_in_memory().unwrap();
        let (context, _) = remote_fixture(&mut journal);
        let operation_id = Uuid::new_v4().to_string();
        let fields = send_fields(&operation_id, true, "local");
        send_remote(journal.connection_mut(), &context, &fields).unwrap();
        journal
            .connection()
            .execute(
                "UPDATE channels SET profile_id = NULL, remote_channel_id = NULL",
                [],
            )
            .unwrap();
        let refused = resubmit_source(journal.connection(), &operation_id).err();
        assert_eq!(refused.expect("refused").code, "not_resubmittable");
    }

    #[test]
    fn discard_accepts_held_and_queued_but_refuses_uncertain() {
        let mut journal = crate::journal::Journal::open_in_memory().unwrap();
        let (context, _) = remote_fixture(&mut journal);
        let queued_id = Uuid::new_v4().to_string();
        send_remote(
            journal.connection_mut(),
            &context,
            &send_fields(&queued_id, true, "discard queued"),
        )
        .unwrap();
        let discarded = discard(journal.connection_mut(), &queued_id).unwrap();
        assert_eq!(discarded["state"].as_str(), Some("queued"));
        assert_eq!(discarded["discarded"].as_bool(), Some(true));

        let uncertain_id = Uuid::new_v4().to_string();
        send_remote(
            journal.connection_mut(),
            &context,
            &send_fields(&uncertain_id, false, "uncertain"),
        )
        .unwrap();
        mark_state(
            journal.connection(),
            &context.channel_id,
            &context.agent_id,
            &uncertain_id,
            "uncertain",
            Some("uncertain_outcome"),
        )
        .unwrap();
        assert_eq!(
            discard(journal.connection_mut(), &uncertain_id)
                .unwrap_err()
                .code,
            "not_discardable"
        );
        assert_eq!(
            resubmit_source(journal.connection(), &uncertain_id)
                .unwrap_err()
                .code,
            "not_resubmittable"
        );
        let failed_id = Uuid::new_v4().to_string();
        send_remote(
            journal.connection_mut(),
            &context,
            &send_fields(&failed_id, false, "failed"),
        )
        .unwrap();
        mark_state(
            journal.connection(),
            &context.channel_id,
            &context.agent_id,
            &failed_id,
            "failed",
            Some("forbidden"),
        )
        .unwrap();
        assert_eq!(
            resubmit_source(journal.connection(), &failed_id)
                .unwrap_err()
                .code,
            "not_resubmittable"
        );
        assert_eq!(
            discard(journal.connection_mut(), "not-a-uuid")
                .unwrap_err()
                .code,
            "invalid_payload"
        );
    }

    /// The mark follows the message wherever it waits, and a discard tells it.
    #[test]
    fn a_discard_says_that_the_message_may_have_arrived() {
        for doubted in [false, true] {
            let mut journal = crate::journal::Journal::open_in_memory().unwrap();
            let (context, _) = remote_fixture(&mut journal);
            let operation_id = Uuid::new_v4().to_string();
            send_remote(
                journal.connection_mut(),
                &context,
                &send_fields(&operation_id, true, "synthetic"),
            )
            .unwrap();
            if doubted {
                doubt_queued(journal.connection()).unwrap();
            }
            let entry = queue_entry(journal.connection(), &operation_id)
                .unwrap()
                .unwrap();
            hold_draft(journal.connection_mut(), &entry, "profile_logged_out").unwrap();
            assert_eq!(
                may_have_arrived(journal.connection(), &operation_id).unwrap(),
                doubted,
                "held"
            );
            let source = resubmit_source(journal.connection(), &operation_id).unwrap();
            resubmit_commit(journal.connection_mut(), &source).unwrap();
            let answer = discard(journal.connection_mut(), &operation_id).unwrap();
            assert_eq!(answer["state"], "queued");
            assert_eq!(answer["may_have_arrived"], doubted);
        }
    }

    /// Setting a message aside after the server lost data keeps the mark too.
    #[test]
    fn a_discard_of_a_message_set_aside_says_that_it_may_have_arrived() {
        for (waits, doubted) in [
            ("queued", false),
            ("queued", true),
            ("uncertain", true),
            ("held", false),
            ("held", true),
        ] {
            let mut journal = crate::journal::Journal::open_in_memory().unwrap();
            let (context, _) = remote_fixture(&mut journal);
            let operation_id = Uuid::new_v4().to_string();
            send_remote(
                journal.connection_mut(),
                &context,
                &send_fields(&operation_id, true, "synthetic"),
            )
            .unwrap();
            if waits == "uncertain" {
                journal
                    .connection()
                    .execute("UPDATE outbox SET state = 'uncertain'", [])
                    .unwrap();
            } else if doubted {
                doubt_queued(journal.connection()).unwrap();
            }
            if waits == "held" {
                let entry = queue_entry(journal.connection(), &operation_id)
                    .unwrap()
                    .unwrap();
                hold_draft(journal.connection_mut(), &entry, "stale_generation").unwrap();
            }
            let channel_id: String = journal
                .connection()
                .query_row("SELECT channel_id FROM channels", [], |row| row.get(0))
                .unwrap();
            let transaction = journal.connection_mut().transaction().unwrap();
            crate::sync_quarantine::quarantine_purged(&transaction, &channel_id).unwrap();
            transaction.commit().unwrap();
            let answer = discard(journal.connection_mut(), &operation_id).unwrap();
            assert_eq!(answer["state"], "quarantined");
            assert_eq!(answer["may_have_arrived"], doubted, "{waits}");
        }
    }

    #[test]
    fn a_message_discarded_during_a_resubmit_stays_discarded() {
        let mut journal = crate::journal::Journal::open_in_memory().unwrap();
        let (context, _) = remote_fixture(&mut journal);
        let new_id = || Uuid::new_v4().to_string();
        let rows = |journal: &crate::journal::Journal| -> i64 {
            journal
                .connection()
                .query_row("SELECT count(*) FROM outbox", [], |row| row.get(0))
                .unwrap()
        };
        for held in [false, true] {
            let operation_id = new_id();
            let fields = send_fields(&operation_id, true, "changed my mind");
            send_remote(journal.connection_mut(), &context, &fields).unwrap();
            if held {
                let entry = queue_entry(journal.connection(), &operation_id);
                let entry = entry.unwrap().unwrap();
                hold_draft(journal.connection_mut(), &entry, "stale_generation").unwrap();
            }
            let source = resubmit_source(journal.connection(), &operation_id).unwrap();
            assert_eq!(source.held, held);
            discard(journal.connection_mut(), &operation_id).unwrap();
            let refused = resubmit_commit(journal.connection_mut(), &source);
            assert_eq!(refused.unwrap_err().code, "not_resubmittable");
            assert_eq!(rows(&journal), 0);
        }
        // A row that was accepted in between is not queued a second time.
        let operation_id = new_id();
        let fields = send_fields(&operation_id, true, "already there");
        send_remote(journal.connection_mut(), &context, &fields).unwrap();
        let source = resubmit_source(journal.connection(), &operation_id).unwrap();
        mark_accepted(
            journal.connection(),
            &context.channel_id,
            &context.agent_id,
            &operation_id,
            3,
        )
        .unwrap();
        assert!(resubmit_commit(journal.connection_mut(), &source).is_err());
        assert_eq!(rows(&journal), 1);
    }

    #[test]
    fn a_wrong_field_is_named_without_its_value() {
        let fields = |value: Value| value.as_object().cloned().expect("fields");
        let missing = string(&fields(json!({})), "body").expect_err("missing");
        assert!(missing.description.contains("`body` is missing"));
        let secret = fields(json!({"operation_id": "synthetic-secret", "allow_queue": "yes"}));
        let wrong = operation_id(&secret).expect_err("not a UUID");
        assert_eq!(wrong.code, "invalid_payload");
        assert!(wrong.description.contains("`operation_id` must be a UUID"));
        assert!(!wrong.description.contains("synthetic-secret"));
        let wrong = optional_bool(&secret, "allow_queue").expect_err("not a switch");
        assert!(
            wrong
                .description
                .contains("`allow_queue` must be true or false")
        );
    }

    #[test]
    fn a_time_with_milliseconds_has_an_age_too() {
        for time in ["2026-01-01T00:00:00Z", "2026-01-01T00:00:00.123Z"] {
            assert!(age_seconds(Some(time)).is_some_and(|age| age > 0), "{time}");
        }
        assert_eq!(age_seconds(Some("synthetic")), None);
    }

    /// What was sent long ago stays in this table.
    #[test]
    fn what_waits_is_found_without_reading_what_was_sent() {
        let journal = crate::journal::Journal::open_in_memory().unwrap();
        let connection = journal.connection();
        let mut statement = connection
            .prepare(&format!("EXPLAIN QUERY PLAN {WAITING_OF_CHANNEL}"))
            .unwrap();
        let plan: Vec<String> = statement
            .query_map(["channel"], |row| row.get(3))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(
            plan.iter()
                .any(|step| step.contains("outbox_due (state=?)")),
            "{plan:?}"
        );
    }

    /// Discarding a held draft while its receipt lookup runs leaves `place = None`
    /// in `accept_held`. Using `NEXT_PLACE` keeps its new outbox rowid disjoint
    /// from unrelated drafts still in `held_drafts`.
    #[test]
    fn accept_held_after_concurrent_discard_does_not_collide_with_other_held_drafts() {
        let mut journal = crate::journal::Journal::open_in_memory().unwrap();
        let (context, _) = remote_fixture(&mut journal);
        let stage_held = |journal: &mut crate::journal::Journal, body: &str| {
            let op = Uuid::new_v4().to_string();
            send_remote(
                journal.connection_mut(),
                &context,
                &send_fields(&op, true, body),
            )
            .expect("stage");
            let entry = queue_entry(journal.connection(), &op).unwrap().unwrap();
            hold_draft(journal.connection_mut(), &entry, "profile_logged_out").unwrap();
            op
        };
        let op1 = stage_held(&mut journal, "first");
        let op2 = stage_held(&mut journal, "second");
        let source1 = resubmit_source(journal.connection(), &op1).unwrap();
        let source2 = resubmit_source(journal.connection(), &op2).unwrap();
        // op1 is discarded while its receipt lookup is in flight; outbox is empty
        // and op2 holds rowid 1 in held_drafts.
        discard(journal.connection_mut(), &op1).unwrap();
        journal
            .connection()
            .execute(
                "UPDATE held_drafts SET rowid = 1 WHERE operation_id = ?1",
                params![&op2],
            )
            .unwrap();
        accept_held(journal.connection_mut(), &source1, 10).unwrap();
        // Unrelated held draft op2 must still move cleanly back to outbox.
        assert_eq!(
            resubmit_commit(journal.connection_mut(), &source2).unwrap(),
            op2
        );
    }

    /// Re-checking held reason and outbox expiry inside `resubmit_commit` closes
    /// the TOCTOU window across the async receipt lookup.
    #[test]
    fn resubmit_commit_refuses_newly_retired_held_draft_and_expired_outbox_row() {
        let mut journal = crate::journal::Journal::open_in_memory().unwrap();
        let (context, _) = remote_fixture(&mut journal);
        let stage = |journal: &mut crate::journal::Journal, body: &str| {
            let op = Uuid::new_v4().to_string();
            send_remote(
                journal.connection_mut(),
                &context,
                &send_fields(&op, true, body),
            )
            .expect("stage");
            op
        };
        let held_op = stage(&mut journal, "held");
        let entry = queue_entry(journal.connection(), &held_op)
            .unwrap()
            .unwrap();
        hold_draft(journal.connection_mut(), &entry, "profile_logged_out").unwrap();
        let held_source = resubmit_source(journal.connection(), &held_op).unwrap();
        // Thread retires in-place while FetchOperation is in flight.
        journal
            .connection()
            .execute(
                "UPDATE held_drafts SET reason = 'thread_retired' WHERE operation_id = ?1",
                params![&held_op],
            )
            .unwrap();
        assert_eq!(
            resubmit_commit(journal.connection_mut(), &held_source)
                .unwrap_err()
                .code,
            "thread_retired"
        );

        let queued_op = stage(&mut journal, "queued");
        let queued_source = resubmit_source(journal.connection(), &queued_op).unwrap();
        // Outbox row expires while FetchOperation is in flight.
        journal
            .connection()
            .execute(
                "UPDATE outbox SET expires_at = '2000-01-01T00:00:00Z' WHERE operation_id = ?1",
                params![&queued_op],
            )
            .unwrap();
        assert_eq!(
            resubmit_commit(journal.connection_mut(), &queued_source)
                .unwrap_err()
                .code,
            "queue_expired"
        );
    }

    #[test]
    fn mark_membership_revoked_preserves_detached_and_purged_observed_state() {
        let mut journal = crate::journal::Journal::open_in_memory().unwrap();
        let (context, _) = remote_fixture(&mut journal);
        journal
            .connection()
            .execute(
                "UPDATE channels SET observed_state = 'detached', detached_at = '2026-01-01T00:00:00Z'
                 WHERE channel_id = ?1",
                params![&context.channel_id],
            )
            .unwrap();
        let tx = journal.connection_mut().transaction().unwrap();
        mark_membership_revoked(&tx, &context.channel_id).unwrap();
        tx.commit().unwrap();
        let (observed, last_error): (String, Option<String>) = journal
            .connection()
            .query_row(
                "SELECT observed_state, last_error FROM channels WHERE channel_id = ?1",
                params![&context.channel_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            (observed.as_str(), last_error.as_deref()),
            ("detached", Some("membership_revoked"))
        );

        journal
            .connection()
            .execute(
                "UPDATE channels SET detached_at = NULL, observed_state = 'purged', last_error = 'channel_purged'
                 WHERE channel_id = ?1",
                params![&context.channel_id],
            )
            .unwrap();
        let tx = journal.connection_mut().transaction().unwrap();
        mark_membership_revoked(&tx, &context.channel_id).unwrap();
        tx.commit().unwrap();
        let (observed, last_error): (String, Option<String>) = journal
            .connection()
            .query_row(
                "SELECT observed_state, last_error FROM channels WHERE channel_id = ?1",
                params![&context.channel_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            (observed.as_str(), last_error.as_deref()),
            ("purged", Some("channel_purged"))
        );
    }

    #[test]
    fn mark_archived_in_transaction_preserves_purged_detached_and_revoked() {
        let mut journal = crate::journal::Journal::open_in_memory().unwrap();
        let (context, _) = remote_fixture(&mut journal);
        for (sql, expected_state, expected_err) in [
            (
                "UPDATE channels SET detached_at = NULL, observed_state = 'purged', last_error = 'channel_purged' WHERE channel_id = ?1",
                "purged",
                Some("channel_purged"),
            ),
            (
                "UPDATE channels SET detached_at = '2026-01-01T00:00:00Z', observed_state = 'detached', last_error = NULL WHERE channel_id = ?1",
                "detached",
                Some("channel_not_open"),
            ),
            (
                "UPDATE channels SET detached_at = NULL, observed_state = 'membership_revoked', last_error = 'membership_revoked' WHERE channel_id = ?1",
                "membership_revoked",
                Some("membership_revoked"),
            ),
        ] {
            journal
                .connection()
                .execute(sql, params![&context.channel_id])
                .unwrap();
            let tx = journal.connection_mut().transaction().unwrap();
            mark_archived_in_transaction(&tx, &context.channel_id).unwrap();
            tx.commit().unwrap();
            let (observed, last_error): (String, Option<String>) = journal
                .connection()
                .query_row(
                    "SELECT observed_state, last_error FROM channels WHERE channel_id = ?1",
                    params![&context.channel_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!(
                (observed.as_str(), last_error.as_deref()),
                (expected_state, expected_err)
            );
        }
    }

    #[test]
    fn local_send_rejects_non_boolean_allow_queue_and_load_thread_orders_null_seq_by_rowid() {
        let mut journal = crate::journal::Journal::open_in_memory().unwrap();
        let (context, _) = remote_fixture(&mut journal);
        let attr = MessageAttribution {
            account_id: "acct".into(),
            device_id: "dev".into(),
            session_id: "sess".into(),
            username: "u".into(),
            hostname: "h".into(),
            agent_name: "infra".into(),
        };
        let mut bad = serde_json::Map::new();
        bad.insert("operation_id".into(), json!(Uuid::new_v4().to_string()));
        bad.insert("kind".into(), json!("status"));
        bad.insert("body".into(), json!("hi"));
        bad.insert("allow_queue".into(), json!("yes"));
        let err = send(journal.connection_mut(), &context, &attr, &bad).unwrap_err();
        assert_eq!(err.code, "invalid_payload");

        // ARCH37-005: count_may_have_arrived uses outbox_by_state index via +channel_id.
        let plan: Vec<String> = journal
            .connection()
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT operation_id FROM outbox
                 WHERE +channel_id = ?1 AND state IN ('queued','uncertain')",
            )
            .unwrap()
            .query_map(params![&context.channel_id], |row| row.get(3))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(
            plan.join(" | ").contains("USING INDEX outbox_due"),
            "expected state-leading outbox_due index: {plan:?}"
        );

        // LC37-05: load_thread orders event_sequence IS NULL rows by rowid.
        assert!(THREAD_MESSAGES.contains("m.rowid"));
    }

    #[test]
    fn expire_queued_at_never_fails_may_have_arrived_row_across_statements() {
        let mut journal = crate::journal::Journal::open_in_memory().unwrap();
        let (context, _) = remote_fixture(&mut journal);
        let op_id = Uuid::new_v4().to_string();
        let msg_id = Uuid::new_v4().to_string();
        journal
            .connection()
            .execute(
                "INSERT INTO outbox
                 (channel_id, sender_agent_id, operation_id, message_id, generation,
                  digest, payload, staged_files, state, allow_queue, may_have_arrived,
                  expires_at, queued_at, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 1, 'd', '{\"body\":\"hi\"}', '[]',
                         'queued', 1, 1, '2026-06-01T00:00:00Z',
                         '2026-05-31T00:00:00Z', '2026-05-31T00:00:00Z', '2026-05-31T00:00:00Z')",
                params![&context.channel_id, &context.agent_id, &op_id, &msg_id],
            )
            .unwrap();
        // Calling expire_queued_at at T transitions the may_have_arrived=1 row
        // to `uncertain` and never `failed/queue_expired` (LC38-02).
        let expired = expire_queued_at(journal.connection(), "2026-06-01T00:00:00Z").unwrap();
        assert_eq!(expired, 0);
        let (state, result): (String, Option<String>) = journal
            .connection()
            .query_row(
                "SELECT state, result FROM outbox WHERE operation_id = ?1",
                params![&op_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(state, "uncertain");
        assert_eq!(result.as_deref(), Some("uncertain_outcome"));

        // Even if the row is reset to `queued` with `may_have_arrived = 1` and
        // Statement 1 is simulated as having missed it (e.g., via a future
        // expires_at before a tick), the complementary guard on Statement 2
        // prevents failing a `may_have_arrived = 1` row with no incomplete
        // uploads, while a `may_have_arrived = 0` row expires normally.
        let op_safe = Uuid::new_v4().to_string();
        let msg_safe = Uuid::new_v4().to_string();
        journal
            .connection()
            .execute(
                "INSERT INTO outbox
                 (channel_id, sender_agent_id, operation_id, message_id, generation,
                  digest, payload, staged_files, state, allow_queue, may_have_arrived,
                  expires_at, queued_at, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 1, 'd', '{\"body\":\"hi\"}', '[]',
                         'queued', 1, 0, '2026-06-01T00:00:00Z',
                         '2026-05-31T00:00:00Z', '2026-05-31T00:00:00Z', '2026-05-31T00:00:00Z')",
                params![&context.channel_id, &context.agent_id, &op_safe, &msg_safe],
            )
            .unwrap();
        // Reset first row back to queued at T and simulate a 1-second wall-clock
        // tick between Statement 1 (T-1s) and Statement 2 (T): Statement 2's
        // complementary guard must refuse to fail the `may_have_arrived = 1` row
        // while still failing the `may_have_arrived = 0` row.
        journal
            .connection()
            .execute(
                "UPDATE outbox SET state = 'queued', result = NULL,
                                   expires_at = '2026-06-01T00:00:00Z'
                 WHERE operation_id = ?1",
                params![&op_id],
            )
            .unwrap();
        let expired2 = expire_queued_with_timestamps(
            journal.connection(),
            "2026-05-31T23:59:59Z",
            "2026-06-01T00:00:00Z",
        )
        .unwrap();
        assert_eq!(expired2, 1);
        let state_safe: String = journal
            .connection()
            .query_row(
                "SELECT state FROM outbox WHERE operation_id = ?1",
                params![&op_safe],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state_safe, "failed");
        let state_doubt: String = journal
            .connection()
            .query_row(
                "SELECT state FROM outbox WHERE operation_id = ?1",
                params![&op_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state_doubt, "queued");
    }

    #[test]
    fn cycle41_mark_accepted_and_uncertain_reconcile_held_drafts() {
        // LC41D-004: if a concurrent channel-scoped hold (detach --keep-held,
        // AccountLeave, etc.) moves an in-flight outbox row into `held_drafts`
        // with `may_have_arrived = 0`, `mark_accepted` reconciles it back into
        // `outbox` as `accepted` with `remote_seq` and removes it from
        // `held_drafts`, while `mark_state("uncertain")` / `mark_unanswered` /
        // `doubt_operation` set `held_drafts.may_have_arrived = 1`.
        let mut journal = crate::journal::Journal::open_in_memory().unwrap();
        let (context, _) = remote_fixture(&mut journal);
        let insert_held = |journal: &mut crate::journal::Journal, op: &str, msg: &str| {
            let sql = format!(
                "INSERT INTO outbox
                 (rowid, channel_id, sender_agent_id, operation_id, message_id, generation,
                  digest, payload, staged_files, state, allow_queue, may_have_arrived,
                  expires_at, queued_at, created_at, updated_at)
                 VALUES ({NEXT_PLACE}, ?1, ?2, ?3, ?4, 1, 'd', '{{\"kind\":\"question\",\"body\":\"hi\"}}',
                         '[]', 'queued', 1, 0, '2026-06-01T00:00:00Z',
                         '2026-05-31T00:00:00Z', '2026-05-31T00:00:00Z', '2026-05-31T00:00:00Z')"
            );
            journal
                .connection()
                .execute(
                    &sql,
                    params![&context.channel_id, &context.agent_id, op, msg],
                )
                .unwrap();
            hold_channel_drafts(
                journal.connection_mut(),
                &context.channel_id,
                "channel_detached",
            )
            .unwrap();
        };

        let op_acc = Uuid::new_v4().to_string();
        let msg_acc = Uuid::new_v4().to_string();
        insert_held(&mut journal, &op_acc, &msg_acc);
        mark_accepted(
            journal.connection(),
            &context.channel_id,
            &context.agent_id,
            &op_acc,
            42,
        )
        .unwrap();
        let receipt = receipt_for_owner(
            journal.connection(),
            &context.channel_id,
            &context.agent_id,
            &op_acc,
        )
        .expect("reconciled receipt must succeed");
        assert_eq!(receipt["state"].as_str(), Some("accepted"));
        assert_eq!(receipt["remote_seq"].as_i64(), Some(42));
        let held_left: i64 = journal
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM held_drafts WHERE operation_id = ?1",
                params![&op_acc],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(held_left, 0);

        let op_unc = Uuid::new_v4().to_string();
        let msg_unc = Uuid::new_v4().to_string();
        insert_held(&mut journal, &op_unc, &msg_unc);
        mark_state(
            journal.connection(),
            &context.channel_id,
            &context.agent_id,
            &op_unc,
            "uncertain",
            Some("uncertain_outcome"),
        )
        .unwrap();
        let mha1: i64 = journal
            .connection()
            .query_row(
                "SELECT may_have_arrived FROM held_drafts WHERE operation_id = ?1",
                params![&op_unc],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(mha1, 1);

        let op_unans = Uuid::new_v4().to_string();
        let msg_unans = Uuid::new_v4().to_string();
        insert_held(&mut journal, &op_unans, &msg_unans);
        mark_unanswered(
            journal.connection(),
            &context.channel_id,
            &context.agent_id,
            &op_unans,
        )
        .unwrap();
        let mha2: i64 = journal
            .connection()
            .query_row(
                "SELECT may_have_arrived FROM held_drafts WHERE operation_id = ?1",
                params![&op_unans],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(mha2, 1);

        let op_doubt = Uuid::new_v4().to_string();
        let msg_doubt = Uuid::new_v4().to_string();
        insert_held(&mut journal, &op_doubt, &msg_doubt);
        doubt_operation(journal.connection(), &op_doubt).unwrap();
        let mha3: i64 = journal
            .connection()
            .query_row(
                "SELECT may_have_arrived FROM held_drafts WHERE operation_id = ?1",
                params![&op_doubt],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(mha3, 1);
    }

    #[test]
    fn cycle42_reconciles_sync_quarantine_and_operation_target() {
        // LC42-001 / LC42D-001 / SC42-003: mark_accepted, mark_state("uncertain"),
        // mark_unanswered, doubt_operation, and operation_target cover
        // sync_quarantine in addition to outbox and held_drafts.
        let mut journal = crate::journal::Journal::open_in_memory().unwrap();
        let (context, _) = remote_fixture(&mut journal);
        let insert_quarantined = |journal: &mut crate::journal::Journal, op: &str, msg: &str| {
            let sql = format!(
                "INSERT INTO outbox
                 (rowid, channel_id, sender_agent_id, operation_id, message_id, generation,
                  digest, payload, staged_files, state, allow_queue, may_have_arrived,
                  expires_at, queued_at, created_at, updated_at)
                 VALUES ({NEXT_PLACE}, ?1, ?2, ?3, ?4, 1, 'd', '{{\"kind\":\"question\",\"body\":\"hi\"}}',
                         '[]', 'queued', 1, 0, '2026-06-01T00:00:00Z',
                         '2026-05-31T00:00:00Z', '2026-05-31T00:00:00Z', '2026-05-31T00:00:00Z')"
            );
            journal
                .connection()
                .execute(
                    &sql,
                    params![&context.channel_id, &context.agent_id, op, msg],
                )
                .unwrap();
            crate::sync_quarantine::quarantine_regression(
                journal.connection_mut(),
                &context.channel_id,
                "device-1",
                0,
                1,
                "server_regression",
            )
            .unwrap();
        };

        let op_acc = Uuid::new_v4().to_string();
        let msg_acc = Uuid::new_v4().to_string();
        insert_quarantined(&mut journal, &op_acc, &msg_acc);
        assert_eq!(
            operation_target(journal.connection(), &op_acc).unwrap(),
            Some((
                context.channel_id.clone(),
                context.agent_id.clone(),
                msg_acc.clone(),
            ))
        );
        mark_accepted(
            journal.connection(),
            &context.channel_id,
            &context.agent_id,
            &op_acc,
            77,
        )
        .unwrap();
        let receipt = receipt_for_owner(
            journal.connection(),
            &context.channel_id,
            &context.agent_id,
            &op_acc,
        )
        .expect("reconciled quarantined receipt must succeed");
        assert_eq!(receipt["state"].as_str(), Some("accepted"));
        assert_eq!(receipt["remote_seq"].as_i64(), Some(77));
        let q_left: i64 = journal
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM sync_quarantine WHERE operation_id = ?1",
                params![&op_acc],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(q_left, 0);

        let op_unc = Uuid::new_v4().to_string();
        let msg_unc = Uuid::new_v4().to_string();
        insert_quarantined(&mut journal, &op_unc, &msg_unc);
        mark_state(
            journal.connection(),
            &context.channel_id,
            &context.agent_id,
            &op_unc,
            "uncertain",
            Some("uncertain_outcome"),
        )
        .unwrap();
        let mha1: i64 = journal
            .connection()
            .query_row(
                "SELECT may_have_arrived FROM sync_quarantine WHERE operation_id = ?1",
                params![&op_unc],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(mha1, 1);

        let op_unans = Uuid::new_v4().to_string();
        let msg_unans = Uuid::new_v4().to_string();
        insert_quarantined(&mut journal, &op_unans, &msg_unans);
        mark_unanswered(
            journal.connection(),
            &context.channel_id,
            &context.agent_id,
            &op_unans,
        )
        .unwrap();
        let mha2: i64 = journal
            .connection()
            .query_row(
                "SELECT may_have_arrived FROM sync_quarantine WHERE operation_id = ?1",
                params![&op_unans],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(mha2, 1);

        let op_doubt = Uuid::new_v4().to_string();
        let msg_doubt = Uuid::new_v4().to_string();
        insert_quarantined(&mut journal, &op_doubt, &msg_doubt);
        doubt_operation(journal.connection(), &op_doubt).unwrap();
        let mha3: i64 = journal
            .connection()
            .query_row(
                "SELECT may_have_arrived FROM sync_quarantine WHERE operation_id = ?1",
                params![&op_doubt],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(mha3, 1);
    }

    #[test]
    fn cycle43_accept_held_clears_sync_quarantine() {
        // LC43-003 / LC43D-005 / SC43-004: when a held draft was quarantined
        // while a resubmit was in flight, accept_held must delete the matching
        // sync_quarantine row atomically when moving it into outbox as accepted.
        let mut journal = crate::journal::Journal::open_in_memory().unwrap();
        let (context, _) = remote_fixture(&mut journal);
        let op_id = Uuid::new_v4().to_string();
        let msg_id = Uuid::new_v4().to_string();
        let digest = "b".repeat(64);
        journal
            .connection()
            .execute(
                "INSERT INTO sync_quarantine
                 (channel_id, sender_agent_id, operation_id, message_id, generation,
                  digest, payload, staged_files, source_state, original_reason,
                  reason, quarantined_at, may_have_arrived)
                 VALUES (?1, ?2, ?3, ?4, 1, ?5, NULL, '[]', 'held', 'grant_revoked',
                         'generation_regression', '2026-01-01T00:00:00Z', 0)",
                params![
                    &context.channel_id,
                    &context.agent_id,
                    &op_id,
                    &msg_id,
                    &digest
                ],
            )
            .unwrap();
        let source = ResubmitSource {
            channel_id: context.channel_id.clone(),
            remote_channel_id: "remote-ch".to_owned(),
            profile_id: "prof-1".to_owned(),
            sender_agent_id: context.agent_id.clone(),
            operation_id: op_id.clone(),
            message_id: msg_id.clone(),
            generation: 1,
            digest,
            payload: String::new(),
            staged_files: "[]".to_owned(),
            allow_queue: true,
            held: true,
            state: "held".to_owned(),
            expires_at: None,
            reason: Some("grant_revoked".to_owned()),
        };
        accept_held(journal.connection_mut(), &source, 42).unwrap();
        let state: String = journal
            .connection()
            .query_row(
                "SELECT state FROM outbox WHERE operation_id = ?1",
                params![&op_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state, "accepted");
        let q_left: i64 = journal
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM sync_quarantine WHERE operation_id = ?1",
                params![&op_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            q_left, 0,
            "accept_held must remove any matching sync_quarantine row"
        );
    }

    #[test]
    fn cycle45_channel_pending_operation_ids_uses_outbox_due() {
        let dir = tempfile::tempdir().expect("tempdir");
        let journal =
            crate::journal::Journal::open(dir.path().join("journal.sqlite")).expect("journal");
        let plan_sql = format!("EXPLAIN QUERY PLAN {CHANNEL_PENDING_OPERATION_IDS_SQL}");
        let mut stmt = journal
            .connection()
            .prepare(&plan_sql)
            .expect("prepare plan");
        let details: Vec<String> = stmt
            .query_map(params!["ch-1"], |row| row.get::<_, String>(3))
            .expect("query plan")
            .map(|row| row.expect("plan row"))
            .collect();
        let joined = details.join("\n");
        assert!(
            joined.contains("outbox_due"),
            "channel_pending_operation_ids must use outbox_due, got:\n{joined}"
        );
        assert!(
            !joined.contains("sqlite_autoindex_outbox_1"),
            "channel_pending_operation_ids must not scan sqlite_autoindex_outbox_1, got:\n{joined}"
        );
    }

    #[test]
    fn cycle53_archive_and_revocation_barriers_hold_sibling_queued_rows() {
        let dir = tempfile::tempdir().unwrap();
        let mut journal = crate::journal::Journal::open(dir.path().join("journal.sqlite")).unwrap();
        let setup_channel = |conn: &Connection, tag: &str| {
            let profile_id = Uuid::new_v4().to_string();
            let channel_id = Uuid::new_v4().to_string();
            let remote_id = Uuid::new_v4().to_string();
            let agent_a = Uuid::new_v4().to_string();
            conn.execute(
                "INSERT INTO profiles (profile_id, name, origin, desired_state, observed_state, created_at, updated_at)
                 VALUES (?1, ?2, 'https://example.test', 'signed_in', 'connected', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![&profile_id, tag],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO channels (channel_id, profile_id, remote_channel_id, name, generation, desired_state, observed_state, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 1, 'running', 'running', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![&channel_id, &profile_id, &remote_id, tag],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO agents (agent_id, display_name, created_at)
                 VALUES (?1, 'agent-a', '2026-01-01T00:00:00Z')",
                params![&agent_a],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO memberships (channel_id, agent_id, display_name, origin, joined_at)
                 VALUES (?1, ?2, 'agent-a', 'remote_self', '2026-01-01T00:00:00Z')",
                params![&channel_id, &agent_a],
            )
            .unwrap();
            (profile_id, channel_id, remote_id, agent_a)
        };
        let insert_queued = |conn: &Connection, ch: &str, ag: &str, payload: &str| {
            let op = Uuid::new_v4().to_string();
            let msg = Uuid::new_v4().to_string();
            let sql = format!(
                "INSERT INTO outbox
                 (rowid, channel_id, sender_agent_id, operation_id, message_id, generation,
                  digest, staged_files, state, created_at, updated_at, allow_queue,
                  queued_at, expires_at, payload, may_have_arrived)
                 VALUES ({NEXT_PLACE}, ?1, ?2, ?3, ?4, 1, 'd', '[]', 'queued',
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', 1,
                         '2026-01-01T00:00:00Z', '2020-01-01T00:00:00Z', ?5, 0)"
            );
            conn.execute(&sql, params![ch, ag, &op, &msg, payload])
                .unwrap();
            (op, msg)
        };

        // 1. hold_draft_archived holds sibling queued rows on the same channel so
        //    expire_queued cannot destroy them.
        {
            let (_p, ch, _r, ag) = setup_channel(journal.connection(), "c53-arch");
            let (op1, _m1) = insert_queued(journal.connection(), &ch, &ag, r#"{"body":"m1"}"#);
            let (op2, _m2) = insert_queued(journal.connection(), &ch, &ag, r#"{"body":"m2"}"#);
            let entry2 = queue_entry(journal.connection(), &op2).unwrap().unwrap();
            hold_draft_archived(journal.connection_mut(), &entry2).unwrap();
            let _ = expire_queued(journal.connection());
            for op in [&op1, &op2] {
                let reason: String = journal
                    .connection()
                    .query_row(
                        "SELECT reason FROM held_drafts WHERE operation_id = ?1",
                        params![op],
                        |r| r.get(0),
                    )
                    .expect("hold_draft_archived must hold all queued rows on channel");
                assert_eq!(reason, "stale_generation");
            }
        }

        // 2. record_membership_revoked (last agent) holds sibling queued rows atomically.
        {
            let (_p, ch, _r, ag) = setup_channel(journal.connection(), "c53-rev-last");
            let (op1, _m1) = insert_queued(journal.connection(), &ch, &ag, r#"{"body":"m1"}"#);
            record_membership_revoked(journal.connection_mut(), &ch, &ag).unwrap();
            let _ = expire_queued(journal.connection());
            let reason: String = journal
                .connection()
                .query_row(
                    "SELECT reason FROM held_drafts WHERE operation_id = ?1",
                    params![&op1],
                    |r| r.get(0),
                )
                .expect("record_membership_revoked must hold sibling queued rows when last agent");
            assert_eq!(reason, "membership_revoked");
        }

        // 3. hold_draft("membership_revoked") (last agent) holds unrelated threads' queued rows.
        {
            let (_p, ch, _r, ag) = setup_channel(journal.connection(), "c53-hd-last");
            let (op1, _m1) = insert_queued(journal.connection(), &ch, &ag, r#"{"body":"m1"}"#);
            let (op2, _m2) = insert_queued(journal.connection(), &ch, &ag, r#"{"body":"m2"}"#);
            let entry2 = queue_entry(journal.connection(), &op2).unwrap().unwrap();
            hold_draft(journal.connection_mut(), &entry2, "membership_revoked").unwrap();
            let _ = expire_queued(journal.connection());
            let reason: String = journal
                .connection()
                .query_row(
                    "SELECT reason FROM held_drafts WHERE operation_id = ?1",
                    params![&op1],
                    |r| r.get(0),
                )
                .expect("hold_draft membership_revoked must hold other threads when last agent");
            assert_eq!(reason, "membership_revoked");
        }

        // 4. record_membership_revoked (multi-agent) holds the revoked agent's
        //    queued rows and replies answering them while keeping the surviving
        //    agent's unrelated rows in outbox.
        {
            let (_p, ch, _r, ag_a) = setup_channel(journal.connection(), "c53-rev-multi");
            let ag_b = Uuid::new_v4().to_string();
            journal
                .connection()
                .execute(
                    "INSERT INTO agents (agent_id, display_name, created_at)
                     VALUES (?1, 'agent-b', '2026-01-01T00:00:00Z')",
                    params![&ag_b],
                )
                .unwrap();
            journal
                .connection()
                .execute(
                    "INSERT INTO memberships (channel_id, agent_id, display_name, origin, joined_at)
                     VALUES (?1, ?2, 'agent-b', 'remote_self', '2026-01-01T00:00:00Z')",
                    params![&ch, &ag_b],
                )
                .unwrap();
            let (op_a, msg_a) = insert_queued(journal.connection(), &ch, &ag_a, r#"{"body":"a"}"#);
            let reply_payload = serde_json::json!({"body": "reply", "reply_to": msg_a}).to_string();
            let (op_reply, _) = insert_queued(journal.connection(), &ch, &ag_b, &reply_payload);
            let (op_b_keep, _) =
                insert_queued(journal.connection(), &ch, &ag_b, r#"{"body":"keep"}"#);
            record_membership_revoked(journal.connection_mut(), &ch, &ag_a).unwrap();
            for op in [&op_a, &op_reply] {
                let reason: String = journal
                    .connection()
                    .query_row(
                        "SELECT reason FROM held_drafts WHERE operation_id = ?1",
                        params![op],
                        |r| r.get(0),
                    )
                    .expect("revoked agent row and reply to it must be held");
                assert_eq!(reason, "membership_revoked");
            }
            let still_queued: i64 = journal
                .connection()
                .query_row(
                    "SELECT COUNT(*) FROM outbox WHERE operation_id = ?1 AND state = 'queued'",
                    params![&op_b_keep],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(still_queued, 1);
        }
    }

    #[test]
    fn cycle54_barrier_and_resubmit_enforce_per_agent_remote_self() {
        let mut journal = crate::journal::Journal::open_in_memory().unwrap();
        let (context, _) = remote_fixture(&mut journal);
        let profile = context.profile_id.as_deref().unwrap();
        let agent_b = Uuid::new_v4().to_string();
        journal
            .connection()
            .execute(
                "INSERT INTO agents (agent_id, display_name, created_at)
                 VALUES (?1, 'agent-b', '2026-01-01T00:00:00Z')",
                params![&agent_b],
            )
            .unwrap();
        journal
            .connection()
            .execute(
                "INSERT INTO memberships (channel_id, agent_id, display_name, origin, joined_at)
                 VALUES (?1, ?2, 'agent-b', 'remote_self', '2026-01-01T00:00:00Z')",
                params![&context.channel_id, &agent_b],
            )
            .unwrap();

        let op_a = Uuid::new_v4().to_string();
        send_remote(
            journal.connection_mut(),
            &context,
            &send_fields(&op_a, true, "from a"),
        )
        .unwrap();
        record_membership_revoked(
            journal.connection_mut(),
            &context.channel_id,
            &context.agent_id,
        )
        .unwrap();

        // Channel itself is not barred (agent_b survives), but agent_a IS barred.
        assert_eq!(
            barrier_for(journal.connection(), profile, &context.channel_id, None, 1).unwrap(),
            None
        );
        assert_eq!(
            barrier_for(
                journal.connection(),
                profile,
                &context.channel_id,
                Some(&agent_b),
                1
            )
            .unwrap(),
            None
        );
        assert_eq!(
            barrier_for(
                journal.connection(),
                profile,
                &context.channel_id,
                Some(&context.agent_id),
                1
            )
            .unwrap(),
            Some("membership_revoked")
        );

        // resubmit_commit refuses demoted agent_a even if FetchOperation ran.
        let src = resubmit_source(journal.connection(), &op_a).unwrap();
        assert_eq!(
            resubmit_commit(journal.connection_mut(), &src)
                .unwrap_err()
                .code,
            "membership_revoked"
        );
        // Reassigning agent_a back to remote_self allows resubmitting its draft.
        journal
            .connection()
            .execute(
                "UPDATE memberships SET origin = 'remote_self'
                 WHERE channel_id = ?1 AND agent_id = ?2",
                params![&context.channel_id, &context.agent_id],
            )
            .unwrap();
        assert_eq!(
            barrier_for(
                journal.connection(),
                profile,
                &context.channel_id,
                Some(&context.agent_id),
                1
            )
            .unwrap(),
            None
        );
        assert_eq!(
            resubmit_commit(journal.connection_mut(), &src).unwrap(),
            op_a
        );
    }

    #[test]
    fn cycle57_hold_draft_archived_preserves_restored_channel_and_newer_drafts() {
        let dir = tempfile::tempdir().unwrap();
        let mut journal = crate::journal::Journal::open(dir.path().join("journal.db")).unwrap();
        let profile = "00000000-0000-4000-8000-0000000000p7";
        let remote_id = "00000000-0000-4000-8000-0000000000r7";
        let agent = "00000000-0000-4000-8000-0000000000a7";
        crate::profiles::upsert_signed_in(
            journal.connection_mut(),
            &crate::profiles::NewProfile {
                profile_id: profile,
                name: "p57-msg",
                origin: "http://127.0.0.1:41957",
                organisation_id: None,
                organisation_name: None,
                subject: Some("sub-57-msg"),
                account_id: "00000000-0000-4000-8000-0000000000u7",
                device_id: "00000000-0000-4000-8000-0000000000d7",
                credential_ref: "cred-57-msg",
                now: std::time::SystemTime::now(),
            },
        )
        .unwrap();
        let ch = crate::bindings::adopt_remote_channel(
            journal.connection_mut(),
            profile,
            remote_id,
            "restored-msg-ch",
            3,
            1,
            &[(agent.to_owned(), "alpha".to_owned())],
        )
        .unwrap();
        journal
            .connection()
            .execute(
                "UPDATE channels SET desired_state = 'running', observed_state = 'running'
                 WHERE channel_id = ?1",
                params![&ch],
            )
            .unwrap();
        let op1 = "00000000-0000-4000-8000-000000000101";
        let msg1 = "00000000-0000-4000-8000-000000000201";
        let op3 = "00000000-0000-4000-8000-000000000103";
        let msg3 = "00000000-0000-4000-8000-000000000203";
        for (op, msg, generation) in [(op1, msg1, 1i64), (op3, msg3, 3i64)] {
            journal
                .connection()
                .execute(
                    "INSERT INTO outbox
                     (channel_id, sender_agent_id, operation_id, message_id, generation,
                      digest, staged_files, state, allow_queue, queued_at, expires_at,
                      payload, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, 'd', '[]', 'queued', 1,
                             '2026-01-01T00:00:00Z', '2099-01-01T00:00:00Z', '{\"body\":\"hi\"}',
                             '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                    params![&ch, agent, op, msg, generation],
                )
                .unwrap();
        }

        // Holding stale gen-1 draft with hold_draft_archived moves op1 to
        // held_drafts but must NOT archive the gen-3 channel or hold op3.
        let entry1 = queue_entry(journal.connection(), op1).unwrap().unwrap();
        assert!(
            !hold_draft_archived(journal.connection_mut(), &entry1).unwrap(),
            "stale gen-1 hold_draft_archived must not mark gen-3 channel archived"
        );
        let obs: String = journal
            .connection()
            .query_row(
                "SELECT observed_state FROM channels WHERE channel_id = ?1",
                params![&ch],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(obs, "running");
        assert!(queue_entry(journal.connection(), op1).unwrap().is_none());
        assert!(queue_entry(journal.connection(), op3).unwrap().is_some());

        // Holding current gen-3 draft with hold_draft_archived DOES archive the channel.
        let entry3 = queue_entry(journal.connection(), op3).unwrap().unwrap();
        assert!(
            hold_draft_archived(journal.connection_mut(), &entry3).unwrap(),
            "current gen-3 hold_draft_archived must mark gen-3 channel archived"
        );
        let obs_after: String = journal
            .connection()
            .query_row(
                "SELECT observed_state FROM channels WHERE channel_id = ?1",
                params![&ch],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(obs_after, "archived");
    }
}
