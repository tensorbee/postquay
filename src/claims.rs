//! Local projection of server execution leases and effect intents (F-033).
//!
//! The journal records the lease the daemon acquired so a restart can renew or
//! release it instead of losing track. It also records the intent of an external
//! effect before the action, so an interrupted intent is promoted to `uncertain`
//! on start and blocks a new local claim on that message until it is resolved.
//!
//! The server remains authoritative: a local row is only a projection. A failed
//! renew never revives a lease, and a lease the server reports as expired,
//! superseded or closed is marked locally and never used again.

use crate::domain::ErrorBody;
use rusqlite::{Connection, OptionalExtension, params};

pub const ACTIVE: &str = "active";
pub const RELEASED: &str = "released";
pub const EXPIRED: &str = "expired";
pub const SUPERSEDED: &str = "superseded";

pub const PHASE_INTENT: &str = "intent";
pub const PHASE_STARTED: &str = "started";
pub const PHASE_COMPLETED: &str = "completed";
pub const PHASE_UNCERTAIN: &str = "uncertain";

pub const RESOLUTION_COMPLETED: &str = "completed";
pub const RESOLUTION_NOT_STARTED: &str = "not_started";
pub const RESOLUTION_UNKNOWN_ACCEPTED: &str = "unknown_accepted";

fn journal_error() -> ErrorBody {
    ErrorBody::new("journal_error", false, "The journal operation failed.")
}

/// One locally recorded lease.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseRow {
    pub lease_id: String,
    pub channel_id: String,
    pub message_id: String,
    pub fencing: i64,
    pub agent_id: String,
    pub session_id: String,
    pub device_id: String,
    pub state: String,
    pub expires_at: String,
    pub renewed_at: Option<String>,
    pub created_at: String,
}

/// One locally recorded effect intent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectRow {
    pub effect_id: String,
    pub lease_id: String,
    pub channel_id: String,
    pub message_id: String,
    pub phase: String,
    pub effect_ref: String,
    pub resolution: Option<String>,
}

fn row(row: &rusqlite::Row<'_>) -> rusqlite::Result<LeaseRow> {
    Ok(LeaseRow {
        lease_id: row.get(0)?,
        channel_id: row.get(1)?,
        message_id: row.get(2)?,
        fencing: row.get(3)?,
        agent_id: row.get(4)?,
        session_id: row.get(5)?,
        device_id: row.get(6)?,
        state: row.get(7)?,
        expires_at: row.get(8)?,
        renewed_at: row.get(9)?,
        created_at: row.get(10)?,
    })
}

const LEASE_COLUMNS: &str = "lease_id, channel_id, message_id, fencing, agent_id, session_id, \
     device_id, state, expires_at, renewed_at, created_at";

/// Record a newly granted server lease.
#[allow(clippy::too_many_arguments)] // The row mirrors the server lease exactly.
pub fn record_grant(
    connection: &Connection,
    lease_id: &str,
    channel_id: &str,
    message_id: &str,
    fencing: i64,
    agent_id: &str,
    session_id: &str,
    device_id: &str,
    expires_at: &str,
) -> Result<(), ErrorBody> {
    connection
        .execute(
            "INSERT INTO claim_leases
             (lease_id, channel_id, message_id, fencing, agent_id, session_id,
              device_id, state, expires_at, renewed_at, created_at, recovery_seen_epoch)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'active', ?8, NULL,
                     strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
                     (SELECT epoch FROM temp.claim_recovery_runtime WHERE singleton = 1))
             ON CONFLICT(lease_id) DO UPDATE SET
                 fencing = excluded.fencing,
                 session_id = excluded.session_id,
                 expires_at = excluded.expires_at,
                 recovery_seen_epoch = excluded.recovery_seen_epoch
             WHERE claim_leases.state = 'active'",
            params![
                lease_id, channel_id, message_id, fencing, agent_id, session_id, device_id,
                expires_at
            ],
        )
        .map_err(|_| journal_error())?;
    Ok(())
}

pub fn find_lease(connection: &Connection, lease_id: &str) -> Result<Option<LeaseRow>, ErrorBody> {
    connection
        .query_row(
            &format!("SELECT {LEASE_COLUMNS} FROM claim_leases WHERE lease_id = ?1"),
            params![lease_id],
            row,
        )
        .optional()
        .map_err(|_| journal_error())
}

