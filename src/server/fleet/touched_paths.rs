//! Project-scoped overlap checks in the role mobility writer transaction.

use super::{db, mobility::Fence};
use crate::server::error::AuthError;
use crate::server::events::rfc3339_utc;
use crate::server::sessions::epoch_seconds;
use crate::sync_paths::Report;
use rusqlite::{Transaction, params};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::time::SystemTime;

pub(super) fn replace(
    tx: &Transaction<'_>,
    project: &str,
    fence: &Fence,
    report: Report,
    now: SystemTime,
    ttl: i64,
) -> Result<Value, AuthError> {
    let Report {
        repo,
        branch,
        paths,
    } = report;
    let paths: BTreeSet<_> = paths.into_iter().collect();
    let updated = db(tx.execute(
        "UPDATE role_leases
         SET branch = ?3, head_sha = CASE WHEN branch IS ?3 THEN head_sha END,
             last_heartbeat_utc = ?4
         WHERE project_id = ?1 AND role_name = ?2 AND repo = ?5",
        params![project, fence.role, branch, rfc3339_utc(now), repo],
    ))?;
    if updated != 1 {
        return Err(AuthError::InvalidPayload);
    }
    db(tx.execute(
        "DELETE FROM fleet_touched_paths WHERE project_id = ?1 AND role_name = ?2",
        params![project, fence.role],
    ))?;
    let mut insert =
        db(tx.prepare_cached("INSERT INTO fleet_touched_paths VALUES (?1, ?2, ?3, ?4, ?5, ?6)"))?;
    for path in &paths {
        db(insert.execute(params![
            project,
            fence.role,
            fence.lease_epoch,
            repo,
            branch,
            path
        ]))?;
    }

    let mut query = db(tx.prepare(
        "SELECT other.path, other.role_name, other.branch
         FROM fleet_touched_paths mine
         JOIN fleet_touched_paths other
           ON other.project_id = mine.project_id AND other.repo = mine.repo
              AND other.path = mine.path AND other.role_name <> mine.role_name
         JOIN role_leases l ON l.project_id = other.project_id AND l.role_name = other.role_name
              AND l.lease_epoch = other.lease_epoch AND l.repo = other.repo AND l.branch = other.branch
         JOIN projects p ON p.project_id = l.project_id
         JOIN project_memberships pm ON pm.project_id = p.project_id AND pm.account_id = l.account_id
         JOIN org_memberships m ON m.org_id = p.org_id AND m.account_id = l.account_id
         JOIN device_org_grants g
           ON g.org_id = p.org_id AND g.account_id = l.account_id AND g.device_id = l.device_id
         JOIN devices d ON d.device_id = l.device_id
         WHERE mine.project_id = ?1 AND mine.role_name = ?2
           AND l.status = 'active' AND unixepoch(l.last_heartbeat_utc) > ?3 - ?4
           AND m.state = 'active' AND g.state = 'active' AND d.revoked_at IS NULL
         ORDER BY other.path, other.role_name",
    ))?;
    let mut rows = db(query.query(params![project, fence.role, epoch_seconds(now), ttl]))?;
    let mut overlaps = BTreeMap::<String, Vec<String>>::new();
    let mut peers = BTreeMap::<String, String>::new();
    while let Some(row) = db(rows.next())? {
        let path = db(row.get(0))?;
        let role: String = db(row.get(1))?;
        let branch = db(row.get(2))?;
        overlaps.entry(path).or_default().push(role.clone());
        peers.insert(role, branch);
    }
    let overlaps: Vec<_> = overlaps
        .into_iter()
        .map(|(path, roles)| json!({"path": path, "roles": roles}))
        .collect();
    Ok(
        json!({"repo": repo, "branch": branch, "registered": paths.len(), "overlaps": overlaps, "peers": peers}),
    )
}
