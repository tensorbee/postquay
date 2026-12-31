//! Revision-linked review records shared by the local and server writers.
use crate::review_target::Target;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub mod mutations;
pub mod queue;

pub(crate) const PASS_WINDOW_INDEXES: &[&str] = &[
    "review_findings_by_pass",
    "review_findings_outstanding",
    "review_events_by_assessment",
    "review_threads_requester_seek",
    "review_threads_reviewer_seek",
];

/// Both journals use the same review projection. Recovery checks its shape
/// before either writer advertises readiness.
pub(crate) const SCHEMA_COLUMNS: &[(&str, &[&str])] = &[
    (
        "review_threads",
        &[
            "channel_id",
            "review_id",
            "requester_id",
            "reviewer_id",
            "active_pass",
            "visibility_seq",
            "task_id",
            "created_at",
            "updated_at",
        ],
    ),
    (
        "review_passes",
        &[
            "channel_id",
            "review_id",
            "pass",
            "target_json",
            "verdict_json",
            "request_operation_id",
            "thread_id",
            "created_at",
        ],
    ),
    (
        "review_findings",
        &[
            "channel_id",
            "review_id",
            "finding_id",
            "opened_pass",
            "actor_json",
            "details_json",
            "state",
        ],
    ),
    (
        "review_events",
        &[
            "event_order",
            "channel_id",
            "review_id",
            "pass",
            "operation_id",
            "actor_json",
            "event_kind",
            "event_json",
            "recorded_at",
        ],
    ),
    (
        "review_receipts",
        &[
            "channel_id",
            "review_id",
            "operation_id",
            "actor_id",
            "device_id",
            "request_digest",
            "receipt_json",
        ],
    ),
];

#[derive(Debug)]
pub enum Error {
    Invalid,
    Unavailable,
    Conflict,
    TargetUnavailable,
    StalePass,
    PassFull,
    Store,
}
impl From<rusqlite::Error> for Error {
    fn from(_: rusqlite::Error) -> Self {
        Self::Store
    }
}

pub struct Actor<'a> {
    pub channel: &'a str,
    pub agent: &'a str,
    pub device: &'a str,
    pub label: &'a str,
    pub visible_from: i64,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub operation_id: String,
    pub reviewer: String,
    pub task_id: Option<String>,
    pub target: Target,
}

pub struct ResolvedRequest<'a> {
    pub reviewer_id: &'a str,
    pub visibility: i64,
    pub now: &'a str,
    pub origin_binding: Option<&'a str>,
    pub fingerprint: Option<&'a str>,
}

fn encode(value: impl Serialize) -> Result<String, Error> {
    serde_json::to_string(&value).map_err(|_| Error::Store)
}

fn decode(value: &str) -> Result<Value, Error> {
    serde_json::from_str(value).map_err(|_| Error::Store)
}

fn digest(value: impl Serialize) -> Result<String, Error> {
    Ok(format!("{:x}", Sha256::digest(encode(value)?)))
}

