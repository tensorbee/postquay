//! Browser sessions, passkey records and one-use links (F-067).
//!
//! The browser holds a random session cookie the page cannot read, and a
//! second random value the page repeats in a header on every change. Both are
//! stored only as hashes. A session opened from the command line can look but
//! not change anything: only a passkey or password proves that a person is present.

use super::passkeys::{Assertion, NewPasskey, Site};
use super::passwords::{self, Saved};
use crate::server::approvals::{self, ApprovalView};
use crate::server::auth::tokens::{self, hash_secret};
use crate::server::context::AuthContext;
use crate::server::error::AuthError;
use crate::server::events::rfc3339_utc;
use crate::server::membership;
use crate::server::people::{self, InvitePurpose};
use crate::server::tenancy;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rand::RngCore;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use std::time::{Duration, SystemTime};
use subtle::ConstantTimeEq;
use uuid::Uuid;
use zeroize::Zeroizing;

/// Challenges that may wait for an answer at once.
const MAX_CHALLENGES_PER_PERSON: i64 = 16;
const MAX_SIGN_IN_CHALLENGES: i64 = 4096;
const CHALLENGE_LIFETIME: Duration = Duration::from_secs(300);
const LINK_LIFETIME: Duration = Duration::from_secs(60);
const PERSON_SESSION: Duration = Duration::from_secs(7 * 86_400);
const LINK_SESSION: Duration = Duration::from_secs(12 * 3_600);
pub(crate) const BROWSER_PLATFORM: &str = "web";
pub const MAX_PASSKEY_LABEL: usize = 64;
const MAX_PASSKEYS: i64 = 20;
/// Adding a way in needs a sign-in this recent, so a browser somebody
/// left open cannot be given a permanent way in.
const RECENT_SIGN_IN: Duration = Duration::from_secs(10 * 60);

/// Refuse a new passkey, password, link, key or administrator from a browser whose person
/// signed in too long ago.
pub fn require_recent(session: &WebSession, now: SystemTime) -> Result<(), AuthError> {
    if session.strong && session.started_at > rfc3339_utc(now - RECENT_SIGN_IN) {
        Ok(())
    } else {
        Err(AuthError::PasskeyRequired)
    }
}

/// The same for a session as it is now. The request may have waited behind other
/// writes, and the browser may have been signed out meanwhile.
pub fn still_recent(
    connection: &Connection,
    session: &WebSession,
    now: SystemTime,
) -> Result<(), AuthError> {
    require_recent(&lookup_hash(connection, &session.session_hash, now)?, now)
}

/// One signed-in browser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebSession {
    pub context: AuthContext,
    /// True only after a passkey or password.
    pub strong: bool,
    pub session_hash: [u8; 32],
    pub started_at: String,
    csrf_hash: [u8; 32],
}

impl WebSession {
    /// A session of nobody, for tests that never look it up.
    #[cfg(test)]
    pub fn unknown(context: AuthContext) -> Self {
        Self {
            context,
            strong: false,
            session_hash: [0; 32],
            started_at: String::new(),
            csrf_hash: [0; 32],
        }
    }

    pub fn has_csrf(&self, value: &str) -> bool {
        hash_secret(value).ct_eq(&self.csrf_hash).into()
    }
}

/// The two secrets of a new session, set as cookies once.
pub struct NewSession {
    pub session: Zeroizing<String>,
    pub csrf: Zeroizing<String>,
    pub seconds: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChallengePurpose {
    Register,
    SignIn,
    Approve,
}

impl ChallengePurpose {
    fn as_str(self) -> &'static str {
        match self {
            Self::Register => "register",
            Self::SignIn => "sign_in",
            Self::Approve => "approve",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasskeyView {
    pub passkey_id: String,
    pub label: String,
    pub created_at: String,
    pub last_used_at: Option<String>,
}

fn internal<T>(result: rusqlite::Result<T>) -> Result<T, AuthError> {
    result.map_err(|_| AuthError::Internal)
}

pub(crate) fn begin(connection: &mut Connection) -> Result<Transaction<'_>, AuthError> {
    internal(connection.transaction_with_behavior(TransactionBehavior::Immediate))
}

fn random() -> Zeroizing<String> {
    let mut bytes = Zeroizing::new([0u8; 32]);
    rand::rngs::OsRng.fill_bytes(bytes.as_mut_slice());
    Zeroizing::new(URL_SAFE_NO_PAD.encode(bytes.as_slice()))
}

fn hash_from(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<[u8; 32]> {
    row.get(index)
}

/// What opened a browser session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Opened<'a> {
    /// A link from `postquay web`. The session may only look.
    Link,
    Password,
    Passkey(&'a str),
}

const PRUNE_EXPIRED_WEB_SESSIONS_SQL: &str = "DELETE FROM web_sessions WHERE rowid IN (
         SELECT rowid FROM web_sessions WHERE expires_at < ?1
         ORDER BY expires_at LIMIT 100)";

const PRUNE_EXPIRED_CHALLENGES_SQL: &str = "DELETE FROM passkey_challenges WHERE rowid IN (
         SELECT rowid FROM passkey_challenges WHERE expires_at < ?1
         ORDER BY expires_at LIMIT 100)";

const PRUNE_EXCESS_CHALLENGES_SQL: &str = "DELETE FROM passkey_challenges WHERE rowid IN (
         SELECT rowid FROM passkey_challenges WHERE account_id IS ?1
         ORDER BY rowid DESC LIMIT 100 OFFSET ?2)";

const PRUNE_EXPIRED_WEB_LINKS_SQL: &str = "DELETE FROM web_links WHERE rowid IN (
         SELECT rowid FROM web_links WHERE expires_at < ?1
         ORDER BY expires_at LIMIT 100)";

const REVOKE_PASSKEY_SESSIONS_SQL: &str = "UPDATE web_sessions SET revoked_at = ?1
     WHERE account_id = ?2 AND org_id = ?3 AND passkey_id = ?4 AND revoked_at IS NULL";

fn new_session(
    transaction: &Transaction<'_>,
    org_id: &str,
    account_id: &str,
    device_id: &str,
    opened: Opened<'_>,
    now: SystemTime,
) -> Result<NewSession, AuthError> {
    let (session, csrf) = (random(), random());
    let (lifetime, passkey_id) = match opened {
        Opened::Link => (LINK_SESSION, None),
        Opened::Password => (PERSON_SESSION, None),
        Opened::Passkey(passkey_id) => (PERSON_SESSION, Some(passkey_id)),
    };
    let now_text = rfc3339_utc(now);
    internal(transaction.execute(PRUNE_EXPIRED_WEB_SESSIONS_SQL, params![now_text]))?;
    internal(transaction.execute(
        "INSERT INTO web_sessions
             (session_hash, csrf_hash, org_id, account_id, device_id, strong, passkey_id,
              created_at, last_seen_at, expires_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8, ?9)",
        params![
            hash_secret(&session).as_slice(),
            hash_secret(&csrf).as_slice(),
            org_id,
            account_id,
            device_id,
            opened != Opened::Link,
            passkey_id,
            now_text,
            rfc3339_utc(now + lifetime)
        ],
    ))?;
    Ok(NewSession {
        session,
        csrf,
        seconds: lifetime.as_secs(),
    })
}

/// A browser is listed with the person's computers, so it can be ended there.
/// One entry covers every browser of that person.
fn browser_device(
    transaction: &Transaction<'_>,
    org_id: &str,
    account_id: &str,
    now_text: &str,
) -> Result<String, AuthError> {
    let existing: Option<String> = internal(
        transaction
            .query_row(
                "SELECT d.device_id FROM devices d
                 JOIN device_org_grants g ON g.device_id = d.device_id
                 WHERE d.account_id = ?1 AND d.platform = ?2 AND d.revoked_at IS NULL
                   AND g.org_id = ?3 AND g.state = 'active'
                 ORDER BY d.created_at LIMIT 1",
                params![account_id, BROWSER_PLATFORM, org_id],
                |row| row.get(0),
            )
            .optional(),
    )?;
    let device_id = tokens::resolve_device(
        transaction,
        account_id,
        existing.as_deref(),
        "Web browser",
        Some(BROWSER_PLATFORM),
        now_text,
    )?;
    let org = people::org_context(transaction, org_id, account_id)?;
    tenancy::ensure_device_grant(transaction, &device_id, account_id, &org, now_text)?;
    Ok(device_id)
}

/// Read a session cookie. Membership and the device are checked on every
/// request, so removing a person or computer ends the browser at once.
pub fn lookup(
    connection: &Connection,
    session: &str,
    now: SystemTime,
) -> Result<WebSession, AuthError> {
    lookup_hash(connection, &hash_secret(session), now)
}

pub fn lookup_hash(
    connection: &Connection,
    session_hash: &[u8; 32],
    now: SystemTime,
) -> Result<WebSession, AuthError> {
    type Row = (String, String, String, bool, [u8; 32], String, String);
    let row: Option<Row> = internal(
        connection
            .query_row(
                "SELECT s.org_id, s.account_id, s.device_id, s.strong, s.csrf_hash, s.expires_at,
                        s.created_at
                 FROM web_sessions s
                 JOIN devices d ON d.device_id = s.device_id AND d.revoked_at IS NULL
                 JOIN device_org_grants g ON g.device_id = s.device_id AND g.org_id = s.org_id
                      AND g.state = 'active'
                 JOIN org_memberships m ON m.org_id = s.org_id AND m.account_id = s.account_id
                      AND m.state = 'active'
                 WHERE s.session_hash = ?1 AND s.revoked_at IS NULL AND s.expires_at > ?2",
                params![session_hash.as_slice(), rfc3339_utc(now)],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        hash_from(row, 4)?,
                        row.get(5)?,
                        row.get(6)?,
                    ))
                },
            )
            .optional(),
    )?;
    let Some((org_id, account_id, device_id, strong, csrf_hash, expires_at, started_at)) = row
    else {
        return Err(AuthError::SignInRequired);
    };
    Ok(WebSession {
        context: AuthContext {
            org: people::org_context(connection, &org_id, &account_id)?,
            account_id,
            device_id,
            credential_id: "web".to_owned(),
            token_hash: None,
            expires_at,
        },
        strong,
        session_hash: *session_hash,
        started_at,
        csrf_hash,
    })
}

pub fn sign_out(
    connection: &mut Connection,
    session_hash: &[u8; 32],
    now: SystemTime,
) -> Result<(), AuthError> {
    internal(connection.execute(
        "UPDATE web_sessions SET revoked_at = ?1 WHERE session_hash = ?2 AND revoked_at IS NULL",
        params![rfc3339_utc(now), session_hash.as_slice()],
    ))?;
    Ok(())
}

