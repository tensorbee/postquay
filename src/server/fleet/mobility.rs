//! Fenced project roles, coordinator recovery, and durable lock exclusion.

use super::{activity, allocation, bounded, db, fleet, project_access};
use crate::content_guard::Field;
use crate::names::is_valid_short_name;
use crate::server::context::AuthContext;
use crate::server::error::AuthError;
use crate::server::events::rfc3339_utc;
use crate::server::membership::{require_active_member, require_human_member};
use crate::server::sessions::{epoch_seconds, parse_rfc3339_seconds, validate_operation_id};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::time::SystemTime;
use uuid::Uuid;

const HEARTBEAT_SECONDS: i64 = 120;
const STANDBY_GRACE_SECONDS: i64 = 120;

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Workspace {
    pub harness: String,
    pub repo: String,
    pub worktree_path: String,
    pub branch: Option<String>,
    pub head_sha: Option<String>,
    pub resume_command: String,
}

impl Workspace {
    pub fn validate(&self) -> Result<(), AuthError> {
        if bounded(&self.harness, 64)
            && bounded(&self.repo, 256)
            && bounded(&self.worktree_path, 2048)
            && bounded(&self.resume_command, 1024)
            && self.branch.as_deref().is_none_or(|name| bounded(name, 256))
            && self.head_sha.as_deref().is_none_or(|sha| {
                matches!(sha.len(), 40 | 64) && sha.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
        {
            Ok(())
        } else {
            Err(AuthError::InvalidPayload)
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Fence {
    pub role: String,
    pub lease_epoch: i64,
    pub restore_epoch: String,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Operation {
    Handover {
        role: String,
        expected_epoch: i64,
        operation_id: String,
        restore_epoch: String,
        workspace: Workspace,
    },
    Check {
        fence: Fence,
        coordinator_revision: Option<i64>,
        heartbeat: Option<bool>,
        after_seq: Option<i64>,
    },
    Ack {
        fence: Fence,
        seq: i64,
        #[serde(default)]
        topic: bool,
    },
    Configure {
        role: String,
        #[serde(default)]
        deputies: Vec<String>,
        heartbeat_seconds: Option<i64>,
        standby_grace_seconds: Option<i64>,
        #[serde(default)]
        standby: bool,
    },
    PromoteDeputy {
        role: String,
        expected_revision: i64,
    },
    Promote {
        role: String,
        expected_revision: i64,
    },
    Standby {
        fence: Fence,
        expected_revision: i64,
    },
    TopicCreate {
        topic: String,
    },
    TopicSubscribe {
        fence: Fence,
        topic: String,
    },
    TopicSend {
        fence: Fence,
        post: activity::TopicPost,
    },
    TopicRead {
        fence: Fence,
        message_id: String,
    },
    Job {
        fence: Fence,
        job: activity::Job,
    },
    Checklist {
        fence: Fence,
        input: super::checklist::Action,
    },
    Brief {
        fence: Fence,
        channel_id: Option<String>,
        agent_id: Option<String>,
        focus: Option<crate::focused_briefing::Focus>,
        session_id: Option<String>,
        #[serde(default)]
        include_reviews: bool,
    },
    Handoff {
        fence: Fence,
        input: super::briefing::Handoff,
    },
    ProjectBroker {
        fence: Fence,
        agent_id: String,
        channel_id: String,
        session_id: String,
        input: crate::server::project_broker::Input,
    },
    CoordinatorConversation {
        fence: Fence,
        agent_id: String,
        channel_id: String,
        session_id: String,
        input: crate::server::coordinator_conversation::Agent,
    },
    ApprovalRequest {
        fence: Fence,
        channel_id: String,
        input: crate::server::action_approvals::Input,
    },
    SyncCheck {
        fence: Fence,
        input: crate::sync_paths::Report,
    },
    LockList,
    LockInspect {
        fence: Fence,
    },
    LockAcquire {
        fence: Fence,
        key: String,
    },
    LockRelease {
        fence: Fence,
        key: String,
        operation_id: String,
    },
    SequenceCreate {
        name: String,
        start: i64,
        prefix: Option<String>,
    },
    SequenceTake {
        fence: Fence,
        input: allocation::Take,
    },
    LockReclaim {
        key: String,
        reason: String,
        force: bool,
    },
}

pub(super) fn repository(db_conn: &Connection, project: &str, repo: &str) -> Result<(), AuthError> {
    let (exists, count): (bool, i64) = db(db_conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM project_repositories WHERE project_id = ?1 AND name = ?2),
                (SELECT count(*) FROM project_repositories WHERE project_id = ?1)",
        params![project, repo],
        |row| Ok((row.get(0)?, row.get(1)?)),
    ))?;
    if !exists && count >= super::MAX_REPOSITORIES {
        return Err(AuthError::OrgLimit);
    }
    db(db_conn.execute(
        "INSERT INTO project_repositories VALUES (?1, ?2) ON CONFLICT DO NOTHING",
        params![project, repo],
    ))?;
    Ok(())
}

pub(super) fn set_mailbox(
    connection: &Connection,
    project: &str,
    role: &str,
) -> Result<(), AuthError> {
    db(connection.execute(
        "UPDATE role_leases AS lease SET (mailbox_agent_id, visible_from_seq) = (
             SELECT m.agent_id, m.visible_from_seq FROM channel_memberships m
             JOIN channels c ON c.channel_id = m.channel_id
             JOIN projects p ON p.project_id = c.project_id AND p.name = c.name
             WHERE c.project_id = lease.project_id AND m.account_id = lease.account_id
               AND m.state = 'active'
             ORDER BY m.joined_at, m.agent_id LIMIT 1
         )
         WHERE project_id = ?1 AND role_name = ?2 AND mailbox_agent_id IS NULL
           AND EXISTS (
               SELECT 1 FROM channel_memberships m JOIN channels c ON c.channel_id = m.channel_id
               JOIN projects p ON p.project_id = c.project_id AND p.name = c.name
               WHERE c.project_id = lease.project_id AND m.account_id = lease.account_id
                 AND m.state = 'active'
           )",
        params![project, role],
    ))?;
    Ok(())
}

struct Coordinator {
    role: String,
    revision: i64,
    status: String,
    ttl: i64,
    grace: i64,
    standby: bool,
    since: Option<String>,
}

impl Coordinator {
    fn json(&self) -> Value {
        json!({
            "role": self.role, "coordinator_revision": self.revision, "status": self.status,
            "heartbeat_seconds": self.ttl, "standby_enabled": self.standby,
            "standby_grace_seconds": self.grace, "offline_since": self.since,
        })
    }
}

fn coordinator(connection: &Connection, project: &str) -> Result<Option<Coordinator>, AuthError> {
    db(connection
        .query_row(
            "SELECT role_name, revision, status, heartbeat_seconds, standby_grace_seconds,
                standby_enabled, offline_since FROM fleet_coordinators WHERE project_id = ?1",
            [project],
            |row| {
                Ok(Coordinator {
                    role: row.get(0)?,
                    revision: row.get(1)?,
                    status: row.get(2)?,
                    ttl: row.get(3)?,
                    grace: row.get(4)?,
                    standby: row.get(5)?,
                    since: row.get(6)?,
                })
            },
        )
        .optional())
}

fn expires(heartbeat: &str, now: SystemTime, ttl: i64) -> bool {
    parse_rfc3339_seconds(heartbeat)
        .is_none_or(|seen| epoch_seconds(now).saturating_sub(seen) >= ttl)
}

fn live(
    connection: &Connection,
    project: &str,
    role: &str,
    epoch: Option<i64>,
    now: SystemTime,
    ttl: i64,
) -> Result<bool, AuthError> {
    let heartbeat: Option<String> = db(connection.query_row(
        "SELECT l.last_heartbeat_utc
         FROM role_leases l
         JOIN projects p ON p.project_id = l.project_id
         JOIN org_memberships m ON m.org_id = p.org_id AND m.account_id = l.account_id
         JOIN device_org_grants g ON g.org_id = p.org_id AND g.account_id = l.account_id AND g.device_id = l.device_id
         JOIN devices d ON d.device_id = l.device_id
         WHERE l.project_id = ?1 AND l.role_name = ?2
           AND l.status = 'active' AND (?3 IS NULL OR l.lease_epoch = ?3)
           AND g.state = 'active' AND m.state = 'active' AND d.revoked_at IS NULL",
        params![project, role, epoch], |row| row.get(0),
    ).optional())?;
    Ok(heartbeat.is_some_and(|stamp| !expires(&stamp, now, ttl)))
}

pub(crate) struct CoordinatorRoute {
    pub mailbox: String,
    pub account: String,
    pub device: String,
}

pub(crate) fn routing_coordinator(
    connection: &Connection,
    project: &str,
    now: SystemTime,
) -> Result<Option<CoordinatorRoute>, AuthError> {
    let Some(current) = coordinator(connection, project)? else {
        return Ok(None);
    };
    if current.status != "active"
        || !live(connection, project, &current.role, None, now, current.ttl)?
    {
        return Ok(None);
    }
    db(connection
        .query_row(
            "SELECT mailbox_agent_id, account_id, device_id FROM role_leases
         WHERE project_id = ?1 AND role_name = ?2 AND mailbox_agent_id IS NOT NULL",
            params![project, current.role],
            |row| {
                Ok(CoordinatorRoute {
                    mailbox: row.get(0)?,
                    account: row.get(1)?,
                    device: row.get(2)?,
                })
            },
        )
        .optional())
}

fn observe(
    connection: &Connection,
    project: &str,
    now: SystemTime,
) -> Result<Option<Coordinator>, AuthError> {
    let Some(mut current) = coordinator(connection, project)? else {
        return Ok(None);
    };
    if current.status == "active"
        && !live(connection, project, &current.role, None, now, current.ttl)?
    {
        let stamp = rfc3339_utc(now);
        db(connection.execute(
            "UPDATE fleet_coordinators SET status = 'offline', offline_since = ?2, revision = revision + 1
             WHERE project_id = ?1",
            params![project, stamp],
        ))?;
        current.status = "offline".into();
        current.since = Some(stamp.clone());
        current.revision += 1;
        db(connection.execute(
            "INSERT INTO fleet_coordinator_alerts (project_id, revision, role_name, occurred_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![project, current.revision, current.role, stamp],
        ))?;
        db(connection.execute(
            "UPDATE role_leases SET status = 'offline' WHERE project_id = ?1 AND role_name = ?2",
            params![project, current.role],
        ))?;
    }
    Ok(Some(current))
}

pub(crate) fn expire_due(connection: &mut Connection, now: SystemTime) -> Result<(), AuthError> {
    let tx = db(connection.transaction_with_behavior(TransactionBehavior::Immediate))?;
    let due = {
        let mut query = db(tx.prepare(
            "SELECT c.project_id FROM fleet_coordinators c
             JOIN role_leases l ON l.project_id = c.project_id AND l.role_name = c.role_name
             JOIN projects p ON p.project_id = c.project_id
             WHERE c.status = 'active' AND (
                 l.status <> 'active'
                 OR unixepoch(l.last_heartbeat_utc) <= ?1 - c.heartbeat_seconds
                 OR NOT EXISTS(SELECT 1 FROM org_memberships m
                    WHERE m.org_id = p.org_id AND m.account_id = l.account_id AND m.state = 'active')
                 OR NOT EXISTS(SELECT 1 FROM device_org_grants g JOIN devices d ON d.device_id = g.device_id
                    WHERE g.org_id = p.org_id AND g.account_id = l.account_id AND g.device_id = l.device_id
                      AND g.state = 'active' AND d.revoked_at IS NULL))
             ORDER BY l.last_heartbeat_utc LIMIT 64",
        ))?;
        db(
            db(query.query_map([epoch_seconds(now)], |row| row.get::<_, String>(0)))?
                .collect::<Result<Vec<_>, _>>(),
        )?
    };
    for project in due {
        observe(&tx, &project, now)?;
    }
    db(tx.commit())?;
    Ok(())
}

pub(super) fn observed_fleet(
    connection: &mut Connection,
    context: &AuthContext,
    project: &str,
    now: SystemTime,
    restore: Uuid,
) -> Result<Value, AuthError> {
    let tx = db(connection.transaction_with_behavior(TransactionBehavior::Immediate))?;
    require_active_member(&tx, context)?;
    let (id, _) = project_access(&tx, context, project)?;
    let current = observe(&tx, &id, now)?;
    let mut view = fleet(&tx, context, project)?;
    activity::annotate_jobs(
        &tx,
        &id,
        &mut view,
        now,
        current
            .as_ref()
            .map_or(HEARTBEAT_SECONDS, |value| value.ttl),
    )?;
    view["coordinator"] = current
        .as_ref()
        .map(Coordinator::json)
        .unwrap_or(Value::Null);
    view["restore_epoch"] = json!(restore.to_string());
    db(tx.commit())?;
    Ok(view)
}

pub(crate) fn cockpit_snapshot(
    connection: &Connection,
    context: &AuthContext,
    project: &str,
    now: SystemTime,
) -> Result<Value, AuthError> {
    let tx = db(connection.unchecked_transaction())?;
    require_active_member(&tx, context)?;
    let (id, admin) = project_access(&tx, context, project)?;
    let can_manage = admin && context.org.kind == crate::server::context::OrgKind::Human;
    let current = coordinator(&tx, &id)?;
    let ttl = current
        .as_ref()
        .map_or(HEARTBEAT_SECONDS, |value| value.ttl);
    let mut view = fleet(&tx, context, project)?;
    activity::annotate_jobs(&tx, &id, &mut view, now, ttl)?;
    let default_channel = view["default_channel"]["channel_id"]
        .as_str()
        .ok_or(AuthError::NotFound)?;
    let membership =
        crate::server::membership::channel_membership(&tx, default_channel, &context.account_id)?
            .is_some_and(|row| row.state == "active");
    let decisions = if membership {
        crate::server::decisions::briefing(&tx, context, &id, default_channel)?
    } else {
        json!({"project":[],"channel":[]})
    };
    let approvals = if can_manage {
        crate::server::action_approvals::pending(
            &tx,
            &context.org.org_id,
            &context.account_id,
            &id,
            now,
        )?
    } else {
        Vec::new()
    };
    let mut deputy_query =
        db(tx.prepare("SELECT role_name FROM fleet_deputies WHERE project_id = ?1 ORDER BY rank"))?;
    let deputies = db(deputy_query.query_map([&id], |row| row.get::<_, String>(0)))?;
    let deputies = db(deputies.collect::<rusqlite::Result<Vec<_>>>())?;
    let mut topic_query =
        db(tx.prepare("SELECT name FROM fleet_topics WHERE project_id = ?1 ORDER BY name"))?;
    let topics = db(topic_query.query_map([&id], |row| row.get::<_, String>(0)))?;
    let topics = db(topics.collect::<rusqlite::Result<Vec<_>>>())?;
    for role in view["roles"].as_array_mut().ok_or(AuthError::Internal)? {
        role.as_object_mut()
            .ok_or(AuthError::Internal)?
            .remove("worktree_path");
    }
    view["observed_at"] = json!(rfc3339_utc(now));
    view["can_manage"] = json!(can_manage);
    view["can_send"] = json!(can_manage && membership);
    view["coordinator"] = current
        .as_ref()
        .map(Coordinator::json)
        .unwrap_or(Value::Null);
    view["deputies"] = json!(deputies);
    view["topics"] = json!(topics);
    view["decisions"] = decisions;
    view["approvals"] = json!(approvals);
    view["locks"] = list_locks(&tx, &id, now, ttl)?["locks"].take();
    Ok(view)
}

pub(crate) fn promote_deputy(
    connection: &mut Connection,
    context: &AuthContext,
    project: &str,
    role: String,
    expected_revision: i64,
    now: SystemTime,
    restore: Uuid,
) -> Result<Value, AuthError> {
    run(
        connection,
        context,
        project,
        Operation::PromoteDeputy {
            role,
            expected_revision,
        },
        now,
        restore,
    )
}

pub(crate) fn validate_fence(
    tx: &Transaction<'_>,
    context: &AuthContext,
    project: &str,
    fence: &Fence,
    restore: Uuid,
) -> Result<(), AuthError> {
    if !is_valid_short_name(&fence.role) || fence.lease_epoch < 1 {
        return Err(AuthError::InvalidPayload);
    }
    let owns: bool = db(tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM role_leases WHERE project_id = ?1 AND role_name = ?2
                       AND account_id = ?3 AND device_id = ?4 AND lease_epoch = ?5 AND status = 'active')",
        params![project, fence.role, context.account_id, context.device_id, fence.lease_epoch],
        |row| row.get(0),
    ))?;
    if Uuid::parse_str(&fence.restore_epoch).ok() != Some(restore) || !owns {
        return Err(AuthError::LeaseRevoked);
    }
    Ok(())
}

struct Lease {
    account: String,
    device: String,
    epoch: i64,
    cursor: i64,
}

fn load_lease(tx: &Transaction<'_>, project: &str, role: &str) -> Result<Lease, AuthError> {
    db(tx
        .query_row(
            "SELECT account_id, device_id, lease_epoch, acknowledged_seq
         FROM role_leases WHERE project_id = ?1 AND role_name = ?2",
            params![project, role],
            |row| {
                Ok(Lease {
                    account: row.get(0)?,
                    device: row.get(1)?,
                    epoch: row.get(2)?,
                    cursor: row.get(3)?,
                })
            },
        )
        .optional())?
    .ok_or(AuthError::NotFound)
}

struct Handover {
    role: String,
    expected: i64,
    operation_id: String,
    supplied_restore: String,
    workspace: Workspace,
}

fn handover(
    tx: &Transaction<'_>,
    context: &AuthContext,
    project: &str,
    admin: bool,
    input: Handover,
    now: SystemTime,
    restore: Uuid,
) -> Result<Value, AuthError> {
    if input.expected < 1 || !is_valid_short_name(&input.role) {
        return Err(AuthError::InvalidPayload);
    }
    if Uuid::parse_str(&input.supplied_restore).ok() != Some(restore) {
        return Err(AuthError::LeaseRevoked);
    }
    validate_operation_id(&input.operation_id)?;
    input.workspace.validate()?;
    let stamp = rfc3339_utc(now);
    let encoded = serde_json::to_vec(&(&input.workspace, input.expected, restore.to_string()))
        .map_err(|_| AuthError::Internal)?;
    let digest = format!("{:x}", Sha256::digest(encoded));
    let replay: Option<(String, String, String, i64, i64)> = db(tx
        .query_row(
            "SELECT account_id, device_id, request_digest, lease_epoch, acknowledged_seq
         FROM fleet_handovers WHERE project_id = ?1 AND role_name = ?2 AND operation_id = ?3",
            params![project, input.role, input.operation_id],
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
        .optional())?;
    if let Some((account, device, previous, epoch, cursor)) = replay {
        if account != context.account_id || device != context.device_id || previous != digest {
            return Err(AuthError::OperationConflict);
        }
        return Ok(
            json!({"role": input.role, "lease_epoch": epoch, "acknowledged_seq": cursor,
                         "restore_epoch": restore.to_string(), "replayed": true}),
        );
    }
    let prior = load_lease(tx, project, &input.role)?;
    if prior.account != context.account_id {
        require_human_member(tx, context)?;
        if !admin {
            return Err(AuthError::Forbidden);
        }
    }
    if prior.epoch != input.expected {
        return Err(AuthError::LeaseRevoked);
    }
    let epoch = prior.epoch.checked_add(1).ok_or(AuthError::Internal)?;
    repository(tx, project, &input.workspace.repo)?;
    let w = input.workspace;
    db(tx.execute(
        "UPDATE role_leases SET account_id = ?3, device_id = ?4, lease_epoch = ?5,
             machine_name = (SELECT hostname_label FROM devices WHERE device_id = ?4),
             harness = ?6, repo = ?7, worktree_path = ?8, branch = ?9, head_sha = ?10,
             resume_command = ?11, last_heartbeat_utc = ?12, status = 'active', active_job_summary = NULL,
             job_label = NULL, job_stage = NULL, job_progress = NULL, job_updated_at = NULL
         WHERE project_id = ?1 AND role_name = ?2",
        params![project, input.role, context.account_id, context.device_id, epoch,
                w.harness, w.repo, w.worktree_path, w.branch, w.head_sha, w.resume_command, stamp],
    ))?;
    set_mailbox(tx, project, &input.role)?;
    db(tx.execute(
        "INSERT INTO fleet_handovers VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            project,
            input.role,
            input.operation_id,
            context.account_id,
            context.device_id,
            prior.device,
            epoch,
            prior.cursor,
            digest,
            stamp
        ],
    ))?;
    db(tx.execute(
        "UPDATE fleet_coordinators SET revision = revision + 1, status = 'active', offline_since = NULL
         WHERE project_id = ?1 AND role_name = ?2",
        params![project, input.role],
    ))?;
    Ok(
        json!({"role": input.role, "lease_epoch": epoch, "acknowledged_seq": prior.cursor,
              "restore_epoch": restore.to_string(), "replayed": false}),
    )
}

fn candidate_message(
    tx: &Transaction<'_>,
    project: &str,
    role: &str,
    through: Option<i64>,
    after_seq: i64,
) -> Result<Option<Value>, AuthError> {
    db(tx.query_row(
        "SELECT r.seq, m.message_id, m.thread_id, m.channel_id, m.kind, m.requires_response
         FROM role_leases l JOIN projects p ON p.project_id = l.project_id
         JOIN channels c ON c.project_id = l.project_id AND c.name = p.name
         JOIN message_receipts r ON r.channel_id = c.channel_id
         JOIN messages m ON m.channel_id = r.channel_id AND m.message_id = r.message_id
         WHERE l.project_id = ?1 AND l.role_name = ?2 AND c.state = 'open'
           AND r.seq > l.acknowledged_seq AND r.seq >= l.visible_from_seq
           AND (?3 IS NULL OR r.seq = ?3) AND r.seq > ?4
           AND EXISTS (
               SELECT 1 FROM events e WHERE e.channel_id = r.channel_id AND e.seq = r.seq
                 AND ((json_extract(e.payload, '$.server_delivery') IS NULL
                       AND m.sender_agent_id <> l.mailbox_agent_id)
                      OR EXISTS (SELECT 1 FROM json_each(e.payload, '$.server_roles')
                                 WHERE value = l.role_name))
           )
           AND (m.recipient_agent_id IS NULL OR m.recipient_agent_id = l.mailbox_agent_id)
           AND NOT EXISTS(SELECT 1 FROM message_retirements retired
                          WHERE retired.channel_id = m.channel_id AND retired.message_id = m.message_id)
         ORDER BY r.seq LIMIT 1",
        params![project, role, through, after_seq],
        |row| Ok(json!({
            "seq": row.get::<_, i64>(0)?, "message_id": row.get::<_, String>(1)?,
            "thread_id": row.get::<_, String>(2)?, "channel_id": row.get::<_, String>(3)?,
            "kind": row.get::<_, String>(4)?, "requires_response": row.get::<_, bool>(5)?,
        })),
    ).optional())
}

struct Watch {
    heartbeat: bool,
    after_seq: i64,
}

fn check(
    tx: &Transaction<'_>,
    context: &AuthContext,
    project: &str,
    fence: &Fence,
    current: Option<&Coordinator>,
    now: SystemTime,
    watch: Watch,
) -> Result<Value, AuthError> {
    if watch.after_seq < 0 {
        return Err(AuthError::InvalidPayload);
    }
    set_mailbox(tx, project, &fence.role)?;
    if watch.heartbeat {
        db(tx.execute(
            "UPDATE role_leases SET last_heartbeat_utc = ?3 WHERE project_id = ?1 AND role_name = ?2",
            params![project, fence.role, rfc3339_utc(now)],
        ))?;
    }
    let alert: Option<(i64, String, i64, String)> = db(tx.query_row(
        "SELECT a.alert_id, a.role_name, a.revision, a.occurred_at FROM fleet_coordinator_alerts a
         JOIN role_leases l ON l.project_id = a.project_id
         WHERE a.project_id = ?1 AND l.role_name = ?2 AND a.alert_id > l.observed_alert
         ORDER BY a.alert_id LIMIT 1",
        params![project, fence.role],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    ).optional())?;
    let lease = load_lease(tx, project, &fence.role)?;
    if let Some((id, role, revision, timestamp)) = alert {
        // Alerts stay durable on the server. A role sees each offline transition
        // once on its outbound bridge.
        db(tx.execute(
            "UPDATE role_leases SET observed_alert = ?3 WHERE project_id = ?1 AND role_name = ?2",
            params![project, fence.role, id],
        ))?;
        return Ok(json!({"reason": "coordinator_offline", "role": role,
                         "coordinator_revision": revision, "offline_since": timestamp,
                         "acknowledged_seq": lease.cursor}));
    }
    if let Some(decision) =
        crate::server::action_approvals::next(tx, context, project, &fence.role, now)?
    {
        return Ok(
            json!({"reason": "approval_decided", "item": decision, "acknowledged_seq": lease.cursor}),
        );
    }
    if let Some(decision) = activity::approval(tx, context, project, &fence.role)? {
        return Ok(
            json!({"reason": "approval_decided", "item": decision, "acknowledged_seq": lease.cursor}),
        );
    }
    let item = match candidate_message(tx, project, &fence.role, None, watch.after_seq)? {
        Some(message) => Some(message),
        None => activity::next_topic(tx, project, &fence.role)?,
    };
    Ok(
        json!({"reason": if item.is_some() {"new_message"} else {"idle"},
              "item": item, "acknowledged_seq": lease.cursor,
              "coordinator": current.map(Coordinator::json)}),
    )
}

fn ack(tx: &Transaction<'_>, project: &str, role: &str, seq: i64) -> Result<Value, AuthError> {
    let lease = load_lease(tx, project, role)?;
    if seq < 0 {
        return Err(AuthError::InvalidPayload);
    }
    if seq <= lease.cursor {
        return Ok(json!({"acknowledged_seq": lease.cursor}));
    }
    if candidate_message(tx, project, role, Some(seq), 0)?.is_none() {
        return Err(AuthError::NotFound);
    }
    db(tx.execute(
        "UPDATE role_leases SET acknowledged_seq = ?3 WHERE project_id = ?1 AND role_name = ?2",
        params![project, role, seq],
    ))?;
    Ok(json!({"acknowledged_seq": seq}))
}

struct Configuration {
    role: String,
    deputies: Vec<String>,
    heartbeat: i64,
    grace: i64,
    standby: bool,
}

fn configure(
    tx: &Transaction<'_>,
    project: &str,
    input: Configuration,
    now: SystemTime,
) -> Result<Value, AuthError> {
    if !is_valid_short_name(&input.role)
        || input.deputies.len() > 16
        || !(1..=3600).contains(&input.heartbeat)
        || !(0..=3600).contains(&input.grace)
    {
        return Err(AuthError::InvalidPayload);
    }
    if coordinator(tx, project)?.is_some() {
        return Err(AuthError::OperationConflict);
    }
    if !live(tx, project, &input.role, None, now, input.heartbeat)? {
        return Err(AuthError::LeaseRevoked);
    }
    db(tx.execute(
        "INSERT INTO fleet_coordinators VALUES (?1, ?2, 1, 'active', ?3, ?4, ?5, NULL)",
        params![
            project,
            input.role,
            input.heartbeat,
            input.grace,
            input.standby
        ],
    ))?;
    for (rank, deputy) in input.deputies.into_iter().enumerate() {
        if deputy == input.role || !is_valid_short_name(&deputy) {
            return Err(AuthError::InvalidPayload);
        }
        load_lease(tx, project, &deputy)?;
        if db(tx.execute(
            "INSERT INTO fleet_deputies VALUES (?1, ?2, ?3) ON CONFLICT DO NOTHING",
            params![project, deputy, rank as i64],
        ))? == 0
        {
            return Err(AuthError::InvalidPayload);
        }
    }
    Ok(coordinator(tx, project)?.ok_or(AuthError::Internal)?.json())
}

fn promote(
    tx: &Transaction<'_>,
    project: &str,
    role: &str,
    expected: i64,
    current: &Coordinator,
    standby: bool,
    now: SystemTime,
) -> Result<Value, AuthError> {
    if current.revision != expected {
        return Err(AuthError::CoordinatorSuperseded);
    }
    let deputy: bool = db(tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM fleet_deputies WHERE project_id = ?1 AND role_name = ?2)",
        params![project, role],
        |row| row.get(0),
    ))?;
    if !deputy {
        return Err(AuthError::Forbidden);
    }
    if standby {
        let grace_elapsed = current
            .since
            .as_deref()
            .and_then(parse_rfc3339_seconds)
            .is_some_and(|since| epoch_seconds(now).saturating_sub(since) >= current.grace);
        let active_build: bool = db(tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM role_leases WHERE project_id = ?1 AND status = 'active'
               AND active_job_summary IS NOT NULL AND unixepoch(last_heartbeat_utc) > ?2)",
            params![project, epoch_seconds(now).saturating_sub(current.ttl)],
            |row| row.get(0),
        ))?;
        if !current.standby || current.status != "offline" || !grace_elapsed || active_build {
            return Err(AuthError::Forbidden);
        }
        let mut deputies = db(tx.prepare(
            "SELECT role_name FROM fleet_deputies WHERE project_id = ?1
             AND rank < (SELECT rank FROM fleet_deputies WHERE project_id = ?1 AND role_name = ?2)
             ORDER BY rank",
        ))?;
        let earlier =
            db(deputies.query_map(params![project, role], |row| row.get::<_, String>(0)))?;
        for candidate in earlier {
            if live(tx, project, &db(candidate)?, None, now, current.ttl)? {
                return Err(AuthError::Forbidden);
            }
        }
    }
    if !live(tx, project, role, None, now, current.ttl)? {
        return Err(AuthError::LeaseRevoked);
    }
    db(tx.execute(
        "UPDATE fleet_coordinators SET role_name = ?2, revision = revision + 1, status = 'active',
                offline_since = NULL WHERE project_id = ?1",
        params![project, role],
    ))?;
    Ok(coordinator(tx, project)?.ok_or(AuthError::Internal)?.json())
}