/// The one active lease on a message, if any. The server enforces one active
/// claim; this local projection mirrors that for the effect hold.
#[allow(dead_code)] // Used by the effect-hold projection and later handover stories.
pub fn active_lease_for_message(
    connection: &Connection,
    channel_id: &str,
    message_id: &str,
) -> Result<Option<LeaseRow>, ErrorBody> {
    connection
        .query_row(
            &format!(
                "SELECT {LEASE_COLUMNS} FROM claim_leases
                 WHERE channel_id = ?1 AND message_id = ?2 AND state = 'active'"
            ),
            params![channel_id, message_id],
            row,
        )
        .optional()
        .map_err(|_| journal_error())
}

/// Every active lease in a disposable test journal.
#[cfg(test)]
pub fn active_leases(connection: &Connection) -> Result<Vec<LeaseRow>, ErrorBody> {
    let mut statement = connection
        .prepare(&format!(
            "SELECT {LEASE_COLUMNS} FROM claim_leases WHERE state = 'active'
             ORDER BY created_at, lease_id"
        ))
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map([], row)
        .map_err(|_| journal_error())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| journal_error())?;
    Ok(rows)
}

/// The newest active leases that a stopped or detached channel can release.
pub fn leases_for_release(
    connection: &Connection,
    channel: &str,
    limit: usize,
) -> Result<Vec<LeaseRow>, ErrorBody> {
    let mut statement = connection
        .prepare_cached(&format!(
            "SELECT {LEASE_COLUMNS} FROM claim_leases
             WHERE channel_id = ?1 AND state = 'active'
             ORDER BY created_at DESC, lease_id DESC LIMIT ?2"
        ))
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map(params![channel, limit as i64], row)
        .map_err(|_| journal_error())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|_| journal_error())
}

/// Move a lease to a terminal local state. A lease is never moved back to
/// `active`. An unresolved `intent` or `started` effect on that lease is
/// promoted to `uncertain` in the same transaction, so the local hold applies
/// as soon as the lease ends.
pub fn set_state(connection: &Connection, lease_id: &str, state: &str) -> Result<(), ErrorBody> {
    let transaction = connection
        .unchecked_transaction()
        .map_err(|_| journal_error())?;
    transaction
        .execute(
            "UPDATE claim_leases SET state = ?1 WHERE lease_id = ?2 AND state = 'active'",
            params![state, lease_id],
        )
        .map_err(|_| journal_error())?;
    transaction
        .execute(
            "UPDATE claim_effect_intents
             SET phase = 'uncertain', updated_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
             WHERE lease_id = ?1 AND phase IN ('intent','started') AND resolution IS NULL",
            params![lease_id],
        )
        .map_err(|_| journal_error())?;
    transaction.commit().map_err(|_| journal_error())
}

/// How long after its end a lease is still asked about. The clock of the server
/// may be behind the one here.
const LAPSED_AFTER_SECONDS: i64 = 600;

/// Scan a bounded number of active leases at a time after IPC is ready.
/// Keep the same observation time for the whole sweep. The last local sign of
/// life guards against expiring work because of clock skew on the server.
pub struct LapseSweep {
    now: i64,
    after: Option<(String, String)>,
}

impl LapseSweep {
    pub fn new(now: std::time::SystemTime) -> Self {
        Self {
            now: epoch_seconds(now),
            after: None,
        }
    }

    /// Return whether there may be another page.
    pub fn step(&mut self, connection: &Connection) -> Result<bool, ErrorBody> {
        const PAGE: usize = 16;
        let (sql, after) = match self.after.as_ref() {
            Some(after) => (
                "SELECT created_at, lease_id, expires_at, renewed_at FROM claim_leases
                 WHERE state = 'active' AND (created_at, lease_id) > (?1, ?2)
                 ORDER BY created_at, lease_id LIMIT ?3",
                Some(after),
            ),
            None => (
                "SELECT created_at, lease_id, expires_at, renewed_at FROM claim_leases
                 WHERE state = 'active' ORDER BY created_at, lease_id LIMIT ?3",
                None,
            ),
        };
        let mut statement = connection
            .prepare_cached(sql)
            .map_err(|_| journal_error())?;
        let rows = statement
            .query_map(
                params![after.map(|x| &x.0), after.map(|x| &x.1), PAGE as i64],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                },
            )
            .and_then(|rows| rows.collect::<rusqlite::Result<Vec<_>>>())
            .map_err(|_| journal_error())?;
        let more = rows.len() == PAGE;
        for (created, id, expires, renewed) in rows {
            if lease_is_lapsed(self.now, &created, &expires, renewed.as_deref()) {
                set_state(connection, &id, EXPIRED)?;
            }
            self.after = Some((created, id));
        }
        Ok(more)
    }
}

#[cfg(test)]
pub fn end_lapsed(connection: &Connection, now: std::time::SystemTime) -> Result<(), ErrorBody> {
    let mut sweep = LapseSweep::new(now);
    while sweep.step(connection)? {}
    Ok(())
}

