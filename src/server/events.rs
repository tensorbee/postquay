//! Append-only ordered event log for one channel.
//!
//! Every append is one short `BEGIN IMMEDIATE` transaction: read the channel
//! head, insert `seq = head + 1`, then advance the head conditionally. The
//! schema triggers refuse a gap and a head that is not the maximum committed
//! sequence. Event IDs are server-generated UUIDs. Caller-supplied identity is
//! never accepted; attribution is an explicit snapshot or a system event.

use crate::server::Clock;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

const APPEND_ATTEMPTS: u32 = 3;

/// Event kinds appended by F-021 channel and membership mutations. Their
/// payloads carry opaque IDs and names, never a secret.
pub const CHANNEL_CREATED: &str = "channel_created";
pub const MEMBER_JOINED: &str = "member_joined";
pub const INVITATION_CREATED: &str = "invitation_created";
/// F-034: one committed channel coordinator change, with IDs and integers only.
pub const COORDINATOR_CHANGED: &str = "coordinator_changed";
/// F-035: one proposal closed by expiry on a mutating route.
pub const PROPOSAL_CLOSED: &str = "proposal_closed";
/// F-036 appends this at commit; F-035 derives `reconcile_required` from the
/// latest such event for a work item (S6-R8).
pub const WORK_TRANSFERRED: &str = "work_transferred";
/// F-037: one committed voluntary departure, with IDs, integers and booleans.
pub const MEMBER_LEFT: &str = "member_left";
/// F-039: one committed human account departure from a channel.
pub const ACCOUNT_LEFT: &str = "account_left";
/// F-040: one committed archive of a channel, with its deadline and generation.
pub const CHANNEL_ARCHIVED: &str = "channel_archived";
/// F-040: one committed restore of a channel, with its invalidation counts.
pub const CHANNEL_RESTORED: &str = "channel_restored";
/// F-046: one committed server history trim, with IDs, integers and a cutoff.
pub const HISTORY_RETIRED: &str = "history_retired";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttributionSnapshot {
    pub account_id: String,
    pub device_id: String,
    /// The channel agent that acted, when the caller has one in the channel.
    pub agent_id: Option<String>,
    /// F-064's agent session; NULL until sessions land.
    pub session_id: Option<String>,
    pub username: Option<String>,
    pub hostname: Option<String>,
    pub agent_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppendedEvent {
    pub event_id: String,
    pub seq: i64,
    pub kind: String,
    pub created_at: String,
}

#[derive(Debug)]
pub enum EventError {
    UnknownChannel,
    HeadConflict,
    Storage(String),
}

impl EventError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::UnknownChannel => "unknown_channel",
            Self::HeadConflict => "head_conflict",
            Self::Storage(_) => "internal_error",
        }
    }

    pub fn retryable(&self) -> bool {
        matches!(self, Self::HeadConflict)
    }

    pub fn description(&self) -> &'static str {
        match self {
            Self::UnknownChannel => "The channel does not exist.",
            Self::HeadConflict => "The channel head changed concurrently; retry the append.",
            Self::Storage(_) => "The event could not be stored.",
        }
    }
}

impl fmt::Display for EventError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Storage(message) => write!(formatter, "event storage error: {message}"),
            other => formatter.write_str(other.description()),
        }
    }
}

impl std::error::Error for EventError {}

impl From<rusqlite::Error> for EventError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Storage(error.to_string())
    }
}

/// Append one event, retrying a concurrent head change a bounded number of
/// times. Each attempt is its own transaction, so a failed attempt commits
/// nothing.
pub fn append(
    connection: &mut Connection,
    channel_id: &str,
    kind: &str,
    payload: &str,
    attribution: Option<&AttributionSnapshot>,
    clock: &dyn Clock,
) -> Result<AppendedEvent, EventError> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        match append_once(connection, channel_id, kind, payload, attribution, clock) {
            Err(EventError::HeadConflict) if attempt < APPEND_ATTEMPTS => continue,
            other => return other,
        }
    }
}

