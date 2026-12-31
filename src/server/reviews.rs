//! Tenant- and session-scoped remote revision reviews.
use crate::{
    review::{self, Actor, ResolvedRequest},
    server::{
        context::AuthContext,
        error::AuthError,
        events::rfc3339_utc,
        membership::{self, ChannelState},
        messages, sessions, shared_tasks,
        stream::StreamHub,
    },
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::SystemTime;
use uuid::Uuid;

pub const CAPABILITY: &str = "revision_reviews_v1";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub session_id: String,
    pub generation: i64,
    pub review: review::Request,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Query {
    pub session_id: String,
    pub review_id: Option<String>,
    pub pass: Option<i64>,
    pub after: Option<String>,
}

fn store(_: rusqlite::Error) -> AuthError {
    AuthError::Internal
}

fn error(error: review::Error) -> AuthError {
    match error {
        review::Error::Invalid => AuthError::InvalidPayload,
        review::Error::Unavailable => AuthError::NotFound,
        review::Error::TargetUnavailable => AuthError::ContentUnavailable,
        review::Error::StalePass => AuthError::StaleRevision,
        review::Error::Conflict => AuthError::OperationConflict,
        review::Error::Store => AuthError::Internal,
    }
}

fn visible_task(
    db: &Connection,
    channel: &str,
    task: &str,
    visible_from: i64,
) -> Result<bool, AuthError> {
    let task = shared_tasks::uuid(task)?;
    db.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM shared_task_events e
            WHERE e.channel_id = ?1 AND e.task_id = ?2 AND e.kind = 'brief'
             AND e.visibility_seq >= ?3
             AND NOT EXISTS (SELECT 1 FROM shared_task_retirements r
                             WHERE r.channel_id = e.channel_id AND r.task_id = e.task_id)
         )",
        params![channel, task, visible_from],
        |row| row.get(0),
    )
    .map_err(store)
}