/// End the session that a new one of the same browser replaces inside the
/// caller's `BEGIN IMMEDIATE` transaction in one atomic statement (ARCH49-003).
pub(crate) fn replace_in(
    transaction: &Transaction<'_>,
    old: &[u8; 32],
    new: &NewSession,
    now: SystemTime,
) -> Result<(), AuthError> {
    let new = hash_secret(&new.session);
    // Another person's downloads end with their session.
    internal(transaction.execute(
        "UPDATE web_sessions
         SET replaced_by = CASE
                 WHEN (account_id, org_id) =
                      (SELECT account_id, org_id FROM web_sessions WHERE session_hash = ?1)
                 THEN ?1
                 ELSE replaced_by
             END,
             revoked_at = ?2
         WHERE session_hash = ?3 AND revoked_at IS NULL",
        params![new.as_slice(), rfc3339_utc(now), old.as_slice()],
    ))?;
    Ok(())
}

/// End the session that a new one of the same browser replaces.
#[cfg(test)]
pub fn replace(
    connection: &mut Connection,
    old: &[u8; 32],
    new: &NewSession,
    now: SystemTime,
) -> Result<(), AuthError> {
    let transaction = begin(connection)?;
    replace_in(&transaction, old, new, now)?;
    internal(transaction.commit())
}

/// Whether what this session began may go on: it is valid, or the one that
/// replaced it is.
pub fn goes_on(
    connection: &Connection,
    session_hash: &[u8; 32],
    now: SystemTime,
) -> Result<(), AuthError> {
    let newest = internal(connection.query_row(
        "WITH RECURSIVE line(session_hash, step) AS (
             SELECT ?1, 0
             UNION ALL
             SELECT s.replaced_by, line.step + 1 FROM line
             JOIN web_sessions s ON s.session_hash = line.session_hash
             WHERE s.replaced_by IS NOT NULL AND line.step < 1000)
         SELECT session_hash FROM line ORDER BY step DESC LIMIT 1",
        params![session_hash.as_slice()],
        |row| hash_from(row, 0),
    ))?;
    lookup_hash(connection, &newest, now).map(|_| ())
}

fn new_challenge_in(
    transaction: &Transaction<'_>,
    purpose: ChallengePurpose,
    account_id: Option<&str>,
    subject: Option<&str>,
    now: SystemTime,
) -> Result<String, AuthError> {
    let challenge = random();
    internal(transaction.execute(PRUNE_EXPIRED_CHALLENGES_SQL, params![rfc3339_utc(now)]))?;
    // Only the newest are kept: for one person, or for everyone signing in.
    let keep = if account_id.is_some() {
        MAX_CHALLENGES_PER_PERSON
    } else {
        MAX_SIGN_IN_CHALLENGES
    };
    internal(transaction.execute(PRUNE_EXCESS_CHALLENGES_SQL, params![account_id, keep - 1]))?;
    internal(transaction.execute(
        "INSERT INTO passkey_challenges (challenge_hash, purpose, account_id, subject, expires_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            hash_secret(&challenge).as_slice(),
            purpose.as_str(),
            account_id,
            subject,
            rfc3339_utc(now + CHALLENGE_LIFETIME)
        ],
    ))?;
    Ok(challenge.to_string())
}

/// Make a random value for a passkey to sign once inside one `BEGIN IMMEDIATE`
/// transaction so prune, cap, and insert share a single fsync (ARCH49-003).
pub fn new_challenge(
    connection: &mut Connection,
    purpose: ChallengePurpose,
    account_id: Option<&str>,
    subject: Option<&str>,
    now: SystemTime,
) -> Result<String, AuthError> {
    let transaction = begin(connection)?;
    let challenge = new_challenge_in(&transaction, purpose, account_id, subject, now)?;
    internal(transaction.commit())?;
    Ok(challenge)
}

/// Spend a challenge. It must have been made for exactly this purpose, person
/// and subject.
fn spend_challenge(
    transaction: &Transaction<'_>,
    challenge: &str,
    purpose: ChallengePurpose,
    account_id: Option<&str>,
    subject: Option<&str>,
    now: SystemTime,
) -> Result<(), AuthError> {
    let spent = internal(transaction.execute(
        "DELETE FROM passkey_challenges
         WHERE challenge_hash = ?1 AND purpose = ?2 AND account_id IS ?3 AND subject IS ?4
           AND expires_at > ?5",
        params![
            hash_secret(challenge).as_slice(),
            purpose.as_str(),
            account_id,
            subject,
            rfc3339_utc(now)
        ],
    ))?;
    if spent == 1 {
        Ok(())
    } else {
        Err(AuthError::PasskeyRejected)
    }
}

/// Who a passkey or password is being added for.
pub enum Registrant {
    /// An unused link. Its code is checked again when the answer arrives.
    Invite(Zeroizing<String>),
    /// Someone who signed in a moment ago, by the hash of their session. It is
    /// looked up again each time, so a session that ended cannot add a passkey.
    Session([u8; 32]),
}

struct Registering {
    org_id: String,
    account_id: String,
    invite_id: Option<String>,
    /// What the challenge is tied to: this invite, or this browser session.
    subject: String,
    replaces: bool,
}

fn registrant(
    connection: &Connection,
    registrant: &Registrant,
    now: SystemTime,
) -> Result<Registering, AuthError> {
    match registrant {
        Registrant::Invite(code) => {
            let invite = people::view_invite(connection, code, now)?;
            if !invite.adds_passkey {
                return Err(AuthError::InviteConsumed);
            }
            Ok(Registering {
                org_id: invite.org_id,
                account_id: invite.account_id,
                subject: invite.invite_id.clone(),
                invite_id: Some(invite.invite_id),
                replaces: invite.purpose == InvitePurpose::Passkey,
            })
        }
        Registrant::Session(session_hash) => {
            let session = lookup_hash(connection, session_hash, now)?;
            require_recent(&session, now)?;
            Ok(Registering {
                org_id: session.context.org.org_id,
                account_id: session.context.account_id,
                subject: URL_SAFE_NO_PAD.encode(session_hash),
                invite_id: None,
                replaces: false,
            })
        }
    }
}

/// What the browser needs to create a passkey.
pub struct RegistrationStart {
    pub challenge: String,
    /// What the passkey calls its owner. It differs for each organisation, so
    /// a device keeps both passkeys of someone who belongs to two.
    pub user_id: [u8; 32],
    pub handle: String,
    pub name: String,
    pub existing: Vec<Vec<u8>>,
}

