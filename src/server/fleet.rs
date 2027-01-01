//! Organisation-scoped fleets and device-owned role leases.

mod activity;
mod allocation;
mod briefing;
mod checklist;
mod mobility;
mod touched_paths;
pub(crate) use mobility::{
    Fence, cockpit_snapshot, expire_due, promote_deputy, routing_coordinator, validate_fence,
};

use crate::names::is_valid_short_name;
use crate::server::AppState;
use crate::server::context::AuthContext;
use crate::server::error::AuthError;
use crate::server::events::rfc3339_utc;
use crate::server::http::writer_error_response;
use crate::server::membership::{self, ChannelVisibility, CreateChannelInput, HistoryPolicy};
use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Extension, State};
use axum::response::{IntoResponse, Response};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::SystemTime;
use uuid::Uuid;

const MAX_ROLES: i64 = 100;
const MAX_REPOSITORIES: i64 = 200;

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Request {
    Create {
        project: String,
        agent: String,
    },
    View {
        project: String,
    },
    Attach {
        project: String,
        agent: String,
    },
    Grant {
        project: String,
        member_account: String,
    },
    Mobility {
        project: String,
        operation: mobility::Operation,
    },
    Audit {
        input: super::fleet_audit::Request,
    },
    Register {
        project: String,
        role: String,
        harness: String,
        repo: String,
        worktree_path: String,
        branch: Option<String>,
        head_sha: Option<String>,
        resume_command: String,
    },
}

impl Request {
    fn project(&self) -> Option<&str> {
        match self {
            Self::Create { project, .. }
            | Self::View { project }
            | Self::Attach { project, .. }
            | Self::Grant { project, .. }
            | Self::Mobility { project, .. }
            | Self::Register { project, .. } => Some(project),
            Self::Audit { .. } => None,
        }
    }
}

fn db<T>(result: rusqlite::Result<T>) -> Result<T, AuthError> {
    result.map_err(|_| AuthError::Internal)
}

pub(crate) fn require_project_channel_access(
    connection: &Connection,
    channel_id: &str,
    account_id: &str,
) -> Result<(), AuthError> {
    let accessible: bool = db(connection.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM channels c JOIN projects p ON p.project_id = c.project_id
            WHERE c.channel_id = ?1 AND (p.kind = 'implicit' OR EXISTS(
                SELECT 1 FROM project_memberships m
                WHERE m.project_id = p.project_id AND m.account_id = ?2
            ))
        )",
        params![channel_id, account_id],
        |row| row.get(0),
    ))?;
    accessible.then_some(()).ok_or(AuthError::NotFound)
}

