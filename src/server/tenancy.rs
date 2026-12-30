//! Organisation membership, device grants and administrator operations (F-020).
//!
//! Every repository function takes an `AuthContext` (or an `OrgContext`) and
//! every SQL predicate includes `org_id = ?`. Cross-organisation lookups return
//! the uniform `not_found` error, never a distinguishing status or body. Admin
//! mutations run in one `BEGIN IMMEDIATE` transaction and write a content-free
//! `org_audit` row. The last active human administrator guard counts inside the
//! same transaction, so two concurrent demotions leave exactly one admin.

use crate::server::context::{AuthContext, MembershipState, OrgContext, OrgKind, OrgRole};
use crate::server::coordination;
use crate::server::error::AuthError;
use crate::server::events::rfc3339_utc;
use crate::server::people;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::time::SystemTime;
use uuid::Uuid;

pub const MAX_MEMBER_PAGE: usize = 200;
pub const MAX_ORG_NAME: usize = 128;

/// Operator-pinned organisation and its bootstrap administrator identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrganisationSeed {
    pub id: String,
    pub name: String,
    /// The administrator's name, used only while no administrator exists.
    pub admin: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberRecord {
    pub account_id: String,
    pub role: OrgRole,
    pub kind: OrgKind,
    pub state: MembershipState,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AddMemberTarget {
    AccountId(String),
    Name {
        name: String,
        returning: people::Returning,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddMemberInput {
    pub role: OrgRole,
    pub kind: OrgKind,
    pub target: AddMemberTarget,
}

/// Create the configured organisations and, only when an organisation has no
/// active human administrator, restore the pinned bootstrap administrator.
/// One `BEGIN IMMEDIATE` transaction; idempotent across restarts.
pub fn bootstrap(
    connection: &mut Connection,
    organisations: &[OrganisationSeed],
    now: SystemTime,
) -> Result<(), AuthError> {
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    let now_text = rfc3339_utc(now);

    for organisation in organisations {
        transaction
            .execute(
                "INSERT INTO organisations (org_id, name, created_at)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(org_id) DO NOTHING",
                params![organisation.id, organisation.name, now_text],
            )
            .map_err(|_| AuthError::Internal)?;

        let admins: i64 = transaction
            .query_row(
                "SELECT count(*) FROM org_memberships
                 WHERE org_id = ?1 AND role = 'admin' AND kind = 'human' AND state = 'active'",
                params![organisation.id],
                |row| row.get(0),
            )
            .map_err(|_| AuthError::Internal)?;
        if admins > 0 {
            continue;
        }

        let account_id = people::bootstrap_admin(
            &transaction,
            &organisation.id,
            &organisation.admin,
            &now_text,
        )?;
        write_audit(
            &transaction,
            &organisation.id,
            Some(&account_id),
            "bootstrap_admin",
            Some(&account_id),
            None,
            &now_text,
        )?;
        // Only the organisation ID is logged; issuer and subject are identity,
        // not secrets, but are never written to logs.
        tracing::info!(org_id = %organisation.id, "organisation bootstrap applied");
    }

    transaction.commit().map_err(|_| AuthError::Internal)?;
    Ok(())
}

/// Create or reactivate the active device grant for one organisation. The
/// existing row is reused so a device keeps one grant per organisation and
/// revocation history stays in `org_audit`.
pub(crate) fn ensure_device_grant(
    transaction: &rusqlite::Transaction<'_>,
    device_id: &str,
    account_id: &str,
    org: &OrgContext,
    now_text: &str,
) -> Result<(), AuthError> {
    let existing: Option<(String, String)> = transaction
        .query_row(
            "SELECT grant_id, state FROM device_org_grants
             WHERE device_id = ?1 AND org_id = ?2",
            params![device_id, org.org_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;

    match existing {
        Some((_, state)) if state == "active" => Ok(()),
        Some((grant_id, _)) => {
            transaction
                .execute(
                    "UPDATE device_org_grants
                     SET state = 'active', revoked_at = NULL, revoked_by_account_id = NULL
                     WHERE grant_id = ?1 AND org_id = ?2",
                    params![grant_id, org.org_id],
                )
                .map_err(|_| AuthError::Internal)?;
            write_audit(
                transaction,
                &org.org_id,
                Some(account_id),
                "device_grant",
                Some(account_id),
                Some(device_id),
                now_text,
            )
        }
        None => {
            let grant_id = Uuid::new_v4().to_string();
            transaction
                .execute(
                    "INSERT INTO device_org_grants
                     (grant_id, device_id, org_id, account_id, state, created_at)
                     VALUES (?1, ?2, ?3, ?4, 'active', ?5)",
                    params![grant_id, device_id, org.org_id, account_id, now_text],
                )
                .map_err(|_| AuthError::Internal)?;
            write_audit(
                transaction,
                &org.org_id,
                Some(account_id),
                "device_grant",
                Some(account_id),
                Some(device_id),
                now_text,
            )
        }
    }
}

/// Admin member list, bounded by `limit` (1..=200) and scoped to the caller's
/// organisation.
pub fn list_members(
    connection: &Connection,
    context: &AuthContext,
    limit: usize,
) -> Result<Vec<MemberRecord>, AuthError> {
    if limit == 0 || limit > MAX_MEMBER_PAGE {
        return Err(AuthError::InvalidRequest);
    }
    require_admin_read(connection, context)?;
    let mut statement = connection
        .prepare(
            "SELECT account_id, role, kind, state, created_at
             FROM org_memberships
             WHERE org_id = ?1
             ORDER BY created_at, account_id
             LIMIT ?2",
        )
        .map_err(|_| AuthError::Internal)?;
    let rows = statement
        .query_map(params![context.org.org_id, limit as i64], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        })
        .map_err(|_| AuthError::Internal)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| AuthError::Internal)?;
    let mut members = Vec::with_capacity(rows.len());
    for (account_id, role, kind, state, created_at) in rows {
        members.push(MemberRecord {
            account_id,
            role: OrgRole::parse(&role).ok_or(AuthError::Internal)?,
            kind: OrgKind::parse(&kind).ok_or(AuthError::Internal)?,
            state: MembershipState::parse(&state).ok_or(AuthError::Internal)?,
            created_at,
        });
    }
    Ok(members)
}

/// Add a member to the caller's organisation. An `{account_id}` target must
/// exist; a `{name}` target creates the person. A second membership for the same account is
/// `member_exists`.
pub fn add_member(
    connection: &mut Connection,
    context: &AuthContext,
    input: &AddMemberInput,
    now: SystemTime,
) -> Result<MemberRecord, AuthError> {
    let now_text = rfc3339_utc(now);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    if require_admin_transaction(&transaction, context)? {
        return Err(AuthError::Forbidden);
    }

    let account_id = match &input.target {
        AddMemberTarget::AccountId(account_id) => {
            let exists: bool = transaction
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM accounts WHERE account_id = ?1)",
                    params![account_id],
                    |row| row.get(0),
                )
                .map_err(|_| AuthError::Internal)?;
            if !exists {
                return Err(AuthError::AccountNotFound);
            }
            account_id.clone()
        }
        AddMemberTarget::Name { name, returning } => {
            let account_id = people::add_person(
                &transaction,
                &context.org.org_id,
                &people::NewPerson {
                    name,
                    role: input.role,
                    kind: input.kind,
                    returning: *returning,
                },
                Some(&context.account_id),
                "member_add",
                &now_text,
            )?;
            // Somebody who comes back keeps their kind and first date.
            let (kind, created_at): (String, String) = transaction
                .query_row(
                    "SELECT kind, created_at FROM org_memberships
                     WHERE org_id = ?1 AND account_id = ?2",
                    params![context.org.org_id, account_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .map_err(|_| AuthError::Internal)?;
            transaction.commit().map_err(|_| AuthError::Internal)?;
            return Ok(MemberRecord {
                account_id,
                role: input.role,
                kind: OrgKind::parse(&kind).ok_or(AuthError::Internal)?,
                state: MembershipState::Active,
                created_at,
            });
        }
    };

    let exists: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM org_memberships WHERE org_id = ?1 AND account_id = ?2)",
            params![context.org.org_id, account_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    if exists {
        return Err(AuthError::MemberExists);
    }

    transaction
        .execute(
            "INSERT INTO org_memberships
             (org_id, account_id, role, kind, state, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, 'active', ?5, ?5)",
            params![
                context.org.org_id,
                account_id,
                input.role.as_str(),
                input.kind.as_str(),
                now_text
            ],
        )
        .map_err(|_| AuthError::Internal)?;
    write_audit(
        &transaction,
        &context.org.org_id,
        Some(&context.account_id),
        "member_add",
        Some(&account_id),
        None,
        &now_text,
    )?;
    transaction.commit().map_err(|_| AuthError::Internal)?;

    Ok(MemberRecord {
        account_id,
        role: input.role,
        kind: input.kind,
        state: MembershipState::Active,
        created_at: now_text,
    })
}

/// Change a member's role and/or state. The last active human administrator
/// cannot be demoted, disabled or removed.
pub fn patch_member(
    connection: &mut Connection,
    context: &AuthContext,
    target_account_id: &str,
    role: Option<OrgRole>,
    state: Option<MembershipState>,
    now: SystemTime,
) -> Result<MemberRecord, AuthError> {
    patch_member_if(
        connection,
        context,
        target_account_id,
        role,
        state,
        now,
        |_| Ok(()),
    )
}

/// The same, if `allowed` agrees in the same transaction.
pub fn patch_member_if(
    connection: &mut Connection,
    context: &AuthContext,
    target_account_id: &str,
    role: Option<OrgRole>,
    state: Option<MembershipState>,
    now: SystemTime,
    allowed: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<(), AuthError>,
) -> Result<MemberRecord, AuthError> {
    if role.is_none() && state.is_none() {
        return Err(AuthError::InvalidPayload);
    }
    let now_text = rfc3339_utc(now);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    allowed(&transaction)?;
    let concurrently_demoted = require_admin_transaction(&transaction, context)?;

    let current: Option<(String, String, String, String)> = transaction
        .query_row(
            "SELECT role, kind, state, created_at FROM org_memberships
             WHERE org_id = ?1 AND account_id = ?2",
            params![context.org.org_id, target_account_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let Some((current_role, current_kind, current_state, created_at)) = current else {
        return Err(AuthError::NotFound);
    };
    let current_role = OrgRole::parse(&current_role).ok_or(AuthError::Internal)?;
    let current_kind = OrgKind::parse(&current_kind).ok_or(AuthError::Internal)?;
    let current_state = MembershipState::parse(&current_state).ok_or(AuthError::Internal)?;
    if current_state == MembershipState::Removed {
        return Err(AuthError::NotFound);
    }
    let new_role = role.unwrap_or(current_role);
    let new_state = state.unwrap_or(current_state);

    let was_active_human_admin = current_state == MembershipState::Active
        && current_role == OrgRole::Admin
        && current_kind == OrgKind::Human;
    let stops_being_active_human_admin =
        new_state != MembershipState::Active || new_role != OrgRole::Admin;
    if was_active_human_admin && stops_being_active_human_admin {
        guard_last_admin(&transaction, &context.org.org_id, target_account_id)?;
    }
    if concurrently_demoted {
        // The caller was demoted between token validation and this writer
        // transaction. The guard above still returns `last_admin` for the
        // mutual-demotion race; every other change is refused.
        return Err(AuthError::Forbidden);
    }

    transaction
        .execute(
            "UPDATE org_memberships
             SET role = ?1, state = ?2, updated_at = ?3
             WHERE org_id = ?4 AND account_id = ?5",
            params![
                new_role.as_str(),
                new_state.as_str(),
                now_text,
                context.org.org_id,
                target_account_id
            ],
        )
        .map_err(|_| AuthError::Internal)?;
    if new_state != MembershipState::Active {
        end_account_sessions(
            &transaction,
            &context.org.org_id,
            target_account_id,
            &now_text,
        )?;
    }

    let action = if new_state != current_state {
        match new_state {
            MembershipState::Removed => "member_remove",
            MembershipState::Disabled => "member_disable",
            MembershipState::Active => "member_enable",
        }
    } else {
        "role_change"
    };
    write_audit(
        &transaction,
        &context.org.org_id,
        Some(&context.account_id),
        action,
        Some(target_account_id),
        None,
        &now_text,
    )?;
    transaction.commit().map_err(|_| AuthError::Internal)?;

    Ok(MemberRecord {
        account_id: target_account_id.to_owned(),
        role: new_role,
        kind: current_kind,
        state: new_state,
        created_at,
    })
}

/// Mark a member removed. Idempotent for an already-removed row. The last
/// active human administrator cannot be removed.
pub fn delete_member(
    connection: &mut Connection,
    context: &AuthContext,
    target_account_id: &str,
    now: SystemTime,
) -> Result<(), AuthError> {
    delete_member_if(connection, context, target_account_id, now, |_| Ok(()))
}

/// The same, if `allowed` agrees in the same transaction.
pub fn delete_member_if(
    connection: &mut Connection,
    context: &AuthContext,
    target_account_id: &str,
    now: SystemTime,
    allowed: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<(), AuthError>,
) -> Result<(), AuthError> {
    let now_text = rfc3339_utc(now);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    allowed(&transaction)?;
    let concurrently_demoted = require_admin_transaction(&transaction, context)?;

    let current: Option<(String, String, String)> = transaction
        .query_row(
            "SELECT role, kind, state FROM org_memberships
             WHERE org_id = ?1 AND account_id = ?2",
            params![context.org.org_id, target_account_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let Some((current_role, current_kind, current_state)) = current else {
        return Err(AuthError::NotFound);
    };
    let current_role = OrgRole::parse(&current_role).ok_or(AuthError::Internal)?;
    let current_kind = OrgKind::parse(&current_kind).ok_or(AuthError::Internal)?;
    let current_state = MembershipState::parse(&current_state).ok_or(AuthError::Internal)?;

    if current_state == MembershipState::Removed {
        if concurrently_demoted {
            return Err(AuthError::Forbidden);
        }
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Ok(());
    }
    if current_state == MembershipState::Active
        && current_role == OrgRole::Admin
        && current_kind == OrgKind::Human
    {
        guard_last_admin(&transaction, &context.org.org_id, target_account_id)?;
    }
    if concurrently_demoted {
        return Err(AuthError::Forbidden);
    }

    remove_member(
        &transaction,
        &context.org.org_id,
        target_account_id,
        Some(&context.account_id),
        &now_text,
    )?;
    transaction.commit().map_err(|_| AuthError::Internal)?;
    Ok(())
}

const DEVICE_CLOSED_CLAIMS_FILTER: &str = "c.device_id = ?2 AND s.org_id = ?1 AND s.device_id = ?2";
const ACCOUNT_CLOSED_CLAIMS_FILTER: &str = "c.device_id IN (SELECT device_id FROM devices WHERE account_id = ?2) AND s.org_id = ?1 AND s.account_id = ?2";

/// End every open agent session of one device in one organisation. The rows stay
/// as history and are omitted by the roster; a revoked grant or membership never
/// leaves a live-looking row behind.
pub(crate) fn end_device_sessions(
    transaction: &rusqlite::Transaction<'_>,
    org_id: &str,
    device_id: &str,
    now_text: &str,
) -> Result<(), AuthError> {
    transaction
        .execute(
            "UPDATE agent_sessions SET revoked_at = ?1
             WHERE org_id = ?2 AND device_id = ?3
               AND ended_at IS NULL AND revoked_at IS NULL",
            params![now_text, org_id, device_id],
        )
        .map_err(|_| AuthError::Internal)?;
    coordination::end_leases_for_device(transaction, org_id, device_id)?;
    crate::server::claims::end_claims_of_closed_sessions(
        transaction,
        DEVICE_CLOSED_CLAIMS_FILTER,
        &[org_id, device_id],
        now_text,
    )?;
    Ok(())
}

/// End every open agent session, browser session, and pending web link of one
/// account in one organisation.
pub(crate) fn end_account_sessions(
    transaction: &rusqlite::Transaction<'_>,
    org_id: &str,
    account_id: &str,
    now_text: &str,
) -> Result<(), AuthError> {
    transaction
        .execute(
            "UPDATE agent_sessions SET revoked_at = ?1
             WHERE org_id = ?2 AND account_id = ?3
               AND ended_at IS NULL AND revoked_at IS NULL",
            params![now_text, org_id, account_id],
        )
        .map_err(|_| AuthError::Internal)?;
    coordination::end_leases_for_account(transaction, org_id, account_id)?;
    crate::server::claims::end_claims_of_closed_sessions(
        transaction,
        ACCOUNT_CLOSED_CLAIMS_FILTER,
        &[org_id, account_id],
        now_text,
    )?;
    transaction
        .execute(
            "UPDATE web_sessions SET revoked_at = ?1
             WHERE org_id = ?2 AND account_id = ?3 AND revoked_at IS NULL",
            params![now_text, org_id, account_id],
        )
        .map_err(|_| AuthError::Internal)?;
    transaction
        .execute(
            "DELETE FROM web_links WHERE org_id = ?1 AND account_id = ?2",
            params![org_id, account_id],
        )
        .map_err(|_| AuthError::Internal)?;
    Ok(())
}

/// Revoke one device's organisation grant. The next tenant request and refresh
/// for that organisation fail `device_revoked`; other organisations and other
/// devices keep working. Idempotent for an already-revoked grant.
pub fn revoke_device(
    connection: &mut Connection,
    context: &AuthContext,
    device_id: &str,
    now: SystemTime,
) -> Result<(), AuthError> {
    let now_text = rfc3339_utc(now);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    if require_admin_transaction(&transaction, context)? {
        return Err(AuthError::Forbidden);
    }
    revoke_device_transaction(
        &transaction,
        &context.org.org_id,
        device_id,
        Some(&context.account_id),
        &now_text,
    )?;
    transaction.commit().map_err(|_| AuthError::Internal)?;
    Ok(())
}

/// Revoke a device inside the caller's transaction: its grant, credentials,
/// script key, browser sessions and agent sessions all end together.
pub(crate) fn revoke_device_transaction(
    transaction: &rusqlite::Transaction<'_>,
    org_id: &str,
    device_id: &str,
    actor: Option<&str>,
    now_text: &str,
) -> Result<(), AuthError> {
    let state: Option<String> = transaction
        .query_row(
            "SELECT state FROM device_org_grants WHERE device_id = ?1 AND org_id = ?2",
            params![device_id, org_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    match state.as_deref() {
        None => return Err(AuthError::NotFound),
        Some("revoked") => {
            // Even when the grant was already marked revoked (for example, by a
            // prior refresh-reuse event or an upgraded database), ensure no
            // lingering open agent sessions, leases, or claims survive (4SS47-001).
            end_device_sessions(transaction, org_id, device_id, now_text)?;
            return Ok(());
        }
        Some(_) => {}
    }
    transaction
        .execute(
            "UPDATE device_org_grants
             SET state = 'revoked', revoked_at = ?1,
                 revoked_by_account_id = COALESCE(?2, account_id)
             WHERE device_id = ?3 AND org_id = ?4 AND state = 'active'",
            params![now_text, actor, device_id, org_id],
        )
        .map_err(|_| AuthError::Internal)?;
    for table in [
        "refresh_credentials",
        "access_tokens",
        "script_keys",
        "web_sessions",
    ] {
        transaction
            .execute(
                &format!(
                    "UPDATE {table} SET revoked_at = ?1
                     WHERE device_id = ?2 AND org_id = ?3 AND revoked_at IS NULL"
                ),
                params![now_text, device_id, org_id],
            )
            .map_err(|_| AuthError::Internal)?;
    }
    transaction
        .execute(
            "DELETE FROM web_links WHERE device_id = ?1 AND org_id = ?2",
            params![device_id, org_id],
        )
        .map_err(|_| AuthError::Internal)?;
    end_device_sessions(transaction, org_id, device_id, now_text)?;
    let (owner, browsers): (String, bool) = transaction
        .query_row(
            "SELECT account_id, COALESCE(platform, '') = 'web' FROM devices WHERE device_id = ?1",
            params![device_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|_| AuthError::Internal)?;
    if browsers {
        crate::server::web::sessions::end_computer_links(transaction, org_id, &owner, now_text)?;
    }
    write_audit(
        transaction,
        org_id,
        actor,
        "device_revoke",
        Some(&owner),
        Some(device_id),
        now_text,
    )
}

/// Remove an active or disabled member inside the caller's transaction. The
/// last administrator can never be removed, from the web app or the server.
pub(crate) fn remove_member(
    transaction: &rusqlite::Transaction<'_>,
    org_id: &str,
    account_id: &str,
    actor: Option<&str>,
    now_text: &str,
) -> Result<(), AuthError> {
    guard_last_admin(transaction, org_id, account_id)?;
    transaction
        .execute(
            "UPDATE org_memberships SET state = 'removed', updated_at = ?1
             WHERE org_id = ?2 AND account_id = ?3",
            params![now_text, org_id, account_id],
        )
        .map_err(|_| AuthError::Internal)?;
    end_account_sessions(transaction, org_id, account_id, now_text)?;
    revoke_account(transaction, org_id, account_id, actor, now_text)?;
    write_audit(
        transaction,
        org_id,
        actor,
        "member_remove",
        Some(account_id),
        None,
        now_text,
    )
}

const REVOKE_ACCOUNT_GRANTS_SQL: &str = "UPDATE device_org_grants
 SET state = 'revoked', revoked_at = ?1,
     revoked_by_account_id = COALESCE(?2, account_id)
 WHERE device_id IN (SELECT device_id FROM devices WHERE account_id = ?3)
   AND account_id = ?3 AND +org_id = ?4 AND state = 'active'";

const REVOKE_ACCOUNT_REFRESH_SQL: &str = "UPDATE refresh_credentials SET revoked_at = ?1
 WHERE device_id IN (SELECT device_id FROM devices WHERE account_id = ?2)
   AND account_id = ?2 AND org_id = ?3 AND revoked_at IS NULL";

const REVOKE_ACCOUNT_ACCESS_SQL: &str = "UPDATE access_tokens SET revoked_at = ?1
 WHERE device_id IN (SELECT device_id FROM devices WHERE account_id = ?2)
   AND account_id = ?2 AND org_id = ?3 AND revoked_at IS NULL";

const REVOKE_ACCOUNT_SCRIPT_KEYS_SQL: &str = "UPDATE script_keys SET revoked_at = ?1
 WHERE device_id IN (SELECT device_id FROM devices WHERE account_id = ?2)
   AND account_id = ?2 AND +org_id = ?3 AND revoked_at IS NULL";

/// Removing a person also ends every computer, key and link they had, so
/// adding them back later does not silently reconnect an old computer.
fn revoke_account(
    transaction: &rusqlite::Transaction<'_>,
    org_id: &str,
    account_id: &str,
    actor: Option<&str>,
    now_text: &str,
) -> Result<(), AuthError> {
    transaction
        .execute(
            REVOKE_ACCOUNT_GRANTS_SQL,
            params![now_text, actor, account_id, org_id],
        )
        .map_err(|_| AuthError::Internal)?;
    // Scope device-indexed tables via `devices_by_account` so SQLite probes
    // `refresh_by_device`, `access_by_device`, and `script_keys_by_device`
    // instead of scanning all organisations' credentials (ARCH46-002).
    for sql in [
        REVOKE_ACCOUNT_REFRESH_SQL,
        REVOKE_ACCOUNT_ACCESS_SQL,
        REVOKE_ACCOUNT_SCRIPT_KEYS_SQL,
    ] {
        transaction
            .execute(sql, params![now_text, account_id, org_id])
            .map_err(|_| AuthError::Internal)?;
    }
    for table in ["web_sessions", "invites"] {
        transaction
            .execute(
                &format!(
                    "UPDATE {table} SET revoked_at = ?1
                     WHERE account_id = ?2 AND org_id = ?3 AND revoked_at IS NULL"
                ),
                params![now_text, account_id, org_id],
            )
            .map_err(|_| AuthError::Internal)?;
    }
    transaction
        .execute(
            "DELETE FROM web_links WHERE account_id = ?1 AND org_id = ?2",
            params![account_id, org_id],
        )
        .map_err(|_| AuthError::Internal)?;
    // A person added again later chooses a new passkey or password.
    for table in ["passkeys", "passwords"] {
        transaction
            .execute(
                &format!("DELETE FROM {table} WHERE account_id = ?1 AND org_id = ?2"),
                params![account_id, org_id],
            )
            .map_err(|_| AuthError::Internal)?;
    }
    Ok(())
}

fn guard_last_admin(
    transaction: &rusqlite::Transaction<'_>,
    org_id: &str,
    target_account_id: &str,
) -> Result<(), AuthError> {
    let remaining: i64 = transaction
        .query_row(
            "SELECT count(*) FROM org_memberships
             WHERE org_id = ?1 AND role = 'admin' AND kind = 'human'
               AND state = 'active' AND account_id <> ?2",
            params![org_id, target_account_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    if remaining == 0 {
        return Err(AuthError::LastAdmin);
    }
    Ok(())
}

fn require_admin_read(connection: &Connection, context: &AuthContext) -> Result<(), AuthError> {
    let role: Option<String> = connection
        .query_row(
            "SELECT role FROM org_memberships
             WHERE org_id = ?1 AND account_id = ?2 AND state = 'active'",
            params![context.org.org_id, context.account_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    match role.as_deref() {
        None => Err(AuthError::AccountDisabled),
        Some("admin") => Ok(()),
        Some(_) => Err(AuthError::Forbidden),
    }
}

/// Recheck the caller's membership inside the writer transaction. Returns
/// `true` when the caller was an administrator at token validation but has
/// since been demoted; the caller must not perform the mutation, but the
/// last-admin guard can still return `last_admin` for the mutual-demotion
/// race. A caller who was never an administrator gets `forbidden`, and a
/// disabled or removed membership gets `account_disabled`.
fn require_admin_transaction(
    transaction: &rusqlite::Transaction<'_>,
    context: &AuthContext,
) -> Result<bool, AuthError> {
    super::membership::require_active_member(transaction, context)?;
    let row: Option<(String, String)> = transaction
        .query_row(
            "SELECT role, state FROM org_memberships
             WHERE org_id = ?1 AND account_id = ?2",
            params![context.org.org_id, context.account_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let Some((role, state)) = row else {
        return Err(AuthError::AccountDisabled);
    };
    if state != "active" {
        return Err(AuthError::AccountDisabled);
    }
    if role == "admin" {
        return Ok(false);
    }
    if context.org.role.is_admin() {
        return Ok(true);
    }
    Err(AuthError::Forbidden)
}

#[allow(clippy::too_many_arguments)] // Content-free audit columns stay explicit.
pub(crate) fn write_audit(
    transaction: &rusqlite::Transaction<'_>,
    org_id: &str,
    actor_account_id: Option<&str>,
    action: &str,
    target_account_id: Option<&str>,
    target_device_id: Option<&str>,
    now_text: &str,
) -> Result<(), AuthError> {
    transaction
        .execute(
            "INSERT INTO org_audit
             (audit_id, org_id, actor_account_id, action, target_account_id,
              target_device_id, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                Uuid::new_v4().to_string(),
                org_id,
                actor_account_id,
                action,
                target_account_id,
                target_device_id,
                now_text
            ],
        )
        .map_err(|_| AuthError::Internal)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::Clock;
    use crate::server::context::OrgKind;
    use crate::server::test_support::{FixedClock, migrated_connection};
    use rusqlite::params;
    use std::sync::Arc;
    use std::time::Duration;

    const ISSUER: &str = "local";

    fn account(connection: &Connection, subject: &str) -> String {
        let account_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO accounts (account_id, issuer, subject, created_at, updated_at)
                 VALUES (?1, ?2, ?3, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![account_id, ISSUER, subject],
            )
            .expect("account");
        account_id
    }

    fn organisation(connection: &Connection, name: &str) -> String {
        let org_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO organisations (org_id, name, created_at)
                 VALUES (?1, ?2, '2026-01-01T00:00:00Z')",
                params![org_id, name],
            )
            .expect("organisation");
        org_id
    }

    fn membership(
        connection: &Connection,
        org_id: &str,
        account_id: &str,
        role: &str,
        kind: &str,
        state: &str,
    ) {
        connection
            .execute(
                "INSERT INTO org_memberships
                 (org_id, account_id, role, kind, state, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![org_id, account_id, role, kind, state],
            )
            .expect("membership");
    }

    fn context(org_id: &str, account_id: &str, role: OrgRole, kind: OrgKind) -> AuthContext {
        AuthContext {
            account_id: account_id.to_owned(),
            device_id: Uuid::new_v4().to_string(),
            credential_id: Uuid::new_v4().to_string(),
            token_hash: None,
            expires_at: "2026-01-01T00:15:00Z".to_owned(),
            org: OrgContext {
                org_id: org_id.to_owned(),
                name: "Synthetic".to_owned(),
                role,
                kind,
            },
        }
    }

    fn admin(org_id: &str, account_id: &str) -> AuthContext {
        context(org_id, account_id, OrgRole::Admin, OrgKind::Human)
    }

    fn member(org_id: &str, account_id: &str) -> AuthContext {
        context(org_id, account_id, OrgRole::Member, OrgKind::Human)
    }

    fn now(seconds: u64) -> SystemTime {
        FixedClock::at(seconds).now()
    }

    fn audit_count(connection: &Connection, org_id: &str, action: &str) -> i64 {
        connection
            .query_row(
                "SELECT count(*) FROM org_audit WHERE org_id = ?1 AND action = ?2",
                params![org_id, action],
                |row| row.get(0),
            )
            .expect("audit count")
    }

    fn seed(connection: &Connection) -> (String, String) {
        let org_id = organisation(connection, "Synthetic A");
        let account_id = account(connection, "subject-1");
        membership(connection, &org_id, &account_id, "admin", "human", "active");
        (org_id, account_id)
    }

    fn device(connection: &Connection, account_id: &str, label: &str) -> String {
        let device_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO devices
                 (device_id, account_id, hostname_label, created_at, updated_at, last_seen_at)
                 VALUES (?1, ?2, ?3, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z',
                         '2026-01-01T00:00:00Z')",
                params![device_id, account_id, label],
            )
            .expect("device");
        device_id
    }

    fn grant(connection: &Connection, device_id: &str, org_id: &str, account_id: &str) {
        connection
            .execute(
                "INSERT INTO device_org_grants
                 (grant_id, device_id, org_id, account_id, state, created_at)
                 VALUES (?1, ?2, ?3, ?4, 'active', '2026-01-01T00:00:00Z')",
                params![Uuid::new_v4().to_string(), device_id, org_id, account_id],
            )
            .expect("grant");
    }

    /// One channel, agent and open session for a synthetic account and device.
    fn open_session(
        connection: &Connection,
        org_id: &str,
        account_id: &str,
        device_id: &str,
    ) -> (String, String) {
        let channel_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO channels (channel_id, org_id, created_at)
                 VALUES (?1, ?2, '2026-01-01T00:00:00Z')",
                params![channel_id, org_id],
            )
            .expect("channel");
        let agent_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO channel_agents (agent_id, channel_id, account_id, state, created_at)
                 VALUES (?1, ?2, ?3, 'active', '2026-01-01T00:00:00Z')",
                params![agent_id, channel_id, account_id],
            )
            .expect("agent");
        let session_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO agent_sessions
                 (session_id, org_id, channel_id, agent_id, account_id, device_id,
                  hostname_label, started_at, last_seen)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'synthetic-host',
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![
                    session_id, org_id, channel_id, agent_id, account_id, device_id
                ],
            )
            .expect("session");
        (channel_id, session_id)
    }

    fn session_revoked_at(connection: &Connection, session_id: &str) -> Option<String> {
        connection
            .query_row(
                "SELECT revoked_at FROM agent_sessions WHERE session_id = ?1",
                params![session_id],
                |row| row.get(0),
            )
            .expect("session row")
    }

    #[test]
    fn revoking_a_device_grant_ends_its_open_sessions_in_that_organisation() {
        let mut connection = migrated_connection();
        let (org_id, admin_account) = seed(&connection);
        let target = account(&connection, "subject-2");
        membership(&connection, &org_id, &target, "member", "human", "active");
        let device_id = device(&connection, &target, "host-2");
        grant(&connection, &device_id, &org_id, &target);
        let (_channel_id, session_id) = open_session(&connection, &org_id, &target, &device_id);

        // Another device of the same account and a device in another
        // organisation keep their sessions.
        let other_device = device(&connection, &target, "host-3");
        grant(&connection, &other_device, &org_id, &target);
        let (_other_channel, other_session) =
            open_session(&connection, &org_id, &target, &other_device);
        let other_org = organisation(&connection, "Synthetic B");
        let other_org_account = account(&connection, "subject-3");
        membership(
            &connection,
            &other_org,
            &other_org_account,
            "member",
            "human",
            "active",
        );
        let other_org_device = device(&connection, &other_org_account, "host-b");
        grant(
            &connection,
            &other_org_device,
            &other_org,
            &other_org_account,
        );
        let (_other_org_channel, other_org_session) = open_session(
            &connection,
            &other_org,
            &other_org_account,
            &other_org_device,
        );

        let admin_ctx = admin(&org_id, &admin_account);
        revoke_device(&mut connection, &admin_ctx, &device_id, now(1_200)).expect("revoke");

        assert_eq!(
            session_revoked_at(&connection, &session_id).as_deref(),
            Some("1970-01-01T00:20:00Z"),
            "the revoked device's session ends in the same transaction"
        );
        assert_eq!(
            session_revoked_at(&connection, &other_session),
            None,
            "another device of the same account keeps its session"
        );
        assert_eq!(
            session_revoked_at(&connection, &other_org_session),
            None,
            "another organisation keeps its session"
        );
    }

    #[test]
    fn disabling_or_removing_a_member_ends_its_open_sessions_in_that_organisation() {
        let mut connection = migrated_connection();
        let (org_id, admin_account) = seed(&connection);
        let target = account(&connection, "subject-2");
        membership(&connection, &org_id, &target, "member", "human", "active");
        let device_id = device(&connection, &target, "host-2");
        grant(&connection, &device_id, &org_id, &target);
        let (_channel_id, session_id) = open_session(&connection, &org_id, &target, &device_id);

        let admin_ctx = admin(&org_id, &admin_account);
        patch_member(
            &mut connection,
            &admin_ctx,
            &target,
            None,
            Some(MembershipState::Disabled),
            now(1_200),
        )
        .expect("disable");
        assert_eq!(
            session_revoked_at(&connection, &session_id).as_deref(),
            Some("1970-01-01T00:20:00Z"),
            "disabling a membership ends its open sessions"
        );

        // Re-enable and open a fresh session; removal ends it as well.
        patch_member(
            &mut connection,
            &admin_ctx,
            &target,
            None,
            Some(MembershipState::Active),
            now(1_300),
        )
        .expect("re-enable");
        let (_second_channel, second_session) =
            open_session(&connection, &org_id, &target, &device_id);
        delete_member(&mut connection, &admin_ctx, &target, now(1_400)).expect("remove");
        assert_eq!(
            session_revoked_at(&connection, &second_session).as_deref(),
            Some("1970-01-01T00:23:20Z"),
            "removing a membership ends its open sessions"
        );
    }

    #[test]
    fn bootstrap_creates_the_pinned_admin_once_and_is_idempotent() {
        let mut connection = migrated_connection();
        let seed_org = OrganisationSeed {
            id: Uuid::new_v4().to_string(),
            name: "Synthetic A".to_owned(),
            admin: "subject-1".to_owned(),
        };
        bootstrap(&mut connection, std::slice::from_ref(&seed_org), now(1_000)).expect("bootstrap");
        let account_id: String = connection
            .query_row(
                "SELECT account_id FROM accounts WHERE issuer = ?1 AND subject = 'subject-1'",
                params![ISSUER],
                |row| row.get(0),
            )
            .expect("account");
        let (role, kind, state): (String, String, String) = connection
            .query_row(
                "SELECT role, kind, state FROM org_memberships WHERE org_id = ?1",
                params![seed_org.id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("membership");
        assert_eq!(
            (role.as_str(), kind.as_str(), state.as_str()),
            ("admin", "human", "active")
        );
        assert_eq!(audit_count(&connection, &seed_org.id, "bootstrap_admin"), 1);

        bootstrap(&mut connection, std::slice::from_ref(&seed_org), now(2_000)).expect("second");
        assert_eq!(
            audit_count(&connection, &seed_org.id, "bootstrap_admin"),
            1,
            "an existing active human admin is never overwritten"
        );
        let memberships: i64 = connection
            .query_row(
                "SELECT count(*) FROM org_memberships WHERE org_id = ?1",
                params![seed_org.id],
                |row| row.get(0),
            )
            .expect("count");
        assert_eq!(memberships, 1);
        assert!(!account_id.is_empty());
    }

    #[test]
    fn bootstrap_restores_the_pinned_admin_when_every_human_admin_is_disabled_or_removed() {
        let mut connection = migrated_connection();
        let org_id = organisation(&connection, "Synthetic A");
        let account_id = account(&connection, "subject-1");
        membership(
            &connection,
            &org_id,
            &account_id,
            "admin",
            "human",
            "disabled",
        );
        let seed_org = OrganisationSeed {
            id: org_id.clone(),
            name: "Synthetic A".to_owned(),
            admin: "subject-1".to_owned(),
        };
        bootstrap(&mut connection, std::slice::from_ref(&seed_org), now(1_000)).expect("bootstrap");
        let (state, role): (String, String) = connection
            .query_row(
                "SELECT state, role FROM org_memberships WHERE org_id = ?1 AND account_id = ?2",
                params![org_id, account_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("membership");
        assert_eq!(state, "active");
        assert_eq!(role, "admin");
        assert_eq!(audit_count(&connection, &org_id, "bootstrap_admin"), 1);

        // A workload admin does not satisfy the guard, so bootstrap still runs.
        let workload = account(&connection, "workload-1");
        membership(
            &connection,
            &org_id,
            &workload,
            "admin",
            "workload",
            "active",
        );
        connection
            .execute(
                "UPDATE org_memberships SET state = 'removed' WHERE org_id = ?1 AND account_id = ?2",
                params![org_id, account_id],
            )
            .expect("remove admin");
        bootstrap(&mut connection, std::slice::from_ref(&seed_org), now(3_000)).expect("recover");
        assert_eq!(audit_count(&connection, &org_id, "bootstrap_admin"), 2);
    }

    #[test]
    fn the_last_active_human_admin_cannot_be_demoted_disabled_or_removed() {
        let mut connection = migrated_connection();
        let (org_id, account_id) = seed(&connection);
        let admin_ctx = admin(&org_id, &account_id);

        for patch in [
            patch_member(
                &mut connection,
                &admin_ctx,
                &account_id,
                Some(OrgRole::Member),
                None,
                now(1_100),
            ),
            patch_member(
                &mut connection,
                &admin_ctx,
                &account_id,
                None,
                Some(MembershipState::Disabled),
                now(1_100),
            ),
        ] {
            assert_eq!(patch.expect_err("last admin"), AuthError::LastAdmin);
        }
        assert_eq!(
            delete_member(&mut connection, &admin_ctx, &account_id, now(1_100))
                .expect_err("last admin"),
            AuthError::LastAdmin
        );
        let state: String = connection
            .query_row(
                "SELECT state FROM org_memberships WHERE org_id = ?1 AND account_id = ?2",
                params![org_id, account_id],
                |row| row.get(0),
            )
            .expect("state");
        assert_eq!(state, "active", "nothing changes on a refused mutation");
        assert_eq!(audit_count(&connection, &org_id, "role_change"), 0);
        assert_eq!(audit_count(&connection, &org_id, "member_disable"), 0);
        assert_eq!(audit_count(&connection, &org_id, "member_remove"), 0);
    }

    #[test]
    fn a_workload_admin_never_satisfies_the_last_admin_guard() {
        let mut connection = migrated_connection();
        let (org_id, account_id) = seed(&connection);
        let workload = account(&connection, "workload-1");
        membership(
            &connection,
            &org_id,
            &workload,
            "admin",
            "workload",
            "active",
        );
        let admin_ctx = admin(&org_id, &account_id);
        assert_eq!(
            patch_member(
                &mut connection,
                &admin_ctx,
                &account_id,
                Some(OrgRole::Member),
                None,
                now(1_100),
            )
            .expect_err("workload admin does not count"),
            AuthError::LastAdmin
        );
    }

    #[test]
    fn a_second_human_admin_allows_the_change_and_writes_audit() {
        let mut connection = migrated_connection();
        let (org_id, account_id) = seed(&connection);
        let admin_ctx = admin(&org_id, &account_id);
        let added = add_member(
            &mut connection,
            &admin_ctx,
            &AddMemberInput {
                role: OrgRole::Admin,
                kind: OrgKind::Human,
                target: AddMemberTarget::Name {
                    name: "subject-2".to_owned(),
                    returning: people::Returning::Ask,
                },
            },
            now(1_200),
        )
        .expect("add admin");
        assert_eq!(added.state, MembershipState::Active);
        assert_eq!(audit_count(&connection, &org_id, "member_add"), 1);

        let patched = patch_member(
            &mut connection,
            &admin_ctx,
            &account_id,
            Some(OrgRole::Member),
            None,
            now(1_300),
        )
        .expect("demote");
        assert_eq!(patched.role, OrgRole::Member);
        assert_eq!(audit_count(&connection, &org_id, "role_change"), 1);
    }

    /// The change waited for its turn while its computer was disconnected.
    #[test]
    fn a_disconnected_computer_changes_no_member() {
        let mut connection = migrated_connection();
        let (org_id, account_id) = seed(&connection);
        let other = account(&connection, "subject-2");
        let lost = device(&connection, &account_id, "lost");
        let context = AuthContext {
            device_id: lost.clone(),
            ..admin(&org_id, &account_id)
        };
        connection
            .execute(
                "UPDATE devices SET revoked_at = '2026-01-02T00:00:00Z' WHERE device_id = ?1",
                params![lost],
            )
            .expect("disconnect");
        let input = AddMemberInput {
            role: OrgRole::Admin,
            kind: OrgKind::Human,
            target: AddMemberTarget::AccountId(other),
        };
        let refused = add_member(&mut connection, &context, &input, now(1_200));
        assert_eq!(refused.err(), Some(AuthError::DeviceRevoked));
    }

    #[test]
    fn add_member_accepts_an_existing_account_or_creates_one_from_a_name() {
        let mut connection = migrated_connection();
        let (org_id, account_id) = seed(&connection);
        let admin_ctx = admin(&org_id, &account_id);
        let existing = account(&connection, "subject-2");

        let by_id = add_member(
            &mut connection,
            &admin_ctx,
            &AddMemberInput {
                role: OrgRole::Member,
                kind: OrgKind::Human,
                target: AddMemberTarget::AccountId(existing.clone()),
            },
            now(1_200),
        )
        .expect("by account id");
        assert_eq!(by_id.account_id, existing);

        let created = add_member(
            &mut connection,
            &admin_ctx,
            &AddMemberInput {
                role: OrgRole::Member,
                kind: OrgKind::Workload,
                target: AddMemberTarget::Name {
                    name: "subject-3".to_owned(),
                    returning: people::Returning::Ask,
                },
            },
            now(1_300),
        )
        .expect("by name");
        let created_account: String = connection
            .query_row(
                "SELECT account_id FROM accounts WHERE issuer = ?1 AND subject = 'subject-3'",
                params![ISSUER],
                |row| row.get(0),
            )
            .expect("created account");
        assert_eq!(created.account_id, created_account);

        assert_eq!(
            add_member(
                &mut connection,
                &admin_ctx,
                &AddMemberInput {
                    role: OrgRole::Member,
                    kind: OrgKind::Human,
                    target: AddMemberTarget::AccountId(existing),
                },
                now(1_400),
            )
            .expect_err("duplicate"),
            AuthError::MemberExists
        );
        assert_eq!(
            add_member(
                &mut connection,
                &admin_ctx,
                &AddMemberInput {
                    role: OrgRole::Member,
                    kind: OrgKind::Human,
                    target: AddMemberTarget::AccountId(Uuid::new_v4().to_string()),
                },
                now(1_500),
            )
            .expect_err("missing account"),
            AuthError::AccountNotFound
        );
    }

    #[test]
    fn a_concurrently_demoted_administrator_cannot_add_a_member() {
        let mut connection = migrated_connection();
        let (org_id, account_id) = seed(&connection);
        let target = account(&connection, "subject-2");
        connection
            .execute(
                "UPDATE org_memberships SET role = 'member'
                 WHERE org_id = ?1 AND account_id = ?2",
                params![org_id, account_id],
            )
            .expect("demote the caller");
        let stale_admin = admin(&org_id, &account_id);
        let input = AddMemberInput {
            role: OrgRole::Member,
            kind: OrgKind::Human,
            target: AddMemberTarget::AccountId(target.clone()),
        };
        assert_eq!(
            add_member(&mut connection, &stale_admin, &input, now(1_200))
                .expect_err("concurrent demotion"),
            AuthError::Forbidden
        );
        let memberships: i64 = connection
            .query_row(
                "SELECT count(*) FROM org_memberships WHERE org_id = ?1 AND account_id = ?2",
                params![org_id, target],
                |row| row.get(0),
            )
            .expect("membership count");
        assert_eq!(memberships, 0, "nothing was written");
    }

    #[test]
    fn a_non_admin_member_is_forbidden_and_a_cross_org_target_is_not_found() {
        let mut connection = migrated_connection();
        let (org_id, account_id) = seed(&connection);
        let other_org = organisation(&connection, "Synthetic B");
        let other_account = account(&connection, "subject-b");
        membership(
            &connection,
            &other_org,
            &other_account,
            "admin",
            "human",
            "active",
        );
        let plain_member = account(&connection, "subject-c");
        membership(
            &connection,
            &org_id,
            &plain_member,
            "member",
            "human",
            "active",
        );

        let member_ctx = member(&org_id, &plain_member);
        assert_eq!(
            list_members(&connection, &member_ctx, 200).expect_err("forbidden"),
            AuthError::Forbidden
        );
        assert_eq!(
            patch_member(
                &mut connection,
                &member_ctx,
                &account_id,
                Some(OrgRole::Member),
                None,
                now(1_200),
            )
            .expect_err("forbidden"),
            AuthError::Forbidden
        );

        let other_admin = admin(&other_org, &other_account);
        for result in [
            patch_member(
                &mut connection,
                &other_admin,
                &account_id,
                Some(OrgRole::Member),
                None,
                now(1_300),
            )
            .map(|_| ()),
            delete_member(&mut connection, &other_admin, &account_id, now(1_300)),
            revoke_device(
                &mut connection,
                &other_admin,
                &Uuid::new_v4().to_string(),
                now(1_300),
            ),
        ] {
            assert_eq!(result.expect_err("cross tenant"), AuthError::NotFound);
        }
    }

    #[test]
    fn member_listing_is_bounded_and_org_scoped() {
        let connection = migrated_connection();
        let (org_id, account_id) = seed(&connection);
        let other_org = organisation(&connection, "Synthetic B");
        let other_account = account(&connection, "subject-b");
        membership(
            &connection,
            &other_org,
            &other_account,
            "member",
            "human",
            "active",
        );
        let admin_ctx = admin(&org_id, &account_id);

        let members = list_members(&connection, &admin_ctx, 200).expect("list");
        assert_eq!(members.len(), 1);
        assert_eq!(members[0].account_id, account_id);
        assert_eq!(
            list_members(&connection, &admin_ctx, 0).expect_err("zero"),
            AuthError::InvalidRequest
        );
        assert_eq!(
            list_members(&connection, &admin_ctx, MAX_MEMBER_PAGE + 1).expect_err("too large"),
            AuthError::InvalidRequest
        );
    }

    #[test]
    fn device_grants_are_unique_per_device_and_org_and_reactivate() {
        let mut connection = migrated_connection();
        let (org_id, account_id) = seed(&connection);
        let device_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO devices
                 (device_id, account_id, hostname_label, created_at, updated_at, last_seen_at)
                 VALUES (?1, ?2, 'synthetic-host', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![device_id, account_id],
            )
            .expect("device");
        let admin_ctx = admin(&org_id, &account_id);
        let org = OrgContext {
            org_id: org_id.clone(),
            name: "Synthetic A".to_owned(),
            role: OrgRole::Admin,
            kind: OrgKind::Human,
        };
        let transaction = connection.transaction().expect("transaction");
        ensure_device_grant(
            &transaction,
            &device_id,
            &account_id,
            &org,
            "2026-01-01T00:00:00Z",
        )
        .expect("grant");
        transaction.commit().expect("commit");

        let (grant_id, state): (String, String) = connection
            .query_row(
                "SELECT grant_id, state FROM device_org_grants WHERE device_id = ?1 AND org_id = ?2",
                params![device_id, org_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("grant row");
        assert_eq!(state, "active");
        assert_eq!(audit_count(&connection, &org_id, "device_grant"), 1);

        // Re-issuing an active grant is a no-op and writes no audit row.
        let transaction = connection.transaction().expect("transaction");
        ensure_device_grant(
            &transaction,
            &device_id,
            &account_id,
            &org,
            "2026-01-01T00:01:00Z",
        )
        .expect("no-op");
        transaction.commit().expect("commit");
        assert_eq!(audit_count(&connection, &org_id, "device_grant"), 1);

        revoke_device(&mut connection, &admin_ctx, &device_id, now(1_200)).expect("revoke");
        let (state, revoked_at, revoked_by): (String, Option<String>, Option<String>) = connection
            .query_row(
                "SELECT state, revoked_at, revoked_by_account_id FROM device_org_grants
                 WHERE grant_id = ?1",
                params![grant_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("revoked row");
        assert_eq!(state, "revoked");
        assert!(revoked_at.is_some());
        assert_eq!(revoked_by.as_deref(), Some(account_id.as_str()));
        assert_eq!(audit_count(&connection, &org_id, "device_revoke"), 1);
        let target: Option<String> = connection
            .query_row(
                "SELECT target_account_id FROM org_audit WHERE action = 'device_revoke'",
                [],
                |row| row.get(0),
            )
            .expect("audit row");
        assert_eq!(
            target.as_deref(),
            Some(account_id.as_str()),
            "the owner sees it"
        );

        // Revoking again is idempotent and writes no second audit row.
        revoke_device(&mut connection, &admin_ctx, &device_id, now(1_300)).expect("idempotent");
        assert_eq!(audit_count(&connection, &org_id, "device_revoke"), 1);

        // Re-granting reactivates the same row.
        let transaction = connection.transaction().expect("transaction");
        ensure_device_grant(
            &transaction,
            &device_id,
            &account_id,
            &org,
            "2026-01-01T00:05:00Z",
        )
        .expect("regrant");
        transaction.commit().expect("commit");
        let (state, grant_id_again): (String, String) = connection
            .query_row(
                "SELECT state, grant_id FROM device_org_grants WHERE device_id = ?1 AND org_id = ?2",
                params![device_id, org_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("reactivated row");
        assert_eq!(state, "active");
        assert_eq!(grant_id_again, grant_id);
        assert_eq!(audit_count(&connection, &org_id, "device_grant"), 2);
    }

    #[test]
    fn two_concurrent_demotions_leave_exactly_one_active_human_admin() {
        use crate::server::db::{WRITER_QUEUE_CAPACITY, Writer};
        use crate::server::test_support::temp_database;
        use std::sync::atomic::AtomicBool;

        let (directory, _path, connection) = temp_database();
        let org_id = organisation(&connection, "Synthetic A");
        let first = account(&connection, "subject-1");
        let second = account(&connection, "subject-2");
        membership(&connection, &org_id, &first, "admin", "human", "active");
        membership(&connection, &org_id, &second, "admin", "human", "active");
        let writer = Writer::start(
            connection,
            WRITER_QUEUE_CAPACITY,
            Arc::new(AtomicBool::new(false)),
            Arc::new(FixedClock::at(1_000)),
            crate::server::config::LifecycleConfig::default(),
            None,
        )
        .expect("writer");
        let client = writer.client();
        let first_ctx = admin(&org_id, &first);
        let second_ctx = admin(&org_id, &second);

        let first_receiver = client
            .try_patch_member(first_ctx, second.clone(), Some(OrgRole::Member), None)
            .expect("queued");
        let second_receiver = client
            .try_patch_member(second_ctx, first.clone(), Some(OrgRole::Member), None)
            .expect("queued");
        let first_result = first_receiver.blocking_recv().expect("reply");
        let second_result = second_receiver.blocking_recv().expect("reply");
        let outcomes = [first_result, second_result];
        assert_eq!(
            outcomes.iter().filter(|result| result.is_ok()).count(),
            1,
            "exactly one demotion wins"
        );
        assert_eq!(
            outcomes
                .iter()
                .filter(|result| **result == Err(AuthError::LastAdmin))
                .count(),
            1,
            "the loser sees last_admin"
        );

        writer.shutdown(Duration::from_secs(5)).expect("shutdown");
        let connection = crate::server::db::open_reader(&_path).expect("reader");
        let admins: i64 = connection
            .query_row(
                "SELECT count(*) FROM org_memberships
                 WHERE org_id = ?1 AND role = 'admin' AND kind = 'human' AND state = 'active'",
                params![org_id],
                |row| row.get(0),
            )
            .expect("admin count");
        assert_eq!(admins, 1);
        drop(directory);
    }

    #[test]
    fn disabling_revokes_web_sessions_and_removed_members_cannot_be_patched() {
        let mut connection = migrated_connection();
        let org_id = organisation(&connection, "Synthetic");
        let admin_id = account(&connection, "admin");
        let member_id = account(&connection, "member");
        membership(&connection, &org_id, &admin_id, "admin", "human", "active");
        membership(
            &connection,
            &org_id,
            &member_id,
            "member",
            "human",
            "active",
        );
        let device_id = device(&connection, &member_id, "laptop");
        let now_text = "2026-01-01T00:00:00Z";
        connection
            .execute(
                "INSERT INTO web_sessions
                 (session_hash, csrf_hash, org_id, account_id, device_id, strong,
                  created_at, last_seen_at, expires_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6, ?6, '2099-01-01T00:00:00Z')",
                params![
                    &[1u8; 32][..],
                    &[2u8; 32][..],
                    &org_id,
                    &member_id,
                    &device_id,
                    now_text
                ],
            )
            .expect("web session");
        let admin_ctx = admin(&org_id, &admin_id);
        patch_member(
            &mut connection,
            &admin_ctx,
            &member_id,
            None,
            Some(MembershipState::Disabled),
            SystemTime::UNIX_EPOCH + Duration::from_secs(1_767_225_601),
        )
        .expect("disable");
        let revoked_at: Option<String> = connection
            .query_row(
                "SELECT revoked_at FROM web_sessions WHERE session_hash = ?1",
                params![&[1u8; 32][..]],
                |row| row.get(0),
            )
            .expect("row");
        assert!(revoked_at.is_some(), "disabling must revoke web_sessions");

        // Remove the member, then verify patch_member refuses mutating or un-removing them.
        delete_member(
            &mut connection,
            &admin_ctx,
            &member_id,
            SystemTime::UNIX_EPOCH + Duration::from_secs(1_767_225_602),
        )
        .expect("remove");
        let res = patch_member(
            &mut connection,
            &admin_ctx,
            &member_id,
            None,
            Some(MembershipState::Active),
            SystemTime::UNIX_EPOCH + Duration::from_secs(1_767_225_603),
        );
        assert_eq!(res.err(), Some(AuthError::NotFound));
    }

    #[test]
    fn cycle46_revoke_account_uses_device_indexes() {
        let connection = migrated_connection();
        let plan = |sql: &str| -> String {
            let mut stmt = connection
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .expect("prepare");
            stmt.query_map(params!["2026-01-01T00:00:00Z", "acc-1", "org-1"], |row| {
                row.get::<_, String>(3)
            })
            .expect("query plan")
            .map(|r| r.expect("row"))
            .collect::<Vec<_>>()
            .join("\n")
        };

        let p_refresh = plan(REVOKE_ACCOUNT_REFRESH_SQL);
        assert!(
            p_refresh.contains("refresh_by_device")
                && p_refresh.contains("devices_by_account")
                && !p_refresh.contains("SCAN refresh_credentials"),
            "REVOKE_ACCOUNT_REFRESH_SQL must use refresh_by_device + devices_by_account, got:\n{p_refresh}"
        );
        let p_access = plan(REVOKE_ACCOUNT_ACCESS_SQL);
        assert!(
            p_access.contains("access_by_device")
                && p_access.contains("devices_by_account")
                && !p_access.contains("SCAN access_tokens"),
            "REVOKE_ACCOUNT_ACCESS_SQL must use access_by_device + devices_by_account, got:\n{p_access}"
        );
        let p_keys = plan(REVOKE_ACCOUNT_SCRIPT_KEYS_SQL);
        assert!(
            p_keys.contains("script_keys_by_device")
                && p_keys.contains("devices_by_account")
                && !p_keys.contains("SCAN script_keys"),
            "REVOKE_ACCOUNT_SCRIPT_KEYS_SQL must use script_keys_by_device + devices_by_account, got:\n{p_keys}"
        );
    }

    #[test]
    fn cycle47_revoke_account_grants_uses_device_index() {
        let connection = migrated_connection();
        let mut stmt = connection
            .prepare(&format!("EXPLAIN QUERY PLAN {REVOKE_ACCOUNT_GRANTS_SQL}"))
            .expect("prepare");
        let plan = stmt
            .query_map(
                params!["2026-01-01T00:00:00Z", "actor-1", "acc-1", "org-1"],
                |row| row.get::<_, String>(3),
            )
            .expect("plan")
            .map(|r| r.expect("row"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            plan.contains("devices_by_account")
                && !plan.contains("device_org_grants_by_org")
                && !plan.contains("SCAN device_org_grants"),
            "REVOKE_ACCOUNT_GRANTS_SQL must drive via devices_by_account:\n{plan}"
        );
    }

    #[test]
    fn cycle48_session_revocation_claims_and_leases_use_device_indexes() {
        let connection = migrated_connection();
        let plan_of = |sql: &str| {
            let mut stmt = connection
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .expect("prepare");
            stmt.query_map(params!["org-1", "id-1"], |row| row.get::<_, String>(3))
                .expect("plan")
                .map(|r| r.expect("row"))
                .collect::<Vec<_>>()
                .join("\n")
        };

        let leases_dev = plan_of(coordination::END_LEASES_FOR_DEVICE_SQL);
        assert!(
            leases_dev.contains("coordinator_leases_active_by_device")
                && !leases_dev.contains("SCAN coordinator_leases"),
            "END_LEASES_FOR_DEVICE_SQL must use coordinator_leases_active_by_device:\n{leases_dev}"
        );

        let leases_acc = plan_of(coordination::END_LEASES_FOR_ACCOUNT_SQL);
        assert!(
            leases_acc.contains("coordinator_leases_active_by_device")
                && leases_acc.contains("devices_by_account")
                && !leases_acc.contains("SCAN coordinator_leases"),
            "END_LEASES_FOR_ACCOUNT_SQL must use coordinator_leases_active_by_device + devices_by_account:\n{leases_acc}"
        );

        let claims_dev = plan_of(&format!(
            "SELECT c.channel_id, c.lease_id FROM claims c
             JOIN agent_sessions s ON s.session_id = c.session_id
             WHERE c.state = 'active' AND {DEVICE_CLOSED_CLAIMS_FILTER}
               AND (s.ended_at IS NOT NULL OR s.revoked_at IS NOT NULL)"
        ));
        assert!(
            claims_dev.contains("claims_active_by_device")
                && !claims_dev.contains("SCAN c")
                && !claims_dev.contains("claims_one_active"),
            "device claim cleanup must use claims_active_by_device:\n{claims_dev}"
        );

        let claims_acc = plan_of(&format!(
            "SELECT c.channel_id, c.lease_id FROM claims c
             JOIN agent_sessions s ON s.session_id = c.session_id
             WHERE c.state = 'active' AND {ACCOUNT_CLOSED_CLAIMS_FILTER}
               AND (s.ended_at IS NOT NULL OR s.revoked_at IS NOT NULL)"
        ));
        assert!(
            claims_acc.contains("claims_active_by_device")
                && claims_acc.contains("devices_by_account")
                && !claims_acc.contains("SCAN c")
                && !claims_acc.contains("claims_one_active"),
            "account claim cleanup must use claims_active_by_device + devices_by_account:\n{claims_acc}"
        );
    }
}
