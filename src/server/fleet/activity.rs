//! Project topic delivery and role job telemetry.

use super::{bounded, db};
use crate::names::is_valid_short_name;
use crate::server::context::AuthContext;
use crate::server::error::AuthError;
use crate::server::events::rfc3339_utc;
use crate::server::sessions::epoch_seconds;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::time::SystemTime;
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum JobAction {
    Start,
    Progress,
    Finish,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Job {
    label: String,
    stage: Option<String>,
    percent: Option<i64>,
    action: JobAction,
}

pub(super) fn job(
    conn: &Connection,
    project: &str,
    role: &str,
    update: Job,
    now: SystemTime,
) -> Result<Value, AuthError> {
    if !bounded(&update.label, 160)
        || update
            .stage
            .as_deref()
            .is_some_and(|stage| !bounded(stage, 120))
        || update
            .percent
            .is_some_and(|percent| !(0..=100).contains(&percent))
    {
        return Err(AuthError::InvalidPayload);
    }
    let existing: (Option<String>, Option<String>, Option<i64>) = db(conn.query_row(
        "SELECT job_label, job_stage, job_progress FROM role_leases WHERE project_id = ?1 AND role_name = ?2",
        params![project, role], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ))?;
    match update.action {
        JobAction::Start
            if existing
                .0
                .as_deref()
                .is_some_and(|label| label != update.label) =>
        {
            return Err(AuthError::OperationConflict);
        }
        JobAction::Progress | JobAction::Finish if existing.0.as_deref() != Some(&update.label) => {
            return Err(AuthError::NotFound);
        }
        _ => {}
    }
    let stamp = rfc3339_utc(now);
    if matches!(update.action, JobAction::Finish) {
        db(conn.execute(
            "UPDATE role_leases SET job_label = NULL, job_stage = NULL, job_progress = NULL,
                    active_job_summary = NULL, job_updated_at = ?3, last_heartbeat_utc = ?3
             WHERE project_id = ?1 AND role_name = ?2",
            params![project, role, stamp],
        ))?;
        return Ok(json!({"status": "finished", "label": update.label, "updated_at": stamp}));
    }
    let stage = update.stage.or(existing.1);
    let progress = update.percent.or(existing.2);
    let summary = stage.as_ref().map_or_else(
        || update.label.clone(),
        |stage| format!("{} · {stage}", update.label),
    );
    db(conn.execute(
        "UPDATE role_leases SET job_label = ?3, job_stage = ?4, job_progress = ?5,
                active_job_summary = ?6, job_updated_at = ?7, last_heartbeat_utc = ?7
         WHERE project_id = ?1 AND role_name = ?2",
        params![project, role, update.label, stage, progress, summary, stamp],
    ))?;
    Ok(
        json!({"status": "building", "label": update.label, "stage": stage, "percent": progress, "updated_at": stamp}),
    )
}

pub(super) fn annotate_jobs(
    conn: &Connection,
    project: &str,
    view: &mut Value,
    now: SystemTime,
    ttl: i64,
) -> Result<(), AuthError> {
    let mut query = db(conn.prepare(
        "SELECT role_name, job_label, job_stage, job_progress, job_updated_at,
                status <> 'active' OR unixepoch(last_heartbeat_utc) <= ?2 - ?3
         FROM role_leases WHERE project_id = ?1 ORDER BY role_name",
    ))?;
    let jobs = db(
        query.query_map(params![project, epoch_seconds(now), ttl], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<i64>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, bool>(5)?,
            ))
        }),
    )?;
    let roles = view["roles"].as_array_mut().ok_or(AuthError::Internal)?;
    for (row, role) in jobs.zip(roles) {
        let (name, label, stage, percent, updated, stale) = db(row)?;
        if role["role"] != name {
            return Err(AuthError::Internal);
        }
        if let Some(label) = label {
            role["status"] = json!(if stale { "stalled" } else { "building" });
            role["job"] =
                json!({"label": label, "stage": stage, "percent": percent, "updated_at": updated});
        } else if stale {
            role["status"] = json!("offline");
        }
    }
    Ok(())
}

