//! Opaque credentials: generation, hashing and the transactional credential
//! lifecycle.
//!
//! Tokens are 32 random bytes encoded as base64url without padding and carry a
//! `pqa_` (access) or `pqr_` (refresh) prefix. Only SHA-256 hashes are stored.
//! Every operation below is one `BEGIN IMMEDIATE` transaction. Replay refusal
//! and credential issue share the exchange transaction; refresh rotation is one
//! transaction; reuse detection revokes the device's credentials before it
//! returns. A lost refresh response is not retryable: retrying the consumed
//! secret is treated as reuse.

use crate::server::auth::SessionContext;
use crate::server::auth::config::MAX_CLOCK_SKEW_SECONDS;
use crate::server::error::AuthError;
use crate::server::events::rfc3339_utc;
use base64::Engine;
use rand::RngCore;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::fmt;
use std::time::{Duration, SystemTime};
use uuid::Uuid;
use zeroize::Zeroizing;

pub const ACCESS_TOKEN_PREFIX: &str = "pqa_";
pub const REFRESH_TOKEN_PREFIX: &str = "pqr_";
pub const TOKEN_RANDOM_BYTES: usize = 32;
pub const MAX_TOKEN_LENGTH: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExchangeInput {
    pub issuer: String,
    pub subject: String,
    pub username: Option<String>,
    pub id_token_hash: [u8; 32],
    pub id_token_expires_at: i64,
    pub requested_device_id: Option<String>,
    pub hostname_label: String,
    pub platform: Option<String>,
    pub organisation_id: Option<String>,
    pub now: SystemTime,
    pub access_ttl: Duration,
    pub refresh_ttl: Duration,
}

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
    crate::server::auth::oidc::hash_bytes(secret.as_bytes())
}

pub fn is_well_formed(secret: &str, prefix: &str) -> bool {
    secret.len() > prefix.len()
        && secret.len() <= MAX_TOKEN_LENGTH
        && secret.starts_with(prefix)
        && secret[prefix.len()..]
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

/// Issue the account, device, refresh credential and access token for a
/// verified identity token. Replay refusal shares this transaction, so a
/// duplicate ID token writes nothing.
pub fn exchange(
    connection: &mut Connection,
    input: &ExchangeInput,
) -> Result<IssuedCredentials, AuthError> {
    let now_text = rfc3339_utc(input.now);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;

    // Drop replay rows only once no accepted clock skew could still validate
    // the token. Deleting at `exp` alone would reopen a replay window for a
    // token presented inside the configured skew.
    let replay_floor = input
        .now
        .checked_sub(Duration::from_secs(MAX_CLOCK_SKEW_SECONDS))
        .unwrap_or(std::time::UNIX_EPOCH);
    transaction
        .execute(
            "DELETE FROM exchanged_id_tokens WHERE expires_at < ?1",
            params![rfc3339_utc(replay_floor)],
        )
        .map_err(|_| AuthError::Internal)?;
    let replayed: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM exchanged_id_tokens WHERE token_hash = ?1)",
            params![input.id_token_hash.as_slice()],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)?;
    if replayed {
        return Err(AuthError::IdTokenReplayed);
    }
    transaction
        .execute(
            "INSERT INTO exchanged_id_tokens (token_hash, expires_at) VALUES (?1, ?2)",
            params![
                input.id_token_hash.as_slice(),
                rfc3339_utc(unix_to_system(input.id_token_expires_at))
            ],
        )
        .map_err(|_| AuthError::Internal)?;

    let account_id = upsert_account(
        &transaction,
        &input.issuer,
        &input.subject,
        input.username.as_deref(),
        &now_text,
    )?;

    let device_id = resolve_device(
        &transaction,
        &account_id,
        input.requested_device_id.as_deref(),
        &input.hostname_label,
        input.platform.as_deref(),
        &now_text,
    )?;

    let credentials = issue_credentials(
        &transaction,
        &account_id,
        &input.issuer,
        &input.subject,
        input.username.clone(),
        &device_id,
        &input.hostname_label,
        input.now,
        input.access_ttl,
        input.refresh_ttl,
    )?;

    transaction.commit().map_err(|_| AuthError::Internal)?;

    Ok(IssuedCredentials {
        organisation_id: input.organisation_id.clone(),
        ..credentials
    })
}

