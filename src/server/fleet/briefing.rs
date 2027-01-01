//! Bounded briefing for a current fleet role.

use super::{AuthContext, AuthError, db};
use crate::content_guard::Field;
use crate::focused_briefing::{self, Focus, Selection};
use crate::server::events::rfc3339_utc;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::SystemTime;

const SECTION_LIMIT: i64 = 12;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Handoff {
    note: String,
    operation_id: String,
}

pub(super) fn record(
    conn: &Connection,
    context: &AuthContext,
    project: &str,
    role: &str,
    input: Handoff,
    now: SystemTime,
) -> Result<Value, AuthError> {
    if input.note.trim().is_empty() || input.note.len() > 4096 {
        return Err(AuthError::InvalidPayload);
    }
    let operation = crate::server::shared_tasks::uuid(&input.operation_id)?;
    let policy = crate::server::content_policy::project_policy(conn, &context.org.org_id, project)?;
    policy.scan(Field::Handoff, &input.note, None)?;
    let previous: Option<(i64, String)> = db(conn
        .query_row(
            "SELECT version, note FROM fleet_handoffs WHERE project_id = ?1 AND role_name = ?2
          AND author_account_id = ?3 AND operation_id = ?4",
            params![project, role, context.account_id, operation],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional())?;
    if let Some((version, note)) = previous {
        if note != input.note {
            return Err(AuthError::OperationConflict);
        }
        return Ok(json!({"version": version, "replayed": true}));
    }
    let version: i64 = db(conn.query_row(
        "INSERT INTO fleet_handoffs(project_id, role_name, version, operation_id,
                                   author_account_id, author_device_id, note, created_at)
         SELECT ?1, ?2, COALESCE(MAX(version), 0) + 1, ?3, ?4, ?5, ?6, ?7
         FROM fleet_handoffs WHERE project_id = ?1 AND role_name = ?2
         RETURNING version",
        params![
            project,
            role,
            operation,
            context.account_id,
            context.device_id,
            input.note,
            rfc3339_utc(now)
        ],
        |row| row.get(0),
    ))?;
    Ok(json!({"version": version, "replayed": false}))
}

pub(super) struct Scope<'a> {
    pub project: &'a str,
    pub role: &'a str,
    pub channel: &'a str,
    pub agent: &'a str,
}

fn visibility(
    conn: &Connection,
    context: &AuthContext,
    scope: &Scope<'_>,
) -> Result<i64, AuthError> {
    db(conn.query_row(
        "SELECT m.visible_from_seq
         FROM channel_memberships m
         JOIN channel_agents a USING(channel_id, agent_id)
         JOIN channels c USING(channel_id)
         WHERE m.channel_id = ?1 AND m.agent_id = ?2 AND m.account_id = ?3
           AND a.account_id = m.account_id AND m.state = 'active' AND a.state = 'active'
           AND c.project_id = ?4 AND c.org_id = ?5
           AND NOT EXISTS (SELECT 1 FROM channel_lifecycle l WHERE l.channel_id = c.channel_id AND l.phase = 'purging')",
        params![scope.channel, scope.agent, context.account_id, scope.project, context.org.org_id],
        |row| row.get(0),
    ).optional())?.ok_or(AuthError::NotFound)
}

pub(super) fn read(
    conn: &Connection,
    context: &AuthContext,
    scope: &Scope<'_>,
    locks: Value,
) -> Result<Value, AuthError> {
    let floor = visibility(conn, context, scope)?;
    let role = db(conn.query_row(
        "SELECT repo, branch, head_sha, harness, active_job_summary, job_label, job_stage, job_progress,
                topic_acknowledged_seq
         FROM role_leases WHERE project_id = ?1 AND role_name = ?2",
        params![scope.project, scope.role],
        |row| Ok((json!({
            "name": scope.role,
            "repo": row.get::<_, String>(0)?,
            "branch": row.get::<_, Option<String>>(1)?,
            "head_sha": row.get::<_, Option<String>>(2)?,
            "harness": row.get::<_, String>(3)?,
            "job": {"summary": row.get::<_, Option<String>>(4)?,
                    "label": row.get::<_, Option<String>>(5)?,
                    "stage": row.get::<_, Option<String>>(6)?,
                    "progress": row.get::<_, Option<i64>>(7)?},
        }), row.get::<_, i64>(8)?)),
    ))?;
    let handoff = db(conn.query_row(
        "SELECT version, note, author_account_id, author_device_id, created_at
         FROM fleet_handoffs WHERE project_id = ?1 AND role_name = ?2 ORDER BY version DESC LIMIT 1",
        params![scope.project, scope.role],
        |row| Ok(json!({
            "version": row.get::<_, i64>(0)?, "note": row.get::<_, String>(1)?,
            "author_account_id": row.get::<_, String>(2)?, "author_device_id": row.get::<_, String>(3)?,
            "created_at": row.get::<_, String>(4)?,
        })),
    ).optional())?;
    let mut result = super::checklist::briefing(conn, scope.project)?;
    result["role"] = role.0;
    result["channel_id"] = json!(scope.channel);
    result["open_inbox"] = json!(threads(conn, scope, floor, "inbox")?);
    result["open_outbox"] = json!(threads(conn, scope, floor, "outbox")?);
    result["recent_threads"] = json!(threads(conn, scope, floor, "recent")?);
    result["blocking"] = json!(topics(conn, scope, true, role.1)?);
    result["recent_topics"] = json!(topics(conn, scope, false, 0)?);
    result["active_decisions"] =
        crate::server::decisions::briefing(conn, context, scope.project, scope.channel)?;
    result["locks"] = locks["locks"]
        .as_array()
        .map(|rows| Value::Array(rows.iter().take(SECTION_LIMIT as usize).cloned().collect()))
        .unwrap_or_else(|| json!([]));
    result["locks_has_more"] = json!(
        locks["locks"]
            .as_array()
            .is_some_and(|rows| rows.len() > SECTION_LIMIT as usize)
    );
    result["latest_handoff"] = json!(handoff);
    Ok(result)
}

