//! People, invites and script keys (F-066).
//!
//! The server issues its own credentials. An administrator adds a person and
//! sends one link; using it connects a computer, which then holds the rotating
//! refresh credential from `auth::tokens`. A script has no one to click a link,
//! so it uses a key with a fixed expiry. Codes and keys are random, stored only
//! as SHA-256 hashes, and never written to a log or an error.

use crate::server::auth::tokens::{self, IssuedCredentials, hash_secret};
use crate::server::context::{MembershipState, OrgContext, OrgKind, OrgRole};
use crate::server::error::AuthError;
use crate::server::events::rfc3339_utc;
use crate::server::tenancy::{self, MAX_ORG_NAME};
use rand::Rng;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use std::time::{Duration, SystemTime};
use uuid::Uuid;
use zeroize::Zeroizing;

/// The issuer recorded for every account this server creates.
pub const LOCAL_ISSUER: &str = "local";
pub const KEY_PREFIX: &str = "pqk_";
pub const MAX_PERSON_NAME: usize = 64;
pub const MAX_HANDLE: usize = 64;
pub const MAX_KEY_LABEL: usize = 64;
pub const MAX_KEY_DAYS: u64 = 365;

/// No letters or digits that look alike, so a code survives being read aloud.
const CODE_ALPHABET: &[u8] = b"23456789ABCDEFGHJKMNPQRSTVWXYZ";
/// 24 characters of 30 is about 117 random bits.
const CODE_LENGTH: usize = 24;

const DAY: Duration = Duration::from_secs(86_400);
/// A link connects one computer and creates one passkey or password. Once it has done one of
/// them, the other must follow soon. Whoever still has the link later, such as a
/// program reading the shell history or the administrator who made it, cannot
/// use the other half to act as the person.
const SECOND_USE: Duration = Duration::from_secs(15 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvitePurpose {
    /// A new or returning person: connect one computer and create a
    /// passkey or password.
    Person,
    /// One more computer for someone who already has an account.
    Computer,
    /// A new passkey or password in place of every old one, and nothing else.
    Passkey,
}

impl InvitePurpose {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Person => "person",
            Self::Computer => "computer",
            Self::Passkey => "passkey",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "person" => Some(Self::Person),
            "computer" => Some(Self::Computer),
            "passkey" => Some(Self::Passkey),
            _ => None,
        }
    }

    fn lifetime(self) -> Duration {
        match self {
            Self::Person => DAY * 7,
            Self::Computer | Self::Passkey => DAY,
        }
    }

    fn connects(self) -> bool {
        self != Self::Passkey
    }

    fn adds_passkey(self) -> bool {
        self != Self::Computer
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Person {
    pub account_id: String,
    pub handle: String,
    pub name: String,
    pub role: OrgRole,
    pub kind: OrgKind,
    pub state: MembershipState,
    pub created_at: String,
}

/// An invite as the link page and the redeeming calls see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InviteView {
    pub invite_id: String,
    pub org_id: String,
    pub org_name: String,
    pub account_id: String,
    pub handle: String,
    pub name: String,
    pub purpose: InvitePurpose,
    pub expires_at: String,
    /// It can still connect a computer.
    pub connects: bool,
    /// It can still create a passkey or password.
    pub adds_passkey: bool,
}

/// What to do when someone with this name was removed from the organisation.
/// Restoring them gives back their history and their place in private channels,
/// so it is never the silent default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Returning {
    Ask,
    Restore,
    New,
}