fn name(topic: &str) -> Result<&str, AuthError> {
    let topic = topic.strip_prefix('#').unwrap_or(topic);
    is_valid_short_name(topic)
        .then_some(topic)
        .ok_or(AuthError::InvalidName)
}

fn exists(conn: &Connection, project: &str, topic: &str) -> Result<(), AuthError> {
    let found: bool = db(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM fleet_topics WHERE project_id = ?1 AND name = ?2)",
        params![project, topic],
        |row| row.get(0),
    ))?;
    found.then_some(()).ok_or(AuthError::NotFound)
}

pub(super) fn create(
    conn: &Connection,
    project: &str,
    topic: &str,
    now: SystemTime,
) -> Result<Value, AuthError> {
    let topic = name(topic)?;
    let count: i64 = db(conn.query_row(
        "SELECT count(*) FROM fleet_topics WHERE project_id = ?1",
        [project],
        |row| row.get(0),
    ))?;
    if count >= 100 {
        exists(conn, project, topic).map_err(|error| match error {
            AuthError::NotFound => AuthError::OrgLimit,
            other => other,
        })?;
    }
    db(conn.execute(
        "INSERT INTO fleet_topics VALUES (?1, ?2, ?3) ON CONFLICT DO NOTHING",
        params![project, topic, rfc3339_utc(now)],
    ))?;
    Ok(json!({"topic": topic}))
}

