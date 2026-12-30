//! Opaque credentials: generation, hashing and the transactional credential
//! lifecycle.
//!
//! Tokens are 32 random bytes encoded as base64url without padding and carry a
//! `pqa_` (access) or `pqr_` (refresh) prefix. Only SHA-256 hashes are stored.
//! Every operation below is one `BEGIN IMMEDIATE` transaction. Replay refusal
//! and credential issue share the exchange transaction; refresh rotation is one
//! transaction; reuse detection revokes the device's credentials before it
//! returns. The answer to a refresh can be lost, so for an hour the consumed
//! secret works again while nobody has used what the answer carried. After that,
//! or once somebody has, it is treated as reuse.

use crate::server::context::{AuthContext, OrgContext, OrgKind, OrgRole};
use crate::server::error::AuthError;
use crate::server::events::rfc3339_utc;
use crate::server::people::Lifetimes;
use base64::Engine;
use rand::RngCore;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use sha2::{Digest, Sha256};
use std::fmt;
use std::time::{Duration, SystemTime};
use uuid::Uuid;
use zeroize::Zeroizing;

pub const ACCESS_TOKEN_PREFIX: &str = "pqa_";
pub const REFRESH_TOKEN_PREFIX: &str = "pqr_";
pub const TOKEN_RANDOM_BYTES: usize = 32;
pub const MAX_TOKEN_LENGTH: usize = 128;

const REVOKE_REPEAT_ACCESS_TOKENS_SQL: &str = "UPDATE access_tokens SET revoked_at = ?1
 WHERE device_id = ?2 AND org_id = ?3 AND revoked_at IS NULL AND grant_id =
     (SELECT replaced_by FROM refresh_credentials WHERE grant_id = ?4)";

pub struct IssuedCredentials {
    pub account_id: String,
    pub username: Option<String>,
    pub issuer: String,
    pub subject: String,
    pub device_id: String,
    pub hostname_label: String,
    pub grant_id: String,
    pub access_token: Zeroizing<String>,
    pub access_expires_at: String,
    pub refresh_secret: Zeroizing<String>,
    pub refresh_expires_at: String,
    pub organisation_id: Option<String>,
    pub organisation_name: Option<String>,
}

impl fmt::Debug for IssuedCredentials {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("IssuedCredentials")
            .field("account_id", &self.account_id)
            .field("issuer", &self.issuer)
            .field("subject", &self.subject)
            .field("device_id", &self.device_id)
            .field("grant_id", &self.grant_id)
            .field("access_expires_at", &self.access_expires_at)
            .field("refresh_expires_at", &self.refresh_expires_at)
            .field("access_token", &"<redacted>")
            .field("refresh_secret", &"<redacted>")
            .finish()
    }
}

/// Generate a fresh opaque token with the given prefix.
pub fn new_secret(prefix: &str) -> Zeroizing<String> {
    let mut bytes = [0u8; TOKEN_RANDOM_BYTES];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    Zeroizing::new(format!("{prefix}{encoded}"))
}

/// SHA-256 of the presented token. Only this value is persisted.
pub fn hash_secret(secret: &str) -> [u8; 32] {
    Sha256::digest(secret.as_bytes()).into()
}