fn threads(
    conn: &Connection,
    scope: &Scope<'_>,
    floor: i64,
    shape: &str,
) -> Result<Vec<Value>, AuthError> {
    let mut statement = db(conn.prepare(
        "SELECT m.thread_id, r.seq, m.subject, substr(m.body, 1, 384), m.created_at
         FROM messages m
         JOIN message_receipts r ON r.channel_id = m.channel_id AND r.message_id = m.message_id
         WHERE m.channel_id = ?1 AND m.parent_id IS NULL AND r.seq >= ?2
           AND (?4 = 'recent' OR (
                (m.requires_response = 1 OR EXISTS (
                  SELECT 1 FROM messages ask
                   WHERE ask.channel_id = m.channel_id AND ask.thread_id = m.thread_id
                     AND ask.requires_response = 1
                ))
                AND NOT EXISTS (SELECT 1 FROM messages resolved
                 WHERE resolved.channel_id = m.channel_id AND resolved.thread_id = m.thread_id AND resolved.kind = 'resolution')
                AND ((?4 = 'outbox' AND m.sender_agent_id = ?3) OR
                     (?4 = 'inbox' AND m.sender_agent_id <> ?3
                        AND (m.recipient_agent_id IS NULL OR m.recipient_agent_id = ?3)))
           ))
         ORDER BY r.seq DESC LIMIT ?5",
    ))?;
    let rows = db(statement.query_map(
        params![scope.channel, floor, scope.agent, shape, SECTION_LIMIT],
        |row| {
            Ok(json!({
                "thread_id": row.get::<_, String>(0)?, "seq": row.get::<_, i64>(1)?,
                "subject": row.get::<_, String>(2)?, "summary": row.get::<_, String>(3)?,
                "created_at": row.get::<_, String>(4)?,
            }))
        },
    ))?;
    db(rows.collect())
}

fn topics(
    conn: &Connection,
    scope: &Scope<'_>,
    blockers_only: bool,
    after: i64,
) -> Result<Vec<Value>, AuthError> {
    let mut statement = db(conn.prepare(
        "SELECT m.message_id, m.seq, m.topic, m.subject, substr(m.body, 1, 384), m.priority,
                m.git_ref_json, m.blocking
         FROM fleet_topic_deliveries d
         JOIN fleet_topic_messages m ON m.project_id = d.project_id AND m.seq = d.seq
         WHERE d.project_id = ?1 AND d.role_name = ?2 AND d.seq > ?3 AND (NOT ?4 OR m.blocking = 1)
         ORDER BY m.seq DESC LIMIT ?5",
    ))?;
    let rows = db(statement.query_map(
        params![
            scope.project,
            scope.role,
            after,
            blockers_only,
            SECTION_LIMIT
        ],
        |row| {
            let git: Option<String> = row.get(6)?;
            Ok(json!({
                "git_ref": git.and_then(|text| serde_json::from_str::<Value>(&text).ok()),
                "blocking": row.get::<_, bool>(7)?,
                "message_id": row.get::<_, String>(0)?, "seq": row.get::<_, i64>(1)?,
                "topic": row.get::<_, String>(2)?, "subject": row.get::<_, String>(3)?,
                "summary": row.get::<_, String>(4)?, "priority": row.get::<_, String>(5)?,
            }))
        },
    ))?;
    db(rows.collect())
}