/// Rotate a refresh secret. A consumed or revoked secret revokes every active
/// credential and access token for the device before returning an error.
pub fn refresh(
    connection: &mut Connection,
    refresh_secret: &str,
    now: SystemTime,
    access_ttl: Duration,
    refresh_ttl: Duration,
) -> Result<IssuedCredentials, AuthError> {
    let now_text = rfc3339_utc(now);
    let hash = hash_secret(refresh_secret);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;

    let row = transaction
        .query_row(
            "SELECT r.grant_id, r.device_id, r.account_id, r.consumed_at, r.revoked_at,
                    r.expires_at, a.username, a.issuer, a.subject, d.hostname_label,
                    d.revoked_at
             FROM refresh_credentials r
             JOIN accounts a ON a.account_id = r.account_id
             JOIN devices d ON d.device_id = r.device_id
             WHERE r.refresh_hash = ?1",
            params![hash.as_slice()],
            |row| {
                Ok(RefreshRow {
                    grant_id: row.get(0)?,
                    device_id: row.get(1)?,
                    account_id: row.get(2)?,
                    consumed_at: row.get(3)?,
                    revoked_at: row.get(4)?,
                    expires_at: row.get(5)?,
                    username: row.get(6)?,
                    issuer: row.get(7)?,
                    subject: row.get(8)?,
                    hostname_label: row.get(9)?,
                    device_revoked_at: row.get(10)?,
                })
            },
        )
        .optional()
        .map_err(|_| AuthError::Internal)?
        .ok_or(AuthError::InvalidToken)?;

    if row.consumed_at.is_some() {
        revoke_device(&transaction, &row.device_id, &now_text)?;
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Err(AuthError::RefreshReuse);
    }
    if row.revoked_at.is_some() || row.device_revoked_at.is_some() {
        revoke_device(&transaction, &row.device_id, &now_text)?;
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Err(AuthError::GrantRevoked);
    }
    if row.expires_at <= now_text {
        return Err(AuthError::TokenExpired);
    }

    let new_grant_id = Uuid::new_v4().to_string();
    let updated = transaction
        .execute(
            "UPDATE refresh_credentials
             SET consumed_at = ?1, replaced_by = ?2
             WHERE grant_id = ?3 AND consumed_at IS NULL",
            params![now_text, new_grant_id, row.grant_id],
        )
        .map_err(|_| AuthError::Internal)?;
    if updated == 0 {
        // Another writer consumed it first. The single-writer thread makes
        // this unreachable in production; treat it as reuse and revoke.
        revoke_device(&transaction, &row.device_id, &now_text)?;
        transaction.commit().map_err(|_| AuthError::Internal)?;
        return Err(AuthError::RefreshReuse);
    }

    transaction
        .execute(
            "UPDATE devices SET last_seen_at = ?1, updated_at = ?1 WHERE device_id = ?2",
            params![now_text, row.device_id],
        )
        .map_err(|_| AuthError::Internal)?;

    let credentials = issue_credentials(
        &transaction,
        &row.account_id,
        &row.issuer,
        &row.subject,
        row.username,
        &row.device_id,
        &row.hostname_label,
        now,
        access_ttl,
        refresh_ttl,
    )?;
    transaction.commit().map_err(|_| AuthError::Internal)?;

    Ok(IssuedCredentials {
        organisation_id: None,
        ..credentials
    })
}

/// Revoke one device's refresh credentials and access tokens. Idempotent: an
/// already-revoked secret still returns success.
pub fn logout(
    connection: &mut Connection,
    refresh_secret: &str,
    now: SystemTime,
) -> Result<(), AuthError> {
    let now_text = rfc3339_utc(now);
    let hash = hash_secret(refresh_secret);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)?;

    let device_id: Option<String> = transaction
        .query_row(
            "SELECT device_id FROM refresh_credentials WHERE refresh_hash = ?1",
            params![hash.as_slice()],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;
    let device_id = device_id.ok_or(AuthError::InvalidToken)?;

    revoke_device(&transaction, &device_id, &now_text)?;
    transaction.commit().map_err(|_| AuthError::Internal)?;
    Ok(())
}

