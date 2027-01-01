//! Fenced deployment checklist and the pending briefing section.

use super::{AuthContext, AuthError, db};
use crate::content_guard::Field;
use crate::server::events::rfc3339_utc;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::time::SystemTime;
use uuid::Uuid;

const PAGE_SIZE: i64 = 20;

#[derive(Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Action {
    Add {
        operation_id: String,
        title: String,
        merge_ref: Option<String>,
    },
    Done {
        operation_id: String,
        item_id: String,
        evidence: String,
    },
    List {
        #[serde(default)]
        all: bool,
        #[serde(default)]
        after: i64,
    },
}

pub(super) fn page(
    conn: &Connection,
    project: &str,
    all: bool,
    after: i64,
) -> Result<Value, AuthError> {
    if after < 0 {
        return Err(AuthError::InvalidPayload);
    }
    let mut statement = db(conn.prepare(
        "SELECT seq, item_id, title, merge_ref, created_role, created_account_id, created_at,
                executed_role, executed_account_id, executed_at, evidence
         FROM fleet_checklist_items
         WHERE project_id = ?1 AND seq > ?2 AND (?3 OR executed_at IS NULL)
         ORDER BY seq LIMIT ?4",
    ))?;
    let rows = db(statement.query_map(params![project, after, all, PAGE_SIZE + 1], |row| {
        let executed_at: Option<String> = row.get(9)?;
        let executed_role: Option<String> = row.get(7)?;
        let executed_account: Option<String> = row.get(8)?;
        let evidence: Option<String> = row.get(10)?;
        Ok(json!({
            "seq": row.get::<_, i64>(0)?,
            "item_id": row.get::<_, String>(1)?,
            "title": row.get::<_, String>(2)?,
            "merge_ref": row.get::<_, Option<String>>(3)?,
            "created_by": {"role": row.get::<_, String>(4)?, "account_id": row.get::<_, String>(5)?},
            "created_at": row.get::<_, String>(6)?,
            "state": if executed_at.is_some() { "done" } else { "pending" },
            "execution": executed_at.map(|at| json!({"role": executed_role, "account_id": executed_account, "at": at, "evidence": evidence})),
        }))
    }))?;
    let mut items = db(rows.collect::<rusqlite::Result<Vec<_>>>())?;
    let has_more = items.len() > PAGE_SIZE as usize;
    items.truncate(PAGE_SIZE as usize);
    let next = items
        .last()
        .and_then(|item| item["seq"].as_i64())
        .unwrap_or(after);
    Ok(json!({"items": items, "has_more": has_more, "next": next}))
}

pub(super) fn briefing(conn: &Connection, project: &str) -> Result<Value, AuthError> {
    let page = page(conn, project, false, 0)?;
    Ok(json!({"pending_checklist": page["items"], "checklist_has_more": page["has_more"]}))
}

fn bounded(text: &str, limit: usize) -> Result<(), AuthError> {
    if text.trim().is_empty() || text.len() > limit {
        return Err(AuthError::InvalidPayload);
    }
    Ok(())
}

pub(super) fn run(
    conn: &Connection,
    context: &AuthContext,
    project: &str,
    role: &str,
    action: Action,
    now: SystemTime,
) -> Result<Value, AuthError> {
    let operation_id = match &action {
        Action::List { all, after } => return page(conn, project, *all, *after),
        Action::Add { operation_id, .. } | Action::Done { operation_id, .. } => {
            crate::server::shared_tasks::uuid(operation_id)?
        }
    };
    let digest = format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&(role, &action)).map_err(|_| AuthError::Internal)?)
    );
    let policy = crate::server::content_policy::project_policy(conn, &context.org.org_id, project)?;
    match &action {
        Action::Add {
            title, merge_ref, ..
        } => {
            bounded(title, 1024)?;
            policy.scan(Field::Subject, title, None)?;
            if let Some(reference) = merge_ref {
                bounded(reference, 512)?;
                policy.scan(Field::Body, reference, None)?;
            }
        }
        Action::Done { evidence, .. } => {
            bounded(evidence, 4096)?;
            policy.scan(Field::Decision, evidence, None)?;
        }
        Action::List { .. } => unreachable!("handled before mutation"),
    }
    if let Some((recorded, item, name)) = db(conn
        .query_row(
            "SELECT digest, item_id, action FROM fleet_checklist_receipts
         WHERE project_id = ?1 AND actor_id = ?2 AND operation_id = ?3",
            params![project, context.account_id, operation_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional())?
    {
        if recorded != digest {
            return Err(AuthError::OperationConflict);
        }
        return Ok(result(&item, &name, true));
    }

    let time = rfc3339_utc(now);
    let (item, name) = match action {
        Action::Add {
            title, merge_ref, ..
        } => {
            let item = Uuid::new_v4().to_string();
            db(conn.execute(
                "INSERT INTO fleet_checklist_items(
                    item_id, project_id, title, merge_ref, created_role, created_account_id, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![item, project, title, merge_ref, role, context.account_id, time],
            ))?;
            (item, "add")
        }
        Action::Done {
            item_id, evidence, ..
        } => {
            let item = crate::server::shared_tasks::uuid(&item_id)?;
            let previous: Option<bool> = db(conn
                .query_row(
                    "SELECT executed_at IS NOT NULL FROM fleet_checklist_items
                 WHERE item_id = ?1 AND project_id = ?2",
                    params![item, project],
                    |row| row.get(0),
                )
                .optional())?;
            match previous {
                Some(false) => {}
                Some(true) => return Err(AuthError::OperationConflict),
                None => return Err(AuthError::NotFound),
            }
            db(conn.execute(
                "UPDATE fleet_checklist_items SET executed_role = ?3, executed_account_id = ?4,
                     executed_at = ?5, evidence = ?6
                 WHERE item_id = ?1 AND project_id = ?2 AND executed_at IS NULL",
                params![item, project, role, context.account_id, time, evidence],
            ))?;
            (item, "done")
        }
        Action::List { .. } => unreachable!("handled before mutation"),
    };
    db(conn.execute(
        "INSERT INTO fleet_checklist_receipts(project_id, actor_id, operation_id, digest, item_id, action)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![project, context.account_id, operation_id, digest, item, name],
    ))?;
    Ok(result(&item, name, false))
}

fn result(item: &str, action: &str, replayed: bool) -> Value {
    json!({"item_id": item, "state": if action == "add" { "pending" } else { "done" }, "replayed": replayed})
}