pub fn is_well_formed(secret: &str, prefix: &str) -> bool {
    secret.len() > prefix.len()
        && secret.len() <= MAX_TOKEN_LENGTH
        && secret.starts_with(prefix)
        && secret[prefix.len()..]
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

/// Why a refresh secret gives no new token, and what has to be revoked first.
struct Refusal {
    error: AuthError,
    revokes: bool,
    revokes_grant: bool,
}

/// How long a secret that was just used may be sent again.
const REPEAT_WINDOW: Duration = Duration::from_secs(3600);

/// The credentials that a request came with since this server started. Whoever
/// uses the new access token has received the answer that brought it.
static ARRIVED: std::sync::Mutex<Option<Arrived>> = std::sync::Mutex::new(None);

struct Arrived {
    since: std::time::Instant,
    now: std::collections::HashSet<String>,
    /// Those of the window before, so that each is known for a whole one.
    before: std::collections::HashSet<String>,
}

fn arrived() -> std::sync::MutexGuard<'static, Option<Arrived>> {
    ARRIVED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn note_arrival(grant_id: &str) {
    let mut guard = arrived();
    let arrived = guard.get_or_insert_with(|| Arrived {
        since: std::time::Instant::now(),
        now: Default::default(),
        before: Default::default(),
    });
    if arrived.since.elapsed() > REPEAT_WINDOW {
        arrived.since = std::time::Instant::now();
        arrived.before = std::mem::take(&mut arrived.now);
    }
    if !arrived.now.contains(grant_id) {
        arrived.now.insert(grant_id.to_owned());
    }
}

/// The answer to a renewal can be lost, and then the computer has only the used
/// secret to ask with. That is no theft while nobody has used what the answer
/// brought. Its successor ends then, so whoever has it is found out as before.
fn is_repeat(
    connection: &Connection,
    row: &RefreshRow,
    now: SystemTime,
) -> Result<bool, AuthError> {
    let Some(consumed_at) = &row.consumed_at else {
        return Ok(false);
    };
    let earliest = rfc3339_utc(
        now.checked_sub(REPEAT_WINDOW)
            .unwrap_or(SystemTime::UNIX_EPOCH),
    );
    if row.revoked_at.is_some() || *consumed_at < earliest {
        return Ok(false);
    }
    let unused: Option<String> = connection
        .query_row(
            "SELECT n.grant_id FROM refresh_credentials r
             JOIN refresh_credentials n ON n.grant_id = r.replaced_by
             WHERE r.grant_id = ?1 AND n.consumed_at IS NULL AND n.revoked_at IS NULL",
            params![row.grant_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let guard = arrived();
    let used = |grant_id: &String| {
        guard.as_ref().is_some_and(|arrived| {
            arrived.now.contains(grant_id) || arrived.before.contains(grant_id)
        })
    };
    Ok(unused.is_some_and(|grant_id| !used(&grant_id)))
}

fn refusal(row: &RefreshRow, now_text: &str) -> Option<Refusal> {
    let only = |error| {
        Some(Refusal {
            error,
            revokes: false,
            revokes_grant: false,
        })
    };
    let revoking = |error, revokes_grant| {
        Some(Refusal {
            error,
            revokes: true,
            revokes_grant,
        })
    };
    // Removal also revokes every grant, so report the account's state first.
    if row.membership_state.as_deref() != Some("active") {
        return only(AuthError::AccountDisabled);
    }
    // A revoked organisation grant never mints a token. An administrator
    // revocation is `device_revoked`; a grant revoked by reuse detection keeps
    // F-019's `grant_revoked` contract.
    if row.grant_state.as_deref() != Some("active") {
        return revoking(
            if row.grant_revoked_by.is_some() {
                AuthError::DeviceRevoked
            } else {
                AuthError::GrantRevoked
            },
            false,
        );
    }
    if row.consumed_at.is_some() {
        return revoking(AuthError::RefreshReuse, true);
    }
    if row.revoked_at.is_some() || row.device_revoked_at.is_some() {
        return revoking(AuthError::GrantRevoked, false);
    }
    if row.key_revoked_at.is_some() {
        return only(AuthError::DeviceRevoked);
    }
    let over = |expires_at: &String| expires_at.as_str() <= now_text;
    if over(&row.expires_at) || row.key_expires_at.as_ref().is_some_and(over) {
        return only(AuthError::TokenExpired);
    }
    None
}

/// The answer to a refresh that changes nothing, or `None` when the writer is
/// needed. Anybody can send a secret, made up or long revoked, so this is asked
/// on a reader before the single writer is given the request.
pub fn settled_refresh(
    connection: &Connection,
    refresh_secret: &str,
    now: SystemTime,
) -> Result<Option<AuthError>, AuthError> {
    let Some(mut row) = refresh_row(connection, refresh_secret)? else {
        return Ok(Some(AuthError::InvalidToken));
    };
    if is_repeat(connection, &row, now)? {
        row.consumed_at = None;
    }
    let Some(refusal) = refusal(&row, &rfc3339_utc(now)) else {
        return Ok(None);
    };
    let writes = refusal.revokes_grant
        || (refusal.revokes && has_credentials(connection, &row.device_id, &row.org_id)?);
    Ok((!writes).then_some(refusal.error))
}

/// The same for a sign-out: one with nothing left to revoke has succeeded.
pub fn settled_logout(
    connection: &Connection,
    refresh_secret: &str,
    _now: SystemTime,
) -> Result<Option<Result<(), AuthError>>, AuthError> {
    let Some((device_id, org_id)) = secret_owner(connection, refresh_secret)? else {
        return Ok(Some(Err(AuthError::InvalidToken)));
    };
    Ok((!has_credentials(connection, &device_id, &org_id)?).then_some(Ok(())))
}

fn secret_owner(
    connection: &Connection,
    refresh_secret: &str,
) -> Result<Option<(String, String)>, AuthError> {
    connection
        .query_row(
            "SELECT device_id, org_id FROM refresh_credentials WHERE refresh_hash = ?1",
            params![hash_secret(refresh_secret).as_slice()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| AuthError::Internal)
}

/// Whether `revoke_device_credentials` would still change something.
fn has_credentials(
    connection: &Connection,
    device_id: &str,
    org_id: &str,
) -> Result<bool, AuthError> {
    connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM refresh_credentials
                           WHERE device_id = ?1 AND org_id = ?2 AND revoked_at IS NULL)
                 OR EXISTS(SELECT 1 FROM access_tokens
                           WHERE device_id = ?1 AND org_id = ?2 AND revoked_at IS NULL)
                 OR EXISTS(SELECT 1 FROM web_sessions
                           WHERE device_id = ?1 AND org_id = ?2 AND revoked_at IS NULL)
                 OR EXISTS(SELECT 1 FROM web_links WHERE device_id = ?1 AND org_id = ?2)
                 OR EXISTS(SELECT 1 FROM agent_sessions
                           WHERE org_id = ?2 AND device_id = ?1
                             AND ended_at IS NULL AND revoked_at IS NULL)",
            params![device_id, org_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)
}

fn refresh_row(
    connection: &Connection,
    refresh_secret: &str,
) -> Result<Option<RefreshRow>, AuthError> {
    connection
        .query_row(
            "SELECT r.grant_id, r.device_id, r.account_id, r.org_id, r.consumed_at,
                    r.revoked_at, r.expires_at, r.authenticated_at, a.username, a.issuer, a.subject,
                    d.hostname_label, d.revoked_at, o.name, g.state,
                    g.revoked_by_account_id, m.role, m.kind, m.state,
                    r.key_id, k.expires_at, k.revoked_at
             FROM refresh_credentials r
             LEFT JOIN script_keys k ON k.key_id = r.key_id
             JOIN accounts a ON a.account_id = r.account_id
             JOIN devices d ON d.device_id = r.device_id
             JOIN organisations o ON o.org_id = r.org_id
             LEFT JOIN device_org_grants g
                 ON g.device_id = r.device_id AND g.org_id = r.org_id
             LEFT JOIN org_memberships m
                 ON m.org_id = r.org_id AND m.account_id = r.account_id
             WHERE r.refresh_hash = ?1",
            params![hash_secret(refresh_secret).as_slice()],
            |row| {
                Ok(RefreshRow {
                    grant_id: row.get(0)?,
                    device_id: row.get(1)?,
                    account_id: row.get(2)?,
                    org_id: row.get(3)?,
                    consumed_at: row.get(4)?,
                    revoked_at: row.get(5)?,
                    expires_at: row.get(6)?,
                    authenticated_at: row.get(7)?,
                    username: row.get(8)?,
                    issuer: row.get(9)?,
                    subject: row.get(10)?,
                    hostname_label: row.get(11)?,
                    device_revoked_at: row.get(12)?,
                    org_name: row.get(13)?,
                    grant_state: row.get(14)?,
                    grant_revoked_by: row.get(15)?,
                    membership_role: row.get(16)?,
                    membership_kind: row.get(17)?,
                    membership_state: row.get(18)?,
                    key_id: row.get(19)?,
                    key_expires_at: row.get(20)?,
                    key_revoked_at: row.get(21)?,
                })
            },
        )
        .optional()
        .map_err(|_| AuthError::Internal)
}

/// Rotate a refresh secret. A consumed or revoked secret revokes every active
/// credential and access token for the device before returning an error, unless
/// it only repeats a request whose answer was lost.
pub fn refresh(
    connection: &mut Connection,
    refresh_secret: &str,
    now: SystemTime,
    access_ttl: Duration,
    refresh_ttl: Duration,
) -> Result<IssuedCredentials, AuthError> {
    let now_text = rfc3339_utc(now);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;

    let mut row = refresh_row(&transaction, refresh_secret)?.ok_or(AuthError::InvalidToken)?;
    let repeat = is_repeat(&transaction, &row, now)?;
    if repeat {
        row.consumed_at = None;
    }
    if let Some(refusal) = refusal(&row, &now_text) {
        if refusal.revokes_grant {
            revoke_grant(&transaction, &row.device_id, &row.org_id, &now_text)?;
        }
        if refusal.revokes {
            revoke_device_credentials(&transaction, &row.device_id, &row.org_id, &now_text)?;
            transaction.commit().map_err(|_| AuthError::Internal)?;
        }
        return Err(refusal.error);
    }

    if repeat {
        transaction
            .execute(
                REVOKE_REPEAT_ACCESS_TOKENS_SQL,
                params![now_text, row.device_id, row.org_id, row.grant_id],
            )
            .map_err(|_| AuthError::Internal)?;
        transaction
            .execute(
                "UPDATE refresh_credentials SET revoked_at = ?1
                 WHERE revoked_at IS NULL AND grant_id =
                     (SELECT replaced_by FROM refresh_credentials WHERE grant_id = ?2)",
                params![now_text, row.grant_id],
            )
            .map_err(|_| AuthError::Internal)?;
    }
    let updated = transaction
        .execute(
            "UPDATE refresh_credentials
             SET consumed_at = COALESCE(consumed_at, ?1)
             WHERE grant_id = ?2 AND (consumed_at IS NULL OR ?3)",
            params![now_text, row.grant_id, repeat],
        )
        .map_err(|_| AuthError::Internal)?;
    if updated == 0 {
        // Another writer consumed it first. The single-writer thread makes
        // this unreachable in production; treat it as reuse and revoke.
        revoke_grant(&transaction, &row.device_id, &row.org_id, &now_text)?;
        revoke_device_credentials(&transaction, &row.device_id, &row.org_id, &now_text)?;
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Err(AuthError::RefreshReuse);
    }

    transaction
        .execute(
            "UPDATE devices SET last_seen_at = ?1, updated_at = ?1 WHERE device_id = ?2",
            params![now_text, row.device_id],
        )
        .map_err(|_| AuthError::Internal)?;

    let role = row
        .membership_role
        .as_deref()
        .and_then(OrgRole::parse)
        .ok_or(AuthError::Internal)?;
    let kind = row
        .membership_kind
        .as_deref()
        .and_then(OrgKind::parse)
        .ok_or(AuthError::Internal)?;
    let org = OrgContext {
        org_id: row.org_id.clone(),
        name: row.org_name,
        role,
        kind,
    };
    let credentials = issue_credentials(
        &transaction,
        &row.account_id,
        &row.issuer,
        &row.subject,
        row.username,
        &row.device_id,
        &row.hostname_label,
        &org,
        now,
        access_ttl,
        refresh_ttl,
        &row.authenticated_at,
        row.key_id.as_deref().zip(row.key_expires_at.as_deref()),
    )?;
    transaction
        .execute(
            "UPDATE refresh_credentials SET replaced_by = ?1 WHERE grant_id = ?2",
            params![credentials.grant_id, row.grant_id],
        )
        .map_err(|_| AuthError::Internal)?;
    transaction.commit().map_err(|_| AuthError::Internal)?;
    Ok(credentials)
}

/// Revoke one device's refresh credentials and access tokens. Idempotent: an
/// already-revoked secret still returns success.
pub fn logout(
    connection: &mut Connection,
    refresh_secret: &str,
    now: SystemTime,
) -> Result<(), AuthError> {
    let now_text = rfc3339_utc(now);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;

    let (device_id, org_id) =
        secret_owner(&transaction, refresh_secret)?.ok_or(AuthError::InvalidToken)?;

    // Logout revokes the device's credentials for the pinned organisation
    // only. The membership and its grant are unaffected, so another
    // organisation on the same device keeps working.
    revoke_device_credentials(&transaction, &device_id, &org_id, &now_text)?;
    transaction.commit().map_err(|_| AuthError::Internal)?;
    Ok(())
}

/// Validate an access token hash and return its authenticated tenant context.
/// The organisation comes from the credential row and must have an active
/// device grant and an active membership. Nothing is cached across requests,
/// so a revoked grant or disabled membership fails on the next request.
pub fn lookup_context(
    connection: &Connection,
    token_hash: &[u8; 32],
    now: SystemTime,
) -> Result<Option<AuthContext>, AuthError> {
    let now_text = rfc3339_utc(now);
    let row = connection
        .query_row(
            "SELECT t.account_id, t.device_id, t.grant_id, t.expires_at, t.org_id,
                    t.revoked_at, d.revoked_at, m.role, m.kind, m.state, o.name,
                    g.state, g.revoked_by_account_id
             FROM access_tokens t
             JOIN devices d ON d.device_id = t.device_id
             JOIN organisations o ON o.org_id = t.org_id
             LEFT JOIN org_memberships m
                 ON m.org_id = t.org_id AND m.account_id = t.account_id
             LEFT JOIN device_org_grants g
                 ON g.device_id = t.device_id AND g.org_id = t.org_id
             WHERE t.token_hash = ?1",
            params![token_hash.as_slice()],
            |row| {
                Ok(SessionRow {
                    account_id: row.get(0)?,
                    device_id: row.get(1)?,
                    credential_id: row.get(2)?,
                    expires_at: row.get(3)?,
                    org_id: row.get(4)?,
                    revoked_at: row.get(5)?,
                    device_revoked_at: row.get(6)?,
                    role: row.get(7)?,
                    kind: row.get(8)?,
                    membership_state: row.get(9)?,
                    org_name: row.get(10)?,
                    grant_state: row.get(11)?,
                    grant_revoked_by: row.get(12)?,
                })
            },
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;

    let Some(row) = row else {
        return Ok(None);
    };
    if row.membership_state.as_deref() != Some("active") {
        return Err(AuthError::AccountDisabled);
    }
    if row.device_revoked_at.is_some() {
        return Err(AuthError::DeviceRevoked);
    }
    if row.grant_state.as_deref() != Some("active") {
        // An administrator revocation is `device_revoked`; a grant revoked by
        // refresh-reuse detection keeps F-019's `grant_revoked` contract. A
        // missing grant is treated as a revoked device.
        return Err(
            if row.grant_state.is_some() && row.grant_revoked_by.is_none() {
                AuthError::GrantRevoked
            } else {
                AuthError::DeviceRevoked
            },
        );
    }
    if row.revoked_at.is_some() {
        return Ok(None);
    }
    if row.expires_at <= now_text {
        return Err(AuthError::TokenExpired);
    }
    let role = row
        .role
        .as_deref()
        .and_then(OrgRole::parse)
        .ok_or(AuthError::Internal)?;
    let kind = row
        .kind
        .as_deref()
        .and_then(OrgKind::parse)
        .ok_or(AuthError::Internal)?;
    note_arrival(&row.credential_id);
    Ok(Some(AuthContext {
        account_id: row.account_id,
        device_id: row.device_id,
        credential_id: row.credential_id,
        token_hash: Some(*token_hash),
        expires_at: row.expires_at,
        org: OrgContext {
            org_id: row.org_id,
            name: row.org_name,
            role,
            kind,
        },
    }))
}

pub(crate) fn upsert_account(
    transaction: &rusqlite::Transaction<'_>,
    issuer: &str,
    subject: &str,
    username: Option<&str>,
    now_text: &str,
) -> Result<String, AuthError> {
    let existing: Option<String> = transaction
        .query_row(
            "SELECT account_id FROM accounts WHERE issuer = ?1 AND subject = ?2",
            params![issuer, subject],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;

    match existing {
        Some(account_id) => {
            transaction
                .execute(
                    "UPDATE accounts
                     SET username = COALESCE(?1, username), updated_at = ?2
                     WHERE account_id = ?3",
                    params![username, now_text, account_id],
                )
                .map_err(|_| AuthError::Internal)?;
            Ok(account_id)
        }
        None => {
            let account_id = Uuid::new_v4().to_string();
            transaction
                .execute(
                    "INSERT INTO accounts
                     (account_id, issuer, subject, username, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
                    params![account_id, issuer, subject, username, now_text],
                )
                .map_err(|_| AuthError::Internal)?;
            Ok(account_id)
        }
    }
}

pub(crate) fn resolve_device(
    transaction: &rusqlite::Transaction<'_>,
    account_id: &str,
    requested_device_id: Option<&str>,
    hostname_label: &str,
    platform: Option<&str>,
    now_text: &str,
) -> Result<String, AuthError> {
    if let Some(requested) = requested_device_id {
        let owned: Option<String> = transaction
            .query_row(
                // A computer never takes the place of a browser.
                "SELECT device_id FROM devices
                 WHERE device_id = ?1 AND account_id = ?2 AND revoked_at IS NULL
                   AND (COALESCE(platform, '') = 'web') = (COALESCE(?3, '') = 'web')",
                params![requested, account_id, platform],
                |row| row.get(0),
            )
            .optional()
            .map_err(|_| AuthError::Internal)?;
        if let Some(device_id) = owned {
            transaction
                .execute(
                    "UPDATE devices
                     SET hostname_label = ?1, platform = COALESCE(?2, platform),
                         updated_at = ?3, last_seen_at = ?3
                     WHERE device_id = ?4",
                    params![hostname_label, platform, now_text, device_id],
                )
                .map_err(|_| AuthError::Internal)?;
            return Ok(device_id);
        }
    }

    let device_id = Uuid::new_v4().to_string();
    transaction
        .execute(
            "INSERT INTO devices
             (device_id, account_id, hostname_label, platform, created_at, updated_at, last_seen_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?5)",
            params![device_id, account_id, hostname_label, platform, now_text],
        )
        .map_err(|_| AuthError::Internal)?;
    Ok(device_id)
}

/// Issue the first credential for one connected device. `key` carries the
/// script key's ID and expiry, which every credential from it inherits.
#[allow(clippy::too_many_arguments)] // Explicit inputs keep the single credential transaction readable.
pub(crate) fn issue_for_account(
    transaction: &rusqlite::Transaction<'_>,
    account_id: &str,
    device_id: &str,
    hostname_label: &str,
    org: &OrgContext,
    key: Option<(&str, &str)>,
    lifetimes: Lifetimes,
    now: SystemTime,
) -> Result<IssuedCredentials, AuthError> {
    let (issuer, subject, username): (String, String, Option<String>) = transaction
        .query_row(
            "SELECT issuer, subject, username FROM accounts WHERE account_id = ?1",
            params![account_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .map_err(|_| AuthError::Internal)?;
    issue_credentials(
        transaction,
        account_id,
        &issuer,
        &subject,
        username,
        device_id,
        hostname_label,
        org,
        now,
        lifetimes.access,
        lifetimes.refresh,
        &rfc3339_utc(now),
        key,
    )
}

#[allow(clippy::too_many_arguments)] // Explicit inputs keep the single credential transaction readable.
fn issue_credentials(
    transaction: &rusqlite::Transaction<'_>,
    account_id: &str,
    issuer: &str,
    subject: &str,
    username: Option<String>,
    device_id: &str,
    hostname_label: &str,
    org: &OrgContext,
    now: SystemTime,
    access_ttl: Duration,
    refresh_ttl: Duration,
    authenticated_at: &str,
    key: Option<(&str, &str)>,
) -> Result<IssuedCredentials, AuthError> {
    let now_text = rfc3339_utc(now);
    // RFC 3339 UTC text in one fixed format sorts in time order.
    let within_key = |expires_at: String| match key {
        Some((_, key_expires_at)) => expires_at.min(key_expires_at.to_owned()),
        None => expires_at,
    };
    let access_expires_at = within_key(rfc3339_utc(now + access_ttl));
    let refresh_expires_at = within_key(rfc3339_utc(now + refresh_ttl));

    let grant_id = Uuid::new_v4().to_string();
    let refresh_secret = new_secret(REFRESH_TOKEN_PREFIX);
    let refresh_hash = hash_secret(&refresh_secret);
    transaction
        .execute(
            "INSERT INTO refresh_credentials
             (grant_id, device_id, account_id, org_id, refresh_hash, issued_at, expires_at,
              authenticated_at, key_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                grant_id,
                device_id,
                account_id,
                org.org_id,
                refresh_hash.as_slice(),
                now_text,
                refresh_expires_at,
                authenticated_at,
                key.map(|(key_id, _)| key_id)
            ],
        )
        .map_err(|_| AuthError::Internal)?;

    remove_expired(transaction, now)?;

    let access_token = new_secret(ACCESS_TOKEN_PREFIX);
    let access_hash = hash_secret(&access_token);
    transaction
        .execute(
            "INSERT INTO access_tokens
             (token_hash, account_id, device_id, grant_id, org_id, issued_at, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                access_hash.as_slice(),
                account_id,
                device_id,
                grant_id,
                org.org_id,
                now_text,
                access_expires_at
            ],
        )
        .map_err(|_| AuthError::Internal)?;

    Ok(IssuedCredentials {
        account_id: account_id.to_owned(),
        username,
        issuer: issuer.to_owned(),
        subject: subject.to_owned(),
        device_id: device_id.to_owned(),
        hostname_label: hostname_label.to_owned(),
        grant_id,
        access_token,
        access_expires_at,
        refresh_secret,
        refresh_expires_at,
        organisation_id: Some(org.org_id.clone()),
        organisation_name: Some(org.name.clone()),
    })
}

/// How long a token is still known after it ran out.
const KEEP_EXPIRED: Duration = Duration::from_secs(24 * 60 * 60);
/// More than one renewal adds, so that an older server catches up as well.
const REMOVE_AT_ONCE: usize = 100;

/// Remove access tokens and used secrets that ran out long ago. The last secret
/// of each computer stays: it still says why a sign-in ended. A script gets a
/// new one with each use of its key, and the key itself says that.
fn remove_expired(
    transaction: &rusqlite::Transaction<'_>,
    now: SystemTime,
) -> Result<(), AuthError> {
    let before = rfc3339_utc(
        now.checked_sub(KEEP_EXPIRED)
            .unwrap_or(SystemTime::UNIX_EPOCH),
    );
    for (table, which) in [
        ("access_tokens", ""),
        (
            "refresh_credentials",
            "(consumed_at IS NOT NULL OR key_id IS NOT NULL) AND ",
        ),
    ] {
        transaction
            .execute(
                &format!(
                    "DELETE FROM {table} WHERE rowid IN
                         (SELECT rowid FROM {table} WHERE {which}expires_at < ?1
                          ORDER BY expires_at LIMIT {REMOVE_AT_ONCE})"
                ),
                params![before],
            )
            .map_err(|_| AuthError::Internal)?;
    }
    Ok(())
}

/// A computer connects again. Whoever still has an old credential of it is not
/// that computer. The old ones are removed, because a revoked one that is shown
/// again would end the new sign-in as well.
pub(crate) fn forget_device_credentials(
    transaction: &rusqlite::Transaction<'_>,
    device_id: &str,
    org_id: &str,
    now_text: &str,
) -> Result<(), AuthError> {
    revoke_device_credentials(transaction, device_id, org_id, now_text)?;
    transaction
        .execute(
            "DELETE FROM refresh_credentials WHERE device_id = ?1 AND org_id = ?2",
            params![device_id, org_id],
        )
        .map_err(|_| AuthError::Internal)?;
    Ok(())
}

fn revoke_device_credentials(
    transaction: &rusqlite::Transaction<'_>,
    device_id: &str,
    org_id: &str,
    now_text: &str,
) -> Result<(), AuthError> {
    transaction
        .execute(
            "UPDATE refresh_credentials SET revoked_at = ?1
             WHERE device_id = ?2 AND org_id = ?3 AND revoked_at IS NULL",
            params![now_text, device_id, org_id],
        )
        .map_err(|_| AuthError::Internal)?;
    // A browser opened from this computer ends with it.
    for table in ["access_tokens", "web_sessions"] {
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
    // Ending device credentials (refresh reuse, logout, or invite reconnect)
    // must also end open agent sessions, coordinator leases, and work claims
    // in the same IMMEDIATE transaction (4SS47-001).
    crate::server::tenancy::end_device_sessions(transaction, org_id, device_id, now_text)?;
    Ok(())
}

/// True for the device entry behind a script key.
pub(crate) fn is_script_device(
    connection: &Connection,
    device_id: &str,
) -> Result<bool, AuthError> {
    connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM script_keys WHERE device_id = ?1)",
            params![device_id],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)
}

/// Reuse detection revokes the device's organisation grant. `revoked_by` stays
/// NULL so a later refresh reports F-019's `grant_revoked` rather than an
/// administrator's `device_revoked`.
fn revoke_grant(
    transaction: &rusqlite::Transaction<'_>,
    device_id: &str,
    org_id: &str,
    now_text: &str,
) -> Result<(), AuthError> {
    transaction
        .execute(
            "UPDATE device_org_grants
             SET state = 'revoked', revoked_at = ?1, revoked_by_account_id = NULL
             WHERE device_id = ?2 AND org_id = ?3 AND state = 'active'",
            params![now_text, device_id, org_id],
        )
        .map_err(|_| AuthError::Internal)?;
    Ok(())
}

struct RefreshRow {
    grant_id: String,
    device_id: String,
    account_id: String,
    org_id: String,
    consumed_at: Option<String>,
    revoked_at: Option<String>,
    expires_at: String,
    authenticated_at: String,
    username: Option<String>,
    issuer: String,
    subject: String,
    hostname_label: String,
    device_revoked_at: Option<String>,
    org_name: String,
    grant_state: Option<String>,
    grant_revoked_by: Option<String>,
    membership_role: Option<String>,
    membership_kind: Option<String>,
    membership_state: Option<String>,
    key_id: Option<String>,
    key_expires_at: Option<String>,
    key_revoked_at: Option<String>,
}

struct SessionRow {
    account_id: String,
    device_id: String,
    credential_id: String,
    expires_at: String,
    org_id: String,
    revoked_at: Option<String>,
    device_revoked_at: Option<String>,
    role: Option<String>,
    kind: Option<String>,
    membership_state: Option<String>,
    org_name: String,
    grant_state: Option<String>,
    grant_revoked_by: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::Clock;
    use crate::server::test_support::{self, FixedClock, migrated_connection};
    use rusqlite::params;

    const ISSUER: &str = "https://id.example.test";
    const ORG_NAME: &str = "Synthetic A";

    fn seed_org(connection: &Connection) -> String {
        let org_id = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO organisations (org_id, name, created_at)
                 VALUES (?1, ?2, '2026-01-01T00:00:00Z')",
                params![org_id, ORG_NAME],
            )
            .expect("organisation");
        org_id
    }

    fn seed_membership(connection: &Connection, org_id: &str, subject: &str) -> String {
        let account_id: String = match connection
            .query_row(
                "SELECT account_id FROM accounts WHERE issuer = ?1 AND subject = ?2",
                params![ISSUER, subject],
                |row| row.get(0),
            )
            .optional()
            .expect("account lookup")
        {
            Some(account_id) => account_id,
            None => {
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
        };
        connection
            .execute(
                "INSERT INTO org_memberships
                 (org_id, account_id, role, kind, state, created_at, updated_at)
                 VALUES (?1, ?2, 'admin', 'human', 'active', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![org_id, account_id],
            )
            .expect("membership");
        account_id
    }

    fn seed(connection: &Connection) -> String {
        let org_id = seed_org(connection);
        seed_membership(connection, &org_id, "subject-1");
        org_id
    }

    /// Connect subject-1 to the only organisation it belongs to.
    fn connect(
        connection: &mut Connection,
        now: u64,
        device_id: Option<String>,
    ) -> Result<IssuedCredentials, AuthError> {
        let (org_id, account_id): (String, String) = connection
            .query_row(
                "SELECT m.org_id, m.account_id FROM org_memberships m
                 JOIN accounts a ON a.account_id = m.account_id
                 WHERE a.subject = 'subject-1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("one membership");
        connect_as(connection, &org_id, &account_id, now, device_id)
    }

    fn connect_as(
        connection: &mut Connection,
        org_id: &str,
        account_id: &str,
        now: u64,
        device_id: Option<String>,
    ) -> Result<IssuedCredentials, AuthError> {
        let now = std::time::UNIX_EPOCH + Duration::from_secs(now);
        test_support::connect(connection, org_id, account_id, device_id, now)
    }

    #[test]
    fn generates_prefixed_opaque_secrets_and_hashes_them() {
        let secret = new_secret(ACCESS_TOKEN_PREFIX);
        assert!(secret.starts_with(ACCESS_TOKEN_PREFIX));
        assert!(is_well_formed(&secret, ACCESS_TOKEN_PREFIX));
        assert_eq!(secret.len(), ACCESS_TOKEN_PREFIX.len() + 43);
        assert_ne!(
            new_secret(ACCESS_TOKEN_PREFIX),
            new_secret(ACCESS_TOKEN_PREFIX)
        );
        assert_eq!(hash_secret(&secret), hash_secret(&secret));
        assert_ne!(
            hash_secret(&secret),
            hash_secret(&new_secret(ACCESS_TOKEN_PREFIX))
        );
        assert_eq!(hash_secret(&secret).len(), 32);
    }

    #[test]
    fn rejects_malformed_token_shapes() {
        for (secret, prefix) in [
            ("", ACCESS_TOKEN_PREFIX),
            ("pqr_abc", ACCESS_TOKEN_PREFIX),
            ("pqa_", ACCESS_TOKEN_PREFIX),
            ("pqa_abc$", ACCESS_TOKEN_PREFIX),
            (
                &format!("pqa_{}", "a".repeat(MAX_TOKEN_LENGTH)),
                ACCESS_TOKEN_PREFIX,
            ),
        ] {
            assert!(!is_well_formed(secret, prefix), "{secret}");
        }
    }

    #[test]
    fn connecting_creates_a_device_and_hashed_credentials_for_the_resolved_org() {
        let mut connection = migrated_connection();
        let org_id = seed(&connection);
        let clock = FixedClock::at(1_000);
        let issued = connect(&mut connection, 1_000, None).expect("exchange");

        assert!(issued.access_token.starts_with(ACCESS_TOKEN_PREFIX));
        assert!(issued.refresh_secret.starts_with(REFRESH_TOKEN_PREFIX));
        assert_eq!(issued.subject, "subject-1");
        assert_eq!(issued.issuer, ISSUER);
        assert_eq!(issued.organisation_id.as_deref(), Some(org_id.as_str()));
        assert_eq!(issued.organisation_name.as_deref(), Some(ORG_NAME));

        let stored: Vec<(i64, Vec<u8>)> = {
            let mut statement = connection
                .prepare("SELECT length(refresh_hash), refresh_hash FROM refresh_credentials")
                .unwrap();
            statement
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].0, 32);
        assert_eq!(stored[0].1, hash_secret(&issued.refresh_secret).to_vec());
        assert_ne!(stored[0].1, issued.refresh_secret.as_bytes());

        let access: Vec<Vec<u8>> = {
            let mut statement = connection
                .prepare("SELECT token_hash FROM access_tokens")
                .unwrap();
            statement
                .query_map([], |row| row.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        assert_eq!(access.len(), 1);
        assert_eq!(access[0], hash_secret(&issued.access_token).to_vec());

        let context = lookup_context(&connection, &hash_secret(&issued.access_token), clock.now())
            .expect("lookup")
            .expect("context");
        assert_eq!(context.account_id, issued.account_id);
        assert_eq!(context.device_id, issued.device_id);
        assert_eq!(context.credential_id, issued.grant_id);
        assert_eq!(context.org.org_id, org_id);
        assert_eq!(context.org.name, ORG_NAME);
        assert_eq!(context.org.role, OrgRole::Admin);
        assert_eq!(context.org.kind, OrgKind::Human);

        let grants: i64 = connection
            .query_row("SELECT count(*) FROM device_org_grants", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(grants, 1, "exchange creates one active device grant");
    }

    #[test]
    fn reuses_a_presented_device_only_for_the_same_account_and_not_when_revoked() {
        let mut connection = migrated_connection();
        let org_id = seed(&connection);
        let other_account = seed_membership(&connection, &org_id, "subject-2");
        let first = connect(&mut connection, 1_000, None).expect("first");

        let second =
            connect(&mut connection, 1_100, Some(first.device_id.clone())).expect("second");
        assert_eq!(second.device_id, first.device_id, "same account reuses");

        let other = connect_as(
            &mut connection,
            &org_id,
            &other_account,
            1_200,
            Some(first.device_id.clone()),
        )
        .expect("other account");
        assert_ne!(
            other.device_id, first.device_id,
            "other account gets a new device"
        );

        connection
            .execute(
                "UPDATE devices SET revoked_at = '2026-01-01T00:00:00Z' WHERE device_id = ?1",
                params![first.device_id],
            )
            .unwrap();
        let third = connect(&mut connection, 1_300, Some(first.device_id.clone())).expect("third");
        assert_ne!(
            third.device_id, first.device_id,
            "revoked device is replaced"
        );
    }

    #[test]
    fn refresh_rotates_and_preserves_the_pinned_organisation() {
        let mut connection = migrated_connection();
        let org_id = seed(&connection);
        let issued = connect(&mut connection, 1_000, None).expect("exchange");
        let now = std::time::UNIX_EPOCH + Duration::from_secs(1_100);

        let rotated = refresh(
            &mut connection,
            &issued.refresh_secret,
            now,
            Duration::from_secs(900),
            Duration::from_secs(2_592_000),
        )
        .expect("refresh");
        assert_ne!(rotated.refresh_secret, issued.refresh_secret);
        assert_ne!(rotated.access_token, issued.access_token);
        assert_eq!(rotated.device_id, issued.device_id);
        assert_eq!(rotated.subject, "subject-1");
        assert_eq!(rotated.issuer, ISSUER);
        assert_eq!(rotated.organisation_id.as_deref(), Some(org_id.as_str()));

        // The new access token works; the old one was not revoked by rotation
        // (rotation is not reuse detection).
        let context = lookup_context(&connection, &hash_secret(&rotated.access_token), now)
            .expect("lookup")
            .expect("context");
        assert_eq!(context.credential_id, rotated.grant_id);
        assert_eq!(context.org.org_id, org_id);
        assert_eq!(context.org.role, OrgRole::Admin);
        assert_eq!(context.org.kind, OrgKind::Human);

        // Reusing the consumed secret is refused, revokes the device's
        // credentials for the organisation and revokes the grant.
        let error = refresh(
            &mut connection,
            &issued.refresh_secret,
            now,
            Duration::from_secs(900),
            Duration::from_secs(2_592_000),
        )
        .expect_err("reuse");
        assert_eq!(error, AuthError::RefreshReuse);

        let revoked: i64 = connection
            .query_row(
                "SELECT count(*) FROM refresh_credentials WHERE device_id = ?1 AND org_id = ?2 AND revoked_at IS NOT NULL",
                params![issued.device_id, org_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(revoked, 2, "both the old and the rotated grant are revoked");
        let active_access: i64 = connection
            .query_row(
                "SELECT count(*) FROM access_tokens WHERE device_id = ?1 AND org_id = ?2 AND revoked_at IS NULL",
                params![issued.device_id, org_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(active_access, 0);
        let grant_state: String = connection
            .query_row(
                "SELECT state FROM device_org_grants WHERE device_id = ?1 AND org_id = ?2",
                params![issued.device_id, org_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(grant_state, "revoked");

        assert_eq!(
            lookup_context(&connection, &hash_secret(&rotated.access_token), now)
                .expect_err("reuse revokes the access token"),
            AuthError::GrantRevoked
        );

        let error = refresh(
            &mut connection,
            &rotated.refresh_secret,
            now,
            Duration::from_secs(900),
            Duration::from_secs(2_592_000),
        )
        .expect_err("revoked");
        assert_eq!(error, AuthError::GrantRevoked);
    }

    #[test]
    fn a_renewal_whose_answer_was_lost_can_be_repeated() {
        let mut connection = migrated_connection();
        seed(&connection);
        let issued = connect(&mut connection, 1_000, None).expect("exchange");
        let at = |seconds| std::time::UNIX_EPOCH + Duration::from_secs(seconds);
        let ttl = Duration::from_secs(900);
        let mut renew = |secret: &str, seconds| {
            let settled = settled_refresh(&connection, secret, at(seconds)).expect("reader");
            let result = refresh(&mut connection, secret, at(seconds), ttl, ttl * 9_999);
            assert_eq!(settled.is_none(), result.is_ok() || settled.is_none());
            result
        };
        let lost = renew(&issued.refresh_secret, 1_100).expect("renewal");
        let second = renew(&issued.refresh_secret, 1_130).expect("repeated");
        // The chain goes on from the answer that arrived.
        let third = renew(&second.refresh_secret, 2_000).expect("next");
        // Used again after that, it was copied.
        assert_eq!(
            renew(&issued.refresh_secret, 2_010).unwrap_err(),
            AuthError::RefreshReuse
        );
        assert!(renew(&third.refresh_secret, 2_020).is_err());

        // Whoever got the answer that seemed lost is found out by using it.
        let issued = connect(&mut connection, 3_000, None).expect("exchange");
        let mut renew =
            |secret: &str, seconds| refresh(&mut connection, secret, at(seconds), ttl, ttl * 9_999);
        let taken = renew(&issued.refresh_secret, 3_100).expect("renewal");
        let kept = renew(&issued.refresh_secret, 3_110).expect("repeated");
        assert!(renew(&taken.refresh_secret, 3_120).is_err());
        assert!(renew(&kept.refresh_secret, 3_130).is_err());

        // And after an hour it is too late.
        let issued = connect(&mut connection, 5_000, None).expect("exchange");
        let mut renew =
            |secret: &str, seconds| refresh(&mut connection, secret, at(seconds), ttl, ttl * 9_999);
        renew(&issued.refresh_secret, 5_100).expect("renewal");
        assert_eq!(
            renew(&issued.refresh_secret, 8_701).unwrap_err(),
            AuthError::RefreshReuse
        );
        drop(lost);
    }

    #[test]
    fn what_ran_out_long_ago_is_removed() {
        let mut connection = migrated_connection();
        seed(&connection);
        let at = |seconds| std::time::UNIX_EPOCH + Duration::from_secs(seconds);
        let day = 86_400;
        let (access, refresh_ttl) = (Duration::from_secs(900), Duration::from_secs(3 * day));
        // This one is never used again. Its secret still says why it ended.
        connect(&mut connection, 1_000, None).expect("another computer");
        let issued = connect(&mut connection, 1_000, None).expect("exchange");
        let mut secret = issued.refresh_secret.to_string();
        for renewal in 1..=80 {
            let next = refresh(
                &mut connection,
                &secret,
                at(1_000 + renewal * day),
                access,
                refresh_ttl,
            )
            .expect("renewal");
            secret = next.refresh_secret.to_string();
        }
        let count = |sql: &str| -> i64 {
            connection
                .query_row(sql, [], |row| row.get(0))
                .expect("count")
        };
        assert!(count("SELECT count(*) FROM access_tokens") <= 3);
        assert!(count("SELECT count(*) FROM refresh_credentials") <= 7);
        assert_eq!(
            count("SELECT count(*) FROM refresh_credentials WHERE consumed_at IS NULL"),
            2
        );
        for (table, which) in [
            ("access_tokens", ""),
            (
                "refresh_credentials",
                "(consumed_at IS NOT NULL OR key_id IS NOT NULL) AND ",
            ),
        ] {
            let plan: String = connection
                .query_row(
                    &format!(
                        "EXPLAIN QUERY PLAN SELECT rowid FROM {table}
                         WHERE {which}expires_at < '2026' ORDER BY expires_at"
                    ),
                    [],
                    |row| row.get(3),
                )
                .expect("plan");
            assert!(plan.contains("_by_expiry"), "{plan}");
        }
    }

    #[test]
    fn refresh_preserves_the_membership_role_and_kind() {
        let mut connection = migrated_connection();
        let org_id = seed(&connection);
        connection
            .execute(
                "UPDATE org_memberships SET role = 'admin', kind = 'workload'
                 WHERE org_id = ?1",
                params![org_id],
            )
            .unwrap();
        let issued = connect(&mut connection, 1_000, None).expect("exchange");
        let now = std::time::UNIX_EPOCH + Duration::from_secs(1_100);
        let rotated = refresh(
            &mut connection,
            &issued.refresh_secret,
            now,
            Duration::from_secs(900),
            Duration::from_secs(2_592_000),
        )
        .expect("refresh");
        let context = lookup_context(&connection, &hash_secret(&rotated.access_token), now)
            .expect("lookup")
            .expect("context");
        assert_eq!(context.org.org_id, org_id);
        assert_eq!(context.org.role, OrgRole::Admin);
        assert_eq!(context.org.kind, OrgKind::Workload);
    }

    #[test]
    fn refresh_rejects_an_expired_grant() {
        let mut connection = migrated_connection();
        seed(&connection);
        let issued = connect(&mut connection, 1_000, None).expect("exchange");
        let later = std::time::UNIX_EPOCH + Duration::from_secs(1_000 + 2_592_000 + 1);
        let error = refresh(
            &mut connection,
            &issued.refresh_secret,
            later,
            Duration::from_secs(900),
            Duration::from_secs(2_592_000),
        )
        .expect_err("expired");
        assert_eq!(error, AuthError::TokenExpired);
    }

    #[test]
    fn logout_revokes_only_the_pinned_organisation_and_is_idempotent() {
        let mut connection = migrated_connection();
        let first = seed_org(&connection);
        let second = seed_org(&connection);
        let account_id = seed_membership(&connection, &first, "subject-1");
        seed_membership(&connection, &second, "subject-1");
        let issued =
            connect_as(&mut connection, &first, &account_id, 1_000, None).expect("first org");
        let other = connect_as(
            &mut connection,
            &second,
            &account_id,
            1_000,
            Some(issued.device_id.clone()),
        )
        .expect("second org");

        let now = std::time::UNIX_EPOCH + Duration::from_secs(2_000);
        logout(&mut connection, &issued.refresh_secret, now).expect("logout");

        let check_now = std::time::UNIX_EPOCH + Duration::from_secs(1_100);
        assert!(
            lookup_context(&connection, &hash_secret(&issued.access_token), check_now)
                .expect("lookup")
                .is_none(),
            "a revoked access token is no longer accepted"
        );
        assert!(
            lookup_context(&connection, &hash_secret(&other.access_token), check_now)
                .expect("lookup")
                .is_some(),
            "another organisation on the same device keeps working"
        );
        let error = refresh(
            &mut connection,
            &issued.refresh_secret,
            now,
            Duration::from_secs(900),
            Duration::from_secs(2_592_000),
        )
        .expect_err("revoked");
        assert_eq!(error, AuthError::GrantRevoked);

        logout(&mut connection, &issued.refresh_secret, now).expect("idempotent logout");
        assert_eq!(
            logout(&mut connection, &new_secret(REFRESH_TOKEN_PREFIX), now).unwrap_err(),
            AuthError::InvalidToken
        );
    }

    #[test]
    fn an_administrator_device_revocation_fails_the_next_request_and_refresh() {
        let mut connection = migrated_connection();
        let org_id = seed(&connection);
        let issued = connect(&mut connection, 1_000, None).expect("exchange");
        let now = std::time::UNIX_EPOCH + Duration::from_secs(1_100);
        connection
            .execute(
                "UPDATE device_org_grants
                 SET state = 'revoked', revoked_at = '2026-01-01T00:18:20Z',
                     revoked_by_account_id = ?1
                 WHERE device_id = ?2 AND org_id = ?3",
                params![issued.account_id, issued.device_id, org_id],
            )
            .unwrap();

        assert_eq!(
            lookup_context(&connection, &hash_secret(&issued.access_token), now)
                .expect_err("device revoked"),
            AuthError::DeviceRevoked
        );
        assert_eq!(
            refresh(
                &mut connection,
                &issued.refresh_secret,
                now,
                Duration::from_secs(900),
                Duration::from_secs(2_592_000),
            )
            .expect_err("refresh refused"),
            AuthError::DeviceRevoked
        );
    }

    #[test]
    fn a_disabled_or_removed_membership_is_account_disabled() {
        let mut connection = migrated_connection();
        let org_id = seed(&connection);
        let issued = connect(&mut connection, 1_000, None).expect("exchange");
        connection
            .execute(
                "UPDATE org_memberships SET state = 'disabled' WHERE org_id = ?1 AND account_id = ?2",
                params![org_id, issued.account_id],
            )
            .unwrap();
        assert_eq!(
            lookup_context(
                &connection,
                &hash_secret(&issued.access_token),
                std::time::UNIX_EPOCH + Duration::from_secs(1_100),
            )
            .expect_err("disabled"),
            AuthError::AccountDisabled
        );
        assert_eq!(
            refresh(
                &mut connection,
                &issued.refresh_secret,
                std::time::UNIX_EPOCH + Duration::from_secs(1_100),
                Duration::from_secs(900),
                Duration::from_secs(2_592_000),
            )
            .expect_err("refresh refused for a disabled membership"),
            AuthError::AccountDisabled
        );
    }

    #[test]
    fn lookup_reports_unknown_and_expired_access_tokens() {
        let mut connection = migrated_connection();
        seed(&connection);
        let issued = connect(&mut connection, 1_000, None).expect("exchange");
        let hash = hash_secret(&issued.access_token);

        assert!(
            lookup_context(&connection, &[0u8; 32], FixedClock::at(1_000).now())
                .expect("unknown")
                .is_none()
        );
        assert_eq!(
            lookup_context(
                &connection,
                &hash,
                std::time::UNIX_EPOCH + Duration::from_secs(1_000 + 901)
            )
            .unwrap_err(),
            AuthError::TokenExpired
        );
    }

    #[test]
    fn a_failed_connection_leaves_no_partial_state() {
        let mut connection = migrated_connection();
        seed(&connection);
        connection
            .execute_batch(
                "CREATE TEMP TRIGGER test_fail_access BEFORE INSERT ON access_tokens
                 BEGIN SELECT RAISE(ABORT, 'synthetic failure'); END;",
            )
            .unwrap();
        let error = connect(&mut connection, 1_000, None).expect_err("failed");
        assert_eq!(error, AuthError::Internal);
        for table in [
            "accounts",
            "devices",
            "refresh_credentials",
            "access_tokens",
            "device_org_grants",
        ] {
            let count: i64 = connection
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .unwrap();
            let expected = if table == "accounts" { 1 } else { 0 };
            assert_eq!(count, expected, "{table} after rollback");
        }
        let unused: bool = connection
            .query_row("SELECT connected_at IS NULL FROM invites", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert!(unused, "the link still works after a failure");
    }

    #[test]
    fn debug_output_redacts_tokens() {
        let mut connection = migrated_connection();
        seed(&connection);
        let issued = connect(&mut connection, 1_000, None).expect("exchange");
        let debug = format!("{issued:?}");
        assert!(debug.contains("<redacted>"));
        assert!(!debug.contains(&*issued.access_token));
        assert!(!debug.contains(&*issued.refresh_secret));
    }

    #[test]
    fn cycle46_repeat_refresh_access_revocation_uses_device_index() {
        let connection = migrated_connection();
        let mut stmt = connection
            .prepare(&format!(
                "EXPLAIN QUERY PLAN {REVOKE_REPEAT_ACCESS_TOKENS_SQL}"
            ))
            .expect("prepare");
        let plan = stmt
            .query_map(
                params!["2026-01-01T00:00:00Z", "dev-1", "org-1", "grant-1"],
                |row| row.get::<_, String>(3),
            )
            .expect("query plan")
            .map(|r| r.expect("row"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            plan.contains("access_by_device (device_id=? AND org_id=?)")
                && !plan.contains("SCAN access_tokens"),
            "REVOKE_REPEAT_ACCESS_TOKENS_SQL must probe access_by_device, got:\n{plan}"
        );
    }

    #[test]
    fn cycle47_reuse_logout_reconnect_and_revoke_end_sessions_leases_and_claims() {
        let mut connection = migrated_connection();
        seed(&connection);
        let now_text = "2026-01-01T00:00:00Z";
        let expires_text = "2026-01-01T00:05:00Z";
        let channel_id = Uuid::new_v4().to_string();
        let agent_id = Uuid::new_v4().to_string();
        let msg_id = Uuid::new_v4().to_string();
        let event_id = Uuid::new_v4().to_string();

        let issued = connect(&mut connection, 1_767_225_600, None).expect("exchange");
        let org_id = issued.organisation_id.clone().unwrap();
        connection
            .execute(
                "INSERT INTO channels (channel_id, org_id, name, state, head_seq, created_at)
                 VALUES (?1, ?2, 'ops', 'open', 0, ?3)",
                params![&channel_id, &org_id, now_text],
            )
            .expect("channel");
        connection
            .execute(
                "INSERT INTO channel_agents (agent_id, channel_id, account_id, state, created_at)
                 VALUES (?1, ?2, ?3, 'active', ?4)",
                params![&agent_id, &channel_id, &issued.account_id, now_text],
            )
            .expect("agent");
        connection
            .execute(
                "INSERT INTO events (event_id, channel_id, seq, kind, created_at, payload)
                 VALUES (?1, ?2, 1, 'message_published', ?3, '{}')",
                params![&event_id, &channel_id, now_text],
            )
            .expect("event");
        connection
            .execute(
                "UPDATE channels SET head_seq = 1 WHERE channel_id = ?1",
                params![&channel_id],
            )
            .expect("head_seq");
        connection
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, parent_id, sender_agent_id,
                  recipient_agent_id, kind, requires_response, subject, body, created_at)
                 VALUES (?1, ?2, ?2, NULL, ?3, ?3, 'question', 1, 'subj', 'hi', ?4)",
                params![&channel_id, &msg_id, &agent_id, now_text],
            )
            .expect("msg");

        let seed_open = |conn: &Connection, device_id: &str| -> (String, String, String, String) {
            let sid = Uuid::new_v4().to_string();
            let lid = Uuid::new_v4().to_string();
            let cid = Uuid::new_v4().to_string();
            let eid = Uuid::new_v4().to_string();
            conn.execute(
                "INSERT INTO agent_sessions
                 (session_id, org_id, channel_id, account_id, agent_id, device_id,
                  hostname_label, tool_label, started_at, last_seen)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'dev-host', 'cli', ?7, ?7)",
                params![
                    &sid,
                    &org_id,
                    &channel_id,
                    &issued.account_id,
                    &agent_id,
                    device_id,
                    now_text
                ],
            )
            .expect("session");
            conn.execute(
                "INSERT INTO coordinator_leases
                 (channel_id, lease_id, holder_agent_id, session_id, device_id,
                  fencing, granted_at, expires_at, state)
                 VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6, ?7, 'active')",
                params![
                    &channel_id,
                    &lid,
                    &agent_id,
                    &sid,
                    device_id,
                    now_text,
                    expires_text
                ],
            )
            .expect("lease");
            conn.execute(
                "INSERT INTO claims
                 (channel_id, message_id, lease_id, holder_agent_id, session_id, device_id,
                  fencing, state, granted_at, expires_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, 'active', ?7, ?8)",
                params![
                    &channel_id,
                    &msg_id,
                    &cid,
                    &agent_id,
                    &sid,
                    device_id,
                    now_text,
                    expires_text
                ],
            )
            .expect("claim");
            conn.execute(
                "INSERT INTO claim_effects
                 (channel_id, effect_id, message_id, lease_id, fencing, holder_agent_id,
                  effect_ref, phase, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 1, ?5, 'ext-1', 'started', ?6, ?6)",
                params![&channel_id, &eid, &msg_id, &cid, &agent_id, now_text],
            )
            .expect("effect");
            (sid, lid, cid, eid)
        };
        let assert_all_ended =
            |conn: &Connection, sid: &str, lid: &str, cid: &str, eid: &str, label: &str| {
                let revoked: Option<String> = conn
                    .query_row(
                        "SELECT revoked_at FROM agent_sessions WHERE session_id = ?1",
                        params![sid],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert!(revoked.is_some(), "{label}: agent_session must be revoked");
                let lease_state: String = conn
                    .query_row(
                        "SELECT state FROM coordinator_leases WHERE lease_id = ?1",
                        params![lid],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_ne!(lease_state, "active", "{label}: coordinator_lease must end");
                let claim_state: String = conn
                    .query_row(
                        "SELECT state FROM claims WHERE lease_id = ?1",
                        params![cid],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_ne!(claim_state, "active", "{label}: claim must end");
                let effect_phase: String = conn
                    .query_row(
                        "SELECT phase FROM claim_effects WHERE effect_id = ?1",
                        params![eid],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_eq!(
                    effect_phase, "uncertain",
                    "{label}: started effect must become uncertain"
                );
            };

        // 1. Refresh-token reuse revokes open session, lease, claim, and promotes effect.
        let at_sec = |secs: u64| SystemTime::UNIX_EPOCH + Duration::from_secs(secs);
        let access_ttl = Duration::from_secs(900);
        let refresh_ttl = Duration::from_secs(86_400);
        let rotated = refresh(
            &mut connection,
            &issued.refresh_secret,
            at_sec(1_767_225_610),
            access_ttl,
            refresh_ttl,
        )
        .expect("rotate");
        // Mark the replacement credential arrived so replay is treated as reuse, not lost-response repeat.
        let _ = lookup_context(
            &connection,
            &hash_secret(&rotated.access_token),
            at_sec(1_767_225_615),
        )
        .expect("lookup");
        let (sid, lid, cid, eid) = seed_open(&connection, &issued.device_id);
        let reuse = refresh(
            &mut connection,
            &issued.refresh_secret,
            at_sec(1_767_225_620),
            access_ttl,
            refresh_ttl,
        );
        assert_eq!(reuse.err(), Some(AuthError::RefreshReuse));
        assert_all_ended(&connection, &sid, &lid, &cid, &eid, "refresh_reuse");

        // 2. revoke_device_transaction even on an already-revoked grant ends lingering sessions.
        let (sid2, lid2, cid2, eid2) = seed_open(&connection, &issued.device_id);
        {
            let tx = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .unwrap();
            crate::server::tenancy::revoke_device_transaction(
                &tx,
                &org_id,
                &issued.device_id,
                Some(&issued.account_id),
                "2026-01-01T00:01:00Z",
            )
            .expect("idempotent revoke");
            tx.commit().unwrap();
        }
        assert_all_ended(
            &connection,
            &sid2,
            &lid2,
            &cid2,
            &eid2,
            "already_revoked_device",
        );

        // 3. logout ends open session/lease/claim, and settled_logout does not
        //    short-circuit while an open agent session remains.
        let reconnected = connect(
            &mut connection,
            1_767_225_700,
            Some(issued.device_id.clone()),
        )
        .expect("reconnect");
        let (sid3, lid3, cid3, eid3) = seed_open(&connection, &reconnected.device_id);
        // Simulate credentials already revoked while an open agent session remains.
        connection
            .execute(
                "UPDATE refresh_credentials SET revoked_at = ?1 WHERE device_id = ?2",
                params!["2026-01-01T00:02:00Z", &reconnected.device_id],
            )
            .unwrap();
        connection
            .execute(
                "UPDATE access_tokens SET revoked_at = ?1 WHERE device_id = ?2",
                params!["2026-01-01T00:02:00Z", &reconnected.device_id],
            )
            .unwrap();
        assert!(
            settled_logout(
                &connection,
                &reconnected.refresh_secret,
                at_sec(1_767_225_710)
            )
            .expect("settled_logout")
            .is_none(),
            "settled_logout must not short-circuit while an open agent session remains"
        );
        logout(
            &mut connection,
            &reconnected.refresh_secret,
            at_sec(1_767_225_710),
        )
        .expect("logout");
        assert_all_ended(&connection, &sid3, &lid3, &cid3, &eid3, "logout");

        // 4. forget_device_credentials (invite reconnect) ends open session/lease/claim.
        let (sid4, lid4, cid4, eid4) = seed_open(&connection, &reconnected.device_id);
        {
            let tx = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .unwrap();
            forget_device_credentials(&tx, &reconnected.device_id, &org_id, "2026-01-01T00:03:00Z")
                .expect("forget");
            tx.commit().unwrap();
        }
        assert_all_ended(
            &connection,
            &sid4,
            &lid4,
            &cid4,
            &eid4,
            "forget_device_credentials",
        );
    }

    #[test]
    fn cycle47_device_org_grants_and_has_credentials_plans() {
        let connection = migrated_connection();
        let plan_for = |sql: &str, params_vec: &[&dyn rusqlite::ToSql]| -> String {
            let mut stmt = connection
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .expect("prepare");
            stmt.query_map(
                rusqlite::params_from_iter(params_vec.iter().copied()),
                |row| row.get::<_, String>(3),
            )
            .expect("plan")
            .map(|r| r.expect("row"))
            .collect::<Vec<_>>()
            .join("\n")
        };

        let hash = [0u8; 32];
        let hash_slice = hash.as_slice();
        let lookup_plan = plan_for(
            "SELECT t.account_id, g.state
             FROM access_tokens t
             JOIN devices d ON d.device_id = t.device_id
             JOIN organisations o ON o.org_id = t.org_id
             LEFT JOIN org_memberships m ON m.org_id = t.org_id AND m.account_id = t.account_id
             LEFT JOIN device_org_grants g ON g.device_id = t.device_id AND g.org_id = t.org_id
             WHERE t.token_hash = ?1",
            &[&hash_slice],
        );
        assert!(
            lookup_plan.contains("device_org_grants_by_device")
                && !lookup_plan.contains("device_org_grants_by_org"),
            "lookup_context must probe device_org_grants_by_device:\n{lookup_plan}"
        );

        let dev = "dev-1";
        let org = "org-1";
        let creds_plan = plan_for(
            "SELECT EXISTS(SELECT 1 FROM refresh_credentials
                           WHERE device_id = ?1 AND org_id = ?2 AND revoked_at IS NULL)
                 OR EXISTS(SELECT 1 FROM access_tokens
                           WHERE device_id = ?1 AND org_id = ?2 AND revoked_at IS NULL)
                 OR EXISTS(SELECT 1 FROM web_sessions
                           WHERE device_id = ?1 AND org_id = ?2 AND revoked_at IS NULL)
                 OR EXISTS(SELECT 1 FROM web_links WHERE device_id = ?1 AND org_id = ?2)
                 OR EXISTS(SELECT 1 FROM agent_sessions
                           WHERE org_id = ?2 AND device_id = ?1
                             AND ended_at IS NULL AND revoked_at IS NULL)",
            &[&dev, &org],
        );
        assert!(
            creds_plan.contains("web_links_by_device")
                && creds_plan.contains("agent_sessions_open_by_device")
                && !creds_plan.contains("SCAN web_links")
                && !creds_plan.contains("SCAN agent_sessions"),
            "has_credentials must use schema 25 indexes:\n{creds_plan}"
        );
    }
}