pub(crate) fn project_access(
    connection: &Connection,
    context: &AuthContext,
    project: &str,
) -> Result<(String, bool), AuthError> {
    db(connection
        .query_row(
            "SELECT p.project_id, m.can_admin
         FROM projects p JOIN project_memberships m ON m.project_id = p.project_id
         JOIN org_memberships o ON o.org_id = p.org_id AND o.account_id = m.account_id
         WHERE p.org_id = ?1 AND p.kind = 'fleet' AND p.name = ?2
           AND m.account_id = ?3 AND o.state = 'active'",
            params![context.org.org_id, project, context.account_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional())?
    .ok_or(AuthError::NotFound)
}

fn fleet(
    connection: &Connection,
    context: &AuthContext,
    project: &str,
) -> Result<Value, AuthError> {
    let (project_id, _) = project_access(connection, context, project)?;
    let channel = db(connection
        .query_row(
            "SELECT c.channel_id, c.name, (
            SELECT n.name FROM channel_memberships m
            JOIN channel_agent_names n ON n.agent_id = m.agent_id AND n.channel_id = m.channel_id
            WHERE m.channel_id = c.channel_id AND m.account_id = ?3
              AND m.state = 'active' AND n.retired_at IS NULL
            ORDER BY m.joined_at, n.name LIMIT 1
         )
         FROM channels c WHERE c.project_id = ?1 AND c.name = ?2",
            params![project_id, project, context.account_id],
            |row| {
                Ok(json!({
                    "channel_id": row.get::<_, String>(0)?,
                    "name": row.get::<_, String>(1)?,
                    "agent": row.get::<_, Option<String>>(2)?,
                }))
            },
        )
        .optional())?;
    let mut statement = db(connection.prepare(
        "SELECT role_name, lease_epoch, status, machine_name, harness, repo, worktree_path,
                branch, head_sha, resume_command, last_heartbeat_utc, active_job_summary
         FROM role_leases WHERE project_id = ?1 ORDER BY role_name",
    ))?;
    let roles = db(statement.query_map([&project_id], |row| {
        Ok(json!({
            "role": row.get::<_, String>(0)?,
            "lease_epoch": row.get::<_, i64>(1)?,
            "status": row.get::<_, String>(2)?,
            "machine_name": row.get::<_, String>(3)?,
            "harness": row.get::<_, String>(4)?,
            "repo": row.get::<_, String>(5)?,
            "worktree_path": row.get::<_, String>(6)?,
            "branch": row.get::<_, Option<String>>(7)?,
            "head_sha": row.get::<_, Option<String>>(8)?,
            "resume_command": row.get::<_, String>(9)?,
            "last_heartbeat_utc": row.get::<_, String>(10)?,
            "active_job_summary": row.get::<_, Option<String>>(11)?,
        }))
    }))?;
    Ok(json!({
        "project": project,
        "project_id": project_id,
        "default_channel": channel,
        "roles": db(roles.collect::<Result<Vec<_>, _>>())?,
        "stale": false,
    }))
}

fn bounded(text: &str, bytes: usize) -> bool {
    !text.is_empty() && text.len() <= bytes && !text.chars().any(char::is_control)
}

fn mutate(
    connection: &mut Connection,
    context: &AuthContext,
    request: Request,
    now: SystemTime,
) -> Result<Value, AuthError> {
    let transaction = db(connection.transaction_with_behavior(TransactionBehavior::Immediate))?;
    membership::require_active_member(&transaction, context)?;
    let project = request
        .project()
        .ok_or(AuthError::InvalidRequest)?
        .to_owned();
    let stamp = rfc3339_utc(now);
    match request {
        Request::Create { agent, .. } => {
            membership::require_human_member(&transaction, context)?;
            if !membership::is_org_admin(&transaction, context)? {
                return Err(AuthError::Forbidden);
            }
            let id = Uuid::new_v4().to_string();
            let created = db(transaction.execute(
                "INSERT INTO projects (project_id, org_id, name, kind, created_at)
                 VALUES (?1, ?2, ?3, 'fleet', ?4)
                 ON CONFLICT (org_id, name) WHERE kind = 'fleet' DO NOTHING",
                params![id, context.org.org_id, project, stamp],
            ))?;
            if created == 0 {
                return Err(AuthError::ProjectExists);
            }
            db(transaction.execute(
                "INSERT INTO project_memberships VALUES (?1, ?2, 1)",
                params![id, context.account_id],
            ))?;
            membership::insert_project_channel(
                &transaction,
                context,
                &CreateChannelInput {
                    name: project.clone(),
                    display_name: None,
                    visibility: ChannelVisibility::TeamOpen,
                    history_policy: HistoryPolicy::FromJoin,
                    agent_name: agent,
                    operation_id: None,
                    join_existing: false,
                },
                Some(&id),
                now,
            )?;
        }
        Request::Grant { member_account, .. } => {
            membership::require_human_member(&transaction, context)?;
            let (id, admin) = project_access(&transaction, context, &project)?;
            if !admin {
                return Err(AuthError::Forbidden);
            }
            let eligible: bool = db(transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM org_memberships
                 WHERE org_id = ?1 AND account_id = ?2 AND state = 'active')",
                params![context.org.org_id, member_account],
                |row| row.get(0),
            ))?;
            if !eligible {
                return Err(AuthError::NotFound);
            }
            db(transaction.execute(
                "INSERT INTO project_memberships VALUES (?1, ?2, 0) ON CONFLICT DO NOTHING",
                params![id, member_account],
            ))?;
        }
        Request::Register {
            role,
            harness,
            repo,
            worktree_path,
            branch,
            head_sha,
            resume_command,
            ..
        } => {
            let (id, _) = project_access(&transaction, context, &project)?;
            if !is_valid_short_name(&role) {
                return Err(AuthError::InvalidName);
            }
            mobility::Workspace {
                harness: harness.clone(),
                repo: repo.clone(),
                worktree_path: worktree_path.clone(),
                branch: branch.clone(),
                head_sha: head_sha.clone(),
                resume_command: resume_command.clone(),
            }
            .validate()?;
            let (role_exists, count): (bool, i64) = db(transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM project_roles WHERE project_id = ?1 AND name = ?2),
                        (SELECT count(*) FROM project_roles WHERE project_id = ?1)",
                params![id, role],
                |row| Ok((row.get(0)?, row.get(1)?)),
            ))?;
            if !role_exists && count >= MAX_ROLES {
                return Err(AuthError::OrgLimit);
            }
            mobility::repository(&transaction, &id, &repo)?;
            let hostname: String = db(transaction.query_row(
                "SELECT hostname_label FROM devices WHERE device_id = ?1",
                [&context.device_id],
                |row| row.get(0),
            ))?;
            db(transaction.execute(
                "INSERT INTO project_roles VALUES (?1, ?2) ON CONFLICT DO NOTHING",
                params![id, role],
            ))?;
            let count = db(transaction.execute(
                "INSERT INTO role_leases
                 (project_id, role_name, account_id, device_id, lease_epoch, status,
                  machine_name, harness, repo, worktree_path, branch, head_sha,
                  resume_command, last_heartbeat_utc)
                 VALUES (?1, ?2, ?3, ?4, 1, 'active', ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                 ON CONFLICT (project_id, role_name) DO UPDATE SET
                    machine_name = excluded.machine_name, harness = excluded.harness,
                    repo = excluded.repo, worktree_path = excluded.worktree_path,
                    branch = excluded.branch, head_sha = excluded.head_sha,
                    resume_command = excluded.resume_command, last_heartbeat_utc = excluded.last_heartbeat_utc
                 WHERE role_leases.device_id = excluded.device_id
                   AND role_leases.account_id = excluded.account_id",
                params![id, role, context.account_id, context.device_id, hostname,
                        harness, repo, worktree_path, branch, head_sha, resume_command, stamp],
            ))?;
            if count == 0 {
                return Err(AuthError::RoleHeld);
            }
            mobility::set_mailbox(&transaction, &id, &role)?;
        }
        Request::View { .. }
        | Request::Attach { .. }
        | Request::Mobility { .. }
        | Request::Audit { .. } => {
            unreachable!("separate route operation")
        }
    }
    let view = fleet(&transaction, context, &project)?;
    db(transaction.commit())?;
    Ok(view)
}