impl Returning {
    pub fn parse(value: Option<&str>) -> Result<Self, AuthError> {
        match value {
            None => Ok(Self::Ask),
            Some("restore") => Ok(Self::Restore),
            Some("new") => Ok(Self::New),
            Some(_) => Err(AuthError::InvalidPayload),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct NewPerson<'a> {
    pub name: &'a str,
    pub role: OrgRole,
    pub kind: OrgKind,
    pub returning: Returning,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptKey {
    pub key_id: String,
    pub account_id: String,
    pub name: String,
    pub label: String,
    pub created_at: String,
    pub expires_at: String,
    pub last_used_at: Option<String>,
    pub revoked_at: Option<String>,
}

/// The computer presenting an invite or a key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInput {
    pub requested_device_id: Option<String>,
    pub hostname_label: String,
    pub platform: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lifetimes {
    pub access: Duration,
    pub refresh: Duration,
}

/// A fresh link code. Rejection sampling keeps every character equally likely.
pub fn new_code() -> Zeroizing<String> {
    let mut generator = rand::rngs::OsRng;
    let code = (0..CODE_LENGTH)
        .map(|_| CODE_ALPHABET[generator.gen_range(0..CODE_ALPHABET.len())] as char)
        .collect();
    Zeroizing::new(code)
}

pub fn is_code(value: &str) -> bool {
    value.len() == CODE_LENGTH && value.bytes().all(|byte| CODE_ALPHABET.contains(&byte))
}

pub fn clean_name(value: &str, maximum: usize) -> Result<String, AuthError> {
    let name = value.trim();
    if name.is_empty() || name.chars().count() > maximum || name.chars().any(char::is_control) {
        return Err(AuthError::InvalidPayload);
    }
    Ok(name.to_owned())
}

/// The short unique name people type: "Sam Lee" becomes `sam-lee`. A name with
/// no ASCII letters or digits gets a random handle and keeps its display name.
pub fn handle_for(name: &str) -> String {
    let mut handle = String::new();
    for character in name.chars() {
        if character.is_ascii_alphanumeric() {
            handle.push(character.to_ascii_lowercase());
        } else if !handle.is_empty() && !handle.ends_with('-') {
            handle.push('-');
        }
        if handle.len() >= MAX_HANDLE {
            break;
        }
    }
    let handle = handle.trim_end_matches('-');
    if handle.is_empty() {
        format!("person-{}", &Uuid::new_v4().simple().to_string()[..8])
    } else {
        handle.to_owned()
    }
}

fn begin(connection: &mut Connection) -> Result<Transaction<'_>, AuthError> {
    connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| AuthError::Internal)
}

fn internal<T>(result: rusqlite::Result<T>) -> Result<T, AuthError> {
    result.map_err(|_| AuthError::Internal)
}

pub fn needs_setup(connection: &Connection) -> Result<bool, AuthError> {
    internal(connection.query_row(
        "SELECT NOT EXISTS(SELECT 1 FROM organisations)",
        [],
        |row| row.get(0),
    ))
}

pub fn public_origin(connection: &Connection) -> Result<Option<String>, AuthError> {
    internal(
        connection
            .query_row(
                "SELECT value FROM server_settings WHERE name = 'public_origin'",
                [],
                |row| row.get(0),
            )
            .optional(),
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupInput {
    pub organisation: String,
    pub person: String,
    /// The validated address people will use; `None` keeps the configured one.
    pub public_origin: Option<String>,
}

pub struct SetupOutcome {
    pub org_id: String,
    pub account_id: String,
    pub code: Zeroizing<String>,
}

/// Create the first organisation and its administrator. Refused once any
/// organisation exists, so two people with the same setup link cannot both win.
pub fn setup(
    connection: &mut Connection,
    input: &SetupInput,
    now: SystemTime,
) -> Result<SetupOutcome, AuthError> {
    let organisation = clean_name(&input.organisation, MAX_ORG_NAME)?;
    let person = clean_name(&input.person, MAX_PERSON_NAME)?;
    let now_text = rfc3339_utc(now);
    let transaction = begin(connection)?;
    if !needs_setup(&transaction)? {
        return Err(AuthError::AlreadySetUp);
    }
    let org_id = Uuid::new_v4().to_string();
    internal(transaction.execute(
        "INSERT INTO organisations (org_id, name, created_at) VALUES (?1, ?2, ?3)",
        params![org_id, organisation, now_text],
    ))?;
    if let Some(origin) = &input.public_origin {
        internal(transaction.execute(
            "INSERT INTO server_settings (name, value, updated_at) VALUES ('public_origin', ?1, ?2)
             ON CONFLICT(name) DO UPDATE SET value = ?1, updated_at = ?2",
            params![origin, now_text],
        ))?;
    }
    let account_id = add_person(
        &transaction,
        &org_id,
        &NewPerson {
            name: &person,
            role: OrgRole::Admin,
            kind: OrgKind::Human,
            returning: Returning::New,
        },
        None,
        "bootstrap_admin",
        &now_text,
    )?;
    let code = create_invite(
        &transaction,
        &org_id,
        &account_id,
        InvitePurpose::Person,
        None,
        now,
    )?;
    internal(transaction.commit())?;
    Ok(SetupOutcome {
        org_id,
        account_id,
        code,
    })
}

/// The handle a new member gets. Someone in another organisation, or someone
/// removed from this one, is a different person, so the new one is `sam-2`.
fn free_handle(
    transaction: &Transaction<'_>,
    org_id: &str,
    handle: &str,
) -> Result<String, AuthError> {
    let base = handle[..handle.len().min(MAX_HANDLE - 5)].trim_end_matches('-');
    for number in 1..1_000 {
        let candidate = if number == 1 {
            handle.to_owned()
        } else {
            format!("{base}-{number}")
        };
        let state: Option<Option<String>> = internal(
            transaction
                .query_row(
                    "SELECT (SELECT m.state FROM org_memberships m
                              WHERE m.account_id = a.account_id AND m.org_id = ?3)
                     FROM accounts a WHERE a.issuer = ?1 AND a.subject = ?2",
                    params![LOCAL_ISSUER, candidate, org_id],
                    |row| row.get(0),
                )
                .optional(),
        )?;
        match state {
            None => return Ok(candidate),
            Some(Some(state)) if state != "removed" => return Err(AuthError::MemberExists),
            Some(_) => {}
        }
    }
    Err(AuthError::MemberExists)
}

/// Create a person and their membership, or bring back someone who was removed.
/// A name in use is `member_exists`, and the name of someone who was removed is
/// `member_removed` until the caller says which of the two is meant.
pub fn add_person(
    transaction: &Transaction<'_>,
    org_id: &str,
    person: &NewPerson<'_>,
    actor: Option<&str>,
    action: &str,
    now_text: &str,
) -> Result<String, AuthError> {
    let name = clean_name(person.name, MAX_PERSON_NAME)?;
    let named = match person.returning {
        Returning::New => Vec::new(),
        _ => find_people(transaction, org_id, &name)?,
    };
    if named
        .iter()
        .any(|person| person.state != MembershipState::Removed)
    {
        return Err(AuthError::MemberExists);
    }
    let account_id = match (person.returning, named.as_slice()) {
        // Only their role is chosen again. A person never comes back as a
        // workload, because administrators can act as a workload.
        (Returning::Restore, [removed]) => removed.account_id.clone(),
        (Returning::Restore, []) => return Err(AuthError::NotFound),
        (Returning::Restore, _) => return Err(AuthError::MemberAmbiguous),
        (Returning::Ask, [_, ..]) => return Err(AuthError::MemberRemoved),
        _ => {
            let handle = free_handle(transaction, org_id, &handle_for(&name))?;
            tokens::upsert_account(transaction, LOCAL_ISSUER, &handle, Some(&name), now_text)?
        }
    };
    internal(transaction.execute(
        "INSERT INTO org_memberships
             (org_id, account_id, role, kind, state, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, 'active', ?5, ?5)
         ON CONFLICT(org_id, account_id) DO UPDATE SET
             role = ?3, state = 'active', updated_at = ?5",
        params![
            org_id,
            account_id,
            person.role.as_str(),
            person.kind.as_str(),
            now_text
        ],
    ))?;
    tenancy::write_audit(
        transaction,
        org_id,
        actor,
        action,
        Some(&account_id),
        None,
        now_text,
    )?;
    Ok(account_id)
}

/// Whether an administrator may make this link for somebody in the web app. A
/// join link for a person who joined, or a reset for one without a way in,
/// would let the administrator act as them without them noticing.
pub fn may_make_link(
    connection: &Connection,
    org_id: &str,
    account_id: &str,
    purpose: InvitePurpose,
) -> Result<bool, AuthError> {
    if is_workload(connection, org_id, account_id)? {
        return Ok(true);
    }
    match purpose {
        InvitePurpose::Person => Ok(!has_joined(connection, org_id, account_id)?),
        InvitePurpose::Passkey => can_sign_in(connection, org_id, account_id),
        InvitePurpose::Computer => Ok(false),
    }
}

/// Make one link for an active member. Earlier unused links for the same
/// purpose stop working, so only the newest one is ever live.
pub fn create_invite(
    transaction: &Transaction<'_>,
    org_id: &str,
    account_id: &str,
    purpose: InvitePurpose,
    actor: Option<&str>,
    now: SystemTime,
) -> Result<Zeroizing<String>, AuthError> {
    require_active(transaction, org_id, account_id)?;
    let now_text = rfc3339_utc(now);
    internal(transaction.execute(
        "UPDATE invites SET revoked_at = ?1
         WHERE org_id = ?2 AND account_id = ?3 AND purpose = ?4 AND revoked_at IS NULL",
        params![now_text, org_id, account_id, purpose.as_str()],
    ))?;
    let code = new_code();
    internal(transaction.execute(
        "INSERT INTO invites (invite_id, org_id, account_id, purpose, code_hash, created_at,
                              created_by_account_id, expires_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            Uuid::new_v4().to_string(),
            org_id,
            account_id,
            purpose.as_str(),
            hash_secret(&code).as_slice(),
            now_text,
            actor,
            rfc3339_utc(now + purpose.lifetime()),
        ],
    ))?;
    let action = match purpose {
        InvitePurpose::Passkey => "passkey_reset",
        _ => "invite_create",
    };
    tenancy::write_audit(
        transaction,
        org_id,
        actor,
        action,
        Some(account_id),
        None,
        &now_text,
    )?;
    Ok(code)
}

fn require_active(
    connection: &Connection,
    org_id: &str,
    account_id: &str,
) -> Result<(), AuthError> {
    let state: Option<String> = internal(
        connection
            .query_row(
                "SELECT state FROM org_memberships WHERE org_id = ?1 AND account_id = ?2",
                params![org_id, account_id],
                |row| row.get(0),
            )
            .optional(),
    )?;
    match state.as_deref() {
        Some("active") => Ok(()),
        Some(_) => Err(AuthError::AccountDisabled),
        None => Err(AuthError::NotFound),
    }
}

/// Read an invite without using it up, so a chat preview is harmless.
pub fn view_invite(
    connection: &Connection,
    code: &str,
    now: SystemTime,
) -> Result<InviteView, AuthError> {
    if !is_code(code) {
        return Err(AuthError::InviteNotFound);
    }
    type Row = (InviteView, String, Option<String>);
    let row: Option<Row> = internal(
        connection
            .query_row(
                "SELECT i.invite_id, i.org_id, o.name, i.account_id, a.subject,
                        COALESCE(a.username, a.subject), i.purpose, i.expires_at,
                        i.connected_at IS NULL AND (i.passkey_at IS NULL OR i.passkey_at > ?2),
                        i.passkey_at IS NULL AND (i.connected_at IS NULL OR i.connected_at > ?2),
                        COALESCE(m.state, 'removed'), i.revoked_at
                 FROM invites i
                 JOIN organisations o ON o.org_id = i.org_id
                 JOIN accounts a ON a.account_id = i.account_id
                 LEFT JOIN org_memberships m
                     ON m.org_id = i.org_id AND m.account_id = i.account_id
                 WHERE i.code_hash = ?1",
                params![hash_secret(code).as_slice(), rfc3339_utc(now - SECOND_USE)],
                |row| {
                    let purpose: String = row.get(6)?;
                    let purpose = InvitePurpose::parse(&purpose).unwrap_or(InvitePurpose::Computer);
                    Ok((
                        InviteView {
                            invite_id: row.get(0)?,
                            org_id: row.get(1)?,
                            org_name: row.get(2)?,
                            account_id: row.get(3)?,
                            handle: row.get(4)?,
                            name: row.get(5)?,
                            purpose,
                            expires_at: row.get(7)?,
                            connects: purpose.connects() && row.get(8)?,
                            adds_passkey: purpose.adds_passkey() && row.get(9)?,
                        },
                        row.get(10)?,
                        row.get(11)?,
                    ))
                },
            )
            .optional(),
    )?;
    let Some((view, membership, revoked_at)) = row else {
        return Err(AuthError::InviteNotFound);
    };
    if revoked_at.is_some() {
        return Err(AuthError::InviteConsumed);
    }
    if view.expires_at <= rfc3339_utc(now) {
        return Err(AuthError::InviteExpired);
    }
    if membership != "active" {
        return Err(AuthError::AccountDisabled);
    }
    Ok(view)
}

/// Somebody who got in by one link has no use for another join link, and whoever
/// made it could still connect a computer as them.
pub(crate) fn end_other_join_links(
    transaction: &Transaction<'_>,
    org_id: &str,
    account_id: &str,
    used_invite_id: &str,
    now_text: &str,
) -> Result<(), AuthError> {
    internal(transaction.execute(
        "UPDATE invites SET revoked_at = ?4
         WHERE org_id = ?1 AND account_id = ?2 AND invite_id <> ?3
           AND purpose = 'person' AND revoked_at IS NULL",
        params![org_id, account_id, used_invite_id, now_text],
    ))?;
    Ok(())
}

/// An invite that can still connect a computer.
pub fn connecting_invite(
    connection: &Connection,
    code: &str,
    now: SystemTime,
) -> Result<InviteView, AuthError> {
    let invite = view_invite(connection, code, now)?;
    if !invite.connects {
        return Err(AuthError::InviteConsumed);
    }
    Ok(invite)
}

/// Connect one computer with an invite and issue its rotating credential.
pub fn redeem_invite(
    connection: &mut Connection,
    code: &str,
    device: &DeviceInput,
    lifetimes: Lifetimes,
    now: SystemTime,
) -> Result<IssuedCredentials, AuthError> {
    let now_text = rfc3339_utc(now);
    let transaction = begin(connection)?;
    let invite = connecting_invite(&transaction, code, now)?;
    internal(transaction.execute(
        "UPDATE invites SET connected_at = ?1 WHERE invite_id = ?2",
        params![now_text, invite.invite_id],
    ))?;
    end_other_join_links(
        &transaction,
        &invite.org_id,
        &invite.account_id,
        &invite.invite_id,
        &now_text,
    )?;
    // A script's own device entry stays the script's.
    let requested = match device.requested_device_id.as_deref() {
        Some(id) if !tokens::is_script_device(&transaction, id)? => Some(id),
        _ => None,
    };
    let device_id = tokens::resolve_device(
        &transaction,
        &invite.account_id,
        requested,
        &device.hostname_label,
        device.platform.as_deref(),
        &now_text,
    )?;
    tokens::forget_device_credentials(&transaction, &device_id, &invite.org_id, &now_text)?;
    let org = org_context(&transaction, &invite.org_id, &invite.account_id)?;
    tenancy::ensure_device_grant(
        &transaction,
        &device_id,
        &invite.account_id,
        &org,
        &now_text,
    )?;
    let credentials = tokens::issue_for_account(
        &transaction,
        &invite.account_id,
        &device_id,
        &device.hostname_label,
        &org,
        None,
        lifetimes,
        now,
    )?;
    internal(transaction.commit())?;
    Ok(credentials)
}

pub(crate) fn org_context(
    connection: &Connection,
    org_id: &str,
    account_id: &str,
) -> Result<OrgContext, AuthError> {
    let (name, role, kind): (String, String, String) = internal(
        connection
            .query_row(
                "SELECT o.name, m.role, m.kind FROM org_memberships m
                 JOIN organisations o ON o.org_id = m.org_id
                 WHERE m.org_id = ?1 AND m.account_id = ?2 AND m.state = 'active'",
                params![org_id, account_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional(),
    )?
    .ok_or(AuthError::AccountDisabled)?;
    Ok(OrgContext {
        org_id: org_id.to_owned(),
        name,
        role: OrgRole::parse(&role).ok_or(AuthError::Internal)?,
        kind: OrgKind::parse(&kind).ok_or(AuthError::Internal)?,
    })
}

/// Create a key for a script. The key is returned once and never stored.
pub fn create_key(
    transaction: &Transaction<'_>,
    org_id: &str,
    account_id: &str,
    label: &str,
    lifetime: Duration,
    actor: Option<&str>,
    now: SystemTime,
) -> Result<(ScriptKey, Zeroizing<String>), AuthError> {
    if lifetime.is_zero() || lifetime > DAY * MAX_KEY_DAYS as u32 {
        return Err(AuthError::InvalidPayload);
    }
    let label = clean_name(label, MAX_KEY_LABEL)?;
    // Script key labels become `devices.hostname_label` and are re-checked by
    // `sessions::create_session` (`validate_hostname_label`), so enforce the
    // same hostname/bidi rules at creation time (WT47-001).
    crate::server::sessions::validate_hostname_label(&label)?;
    let org = org_context(transaction, org_id, account_id)?;
    let now_text = rfc3339_utc(now);
    let expires_at = rfc3339_utc(now + lifetime);
    let device_id = tokens::resolve_device(
        transaction,
        account_id,
        None,
        &label,
        Some("script"),
        &now_text,
    )?;
    tenancy::ensure_device_grant(transaction, &device_id, account_id, &org, &now_text)?;
    let key = tokens::new_secret(KEY_PREFIX);
    let key_id = Uuid::new_v4().to_string();
    internal(transaction.execute(
        "INSERT INTO script_keys (key_id, org_id, account_id, device_id, label, key_hash,
                                  created_at, created_by_account_id, expires_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            key_id,
            org_id,
            account_id,
            device_id,
            label,
            hash_secret(&key).as_slice(),
            now_text,
            actor,
            expires_at
        ],
    ))?;
    tenancy::write_audit(
        transaction,
        org_id,
        actor,
        "key_create",
        Some(account_id),
        Some(&device_id),
        &now_text,
    )?;
    let name = display_name(transaction, account_id)?;
    Ok((
        ScriptKey {
            key_id,
            account_id: account_id.to_owned(),
            name,
            label,
            created_at: now_text,
            expires_at,
            last_used_at: None,
            revoked_at: None,
        },
        key,
    ))
}

pub fn display_name(connection: &Connection, account_id: &str) -> Result<String, AuthError> {
    internal(connection.query_row(
        "SELECT COALESCE(username, subject) FROM accounts WHERE account_id = ?1",
        params![account_id],
        |row| row.get(0),
    ))
}

/// The short name this person signs in with.
pub fn handle(connection: &Connection, account_id: &str) -> Result<String, AuthError> {
    internal(connection.query_row(
        "SELECT subject FROM accounts WHERE account_id = ?1",
        params![account_id],
        |row| row.get(0),
    ))
}

/// A script key that still works, and who it works for.
pub struct OpenKey {
    key_id: String,
    account_id: String,
    device_id: String,
    label: String,
    expires_at: String,
    org: OrgContext,
}

/// The script key with this secret, or why it does not work.
pub fn open_key(connection: &Connection, key: &str, now: SystemTime) -> Result<OpenKey, AuthError> {
    type Row = (
        String,
        String,
        String,
        String,
        String,
        String,
        Option<String>,
    );
    let row: Option<Row> = internal(
        connection
            .query_row(
                "SELECT k.key_id, k.org_id, k.account_id, k.device_id, k.label, k.expires_at,
                        COALESCE(k.revoked_at, d.revoked_at, g.revoked_at)
                 FROM script_keys k
                 JOIN devices d ON d.device_id = k.device_id
                 LEFT JOIN device_org_grants g
                     ON g.device_id = k.device_id AND g.org_id = k.org_id
                 WHERE k.key_hash = ?1",
                params![hash_secret(key).as_slice()],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                    ))
                },
            )
            .optional(),
    )?;
    let Some((key_id, org_id, account_id, device_id, label, expires_at, revoked_at)) = row else {
        return Err(AuthError::InvalidToken);
    };
    if revoked_at.is_some() {
        return Err(AuthError::DeviceRevoked);
    }
    if expires_at <= rfc3339_utc(now) {
        return Err(AuthError::TokenExpired);
    }
    let org = org_context(connection, &org_id, &account_id)?;
    Ok(OpenKey {
        key_id,
        account_id,
        device_id,
        label,
        expires_at,
        org,
    })
}

