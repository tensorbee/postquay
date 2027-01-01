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

pub const CAPABILITY: &str = "revision_reviews_v2";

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

pub(super) fn error(error: review::Error) -> AuthError {
    match error {
        review::Error::Invalid => AuthError::InvalidPayload,
        review::Error::Unavailable => AuthError::NotFound,
        review::Error::TargetUnavailable => AuthError::ContentUnavailable,
        review::Error::StalePass => AuthError::StaleRevision,
        review::Error::Conflict => AuthError::OperationConflict,
        review::Error::PassFull => AuthError::ReviewPassFull,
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
    if let Some(receipt) = review::replay_request(&tx, &actor, &input.review).map_err(error)?
        && receipt["thread_id"].is_string()
    {
        return Ok(receipt);
    }
    let (reviewer, reviewer_boundary): (String, i64) = tx
        .query_row(
            "SELECT a.agent_id, m.visible_from_seq FROM channel_agents a
         JOIN channel_memberships m USING (channel_id, agent_id)
         JOIN channel_agent_names n USING (channel_id, agent_id)
         JOIN org_memberships o ON o.account_id = a.account_id AND o.org_id = ?3
         WHERE a.channel_id = ?1 AND n.name = ?2 AND n.retired_at IS NULL
           AND a.state = 'active' AND m.state = 'active'
           AND o.state = 'active' AND o.kind = 'human'",
            params![
                channel.channel_id,
                input.review.reviewer,
                context.org.org_id
            ],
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
        visibility: channel.head_seq.checked_add(1).ok_or(AuthError::Internal)?,
        now: &rfc3339_utc(now),
        origin_binding: None,
        fingerprint: None,
    };
    let mut receipt = review::request(&tx, &actor, &input.review, &resolved).map_err(error)?;
    let id = receipt["review_id"]
        .as_str()
        .ok_or(AuthError::Internal)?
        .to_owned();
    if let Some(broker_id) = super::project_broker::enqueue_notice(
        &tx,
        context,
        super::project_broker::Notice {
            channel: &channel.channel_id,
            original_agent: &member.agent_id,
            reviewer: Some(&reviewer),
            id: &id,
            body: "Review requested. Forward the review reference to its assigned reviewer.",
            source: json!({
                "kind":"review","review_id":id,"pass":1,"original_agent_id":member.agent_id,
                "assigned_reviewer_id":reviewer,"assigned_reviewer":input.review.reviewer,
                "target_revision":input.review.target.head,
            }),
            visibility: channel.head_seq,
        },
        now,
    )? {
        review::record_notice(&tx, &actor, &mut receipt, &broker_id).map_err(error)?;
        tx.commit().map_err(store)?;
        return Ok(receipt);
    }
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
    let notice = messages::publish_in_transaction(&tx, context, &publish, now)?;
    if notice.message_id != id {
        return Err(AuthError::OperationConflict);
    }
    review::record_notice(&tx, &actor, &mut receipt, &id).map_err(error)?;
    tx.commit().map_err(store)?;
    messages::hint_after_commit(context, &channel.channel_id, &notice, hints);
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
    if let Some(receipt) =
        review::mutations::replay_mutation(&tx, &actor, &input.mutation).map_err(error)?
        && (!matches!(input.mutation.action, Action::Rerequest { .. })
            || receipt["thread_id"].is_string())
    {
        return Ok(receipt);
    }
    let view = review::pass_header(&tx, &actor, id, Some(input.mutation.pass)).map_err(error)?;
    let recipient = if matches!(input.mutation.action, Action::Rerequest { .. }) {
        if view["requester_id"].as_str() != Some(&member.agent_id) {
            return Err(AuthError::NotFound);
        }
        Some(tx.query_row(
            "SELECT n.name FROM channel_agent_names n
             JOIN channel_agents a USING (channel_id, agent_id)
             JOIN channel_memberships m USING (channel_id, agent_id)
             JOIN review_threads t ON t.channel_id = n.channel_id AND t.reviewer_id = n.agent_id
             JOIN org_memberships o ON o.account_id = a.account_id AND o.org_id = ?3
             WHERE t.channel_id = ?1 AND t.review_id = ?2 AND n.retired_at IS NULL
              AND a.state = 'active' AND m.state = 'active' AND m.visible_from_seq <= t.visibility_seq
              AND o.state = 'active' AND o.kind = 'human'",
            params![channel.channel_id, id.to_string(), context.org.org_id],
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
    let policy = crate::server::content_policy::channel_policy(
        &tx,
        &context.org.org_id,
        &channel.channel_id,
    )?;
    input.mutation.action.validate_content(&policy)?;
    let mut receipt =
        review::mutations::mutate(&tx, &actor, &input.mutation, &observation).map_err(error)?;
    let mut notice_result = None;
    if let Action::Rerequest { target, .. } = &input.mutation.action {
        let mut parent = view["thread_id"].as_str();
        if let Some(thread) = parent
            && crate::server::work::holder(&tx, &channel.channel_id, thread)?
                != Some(view["reviewer_id"].as_str().map(str::to_owned))
        {
            parent = None;
        }
        let notice = receipt["notice_id"].as_str().ok_or(AuthError::Internal)?;
        let pass = receipt["pass"].as_i64().ok_or(AuthError::Internal)?;
        if let Some(broker_id) = super::project_broker::enqueue_notice(
            &tx,
            context,
            super::project_broker::Notice {
                channel: &channel.channel_id,
                original_agent: &member.agent_id,
                reviewer: view["reviewer_id"].as_str(),
                id: notice,
                body: "Re-review requested. Forward the review reference to its assigned reviewer.",
                source: json!({
                    "kind":"review","review_id":id.to_string(),"pass":pass,"original_agent_id":member.agent_id,
                    "assigned_reviewer_id":view["reviewer_id"],"assigned_reviewer":recipient,
                    "target_revision":target.head,
                }),
                visibility: channel.head_seq,
            },
            now,
        )? {
            review::record_notice(&tx, &actor, &mut receipt, &broker_id).map_err(error)?;
            tx.commit().map_err(store)?;
            return Ok(receipt);
        }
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
        let thread: Option<String> = tx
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
                    match messages::publish_in_transaction(&tx, context, &publish, now) {
                        Ok(published) => {
                            notice_result = Some(published);
                            false
                        }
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
                    notice_result = Some(messages::publish_in_transaction(
                        &tx, context, &publish, now,
                    )?);
                    notice.to_owned()
                } else {
                    parent.ok_or(AuthError::Internal)?.to_owned()
                }
            }
        };
        review::record_notice(&tx, &actor, &mut receipt, &thread).map_err(error)?;
    }
    tx.commit().map_err(store)?;
    if let Some(notice) = notice_result {
        messages::hint_after_commit(context, &channel.channel_id, &notice, hints);
    }
    Ok(receipt)
}

/// A browser can see a review through its own current channel membership.
pub(crate) fn web_page(
    db: &Connection,
    context: &AuthContext,
    channel: &str,
    after: Option<&str>,
) -> Result<Value, AuthError> {
    let cursor = after
        .map(|value| {
            let (time, id) = value.split_once('~').ok_or(AuthError::InvalidPayload)?;
            if time.len() > 40 || crate::release::parse_rfc3339(time).is_none() {
                return Err(AuthError::InvalidPayload);
            }
            Ok((time, shared_tasks::uuid(id)?))
        })
        .transpose()?;
    let tx = db.unchecked_transaction().map_err(store)?;
    membership::require_active_member(&tx, context)?;
    let mut members = tx
        .prepare(
            "SELECT m.agent_id, m.visible_from_seq
         FROM channel_memberships m JOIN channel_agents a USING (channel_id, agent_id)
         WHERE m.channel_id = ?1 AND m.account_id = ?2 AND a.account_id = m.account_id
           AND m.state = 'active' AND a.state = 'active'",
        )
        .map_err(store)?;
    let members = members
        .query_map(params![channel, context.account_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })
        .map_err(store)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(store)?;
    let (time, id) = cursor
        .as_ref()
        .map_or(("9999-12-31T23:59:59Z", ""), |(time, id)| {
            (*time, id.as_str())
        });
    let mut candidates = Vec::new();
    for role in ["requester_id", "reviewer_id"] {
        // Take a page from each authorised role using its queue-order index.
        // The first 17 unique rows of the union can occur only in these pages.
        let sql = format!(
            "SELECT updated_at, review_id FROM review_threads
             WHERE channel_id = ?1 AND {role} = ?2 AND visibility_seq >= ?3
               AND updated_at <= ?4 AND (updated_at < ?4 OR review_id > ?5)
             ORDER BY updated_at DESC, review_id LIMIT 17",
        );
        let mut query = tx.prepare_cached(&sql).map_err(store)?;
        for (agent, visible_from) in &members {
            let keys = query
                .query_map(params![channel, agent, visible_from, time, id], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(store)?;
            for key in keys {
                candidates.push(key.map_err(store)?);
            }
        }
    }
    candidates
        .sort_unstable_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(&right.1)));
    candidates.dedup();
    let next_after = (candidates.len() > 16).then(|| {
        let (time, id) = &candidates[15];
        format!("{time}~{id}")
    });
    let mut selected = tx
        .prepare(
            "SELECT p.pass, p.target_json, p.verdict_json, p.thread_id,
            (SELECT json_extract(e.event_json, '$.reason') FROM review_events e
              WHERE e.channel_id = p.channel_id AND e.review_id = p.review_id
                AND e.pass = p.pass AND e.event_kind = 'target_blocked'
              ORDER BY e.event_order DESC LIMIT 1)
         FROM review_threads t JOIN review_passes p USING (channel_id, review_id)
         WHERE t.channel_id = ?1 AND t.review_id = ?2 AND p.pass = t.active_pass",
        )
        .map_err(store)?;
    let mut reviews = Vec::new();
    for (_, id) in candidates.into_iter().take(16) {
        let (pass, target, verdict, thread, blocked_reason) = selected
            .query_row(params![channel, id], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ))
            })
            .map_err(store)?;
        let target: Value = serde_json::from_str(&target).map_err(|_| AuthError::Internal)?;
        let verdict: Option<Value> = verdict
            .as_deref()
            .map(serde_json::from_str)
            .transpose()
            .map_err(|_| AuthError::Internal)?;
        reviews.push(json!({
            "review_id":id,"pass":pass,"thread_id":thread,
            "repository":target["revision"]["repository"],
            "base":target["revision"]["base"],"head":target["revision"]["head"],
            "status":review::queue::status(pass, verdict.as_ref(), blocked_reason.is_some() && verdict.is_none()),
            "blocked_reason":blocked_reason.filter(|_| verdict.is_none()),
        }));
    }
    Ok(json!({"reviews": reviews, "next_after": next_after}))
}