/// One append attempt: read the current head, insert `head + 1` and advance the
/// head conditionally. Zero rows on the conditional update rolls the
/// transaction back and reports a retryable head conflict.
fn append_once(
    connection: &mut Connection,
    channel_id: &str,
    kind: &str,
    payload: &str,
    attribution: Option<&AttributionSnapshot>,
    clock: &dyn Clock,
) -> Result<AppendedEvent, EventError> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let created_at = rfc3339_utc(clock.now());
    let event = append_in_transaction(
        &transaction,
        channel_id,
        kind,
        payload,
        attribution,
        &created_at,
    )?;
    transaction.commit()?;
    Ok(event)
}

/// Append one event inside a caller-owned `BEGIN IMMEDIATE` transaction. The
/// sequence insert, head update and the caller's other rows commit together;
/// a failed append leaves the caller's transaction to roll back.
pub(crate) fn append_in_transaction(
    transaction: &rusqlite::Transaction<'_>,
    channel_id: &str,
    kind: &str,
    payload: &str,
    attribution: Option<&AttributionSnapshot>,
    created_at: &str,
) -> Result<AppendedEvent, EventError> {
    let head: i64 = transaction
        .query_row(
            "SELECT head_seq FROM channels WHERE channel_id = ?1",
            [channel_id],
            |row| row.get(0),
        )
        .optional()?
        .ok_or(EventError::UnknownChannel)?;
    let seq = head + 1;

    let event_id = Uuid::new_v4().to_string();

    let (account, device, agent, session, username, hostname, agent_name) = match attribution {
        Some(snapshot) => (
            Some(snapshot.account_id.as_str()),
            Some(snapshot.device_id.as_str()),
            snapshot.agent_id.as_deref(),
            snapshot.session_id.as_deref(),
            snapshot.username.as_deref(),
            snapshot.hostname.as_deref(),
            snapshot.agent_name.as_deref(),
        ),
        None => (None, None, None, None, None, None, None),
    };

    transaction.execute(
        "INSERT INTO events (
            channel_id, seq, event_id, kind, payload, created_at,
            actor_account_id, actor_device_id, actor_agent_id, actor_session_id,
            actor_username, actor_hostname, actor_agent_name
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        params![
            channel_id, seq, event_id, kind, payload, created_at, account, device, agent, session,
            username, hostname, agent_name
        ],
    )?;

    let updated = transaction.execute(
        "UPDATE channels SET head_seq = ?1 WHERE channel_id = ?2 AND head_seq = ?3",
        params![seq, channel_id, head],
    )?;
    if updated == 0 {
        return Err(EventError::HeadConflict);
    }

    Ok(AppendedEvent {
        event_id,
        seq,
        kind: kind.to_owned(),
        created_at: created_at.to_owned(),
    })
}

/// Format a system time as a UTC RFC 3339 timestamp with second precision.
pub fn rfc3339_utc(time: SystemTime) -> String {
    let nanos: i128 = match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_nanos() as i128,
        Err(error) => -(error.duration().as_nanos() as i128),
    };
    let seconds = nanos.div_euclid(1_000_000_000);
    let days = seconds.div_euclid(86_400) as i64;
    let remainder = seconds.rem_euclid(86_400) as u32;
    let (year, month, day) = civil_from_days(days);
    let hour = remainder / 3_600;
    let minute = (remainder % 3_600) / 60;
    let second = remainder % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// Convert days since the Unix epoch to a proleptic Gregorian civil date.