struct Lock {
    key: String,
    role: String,
    epoch: i64,
    since: String,
}

impl Lock {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            key: row.get(0)?,
            role: row.get(1)?,
            epoch: row.get(2)?,
            since: row.get(3)?,
        })
    }

    fn json(
        &self,
        connection: &Connection,
        project: &str,
        now: SystemTime,
        ttl: i64,
    ) -> Result<Value, AuthError> {
        let online = live(connection, project, &self.role, Some(self.epoch), now, ttl)?;
        Ok(
            json!({"key": self.key, "holder_role": self.role, "lease_epoch": self.epoch,
                  "held_since": self.since, "status": if online {"held"} else {"holder_offline"}}),
        )
    }
}

fn read_lock(tx: &Transaction<'_>, project: &str, key: &str) -> Result<Option<Lock>, AuthError> {
    db(tx
        .query_row(
            "SELECT lock_key, holder_role, holder_epoch, held_since FROM fleet_locks
         WHERE project_id = ?1 AND lock_key = ?2",
            params![project, key],
            Lock::from_row,
        )
        .optional())
}

fn lock_key(key: &str) -> Result<(), AuthError> {
    if allocation::valid_key(key, 128) {
        Ok(())
    } else {
        Err(AuthError::InvalidName)
    }
}