/// Trade a script key for short-lived tokens. They never outlive the key.
pub fn exchange_key(
    connection: &mut Connection,
    key: &str,
    lifetimes: Lifetimes,
    now: SystemTime,
) -> Result<IssuedCredentials, AuthError> {
    let now_text = rfc3339_utc(now);
    let transaction = begin(connection)?;
    let OpenKey {
        key_id,
        account_id,
        device_id,
        label,
        expires_at,
        org,
    } = open_key(&transaction, key, now)?;
    internal(transaction.execute(
        "UPDATE script_keys SET last_used_at = ?1 WHERE key_id = ?2",
        params![now_text, key_id],
    ))?;
    internal(transaction.execute(
        "UPDATE devices SET last_seen_at = ?1, updated_at = ?1 WHERE device_id = ?2",
        params![now_text, device_id],
    ))?;
    let credentials = tokens::issue_for_account(
        &transaction,
        &account_id,
        &device_id,
        &label,
        &org,
        Some((&key_id, &expires_at)),
        lifetimes,
        now,
    )?;
    internal(transaction.commit())?;
    Ok(credentials)
}

/// Members meant by a name: the one with that handle, else everyone with that
/// display name.
pub fn find_people(
    connection: &Connection,
    org_id: &str,
    name: &str,
) -> Result<Vec<Person>, AuthError> {
    let people = list_people(connection, org_id)?;
    let wanted = name.trim();
    if let Some(person) = people.iter().find(|person| person.handle == wanted) {
        return Ok(vec![person.clone()]);
    }
    let (present, removed): (Vec<_>, Vec<_>) = people
        .into_iter()
        .filter(|person| {
            person.name.eq_ignore_ascii_case(wanted) || person.handle == handle_for(wanted)
        })
        .partition(|person| person.state != MembershipState::Removed);
    Ok(if present.is_empty() { removed } else { present })
}