fn epoch_seconds(now: std::time::SystemTime) -> i64 {
    now.duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() as i64)
}

/// Recheck one authorised lease when a caller or a startup worker acts on it
/// before the periodic sweep reaches its row.
pub fn expire_if_lapsed(
    db: &Connection,
    lease: &mut LeaseRow,
    now: std::time::SystemTime,
) -> Result<(), ErrorBody> {
    if lease.state == ACTIVE
        && lease_is_lapsed(
            epoch_seconds(now),
            &lease.created_at,
            &lease.expires_at,
            lease.renewed_at.as_deref(),
        )
    {
        set_state(db, &lease.lease_id, EXPIRED)?;
        lease.state = EXPIRED.to_owned();
    }
    Ok(())
}

fn lease_is_lapsed(now: i64, created: &str, expires: &str, renewed: Option<&str>) -> bool {
    [expires, renewed.unwrap_or(created)]
        .into_iter()
        .filter_map(crate::release::parse_rfc3339)
        .max()
        .is_some_and(|end| end + LAPSED_AFTER_SECONDS < now)
}

/// Record a successful renewal. Only an active lease is extended.
pub fn renew(connection: &Connection, lease_id: &str, expires_at: &str) -> Result<(), ErrorBody> {
    connection
        .execute(
            "UPDATE claim_leases SET expires_at = ?1,
                    renewed_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
             WHERE lease_id = ?2 AND state = 'active'",
            params![expires_at, lease_id],
        )
        .map_err(|_| journal_error())?;
    Ok(())
}

/// Record one effect intent before an external action. The caller supplies the
/// effect ID so a replay keeps it.
pub fn record_effect(
    connection: &Connection,
    effect_id: &str,
    lease_id: &str,
    channel_id: &str,
    message_id: &str,
    phase: &str,
    effect_ref: &str,
) -> Result<(), ErrorBody> {
    connection
        .execute(
            "INSERT INTO claim_effect_intents
             (effect_id, lease_id, channel_id, message_id, phase, effect_ref,
              resolution, created_at, updated_at, recovery_seen_epoch)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL,
                     strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
                     strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
                     (SELECT epoch FROM temp.claim_recovery_runtime WHERE singleton = 1))",
            params![
                effect_id, lease_id, channel_id, message_id, phase, effect_ref
            ],
        )
        .map_err(|_| journal_error())?;
    Ok(())
}

/// Forget an intent that never left this computer.
pub fn forget_effect(connection: &Connection, effect_id: &str) -> Result<(), ErrorBody> {
    connection
        .execute(
            "DELETE FROM claim_effect_intents WHERE effect_id = ?1 AND phase = 'intent'",
            params![effect_id],
        )
        .map_err(|_| journal_error())?;
    Ok(())
}

/// Whether the claim for this effect is live here. End a lapsed claim and
/// promote its interrupted intent before deciding which resolution is safe.
pub fn held_by_active_lease(
    connection: &Connection,
    effect_id: &str,
    now: std::time::SystemTime,
) -> Result<bool, ErrorBody> {
    let lease = connection
        .query_row(
            "SELECT l.lease_id, l.created_at, l.expires_at, l.renewed_at FROM claim_effect_intents e
             JOIN claim_leases l ON l.lease_id = e.lease_id
             WHERE e.effect_id = ?1 AND l.state = 'active'",
            [effect_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?,
                row.get::<_, String>(2)?, row.get::<_, Option<String>>(3)?)),
        )
        .optional()
        .map_err(|_| journal_error())?;
    let Some((id, created, expires, renewed)) = lease else {
        return Ok(false);
    };
    if lease_is_lapsed(epoch_seconds(now), &created, &expires, renewed.as_deref()) {
        set_state(connection, &id, EXPIRED)?;
        return Ok(false);
    }
    Ok(true)
}

/// Drop an action that is uncertain here only: the server has it settled and does
/// not say how. It alone decides from then on whether the message is free.
pub fn drop_uncertain_effect(connection: &Connection, effect_id: &str) -> Result<(), ErrorBody> {
    connection
        .execute(
            "DELETE FROM claim_effect_intents
             WHERE effect_id = ?1 AND phase = 'uncertain' AND resolution IS NULL",
            params![effect_id],
        )
        .map_err(|_| journal_error())?;
    Ok(())
}