fn list_locks(
    tx: &Transaction<'_>,
    project: &str,
    now: SystemTime,
    ttl: i64,
) -> Result<Value, AuthError> {
    let mut statement = db(tx.prepare(
        "SELECT lock_key, holder_role, holder_epoch, held_since FROM fleet_locks
         WHERE project_id = ?1 ORDER BY lock_key",
    ))?;
    let locks = db(statement.query_map([project], Lock::from_row))?;
    let locks = locks
        .map(|row| db(row)?.json(tx, project, now, ttl))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(json!({"locks": locks}))
}

fn acquire(
    tx: &Transaction<'_>,
    project: &str,
    key: &str,
    fence: &Fence,
    now: SystemTime,
    ttl: i64,
) -> Result<Value, AuthError> {
    lock_key(key)?;
    if let Some(held) = read_lock(tx, project, key)? {
        if held.role == fence.role && held.epoch == fence.lease_epoch {
            return held.json(tx, project, now, ttl);
        }
        return Err(AuthError::FleetLockHeld {
            offline: !live(tx, project, &held.role, Some(held.epoch), now, ttl)?,
            holder_role: held.role,
            lease_epoch: held.epoch,
        });
    }
    let count: i64 = db(tx.query_row(
        "SELECT count(*) FROM fleet_locks WHERE project_id = ?1",
        [project],
        |row| row.get(0),
    ))?;
    if count >= 500 {
        return Err(AuthError::OrgLimit);
    }
    let held = Lock {
        key: key.into(),
        role: fence.role.clone(),
        epoch: fence.lease_epoch,
        since: rfc3339_utc(now),
    };
    db(tx.execute(
        "INSERT INTO fleet_locks VALUES (?1, ?2, ?3, ?4, ?5)",
        params![project, held.key, held.role, held.epoch, held.since],
    ))?;
    held.json(tx, project, now, ttl)
}