/// Algorithm from Howard Hinnant's `civil_from_days`.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_pivot = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_pivot + 2) / 5 + 1;
    let month = if month_pivot < 10 {
        month_pivot + 3
    } else {
        month_pivot - 9
    };
    let year = year + i64::from(month <= 2);
    (year, month as u32, day as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::db;
    use crate::server::test_support;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    fn snapshot() -> AttributionSnapshot {
        AttributionSnapshot {
            account_id: Uuid::new_v4().to_string(),
            device_id: Uuid::new_v4().to_string(),
            agent_id: Some(Uuid::new_v4().to_string()),
            session_id: None,
            username: Some("synthetic-user".to_owned()),
            hostname: Some("synthetic-host".to_owned()),
            agent_name: Some("synthetic-agent".to_owned()),
        }
    }

    #[test]
    fn appends_sequential_events_and_advances_the_head() {
        let mut connection = test_support::migrated_connection();
        let channel = test_support::fixture_channel(&connection);
        let clock = test_support::FixedClock::at(0);

        let first = append(&mut connection, &channel, "status", "{}", None, &clock).expect("first");
        let second =
            append(&mut connection, &channel, "status", "{}", None, &clock).expect("second");

        assert_eq!(first.seq, 1);
        assert_eq!(second.seq, 2);
        assert_ne!(first.event_id, second.event_id);
        assert_eq!(first.created_at, "1970-01-01T00:00:00Z");
        assert_eq!(test_support::head(&connection, &channel), 2);
        assert_eq!(test_support::event_count(&connection, &channel), 2);
    }

    #[test]
    fn stores_a_complete_attribution_snapshot_or_null_columns() {
        let mut connection = test_support::migrated_connection();
        let channel = test_support::fixture_channel(&connection);
        let clock = test_support::FixedClock::at(0);
        let attribution = snapshot();

        append(
            &mut connection,
            &channel,
            "status",
            "{}",
            Some(&attribution),
            &clock,
        )
        .expect("attributed");
        append(&mut connection, &channel, "status", "{}", None, &clock).expect("system");

        let row: (Option<String>, Option<String>, Option<String>) = connection
            .query_row(
                "SELECT actor_account_id, actor_username, actor_hostname FROM events WHERE seq = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("row");
        assert_eq!(row.0.as_deref(), Some(attribution.account_id.as_str()));
        assert_eq!(row.1.as_deref(), Some("synthetic-user"));
        assert_eq!(row.2.as_deref(), Some("synthetic-host"));

        let system: (Option<String>, Option<String>, Option<String>) = connection
            .query_row(
                "SELECT actor_account_id, actor_username, actor_hostname FROM events WHERE seq = 2",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("row");
        assert_eq!(system, (None, None, None));
    }

    #[test]
    fn refuses_an_unknown_channel() {
        let mut connection = test_support::migrated_connection();
        let clock = test_support::FixedClock::at(0);
        let error = append(
            &mut connection,
            &Uuid::new_v4().to_string(),
            "status",
            "{}",
            None,
            &clock,
        )
        .expect_err("refused");
        assert_eq!(error.code(), "unknown_channel");
        assert!(!error.retryable());
    }

    #[test]
    fn a_zero_row_head_update_rolls_back_and_reports_a_conflict() {
        let mut connection = test_support::migrated_connection();
        let channel = test_support::fixture_channel(&connection);
        let clock = test_support::FixedClock::at(0);

        // A synthetic temp trigger advances the head inside the append
        // transaction after the insert, so the conditional head update finds
        // no matching row. The whole transaction must roll back.
        connection
            .execute_batch(
                "CREATE TEMP TRIGGER test_advance_head AFTER INSERT ON events
                 BEGIN
                     UPDATE channels SET head_seq = NEW.seq WHERE channel_id = NEW.channel_id;
                 END;",
            )
            .expect("temp trigger");

        let error = append_once(&mut connection, &channel, "status", "{}", None, &clock)
            .expect_err("conflict");
        assert_eq!(error.code(), "head_conflict");
        assert!(error.retryable());
        assert_eq!(test_support::event_count(&connection, &channel), 0);
        assert_eq!(test_support::head(&connection, &channel), 0);
    }

    #[test]
    fn persistent_head_conflicts_stop_after_bounded_retries() {
        let mut connection = test_support::migrated_connection();
        let channel = test_support::fixture_channel(&connection);
        let clock = test_support::FixedClock::at(0);

        connection
            .execute_batch(
                "CREATE TEMP TRIGGER test_advance_head AFTER INSERT ON events
                 BEGIN
                     UPDATE channels SET head_seq = NEW.seq WHERE channel_id = NEW.channel_id;
                 END;",
            )
            .expect("temp trigger");

        let error = append(&mut connection, &channel, "status", "{}", None, &clock)
            .expect_err("persistent conflict");
        assert_eq!(error.code(), "head_conflict");
        assert!(error.retryable());
        assert_eq!(test_support::event_count(&connection, &channel), 0);
        assert_eq!(test_support::head(&connection, &channel), 0);
    }

    #[test]
    fn a_failed_insert_leaves_no_partial_state() {
        let mut connection = test_support::migrated_connection();
        let channel = test_support::fixture_channel(&connection);
        let clock = test_support::FixedClock::at(0);

        // A pre-existing event with seq 1 but a stale head makes the next
        // insert collide on the primary key. The append must roll back.
        test_support::insert_event(&connection, &channel, 1).expect("direct insert");
        let error =
            append(&mut connection, &channel, "status", "{}", None, &clock).expect_err("failed");
        assert_eq!(error.code(), "internal_error");
        assert_eq!(test_support::event_count(&connection, &channel), 1);
        assert_eq!(test_support::head(&connection, &channel), 0);
    }

    #[test]
    fn formats_utc_rfc3339_timestamps() {
        let cases = [
            (0, "1970-01-01T00:00:00Z"),
            (86_399, "1970-01-01T23:59:59Z"),
            (1_700_000_000, "2023-11-14T22:13:20Z"),
            (951_782_400, "2000-02-29T00:00:00Z"),
        ];
        for (seconds, expected) in cases {
            let time = UNIX_EPOCH + Duration::from_secs(seconds);
            assert_eq!(rfc3339_utc(time), expected);
        }
        let before_epoch = UNIX_EPOCH - Duration::from_secs(1);
        assert_eq!(rfc3339_utc(before_epoch), "1969-12-31T23:59:59Z");
    }

    /// Child process used by `recovers_contiguous_events_after_a_killed_appender`.
    /// The environment variable is read only by test builds.
    #[test]
    fn crash_child_appender() {
        let Some(specification) = std::env::var_os("POSTQUAY_TEST_CRASH_APPENDER") else {
            return;
        };
        let specification = specification.to_string_lossy().into_owned();
        let mut parts = specification.split('|');
        let database = parts.next().expect("database");
        let channel = parts.next().expect("channel");
        let count: u64 = parts.next().expect("count").parse().expect("count");

        let mut connection = db::open_writer(std::path::Path::new(database)).expect("open");
        let clock = crate::server::SystemClock;
        for _ in 0..count {
            append(&mut connection, channel, "crash_test", "{}", None, &clock).expect("append");
            std::thread::sleep(Duration::from_millis(50));
        }
        std::process::exit(0);
    }

    #[test]
    fn recovers_contiguous_events_after_a_killed_appender() {
        let (directory, database, connection) = test_support::temp_database();
        let channel = test_support::fixture_channel(&connection);
        drop(connection);

        let executable = std::env::current_exe().expect("test executable");
        let mut child = Command::new(executable)
            .args([
                "--exact",
                "server::events::tests::crash_child_appender",
                "--nocapture",
            ])
            .env(
                "POSTQUAY_TEST_CRASH_APPENDER",
                format!("{}|{}|40", database.display(), channel),
            )
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn child appender");

        let deadline = Instant::now() + Duration::from_secs(15);
        let mut observed = 0;
        while observed < 3 {
            let reader = db::open_reader(&database).expect("reader");
            observed = reader
                .query_row(
                    "SELECT count(*) FROM events WHERE channel_id = ?1",
                    [&channel],
                    |row| row.get(0),
                )
                .expect("count");
            if Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("child appender made no progress");
            }
            std::thread::sleep(Duration::from_millis(20));
        }

        child.kill().expect("kill child appender");
        let status = child.wait().expect("wait for child");
        assert!(!status.success(), "the child was killed abruptly");

        let mut connection = db::open_writer(&database).expect("reopen after crash");
        let count: i64 = test_support::event_count(&connection, &channel);
        assert!((3..=40).contains(&count), "unexpected count {count}");
        let sequences: Vec<i64> = {
            let mut statement = connection
                .prepare("SELECT seq FROM events WHERE channel_id = ?1 ORDER BY seq")
                .expect("prepare");
            statement
                .query_map([&channel], |row| row.get(0))
                .expect("query")
                .collect::<Result<_, _>>()
                .expect("collect")
        };
        assert_eq!(sequences, (1..=count).collect::<Vec<_>>());
        assert_eq!(test_support::head(&connection, &channel), count);

        let integrity: String = connection
            .query_row("PRAGMA integrity_check", [], |row| row.get(0))
            .expect("integrity");
        assert_eq!(integrity, "ok");

        let appended = append(
            &mut connection,
            &channel,
            "after_crash",
            "{}",
            None,
            &crate::server::SystemClock,
        )
        .expect("append after recovery");
        assert_eq!(appended.seq, count + 1);
        assert_eq!(test_support::head(&connection, &channel), count + 1);

        drop(directory);
    }
}