pub fn find_effect(
    connection: &Connection,
    effect_id: &str,
) -> Result<Option<EffectRow>, ErrorBody> {
    connection
        .query_row(
            "SELECT effect_id, lease_id, channel_id, message_id, phase, effect_ref, resolution
             FROM claim_effect_intents WHERE effect_id = ?1",
            params![effect_id],
            |row| {
                Ok(EffectRow {
                    effect_id: row.get(0)?,
                    lease_id: row.get(1)?,
                    channel_id: row.get(2)?,
                    message_id: row.get(3)?,
                    phase: row.get(4)?,
                    effect_ref: row.get(5)?,
                    resolution: row.get(6)?,
                })
            },
        )
        .optional()
        .map_err(|_| journal_error())
}

pub fn set_effect_phase(
    connection: &Connection,
    effect_id: &str,
    phase: &str,
) -> Result<(), ErrorBody> {
    connection
        .execute(
            "UPDATE claim_effect_intents
             SET phase = ?1, updated_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
             WHERE effect_id = ?2",
            params![phase, effect_id],
        )
        .map_err(|_| journal_error())?;
    Ok(())
}

/// Store what the server settled. It may know before this computer that the
/// lease of an open effect is over.
pub fn resolve_effect(
    connection: &Connection,
    effect_id: &str,
    resolution: &str,
) -> Result<(), ErrorBody> {
    connection
        .execute(
            "UPDATE claim_effect_intents
             SET phase = 'uncertain', resolution = ?1,
                 updated_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
             WHERE effect_id = ?2 AND phase IN ('intent','started','uncertain')
               AND resolution IS NULL",
            params![resolution, effect_id],
        )
        .map_err(|_| journal_error())?;
    Ok(())
}

/// The ID and name of the oldest unresolved uncertain effect that blocks a new
/// claim on the message.
pub fn uncertain_effect(
    connection: &Connection,
    channel_id: &str,
    message_id: &str,
) -> Result<Option<(String, String)>, ErrorBody> {
    connection
        .query_row(
            "SELECT effect_id, effect_ref FROM claim_effect_intents
             WHERE channel_id = ?1 AND message_id = ?2
               AND phase = 'uncertain' AND resolution IS NULL
             ORDER BY created_at, effect_id LIMIT 1",
            params![channel_id, message_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| journal_error())
}

/// Advance the recovery cohort before exposing IPC. New claims and effects
/// already carry this epoch and are left to the session that creates them.
pub fn start_recovery(connection: &Connection) -> Result<i64, ErrorBody> {
    connection
        .query_row(
            "UPDATE temp.claim_recovery_runtime
             SET epoch = (SELECT epoch + 1 FROM main.claim_recovery_epoch WHERE singleton = 1)
             WHERE singleton = 1 RETURNING epoch",
            [],
            |row| row.get(0),
        )
        .map_err(|_| journal_error())
}

/// A private, bounded page of recovery IDs. Mark them before releasing the
/// transaction so a daemon cannot issue the same startup job twice.
pub fn take_recovery_page(
    connection: &Connection,
    table: RecoveryTable,
    channel: &str,
    epoch: i64,
    limit: usize,
) -> Result<Vec<String>, ErrorBody> {
    let (name, id, state) = match table {
        RecoveryTable::Leases => ("claim_leases", "lease_id", "state = 'active'"),
        RecoveryTable::Effects => (
            "claim_effect_intents",
            "effect_id",
            "phase = 'uncertain' AND resolution IS NULL",
        ),
    };
    let tx = connection
        .unchecked_transaction()
        .map_err(|_| journal_error())?;
    let ids = {
        let mut statement = tx
            .prepare_cached(&format!(
                "SELECT {id} FROM {name} WHERE channel_id = ?1
               AND recovery_seen_epoch < ?2 AND {state}
             ORDER BY recovery_seen_epoch, created_at, {id} LIMIT ?3",
            ))
            .map_err(|_| journal_error())?;
        let rows = statement
            .query_map(params![channel, epoch, limit as i64], |row| row.get(0))
            .map_err(|_| journal_error())?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|_| journal_error())?
    };
    let mut mark = tx
        .prepare_cached(&format!(
            "UPDATE {name} SET recovery_seen_epoch = ?2 WHERE {id} = ?1",
        ))
        .map_err(|_| journal_error())?;
    for id in &ids {
        mark.execute(params![id, epoch])
            .map_err(|_| journal_error())?;
    }
    drop(mark);
    tx.commit().map_err(|_| journal_error())?;
    Ok(ids)
}

#[derive(Clone, Copy)]
pub enum RecoveryTable {
    Leases,
    Effects,
}