pub(super) fn focused(
    conn: &Connection,
    context: &AuthContext,
    scope: &Scope<'_>,
    focus: &Focus,
    include_reviews: bool,
) -> Result<Value, AuthError> {
    if !focus.validate() {
        return Err(AuthError::InvalidPayload);
    }
    let floor = visibility(conn, context, scope)?;
    let (checkout, acknowledged): (Value, i64) = db(conn.query_row(
        "SELECT repo, branch, head_sha, topic_acknowledged_seq, worktree_path, lease_epoch
         FROM role_leases WHERE project_id = ?1 AND role_name = ?2",
        params![scope.project, scope.role],
        |row| Ok((json!({
            "repository":row.get::<_, String>(0)?, "branch":row.get::<_, Option<String>>(1)?,
            "head":row.get::<_, Option<String>>(2)?, "state":"registered",
            "worktree":row.get::<_, String>(4)?, "lease_epoch":row.get::<_, i64>(5)?,
        }), row.get(3)?)),
    ))?;
    let generation: i64 = db(conn.query_row(
        "SELECT generation FROM channels WHERE channel_id = ?1",
        [scope.channel],
        |row| row.get(0),
    ))?;
    let mut selected = Selection::new(
        focus,
        checkout.clone(),
        json!({
            "scope":"shared", "channel_id":scope.channel, "generation":generation,
        }),
    );
    let mut supplementary = Vec::new();
    if let Some(task) = &focus.task_id {
        let (brief, order, revision): (String, i64, i64) = db(conn
            .query_row(
                "SELECT e.record_json, e.event_order, COALESCE(e.brief_revision, 1)
             FROM shared_task_events e
             WHERE e.channel_id = ?1 AND e.task_id = ?2 AND e.visibility_seq >= ?3
               AND e.kind = 'brief' AND COALESCE(e.brief_applied, 1) = 1 AND e.record_json <> '{}'
               AND NOT EXISTS(SELECT 1 FROM shared_task_retirements r
                   WHERE r.channel_id = e.channel_id AND r.task_id = e.task_id)
             ORDER BY e.event_order DESC LIMIT 1",
                params![scope.channel, task, floor],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional())?
        .ok_or(AuthError::NotFound)?;
        let brief: Value = serde_json::from_str(&brief).map_err(|_| AuthError::Internal)?;
        selected.add(json!({
            "kind":"goal", "reason":"selected_task_goal", "source_id":brief["source_event_id"],
            "title":brief["title"], "text":brief["text"], "sequence":order, "task_revision":revision,
        }), "agent_memory_shared");
        let mut query = db(conn.prepare_cached(
            "SELECT event_order, record_json FROM shared_task_events
             WHERE channel_id = ?1 AND task_id = ?2 AND visibility_seq >= ?3
               AND record_json <> '{}' AND kind IN ('blocker', 'decision', 'check', 'progress')
             ORDER BY CASE kind WHEN 'blocker' THEN 0 WHEN 'decision' THEN 1 WHEN 'check' THEN 2 ELSE 3 END,
                      event_order DESC LIMIT ?4",
        ))?;
        let rows = db(query.query_map(
            params![
                scope.channel,
                task,
                floor,
                focused_briefing::LIMIT as i64 + 1
            ],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
        ))?;
        let mut priority = Vec::new();
        for row in rows {
            let (sequence, record) = db(row)?;
            let event: Value = serde_json::from_str(&record).map_err(|_| AuthError::Internal)?;
            let mapped = json!({
                "sequence":sequence, "event_id":event["source_event_id"], "kind":event["kind"],
                "text":event["text"], "base_commit":event["commit"], "checkout_dirty":event["dirty"],
            });
            if event["kind"] == "progress" {
                supplementary.push(mapped);
            } else {
                priority.push(mapped);
            }
        }
        if priority.len() + supplementary.len() > focused_briefing::LIMIT {
            selected.overflow("agent_memory_shared");
        }
        selected.add_task_events(priority, "agent_memory_shared");
    }

    let blockers = topics(conn, scope, true, acknowledged)?;
    if blockers.len() == SECTION_LIMIT as usize {
        selected.overflow("agent_brief");
    }
    for blocker in blockers {
        selected.add(json!({
            "kind":"blocker", "reason":"addressed_blocking_update", "source_id":blocker["message_id"],
            "text":blocker["summary"], "sequence":blocker["seq"], "evidence":"reported",
        }), "agent_brief");
    }

    let decisions =
        crate::server::decisions::briefing(conn, context, scope.project, scope.channel)?;
    for area in ["project", "channel"] {
        for decision in decisions[area].as_array().into_iter().flatten() {
            selected.add(json!({
                "kind":"decision", "reason":"active_pinned_decision", "source_id":decision["decision_id"],
                "text":decision["decision"], "scope":area, "source":decision["source"],
            }), "agent_decisions");
        }
    }
    if decisions["has_more"] == true {
        selected.overflow("agent_decisions");
    }

    let actor = crate::review::Actor {
        channel: scope.channel,
        agent: scope.agent,
        visible_from: floor,
        device: &context.device_id,
        label: "",
    };
    let (reviews, more) = if include_reviews {
        focused_briefing::authorised_reviews(conn, &actor, focus, true)
            .map_err(crate::server::reviews::error)?
    } else if focus.review_id.is_some() {
        return Err(AuthError::NotFound);
    } else {
        (Vec::new(), false)
    };
    selected.add_reviews(reviews, "agent_review");
    if more {
        selected.overflow("agent_review");
    }
    selected.add_task_events(supplementary, "agent_memory_shared");
    let mut result = selected.finish();
    focused_briefing::observe(&mut result["focused_briefing"], checkout, None, None);
    focused_briefing::update_revision_match(&mut result);
    Ok(result)
}
