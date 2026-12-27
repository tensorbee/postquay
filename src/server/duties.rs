//! Named project duties with their own holder and revision (F-035).
//!
//! A duty is a durable, scoped responsibility such as release reviewer or
//! build lead. Its name is bounded, free of control characters, and unique
//! among active duties per channel after NFC and Unicode lowercase folding.
//! Creation is admin-only (a channel admin or an organisation admin) and
//! audited in `mutation_receipts` as kind `duty`. A later story moves the duty;
//! this module only creates it at revision 1 with an optional active holder.

use crate::server::context::AuthContext;
use crate::server::coordination::{
    caller_is_admin, digest, resolve_open_channel, stored_receipt, write_receipt,
};
use crate::server::error::AuthError;
use crate::server::events::rfc3339_utc;
use crate::server::membership::require_active_member;
#[cfg(test)]
use rusqlite::OptionalExtension;
use rusqlite::{Connection, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::time::SystemTime;
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

/// The receipt kind for a duty creation.
pub const KIND_DUTY: &str = "duty";

/// The maximum duty name length in Unicode scalar values.
pub const MAX_DUTY_NAME_CHARS: usize = 64;

/// The first revision of a freshly created duty.
pub const INITIAL_REVISION: i64 = 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DutyInput {
    pub channel_id: String,
    pub operation_id: String,
    pub name: String,
    pub holder_agent_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DutyOutcome {
    pub duty_id: String,
    pub revision: i64,
    #[serde(default)]
    pub replayed: bool,
}

fn is_uuid(value: &str) -> bool {
    Uuid::parse_str(value).is_ok()
}

/// NFC plus Unicode lowercase folding, the collision key for active duties.
pub fn folded(name: &str) -> String {
    name.nfc().collect::<String>().to_lowercase()
}

/// Validate a duty name: 1 to 64 characters, no control characters. The folded
/// key must stay within the same bound so a name that grows under folding is
/// refused rather than stored with a key that cannot match.
pub fn validate_name(name: &str) -> Result<(String, String), AuthError> {
    let chars = name.chars().count();
    if !(1..=MAX_DUTY_NAME_CHARS).contains(&chars) || name.chars().any(char::is_control) {
        return Err(AuthError::InvalidDutyName);
    }
    let key = folded(name);
    if !(1..=MAX_DUTY_NAME_CHARS).contains(&key.chars().count()) {
        return Err(AuthError::InvalidDutyName);
    }
    Ok((name.to_owned(), key))
}

pub fn validate_input(input: &DutyInput) -> Result<(), AuthError> {
    if !is_uuid(&input.channel_id) || !is_uuid(&input.operation_id) {
        return Err(AuthError::InvalidPayload);
    }
    if input
        .holder_agent_id
        .as_deref()
        .is_some_and(|holder| !is_uuid(holder))
    {
        return Err(AuthError::InvalidPayload);
    }
    validate_name(&input.name)?;
    Ok(())
}

fn duty_digest(input: &DutyInput, name_key: &str) -> String {
    digest(&[
        &input.channel_id,
        name_key,
        input.holder_agent_id.as_deref().unwrap_or(""),
    ])
}

fn is_unique_violation(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(_, Some(message)) if message.contains("UNIQUE")
    )
}

/// Create one named duty. Admin-only; the holder, when given, must be an active
/// member. A duplicate active folded name is `duty_exists` and writes nothing.
pub fn create(
    connection: &mut Connection,
    context: &AuthContext,
    input: &DutyInput,
    now: SystemTime,
) -> Result<DutyOutcome, AuthError> {
    validate_input(input)?;
    let (name, name_key) = validate_name(&input.name)?;
    let now_text = rfc3339_utc(now);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;
    require_active_member(&transaction, context)?;
    let channel = resolve_open_channel(&transaction, context, &input.channel_id)?;
    if !caller_is_admin(&transaction, context, &channel.channel_id)? {
        return Err(AuthError::Forbidden);
    }

    let expected_digest = duty_digest(input, &name_key);
    if let Some(result_json) = stored_receipt(
        &transaction,
        &channel.channel_id,
        &context.account_id,
        &input.operation_id,
        &expected_digest,
    )? {
        let mut outcome: DutyOutcome =
            serde_json::from_str(&result_json).map_err(|_| AuthError::Internal)?;
        outcome.replayed = true;
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Ok(outcome);
    }

    let duplicate: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM named_duties
             WHERE channel_id = ?1 AND name_key = ?2 AND state = 'active')",
            params![channel.channel_id, name_key],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    if duplicate {
        return Err(AuthError::DutyExists);
    }

    if let Some(holder) = input.holder_agent_id.as_deref() {
        let active: bool = transaction
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM channel_memberships m
                 JOIN channel_agents a ON a.agent_id = m.agent_id AND a.state = 'active'
                 WHERE m.channel_id = ?1 AND m.agent_id = ?2 AND m.state = 'active')",
                params![channel.channel_id, holder],
                |row| row.get(0),
            )
            .map_err(|_| AuthError::Internal)?;
        if !active {
            return Err(AuthError::SuccessorRevoked);
        }
    }

    let duty_id = Uuid::new_v4().to_string();
    transaction
        .execute(
            "INSERT INTO named_duties
             (channel_id, duty_id, name, name_key, holder_agent_id, revision, state,
              created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'active', ?7, ?7)",
            params![
                channel.channel_id,
                duty_id,
                name,
                name_key,
                input.holder_agent_id,
                INITIAL_REVISION,
                now_text
            ],
        )
        .map_err(|error| {
            if is_unique_violation(&error) {
                AuthError::DutyExists
            } else {
                AuthError::Internal
            }
        })?;

    let outcome = DutyOutcome {
        duty_id: duty_id.clone(),
        revision: INITIAL_REVISION,
        replayed: false,
    };
    write_receipt(
        &transaction,
        &channel.channel_id,
        &context.account_id,
        None,
        &input.operation_id,
        &expected_digest,
        KIND_DUTY,
        &json!({"duty_id": duty_id, "revision": INITIAL_REVISION}),
        &now_text,
    )?;
    transaction.commit().map_err(|_| AuthError::Internal)?;
    Ok(outcome)
}

