//! Channel roster: one row per open agent session (F-064).
//!
//! Rows are keyed by the token organisation and a channel the caller may read,
//! so another organisation's channel, agent or session is the uniform 404. The
//! roster carries only identity fields already approved for display; local
//! workspace paths and binding counts come from the client's journal, never
//! from the server. A colliding agent name gains a short device suffix while
//! full IDs stay in the JSON.

use crate::server::context::AuthContext;
use crate::server::error::AuthError;
use crate::server::is_uuid;
use crate::server::membership;
use crate::server::sessions::{self, SessionStatus, device_suffix, display_label};
use rusqlite::{Connection, params};
use std::time::SystemTime;

/// Display caps for untrusted labels.
pub const MAX_AGENT_DISPLAY: usize = 32;
pub const MAX_USERNAME_DISPLAY: usize = 32;
pub const MAX_HOSTNAME_DISPLAY: usize = 64;
/// This many sessions fit in one response of the client.
pub const MAX_SESSIONS: usize = 1000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RosterRow {
    pub agent_id: String,
    /// Current agent short name, without the collision suffix.
    pub name: String,
    /// Display form: `name` plus ` · <device suffix>` on a collision.
    pub agent: String,
    pub kind: String,
    pub account_id: String,
    pub username: String,
    pub hostname: String,
    pub device_id: String,
    pub session_id: String,
    pub tool: Option<String>,
    pub status: SessionStatus,
    pub last_seen: String,
    pub retired: bool,
}

struct RawRow {
    agent_id: String,
    name: String,
    agent_state: String,
    account_id: String,
    username: Option<String>,
    hostname: String,
    device_id: String,
    session_id: String,
    tool: Option<String>,
    last_seen: String,
    ended_at: Option<String>,
    revoked_at: Option<String>,
    device_revoked_at: Option<String>,
    kind: Option<String>,
    grant_active: bool,
    membership_active: bool,
}

/// One row per open session in a channel the caller can read. Ended and revoked
/// session rows stay as history but are omitted by default.
#[cfg(test)]
pub fn roster(
    connection: &Connection,
    context: &AuthContext,
    channel_id: &str,
    now: SystemTime,
) -> Result<Vec<RosterRow>, AuthError> {
    Ok(roster_part(connection, context, channel_id, now, MAX_SESSIONS)?.0)
}