fn release_lock(
    tx: &Transaction<'_>,
    context: &AuthContext,
    project: &str,
    key: &str,
    fence: &Fence,
    operation: &str,
    now: SystemTime,
) -> Result<Value, AuthError> {
    lock_key(key)?;
    let operation = crate::server::shared_tasks::uuid(operation)?;
    let existing: Option<(String, String)> = db(tx
        .query_row(
            "SELECT lock_key, audit_id FROM fleet_lock_releases
             WHERE project_id = ?1 AND holder_role = ?2 AND operation_id = ?3",
            params![project, fence.role, operation],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional())?;
    let audit = if let Some((previous_key, audit)) = existing {
        if previous_key != key {
            return Err(AuthError::OperationConflict);
        }
        audit
    } else {
        let held = read_lock(tx, project, key)?.ok_or(AuthError::NotFound)?;
        if held.role != fence.role || held.epoch != fence.lease_epoch {
            return Err(AuthError::Forbidden);
        }
        let audit = Uuid::new_v4().to_string();
        db(tx.execute(
            "INSERT INTO fleet_lock_releases VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                project,
                fence.role,
                operation,
                audit,
                key,
                fence.lease_epoch,
                context.account_id,
                context.device_id,
                rfc3339_utc(now)
            ],
        ))?;
        db(tx.execute(
            "DELETE FROM fleet_locks WHERE project_id = ?1 AND lock_key = ?2",
            params![project, key],
        ))?;
        audit
    };
    Ok(json!({"key": key, "released": true, "audit_id": audit, "operation_id": operation}))
}