/// The one member a name means.
pub fn find_person(connection: &Connection, org_id: &str, name: &str) -> Result<Person, AuthError> {
    let mut people = find_people(connection, org_id, name)?;
    match people.pop() {
        Some(person) if people.is_empty() => Ok(person),
        _ => Err(AuthError::NotFound),
    }
}

/// People whose account came from the earlier OpenID sign-in. Their recorded
/// identity may not look like their name.
pub fn earlier_people(connection: &Connection, org_id: &str) -> Result<i64, AuthError> {
    internal(connection.query_row(
        "SELECT COUNT(*) FROM org_memberships m JOIN accounts a ON a.account_id = m.account_id
         WHERE m.org_id = ?1 AND m.state <> 'removed' AND a.issuer <> ?2",
        params![org_id, LOCAL_ISSUER],
        |row| row.get(0),
    ))
}

/// True when this person has a passkey or password here.
pub fn can_sign_in(
    connection: &Connection,
    org_id: &str,
    account_id: &str,
) -> Result<bool, AuthError> {
    internal(connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM passkeys WHERE org_id = ?1 AND account_id = ?2)
             OR EXISTS(SELECT 1 FROM passwords WHERE org_id = ?1 AND account_id = ?2)",
        params![org_id, account_id],
        |row| row.get(0),
    ))
}