/// Validate an access token hash and return its session context. Expired,
/// revoked or unknown tokens fail closed.
pub fn lookup_session(
    connection: &Connection,
    token_hash: &[u8; 32],
    now: SystemTime,
) -> Result<Option<SessionContext>, AuthError> {
    let now_text = rfc3339_utc(now);
    let row = connection
        .query_row(
            "SELECT t.account_id, t.device_id, t.grant_id, t.expires_at,
                    a.issuer, a.subject, a.username, d.hostname_label, d.revoked_at
             FROM access_tokens t
             JOIN accounts a ON a.account_id = t.account_id
             JOIN devices d ON d.device_id = t.device_id
             WHERE t.token_hash = ?1 AND t.revoked_at IS NULL",
            params![token_hash.as_slice()],
            |row| {
                Ok(SessionRow {
                    account_id: row.get(0)?,
                    device_id: row.get(1)?,
                    grant_id: row.get(2)?,
                    expires_at: row.get(3)?,
                    issuer: row.get(4)?,
                    subject: row.get(5)?,
                    username: row.get(6)?,
                    hostname_label: row.get(7)?,
                    device_revoked_at: row.get(8)?,
                })
            },
        )
        .optional()
        .map_err(|_| AuthError::Internal)?;

    let Some(row) = row else {
        return Ok(None);
    };
    if row.device_revoked_at.is_some() {
        return Err(AuthError::GrantRevoked);
    }
    if row.expires_at <= now_text {
        return Err(AuthError::TokenExpired);
    }
    Ok(Some(SessionContext {
        account_id: row.account_id,
        device_id: row.device_id,
        grant_id: row.grant_id,
        expires_at: row.expires_at,
        issuer: row.issuer,
        subject: row.subject,
        username: row.username,
        hostname_label: row.hostname_label,
    }))
}