/// Inspect one pass with the same participant and history rules as the queue.
pub(crate) fn web_show(
    db: &Connection,
    context: &AuthContext,
    channel: &str,
    id: &str,
    pass: Option<i64>,
) -> Result<Value, AuthError> {
    let id = Uuid::parse_str(id).map_err(|_| AuthError::InvalidPayload)?;
    let tx = db.unchecked_transaction().map_err(store)?;
    membership::require_active_member(&tx, context)?;
    membership::require_human_member(&tx, context)?;
    let channel = shared_tasks::channel(&tx, context, channel)?;
    let (agent, visible_from): (String, i64) = tx
        .query_row(
            "SELECT m.agent_id, m.visible_from_seq
             FROM review_threads t
             JOIN channel_memberships m ON m.channel_id = t.channel_id
                  AND m.agent_id IN (t.requester_id, t.reviewer_id)
             JOIN channel_agents a ON a.channel_id = m.channel_id AND a.agent_id = m.agent_id
             WHERE t.channel_id = ?1 AND t.review_id = ?2
               AND m.account_id = ?3 AND a.account_id = m.account_id
               AND m.state = 'active' AND a.state = 'active'
               AND t.visibility_seq >= m.visible_from_seq
             ORDER BY m.visible_from_seq, m.agent_id LIMIT 1",
            params![channel.channel_id, id.to_string(), context.account_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(store)?
        .ok_or(AuthError::NotFound)?;
    let actor = Actor {
        channel: &channel.channel_id,
        agent: &agent,
        device: &context.device_id,
        label: "",
        visible_from,
    };
    let mut view = review::show(&tx, &actor, id, pass).map_err(error)?;
    if let Some(task) = view["task_id"].as_str()
        && !visible_task(&tx, &channel.channel_id, task, visible_from)?
    {
        view["task_id"] = Value::Null;
        view["task_reference"] = json!("unavailable");
    }
    Ok(view)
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