const HAS_JOINED_COMPUTER_SQL: &str =
    "SELECT EXISTS(SELECT 1 FROM devices d CROSS JOIN device_org_grants g
                       ON g.device_id = d.device_id
                   WHERE d.account_id = ?2 AND d.revoked_at IS NULL
                     AND g.org_id = ?1 AND g.account_id = ?2 AND g.state = 'active')";

/// True when this person can already get in by themselves. An administrator then
/// cannot make another link that would act as them without them noticing.
pub fn has_joined(
    connection: &Connection,
    org_id: &str,
    account_id: &str,
) -> Result<bool, AuthError> {
    let has_computer: bool = internal(connection.query_row(
        HAS_JOINED_COMPUTER_SQL,
        params![org_id, account_id],
        |row| row.get(0),
    ))?;
    Ok(has_computer || can_sign_in(connection, org_id, account_id)?)
}

/// A workload has nobody behind it, so an administrator looks after its links
/// and keys. A person looks after their own.
pub fn is_workload(
    connection: &Connection,
    org_id: &str,
    account_id: &str,
) -> Result<bool, AuthError> {
    internal(connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM org_memberships
                       WHERE org_id = ?1 AND account_id = ?2 AND kind = 'workload')",
        params![org_id, account_id],
        |row| row.get(0),
    ))
}

/// The administrator named in the configuration of an organisation without one.
/// Their name in another organisation belongs to someone else.
pub(crate) fn bootstrap_admin(
    transaction: &Transaction<'_>,
    org_id: &str,
    name: &str,
    now_text: &str,
) -> Result<String, AuthError> {
    let member: Option<String> = internal(
        transaction
            .query_row(
                "SELECT m.account_id FROM org_memberships m
                 JOIN accounts a ON a.account_id = m.account_id
                 WHERE m.org_id = ?1 AND a.issuer = ?2 AND (a.subject = ?3 OR a.username = ?4)
                 ORDER BY a.subject <> ?3 LIMIT 1",
                params![org_id, LOCAL_ISSUER, handle_for(name), name],
                |row| row.get(0),
            )
            .optional(),
    )?;
    if let Some(account_id) = member {
        internal(transaction.execute(
            "UPDATE org_memberships
             SET role = 'admin', kind = 'human', state = 'active', updated_at = ?3
             WHERE org_id = ?1 AND account_id = ?2",
            params![org_id, account_id, now_text],
        ))?;
        return Ok(account_id);
    }
    let handle = free_handle(transaction, org_id, &handle_for(name))?;
    let account_id =
        tokens::upsert_account(transaction, LOCAL_ISSUER, &handle, Some(name), now_text)?;
    internal(transaction.execute(
        "INSERT INTO org_memberships
             (org_id, account_id, role, kind, state, created_at, updated_at)
         VALUES (?1, ?2, 'admin', 'human', 'active', ?3, ?3)",
        params![org_id, account_id, now_text],
    ))?;
    Ok(account_id)
}

pub fn list_people(connection: &Connection, org_id: &str) -> Result<Vec<Person>, AuthError> {
    let mut statement = internal(connection.prepare(
        "SELECT a.account_id, a.subject, COALESCE(a.username, a.subject), m.role, m.kind,
                m.state, m.created_at
         FROM org_memberships m JOIN accounts a ON a.account_id = m.account_id
         WHERE m.org_id = ?1
         ORDER BY m.state <> 'active', COALESCE(a.username, a.subject) COLLATE NOCASE",
    ))?;
    let rows = internal(statement.query_map(params![org_id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, String>(5)?,
            row.get::<_, String>(6)?,
        ))
    }))?;
    rows.map(|row| {
        let (account_id, handle, name, role, kind, state, created_at) = internal(row)?;
        Ok(Person {
            account_id,
            handle,
            name,
            role: OrgRole::parse(&role).ok_or(AuthError::Internal)?,
            kind: OrgKind::parse(&kind).ok_or(AuthError::Internal)?,
            state: MembershipState::parse(&state).ok_or(AuthError::Internal)?,
            created_at,
        })
    })
    .collect()
}

pub fn list_keys(connection: &Connection, org_id: &str) -> Result<Vec<ScriptKey>, AuthError> {
    let mut statement = internal(connection.prepare(
        "SELECT k.key_id, k.account_id, COALESCE(a.username, a.subject), k.label, k.created_at,
                k.expires_at, k.last_used_at,
                COALESCE(k.revoked_at, d.revoked_at, g.revoked_at)
         FROM script_keys k JOIN accounts a ON a.account_id = k.account_id
         JOIN devices d ON d.device_id = k.device_id
         LEFT JOIN device_org_grants g ON g.device_id = k.device_id AND g.org_id = k.org_id
         WHERE k.org_id = ?1 ORDER BY k.created_at DESC, k.key_id",
    ))?;
    let rows = internal(statement.query_map(params![org_id], |row| {
        Ok(ScriptKey {
            key_id: row.get(0)?,
            account_id: row.get(1)?,
            name: row.get(2)?,
            label: row.get(3)?,
            created_at: row.get(4)?,
            expires_at: row.get(5)?,
            last_used_at: row.get(6)?,
            revoked_at: row.get(7)?,
        })
    }))?;
    rows.map(internal).collect()
}