pub(super) fn subscribe(
    conn: &Connection,
    project: &str,
    role: &str,
    topic: &str,
) -> Result<Value, AuthError> {
    let topic = name(topic)?;
    exists(conn, project, topic)?;
    db(conn.execute(
        "INSERT INTO fleet_topic_subscriptions VALUES (?1, ?2, ?3) ON CONFLICT DO NOTHING",
        params![project, topic, role],
    ))?;
    Ok(json!({"topic": topic, "role": role, "subscribed": true}))
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GitRef {
    repo: String,
    branch: Option<String>,
    commit_sha: Option<String>,
    pr_url: Option<String>,
    ci_status: Option<String>,
}

impl GitRef {
    fn valid(&self) -> bool {
        bounded(&self.repo, 256)
            && self
                .branch
                .as_deref()
                .is_none_or(|branch| bounded(branch, 256))
            && self.commit_sha.as_deref().is_none_or(|sha| {
                matches!(sha.len(), 40 | 64) && sha.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
            && self
                .pr_url
                .as_deref()
                .is_none_or(|url| url.starts_with("https://") && bounded(url, 1024))
            && self
                .ci_status
                .as_deref()
                .is_none_or(|status| bounded(status, 64))
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TopicPost {
    topic: String,
    operation_id: String,
    kind: Option<String>,
    #[serde(default)]
    subject: String,
    body: String,
    #[serde(default)]
    blocking: bool,
    priority: Option<String>,
    #[serde(default, alias = "@mentions")]
    mentions: Vec<String>,
    git_ref: Option<GitRef>,
}

impl TopicPost {
    pub(super) fn check_content(
        &self,
        policy: &crate::content_guard::Policy,
    ) -> Result<(), AuthError> {
        use crate::content_guard::Field;
        policy.scan(Field::Subject, &self.subject, None)?;
        policy.scan(Field::Body, &self.body, None)?;
        if let Some(reference) = &self.git_ref {
            let value = serde_json::to_value(reference).map_err(|_| AuthError::Internal)?;
            policy.git_ref(&value)?;
        }
        Ok(())
    }
}

pub(super) fn publish(
    conn: &Connection,
    project: &str,
    role: &str,
    mut post: TopicPost,
    now: SystemTime,
) -> Result<Value, AuthError> {
    post.topic = name(&post.topic)?.to_owned();
    exists(conn, project, &post.topic)?;
    if !crate::server::is_uuid(&post.operation_id)
        || post.subject.len() > 512
        || post.body.is_empty()
        || post.body.len() > 65_536
        || post.mentions.len() > 32
        || post
            .git_ref
            .as_ref()
            .is_some_and(|reference| !reference.valid())
    {
        return Err(AuthError::InvalidPayload);
    }
    if let Some(reference) = &post.git_ref {
        let found: bool = db(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM project_repositories WHERE project_id = ?1 AND name = ?2)",
            params![project, reference.repo],
            |row| row.get(0),
        ))?;
        if !found {
            return Err(AuthError::NotFound);
        }
    }
    post.mentions = post
        .mentions
        .into_iter()
        .map(|role| role.strip_prefix('@').unwrap_or(&role).to_owned())
        .collect();
    post.mentions.sort_unstable();
    post.mentions.dedup();
    for mention in &post.mentions {
        let found: bool = is_valid_short_name(mention)
            && db(conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM project_roles WHERE project_id = ?1 AND name = ?2)",
                params![project, mention],
                |row| row.get(0),
            ))?;
        if !found {
            return Err(AuthError::InvalidRecipient);
        }
    }
    let priority = post.priority.get_or_insert_with(|| "normal".into());
    if !matches!(priority.as_str(), "low" | "normal" | "high" | "urgent") {
        return Err(AuthError::InvalidPayload);
    }
    let kind = post.kind.get_or_insert_with(|| "status".into());
    if !matches!(kind.as_str(), "status" | "question") {
        return Err(AuthError::InvalidKind);
    }
    let digest = format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&post).map_err(|_| AuthError::Internal)?)
    );
    let previous: Option<(String, i64, String)> = db(conn
        .query_row(
            "SELECT message_id, seq, payload_digest FROM fleet_topic_messages
         WHERE project_id = ?1 AND sender_role = ?2 AND operation_id = ?3",
            params![project, role, post.operation_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional())?;
    if let Some((id, seq, saved)) = previous {
        if saved != digest {
            return Err(AuthError::OperationConflict);
        }
        return Ok(json!({"message_id": id, "seq": seq, "stream": "topic", "replayed": true}));
    }
    let id = Uuid::new_v4().to_string();
    let mentions = json!(post.mentions).to_string();
    let git_ref = post
        .git_ref
        .as_ref()
        .map(|metadata| json!(metadata).to_string());
    let stamp = rfc3339_utc(now);
    let seq: i64 = db(conn.query_row(
        "INSERT INTO fleet_topic_messages
            (project_id, topic, message_id, sender_role, operation_id, kind, subject, body, payload_digest,
             mentions_json, git_ref_json, blocking, priority, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
         RETURNING seq",
        params![project, post.topic, id, role, post.operation_id, post.kind, post.subject, post.body, digest,
                mentions, git_ref, post.blocking, post.priority, stamp],
        |row| row.get(0),
    ))?;
    db(conn.execute(
        "INSERT INTO fleet_topic_deliveries
            SELECT ?1, audience.role_name, ?3 FROM (
                SELECT role_name FROM fleet_topic_subscriptions WHERE project_id = ?1 AND topic = ?2
                UNION SELECT value FROM json_each(?4)
            ) AS audience WHERE audience.role_name <> ?5",
        params![project, post.topic, seq, mentions, role],
    ))?;
    Ok(json!({"message_id": id, "seq": seq, "stream": "topic", "replayed": false}))
}

pub(super) fn next_topic(
    conn: &Connection,
    project: &str,
    role: &str,
) -> Result<Option<Value>, AuthError> {
    db(conn.query_row(
        "SELECT m.seq, m.message_id, m.topic, m.sender_role, m.blocking, m.priority,
                m.mentions_json, m.git_ref_json, m.kind
         FROM role_leases l JOIN fleet_topic_deliveries d ON d.project_id = l.project_id AND d.role_name = l.role_name
         JOIN fleet_topic_messages m ON m.project_id = d.project_id AND m.seq = d.seq
         WHERE l.project_id = ?1 AND l.role_name = ?2 AND d.seq > l.topic_acknowledged_seq
         ORDER BY d.seq LIMIT 1",
        params![project, role], |row| {
            let mentions: String = row.get(6)?;
            let git: Option<String> = row.get(7)?;
            Ok(json!({"seq": row.get::<_, i64>(0)?, "message_id": row.get::<_, String>(1)?,
                "topic": row.get::<_, String>(2)?, "sender_role": row.get::<_, String>(3)?,
                "blocking": row.get::<_, bool>(4)?, "priority": row.get::<_, String>(5)?,
                "mentions": serde_json::from_str::<Value>(&mentions).unwrap_or(Value::Null),
                "git_ref": git.and_then(|value| serde_json::from_str::<Value>(&value).ok()),
                "kind": row.get::<_, String>(8)?, "stream": "topic"}))
        },
    ).optional())
}

pub(super) fn ack_topic(
    conn: &Connection,
    project: &str,
    role: &str,
    seq: i64,
) -> Result<Value, AuthError> {
    if seq < 0 {
        return Err(AuthError::InvalidPayload);
    }
    let cursor: i64 = db(conn.query_row(
        "SELECT topic_acknowledged_seq FROM role_leases WHERE project_id = ?1 AND role_name = ?2",
        params![project, role],
        |row| row.get(0),
    ))?;
    if seq <= cursor {
        return Ok(json!({"stream": "topic", "acknowledged_seq": cursor}));
    }
    let count = db(conn.execute(
        "UPDATE role_leases SET topic_acknowledged_seq = ?3
         WHERE project_id = ?1 AND role_name = ?2
           AND EXISTS(SELECT 1 FROM fleet_topic_deliveries WHERE project_id = ?1 AND role_name = ?2 AND seq = ?3)",
        params![project, role, seq],
    ))?;
    if count == 0 {
        return Err(AuthError::NotFound);
    }
    Ok(json!({"stream": "topic", "acknowledged_seq": seq}))
}

pub(super) fn approval(
    conn: &Connection,
    context: &AuthContext,
    project: &str,
    role: &str,
) -> Result<Option<Value>, AuthError> {
    let decision: Option<(String, String, String)> = db(conn.query_row(
        "SELECT a.approval_id, a.channel_id, a.approved_at FROM approvals a
         JOIN channels c ON c.channel_id = a.channel_id AND c.org_id = a.org_id
         JOIN role_leases l ON l.project_id = c.project_id AND l.role_name = ?3
         JOIN channel_memberships m ON m.channel_id = a.channel_id AND m.account_id = a.account_id
             AND m.state = 'active'
         WHERE c.project_id = ?1 AND a.account_id = ?2 AND a.approved_at IS NOT NULL
           AND NOT EXISTS(SELECT 1 FROM fleet_approval_observations o
                          WHERE o.project_id = ?1 AND o.role_name = ?3 AND o.approval_id = a.approval_id)
         ORDER BY a.approved_at, a.approval_id LIMIT 1",
        params![project, context.account_id, role],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ).optional())?;
    if let Some((id, channel, timestamp)) = decision {
        db(conn.execute(
            "INSERT INTO fleet_approval_observations VALUES (?1, ?2, ?3)",
            params![project, role, id],
        ))?;
        Ok(Some(
            json!({"approval_id": id, "channel_id": channel, "decided_at": timestamp,
                       "decision": "approved"}),
        ))
    } else {
        Ok(None)
    }
}

pub(super) fn read(
    conn: &Connection,
    project: &str,
    role: &str,
    message_id: &str,
) -> Result<Value, AuthError> {
    db(conn
        .query_row(
            "SELECT m.subject, m.body, m.topic, m.seq, m.sender_role, m.created_at
         FROM fleet_topic_messages m
         WHERE m.project_id = ?1 AND m.message_id = ?3
           AND (m.sender_role = ?2 OR EXISTS(SELECT 1 FROM fleet_topic_deliveries d
                  WHERE d.project_id = m.project_id AND d.seq = m.seq AND d.role_name = ?2))",
            params![project, role, message_id],
            |row| {
                Ok(json!({
                    "message_id": message_id, "subject": row.get::<_, String>(0)?,
                    "body": row.get::<_, String>(1)?, "topic": row.get::<_, String>(2)?,
                    "seq": row.get::<_, i64>(3)?, "sender_role": row.get::<_, String>(4)?,
                    "created_at": row.get::<_, String>(5)?,
                }))
            },
        )
        .optional())?
    .ok_or(AuthError::NotFound)
}