pub fn start_registration(
    connection: &mut Connection,
    who: &Registrant,
    now: SystemTime,
) -> Result<RegistrationStart, AuthError> {
    let transaction = begin(connection)?;
    let person = registrant(&transaction, who, now)?;
    let (handle, name): (String, String) = internal(transaction.query_row(
        "SELECT subject, COALESCE(username, subject) FROM accounts WHERE account_id = ?1",
        params![person.account_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    ))?;
    let existing = {
        let mut statement = internal(transaction.prepare(
            "SELECT credential_id FROM passkeys
             WHERE account_id = ?1 AND org_id = ?2",
        ))?;
        let rows = internal(
            statement.query_map(params![person.account_id, person.org_id], |row| row.get(0)),
        )?;
        internal(rows.collect::<Result<_, _>>())?
    };
    let challenge = new_challenge_in(
        &transaction,
        ChallengePurpose::Register,
        Some(&person.account_id),
        Some(&person.subject),
        now,
    )?;
    internal(transaction.commit())?;
    Ok(RegistrationStart {
        challenge,
        user_id: hash_secret(&format!("{}:{}", person.org_id, person.account_id)),
        handle,
        name,
        existing,
    })
}

/// Remove every way this person signs in and end the browsers they opened.
fn forget_ways_in(
    transaction: &Transaction<'_>,
    org_id: &str,
    account_id: &str,
    now_text: &str,
) -> Result<(), AuthError> {
    internal(transaction.execute(
        "DELETE FROM passkey_challenges WHERE account_id = ?1",
        params![account_id],
    ))?;
    for table in ["passkeys", "passwords"] {
        internal(transaction.execute(
            &format!("DELETE FROM {table} WHERE account_id = ?1 AND org_id = ?2"),
            params![account_id, org_id],
        ))?;
    }
    end_computer_links(transaction, org_id, account_id, now_text)?;
    end_browsers(transaction, org_id, account_id, None, now_text)
}

/// Whoever had the old password, passkey or browser may have made a link that
/// connects a computer as this person, and may still use it.
pub(crate) fn end_computer_links(
    transaction: &Transaction<'_>,
    org_id: &str,
    account_id: &str,
    now_text: &str,
) -> Result<(), AuthError> {
    internal(transaction.execute(
        "UPDATE invites SET revoked_at = ?3
         WHERE org_id = ?1 AND account_id = ?2 AND purpose = 'computer'
           AND connected_at IS NULL AND revoked_at IS NULL",
        params![org_id, account_id, now_text],
    ))?;
    Ok(())
}

/// End every browser that is open as this person, except `keep`. That includes
/// the ones `postquay web` opened, which may only look (WT58-002).
fn end_browsers(
    transaction: &Transaction<'_>,
    org_id: &str,
    account_id: &str,
    keep: Option<&[u8; 32]>,
    now_text: &str,
) -> Result<(), AuthError> {
    internal(transaction.execute(
        "UPDATE web_sessions SET revoked_at = ?1
         WHERE account_id = ?2 AND org_id = ?3 AND revoked_at IS NULL
           AND session_hash IS NOT ?4",
        params![now_text, account_id, org_id, keep.map(<[u8; 32]>::as_slice)],
    ))?;
    Ok(())
}

/// Note that a link has been used to create a way in.
fn spend_invite(
    transaction: &Transaction<'_>,
    person: &Registering,
    now_text: &str,
) -> Result<(), AuthError> {
    let Some(invite_id) = &person.invite_id else {
        return Ok(());
    };
    internal(transaction.execute(
        "UPDATE invites SET passkey_at = ?1 WHERE invite_id = ?2",
        params![now_text, invite_id],
    ))?;
    people::end_other_join_links(
        transaction,
        &person.org_id,
        &person.account_id,
        invite_id,
        now_text,
    )
}

fn save_password(
    transaction: &Transaction<'_>,
    org_id: &str,
    account_id: &str,
    hash: &str,
    now_text: &str,
) -> Result<(), AuthError> {
    internal(transaction.execute(
        "INSERT INTO passwords (org_id, account_id, hash, changed_at) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(org_id, account_id)
             DO UPDATE SET hash = excluded.hash, changed_at = excluded.changed_at",
        params![org_id, account_id, hash, now_text],
    ))?;
    Ok(())
}

pub(crate) fn join_with_password_in(
    transaction: &Transaction<'_>,
    code: Zeroizing<String>,
    hash: &str,
    now: SystemTime,
) -> Result<NewSession, AuthError> {
    let now_text = rfc3339_utc(now);
    let person = registrant(transaction, &Registrant::Invite(code), now)?;
    // Replacing a password always ends the browsers the old one opened and the
    // links it made.
    if person.replaces {
        forget_ways_in(transaction, &person.org_id, &person.account_id, &now_text)?;
    } else if passwords::of(transaction, &person.org_id, &person.account_id)?.is_some() {
        end_browsers(
            transaction,
            &person.org_id,
            &person.account_id,
            None,
            &now_text,
        )?;
        end_computer_links(transaction, &person.org_id, &person.account_id, &now_text)?;
    }
    save_password(
        transaction,
        &person.org_id,
        &person.account_id,
        hash,
        &now_text,
    )?;
    spend_invite(transaction, &person, &now_text)?;
    tenancy::write_audit(
        transaction,
        &person.org_id,
        Some(&person.account_id),
        if person.replaces {
            "passkey_reset"
        } else {
            "password_set"
        },
        Some(&person.account_id),
        None,
        &now_text,
    )?;
    open_for_password(transaction, &person.org_id, &person.account_id, now)
}

/// Save the password chosen on a link's page and sign this browser in. A reset
/// link replaces every earlier passkey and password.
#[cfg(test)]
pub fn join_with_password(
    connection: &mut Connection,
    code: Zeroizing<String>,
    hash: &str,
    now: SystemTime,
) -> Result<NewSession, AuthError> {
    let transaction = begin(connection)?;
    let session = join_with_password_in(&transaction, code, hash, now)?;
    internal(transaction.commit())?;
    Ok(session)
}

fn open_for_password(
    transaction: &Transaction<'_>,
    org_id: &str,
    account_id: &str,
    now: SystemTime,
) -> Result<NewSession, AuthError> {
    let device_id = browser_device(transaction, org_id, account_id, &rfc3339_utc(now))?;
    new_session(
        transaction,
        org_id,
        account_id,
        &device_id,
        Opened::Password,
        now,
    )
}

pub(crate) fn sign_in_with_password_in(
    transaction: &Transaction<'_>,
    checked: &Saved,
    now: SystemTime,
) -> Result<NewSession, AuthError> {
    if !passwords::is_current(transaction, checked)? {
        return Err(AuthError::WrongPassword);
    }
    // Refuses anyone who is no longer an active member.
    people::org_context(transaction, &checked.org_id, &checked.account_id)?;
    open_for_password(transaction, &checked.org_id, &checked.account_id, now)
}

/// Open a browser session for a password that was just checked.
#[cfg(test)]
pub fn sign_in_with_password(
    connection: &mut Connection,
    checked: &Saved,
    now: SystemTime,
) -> Result<NewSession, AuthError> {
    let transaction = begin(connection)?;
    let session = sign_in_with_password_in(&transaction, checked, now)?;
    internal(transaction.commit())?;
    Ok(session)
}

/// Set or change the signed-in person's password and sign out their other
/// browsers. `checked` is the current password, needed when there is one;
/// otherwise the sign-in must be recent.
pub fn change_password(
    connection: &mut Connection,
    session: &WebSession,
    checked: Option<&Saved>,
    hash: &str,
    now: SystemTime,
) -> Result<(), AuthError> {
    let (org_id, account_id) = (&session.context.org.org_id, &session.context.account_id);
    let now_text = rfc3339_utc(now);
    let transaction = begin(connection)?;
    // The session may have ended while the slow check ran.
    lookup_hash(&transaction, &session.session_hash, now)?;
    let had_one = passwords::of(&transaction, org_id, account_id)?.is_some();
    if had_one {
        let checked = checked.ok_or(AuthError::WrongPassword)?;
        if checked.account_id != *account_id
            || checked.org_id != *org_id
            || !passwords::is_current(&transaction, checked)?
        {
            return Err(AuthError::WrongPassword);
        }
    } else {
        require_recent(session, now)?;
    }
    save_password(&transaction, org_id, account_id, hash, &now_text)?;
    end_computer_links(&transaction, org_id, account_id, &now_text)?;
    end_browsers(
        &transaction,
        org_id,
        account_id,
        Some(&session.session_hash),
        &now_text,
    )?;
    tenancy::write_audit(
        &transaction,
        org_id,
        Some(account_id),
        if had_one {
            "password_change"
        } else {
            "password_set"
        },
        Some(account_id),
        None,
        &now_text,
    )?;
    internal(transaction.commit())
}

pub(super) fn verify_approval_password(
    transaction: &Transaction<'_>,
    session: &WebSession,
    checked: &Saved,
    now: SystemTime,
) -> Result<(), AuthError> {
    lookup_hash(transaction, &session.session_hash, now)?;
    if checked.account_id != session.context.account_id
        || checked.org_id != session.context.org.org_id
        || !passwords::is_current(transaction, checked)?
    {
        return Err(AuthError::WrongPassword);
    }
    Ok(())
}

/// Approve one deletion with a password that was just checked.
pub fn approve_with_password(
    connection: &mut Connection,
    session: &WebSession,
    approval_id: &str,
    checked: &Saved,
    now: SystemTime,
) -> Result<ApprovalView, AuthError> {
    let context = &session.context;
    let transaction = begin(connection)?;
    verify_approval_password(&transaction, session, checked, now)?;
    let view = approvals::approve_in(
        &transaction,
        approval_id,
        Some(&context.account_id),
        approvals::Method::Password,
        now,
    )?;
    internal(transaction.commit())?;
    Ok(view)
}

pub(crate) fn finish_registration_in(
    transaction: &Transaction<'_>,
    who: &Registrant,
    passkey: &NewPasskey,
    label: &str,
    now: SystemTime,
) -> Result<NewSession, AuthError> {
    let label = people::clean_name(label, MAX_PASSKEY_LABEL)?;
    let now_text = rfc3339_utc(now);
    let person = registrant(transaction, who, now)?;
    spend_challenge(
        transaction,
        &passkey.challenge,
        ChallengePurpose::Register,
        Some(&person.account_id),
        Some(&person.subject),
        now,
    )?;
    if person.replaces {
        forget_ways_in(transaction, &person.org_id, &person.account_id, &now_text)?;
    }
    let count: i64 = internal(transaction.query_row(
        "SELECT COUNT(*) FROM passkeys
         WHERE account_id = ?1 AND org_id = ?2",
        params![person.account_id, person.org_id],
        |row| row.get(0),
    ))?;
    if count >= MAX_PASSKEYS {
        return Err(AuthError::PasskeyRejected);
    }
    let passkey_id = Uuid::new_v4().to_string();
    let added = internal(transaction.execute(
        "INSERT INTO passkeys
             (passkey_id, org_id, account_id, credential_id, algorithm, public_key, sign_count,
              label, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT(credential_id) DO NOTHING",
        params![
            passkey_id,
            person.org_id,
            person.account_id,
            passkey.credential_id,
            passkey.algorithm,
            passkey.public_key,
            passkey.sign_count,
            label,
            now_text
        ],
    ))?;
    if added != 1 {
        return Err(AuthError::PasskeyRejected);
    }
    spend_invite(transaction, &person, &now_text)?;
    tenancy::write_audit(
        transaction,
        &person.org_id,
        Some(&person.account_id),
        if person.replaces {
            "passkey_reset"
        } else {
            "passkey_add"
        },
        Some(&person.account_id),
        None,
        &now_text,
    )?;
    let device_id = browser_device(transaction, &person.org_id, &person.account_id, &now_text)?;
    new_session(
        transaction,
        &person.org_id,
        &person.account_id,
        &device_id,
        Opened::Passkey(&passkey_id),
        now,
    )
}

/// Save a passkey and sign this browser in. A reset link replaces every earlier
/// passkey and password and ends every browser session they opened.
#[cfg(test)]
pub fn finish_registration(
    connection: &mut Connection,
    who: &Registrant,
    passkey: &NewPasskey,
    label: &str,
    now: SystemTime,
) -> Result<NewSession, AuthError> {
    let transaction = begin(connection)?;
    let session = finish_registration_in(&transaction, who, passkey, label, now)?;
    internal(transaction.commit())?;
    Ok(session)
}

/// The passkey behind a verified signature.
struct Signed {
    passkey_id: String,
    org_id: String,
    account_id: String,
}

/// Verify a signed challenge and return the passkey and its owner.
fn check_assertion(
    transaction: &Transaction<'_>,
    assertion: &Assertion,
    site: &Site,
    now: SystemTime,
) -> Result<Signed, AuthError> {
    type Row = (Signed, i64, Vec<u8>, u32);
    let row: Option<Row> = internal(
        transaction
            .query_row(
                "SELECT passkey_id, org_id, account_id, algorithm, public_key, sign_count
                 FROM passkeys WHERE credential_id = ?1",
                params![assertion.credential_id],
                |row| {
                    Ok((
                        Signed {
                            passkey_id: row.get(0)?,
                            org_id: row.get(1)?,
                            account_id: row.get(2)?,
                        },
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )
            .optional(),
    )?;
    let (signed, algorithm, key, last_count) = row.ok_or(AuthError::PasskeyRejected)?;
    let count = assertion.verify(algorithm, &key, last_count, site)?;
    internal(transaction.execute(
        "UPDATE passkeys SET sign_count = ?1, last_used_at = ?2 WHERE passkey_id = ?3",
        params![count, rfc3339_utc(now), signed.passkey_id],
    ))?;
    Ok(signed)
}

pub(crate) fn sign_in_in(
    transaction: &Transaction<'_>,
    assertion: &Assertion,
    site: &Site,
    now: SystemTime,
) -> Result<NewSession, AuthError> {
    spend_challenge(
        transaction,
        &assertion.challenge,
        ChallengePurpose::SignIn,
        None,
        None,
        now,
    )?;
    let signed = check_assertion(transaction, assertion, site, now)?;
    // Refuses anyone who is no longer an active member.
    people::org_context(transaction, &signed.org_id, &signed.account_id)?;
    let device_id = browser_device(
        transaction,
        &signed.org_id,
        &signed.account_id,
        &rfc3339_utc(now),
    )?;
    new_session(
        transaction,
        &signed.org_id,
        &signed.account_id,
        &device_id,
        Opened::Passkey(&signed.passkey_id),
        now,
    )
}

#[cfg(test)]
pub fn sign_in(
    connection: &mut Connection,
    assertion: &Assertion,
    site: &Site,
    now: SystemTime,
) -> Result<NewSession, AuthError> {
    let transaction = begin(connection)?;
    let session = sign_in_in(&transaction, assertion, site, now)?;
    internal(transaction.commit())?;
    Ok(session)
}

pub(super) fn verify_approval_passkey(
    transaction: &Transaction<'_>,
    session: &WebSession,
    subject: &str,
    assertion: &Assertion,
    site: &Site,
    now: SystemTime,
) -> Result<(), AuthError> {
    let context = &session.context;
    lookup_hash(transaction, &session.session_hash, now)?;
    spend_challenge(
        transaction,
        &assertion.challenge,
        ChallengePurpose::Approve,
        Some(&context.account_id),
        Some(subject),
        now,
    )?;
    let signed = check_assertion(transaction, assertion, site, now)?;
    if signed.account_id != context.account_id || signed.org_id != context.org.org_id {
        return Err(AuthError::PasskeyRejected);
    }
    Ok(())
}

/// Approve one deletion with a passkey signature made for that approval.
pub fn approve(
    connection: &mut Connection,
    session: &WebSession,
    approval_id: &str,
    assertion: &Assertion,
    site: &Site,
    now: SystemTime,
) -> Result<ApprovalView, AuthError> {
    let context = &session.context;
    let transaction = begin(connection)?;
    verify_approval_passkey(&transaction, session, approval_id, assertion, site, now)?;
    let view = approvals::approve_in(
        &transaction,
        approval_id,
        Some(&context.account_id),
        approvals::Method::Passkey,
        now,
    )?;
    internal(transaction.commit())?;
    Ok(view)
}

/// The one-use code behind `postquay web`. A script's key cannot open a
/// browser: the session would not end on the key's own date.
pub fn create_link(
    connection: &mut Connection,
    context: &AuthContext,
    now: SystemTime,
) -> Result<Zeroizing<String>, AuthError> {
    let transaction =
        internal(connection.transaction_with_behavior(TransactionBehavior::Immediate))?;
    if tokens::is_script_device(&transaction, &context.device_id)? {
        return Err(AuthError::Forbidden);
    }
    // The computer may have signed out since the request came in. That leaves its
    // place among the devices, so its token is what tells.
    let now_text = rfc3339_utc(now);
    let is_signed_in: bool = internal(transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM access_tokens
                       WHERE token_hash = ?1 AND revoked_at IS NULL AND expires_at > ?2)",
        params![
            context.token_hash.as_ref().map(<[u8; 32]>::as_slice),
            now_text
        ],
        |row| row.get(0),
    ))?;
    if !is_signed_in {
        return Err(AuthError::InvalidToken);
    }
    membership::require_active_member(&transaction, context)?;
    let code = people::new_code();
    internal(transaction.execute(PRUNE_EXPIRED_WEB_LINKS_SQL, params![now_text]))?;
    internal(transaction.execute(
        "DELETE FROM web_links WHERE device_id = ?1",
        params![context.device_id],
    ))?;
    internal(transaction.execute(
        "INSERT INTO web_links (code_hash, org_id, account_id, device_id, expires_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            hash_secret(&code).as_slice(),
            context.org.org_id,
            context.account_id,
            context.device_id,
            rfc3339_utc(now + LINK_LIFETIME)
        ],
    ))?;
    internal(transaction.commit())?;
    Ok(code)
}

pub(crate) fn redeem_link_in(
    transaction: &Transaction<'_>,
    code: &str,
    current: Option<&WebSession>,
    now: SystemTime,
) -> Result<Option<NewSession>, AuthError> {
    let row: Option<(String, String, String, String)> = internal(
        transaction
            .query_row(
                "DELETE FROM web_links WHERE code_hash = ?1
                 RETURNING org_id, account_id, device_id, expires_at",
                params![hash_secret(code).as_slice()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional(),
    )?;
    let (org_id, account_id, device_id, expires_at) = row.ok_or(AuthError::InviteNotFound)?;
    if expires_at <= rfc3339_utc(now) {
        return Err(AuthError::InviteExpired);
    }
    // Refuses anyone whose organisation membership is disabled or removed.
    people::org_context(transaction, &org_id, &account_id)?;
    let device_active: bool = internal(transaction.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM devices d
             JOIN device_org_grants g ON g.device_id = d.device_id AND g.org_id = ?2
             WHERE d.device_id = ?1 AND d.account_id = ?3
               AND d.revoked_at IS NULL AND g.state = 'active'
         )",
        params![&device_id, &org_id, &account_id],
        |row| row.get::<_, i64>(0),
    ))? != 0;
    if !device_active {
        return Err(AuthError::DeviceRevoked);
    }
    let keeps = current.is_some_and(|session| {
        session.strong
            && session.context.account_id == account_id
            && session.context.org.org_id == org_id
    });
    if keeps {
        Ok(None)
    } else {
        Ok(Some(new_session(
            transaction,
            &org_id,
            &account_id,
            &device_id,
            Opened::Link,
            now,
        )?))
    }
}

/// Spend the code and open a view-only session. A browser that is already signed
/// in as this person keeps that session and gets nothing new.
#[cfg(test)]
pub fn redeem_link(
    connection: &mut Connection,
    code: &str,
    current: Option<&WebSession>,
    now: SystemTime,
) -> Result<Option<NewSession>, AuthError> {
    let transaction = begin(connection)?;
    let session = redeem_link_in(&transaction, code, current, now)?;
    internal(transaction.commit())?;
    Ok(session)
}

pub fn list_passkeys(
    connection: &Connection,
    context: &AuthContext,
) -> Result<Vec<PasskeyView>, AuthError> {
    let mut statement = internal(connection.prepare(
        "SELECT passkey_id, label, created_at, last_used_at FROM passkeys
         WHERE account_id = ?1 AND org_id = ?2 ORDER BY created_at",
    ))?;
    let ids = params![context.account_id, context.org.org_id];
    let rows = internal(statement.query_map(ids, |row| {
        Ok(PasskeyView {
            passkey_id: row.get(0)?,
            label: row.get(1)?,
            created_at: row.get(2)?,
            last_used_at: row.get(3)?,
        })
    }))?;
    internal(rows.collect())
}

/// Remove one of the person's own passkeys and end every browser it
/// opened. The last way in stays, because without it only the server operator
/// could let them back in.
pub fn remove_passkey(
    connection: &mut Connection,
    session: &WebSession,
    passkey_id: &str,
    now: SystemTime,
) -> Result<(), AuthError> {
    let context = &session.context;
    let transaction = begin(connection)?;
    goes_on(&transaction, &session.session_hash, now)?;
    let passkeys = list_passkeys(&transaction, context)?;
    if !passkeys.iter().any(|entry| entry.passkey_id == passkey_id) {
        return Err(AuthError::NotFound);
    }
    if passkeys.len() == 1
        && passwords::of(&transaction, &context.org.org_id, &context.account_id)?.is_none()
    {
        return Err(AuthError::PasskeyRequired);
    }
    let now_text = rfc3339_utc(now);
    internal(transaction.execute(
        "DELETE FROM passkeys WHERE passkey_id = ?1",
        params![passkey_id],
    ))?;
    internal(transaction.execute(
        REVOKE_PASSKEY_SESSIONS_SQL,
        params![now_text, context.account_id, context.org.org_id, passkey_id],
    ))?;
    end_computer_links(
        &transaction,
        &context.org.org_id,
        &context.account_id,
        &now_text,
    )?;
    tenancy::write_audit(
        &transaction,
        &context.org.org_id,
        Some(&context.account_id),
        "passkey_remove",
        Some(&context.account_id),
        None,
        &now_text,
    )?;
    internal(transaction.commit())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::people::{Lifetimes, SetupInput, SetupOutcome};
    use crate::server::test_support::migrated_connection;
    use crate::server::web::passkeys::testing::SoftPasskey;
    use crate::server::web::passkeys::{read_assertion, register};

    fn at(seconds: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000 + seconds)
    }

    fn site() -> Site {
        Site::new("https://chat.example.com").expect("site")
    }

    fn set_up() -> (Connection, SetupOutcome) {
        let mut connection = migrated_connection();
        let input = SetupInput {
            organisation: "Acme".to_owned(),
            person: "Sam".to_owned(),
            public_origin: Some("https://chat.example.com".to_owned()),
        };
        let outcome = people::setup(&mut connection, &input, at(0)).expect("setup");
        (connection, outcome)
    }

    fn add(
        connection: &mut Connection,
        who: &Registrant,
        passkey: &SoftPasskey,
        now: SystemTime,
    ) -> Result<NewSession, AuthError> {
        let start = start_registration(connection, who, now)?;
        let created = register(&passkey.create(&start.challenge, &site()), &site())?;
        finish_registration(connection, who, &created, "Laptop", now)
    }

    fn enter(connection: &mut Connection, passkey: &SoftPasskey) -> Result<NewSession, AuthError> {
        let challenge = new_challenge(connection, ChallengePurpose::SignIn, None, None, at(20))?;
        let assertion = read_assertion(&passkey.sign(&challenge, &site()), &site())?;
        sign_in(connection, &assertion, &site(), at(20))
    }

    fn reset_code(connection: &mut Connection, outcome: &SetupOutcome) -> Zeroizing<String> {
        let transaction = begin(connection).expect("transaction");
        let code = people::create_invite(
            &transaction,
            &outcome.org_id,
            &outcome.account_id,
            InvitePurpose::Passkey,
            None,
            at(30),
        )
        .expect("reset");
        transaction.commit().expect("commit");
        code
    }

    #[test]
    fn an_invite_adds_one_passkey_that_signs_in() {
        let (mut connection, outcome) = set_up();
        let who = Registrant::Invite(outcome.code.clone());
        let passkey = SoftPasskey::new(7);
        let session = add(&mut connection, &who, &passkey, at(1)).expect("add");
        let seen = lookup(&connection, &session.session, at(2)).expect("session");
        assert!(seen.strong);
        assert_eq!(seen.context.account_id, outcome.account_id);
        assert!(seen.has_csrf(&session.csrf) && !seen.has_csrf("other"));
        assert_eq!(
            add(&mut connection, &who, &SoftPasskey::new(8), at(3)).err(),
            Some(AuthError::InviteConsumed)
        );

        let session = enter(&mut connection, &passkey).expect("sign in");
        assert!(lookup(&connection, &session.session, at(21)).is_ok());
        assert_eq!(
            lookup(&connection, &session.session, at(20 + 7 * 86_400)).err(),
            Some(AuthError::SignInRequired)
        );
        assert!(enter(&mut connection, &SoftPasskey::new(9)).is_err());
    }

    #[test]
    fn a_signed_challenge_is_spent_and_only_fits_its_purpose() {
        let (mut connection, outcome) = set_up();
        let who = Registrant::Invite(outcome.code.clone());
        let passkey = SoftPasskey::new(7);
        add(&mut connection, &who, &passkey, at(1)).expect("add");
        let challenge = new_challenge(
            &mut connection,
            ChallengePurpose::SignIn,
            None,
            None,
            at(20),
        )
        .expect("challenge");
        let assertion =
            read_assertion(&passkey.sign(&challenge, &site()), &site()).expect("signed");
        assert!(sign_in(&mut connection, &assertion, &site(), at(21)).is_ok());
        assert!(sign_in(&mut connection, &assertion, &site(), at(22)).is_err());

        // A signature made to approve something cannot sign anyone in.
        let challenge = new_challenge(
            &mut connection,
            ChallengePurpose::Approve,
            Some(&outcome.account_id),
            Some("approval"),
            at(20),
        )
        .expect("challenge");
        let assertion =
            read_assertion(&passkey.sign(&challenge, &site()), &site()).expect("signed");
        assert!(sign_in(&mut connection, &assertion, &site(), at(21)).is_err());
    }

    #[test]
    fn action_passkey_proof_is_bound_to_the_request_and_selected_decision() {
        let (mut connection, outcome) = set_up();
        let passkey = SoftPasskey::new(7);
        let opened = add(
            &mut connection,
            &Registrant::Invite(outcome.code.clone()),
            &passkey,
            at(1),
        )
        .expect("register");
        let session = lookup(&connection, &opened.session, at(2)).expect("session");
        let scope = "action:fixture-request:fixture-digest:approved";
        let challenge = new_challenge(
            &mut connection,
            ChallengePurpose::Approve,
            Some(&outcome.account_id),
            Some(scope),
            at(3),
        )
        .expect("challenge");
        let assertion =
            read_assertion(&passkey.sign(&challenge, &site()), &site()).expect("assertion");
        for wrong in [
            "action:fixture-request:fixture-digest:rejected",
            "action:another-request:fixture-digest:approved",
        ] {
            let tx = begin(&mut connection).expect("transaction");
            assert!(matches!(
                verify_approval_passkey(&tx, &session, wrong, &assertion, &site(), at(4)),
                Err(AuthError::PasskeyRejected)
            ));
        }
        let tx = begin(&mut connection).expect("transaction");
        verify_approval_passkey(&tx, &session, scope, &assertion, &site(), at(4)).expect("verify");
        tx.commit().expect("consume proof");
        let tx = begin(&mut connection).expect("transaction");
        assert!(matches!(
            verify_approval_passkey(&tx, &session, scope, &assertion, &site(), at(5)),
            Err(AuthError::PasskeyRejected)
        ));
    }

    #[test]
    fn a_reset_link_replaces_passkeys_and_ends_their_sessions() {
        let (mut connection, outcome) = set_up();
        let old = SoftPasskey::new(7);
        let who = Registrant::Invite(outcome.code.clone());
        let session = add(&mut connection, &who, &old, at(1)).expect("add");
        let code = reset_code(&mut connection, &outcome);
        assert!(lookup(&connection, &session.session, at(31)).is_ok());

        let new = SoftPasskey::new(8);
        add(&mut connection, &Registrant::Invite(code), &new, at(32)).expect("replace");
        assert!(lookup(&connection, &session.session, at(33)).is_err());
        assert!(enter(&mut connection, &old).is_err());
        assert!(enter(&mut connection, &new).is_ok());
    }

    #[test]
    fn the_last_passkey_cannot_be_removed() {
        let (mut connection, outcome) = set_up();
        let (old, new) = (SoftPasskey::new(7), SoftPasskey::new(8));
        let who = Registrant::Invite(outcome.code.clone());
        let session = add(&mut connection, &who, &old, at(1)).expect("add");
        let opened = lookup(&connection, &session.session, at(2)).expect("session");
        let context = &opened.context;
        let first = list_passkeys(&connection, context).expect("list")[0]
            .passkey_id
            .clone();
        assert!(remove_passkey(&mut connection, &opened, &first, at(3)).is_err());
        let me = browser(&session);
        assert_eq!(
            add(&mut connection, &me, &new, at(601)).err(),
            Some(AuthError::PasskeyRequired),
            "a browser left open cannot add one"
        );
        let second = add(&mut connection, &me, &new, at(4)).expect("second");
        let link = |connection: &Connection| {
            let sql = "INSERT INTO invites (invite_id, code_hash, org_id, account_id, purpose, created_at,
                         created_by_account_id, expires_at)
                       SELECT lower(hex(randomblob(18))), randomblob(32), org_id, account_id, 'computer', created_at,
                         created_by_account_id, '2099-01-01T00:00:00.000Z' FROM invites LIMIT 1";
            assert_eq!(connection.execute(sql, []).expect("link"), 1);
        };
        let open_links = |connection: &Connection| -> i64 {
            let sql = "SELECT count(*) FROM invites
                       WHERE purpose = 'computer' AND revoked_at IS NULL";
            connection
                .query_row(sql, [], |row| row.get(0))
                .expect("links")
        };
        link(&connection);
        assert!(remove_passkey(&mut connection, &opened, &first, at(5)).is_ok());
        assert_eq!(open_links(&connection), 0, "a link made with it ends too");
        // Only the browser opened with the removed passkey is signed out.
        assert!(lookup(&connection, &session.session, at(6)).is_err());
        assert!(lookup(&connection, &second.session, at(6)).is_ok());
        assert!(enter(&mut connection, &old).is_err());
        assert!(enter(&mut connection, &new).is_ok());
        // Signing out the browsers on the page of computers ends them as well.
        link(&connection);
        tenancy::revoke_device(&mut connection, context, &context.device_id, at(7))
            .expect("sign out");
        assert_eq!(open_links(&connection), 0);
    }

    /// The same account can belong to two organisations. Each one's
    /// administrator controls only the passkeys of their own.
    #[test]
    fn another_organisation_cannot_replace_or_use_a_passkey() {
        let (mut connection, outcome) = set_up();
        let own = SoftPasskey::new(7);
        let who = Registrant::Invite(outcome.code.clone());
        let session = add(&mut connection, &who, &own, at(1)).expect("add");
        let other = Uuid::new_v4().to_string();
        let now_text = rfc3339_utc(at(2));
        connection
            .execute(
                "INSERT INTO organisations (org_id, name, created_at) VALUES (?1, 'Other', ?2)",
                params![other, now_text],
            )
            .expect("organisation");
        connection
            .execute(
                "INSERT INTO org_memberships
                     (org_id, account_id, role, kind, state, created_at, updated_at)
                 VALUES (?1, ?2, 'member', 'human', 'active', ?3, ?3)",
                params![other, outcome.account_id, now_text],
            )
            .expect("member");
        let transaction = begin(&mut connection).expect("transaction");
        let code = people::create_invite(
            &transaction,
            &other,
            &outcome.account_id,
            InvitePurpose::Passkey,
            None,
            at(3),
        )
        .expect("reset");
        transaction.commit().expect("commit");
        let attacker = SoftPasskey::new(9);
        add(&mut connection, &Registrant::Invite(code), &attacker, at(4)).expect("their own");

        assert!(lookup(&connection, &session.session, at(5)).is_ok());
        for (passkey, org_id) in [(&own, &outcome.org_id), (&attacker, &other)] {
            let session = enter(&mut connection, passkey).expect("sign in");
            let seen = lookup(&connection, &session.session, at(21)).expect("session");
            assert_eq!(&seen.context.org.org_id, org_id);
        }
    }

    #[test]
    fn a_link_from_the_command_line_opens_a_view_only_session_once() {
        let (mut connection, outcome) = set_up();
        let lifetimes = Lifetimes {
            access: Duration::from_secs(900),
            refresh: Duration::from_secs(900),
        };
        let device = people::DeviceInput {
            requested_device_id: None,
            hostname_label: "laptop".to_owned(),
            platform: None,
        };
        let issued =
            people::redeem_invite(&mut connection, &outcome.code, &device, lifetimes, at(1))
                .expect("connect");
        let context = AuthContext {
            org: people::org_context(&connection, &outcome.org_id, &outcome.account_id)
                .expect("org"),
            account_id: outcome.account_id,
            device_id: issued.device_id,
            credential_id: "credential".to_owned(),
            token_hash: Some(hash_secret(&issued.access_token)),
            expires_at: String::new(),
        };
        let late = create_link(&mut connection, &context, at(2)).expect("link");
        assert!(redeem_link(&mut connection, &late, None, at(62)).is_err());
        let code = create_link(&mut connection, &context, at(70)).expect("link");
        assert_eq!(
            create_link(&mut connection, &context, at(902)).expect_err("token expired"),
            AuthError::InvalidToken
        );
        let session = redeem_link(&mut connection, &code, None, at(71))
            .expect("open")
            .expect("a new session");
        assert!(
            !lookup(&connection, &session.session, at(72))
                .expect("session")
                .strong
        );
        assert!(redeem_link(&mut connection, &code, None, at(73)).is_err());
        // The computer signs out while the request waits for its turn.
        tokens::logout(&mut connection, &issued.refresh_secret, at(74)).expect("sign out");
        assert_eq!(
            create_link(&mut connection, &context, at(74)).expect_err("signed out"),
            AuthError::InvalidToken
        );
    }

    fn saved(connection: &Connection, outcome: &SetupOutcome) -> Saved {
        passwords::of(connection, &outcome.org_id, &outcome.account_id)
            .expect("read")
            .expect("a password")
    }

    fn joined(connection: &mut Connection, outcome: &SetupOutcome) -> NewSession {
        join_with_password(connection, outcome.code.clone(), "first", at(1)).expect("join")
    }

    #[test]
    fn an_already_authenticated_request_rechecks_the_session_in_its_write() {
        let (mut connection, outcome) = set_up();
        let first = joined(&mut connection, &outcome);
        let authenticated = lookup(&connection, &first.session, at(2)).expect("initial session");
        require_recent(&authenticated, at(3)).expect("the captured proof is recent");

        connection
            .execute(
                "UPDATE web_sessions SET created_at = ?1 WHERE session_hash = ?2",
                params![
                    rfc3339_utc(at(3) - RECENT_SIGN_IN),
                    authenticated.session_hash.as_slice()
                ],
            )
            .expect("age the session before the writer begins");
        let transaction = begin(&mut connection).expect("writer transaction");
        assert_eq!(
            still_recent(&transaction, &authenticated, at(3)),
            Err(AuthError::PasskeyRequired),
        );
        goes_on(&transaction, &authenticated.session_hash, at(3))
            .expect("older proof is still signed in");
        transaction.rollback().expect("discard transaction");

        sign_out(&mut connection, &authenticated.session_hash, at(4)).expect("sign out");
        let transaction = begin(&mut connection).expect("writer transaction");
        assert!(goes_on(&transaction, &authenticated.session_hash, at(5)).is_err());
        assert!(still_recent(&transaction, &authenticated, at(5)).is_err());
    }

    #[test]
    fn a_download_outlives_a_new_proof_but_not_the_end_of_the_session() {
        let (mut connection, outcome) = set_up();
        let first = joined(&mut connection, &outcome);
        let checked = saved(&connection, &outcome);
        let hash = |session: &NewSession| hash_secret(&session.session);
        let mut newest = hash(&first);
        for step in 2..5 {
            let next = sign_in_with_password(&mut connection, &checked, at(step)).expect("again");
            replace(&mut connection, &newest, &next, at(step)).expect("replaced");
            assert!(lookup_hash(&connection, &newest, at(step)).is_err());
            newest = hash(&next);
        }
        assert!(goes_on(&connection, &hash(&first), at(5)).is_ok());
        assert!(lookup(&connection, &first.session, at(5)).is_err());
        sign_out(&mut connection, &newest, at(6)).expect("sign out");
        assert!(goes_on(&connection, &hash(&first), at(7)).is_err());

        // Somebody else at the same browser does not carry it on.
        let mine = sign_in_with_password(&mut connection, &checked, at(8)).expect("mine");
        let theirs = sign_in_with_password(&mut connection, &checked, at(8)).expect("theirs");
        connection
            .execute_batch("PRAGMA foreign_keys = OFF;")
            .expect("no second account is needed");
        connection
            .execute(
                "UPDATE web_sessions SET account_id = 'another' WHERE session_hash = ?1",
                params![hash(&theirs).as_slice()],
            )
            .expect("another person");
        replace(&mut connection, &hash(&mine), &theirs, at(9)).expect("replaced");
        let kept: Option<Vec<u8>> = connection
            .query_row(
                "SELECT replaced_by FROM web_sessions WHERE session_hash = ?1",
                params![hash(&mine).as_slice()],
                |row| row.get(0),
            )
            .expect("row");
        assert!(kept.is_none());
        assert!(goes_on(&connection, &hash(&mine), at(9)).is_err());
    }

    #[test]
    fn a_link_sets_one_password_that_signs_in_by_name() {
        let (mut connection, outcome) = set_up();
        let session = joined(&mut connection, &outcome);
        let seen = lookup(&connection, &session.session, at(2)).expect("session");
        assert!(seen.strong, "it may change things");
        // The link made a way in once, so it makes no other.
        assert_eq!(
            join_with_password(&mut connection, outcome.code.clone(), "other", at(3)).err(),
            Some(AuthError::InviteConsumed)
        );
        let who = Registrant::Invite(outcome.code.clone());
        assert!(add(&mut connection, &who, &SoftPasskey::new(7), at(3)).is_err());

        for typed in ["sam", " Sam ", "SAM"] {
            let found = passwords::find(&connection, typed, None).expect("find");
            assert_eq!(found.len(), 1, "{typed}");
            assert_eq!(found[0].account_id, outcome.account_id);
        }
        assert!(
            passwords::find(&connection, "maya", None)
                .unwrap()
                .is_empty()
        );
        let checked = saved(&connection, &outcome);
        assert!(sign_in_with_password(&mut connection, &checked, at(4)).is_ok());
        let old = Saved {
            hash: "replaced".to_owned(),
            ..checked
        };
        assert_eq!(
            sign_in_with_password(&mut connection, &old, at(4)).err(),
            Some(AuthError::WrongPassword),
            "a password replaced while it was being checked opens nothing"
        );
    }

    #[test]
    fn a_reset_link_replaces_passwords_and_passkeys_alike() {
        let (mut connection, outcome) = set_up();
        let first = joined(&mut connection, &outcome);
        let code = reset_code(&mut connection, &outcome);
        let passkey = SoftPasskey::new(7);
        add(&mut connection, &Registrant::Invite(code), &passkey, at(32)).expect("replace");
        assert!(lookup(&connection, &first.session, at(33)).is_err());
        assert!(
            passwords::find(&connection, "sam", None)
                .unwrap()
                .is_empty()
        );

        let code = reset_code(&mut connection, &outcome);
        join_with_password(&mut connection, code, "second", at(34)).expect("replace");
        assert!(enter(&mut connection, &passkey).is_err());
        assert_eq!(saved(&connection, &outcome).hash, "second");
    }

    #[test]
    fn changing_a_password_needs_the_old_one_and_signs_out_other_browsers() {
        let (mut connection, outcome) = set_up();
        let here = joined(&mut connection, &outcome);
        let first = saved(&connection, &outcome);
        let there = sign_in_with_password(&mut connection, &first, at(2)).expect("sign in");
        let session = lookup(&connection, &here.session, at(3)).expect("session");
        assert_eq!(
            change_password(&mut connection, &session, None, "second", at(3)),
            Err(AuthError::WrongPassword)
        );
        assert!(lookup(&connection, &there.session, at(3)).is_ok());
        // Whoever knew the old password may have made this.
        let transaction = connection.transaction().unwrap();
        let link = people::create_invite(
            &transaction,
            &session.context.org.org_id,
            &session.context.account_id,
            people::InvitePurpose::Computer,
            None,
            at(3),
        )
        .expect("link");
        transaction.commit().unwrap();
        assert!(people::view_invite(&connection, &link, at(3)).is_ok());
        change_password(&mut connection, &session, Some(&first), "second", at(3)).expect("change");
        assert!(people::view_invite(&connection, &link, at(4)).is_err());
        assert!(lookup(&connection, &here.session, at(4)).is_ok());
        assert!(lookup(&connection, &there.session, at(4)).is_err());
        assert_eq!(
            change_password(&mut connection, &session, Some(&first), "third", at(5)),
            Err(AuthError::WrongPassword),
            "the old password no longer proves anything"
        );
        sign_out(&mut connection, &session.session_hash, at(6)).expect("sign out");
        let second = saved(&connection, &outcome);
        assert_eq!(
            change_password(&mut connection, &session, Some(&second), "third", at(7)),
            Err(AuthError::SignInRequired)
        );
    }

    /// WT58-002: Settings says that every other browser was signed out.
    #[test]
    fn a_new_password_also_ends_browsers_opened_from_a_computer() {
        for reset in [false, true] {
            let (mut connection, outcome) = set_up();
            let transaction = begin(&mut connection).expect("transaction");
            let computer = people::create_invite(
                &transaction,
                &outcome.org_id,
                &outcome.account_id,
                InvitePurpose::Computer,
                None,
                at(0),
            )
            .expect("link");
            transaction.commit().expect("commit");
            let here = joined(&mut connection, &outcome);
            let device = people::DeviceInput {
                requested_device_id: None,
                hostname_label: "laptop".to_owned(),
                platform: None,
            };
            let lifetimes = Lifetimes {
                access: Duration::from_secs(900),
                refresh: Duration::from_secs(900),
            };
            let issued =
                people::redeem_invite(&mut connection, &computer, &device, lifetimes, at(2))
                    .expect("connect");
            let context = AuthContext {
                org: people::org_context(&connection, &outcome.org_id, &outcome.account_id)
                    .expect("org"),
                account_id: outcome.account_id.clone(),
                device_id: issued.device_id,
                credential_id: "credential".to_owned(),
                token_hash: Some(hash_secret(&issued.access_token)),
                expires_at: String::new(),
            };
            let look = |connection: &mut Connection, second| {
                let link = create_link(connection, &context, at(second)).expect("link");
                redeem_link(connection, &link, None, at(second))
                    .expect("open")
                    .expect("a new session")
            };
            let looking = look(&mut connection, 3);
            assert!(!lookup(&connection, &looking.session, at(4)).unwrap().strong);
            if reset {
                let code = reset_code(&mut connection, &outcome);
                join_with_password(&mut connection, code, "second", at(32)).expect("replace");
            } else {
                let session = lookup(&connection, &here.session, at(4)).expect("session");
                let first = saved(&connection, &outcome);
                change_password(&mut connection, &session, Some(&first), "second", at(32))
                    .expect("change");
                assert!(lookup(&connection, &here.session, at(33)).is_ok());
            }
            assert!(
                lookup(&connection, &looking.session, at(33)).is_err(),
                "reset: {reset}"
            );
            // The computer itself stays connected.
            look(&mut connection, 34);
        }
    }

    /// The operator can make a join link for somebody who has a password.
    #[test]
    fn a_password_replaced_by_a_link_ends_what_the_old_one_opened() {
        let (mut connection, outcome) = set_up();
        let old = joined(&mut connection, &outcome);
        let mut link = |purpose| {
            let transaction = begin(&mut connection).expect("transaction");
            let (org_id, account_id) = (&outcome.org_id, &outcome.account_id);
            let code =
                people::create_invite(&transaction, org_id, account_id, purpose, None, at(3))
                    .expect("link");
            transaction.commit().expect("commit");
            code
        };
        let computer = link(InvitePurpose::Computer);
        let person = link(InvitePurpose::Person);
        assert!(people::view_invite(&connection, &computer, at(4)).is_ok());
        join_with_password(&mut connection, person, "new", at(5)).expect("new password");
        assert!(lookup(&connection, &old.session, at(6)).is_err());
        assert!(people::view_invite(&connection, &computer, at(6)).is_err());
    }

    #[test]
    fn a_first_password_needs_a_recent_passkey_and_then_the_passkey_may_go() {
        let (mut connection, outcome) = set_up();
        let who = Registrant::Invite(outcome.code.clone());
        let opened = add(&mut connection, &who, &SoftPasskey::new(7), at(1)).expect("add");
        let session = lookup(&connection, &opened.session, at(2)).expect("session");
        assert_eq!(
            change_password(&mut connection, &session, None, "first", at(700)),
            Err(AuthError::PasskeyRequired)
        );
        change_password(&mut connection, &session, None, "first", at(60)).expect("set");
        let only = list_passkeys(&connection, &session.context).expect("list")[0]
            .passkey_id
            .clone();
        remove_passkey(&mut connection, &session, &only, at(61)).expect("the password remains");
        assert!(lookup(&connection, &opened.session, at(62)).is_err());
        let checked = saved(&connection, &outcome);
        assert!(sign_in_with_password(&mut connection, &checked, at(62)).is_ok());
    }

    #[test]
    fn a_removed_or_turned_off_person_has_no_password() {
        let (mut connection, outcome) = set_up();
        joined(&mut connection, &outcome);
        let checked = saved(&connection, &outcome);
        connection
            .execute("UPDATE org_memberships SET state = 'disabled'", [])
            .expect("turn off");
        assert!(
            passwords::find(&connection, "sam", None)
                .unwrap()
                .is_empty()
        );
        assert!(sign_in_with_password(&mut connection, &checked, at(5)).is_err());
    }

    #[test]
    fn a_password_approves_only_its_owners_request() {
        let (mut connection, outcome) = set_up();
        let opened = joined(&mut connection, &outcome);
        let session = lookup(&connection, &opened.session, at(2)).expect("session");
        connection
            .execute(
                "INSERT INTO approvals (approval_id, org_id, account_id, channel_id, action,
                                        digest, summary_json, created_at, expires_at)
                 VALUES (?1, ?2, ?3, ?1, 'archive', 'digest', '{}', ?4, ?5)",
                params![
                    "00000000-0000-4000-8000-0000000000c1",
                    outcome.org_id,
                    outcome.account_id,
                    rfc3339_utc(at(2)),
                    rfc3339_utc(at(900))
                ],
            )
            .expect("request");
        let id = "00000000-0000-4000-8000-0000000000c1";
        let mine = saved(&connection, &outcome);
        let other = Saved {
            account_id: "somebody else".to_owned(),
            ..mine.clone()
        };
        assert!(approve_with_password(&mut connection, &session, id, &other, at(3)).is_err());
        let view = approve_with_password(&mut connection, &session, id, &mine, at(3));
        assert!(view.expect("approve").approved);
        let method: String = connection
            .query_row("SELECT method FROM approvals", [], |row| row.get(0))
            .expect("method");
        assert_eq!(method, "password");
    }

    /// Which browser a session cookie belongs to, as a handler sees it.
    fn browser(session: &NewSession) -> Registrant {
        Registrant::Session(hash_secret(&session.session))
    }

    #[test]
    fn a_passkey_cannot_be_added_once_the_browser_that_asked_has_ended() {
        for end in ["reset", "sign out", "disconnect", "another browser"] {
            let (mut connection, outcome) = set_up();
            let session = joined(&mut connection, &outcome);
            let who = browser(&session);
            let start = start_registration(&mut connection, &who, at(20)).expect("start");
            let passkey = SoftPasskey::new(9);
            let answer = register(&passkey.create(&start.challenge, &site()), &site()).unwrap();
            let mut finisher = browser(&session);
            match end {
                "reset" => {
                    let code = reset_code(&mut connection, &outcome);
                    let hash = saved(&connection, &outcome).hash;
                    join_with_password(&mut connection, code, &hash, at(31)).expect("reset");
                }
                "sign out" => {
                    sign_out(&mut connection, &hash_secret(&session.session), at(31)).unwrap()
                }
                "disconnect" => {
                    connection
                        .execute("UPDATE devices SET revoked_at = '2027-01-01T00:00:00Z'", [])
                        .unwrap();
                }
                _ => {
                    let checked = saved(&connection, &outcome);
                    let other = sign_in_with_password(&mut connection, &checked, at(31)).unwrap();
                    finisher = browser(&other);
                }
            }
            let devices = |connection: &Connection| -> i64 {
                connection
                    .query_row("SELECT count(*) FROM device_org_grants", [], |row| {
                        row.get(0)
                    })
                    .unwrap()
            };
            let before = devices(&connection);
            let refused =
                finish_registration(&mut connection, &finisher, &answer, "Laptop", at(32));
            assert!(refused.is_err(), "{end}");
            let passkeys: i64 = connection
                .query_row("SELECT count(*) FROM passkeys", [], |row| row.get(0))
                .unwrap();
            assert_eq!((passkeys, devices(&connection)), (0, before), "{end}");
        }
    }

    #[test]
    fn waiting_challenges_are_limited() {
        let (mut connection, outcome) = set_up();
        let mut newest = String::new();
        for _ in 0..40 {
            newest = new_challenge(
                &mut connection,
                ChallengePurpose::Approve,
                Some(&outcome.account_id),
                Some("one"),
                at(20),
            )
            .unwrap();
        }
        new_challenge(
            &mut connection,
            ChallengePurpose::SignIn,
            None,
            None,
            at(20),
        )
        .unwrap();
        let count = |connection: &Connection, filter: &str| -> i64 {
            connection
                .query_row(
                    &format!("SELECT count(*) FROM passkey_challenges WHERE {filter}"),
                    [],
                    |row| row.get(0),
                )
                .unwrap()
        };
        assert_eq!(
            count(&connection, "account_id IS NOT NULL"),
            MAX_CHALLENGES_PER_PERSON
        );
        assert_eq!(
            count(&connection, "account_id IS NULL"),
            1,
            "others are not affected"
        );
        let transaction = begin(&mut connection).unwrap();
        spend_challenge(
            &transaction,
            &newest,
            ChallengePurpose::Approve,
            Some(&outcome.account_id),
            Some("one"),
            at(21),
        )
        .expect("the newest still works");
    }

    /// The second “Sam” of a server has the short name `sam-2` and still knows
    /// themselves as Sam.
    #[test]
    fn people_with_the_same_name_can_each_sign_in_with_it() {
        let (mut connection, outcome) = set_up();
        joined(&mut connection, &outcome);
        let second = Uuid::new_v4().to_string();
        connection
            .execute_batch(&format!(
                "INSERT INTO accounts (account_id, issuer, subject, username, created_at, updated_at)
                     SELECT '{second}', issuer, 'sam-2', username, created_at, updated_at
                     FROM accounts;
                 INSERT INTO org_memberships
                     (org_id, account_id, role, kind, state, created_at, updated_at)
                     SELECT org_id, '{second}', 'member', 'human', 'active', created_at, updated_at
                     FROM org_memberships;
                 INSERT INTO passwords (org_id, account_id, hash, changed_at)
                     SELECT org_id, '{second}', 'hash', changed_at FROM passwords;"
            ))
            .expect("another Sam");
        let find = |typed: &str| -> Vec<String> {
            let found = passwords::find(&connection, typed, None).expect("find");
            found.into_iter().map(|entry| entry.account_id).collect()
        };
        assert_eq!(find("Sam"), [outcome.account_id.clone(), second.clone()]);
        assert_eq!(find("sam-2"), [second]);
    }

    #[test]
    fn everyone_can_reach_each_of_their_organisations() {
        let (mut connection, outcome) = set_up();
        joined(&mut connection, &outcome);
        let mut organisations = vec![outcome.org_id.clone()];
        for number in 1..=6 {
            let org_id = Uuid::new_v4().to_string();
            connection
                .execute_batch(&format!(
                    "INSERT INTO organisations (org_id, name, created_at)
                         VALUES ('{org_id}', 'Org {number}', '2026-01-01T00:00:00Z');
                     INSERT INTO org_memberships
                         (org_id, account_id, role, kind, state, created_at, updated_at)
                         VALUES ('{org_id}', '{account}', 'member', 'human', 'active',
                                 '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
                     INSERT INTO passwords (org_id, account_id, hash, changed_at)
                         VALUES ('{org_id}', '{account}', 'hash', '2026-01-01T00:00:00Z');",
                    account = outcome.account_id
                ))
                .expect("another organisation");
            organisations.push(org_id);
        }
        let all = passwords::find(&connection, "sam", None).unwrap();
        assert_eq!(all.len(), organisations.len());
        for org_id in &organisations {
            let one = passwords::find(&connection, "sam", Some(org_id)).unwrap();
            assert_eq!(one.len(), 1);
            assert_eq!(&one[0].org_id, org_id);
        }
    }

    #[test]
    fn redeem_link_refuses_disabled_account_and_revoked_device() {
        let (mut connection, outcome) = set_up();
        let lifetimes = Lifetimes {
            access: Duration::from_secs(900),
            refresh: Duration::from_secs(900),
        };
        let device = people::DeviceInput {
            requested_device_id: None,
            hostname_label: "laptop".to_owned(),
            platform: None,
        };
        let issued =
            people::redeem_invite(&mut connection, &outcome.code, &device, lifetimes, at(1))
                .expect("connect");
        let auth = AuthContext {
            org: people::org_context(&connection, &outcome.org_id, &outcome.account_id)
                .expect("org"),
            account_id: outcome.account_id.clone(),
            device_id: issued.device_id.clone(),
            credential_id: "credential".to_owned(),
            token_hash: Some(hash_secret(&issued.access_token)),
            expires_at: String::new(),
        };
        let link = create_link(&mut connection, &auth, at(2)).expect("link");
        // Disable the account after the link was issued.
        connection
            .execute(
                "UPDATE org_memberships SET state = 'disabled' WHERE org_id = ?1 AND account_id = ?2",
                params![&outcome.org_id, &outcome.account_id],
            )
            .expect("disable");
        let refused = redeem_link(&mut connection, &link, None, at(3));
        assert!(matches!(refused, Err(AuthError::AccountDisabled)));
        // Re-enable the account, then revoke the device: still refused.
        connection
            .execute(
                "UPDATE org_memberships SET state = 'active' WHERE org_id = ?1 AND account_id = ?2",
                params![&outcome.org_id, &outcome.account_id],
            )
            .expect("enable");
        let link2 = create_link(&mut connection, &auth, at(4)).expect("link2");
        connection
            .execute(
                "UPDATE device_org_grants SET state = 'revoked' WHERE device_id = ?1",
                params![&issued.device_id],
            )
            .expect("revoke");
        let refused = redeem_link(&mut connection, &link2, None, at(5));
        assert!(matches!(refused, Err(AuthError::DeviceRevoked)));
        // Re-grant the device, create a link, and verify end_account_sessions deletes it.
        connection
            .execute(
                "UPDATE device_org_grants SET state = 'active' WHERE device_id = ?1",
                params![&issued.device_id],
            )
            .expect("regrant");
        let link3 = create_link(&mut connection, &auth, at(6)).expect("link3");
        {
            let tx = connection.transaction().expect("tx");
            tenancy::end_account_sessions(
                &tx,
                &outcome.org_id,
                &outcome.account_id,
                &rfc3339_utc(at(7)),
            )
            .expect("end");
            tx.commit().expect("commit");
        }
        let gone = redeem_link(&mut connection, &link3, None, at(8));
        assert!(matches!(gone, Err(AuthError::InviteNotFound)));
    }

    #[test]
    fn cycle47_browser_auth_queries_use_schema25_indexes() {
        let mut connection = Connection::open_in_memory().expect("db");
        crate::server::migrate::run(&mut connection).expect("migrate");
        let plan_for = |sql: &str, args: &[&dyn rusqlite::ToSql]| -> String {
            connection
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap()
                .query_map(rusqlite::params_from_iter(args.iter().copied()), |r| {
                    r.get::<_, String>(3)
                })
                .unwrap()
                .map(|r| r.unwrap())
                .collect::<Vec<_>>()
                .join("\n")
        };

        let now = "2026-01-01T00:00:00Z";
        let acc = "acc-1";
        let org = "org-1";
        let pk = "pk-1";
        let dev = "dev-1";
        let offset = 10i64;

        let p_sess = plan_for(PRUNE_EXPIRED_WEB_SESSIONS_SQL, &[&now]);
        assert!(
            p_sess.contains("web_sessions_by_expiry") && !p_sess.contains("SCAN web_sessions"),
            "PRUNE_EXPIRED_WEB_SESSIONS_SQL must use web_sessions_by_expiry:\n{p_sess}"
        );
        let p_chal = plan_for(PRUNE_EXPIRED_CHALLENGES_SQL, &[&now]);
        assert!(
            p_chal.contains("passkey_challenges_by_expiry")
                && !p_chal.contains("SCAN passkey_challenges"),
            "PRUNE_EXPIRED_CHALLENGES_SQL must use passkey_challenges_by_expiry:\n{p_chal}"
        );
        let p_cap = plan_for(PRUNE_EXCESS_CHALLENGES_SQL, &[&Some(acc), &offset]);
        assert!(
            p_cap.contains("passkey_challenges_by_account")
                && !p_cap.contains("SCAN passkey_challenges")
                && !p_cap.contains("TEMP B-TREE"),
            "new_challenge cap query must use passkey_challenges_by_account without TEMP B-TREE:\n{p_cap}"
        );
        let p_links_exp = plan_for(PRUNE_EXPIRED_WEB_LINKS_SQL, &[&now]);
        assert!(
            p_links_exp.contains("web_links_by_expiry") && !p_links_exp.contains("SCAN web_links"),
            "PRUNE_EXPIRED_WEB_LINKS_SQL must use web_links_by_expiry:\n{p_links_exp}"
        );
        let p_links_dev = plan_for("DELETE FROM web_links WHERE device_id = ?1", &[&dev]);
        assert!(
            p_links_dev.contains("web_links_by_device") && !p_links_dev.contains("SCAN web_links"),
            "create_link device delete must use web_links_by_device:\n{p_links_dev}"
        );
        let p_links_acc = plan_for(
            "DELETE FROM web_links WHERE org_id = ?1 AND account_id = ?2",
            &[&org, &acc],
        );
        assert!(
            p_links_acc.contains("web_links_by_account") && !p_links_acc.contains("SCAN web_links"),
            "end_account_sessions web_links delete must use web_links_by_account:\n{p_links_acc}"
        );
        let p_rm_pk = plan_for(REVOKE_PASSKEY_SESSIONS_SQL, &[&now, &acc, &org, &pk]);
        assert!(
            p_rm_pk.contains("web_sessions_by_account") && !p_rm_pk.contains("SCAN web_sessions"),
            "REVOKE_PASSKEY_SESSIONS_SQL must use web_sessions_by_account:\n{p_rm_pk}"
        );
    }

    #[test]
    fn cycle49_challenges_and_session_replacement_commit_atomically_in_one_tx() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("sessions.sqlite3");
        let mut writer = crate::server::db::open_plain(&db_path).expect("writer");
        crate::server::migrate::run(&mut writer).expect("migrate");
        let observer = Connection::open_with_flags(
            &db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .expect("observer");
        let data_version = |conn: &Connection| -> i64 {
            conn.query_row("PRAGMA data_version", [], |r| r.get(0))
                .expect("data_version")
        };

        // Seed an org, account, and invite.
        let outcome = people::setup(
            &mut writer,
            &SetupInput {
                organisation: "Acme".to_owned(),
                person: "Alex".to_owned(),
                public_origin: Some("https://chat.example.com".to_owned()),
            },
            at(10),
        )
        .expect("setup");

        // Seed expired and excess sign-in challenges so prune + cap + insert all execute.
        for i in 0..3 {
            writer
                .execute(
                    "INSERT INTO passkey_challenges (challenge_hash, purpose, account_id, subject, expires_at)
                     VALUES (?1, 'sign_in', NULL, NULL, ?2)",
                    params![hash_secret(&format!("exp-{i}")).as_slice(), rfc3339_utc(at(5))],
                )
                .unwrap();
        }
        for i in 0..(MAX_CHALLENGES_PER_PERSON + 2) {
            writer
                .execute(
                    "INSERT INTO passkey_challenges (challenge_hash, purpose, account_id, subject, expires_at)
                     VALUES (?1, 'approve', ?2, 'sub', ?3)",
                    params![
                        hash_secret(&format!("acc-{i}")).as_slice(),
                        &outcome.account_id,
                        rfc3339_utc(at(500))
                    ],
                )
                .unwrap();
        }

        // 1. new_challenge must execute prune + cap + insert in ONE transaction (one commit).
        let mut prev = data_version(&observer);
        // Count commits via SQLite commit_hook on writer.
        let commit_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hook_counter = std::sync::Arc::clone(&commit_count);
        let _ = writer.commit_hook(Some(move || {
            hook_counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            false
        }));

        commit_count.store(0, std::sync::atomic::Ordering::SeqCst);
        let _c = new_challenge(
            &mut writer,
            ChallengePurpose::Approve,
            Some(&outcome.account_id),
            Some("sub"),
            at(20),
        )
        .expect("new_challenge");
        let commits = commit_count.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            commits, 1,
            "new_challenge must commit prune+cap+insert in 1 transaction, saw {commits}"
        );
        let dv1 = data_version(&observer);
        assert!(dv1 > prev);
        prev = dv1;

        // 2. start_registration must commit in ONE transaction.
        commit_count.store(0, std::sync::atomic::Ordering::SeqCst);
        let _reg = start_registration(
            &mut writer,
            &Registrant::Invite(outcome.code.clone()),
            at(25),
        )
        .expect("start_registration");
        assert_eq!(
            commit_count.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "start_registration must commit in 1 transaction"
        );
        let dv2 = data_version(&observer);
        assert!(dv2 > prev);

        // 3. Atomic session creation + replacement commits in ONE transaction and
        //    sets both replaced_by and revoked_at in one UPDATE statement.
        let pw_hash = "synthetic-password-hash";
        let first = join_with_password(&mut writer, outcome.code.clone(), pw_hash, at(30))
            .expect("first session");
        let first_hash = hash_secret(&first.session);
        let saved = passwords::of(&writer, &outcome.org_id, &outcome.account_id)
            .expect("saved")
            .expect("present");

        commit_count.store(0, std::sync::atomic::Ordering::SeqCst);
        let second = {
            let tx = begin(&mut writer).expect("tx");
            let session = sign_in_with_password_in(&tx, &saved, at(35)).expect("second");
            replace_in(&tx, &first_hash, &session, at(35)).expect("replace_in");
            tx.commit().expect("commit");
            session
        };
        assert_eq!(
            commit_count.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "begin_session + replace_in must commit in 1 transaction"
        );
        let (replaced_by, revoked_at): (Option<Vec<u8>>, Option<String>) = writer
            .query_row(
                "SELECT replaced_by, revoked_at FROM web_sessions WHERE session_hash = ?1",
                params![first_hash.as_slice()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("replaced row");
        assert_eq!(
            replaced_by.as_deref(),
            Some(hash_secret(&second.session).as_slice()),
            "same-account replace_in must set replaced_by"
        );
        assert_eq!(
            revoked_at.as_deref(),
            Some(rfc3339_utc(at(35)).as_str()),
            "same-account replace_in must set revoked_at"
        );

        // 4. Standalone replace() must also commit in 1 transaction (1 UPDATE, not 2).
        let second_hash = hash_secret(&second.session);
        let third = sign_in_with_password(&mut writer, &saved, at(40)).expect("third");
        commit_count.store(0, std::sync::atomic::Ordering::SeqCst);
        replace(&mut writer, &second_hash, &third, at(40)).expect("replace");
        assert_eq!(
            commit_count.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "standalone replace() must commit in 1 transaction"
        );
        let (rep2, rev2): (Option<Vec<u8>>, Option<String>) = writer
            .query_row(
                "SELECT replaced_by, revoked_at FROM web_sessions WHERE session_hash = ?1",
                params![second_hash.as_slice()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("replaced2");
        assert_eq!(
            rep2.as_deref(),
            Some(hash_secret(&third.session).as_slice())
        );
        assert_eq!(rev2.as_deref(), Some(rfc3339_utc(at(40)).as_str()));

        // 5. Cross-account replace_in revokes old session without linking replaced_by.
        let bob_code = {
            let tx = begin(&mut writer).expect("tx");
            let bob_id = people::add_person(
                &tx,
                &outcome.org_id,
                &people::NewPerson {
                    name: "Bob",
                    role: crate::server::context::OrgRole::Member,
                    kind: crate::server::context::OrgKind::Human,
                    returning: people::Returning::New,
                },
                Some(&outcome.account_id),
                "member_add",
                &rfc3339_utc(at(41)),
            )
            .expect("bob");
            let code = people::create_invite(
                &tx,
                &outcome.org_id,
                &bob_id,
                InvitePurpose::Person,
                None,
                at(41),
            )
            .expect("bob invite");
            tx.commit().expect("commit");
            code
        };
        let third_hash = hash_secret(&third.session);
        commit_count.store(0, std::sync::atomic::Ordering::SeqCst);
        {
            let tx = begin(&mut writer).expect("tx");
            let bob_sess = join_with_password_in(&tx, bob_code, pw_hash, at(42)).expect("bob");
            replace_in(&tx, &third_hash, &bob_sess, at(42)).expect("cross replace");
            tx.commit().expect("commit");
        }
        assert_eq!(commit_count.load(std::sync::atomic::Ordering::SeqCst), 1);
        let (rep3, rev3): (Option<Vec<u8>>, Option<String>) = writer
            .query_row(
                "SELECT replaced_by, revoked_at FROM web_sessions WHERE session_hash = ?1",
                params![third_hash.as_slice()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("replaced3");
        assert_eq!(
            rep3, None,
            "cross-account replace must not link replaced_by"
        );
        assert_eq!(rev3.as_deref(), Some(rfc3339_utc(at(42)).as_str()));
        let _ = writer.commit_hook::<fn() -> bool>(None);
    }
}