pub(crate) const LIST_ACTIVE_KEYS_SQL: &str =
    "SELECT k.key_id, k.account_id, COALESCE(a.username, a.subject), k.label, k.created_at,
            k.expires_at, k.last_used_at
     FROM script_keys k
     JOIN accounts a ON a.account_id = k.account_id
     JOIN devices d ON d.device_id = k.device_id
     LEFT JOIN device_org_grants g ON g.device_id = k.device_id AND g.org_id = k.org_id
     WHERE k.org_id = ?1 AND k.revoked_at IS NULL
       AND d.revoked_at IS NULL AND g.revoked_at IS NULL
       AND (?2 IS NULL OR k.account_id = ?2)
     ORDER BY k.created_at DESC, k.key_id
     LIMIT ?3";

/// List only active (non-revoked) script keys for the web API, filtered and
/// bounded in SQL using `script_keys_active_by_org` (ARCH47-002).
pub(crate) fn list_active_keys(
    connection: &Connection,
    org_id: &str,
    account_id: Option<&str>,
    limit: usize,
) -> Result<Vec<ScriptKey>, AuthError> {
    let mut statement = internal(connection.prepare(LIST_ACTIVE_KEYS_SQL))?;
    let rows = internal(
        statement.query_map(params![org_id, account_id, limit as i64], |row| {
            Ok(ScriptKey {
                key_id: row.get(0)?,
                account_id: row.get(1)?,
                name: row.get(2)?,
                label: row.get(3)?,
                created_at: row.get(4)?,
                expires_at: row.get(5)?,
                last_used_at: row.get(6)?,
                revoked_at: None,
            })
        }),
    )?;
    rows.map(internal).collect()
}