/// Every unresolved uncertain effect, so tests can inspect the projection.
#[cfg(test)]
pub fn uncertain_effects(connection: &Connection) -> Result<Vec<EffectRow>, ErrorBody> {
    let mut statement = connection
        .prepare(
            "SELECT effect_id, lease_id, channel_id, message_id, phase, effect_ref, resolution
             FROM claim_effect_intents
             WHERE phase = 'uncertain' AND resolution IS NULL",
        )
        .map_err(|_| journal_error())?;
    let rows = statement
        .query_map([], |row| {
            Ok(EffectRow {
                effect_id: row.get(0)?,
                lease_id: row.get(1)?,
                channel_id: row.get(2)?,
                message_id: row.get(3)?,
                phase: row.get(4)?,
                effect_ref: row.get(5)?,
                resolution: row.get(6)?,
            })
        })
        .map_err(|_| journal_error())?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|_| journal_error())?;
    Ok(rows)
}

/// Promote every interrupted `intent` or `started` effect to `uncertain` on
/// start. The server is told about them once a session exists; until then the
/// local hold keeps a new claim from repeating the action.
pub fn recover_interrupted_effects_page(
    connection: &Connection,
    limit: usize,
) -> Result<usize, ErrorBody> {
    connection
        .execute(
            "UPDATE claim_effect_intents
             SET phase = 'uncertain', updated_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
             WHERE effect_id IN (
                 SELECT effect_id FROM claim_effect_intents INDEXED BY claim_effects_open_by_lease
                 WHERE phase IN ('intent','started') AND resolution IS NULL LIMIT ?1
             )",
            [limit as i64],
        )
        .map_err(|_| journal_error())
}

