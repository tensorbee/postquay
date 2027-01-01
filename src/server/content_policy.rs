//! Tenant policy storage and validation at the server's content boundary.

use crate::content_guard::{Policy, Rules, ScopedRules, Violation};
use crate::server::AppState;
use crate::server::context::AuthContext;
use crate::server::error::AuthError;
use crate::server::events::rfc3339_utc;
use crate::server::http::writer_error_response;
use crate::server::membership;
use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Extension, State};
use axum::response::{IntoResponse, Response};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::Deserialize;
use serde_json::json;

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Request {
    Get {
        channel_id: String,
    },
    Set {
        project: Option<String>,
        policy: Rules,
    },
}

fn db<T>(result: rusqlite::Result<T>) -> Result<T, AuthError> {
    result.map_err(|_| AuthError::Internal)
}

fn read_scope(connection: &Connection, sql: &str, id: &str) -> Result<Rules, AuthError> {
    let recorded: Option<String> =
        db(connection.query_row(sql, [id], |row| row.get(0)).optional())?;
    match recorded {
        Some(text) => serde_json::from_str(&text).map_err(|_| AuthError::InvalidContentPolicy),
        None => Ok(Rules::default()),
    }
}

fn for_project(
    connection: &Connection,
    org: &str,
    project: Option<&str>,
) -> Result<ScopedRules, AuthError> {
    Ok(ScopedRules {
        organisation: read_scope(
            connection,
            "SELECT rules_json FROM organisation_content_policies WHERE org_id = ?1",
            org,
        )?,
        project: project
            .map(|project| {
                read_scope(
                    connection,
                    "SELECT rules_json FROM project_content_policies WHERE project_id = ?1",
                    project,
                )
            })
            .transpose()?
            .unwrap_or_default(),
    })
}

fn for_channel(
    connection: &Connection,
    org: &str,
    channel_id: &str,
) -> Result<ScopedRules, AuthError> {
    let project: Option<String> = db(connection
        .query_row(
            "SELECT project_id FROM channels WHERE org_id = ?1 AND channel_id = ?2",
            params![org, channel_id],
            |row| row.get(0),
        )
        .optional())?
    .ok_or(AuthError::NotFound)?;
    for_project(connection, org, project.as_deref())
}

pub(crate) fn channel_policy(
    connection: &Connection,
    org: &str,
    channel_id: &str,
) -> Result<Policy, AuthError> {
    for_channel(connection, org, channel_id)?
        .compile()
        .map_err(|_| AuthError::InvalidContentPolicy)
}

pub(crate) fn project_policy(
    connection: &Connection,
    org: &str,
    project: &str,
) -> Result<Policy, AuthError> {
    for_project(connection, org, Some(project))?
        .compile()
        .map_err(|_| AuthError::InvalidContentPolicy)
}

impl From<Violation> for AuthError {
    fn from(violation: Violation) -> Self {
        Self::ContentPolicyRejected(violation)
    }
}

pub(crate) async fn command(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    payload: Result<Json<Request>, JsonRejection>,
) -> Response {
    let Ok(Json(request)) = payload else {
        return AuthError::InvalidPayload.into_response();
    };
    let Some(runtime) = state.auth() else {
        return AuthError::Internal.into_response();
    };
    let result = match request {
        Request::Get { channel_id } => {
            runtime
                .read(move |connection| {
                    membership::require_channel_member_read(connection, &context, &channel_id)?;
                    crate::server::fleet::require_project_channel_access(
                        connection,
                        &channel_id,
                        &context.account_id,
                    )?;
                    let policy = for_channel(connection, &context.org.org_id, &channel_id)?;
                    serde_json::to_value(policy).map_err(|_| AuthError::Internal)
                })
                .await
        }
        Request::Set { project, policy } => match runtime
            .writer
            .run(move |connection, now| {
                let tx = db(connection.transaction_with_behavior(TransactionBehavior::Immediate))?;
                membership::require_active_member(&tx, &context)?;
                membership::require_human_member(&tx, &context)?;
                let (sql, id) = match project.as_deref() {
                    Some(project) => {
                        let (id, admin) =
                            crate::server::fleet::project_access(&tx, &context, project)?;
                        if !admin {
                            return Err(AuthError::Forbidden);
                        }
                        ("INSERT INTO project_content_policies (project_id, rules_json, updated_at)
                      VALUES (?1, ?2, ?3) ON CONFLICT(project_id) DO UPDATE
                      SET rules_json = excluded.rules_json, updated_at = excluded.updated_at", id)
                    }
                    None if membership::is_org_admin(&tx, &context)? => (
                        "INSERT INTO organisation_content_policies (org_id, rules_json, updated_at)
                      VALUES (?1, ?2, ?3) ON CONFLICT(org_id) DO UPDATE
                      SET rules_json = excluded.rules_json, updated_at = excluded.updated_at",
                        context.org.org_id.clone(),
                    ),
                    None => return Err(AuthError::Forbidden),
                };
                policy
                    .compile()
                    .map_err(|_| AuthError::InvalidContentPolicy)?;
                let count = policy.rules.len();
                let value = serde_json::to_string(&policy).map_err(|_| AuthError::Internal)?;
                db(tx.execute(sql, params![id, value, rfc3339_utc(now)]))?;
                db(tx.commit())?;
                Ok(json!({"rules": count}))
            })
            .await
        {
            Ok(value) => value,
            Err(error) => return writer_error_response(error),
        },
    };
    match result {
        Ok(value) => Json(value).into_response(),
        Err(error) => error.into_response(),
    }
}