/// End a script key and everything issued from it.
pub fn revoke_key(
    transaction: &Transaction<'_>,
    org_id: &str,
    key_id: &str,
    actor: Option<&str>,
    now: SystemTime,
) -> Result<(), AuthError> {
    let device_id: Option<String> = internal(
        transaction
            .query_row(
                "SELECT device_id FROM script_keys WHERE org_id = ?1 AND key_id = ?2",
                params![org_id, key_id],
                |row| row.get(0),
            )
            .optional(),
    )?;
    let device_id = device_id.ok_or(AuthError::NotFound)?;
    tenancy::revoke_device_transaction(transaction, org_id, &device_id, actor, &rfc3339_utc(now))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::test_support::migrated_connection;

    const LIFETIMES: Lifetimes = Lifetimes {
        access: Duration::from_secs(900),
        refresh: Duration::from_secs(7_776_000),
    };

    fn at(day: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000) + DAY * day as u32
    }

    fn laptop() -> DeviceInput {
        DeviceInput {
            requested_device_id: None,
            hostname_label: "laptop".to_owned(),
            platform: Some("linux".to_owned()),
        }
    }

    fn set_up(connection: &mut Connection) -> SetupOutcome {
        let input = SetupInput {
            organisation: "Acme".to_owned(),
            person: "Sam Lee".to_owned(),
            public_origin: Some("https://chat.example.com".to_owned()),
        };
        setup(connection, &input, at(0)).expect("setup")
    }

    fn write<T>(connection: &mut Connection, work: impl FnOnce(&Transaction<'_>) -> T) -> T {
        let transaction = begin(connection).expect("transaction");
        let value = work(&transaction);
        transaction.commit().expect("commit");
        value
    }

    fn add_as(
        connection: &mut Connection,
        org_id: &str,
        name: &str,
        returning: Returning,
    ) -> Result<String, AuthError> {
        write(connection, |transaction| {
            add_person(
                transaction,
                org_id,
                &NewPerson {
                    name,
                    role: OrgRole::Member,
                    kind: OrgKind::Human,
                    returning,
                },
                None,
                "member_add",
                &rfc3339_utc(at(0)),
            )
        })
    }

    fn add(connection: &mut Connection, org_id: &str, name: &str) -> Result<String, AuthError> {
        add_as(connection, org_id, name, Returning::Ask)
    }

    fn invite(connection: &mut Connection, org_id: &str, account_id: &str) -> Zeroizing<String> {
        write(connection, |transaction| {
            create_invite(
                transaction,
                org_id,
                account_id,
                InvitePurpose::Person,
                None,
                at(0),
            )
        })
        .expect("invite")
    }

    #[test]
    fn names_become_short_unique_handles() {
        assert_eq!(handle_for("Sam Lee"), "sam-lee");
        assert_eq!(handle_for("  Zoë!  "), "zo");
        assert!(handle_for("日本").starts_with("person-"));
        assert!(handle_for(&"a".repeat(200)).len() <= MAX_HANDLE);
        for name in ["", "  ", "a\nb"] {
            assert!(clean_name(name, MAX_PERSON_NAME).is_err(), "{name:?}");
        }
    }

    #[test]
    fn a_server_is_set_up_once() {
        let mut connection = migrated_connection();
        assert!(needs_setup(&connection).expect("state"));
        let outcome = set_up(&mut connection);
        assert!(!needs_setup(&connection).expect("state"));
        assert_eq!(
            public_origin(&connection).expect("origin").as_deref(),
            Some("https://chat.example.com")
        );
        let people = list_people(&connection, &outcome.org_id).expect("people");
        assert_eq!(people.len(), 1);
        assert_eq!(
            (people[0].handle.as_str(), people[0].role),
            ("sam-lee", OrgRole::Admin)
        );
        let again = SetupInput {
            organisation: "Other".to_owned(),
            person: "Eve".to_owned(),
            public_origin: None,
        };
        assert_eq!(
            setup(&mut connection, &again, at(0)).err(),
            Some(AuthError::AlreadySetUp)
        );
    }

    #[test]
    fn an_invite_connects_once_before_it_expires() {
        let mut connection = migrated_connection();
        let outcome = set_up(&mut connection);
        assert_eq!(
            redeem_invite(&mut connection, &outcome.code, &laptop(), LIFETIMES, at(7)).err(),
            Some(AuthError::InviteExpired)
        );
        let issued = redeem_invite(&mut connection, &outcome.code, &laptop(), LIFETIMES, at(6))
            .expect("connect");
        assert_eq!(issued.account_id, outcome.account_id);
        assert_eq!(
            redeem_invite(&mut connection, &outcome.code, &laptop(), LIFETIMES, at(6)).err(),
            Some(AuthError::InviteConsumed)
        );
        // The same link still adds the passkey, but only for a few minutes.
        let minutes = |count: u64| at(6) + Duration::from_secs(count * 60);
        for (time, adds_passkey) in [(minutes(14), true), (minutes(15), false)] {
            let view = view_invite(&connection, &outcome.code, time).expect("view");
            assert!(!view.connects);
            assert_eq!(view.adds_passkey, adds_passkey);
        }
    }

    #[test]
    fn a_link_connects_only_soon_after_it_created_a_passkey() {
        for (minutes, allowed) in [(14, true), (15, false)] {
            let mut connection = migrated_connection();
            let outcome = set_up(&mut connection);
            connection
                .execute(
                    "UPDATE invites SET passkey_at = ?1",
                    params![rfc3339_utc(at(0))],
                )
                .expect("passkey made");
            let later = at(0) + Duration::from_secs(minutes * 60);
            let result = redeem_invite(&mut connection, &outcome.code, &laptop(), LIFETIMES, later);
            if allowed {
                assert!(result.is_ok());
            } else {
                assert_eq!(result.err(), Some(AuthError::InviteConsumed));
            }
        }
    }

    #[test]
    fn an_administrator_cannot_make_a_link_that_acts_as_a_member() {
        let mut connection = migrated_connection();
        let org_id = set_up(&mut connection).org_id;
        let maya = add(&mut connection, &org_id, "Maya").expect("add");
        let allowed = |connection: &Connection| {
            [
                InvitePurpose::Person,
                InvitePurpose::Passkey,
                InvitePurpose::Computer,
            ]
            .map(|purpose| may_make_link(connection, &org_id, &maya, purpose).expect("rule"))
        };
        assert_eq!(allowed(&connection), [true, false, false], "not joined yet");
        let kept = invite(&mut connection, &org_id, &maya);
        let code = write(&mut connection, |transaction| {
            create_invite(
                transaction,
                &org_id,
                &maya,
                InvitePurpose::Computer,
                None,
                at(0),
            )
        })
        .expect("another link");
        redeem_invite(&mut connection, &code, &laptop(), LIFETIMES, at(0)).expect("connect");
        assert_eq!(
            allowed(&connection),
            [false, false, false],
            "has a computer"
        );
        assert_eq!(
            view_invite(&connection, &kept, at(0)).err(),
            Some(AuthError::InviteConsumed),
            "the join link ended when they got in another way"
        );
        // Nor can they come back as a workload, which administrators control.
        connection
            .execute(
                "UPDATE org_memberships SET state = 'removed' WHERE account_id = ?1",
                params![maya],
            )
            .expect("remove");
        write(&mut connection, |transaction| {
            add_person(
                transaction,
                &org_id,
                &NewPerson {
                    name: "maya",
                    role: OrgRole::Member,
                    kind: OrgKind::Workload,
                    returning: Returning::Restore,
                },
                None,
                "member_add",
                &rfc3339_utc(at(1)),
            )
        })
        .expect("restore");
        assert!(!is_workload(&connection, &org_id, &maya).expect("kind"));
    }

    #[test]
    fn a_join_link_never_takes_over_the_device_of_a_script_key() {
        let mut connection = migrated_connection();
        let outcome = set_up(&mut connection);
        let (_, secret) = write(&mut connection, |transaction| {
            create_key(
                transaction,
                &outcome.org_id,
                &outcome.account_id,
                "nightly",
                DAY,
                None,
                at(0),
            )
        })
        .expect("key");
        let script = exchange_key(&mut connection, &secret, LIFETIMES, at(0)).expect("exchange");
        let device = DeviceInput {
            requested_device_id: Some(script.device_id.clone()),
            ..laptop()
        };
        let issued = redeem_invite(&mut connection, &outcome.code, &device, LIFETIMES, at(0))
            .expect("connect");
        assert_ne!(issued.device_id, script.device_id);
    }

    /// One for each run of a script, for years.
    #[test]
    fn a_script_leaves_no_expired_secrets_and_a_dead_key_is_shown_as_ended() {
        let mut connection = migrated_connection();
        let outcome = set_up(&mut connection);
        let (_, secret) = write(&mut connection, |transaction| {
            let (org, person) = (&outcome.org_id, &outcome.account_id);
            create_key(transaction, org, person, "nightly", DAY * 300, None, at(0))
        })
        .expect("key");
        let lifetimes = Lifetimes {
            refresh: DAY,
            ..LIFETIMES
        };
        for day in 0..20 {
            exchange_key(&mut connection, &secret, lifetimes, at(day)).expect("exchange");
        }
        let left: i64 = connection
            .query_row("SELECT count(*) FROM refresh_credentials", [], |row| {
                row.get(0)
            })
            .expect("count");
        assert!(left <= 3, "{left}");
        let ended = |connection: &Connection| {
            let keys = list_keys(connection, &outcome.org_id).expect("keys");
            keys[0].revoked_at.is_some()
        };
        assert!(!ended(&connection));
        // What a secret that is used twice does.
        connection
            .execute(
                "UPDATE device_org_grants SET state = 'revoked', revoked_at = ?1",
                params![rfc3339_utc(at(20))],
            )
            .expect("reuse");
        assert!(ended(&connection));
    }

    #[test]
    fn only_the_newest_invite_works_and_a_removed_person_cannot_use_one() {
        let mut connection = migrated_connection();
        let org_id = set_up(&mut connection).org_id;
        let maya = add(&mut connection, &org_id, "Maya").expect("add");
        let first = invite(&mut connection, &org_id, &maya);
        let second = invite(&mut connection, &org_id, &maya);
        assert_eq!(
            view_invite(&connection, &first, at(0)).err(),
            Some(AuthError::InviteConsumed)
        );
        assert!(view_invite(&connection, &second, at(0)).is_ok());
        connection
            .execute(
                "UPDATE org_memberships SET state = 'removed' WHERE account_id = ?1",
                params![maya],
            )
            .expect("remove");
        assert_eq!(
            redeem_invite(&mut connection, &second, &laptop(), LIFETIMES, at(0)).err(),
            Some(AuthError::AccountDisabled)
        );
        // The same name may be the same person or somebody else: never guess.
        assert_eq!(
            add(&mut connection, &org_id, "Maya"),
            Err(AuthError::MemberRemoved)
        );
        let other = add_as(&mut connection, &org_id, "Maya", Returning::New).expect("new person");
        assert_ne!(other, maya);
        // Coming back keeps the same account, so old messages keep their author.
        assert_eq!(
            add_as(&mut connection, &org_id, "Maya", Returning::Restore),
            Err(AuthError::MemberExists),
            "the new Maya has the name now"
        );
        let remove = |connection: &Connection, account_id: &str| {
            connection
                .execute(
                    "UPDATE org_memberships SET state = 'removed' WHERE account_id = ?1",
                    params![account_id],
                )
                .expect("remove");
        };
        remove(&connection, &other);
        // Two removed people had the name, so it must be said which.
        assert_eq!(
            add_as(&mut connection, &org_id, "Maya", Returning::Restore),
            Err(AuthError::MemberAmbiguous)
        );
        assert_eq!(
            add_as(&mut connection, &org_id, "maya-2", Returning::Restore),
            Ok(other)
        );
        assert_eq!(
            add_as(&mut connection, &org_id, "maya", Returning::Restore),
            Ok(maya)
        );
        assert_eq!(
            add_as(&mut connection, &org_id, "Lee", Returning::Restore),
            Err(AuthError::NotFound)
        );
    }

    #[test]
    fn the_same_name_in_another_organisation_is_another_person() {
        let mut connection = migrated_connection();
        let org_id = set_up(&mut connection).org_id;
        let here = add(&mut connection, &org_id, "Maya").expect("add");
        assert_eq!(
            add(&mut connection, &org_id, "maya"),
            Err(AuthError::MemberExists)
        );
        let other = Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO organisations (org_id, name, created_at) VALUES (?1, 'Other', ?2)",
                params![other, rfc3339_utc(at(0))],
            )
            .expect("organisation");
        let there = add(&mut connection, &other, "Maya").expect("add elsewhere");
        assert_ne!(here, there);
        assert_eq!(
            find_person(&connection, &other, "maya")
                .expect("find")
                .handle,
            "maya-2"
        );
        assert_eq!(
            add(&mut connection, &other, "Maya"),
            Err(AuthError::MemberExists)
        );
    }

    #[test]
    fn a_script_key_ends_at_its_date_or_when_revoked() {
        let mut connection = migrated_connection();
        let outcome = set_up(&mut connection);
        let (org_id, account_id) = (outcome.org_id, outcome.account_id);
        let create = |connection: &mut Connection, days: u32| {
            write(connection, |transaction| {
                create_key(
                    transaction,
                    &org_id,
                    &account_id,
                    "nightly",
                    DAY * days,
                    None,
                    at(0),
                )
            })
        };
        for days in [0, 366] {
            assert!(create(&mut connection, days).is_err(), "{days}");
        }
        let (key, secret) = create(&mut connection, 30).expect("key");
        assert!(secret.starts_with(KEY_PREFIX));

        let issued = exchange_key(&mut connection, &secret, LIFETIMES, at(29)).expect("exchange");
        assert_eq!(
            issued.refresh_expires_at, key.expires_at,
            "never outlives it"
        );
        assert_eq!(
            exchange_key(&mut connection, &secret, LIFETIMES, at(30)).err(),
            Some(AuthError::TokenExpired)
        );
        write(&mut connection, |transaction| {
            revoke_key(transaction, &org_id, &key.key_id, None, at(1))
        })
        .expect("revoke");
        assert_eq!(
            exchange_key(&mut connection, &secret, LIFETIMES, at(2)).err(),
            Some(AuthError::DeviceRevoked)
        );
    }

    #[test]
    fn cycle47_clean_name_rejects_bidi_and_key_and_joined_plans() {
        let mut connection = migrated_connection();
        let outcome = set_up(&mut connection);
        let (org_id, account_id) = (outcome.org_id, outcome.account_id);
        // WT47-001: script key labels become devices.hostname_label and must
        // reject Unicode bidi controls just like sessions::validate_hostname_label,
        // while normal RTL scripts remain allowed.
        for bad in ["build\u{202e}txt", "name\u{2066}iso"] {
            let bidi_key = write(&mut connection, |tx| {
                create_key(tx, &org_id, &account_id, bad, DAY * 10, None, at(0))
            });
            assert_eq!(bidi_key.err(), Some(AuthError::InvalidPayload));
        }
        let (rtl_key, _) = write(&mut connection, |tx| {
            create_key(tx, &org_id, &account_id, "שלום", DAY * 10, None, at(0))
        })
        .expect("normal RTL script key label must be allowed");
        write(&mut connection, |tx| {
            revoke_key(tx, &org_id, &rtl_key.key_id, None, at(0))
        })
        .expect("revoke rtl");

        // ARCH47-002: list_active_keys filters revoked keys and non-admin owner in SQL.
        let (k1, _) = write(&mut connection, |tx| {
            create_key(
                tx,
                &org_id,
                &account_id,
                "active-key",
                DAY * 10,
                None,
                at(0),
            )
        })
        .expect("k1");
        let (k2, _) = write(&mut connection, |tx| {
            create_key(
                tx,
                &org_id,
                &account_id,
                "revoked-key",
                DAY * 10,
                None,
                at(1),
            )
        })
        .expect("k2");
        write(&mut connection, |tx| {
            revoke_key(tx, &org_id, &k2.key_id, None, at(2))
        })
        .expect("revoke k2");
        let active = list_active_keys(&connection, &org_id, None, 100).expect("active");
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].key_id, k1.key_id);
        let other =
            list_active_keys(&connection, &org_id, Some("other-account"), 100).expect("other");
        assert!(other.is_empty());

        // ARCH47-001 & ARCH47-002 EXPLAIN QUERY PLAN checks.
        let plan_joined: String = connection
            .prepare(&format!("EXPLAIN QUERY PLAN {HAS_JOINED_COMPUTER_SQL}"))
            .unwrap()
            .query_map(params![&org_id, &account_id], |r| r.get::<_, String>(3))
            .unwrap()
            .map(|r| r.unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            plan_joined.contains("devices_by_account")
                && !plan_joined.contains("device_org_grants_by_org"),
            "HAS_JOINED_COMPUTER_SQL must drive from devices_by_account:\n{plan_joined}"
        );

        let plan_keys: String = connection
            .prepare(&format!("EXPLAIN QUERY PLAN {LIST_ACTIVE_KEYS_SQL}"))
            .unwrap()
            .query_map(params![&org_id, Option::<&str>::None, 100i64], |r| {
                r.get::<_, String>(3)
            })
            .unwrap()
            .map(|r| r.unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            plan_keys.contains("script_keys_active_by_org")
                && plan_keys.contains("device_org_grants_by_device")
                && !plan_keys.contains("TEMP B-TREE"),
            "LIST_ACTIVE_KEYS_SQL must use script_keys_active_by_org + device_org_grants_by_device:\n{plan_keys}"
        );
    }
}