fn reclaim(
    tx: &Transaction<'_>,
    context: &AuthContext,
    project: &str,
    key: &str,
    reason: &str,
    now: SystemTime,
    ttl: i64,
) -> Result<Value, AuthError> {
    lock_key(key)?;
    let held = read_lock(tx, project, key)?.ok_or(AuthError::NotFound)?;
    if live(tx, project, &held.role, Some(held.epoch), now, ttl)? {
        return Err(AuthError::FleetLockHeld {
            holder_role: held.role,
            lease_epoch: held.epoch,
            offline: false,
        });
    }
    let audit_id = Uuid::new_v4();
    db(tx.execute(
        "INSERT INTO fleet_lock_reclaims VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            audit_id.to_string(),
            project,
            key,
            held.role,
            held.epoch,
            context.account_id,
            context.device_id,
            reason.trim(),
            rfc3339_utc(now)
        ],
    ))?;
    db(tx.execute(
        "DELETE FROM fleet_locks WHERE project_id = ?1 AND lock_key = ?2",
        params![project, key],
    ))?;
    Ok(json!({"key": key, "reclaimed": true, "audit_id": audit_id.to_string()}))
}

fn role_session(
    tx: &Transaction<'_>,
    context: &AuthContext,
    project: &str,
    role: &str,
    (agent, channel, session): (&str, &str, &str),
    now: SystemTime,
) -> Result<i64, AuthError> {
    let actor = crate::server::shared_tasks::actor(tx, context, channel, session)?;
    crate::server::shared_tasks::live(&actor, now)?;
    let belongs: bool = db(tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM role_leases l JOIN channels c ON c.project_id = l.project_id
          JOIN projects p ON p.project_id = l.project_id AND c.name = p.name
          WHERE l.project_id = ?1 AND l.role_name = ?2 AND l.mailbox_agent_id = ?3
          AND c.channel_id = ?4)",
        params![project, role, agent, channel],
        |row| row.get(0),
    ))?;
    if !belongs || actor.agent_id != agent {
        return Err(AuthError::NotFound);
    }
    Ok(actor.visible_from_seq)
}