/// Read one active duty in a channel. `None` means unknown or retired.
#[cfg(test)]
pub fn active_duty(
    connection: &Connection,
    channel_id: &str,
    duty_id: &str,
) -> Result<Option<(String, Option<String>, i64)>, AuthError> {
    connection
        .query_row(
            "SELECT name, holder_agent_id, revision FROM named_duties
             WHERE channel_id = ?1 AND duty_id = ?2 AND state = 'active'",
            params![channel_id, duty_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|_| AuthError::Internal)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::Clock;
    use crate::server::context::{OrgContext, OrgKind, OrgRole};
    use crate::server::coordination::coordination_view;
    use crate::server::membership;
    use crate::server::membership::{ChannelVisibility, CreateChannelInput, HistoryPolicy};
    use crate::server::sessions::{self, CreateSessionInput};
    use crate::server::test_support::{FixedClock, migrated_connection};

    const ISSUER: &str = "https://id.example.test";
    const T0: u64 = 1_000_000;

    struct Fixture {
        admin: AuthContext,
        member: AuthContext,
        channel_id: String,
        admin_agent: String,
        member_agent: String,
        member_session: String,
    }

    fn organisation(connection: &Connection) -> String {
        let org_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO organisations (org_id, name, created_at)
                 VALUES (?1, 'Synthetic', '2026-01-01T00:00:00Z')",
                params![org_id],
            )
            .expect("organisation");
        org_id
    }

    fn account(connection: &Connection, subject: &str, username: &str) -> String {
        let account_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO accounts (account_id, issuer, subject, username, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![account_id, ISSUER, subject, username],
            )
            .expect("account");
        account_id
    }

    fn device(connection: &Connection, account_id: &str) -> String {
        let device_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO devices
                 (device_id, account_id, hostname_label, created_at, updated_at, last_seen_at)
                 VALUES (?1, ?2, 'synthetic', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z',
                         '2026-01-01T00:00:00Z')",
                params![device_id, account_id],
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

    fn org_membership(connection: &Connection, org_id: &str, account_id: &str, role: OrgRole) {
        connection
            .execute(
                "INSERT INTO org_memberships
                 (org_id, account_id, role, kind, state, created_at, updated_at)
                 VALUES (?1, ?2, ?3, 'human', 'active', '2026-01-01T00:00:00Z',
                         '2026-01-01T00:00:00Z')",
                params![org_id, account_id, role.as_str()],
            )
            .expect("org membership");
    }

    fn context(org_id: &str, account_id: &str, device_id: &str, role: OrgRole) -> AuthContext {
        AuthContext {
            account_id: account_id.to_owned(),
            device_id: device_id.to_owned(),
            credential_id: Uuid::new_v4().to_string(),
            token_hash: None,
            expires_at: "2026-01-01T00:15:00Z".to_owned(),
            org: OrgContext {
                org_id: org_id.to_owned(),
                name: "Synthetic".to_owned(),
                role,
                kind: OrgKind::Human,
            },
        }
    }

    fn add_member_agent(
        connection: &Connection,
        channel_id: &str,
        account_id: &str,
        device_id: &str,
        name: &str,
    ) -> String {
        let agent_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO channel_agents (agent_id, channel_id, account_id, state, created_at)
                 VALUES (?1, ?2, ?3, 'active', '2026-01-01T00:00:00Z')",
                params![agent_id, channel_id, account_id],
            )
            .expect("agent");
        connection
            .execute(
                "INSERT INTO channel_agent_names (channel_id, name, agent_id, retired_at)
                 VALUES (?1, ?2, ?3, NULL)",
                params![channel_id, name, agent_id],
            )
            .expect("name");
        connection
            .execute(
                "INSERT INTO channel_memberships
                 (channel_id, agent_id, account_id, device_id, role, visible_from_seq, state,
                  joined_at)
                 VALUES (?1, ?2, ?3, ?4, 'member', 1, 'active', '2026-01-01T00:00:00Z')",
                params![channel_id, agent_id, account_id, device_id],
            )
            .expect("membership");
        agent_id
    }

    fn fixture(connection: &mut Connection) -> Fixture {
        let org_id = organisation(connection);
        let admin_account = account(connection, "subject-admin", "alex");
        let admin_device = device(connection, &admin_account);
        grant(connection, &admin_device, &org_id, &admin_account);
        org_membership(connection, &org_id, &admin_account, OrgRole::Admin);
        let member_account = account(connection, "subject-member", "sam");
        let member_device = device(connection, &member_account);
        grant(connection, &member_device, &org_id, &member_account);
        org_membership(connection, &org_id, &member_account, OrgRole::Member);
        let admin = context(&org_id, &admin_account, &admin_device, OrgRole::Admin);
        let member = context(&org_id, &member_account, &member_device, OrgRole::Member);
        let created = membership::create_channel(
            connection,
            &admin,
            &CreateChannelInput {
                join_existing: false,
                name: "infra".to_owned(),
                display_name: None,
                visibility: ChannelVisibility::Private,
                history_policy: HistoryPolicy::FromJoin,
                agent_name: "infra".to_owned(),
                operation_id: None,
            },
            FixedClock::at(T0).now(),
        )
        .expect("channel");
        let channel_id = created.channel.channel_id;
        let member_agent = add_member_agent(
            connection,
            &channel_id,
            &member_account,
            &member_device,
            "sam",
        );
        let member_session = sessions::create_session(
            connection,
            &member,
            &CreateSessionInput {
                channel_id: channel_id.clone(),
                agent_id: member_agent.clone(),
                tool_label: None,
            },
            FixedClock::at(T0).now(),
        )
        .expect("member session");
        Fixture {
            admin,
            member,
            channel_id,
            admin_agent: created.agent_id,
            member_agent,
            member_session: member_session.session_id,
        }
    }

    fn input(fixture: &Fixture, name: &str, holder: Option<&str>) -> DutyInput {
        DutyInput {
            channel_id: fixture.channel_id.clone(),
            operation_id: Uuid::new_v4().to_string(),
            name: name.to_owned(),
            holder_agent_id: holder.map(str::to_owned),
        }
    }

    #[test]
    fn creates_an_active_duty_at_revision_one() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let created = create(
            &mut connection,
            &fixture.admin,
            &input(&fixture, "Release reviewer", Some(&fixture.member_agent)),
            FixedClock::at(T0 + 10).now(),
        )
        .expect("created");
        assert_eq!(created.revision, 1);
        let row = active_duty(&connection, &fixture.channel_id, &created.duty_id)
            .expect("duty")
            .expect("active");
        assert_eq!(row.0, "Release reviewer");
        assert_eq!(row.1.as_deref(), Some(fixture.member_agent.as_str()));
        assert_eq!(row.2, 1);
    }

    #[test]
    fn refuses_a_duplicate_active_name_after_folding() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        create(
            &mut connection,
            &fixture.admin,
            &input(&fixture, "Caf\u{e9} lead", None),
            FixedClock::at(T0 + 10).now(),
        )
        .expect("first");
        let duplicate = create(
            &mut connection,
            &fixture.admin,
            &input(&fixture, "CAFE\u{301} LEAD", None),
            FixedClock::at(T0 + 11).now(),
        )
        .expect_err("duplicate");
        assert_eq!(duplicate, AuthError::DutyExists);
        let count: i64 = connection
            .query_row(
                "SELECT count(*) FROM named_duties WHERE channel_id = ?1",
                params![fixture.channel_id],
                |row| row.get(0),
            )
            .expect("count");
        assert_eq!(count, 1);
    }

    #[test]
    fn refuses_a_non_admin_and_an_inactive_holder() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        assert_eq!(
            create(
                &mut connection,
                &fixture.member,
                &input(&fixture, "build lead", None),
                FixedClock::at(T0 + 10).now(),
            )
            .expect_err("member"),
            AuthError::Forbidden
        );
        assert_eq!(
            create(
                &mut connection,
                &fixture.admin,
                &input(&fixture, "build lead", Some(&Uuid::new_v4().to_string())),
                FixedClock::at(T0 + 10).now(),
            )
            .expect_err("inactive holder"),
            AuthError::SuccessorRevoked
        );
    }

    #[test]
    fn validates_names_and_replays_the_receipt() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        for name in ["", &"x".repeat(65), "bad\u{7}name"] {
            assert_eq!(
                create(
                    &mut connection,
                    &fixture.admin,
                    &input(&fixture, name, None),
                    FixedClock::at(T0 + 10).now(),
                )
                .expect_err("invalid name"),
                AuthError::InvalidDutyName
            );
        }
        let first = input(&fixture, "build lead", None);
        let created = create(
            &mut connection,
            &fixture.admin,
            &first,
            FixedClock::at(T0 + 10).now(),
        )
        .expect("created");
        let mut replay = first.clone();
        replay.operation_id = first.operation_id.clone();
        let replayed = create(
            &mut connection,
            &fixture.admin,
            &replay,
            FixedClock::at(T0 + 11).now(),
        )
        .expect("replay");
        assert!(replayed.replayed);
        assert_eq!(replayed.duty_id, created.duty_id);
        let changed = DutyInput {
            channel_id: first.channel_id.clone(),
            operation_id: first.operation_id.clone(),
            name: "other lead".to_owned(),
            holder_agent_id: None,
        };
        assert_eq!(
            create(
                &mut connection,
                &fixture.admin,
                &changed,
                FixedClock::at(T0 + 12).now(),
            )
            .expect_err("conflict"),
            AuthError::OperationConflict
        );
    }

    #[test]
    fn the_read_view_lists_active_duties_without_reasons() {
        let mut connection = migrated_connection();
        let fixture = fixture(&mut connection);
        let created = create(
            &mut connection,
            &fixture.admin,
            &input(&fixture, "build lead", Some(&fixture.member_agent)),
            FixedClock::at(T0 + 10).now(),
        )
        .expect("created");
        let view = coordination_view(
            &connection,
            &fixture.member,
            &fixture.channel_id,
            FixedClock::at(T0 + 11).now(),
        )
        .expect("view");
        let duties = view["duties"].as_array().expect("duties");
        assert_eq!(duties.len(), 1);
        assert_eq!(
            duties[0]["duty_id"].as_str(),
            Some(created.duty_id.as_str())
        );
        assert_eq!(duties[0]["name"].as_str(), Some("build lead"));
        assert_eq!(duties[0]["revision"].as_i64(), Some(1));
        assert_eq!(
            duties[0]["holder_agent_id"].as_str(),
            Some(fixture.member_agent.as_str())
        );
        let _ = (&fixture.admin_agent, &fixture.member_session);
    }
}