fn replay(
    db: &Connection,
    actor: &Actor<'_>,
    operation: &str,
    digest: &str,
) -> Result<Option<Value>, Error> {
    let stored: Option<(String, String, String, String)> = db
        .query_row(
            "SELECT r.actor_id, r.device_id, r.request_digest, r.receipt_json
             FROM review_receipts r JOIN review_threads t USING (channel_id, review_id)
             WHERE r.channel_id = ?1 AND r.operation_id = ?2 AND t.visibility_seq >= ?3",
            params![actor.channel, operation, actor.visible_from],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    match stored {
        Some((author, device, original, receipt))
            if author == actor.agent && device == actor.device && original == digest =>
        {
            let mut receipt = decode(&receipt)?;
            receipt["replayed"] = json!(true);
            Ok(Some(receipt))
        }
        Some(_) => Err(Error::Conflict),
        None => Ok(None),
    }
}

pub fn replay_request(
    db: &Connection,
    actor: &Actor<'_>,
    input: &Request,
) -> Result<Option<Value>, Error> {
    let operation = Uuid::parse_str(&input.operation_id).map_err(|_| Error::Invalid)?;
    replay(db, actor, &operation.to_string(), &digest(input)?)
}

pub fn record_notice(
    db: &Connection,
    actor: &Actor<'_>,
    receipt: &mut Value,
    thread: &str,
) -> Result<(), Error> {
    let id = receipt["review_id"].as_str().ok_or(Error::Store)?;
    let pass = receipt["pass"].as_i64().ok_or(Error::Store)?;
    let operation = receipt["operation_id"]
        .as_str()
        .ok_or(Error::Store)?
        .to_owned();
    let updated = db.execute(
        "UPDATE review_passes SET thread_id = ?4
         WHERE channel_id = ?1 AND review_id = ?2 AND pass = ?3",
        params![actor.channel, id, pass, thread],
    )?;
    if updated != 1 {
        return Err(Error::Store);
    }
    receipt["thread_id"] = json!(thread);
    let mut stored = receipt.clone();
    stored["replayed"] = json!(false);
    let updated = db.execute(
        "UPDATE review_receipts SET receipt_json = ?3 WHERE channel_id = ?1 AND operation_id = ?2",
        params![actor.channel, operation, encode(stored)?],
    )?;
    if updated != 1 {
        return Err(Error::Store);
    }
    Ok(())
}

pub fn request(
    db: &Connection,
    actor: &Actor<'_>,
    input: &Request,
    resolved: &ResolvedRequest<'_>,
) -> Result<Value, Error> {
    let operation = Uuid::parse_str(&input.operation_id)
        .map_err(|_| Error::Invalid)?
        .to_string();
    let digest = digest(input)?;
    if let Some(receipt) = replay(db, actor, &operation, &digest)? {
        return Ok(receipt);
    }
    if !input.target.valid(resolved.origin_binding.is_none())
        || resolved.reviewer_id == actor.agent
        || input.target.working_tree.is_some() != resolved.fingerprint.is_some()
    {
        return Err(Error::Invalid);
    }
    let review = Uuid::new_v4().to_string();
    let task = input
        .task_id
        .as_deref()
        .map(Uuid::parse_str)
        .transpose()
        .map_err(|_| Error::Invalid)?
        .map(|id| id.to_string());
    db.execute(
        "INSERT INTO review_threads
           (channel_id, review_id, requester_id, reviewer_id, active_pass, visibility_seq,
            task_id, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6, ?7, ?7)",
        params![
            actor.channel,
            review,
            actor.agent,
            resolved.reviewer_id,
            resolved.visibility,
            task,
            resolved.now
        ],
    )?;
    let target = json!({
        "revision": input.target,
        "origin_binding": resolved.origin_binding.filter(|_| input.target.working_tree.is_some()),
        "fingerprint": resolved.fingerprint,
    });
    db.execute(
        "INSERT INTO review_passes
           (channel_id, review_id, pass, target_json, request_operation_id, created_at)
         VALUES (?1, ?2, 1, ?3, ?4, ?5)",
        params![
            actor.channel,
            review,
            encode(target)?,
            operation,
            resolved.now
        ],
    )?;
    let receipt = json!({"review_id":review,"pass":1,"pass_id":operation,"operation_id":operation,"replayed":false});
    let author = json!({"agent_id":actor.agent,"name":actor.label,"device_id":actor.device});
    db.execute(
        "INSERT INTO review_events
           (channel_id, review_id, pass, operation_id, actor_json, event_kind, event_json, recorded_at)
         VALUES (?1, ?2, 1, ?3, ?4, 'request', '{}', ?5)",
        params![actor.channel, review, operation, encode(author)?, resolved.now],
    )?;
    db.execute(
        "INSERT INTO review_receipts
           (channel_id, review_id, operation_id, actor_id, device_id, request_digest, receipt_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            actor.channel,
            review,
            operation,
            actor.agent,
            actor.device,
            digest,
            encode(&receipt)?
        ],
    )?;
    Ok(receipt)
}

pub(crate) fn pass_header(
    db: &Connection,
    actor: &Actor<'_>,
    id: Uuid,
    pass: Option<i64>,
) -> Result<Value, Error> {
    let id = id.to_string();
    let (requester, reviewer, active, task): (String, String, i64, Option<String>) = db
        .query_row(
            "SELECT requester_id, reviewer_id, active_pass, task_id
             FROM review_threads WHERE channel_id = ?1 AND review_id = ?2
              AND (requester_id = ?3 OR reviewer_id = ?3) AND visibility_seq >= ?4",
            params![actor.channel, id, actor.agent, actor.visible_from],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?
        .ok_or(Error::Unavailable)?;
    let pass = pass.unwrap_or(active);
    let (target, verdict, thread, pass_id): (String, Option<String>, Option<String>, String) = db
        .query_row(
            "SELECT target_json, verdict_json, thread_id, request_operation_id FROM review_passes
             WHERE channel_id = ?1 AND review_id = ?2 AND pass = ?3",
            params![actor.channel, id, pass],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?
        .ok_or(Error::Unavailable)?;
    let target = decode(&target)?;
    let verdict = verdict.as_deref().map(decode).transpose()?;
    Ok(json!({
        "review_id":id,"requester_id":requester,"reviewer_id":reviewer,"pass":pass,
        "pass_id":pass_id,"active_pass":active,"target":target,"verdict":verdict,"thread_id":thread,"task_id":task,
    }))
}

pub fn show(
    db: &Connection,
    actor: &Actor<'_>,
    id: Uuid,
    pass: Option<i64>,
) -> Result<Value, Error> {
    let mut view = pass_header(db, actor, id, pass)?;
    let pass = view["pass"].as_i64().ok_or(Error::Store)?;
    let active = view["active_pass"].as_i64().ok_or(Error::Store)?;
    let id = id.to_string();
    view["findings"] = json!(mutations::findings(db, actor, &id, pass, active)?);
    let blocked_reason: Option<String> = db
        .query_row(
            "SELECT json_extract(event_json, '$.reason') FROM review_events WHERE channel_id = ?1 AND review_id = ?2
             AND pass = ?3 AND event_kind = 'target_blocked' ORDER BY event_order DESC LIMIT 1",
            params![actor.channel, id, pass],
            |row| row.get(0),
        )
        .optional()?;
    let verdict = (!view["verdict"].is_null()).then_some(&view["verdict"]);
    view["status"] = json!(queue::status(
        pass,
        verdict,
        blocked_reason.is_some() && verdict.is_none()
    ));
    view["blocked_reason"] = json!(blocked_reason);
    Ok(view)
}