fn attach(
    connection: &mut Connection,
    context: &AuthContext,
    project: &str,
    agent: String,
    now: SystemTime,
) -> Result<Value, AuthError> {
    if !is_valid_short_name(&agent) {
        return Err(AuthError::InvalidName);
    }
    let fleet = fleet(connection, context, project)?;
    let channel = &fleet["default_channel"];
    let channel_id = channel["channel_id"].as_str().ok_or(AuthError::NotFound)?;
    let agent = channel["agent"].as_str().unwrap_or(&agent);
    let result = membership::join_channel(
        connection,
        context,
        channel_id,
        &membership::JoinChannelInput {
            agent_name: agent.to_owned(),
        },
        now,
    )?;
    Ok(crate::server::routes::channels::membership_json(&result))
}

pub(crate) async fn command(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    payload: Result<Json<Request>, JsonRejection>,
) -> Response {
    let Ok(Json(request)) = payload else {
        return AuthError::InvalidPayload.into_response();
    };
    if request
        .project()
        .is_some_and(|name| !is_valid_short_name(name))
    {
        return AuthError::InvalidName.into_response();
    }
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let stream = state.stream();
    let restore = state.restore_epoch;
    let result = match request {
        Request::Audit { input } => {
            runtime
                .read(move |connection| super::fleet_audit::read(connection, &context, input))
                .await
        }
        Request::View { project } => match runtime
            .writer
            .run(move |db, now| mobility::observed_fleet(db, &context, &project, now, restore))
            .await
        {
            Ok(result) => result,
            Err(error) => return writer_error_response(error),
        },
        Request::Mobility { project, operation } => match runtime
            .writer
            .run(move |db, now| mobility::run(db, &context, &project, operation, now, restore))
            .await
        {
            Ok(result) => result,
            Err(error) => return writer_error_response(error),
        },
        Request::Attach { project, agent } => match runtime
            .writer
            .run(move |db, now| {
                let result = attach(db, &context, &project, agent, now)?;
                if result["replayed"] == false
                    && let Some(id) = result["channel_id"].as_str()
                {
                    stream.publish_members_changed(db, &context.org.org_id, id);
                }
                Ok(result)
            })
            .await
        {
            Ok(result) => result,
            Err(error) => return writer_error_response(error),
        },
        write => match runtime
            .writer
            .run(move |db, now| mutate(db, &context, write, now))
            .await
        {
            Ok(result) => result,
            Err(error) => return writer_error_response(error),
        },
    };
    match result {
        Ok(mut value) => {
            value["restore_epoch"] = json!(restore.to_string());
            Json(value).into_response()
        }
        Err(error) => error.into_response(),
    }
}