fn upsert_account(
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

fn resolve_device(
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
                "SELECT device_id FROM devices
                 WHERE device_id = ?1 AND account_id = ?2 AND revoked_at IS NULL",
                params![requested, account_id],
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

#[allow(clippy::too_many_arguments)] // Explicit inputs keep the single credential transaction readable.
fn issue_credentials(
    transaction: &rusqlite::Transaction<'_>,
    account_id: &str,
    issuer: &str,
    subject: &str,
    username: Option<String>,
    device_id: &str,
    hostname_label: &str,
    now: SystemTime,
    access_ttl: Duration,
    refresh_ttl: Duration,
) -> Result<IssuedCredentials, AuthError> {
    let now_text = rfc3339_utc(now);
    let access_expires_at = rfc3339_utc(now + access_ttl);
    let refresh_expires_at = rfc3339_utc(now + refresh_ttl);

    let grant_id = Uuid::new_v4().to_string();
    let refresh_secret = new_secret(REFRESH_TOKEN_PREFIX);
    let refresh_hash = hash_secret(&refresh_secret);
    transaction
        .execute(
            "INSERT INTO refresh_credentials
             (grant_id, device_id, account_id, refresh_hash, issued_at, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                grant_id,
                device_id,
                account_id,
                refresh_hash.as_slice(),
                now_text,
                refresh_expires_at
            ],
        )
        .map_err(|_| AuthError::Internal)?;

    let access_token = new_secret(ACCESS_TOKEN_PREFIX);
    let access_hash = hash_secret(&access_token);
    transaction
        .execute(
            "INSERT INTO access_tokens
             (token_hash, account_id, device_id, grant_id, issued_at, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                access_hash.as_slice(),
                account_id,
                device_id,
                grant_id,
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
        organisation_id: None,
    })
}

fn revoke_device(
    transaction: &rusqlite::Transaction<'_>,
    device_id: &str,
    now_text: &str,
) -> Result<(), AuthError> {
    transaction
        .execute(
            "UPDATE refresh_credentials SET revoked_at = ?1
             WHERE device_id = ?2 AND revoked_at IS NULL",
            params![now_text, device_id],
        )
        .map_err(|_| AuthError::Internal)?;
    transaction
        .execute(
            "UPDATE access_tokens SET revoked_at = ?1
             WHERE device_id = ?2 AND revoked_at IS NULL",
            params![now_text, device_id],
        )
        .map_err(|_| AuthError::Internal)?;
    Ok(())
}

fn unix_to_system(seconds: i64) -> SystemTime {
    if seconds >= 0 {
        SystemTime::UNIX_EPOCH + Duration::from_secs(seconds as u64)
    } else {
        SystemTime::UNIX_EPOCH - Duration::from_secs(seconds.unsigned_abs())
    }
}

struct RefreshRow {
    grant_id: String,
    device_id: String,
    account_id: String,
    consumed_at: Option<String>,
    revoked_at: Option<String>,
    expires_at: String,
    username: Option<String>,
    issuer: String,
    subject: String,
    hostname_label: String,
    device_revoked_at: Option<String>,
}

struct SessionRow {
    account_id: String,
    device_id: String,
    grant_id: String,
    expires_at: String,
    issuer: String,
    subject: String,
    username: Option<String>,
    hostname_label: String,
    device_revoked_at: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::Clock;
    use crate::server::test_support::{FixedClock, migrated_connection};

    const ISSUER: &str = "https://id.example.test";

    fn input(now: u64, device_id: Option<String>) -> ExchangeInput {
        ExchangeInput {
            issuer: ISSUER.to_owned(),
            subject: "subject-1".to_owned(),
            username: Some("synthetic-user".to_owned()),
            id_token_hash: [7u8; 32],
            id_token_expires_at: (now + 600) as i64,
            requested_device_id: device_id,
            hostname_label: "synthetic-host".to_owned(),
            platform: Some("linux".to_owned()),
            organisation_id: None,
            now: std::time::UNIX_EPOCH + Duration::from_secs(now),
            access_ttl: Duration::from_secs(900),
            refresh_ttl: Duration::from_secs(2_592_000),
        }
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
    fn exchange_creates_account_device_and_hashed_credentials() {
        let mut connection = migrated_connection();
        let clock = FixedClock::at(1_000);
        let issued = exchange(&mut connection, &input(1_000, None)).expect("exchange");

        assert!(issued.access_token.starts_with(ACCESS_TOKEN_PREFIX));
        assert!(issued.refresh_secret.starts_with(REFRESH_TOKEN_PREFIX));
        assert_eq!(issued.username.as_deref(), Some("synthetic-user"));
        assert_eq!(issued.subject, "subject-1");
        assert_eq!(issued.issuer, ISSUER);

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

        let session = lookup_session(&connection, &hash_secret(&issued.access_token), clock.now())
            .expect("lookup")
            .expect("session");
        assert_eq!(session.account_id, issued.account_id);
        assert_eq!(session.device_id, issued.device_id);
        assert_eq!(session.subject, "subject-1");
        assert_eq!(session.hostname_label, "synthetic-host");
    }

    #[test]
    fn refuses_a_replay_inside_the_clock_skew_window() {
        let mut connection = migrated_connection();
        let mut first = input(1_000, None);
        first.id_token_expires_at = 1_000;
        exchange(&mut connection, &first).expect("first");

        // The token is still accepted by the validator at exp + skew, so its
        // replay row must survive the cleanup and refuse the second exchange.
        let mut replay = input(1_030, None);
        replay.id_token_expires_at = 1_000;
        assert_eq!(
            exchange(&mut connection, &replay).unwrap_err(),
            AuthError::IdTokenReplayed
        );
    }

    #[test]
    fn refuses_a_replayed_id_token_before_writing_credentials() {
        let mut connection = migrated_connection();
        exchange(&mut connection, &input(1_000, None)).expect("first");
        let error = exchange(&mut connection, &input(1_000, None)).expect_err("replay");
        assert_eq!(error, AuthError::IdTokenReplayed);

        let refresh_count: i64 = connection
            .query_row("SELECT count(*) FROM refresh_credentials", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(refresh_count, 1);
        let account_count: i64 = connection
            .query_row("SELECT count(*) FROM accounts", [], |row| row.get(0))
            .unwrap();
        assert_eq!(account_count, 1);
    }

    #[test]
    fn reuses_a_presented_device_only_for_the_same_account_and_not_when_revoked() {
        let mut connection = migrated_connection();
        let first = exchange(&mut connection, &input(1_000, None)).expect("first");

        let second = exchange(
            &mut connection,
            &ExchangeInput {
                id_token_hash: [8u8; 32],
                ..input(1_100, Some(first.device_id.clone()))
            },
        )
        .expect("second");
        assert_eq!(second.device_id, first.device_id, "same account reuses");

        let other = exchange(
            &mut connection,
            &ExchangeInput {
                id_token_hash: [9u8; 32],
                subject: "subject-2".to_owned(),
                ..input(1_200, Some(first.device_id.clone()))
            },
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
        let third = exchange(
            &mut connection,
            &ExchangeInput {
                id_token_hash: [10u8; 32],
                ..input(1_300, Some(first.device_id.clone()))
            },
        )
        .expect("third");
        assert_ne!(
            third.device_id, first.device_id,
            "revoked device is replaced"
        );
    }

    #[test]
    fn refresh_rotates_and_the_old_secret_is_rejected() {
        let mut connection = migrated_connection();
        let issued = exchange(&mut connection, &input(1_000, None)).expect("exchange");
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

        // The new access token works; the old one was not revoked by rotation
        // (rotation is not reuse detection).
        let session = lookup_session(&connection, &hash_secret(&rotated.access_token), now)
            .expect("lookup")
            .expect("session");
        assert_eq!(session.grant_id, rotated.grant_id);

        // Reusing the consumed secret is refused and revokes the device.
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
                "SELECT count(*) FROM refresh_credentials WHERE device_id = ?1 AND revoked_at IS NOT NULL",
                params![issued.device_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(revoked, 2, "both the old and the rotated grant are revoked");
        let active_access: i64 = connection
            .query_row(
                "SELECT count(*) FROM access_tokens WHERE device_id = ?1 AND revoked_at IS NULL",
                params![issued.device_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(active_access, 0);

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
    fn refresh_rejects_an_expired_grant() {
        let mut connection = migrated_connection();
        let issued = exchange(&mut connection, &input(1_000, None)).expect("exchange");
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
    fn logout_revokes_the_device_and_is_idempotent() {
        let mut connection = migrated_connection();
        let issued = exchange(&mut connection, &input(1_000, None)).expect("exchange");
        let now = std::time::UNIX_EPOCH + Duration::from_secs(2_000);
        logout(&mut connection, &issued.refresh_secret, now).expect("logout");

        assert!(
            lookup_session(&connection, &hash_secret(&issued.access_token), now)
                .expect("lookup")
                .is_none(),
            "a revoked access token is no longer accepted"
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
    fn lookup_reports_unknown_and_expired_access_tokens() {
        let mut connection = migrated_connection();
        let issued = exchange(&mut connection, &input(1_000, None)).expect("exchange");
        let hash = hash_secret(&issued.access_token);

        assert!(
            lookup_session(&connection, &[0u8; 32], FixedClock::at(1_000).now())
                .expect("unknown")
                .is_none()
        );
        assert_eq!(
            lookup_session(
                &connection,
                &hash,
                std::time::UNIX_EPOCH + Duration::from_secs(1_000 + 901)
            )
            .unwrap_err(),
            AuthError::TokenExpired
        );
    }

    #[test]
    fn a_failed_exchange_leaves_no_partial_state() {
        let mut connection = migrated_connection();
        connection
            .execute_batch(
                "CREATE TEMP TRIGGER test_fail_access BEFORE INSERT ON access_tokens
                 BEGIN SELECT RAISE(ABORT, 'synthetic failure'); END;",
            )
            .unwrap();
        let error = exchange(&mut connection, &input(1_000, None)).expect_err("failed");
        assert_eq!(error, AuthError::Internal);
        for table in [
            "accounts",
            "devices",
            "refresh_credentials",
            "access_tokens",
            "exchanged_id_tokens",
        ] {
            let count: i64 = connection
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(count, 0, "{table} must be empty after rollback");
        }
    }

    #[test]
    fn debug_output_redacts_tokens() {
        let mut connection = migrated_connection();
        let issued = exchange(&mut connection, &input(1_000, None)).expect("exchange");
        let debug = format!("{issued:?}");
        assert!(debug.contains("<redacted>"));
        assert!(!debug.contains(&*issued.access_token));
        assert!(!debug.contains(&*issued.refresh_secret));
    }
}