pub fn request(
    db: &mut Connection,
    context: &AuthContext,
    channel_id: &str,
    input: Request,
    now: SystemTime,
    hints: Option<&StreamHub>,
) -> Result<Value, AuthError> {
    if !input.review.target.valid(true) {
        return Err(AuthError::InvalidPayload);
    }
    let session = shared_tasks::uuid(&input.session_id)?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(store)?;
    membership::require_active_member(&tx, context)?;
    membership::require_human_member(&tx, context)?;
    let channel = shared_tasks::channel(&tx, context, channel_id)?;
    let member = shared_tasks::actor(&tx, context, &channel.channel_id, &session)?;
    shared_tasks::live(&member, now)?;
    if channel.phase != "open" || channel.state != ChannelState::Open {
        return Err(AuthError::ChannelNotOpen);
    }
    if channel.generation != input.generation {
        return Err(AuthError::StaleGeneration);
    }
    let author =
        sessions::attribution_as(&tx, context, &channel.channel_id, Some(&member.agent_id))?;
    let actor = Actor {
        channel: &channel.channel_id,
        agent: &member.agent_id,
        device: &context.device_id,
        label: author.agent_name.as_deref().ok_or(AuthError::NotFound)?,
        visible_from: member.visible_from_seq,
    };
    let (reviewer, reviewer_boundary): (String, i64) = tx
        .query_row(
            "SELECT a.agent_id, m.visible_from_seq FROM channel_agents a
         JOIN channel_memberships m USING (channel_id, agent_id)
         JOIN channel_agent_names n USING (channel_id, agent_id)
         WHERE a.channel_id = ?1 AND n.name = ?2 AND n.retired_at IS NULL
           AND a.state = 'active' AND m.state = 'active'",
            params![channel.channel_id, input.review.reviewer],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(store)?
        .ok_or(AuthError::NotFound)?;
    if let Some(task) = &input.review.task_id
        && !visible_task(
            &tx,
            &channel.channel_id,
            task,
            member.visible_from_seq.max(reviewer_boundary),
        )?
    {
        return Err(AuthError::NotFound);
    }
    let resolved = ResolvedRequest {
        reviewer_id: &reviewer,
        visibility: channel.head_seq,
        now: &rfc3339_utc(now),
        origin_binding: None,
        fingerprint: None,
    };
    let mut receipt = review::request(&tx, &actor, &input.review, &resolved).map_err(error)?;
    tx.commit().map_err(store)?;
    let id = receipt["review_id"]
        .as_str()
        .ok_or(AuthError::Internal)?
        .to_owned();
    let publish = messages::PublishInput {
        channel_id: channel.channel_id.clone(),
        message_id: id.clone(),
        operation_id: id.clone(),
        generation: input.generation,
        session_id: session,
        kind: "question".to_owned(),
        recipient: Some(input.review.reviewer),
        reply_to: None,
        subject: format!("Review requested {id}"),
        body: format!("Review {id}, pass 1. Use postquay agent review show --id {id} --json."),
        requires_response: Some(true),
        attachments: vec![],
        evidence: vec![],
        lease_id: None,
        fencing: None,
    };
    let notice = messages::publish_with_hints(db, context, &publish, now, hints)?;
    if notice.message_id != id {
        return Err(AuthError::OperationConflict);
    }
    db.execute(
        "UPDATE review_passes SET thread_id = ?2 WHERE channel_id = ?1 AND review_id = ?2 AND pass = 1",
        params![channel.channel_id, id],
    ).map_err(store)?;
    receipt["thread_id"] = json!(id);
    Ok(receipt)
}

pub fn show(
    db: &Connection,
    context: &AuthContext,
    channel_id: &str,
    input: Query,
    now: SystemTime,
) -> Result<Value, AuthError> {
    let session = shared_tasks::uuid(&input.session_id)?;
    let Some(id) = input.review_id else {
        if input.pass.is_some() {
            return Err(AuthError::InvalidPayload);
        }
        return list(
            db,
            context,
            channel_id,
            &input.session_id,
            input.after.as_deref(),
            now,
        );
    };
    if input.after.is_some() {
        return Err(AuthError::InvalidPayload);
    }
    let id = Uuid::parse_str(&id).map_err(|_| AuthError::InvalidPayload)?;
    let tx = db.unchecked_transaction().map_err(store)?;
    membership::require_active_member(&tx, context)?;
    membership::require_human_member(&tx, context)?;
    let channel = shared_tasks::channel(&tx, context, channel_id)?;
    let member = shared_tasks::actor(&tx, context, &channel.channel_id, &session)?;
    shared_tasks::live(&member, now)?;
    let actor = Actor {
        channel: &channel.channel_id,
        agent: &member.agent_id,
        device: &context.device_id,
        label: "",
        visible_from: member.visible_from_seq,
    };
    let mut view = review::show(&tx, &actor, id, input.pass).map_err(error)?;
    if let Some(task) = view["task_id"].as_str()
        && !visible_task(&tx, &channel.channel_id, task, member.visible_from_seq)?
    {
        view["task_id"] = Value::Null;
        view["task_reference"] = json!("unavailable");
    }
    view["generation"] = json!(channel.generation);
    Ok(view)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mutation {
    pub session_id: String,
    pub generation: i64,
    pub mutation: review::mutations::Mutation,
    pub observed_head: Option<String>,
}

pub fn mutate(
    db: &mut Connection,
    context: &AuthContext,
    channel_id: &str,
    input: Mutation,
    now: SystemTime,
    hints: Option<&StreamHub>,
) -> Result<Value, AuthError> {
    use review::mutations::{Action, Observation};
    let session = shared_tasks::uuid(&input.session_id)?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(store)?;
    membership::require_active_member(&tx, context)?;
    membership::require_human_member(&tx, context)?;
    let channel = shared_tasks::channel(&tx, context, channel_id)?;
    let member = shared_tasks::actor(&tx, context, &channel.channel_id, &session)?;
    shared_tasks::live(&member, now)?;
    if channel.phase != "open" || channel.state != ChannelState::Open {
        return Err(AuthError::ChannelNotOpen);
    }
    if channel.generation != input.generation {
        return Err(AuthError::StaleGeneration);
    }
    let author =
        sessions::attribution_as(&tx, context, &channel.channel_id, Some(&member.agent_id))?;
    let actor = Actor {
        channel: &channel.channel_id,
        agent: &member.agent_id,
        device: &context.device_id,
        label: author.agent_name.as_deref().ok_or(AuthError::NotFound)?,
        visible_from: member.visible_from_seq,
    };
    let id = Uuid::parse_str(&input.mutation.review_id).map_err(|_| AuthError::InvalidPayload)?;
    let view = review::show(&tx, &actor, id, Some(input.mutation.pass)).map_err(error)?;
    let recipient = if matches!(input.mutation.action, Action::Rerequest { .. }) {
        if view["requester_id"].as_str() != Some(&member.agent_id) {
            return Err(AuthError::NotFound);
        }
        Some(tx.query_row(
            "SELECT n.name FROM channel_agent_names n
             JOIN channel_agents a USING (channel_id, agent_id)
             JOIN channel_memberships m USING (channel_id, agent_id)
             JOIN review_threads t ON t.channel_id = n.channel_id AND t.reviewer_id = n.agent_id
             WHERE t.channel_id = ?1 AND t.review_id = ?2 AND n.retired_at IS NULL
              AND a.state = 'active' AND m.state = 'active' AND m.visible_from_seq <= t.visibility_seq",
            params![channel.channel_id, id.to_string()],
            |row| row.get::<_, String>(0),
        ).optional().map_err(store)?.ok_or(AuthError::NotFound)?)
    } else {
        None
    };
    let observation = Observation {
        now: &rfc3339_utc(now),
        origin_binding: None,
        fingerprint: None,
        available: input
            .observed_head
            .as_ref()
            .zip(view["target"]["revision"]["head"].as_str())
            .is_some_and(|(head, target)| head.eq_ignore_ascii_case(target)),
    };
    let mut receipt =
        review::mutations::mutate(&tx, &actor, &input.mutation, &observation).map_err(error)?;
    tx.commit().map_err(store)?;
    if matches!(input.mutation.action, Action::Rerequest { .. }) {
        let parent = view["thread_id"].as_str();
        let notice = receipt["notice_id"].as_str().ok_or(AuthError::Internal)?;
        let pass = receipt["pass"].as_i64().ok_or(AuthError::Internal)?;
        let mut publish = messages::PublishInput {
            channel_id: channel.channel_id.clone(),
            message_id: notice.to_owned(),
            operation_id: notice.to_owned(),
            generation: input.generation,
            session_id: session,
            kind: "clarification".to_owned(),
            recipient: None,
            reply_to: parent.map(str::to_owned),
            subject: String::new(),
            body: format!(
                "Re-review requested for review {id}, pass {pass}. Use postquay agent review show --id {id} --pass {pass} --json."
            ),
            requires_response: Some(false),
            attachments: vec![],
            evidence: vec![],
            lease_id: None,
            fencing: None,
        };
        let thread: Option<String> = db
            .query_row(
                "SELECT COALESCE(m.thread_id, ?4, r.message_id) FROM message_receipts r
             LEFT JOIN messages m ON m.channel_id = r.channel_id AND m.message_id = r.message_id
             WHERE r.channel_id = ?1 AND r.sender_agent_id = ?2 AND r.operation_id = ?3",
                params![channel.channel_id, member.agent_id, notice, parent],
                |row| row.get(0),
            )
            .optional()
            .map_err(store)?;
        let thread = match thread {
            Some(thread) => thread,
            None => {
                let needs_question = if parent.is_some() {
                    match messages::publish_with_hints(db, context, &publish, now, hints) {
                        Ok(_) => false,
                        Err(
                            AuthError::ThreadResolved
                            | AuthError::ThreadRetired
                            | AuthError::InvalidParent,
                        ) => true,
                        Err(error) => return Err(error),
                    }
                } else {
                    true
                };
                if needs_question {
                    publish.kind = "question".to_owned();
                    publish.reply_to = None;
                    publish.subject = format!("Re-review requested {id}");
                    publish.recipient = recipient;
                    publish.requires_response = Some(true);
                    messages::publish_with_hints(db, context, &publish, now, hints)?;
                    notice.to_owned()
                } else {
                    parent.ok_or(AuthError::Internal)?.to_owned()
                }
            }
        };
        db.execute(
            "UPDATE review_passes SET thread_id = ?4 WHERE channel_id = ?1 AND review_id = ?2 AND pass = ?3",
            params![channel.channel_id, id.to_string(), pass, thread],
        ).map_err(store)?;
        receipt["thread_id"] = json!(thread);
    }
    Ok(receipt)
}

/// A browser can see a review through its own current channel membership.
pub(crate) fn web_page(
    db: &Connection,
    context: &AuthContext,
    channel: &str,
) -> Result<Vec<Value>, AuthError> {
    let mut stmt = db.prepare(
        "SELECT t.review_id, p.pass, p.target_json, p.verdict_json, p.thread_id,
            EXISTS(SELECT 1 FROM review_events e WHERE e.channel_id = t.channel_id
                AND e.review_id = t.review_id AND e.pass = p.pass AND e.event_kind = 'target_blocked')
         FROM review_threads t JOIN review_passes p USING (channel_id, review_id)
         WHERE t.channel_id = ?1 AND p.pass = t.active_pass
           AND EXISTS (
               SELECT 1 FROM channel_memberships m JOIN channel_agents a USING (channel_id, agent_id)
               WHERE m.channel_id = t.channel_id AND m.account_id = ?2 AND a.account_id = m.account_id
                AND m.state = 'active' AND a.state = 'active' AND m.visible_from_seq <= t.visibility_seq
                AND m.agent_id IN (t.requester_id, t.reviewer_id)
           )
         ORDER BY t.updated_at DESC, t.review_id LIMIT 16",
    ).map_err(store)?;
    let rows = stmt
        .query_map(params![channel, context.account_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, bool>(5)?,
            ))
        })
        .map_err(store)?;
    rows.map(|row| {
        let (id, pass, target, verdict, thread, blocked) = row.map_err(store)?;
        let target: Value = serde_json::from_str(&target).map_err(|_| AuthError::Internal)?;
        let verdict: Option<Value> = verdict
            .as_deref()
            .map(serde_json::from_str)
            .transpose()
            .map_err(|_| AuthError::Internal)?;
        Ok(json!({
            "review_id":id,"pass":pass,"thread_id":thread,
            "repository":target["revision"]["repository"],
            "base":target["revision"]["base"],"head":target["revision"]["head"],
            "status":review::queue::status(pass, verdict.as_ref(), blocked && verdict.is_none()),
        }))
    })
    .collect()
}

pub fn list(
    db: &Connection,
    context: &AuthContext,
    channel_id: &str,
    session: &str,
    after: Option<&str>,
    now: SystemTime,
) -> Result<Value, AuthError> {
    let session = shared_tasks::uuid(session)?;
    let after = after.map(shared_tasks::uuid).transpose()?;
    let tx = db.unchecked_transaction().map_err(store)?;
    membership::require_active_member(&tx, context)?;
    membership::require_human_member(&tx, context)?;
    let channel = shared_tasks::channel(&tx, context, channel_id)?;
    let member = shared_tasks::actor(&tx, context, &channel.channel_id, &session)?;
    shared_tasks::live(&member, now)?;
    let actor = Actor {
        channel: &channel.channel_id,
        agent: &member.agent_id,
        device: &context.device_id,
        label: "",
        visible_from: member.visible_from_seq,
    };
    let mut page = review::queue::page(&tx, &actor, after.as_deref()).map_err(error)?;
    page["generation"] = json!(channel.generation);
    Ok(page)
}