pub(super) fn run(
    connection: &mut Connection,
    context: &AuthContext,
    project: &str,
    op: Operation,
    now: SystemTime,
    restore: Uuid,
) -> Result<Value, AuthError> {
    let focused = matches!(&op, Operation::Brief { focus: Some(_), .. });
    let tx = db(connection.transaction_with_behavior(if focused {
        TransactionBehavior::Deferred
    } else {
        TransactionBehavior::Immediate
    }))?;
    require_active_member(&tx, context)?;
    let (project_id, admin) = project_access(&tx, context, project)?;
    let id = project_id.as_str();
    let current = if focused {
        coordinator(&tx, id)?
    } else {
        observe(&tx, id, now)?
    };
    let ttl = current.as_ref().map_or(HEARTBEAT_SECONDS, |c| c.ttl);
    let require_admin = || {
        require_human_member(&tx, context)?;
        if admin {
            Ok(())
        } else {
            Err(AuthError::Forbidden)
        }
    };
    let scan = |values: &[&str]| {
        let policy = crate::server::content_policy::project_policy(&tx, &context.org.org_id, id)?;
        for value in values {
            policy.scan(Field::Body, value, None)?;
        }
        Ok::<(), AuthError>(())
    };
    let result = match op {
        Operation::Handover {
            role,
            expected_epoch,
            operation_id,
            restore_epoch,
            workspace,
        } => {
            let input = Handover {
                role,
                expected: expected_epoch,
                operation_id,
                supplied_restore: restore_epoch,
                workspace,
            };
            handover(&tx, context, id, admin, input, now, restore)?
        }
        Operation::Check {
            fence,
            coordinator_revision,
            heartbeat,
            after_seq,
        } => {
            if let Some(expected) = coordinator_revision
                && current.as_ref().is_none_or(|c| {
                    c.revision != expected || c.role != fence.role || c.status != "active"
                })
            {
                return Err(AuthError::CoordinatorSuperseded);
            }
            validate_fence(&tx, context, id, &fence, restore)?;
            check(
                &tx,
                context,
                id,
                &fence,
                current.as_ref(),
                now,
                Watch {
                    heartbeat: heartbeat.unwrap_or(true),
                    after_seq: after_seq.unwrap_or_default(),
                },
            )?
        }
        Operation::Ack { fence, seq, topic } => {
            validate_fence(&tx, context, id, &fence, restore)?;
            if topic {
                activity::ack_topic(&tx, id, &fence.role, seq)?
            } else {
                ack(&tx, id, &fence.role, seq)?
            }
        }
        Operation::TopicCreate { topic } => {
            require_admin()?;
            activity::create(&tx, id, &topic, now)?
        }
        Operation::TopicSubscribe { fence, topic } => {
            validate_fence(&tx, context, id, &fence, restore)?;
            activity::subscribe(&tx, id, &fence.role, &topic)?
        }
        Operation::TopicSend { fence, post } => {
            validate_fence(&tx, context, id, &fence, restore)?;
            if !current.as_ref().is_some_and(|coordinator| {
                coordinator.role == fence.role && coordinator.status == "active"
            }) {
                return Err(AuthError::CoordinatorRequired);
            }

            let policy =
                crate::server::content_policy::project_policy(&tx, &context.org.org_id, id)?;
            post.check_content(&policy)?;
            activity::publish(&tx, id, &fence.role, post, now)?
        }
        Operation::TopicRead { fence, message_id } => {
            validate_fence(&tx, context, id, &fence, restore)?;
            activity::read(&tx, id, &fence.role, &message_id)?
        }
        Operation::Job { fence, job } => {
            validate_fence(&tx, context, id, &fence, restore)?;
            activity::job(&tx, id, &fence.role, job, now)?
        }
        Operation::Checklist { fence, input } => {
            validate_fence(&tx, context, id, &fence, restore)?;
            super::checklist::run(&tx, context, id, &fence.role, input, now)?
        }
        Operation::Brief {
            fence,
            channel_id,
            agent_id,
            focus,
            session_id,
            include_reviews,
        } => {
            validate_fence(&tx, context, id, &fence, restore)?;
            match (channel_id.as_deref(), agent_id.as_deref()) {
                (Some(channel), Some(agent)) => {
                    let scope = super::briefing::Scope {
                        project: id,
                        role: &fence.role,
                        channel,
                        agent,
                    };
                    let mut result = if let Some(focus) = focus {
                        require_human_member(&tx, context)?;
                        let session = session_id.as_deref().ok_or(AuthError::InvalidPayload)?;
                        let actor =
                            crate::server::shared_tasks::actor(&tx, context, channel, session)?;
                        crate::server::shared_tasks::live(&actor, now)?;
                        if actor.agent_id != agent {
                            return Err(AuthError::NotFound);
                        }
                        super::briefing::focused(&tx, context, &scope, &focus, include_reviews)?
                    } else {
                        let locks = list_locks(&tx, id, now, ttl)?;
                        super::briefing::read(&tx, context, &scope, locks)?
                    };
                    result["project"] = json!(project);
                    result
                }
                (None, None) if focus.is_none() => super::checklist::briefing(&tx, id)?,
                _ => return Err(AuthError::InvalidPayload),
            }
        }
        Operation::Handoff { fence, input } => {
            validate_fence(&tx, context, id, &fence, restore)?;
            super::briefing::record(&tx, context, id, &fence.role, input, now)?
        }
        Operation::Configure {
            role,
            deputies,
            heartbeat_seconds,
            standby_grace_seconds,
            standby,
        } => {
            require_admin()?;
            configure(
                &tx,
                id,
                Configuration {
                    role,
                    deputies,
                    heartbeat: heartbeat_seconds.unwrap_or(HEARTBEAT_SECONDS),
                    grace: standby_grace_seconds.unwrap_or(STANDBY_GRACE_SECONDS),
                    standby,
                },
                now,
            )?
        }
        Operation::PromoteDeputy {
            role,
            expected_revision,
        } => {
            require_admin()?;
            let deputy: bool = db(tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM fleet_deputies WHERE project_id = ?1 AND role_name = ?2)",
                params![id, role],
                |row| row.get(0),
            ))?;
            let coordinator = current
                .as_ref()
                .filter(|coordinator| coordinator.status == "offline" && deputy)
                .ok_or(AuthError::CoordinatorSuperseded)?;
            promote(&tx, id, &role, expected_revision, coordinator, false, now)?
        }
        Operation::Promote {
            role,
            expected_revision,
        } => {
            require_admin()?;
            promote(
                &tx,
                id,
                &role,
                expected_revision,
                current.as_ref().ok_or(AuthError::NotFound)?,
                false,
                now,
            )?
        }
        Operation::Standby {
            fence,
            expected_revision,
        } => {
            validate_fence(&tx, context, id, &fence, restore)?;
            promote(
                &tx,
                id,
                &fence.role,
                expected_revision,
                current.as_ref().ok_or(AuthError::NotFound)?,
                true,
                now,
            )?
        }
        Operation::ProjectBroker {
            fence,
            agent_id,
            channel_id,
            session_id,
            input,
        } => {
            validate_fence(&tx, context, id, &fence, restore)?;
            let visible_from = role_session(
                &tx,
                context,
                id,
                &fence.role,
                (&agent_id, &channel_id, &session_id),
                now,
            )?;
            let coordinator_revision = current
                .as_ref()
                .filter(|current| current.role == fence.role && current.status == "active")
                .map(|current| current.revision);
            crate::server::project_broker::run(
                &tx,
                context,
                crate::server::project_broker::Scope {
                    project: id,
                    channel: &channel_id,
                    role: &fence.role,
                    coordinator_revision,
                    visible_from,
                },
                input,
                now,
            )?
        }
        Operation::CoordinatorConversation {
            fence,
            agent_id,
            channel_id,
            session_id,
            input,
        } => {
            validate_fence(&tx, context, id, &fence, restore)?;
            let current = current.as_ref().ok_or(AuthError::CoordinatorVacant)?;
            if fence.role != current.role || current.status != "active" {
                return Err(AuthError::NotCoordinator);
            }
            role_session(
                &tx,
                context,
                id,
                &fence.role,
                (&agent_id, &channel_id, &session_id),
                now,
            )?;
            crate::server::coordinator_conversation::agent(
                &tx,
                context,
                id,
                crate::server::coordinator_conversation::Holder {
                    role: &current.role,
                    revision: current.revision,
                },
                input,
                now,
            )?
        }
        Operation::ApprovalRequest {
            fence,
            channel_id,
            input,
        } => {
            validate_fence(&tx, context, id, &fence, restore)?;
            crate::server::action_approvals::submit(
                &tx,
                context,
                id,
                &channel_id,
                &fence,
                input,
                now,
            )?
        }
        Operation::SyncCheck { fence, input } => {
            validate_fence(&tx, context, id, &fence, restore)?;
            if !input.valid() {
                return Err(AuthError::InvalidPayload);
            }
            let policy =
                crate::server::content_policy::project_policy(&tx, &context.org.org_id, id)?;
            input.check_content(&policy)?;
            super::touched_paths::replace(&tx, id, &fence, input, now, ttl)?
        }
        Operation::LockList => list_locks(&tx, id, now, ttl)?,
        Operation::LockInspect { fence } => {
            validate_fence(&tx, context, id, &fence, restore)?;
            list_locks(&tx, id, now, ttl)?
        }
        Operation::LockAcquire { fence, key } => {
            validate_fence(&tx, context, id, &fence, restore)?;
            lock_key(&key)?;
            scan(&[&key])?;
            db(tx.execute(
                "UPDATE role_leases SET last_heartbeat_utc = ?3 WHERE project_id = ?1 AND role_name = ?2",
                params![id, fence.role, rfc3339_utc(now)],
            ))?;
            acquire(&tx, id, &key, &fence, now, ttl)?
        }
        Operation::LockRelease {
            fence,
            key,
            operation_id,
        } => {
            validate_fence(&tx, context, id, &fence, restore)?;
            if !live(&tx, id, &fence.role, Some(fence.lease_epoch), now, ttl)? {
                return Err(AuthError::LeaseRevoked);
            }
            release_lock(&tx, context, id, &key, &fence, &operation_id, now)?
        }
        Operation::SequenceCreate {
            name,
            start,
            prefix,
        } => {
            require_admin()?;
            let prefix = prefix.as_deref().unwrap_or_default();
            scan(&[&name, prefix])?;
            allocation::create(&tx, id, &name, start, prefix)?
        }
        Operation::SequenceTake { fence, input } => {
            validate_fence(&tx, context, id, &fence, restore)?;
            if !live(&tx, id, &fence.role, Some(fence.lease_epoch), now, ttl)? {
                return Err(AuthError::LeaseRevoked);
            }
            allocation::take(&tx, id, &fence, input)?
        }
        Operation::LockReclaim { key, reason, force } => {
            require_admin()?;
            if !force {
                return Err(AuthError::InvalidRequest);
            }
            if !bounded(reason.trim(), 512) {
                return Err(AuthError::InvalidPayload);
            }
            scan(&[reason.trim()])?;
            reclaim(&tx, context, id, &key, &reason, now, ttl)?
        }
    };
    db(tx.commit())?;
    Ok(result)
}