/// The newest `limit` sessions, and whether there are more.
pub fn roster_part(
    connection: &Connection,
    context: &AuthContext,
    channel_id: &str,
    now: SystemTime,
    limit: usize,
) -> Result<(Vec<RosterRow>, bool), AuthError> {
    if !is_uuid(channel_id) {
        return Err(AuthError::NotFound);
    }
    let channel = membership::resolve_channel(connection, &context.org.org_id, channel_id)?
        .ok_or(AuthError::NotFound)?;
    // F-040: an archived channel stays readable by authorised members, so the
    // frozen roster remains visible; the phase gates writes, not reads.
    membership::require_channel_member_read(connection, context, &channel.channel_id)?;

    let mut statement = connection
        .prepare(
            "SELECT s.agent_id, n.name, a.state, s.account_id, ac.username,
                    s.hostname_label, s.device_id, s.session_id, s.tool_label,
                    s.last_seen, s.ended_at, s.revoked_at, d.revoked_at,
                    om.kind,
                    EXISTS(SELECT 1 FROM device_org_grants g
                           WHERE g.device_id = s.device_id AND g.org_id = s.org_id
                             AND g.account_id = s.account_id AND g.state = 'active')
                        AS grant_active,
                    COALESCE(om.state = 'active', 0) AS membership_active
             FROM agent_sessions s
             JOIN channel_agents a ON a.agent_id = s.agent_id
             JOIN channel_agent_names n
                 ON n.agent_id = a.agent_id AND n.channel_id = a.channel_id
                AND n.retired_at IS NULL
             JOIN accounts ac ON ac.account_id = s.account_id
             JOIN devices d ON d.device_id = s.device_id
             LEFT JOIN org_memberships om
                 ON om.org_id = s.org_id AND om.account_id = s.account_id
             WHERE s.channel_id = ?1 AND s.org_id = ?2
               AND s.ended_at IS NULL AND s.revoked_at IS NULL
             ORDER BY s.last_seen DESC, s.session_id LIMIT ?3",
        )
        .map_err(|_| AuthError::Internal)?;
    let mut rows = statement
        .query_map(
            params![channel.channel_id, context.org.org_id, limit as i64 + 1],
            |row| {
                Ok(RawRow {
                    agent_id: row.get(0)?,
                    name: row.get(1)?,
                    agent_state: row.get(2)?,
                    account_id: row.get(3)?,
                    username: row.get(4)?,
                    hostname: row.get(5)?,
                    device_id: row.get(6)?,
                    session_id: row.get(7)?,
                    tool: row.get(8)?,
                    last_seen: row.get(9)?,
                    ended_at: row.get(10)?,
                    revoked_at: row.get(11)?,
                    device_revoked_at: row.get(12)?,
                    kind: row.get(13)?,
                    grant_active: row.get(14)?,
                    membership_active: row.get(15)?,
                })
            },
        )
        .map_err(|_| AuthError::Internal)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| AuthError::Internal)?;

    let truncated = rows.len() > limit;
    rows.truncate(limit);
    rows.sort_by(|a, b| {
        (&a.name, &a.device_id, &a.session_id).cmp(&(&b.name, &b.device_id, &b.session_id))
    });

    let mut name_counts: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    for row in &rows {
        *name_counts.entry(row.name.clone()).or_default() += 1;
    }

    let mut roster = Vec::with_capacity(rows.len());
    for row in rows {
        let collides = name_counts.get(&row.name).copied().unwrap_or(0) > 1;
        let name = display_label(&row.name, MAX_AGENT_DISPLAY);
        let agent = if collides {
            format!("{name} · {}", device_suffix(&row.device_id))
        } else {
            name.clone()
        };
        let status = if row.grant_active && row.membership_active {
            sessions::status_at(
                now,
                &row.last_seen,
                row.ended_at.as_deref(),
                row.revoked_at.as_deref(),
                row.device_revoked_at.as_deref(),
            )
        } else {
            // A revoked device grant or a disabled/removed organisation
            // membership is never live, whatever the last heartbeat said.
            SessionStatus::Offline
        };
        roster.push(RosterRow {
            agent_id: row.agent_id,
            name,
            agent,
            kind: row.kind.unwrap_or_else(|| "unknown".to_owned()),
            account_id: row.account_id,
            username: row
                .username
                .map(|username| display_label(&username, MAX_USERNAME_DISPLAY))
                .unwrap_or_else(|| "unknown".to_owned()),
            hostname: display_label(&row.hostname, MAX_HOSTNAME_DISPLAY),
            device_id: row.device_id,
            session_id: row.session_id,
            tool: row.tool.map(|tool| display_label(&tool, MAX_AGENT_DISPLAY)),
            status,
            last_seen: row.last_seen,
            retired: row.agent_state == "retired",
        });
    }
    Ok((roster, truncated))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::Clock;
    use crate::server::context::{OrgContext, OrgKind, OrgRole};
    use crate::server::events::rfc3339_utc;
    use crate::server::membership::{
        ChannelVisibility, CreateChannelInput, HistoryPolicy, create_channel,
    };
    use crate::server::test_support::FixedClock;
    use rusqlite::Connection;
    use uuid::Uuid;

    const ISSUER: &str = "https://id.example.test";
    const T0: u64 = 1_000_000;

    struct Fixture {
        org_id: String,
        channel_id: String,
        admin: AuthContext,
        admin_agent: String,
        member: AuthContext,
        admin_session: String,
        member_session: String,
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

    fn device(connection: &Connection, account_id: &str, label: &str) -> String {
        let device_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO devices
                 (device_id, account_id, hostname_label, created_at, updated_at, last_seen_at)
                 VALUES (?1, ?2, ?3, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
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

    fn org_membership(
        connection: &Connection,
        org_id: &str,
        account_id: &str,
        role: OrgRole,
        kind: OrgKind,
    ) {
        connection
            .execute(
                "INSERT INTO org_memberships
                 (org_id, account_id, role, kind, state, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 'active', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![org_id, account_id, role.as_str(), kind.as_str()],
            )
            .expect("org membership");
    }

    fn context(
        org_id: &str,
        account_id: &str,
        device_id: &str,
        role: OrgRole,
        kind: OrgKind,
    ) -> AuthContext {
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
                kind,
            },
        }
    }

    fn add_agent(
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
                 (channel_id, agent_id, account_id, device_id, role, visible_from_seq, state, joined_at)
                 VALUES (?1, ?2, ?3, ?4, 'member', 1, 'active', '2026-01-01T00:00:00Z')",
                params![channel_id, agent_id, account_id, device_id],
            )
            .expect("membership");
        agent_id
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_session(
        connection: &Connection,
        org_id: &str,
        channel_id: &str,
        agent_id: &str,
        account_id: &str,
        device_id: &str,
        hostname: &str,
        tool: Option<&str>,
        last_seen: &str,
    ) -> String {
        let session_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO agent_sessions
                 (session_id, org_id, channel_id, agent_id, account_id, device_id,
                  hostname_label, tool_label, started_at, last_seen)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)",
                params![
                    session_id, org_id, channel_id, agent_id, account_id, device_id, hostname,
                    tool, last_seen
                ],
            )
            .expect("session");
        session_id
    }

    fn fixture(connection: &mut Connection) -> Fixture {
        let org_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO organisations (org_id, name, created_at) VALUES (?1, 'Synthetic A', '2026-01-01T00:00:00Z')",
                params![org_id],
            )
            .expect("organisation");
        let admin_account = account(connection, "subject-admin", "alex");
        let admin_device = device(connection, &admin_account, "dev-admin");
        grant(connection, &admin_device, &org_id, &admin_account);
        org_membership(
            connection,
            &org_id,
            &admin_account,
            OrgRole::Admin,
            OrgKind::Human,
        );
        let member_account = account(connection, "subject-member", "sam");
        let member_device = device(connection, &member_account, "dev-member");
        grant(connection, &member_device, &org_id, &member_account);
        org_membership(
            connection,
            &org_id,
            &member_account,
            OrgRole::Member,
            OrgKind::Workload,
        );
        let admin = context(
            &org_id,
            &admin_account,
            &admin_device,
            OrgRole::Admin,
            OrgKind::Human,
        );
        let member = context(
            &org_id,
            &member_account,
            &member_device,
            OrgRole::Member,
            OrgKind::Workload,
        );
        let created = create_channel(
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
        let member_agent = add_agent(
            connection,
            &channel_id,
            &member_account,
            &member_device,
            "sam",
        );
        let last_seen = rfc3339_utc(FixedClock::at(T0).now());
        let admin_session = insert_session(
            connection,
            &org_id,
            &channel_id,
            &created.agent_id,
            &admin_account,
            &admin_device,
            "dev-admin",
            Some("codex"),
            &last_seen,
        );
        let member_session = insert_session(
            connection,
            &org_id,
            &channel_id,
            &member_agent,
            &member_account,
            &member_device,
            "dev-member",
            None,
            &last_seen,
        );
        Fixture {
            org_id,
            channel_id,
            admin,
            admin_agent: created.agent_id,
            member,
            admin_session,
            member_session,
        }
    }

    #[test]
    fn lists_one_row_per_open_session_with_identity_and_kind() {
        let mut connection = crate::server::test_support::migrated_connection();
        let fixture = fixture(&mut connection);
        let rows = roster(
            &connection,
            &fixture.admin,
            &fixture.channel_id,
            FixedClock::at(T0).now(),
        )
        .expect("roster");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].name, "infra");
        assert_eq!(rows[0].agent, "infra");
        assert_eq!(rows[0].username, "alex");
        assert_eq!(rows[0].hostname, "dev-admin");
        assert_eq!(rows[0].session_id, fixture.admin_session);
        assert_eq!(rows[0].tool.as_deref(), Some("codex"));
        assert_eq!(rows[0].kind, "human");
        assert_eq!(rows[0].status, SessionStatus::Active);
        assert_eq!(rows[1].kind, "workload");
        assert_eq!(rows[1].username, "sam");
        assert_eq!(rows[1].session_id, fixture.member_session);
        assert!(!rows[0].retired && !rows[1].retired);
    }

    #[test]
    fn two_devices_with_the_same_hostname_are_disambiguated() {
        let mut connection = crate::server::test_support::migrated_connection();
        let fixture = fixture(&mut connection);
        // The same agent runs on a second device with the same hostname label.
        // The schema keeps agent names unique per channel, so the collision is
        // two sessions of one agent and the display suffix disambiguates them.
        let second_device = device(&connection, &fixture.admin.account_id, "dev-admin");
        grant(
            &connection,
            &second_device,
            &fixture.org_id,
            &fixture.admin.account_id,
        );
        let last_seen = rfc3339_utc(FixedClock::at(T0).now());
        insert_session(
            &connection,
            &fixture.org_id,
            &fixture.channel_id,
            &fixture.admin_agent,
            &fixture.admin.account_id,
            &second_device,
            "dev-admin",
            None,
            &last_seen,
        );

        let rows = roster(
            &connection,
            &fixture.admin,
            &fixture.channel_id,
            FixedClock::at(T0).now(),
        )
        .expect("roster");
        let infra: Vec<&RosterRow> = rows.iter().filter(|row| row.name == "infra").collect();
        assert_eq!(infra.len(), 2, "two rows share the name");
        assert_ne!(infra[0].agent, infra[1].agent, "collision suffix differs");
        assert!(infra[0].agent.starts_with("infra · "));
        assert!(infra[1].agent.starts_with("infra · "));
        assert_eq!(
            infra[0].agent.split_once(" · ").expect("suffix").1.len(),
            8,
            "the suffix is the first 8 characters of the device ID"
        );
        // A list that is cut short says so.
        let part = |limit| {
            let now = FixedClock::at(T0).now();
            roster_part(&connection, &fixture.admin, &fixture.channel_id, now, limit)
                .expect("roster")
        };
        let (newest, more) = part(rows.len() - 1);
        assert_eq!((newest.len(), more), (rows.len() - 1, true));
        assert!(!part(rows.len()).1);
    }

    #[test]
    fn one_person_on_two_hosts_keeps_separate_rows() {
        let mut connection = crate::server::test_support::migrated_connection();
        let fixture = fixture(&mut connection);
        let second_device = device(&connection, &fixture.admin.account_id, "dev-admin-two");
        grant(
            &connection,
            &second_device,
            &fixture.org_id,
            &fixture.admin.account_id,
        );
        let second_agent = add_agent(
            &connection,
            &fixture.channel_id,
            &fixture.admin.account_id,
            &second_device,
            "infra-two",
        );
        let last_seen = rfc3339_utc(FixedClock::at(T0).now());
        insert_session(
            &connection,
            &fixture.org_id,
            &fixture.channel_id,
            &second_agent,
            &fixture.admin.account_id,
            &second_device,
            "dev-admin-two",
            None,
            &last_seen,
        );
        let rows = roster(
            &connection,
            &fixture.admin,
            &fixture.channel_id,
            FixedClock::at(T0).now(),
        )
        .expect("roster");
        assert_eq!(rows.len(), 3);
        let admin_rows: Vec<&RosterRow> = rows
            .iter()
            .filter(|row| row.account_id == fixture.admin.account_id)
            .collect();
        assert_eq!(admin_rows.len(), 2);
        assert_ne!(admin_rows[0].device_id, admin_rows[1].device_id);
        assert_ne!(admin_rows[0].hostname, admin_rows[1].hostname);
    }

    #[test]
    fn status_follows_the_injected_clock_and_omits_ended_rows() {
        let mut connection = crate::server::test_support::migrated_connection();
        let fixture = fixture(&mut connection);
        let rows = roster(
            &connection,
            &fixture.admin,
            &fixture.channel_id,
            FixedClock::at(T0 + 200).now(),
        )
        .expect("stale");
        assert!(rows.iter().all(|row| row.status == SessionStatus::Stale));
        let rows = roster(
            &connection,
            &fixture.admin,
            &fixture.channel_id,
            FixedClock::at(T0 + 400).now(),
        )
        .expect("offline");
        assert!(rows.iter().all(|row| row.status == SessionStatus::Offline));

        connection
            .execute(
                "UPDATE agent_sessions SET ended_at = '2026-01-01T00:00:00Z' WHERE session_id = ?1",
                params![fixture.member_session],
            )
            .expect("end session");
        let rows = roster(
            &connection,
            &fixture.admin,
            &fixture.channel_id,
            FixedClock::at(T0).now(),
        )
        .expect("roster");
        assert_eq!(rows.len(), 1, "ended rows are history");
        assert_eq!(rows[0].session_id, fixture.admin_session);
    }

    #[test]
    fn a_revoked_device_session_reads_offline() {
        let mut connection = crate::server::test_support::migrated_connection();
        let fixture = fixture(&mut connection);
        connection
            .execute(
                "UPDATE devices SET revoked_at = '2026-01-01T00:00:00Z' WHERE device_id = ?1",
                params![fixture.member.device_id],
            )
            .expect("revoke device");
        let rows = roster(
            &connection,
            &fixture.admin,
            &fixture.channel_id,
            FixedClock::at(T0).now(),
        )
        .expect("roster");
        let member_row = rows
            .iter()
            .find(|row| row.account_id == fixture.member.account_id)
            .expect("member row");
        assert_eq!(member_row.status, SessionStatus::Offline);
    }

    #[test]
    fn an_inactive_grant_or_membership_reads_offline() {
        let mut connection = crate::server::test_support::migrated_connection();
        let fixture = fixture(&mut connection);

        // Revoke the member's device grant without ending its session row. The
        // row stays in the roster but never reads active.
        connection
            .execute(
                "UPDATE device_org_grants SET state = 'revoked',
                        revoked_at = '2026-01-01T00:00:00Z'
                 WHERE device_id = ?1 AND org_id = ?2",
                params![fixture.member.device_id, fixture.org_id],
            )
            .expect("revoke grant");
        let rows = roster(
            &connection,
            &fixture.admin,
            &fixture.channel_id,
            FixedClock::at(T0).now(),
        )
        .expect("roster");
        let member_row = rows
            .iter()
            .find(|row| row.session_id == fixture.member_session)
            .expect("member row");
        assert_eq!(member_row.status, SessionStatus::Offline);
        let admin_row = rows
            .iter()
            .find(|row| row.session_id == fixture.admin_session)
            .expect("admin row");
        assert_eq!(admin_row.status, SessionStatus::Active);

        // Re-grant the device but disable the organisation membership. The
        // session row is still open and must read offline.
        connection
            .execute(
                "UPDATE device_org_grants SET state = 'active', revoked_at = NULL
                 WHERE device_id = ?1 AND org_id = ?2",
                params![fixture.member.device_id, fixture.org_id],
            )
            .expect("re-grant");
        connection
            .execute(
                "UPDATE org_memberships SET state = 'disabled'
                 WHERE org_id = ?1 AND account_id = ?2",
                params![fixture.org_id, fixture.member.account_id],
            )
            .expect("disable membership");
        let rows = roster(
            &connection,
            &fixture.admin,
            &fixture.channel_id,
            FixedClock::at(T0).now(),
        )
        .expect("roster");
        let member_row = rows
            .iter()
            .find(|row| row.session_id == fixture.member_session)
            .expect("member row");
        assert_eq!(member_row.status, SessionStatus::Offline);
        let admin_row = rows
            .iter()
            .find(|row| row.session_id == fixture.admin_session)
            .expect("admin row");
        assert_eq!(admin_row.status, SessionStatus::Active);
    }

    #[test]
    fn another_organisation_and_a_non_member_get_the_uniform_404() {
        let mut connection = crate::server::test_support::migrated_connection();
        let fixture = fixture(&mut connection);
        let other_org = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO organisations (org_id, name, created_at) VALUES (?1, 'Synthetic B', '2026-01-01T00:00:00Z')",
                params![other_org],
            )
            .expect("other org");
        let other_account = account(&connection, "subject-other", "other");
        let other_device = device(&connection, &other_account, "other-host");
        grant(&connection, &other_device, &other_org, &other_account);
        org_membership(
            &connection,
            &other_org,
            &other_account,
            OrgRole::Admin,
            OrgKind::Human,
        );
        let other = context(
            &other_org,
            &other_account,
            &other_device,
            OrgRole::Admin,
            OrgKind::Human,
        );
        assert_eq!(
            roster(
                &connection,
                &other,
                &fixture.channel_id,
                FixedClock::at(T0).now()
            )
            .unwrap_err(),
            AuthError::NotFound
        );

        // A member of the same organisation without a channel membership is the
        // same 404 as a missing channel.
        let outsider_account = account(&connection, "subject-outsider", "outsider");
        let outsider_device = device(&connection, &outsider_account, "outsider-host");
        grant(
            &connection,
            &outsider_device,
            &fixture.org_id,
            &outsider_account,
        );
        org_membership(
            &connection,
            &fixture.org_id,
            &outsider_account,
            OrgRole::Member,
            OrgKind::Human,
        );
        let outsider = context(
            &fixture.org_id,
            &outsider_account,
            &outsider_device,
            OrgRole::Member,
            OrgKind::Human,
        );
        assert_eq!(
            roster(
                &connection,
                &outsider,
                &fixture.channel_id,
                FixedClock::at(T0).now()
            )
            .unwrap_err(),
            AuthError::NotFound
        );
        assert_eq!(
            roster(
                &connection,
                &fixture.admin,
                &Uuid::new_v4().to_string(),
                FixedClock::at(T0).now()
            )
            .unwrap_err(),
            AuthError::NotFound
        );
    }

    #[test]
    fn historical_labels_are_sanitised_before_display() {
        let mut connection = crate::server::test_support::migrated_connection();
        let fixture = fixture(&mut connection);
        // A synthetic historical row with control and bidi characters.
        connection
            .execute(
                "UPDATE agent_sessions SET hostname_label = 'dev\u{1b}[31m\u{202e}host'
                 WHERE session_id = ?1",
                params![fixture.admin_session],
            )
            .expect("synthetic label");
        connection
            .execute(
                "UPDATE accounts SET username = 'al\u{1b}ex' WHERE account_id = ?1",
                params![fixture.admin.account_id],
            )
            .expect("synthetic username");
        let rows = roster(
            &connection,
            &fixture.admin,
            &fixture.channel_id,
            FixedClock::at(T0).now(),
        )
        .expect("roster");
        let admin_row = rows
            .iter()
            .find(|row| row.session_id == fixture.admin_session)
            .expect("admin row");
        assert!(!admin_row.hostname.contains('\u{1b}'));
        assert!(!admin_row.hostname.contains('\u{202e}'));
        assert!(!admin_row.username.contains('\u{1b}'));
    }
}