#[cfg(test)]
pub fn mark_interrupted_uncertain(connection: &Connection) -> Result<usize, ErrorBody> {
    let mut total = 0;
    loop {
        let written = recover_interrupted_effects_page(connection, 16)?;
        total += written;
        if written < 16 {
            return Ok(total);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::Journal;
    use rusqlite::params;

    const CHANNEL: &str = "00000000-0000-4000-8000-0000000000c1";
    const MESSAGE: &str = "00000000-0000-4000-8000-0000000000e1";
    const LEASE: &str = "00000000-0000-4000-8000-0000000000f1";
    const AGENT: &str = "00000000-0000-4000-8000-0000000000a1";
    const SESSION: &str = "00000000-0000-4000-8000-0000000000b1";
    const DEVICE: &str = "00000000-0000-4000-8000-0000000000d1";

    fn journal() -> Journal {
        let journal = Journal::open_in_memory().expect("journal");
        journal
            .connection()
            .execute(
                "INSERT INTO channels
                 (channel_id, generation, name, desired_state, observed_state,
                  policy_revision, created_at, updated_at)
                 VALUES (?1, 1, 'cleanroom', 'running', 'running', 0, ?2, ?2)",
                params![CHANNEL, "2026-01-01T00:00:00Z"],
            )
            .expect("channel");
        journal
    }

    fn grant(connection: &Connection, lease_id: &str, fencing: i64) {
        record_grant(
            connection,
            lease_id,
            CHANNEL,
            MESSAGE,
            fencing,
            AGENT,
            SESSION,
            DEVICE,
            "2026-01-01T00:02:00Z",
        )
        .expect("grant");
    }

    #[test]
    fn the_expiry_sweep_leaves_work_for_the_next_page() {
        let journal = journal();
        let db = journal.connection();
        for n in 0..35 {
            grant(db, &format!("00000000-0000-4000-8000-{n:012}"), n + 1);
        }
        db.execute(
            "UPDATE claim_leases SET created_at = '2026-01-01T00:00:00Z'",
            [],
        )
        .unwrap();
        let time = crate::release::parse_rfc3339("2026-01-01T01:00:00Z").unwrap() as u64;
        let now = std::time::UNIX_EPOCH + std::time::Duration::from_secs(time);
        let use_first = "00000000-0000-4000-8000-000000000034";
        let mut lease = find_lease(db, use_first).unwrap().unwrap();
        let mut sweep = LapseSweep::new(now);
        assert!(sweep.step(db).unwrap());
        assert_eq!(active_leases(db).unwrap().len(), 19);
        expire_if_lapsed(db, &mut lease, now).unwrap();
        assert_eq!(lease.state, EXPIRED);
        assert!(sweep.step(db).unwrap());
        assert_eq!(active_leases(db).unwrap().len(), 2);
        assert!(!sweep.step(db).unwrap());
        assert!(active_leases(db).unwrap().is_empty());
    }

    #[test]
    fn checking_one_effect_does_not_end_unrelated_claims() {
        let journal = journal();
        let db = journal.connection();
        let second = "00000000-0000-4000-8000-0000000000f2";
        grant(db, LEASE, 1);
        grant(db, second, 2);
        db.execute(
            "UPDATE claim_leases SET created_at = '2026-01-01T00:00:00Z'",
            [],
        )
        .unwrap();
        let effect = "00000000-0000-4000-8000-0000000000e2";
        record_effect(
            db,
            effect,
            LEASE,
            CHANNEL,
            MESSAGE,
            PHASE_INTENT,
            "synthetic",
        )
        .unwrap();
        let time = crate::release::parse_rfc3339("2026-01-01T01:00:00Z").unwrap() as u64;
        let now = std::time::UNIX_EPOCH + std::time::Duration::from_secs(time);
        assert!(!held_by_active_lease(db, effect, now).unwrap());
        assert_eq!(find_lease(db, LEASE).unwrap().unwrap().state, EXPIRED);
        assert_eq!(find_lease(db, second).unwrap().unwrap().state, ACTIVE);
        assert_eq!(
            find_effect(db, effect).unwrap().unwrap().phase,
            PHASE_UNCERTAIN
        );
    }

    #[test]
    fn an_idle_startup_does_not_change_the_journal_fingerprint() {
        let directory = tempfile::tempdir().expect("journal directory");
        let path = directory.path().join(crate::ipc::JOURNAL_FILE);
        let journal = Journal::open(&path).expect("journal");
        let before =
            crate::self_update::journal_fingerprint(directory.path()).expect("fingerprint");
        assert_eq!(start_recovery(journal.connection()).expect("epoch"), 1);
        drop(journal);
        assert_eq!(
            crate::self_update::journal_fingerprint(directory.path()).expect("fingerprint"),
            before,
        );
    }

    #[test]
    fn startup_recovery_pages_exclude_claim_work_from_the_current_boot() {
        let journal = journal();
        let db = journal.connection();
        let second_lease = "00000000-0000-4000-8000-0000000000f2";
        let new_lease = "00000000-0000-4000-8000-0000000000f3";
        let old_effect = "00000000-0000-4000-8000-0000000000e2";
        let new_effect = "00000000-0000-4000-8000-0000000000e3";
        grant(db, LEASE, 1);
        grant(db, second_lease, 1);
        record_effect(db, old_effect, LEASE, CHANNEL, MESSAGE, PHASE_INTENT, "old").unwrap();
        mark_interrupted_uncertain(db).unwrap();

        let epoch = start_recovery(db).unwrap();
        grant(db, new_lease, 1);
        record_effect(
            db,
            new_effect,
            new_lease,
            CHANNEL,
            MESSAGE,
            PHASE_UNCERTAIN,
            "new",
        )
        .unwrap();
        let leases = || take_recovery_page(db, RecoveryTable::Leases, CHANNEL, epoch, 1).unwrap();
        assert_eq!(leases(), [LEASE]);
        assert_eq!(leases(), [second_lease]);
        assert!(leases().is_empty());
        let effects = || take_recovery_page(db, RecoveryTable::Effects, CHANNEL, epoch, 1).unwrap();
        assert_eq!(effects(), [old_effect]);
        assert!(effects().is_empty());

        let next = start_recovery(db).unwrap();
        let leases = take_recovery_page(db, RecoveryTable::Leases, CHANNEL, next, 8).unwrap();
        let effects = take_recovery_page(db, RecoveryTable::Effects, CHANNEL, next, 8).unwrap();
        assert_eq!(leases, [LEASE, second_lease, new_lease]);
        assert_eq!(effects, [old_effect, new_effect]);
    }

    #[test]
    fn records_and_reads_one_active_lease() {
        let journal = journal();
        let connection = journal.connection();
        grant(connection, LEASE, 1);
        let lease = find_lease(connection, LEASE).expect("find").expect("lease");
        assert_eq!(lease.state, ACTIVE);
        assert_eq!(lease.fencing, 1);
        assert_eq!(lease.message_id, MESSAGE);
        assert_eq!(
            active_lease_for_message(connection, CHANNEL, MESSAGE)
                .expect("active")
                .expect("lease")
                .lease_id,
            LEASE
        );
        assert_eq!(active_leases(connection).expect("all").len(), 1);
    }

    #[test]
    fn renew_extends_and_terminal_states_never_revive() {
        let journal = journal();
        let connection = journal.connection();
        grant(connection, LEASE, 1);
        renew(connection, LEASE, "2026-01-01T00:04:00Z").expect("renew");
        let lease = find_lease(connection, LEASE).expect("find").expect("lease");
        assert_eq!(lease.expires_at, "2026-01-01T00:04:00Z");
        assert!(lease.renewed_at.is_some());
        set_state(connection, LEASE, EXPIRED).expect("expire");
        renew(connection, LEASE, "2026-01-01T00:06:00Z").expect("no revive");
        assert_eq!(
            find_lease(connection, LEASE)
                .expect("find")
                .expect("lease")
                .expires_at,
            "2026-01-01T00:04:00Z",
            "a terminal lease is never extended"
        );
        assert_eq!(
            find_lease(connection, LEASE)
                .expect("find")
                .expect("lease")
                .state,
            EXPIRED
        );
    }

    #[test]
    fn a_lease_whose_time_is_long_over_ends_here() {
        let journal = journal();
        let connection = journal.connection();
        grant(connection, LEASE, 1);
        let effect_id = "00000000-0000-4000-8000-0000000000ee";
        record_effect(
            connection,
            effect_id,
            LEASE,
            CHANNEL,
            MESSAGE,
            PHASE_INTENT,
            "deploy-1",
        )
        .expect("intent");
        let end = crate::release::parse_rfc3339("2026-01-01T00:02:00Z").expect("time") as u64;
        let at = |seconds| std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds);
        // The clock here may be far ahead of the server's, which gave the end.
        let created = |time: &str| {
            connection
                .execute("UPDATE claim_leases SET created_at = ?1", [time])
                .expect("created");
        };
        created("2026-01-01T06:00:00Z");
        end_lapsed(connection, at(end + 6 * 3600)).expect("ahead");
        assert_eq!(active_leases(connection).expect("leases").len(), 1);
        created("2026-01-01T00:00:00Z");
        // Or that of the server a little behind.
        end_lapsed(connection, at(end + 60)).expect("early");
        assert_eq!(active_leases(connection).expect("leases").len(), 1);
        connection
            .execute_batch(
                "CREATE TEMP TRIGGER refuse_effect_update BEFORE UPDATE OF phase
                 ON claim_effect_intents BEGIN
                     SELECT RAISE(ABORT, 'injected write failure');
                 END;",
            )
            .expect("inject an effect update failure");
        assert!(end_lapsed(connection, at(end + 3600)).is_err());
        assert_eq!(active_leases(connection).expect("retryable lease").len(), 1);
        assert_eq!(
            find_effect(connection, effect_id)
                .expect("find")
                .expect("effect")
                .phase,
            PHASE_INTENT
        );
        connection
            .execute_batch("DROP TRIGGER refuse_effect_update")
            .expect("remove the injected failure");
        end_lapsed(connection, at(end + 3600)).expect("late");
        let lease = find_lease(connection, LEASE).expect("find").expect("lease");
        assert_eq!(lease.state, EXPIRED);
        assert!(
            uncertain_effect(connection, CHANNEL, MESSAGE)
                .expect("block")
                .is_some()
        );
    }

    #[test]
    fn an_interrupted_intent_becomes_uncertain_and_blocks_a_claim() {
        let journal = journal();
        let connection = journal.connection();
        grant(connection, LEASE, 1);
        let effect_id = "00000000-0000-4000-8000-0000000000ee";
        record_effect(
            connection,
            effect_id,
            LEASE,
            CHANNEL,
            MESSAGE,
            PHASE_INTENT,
            "deploy-1",
        )
        .expect("intent");
        assert!(
            uncertain_effect(connection, CHANNEL, MESSAGE)
                .expect("block")
                .is_none()
        );
        assert_eq!(mark_interrupted_uncertain(connection).expect("promote"), 1);
        assert!(
            uncertain_effect(connection, CHANNEL, MESSAGE)
                .expect("block")
                .is_some()
        );
        let effect = find_effect(connection, effect_id)
            .expect("find")
            .expect("effect");
        assert_eq!(effect.phase, PHASE_UNCERTAIN);
        assert_eq!(effect.effect_ref, "deploy-1");
        resolve_effect(connection, effect_id, RESOLUTION_NOT_STARTED).expect("resolve");
        assert!(
            uncertain_effect(connection, CHANNEL, MESSAGE)
                .expect("block")
                .is_none()
        );
        assert_eq!(
            find_effect(connection, effect_id)
                .expect("find")
                .expect("effect")
                .resolution
                .as_deref(),
            Some(RESOLUTION_NOT_STARTED)
        );
    }

    /// The server may settle an action whose lease still looks active here.
    #[test]
    fn a_settled_effect_is_stored_whatever_this_computer_believed() {
        let journal = journal();
        let connection = journal.connection();
        grant(connection, LEASE, 1);
        for (effect_id, phase, settled) in [
            ("00000000-0000-4000-8000-0000000000e1", PHASE_STARTED, true),
            (
                "00000000-0000-4000-8000-0000000000e2",
                PHASE_COMPLETED,
                false,
            ),
        ] {
            record_effect(
                connection, effect_id, LEASE, CHANNEL, MESSAGE, phase, "deploy-1",
            )
            .expect("effect");
            resolve_effect(connection, effect_id, RESOLUTION_NOT_STARTED).expect("resolve");
            let effect = find_effect(connection, effect_id)
                .expect("find")
                .expect("effect");
            assert_eq!(effect.resolution.is_some(), settled, "{phase}");
            assert_eq!(effect.phase == PHASE_UNCERTAIN, settled, "{phase}");
        }
        // Nothing holds the message any more when its lease ends later.
        set_state(connection, LEASE, EXPIRED).expect("end");
        assert!(
            uncertain_effect(connection, CHANNEL, MESSAGE)
                .expect("block")
                .is_none()
        );
    }

    #[test]
    fn a_terminal_lease_promotes_its_interrupted_effect() {
        let journal = journal();
        let connection = journal.connection();
        grant(connection, LEASE, 1);
        let effect_id = "00000000-0000-4000-8000-0000000000ee";
        record_effect(
            connection,
            effect_id,
            LEASE,
            CHANNEL,
            MESSAGE,
            PHASE_STARTED,
            "deploy-2",
        )
        .expect("started");
        set_state(connection, LEASE, RELEASED).expect("release");
        assert_eq!(
            find_effect(connection, effect_id)
                .expect("find")
                .expect("effect")
                .phase,
            PHASE_UNCERTAIN,
            "a lease that leaves active promotes its interrupted effect"
        );
        assert!(
            uncertain_effect(connection, CHANNEL, MESSAGE)
                .expect("block")
                .is_some()
        );
    }

    #[test]
    fn the_journal_rejects_unknown_states_and_phases() {
        let journal = journal();
        let connection = journal.connection();
        assert!(
            connection
                .execute(
                    "INSERT INTO claim_leases
                     (lease_id, channel_id, message_id, fencing, agent_id, session_id,
                      device_id, state, expires_at, renewed_at, created_at)
                     VALUES (?1, ?2, ?3, 1, ?4, ?5, ?6, 'revived', ?7, NULL, ?7)",
                    params![
                        LEASE,
                        CHANNEL,
                        MESSAGE,
                        AGENT,
                        SESSION,
                        DEVICE,
                        "2026-01-01T00:02:00Z"
                    ],
                )
                .is_err(),
            "the CHECK rejects other lease states"
        );
        grant(connection, LEASE, 1);
        assert!(
            record_effect(
                connection,
                "00000000-0000-4000-8000-0000000000ee",
                LEASE,
                CHANNEL,
                MESSAGE,
                "done",
                "job-1"
            )
            .is_err(),
            "the CHECK rejects other phases"
        );
        assert!(
            record_effect(
                connection,
                "00000000-0000-4000-8000-0000000000ef",
                LEASE,
                CHANNEL,
                MESSAGE,
                PHASE_INTENT,
                ""
            )
            .is_err(),
            "an effect reference is never empty"
        );
    }

    /// ARCH58-001: what the service asks for every 30 seconds and each time a
    /// lease ends must not read every lease and effect there ever was.
    #[test]
    fn open_leases_and_effects_are_found_by_an_index() {
        let journal = journal();
        let connection = journal.connection();
        for (sql, index) in [
            (
                "SELECT lease_id FROM claim_leases WHERE state = 'active'
                 ORDER BY created_at, lease_id",
                "claim_leases_active",
            ),
            (
                "UPDATE claim_effect_intents SET phase = 'uncertain'
                 WHERE lease_id = 'x' AND phase IN ('intent','started')
                   AND resolution IS NULL",
                "claim_effects_open_by_lease",
            ),
            (
                "UPDATE claim_effect_intents SET phase = 'uncertain'
                 WHERE phase IN ('intent','started') AND resolution IS NULL",
                "claim_effects_open_by_lease",
            ),
            (
                "SELECT lease_id FROM claim_leases
                 WHERE channel_id = 'x' AND recovery_seen_epoch < 1 AND state = 'active'
                 ORDER BY recovery_seen_epoch, created_at, lease_id LIMIT 16",
                "claim_leases_recovery_order",
            ),
            (
                "SELECT effect_id FROM claim_effect_intents
                 WHERE channel_id = 'x' AND recovery_seen_epoch < 1
                   AND phase = 'uncertain' AND resolution IS NULL
                 ORDER BY recovery_seen_epoch, created_at, effect_id LIMIT 16",
                "claim_effects_recovery_order",
            ),
        ] {
            let plan = connection
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .expect("plan")
                .query_map([], |row| row.get::<_, String>(3))
                .expect("plan")
                .map(|line| line.expect("line"))
                .collect::<Vec<_>>()
                .join("\n");
            assert!(plan.contains(index), "{sql}\n{plan}");
            assert!(!plan.contains("TEMP B-TREE"), "{sql}\n{plan}");
        }
    }
}
