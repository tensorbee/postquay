//! Signed release metadata for F-057.
//!
//! The release manifest is canonical JSON signed as an OpenSSH `sshsig`
//! signature with an Ed25519 key in the `postquay-release` namespace. This
//! module verifies the same signature with the maintained `ssh-key` 0.7 crate
//! (RustCrypto, `ed25519` feature), so the POSIX installer's
//! `ssh-keygen -Y verify` and this verifier agree on the exact manifest bytes.
//!
//! The scheme keeps pinned trust (`trust/keys.json`), signed rotation with a
//! monotonic `rotation_seq`, `expires_at`, monotonic `release_seq` replay
//! protection and `--allow-downgrade`. It never generates or stores a private
//! key; tests generate disposable keys in a temporary directory.

use crate::domain::{ErrorBody, PROTOCOL_VERSION};
use crate::journal;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use ssh_key::{PublicKey, SshSig};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const RELEASE_NAMESPACE: &str = "postquay-release";
pub const MANIFEST_FORMAT_VERSION: u64 = 1;
pub const TRUST_FORMAT_VERSION: u64 = 1;
pub const ROTATION_FORMAT_VERSION: u64 = 1;
pub const STABLE_CHANNEL: &str = "stable";
const MAX_NOTES: usize = 4096;
const MAX_KEY_ID: usize = 64;
const MAX_ARCHIVE_NAME: usize = 256;

const MANIFEST_FIELDS: &[&str] = &[
    "format_version",
    "release_seq",
    "channel",
    "version",
    "target",
    "archive",
    "size_bytes",
    "sha256",
    "created_at",
    "expires_at",
    "key_id",
    "local_schema_min",
    "local_schema_max",
    "protocol_major",
    "notes",
];
const TRUST_STORE_FIELDS: &[&str] = &["format_version", "rotation_seq", "keys", "revoked"];
const TRUST_KEY_FIELDS: &[&str] = &[
    "key_id",
    "algorithm",
    "public_key",
    "not_before",
    "not_after",
];
const ROTATION_FIELDS: &[&str] = &["format_version", "rotation_seq", "add_keys", "revoke_keys"];

/// One parsed release manifest. The signature is checked over the exact
/// `manifest.json` bytes, never a reserialisation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    pub format_version: u64,
    pub release_seq: u64,
    pub channel: String,
    pub version: String,
    pub target: String,
    pub archive: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub created_at: String,
    pub expires_at: String,
    pub key_id: String,
    pub local_schema_min: i64,
    pub local_schema_max: i64,
    pub protocol_major: u64,
    pub notes: String,
}

/// One pinned signing key. `not_before`/`not_after` are optional RFC 3339 UTC
/// bounds; a pinned single key from `--trust-key` is unbounded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustKey {
    pub key_id: String,
    pub algorithm: String,
    pub public_key: String,
    pub not_before: Option<String>,
    pub not_after: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustStore {
    pub format_version: u64,
    pub rotation_seq: u64,
    pub keys: Vec<TrustKey>,
    pub revoked: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rotation {
    pub format_version: u64,
    pub rotation_seq: u64,
    pub add_keys: Vec<TrustKey>,
    pub revoke_keys: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct VerifyOptions {
    pub manifest: PathBuf,
    pub signature: PathBuf,
    pub archive: PathBuf,
    pub trust_key: Option<PathBuf>,
    pub trust_store: Option<PathBuf>,
    pub rotation: Option<PathBuf>,
    pub rotation_signature: Option<PathBuf>,
    pub install_root: Option<PathBuf>,
    pub allow_downgrade: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerificationReport {
    pub version: String,
    pub release_seq: u64,
    pub target: String,
    pub channel: String,
    pub key_id: String,
    pub downgrade: bool,
}

impl VerificationReport {
    pub fn to_json(&self) -> Value {
        json!({
            "verified": true,
            "version": self.version,
            "release_seq": self.release_seq,
            "target": self.target,
            "channel": self.channel,
            "key_id": self.key_id,
            "downgrade": self.downgrade,
        })
    }
}

fn release_not_found() -> ErrorBody {
    ErrorBody::new("not_found", false, "A release file is missing.")
}

fn release_invalid() -> ErrorBody {
    ErrorBody::invalid_request()
}

/// Canonical JSON: sorted keys, no insignificant whitespace and no trailing
/// newline. `serde_json`'s default map is ordered, so insertion order does not
/// affect the bytes. The release script and tests are the producers; the
/// verifier checks the exact signed bytes and never reserialises.
#[allow(dead_code)] // Used by `scripts/release.py` parity tests and module tests.
pub fn canonical_manifest(manifest: &Manifest) -> Vec<u8> {
    let mut object = Map::new();
    object.insert(
        "format_version".into(),
        Value::from(manifest.format_version),
    );
    object.insert("release_seq".into(), Value::from(manifest.release_seq));
    object.insert("channel".into(), Value::String(manifest.channel.clone()));
    object.insert("version".into(), Value::String(manifest.version.clone()));
    object.insert("target".into(), Value::String(manifest.target.clone()));
    object.insert("archive".into(), Value::String(manifest.archive.clone()));
    object.insert("size_bytes".into(), Value::from(manifest.size_bytes));
    object.insert("sha256".into(), Value::String(manifest.sha256.clone()));
    object.insert(
        "created_at".into(),
        Value::String(manifest.created_at.clone()),
    );
    object.insert(
        "expires_at".into(),
        Value::String(manifest.expires_at.clone()),
    );
    object.insert("key_id".into(), Value::String(manifest.key_id.clone()));
    object.insert(
        "local_schema_min".into(),
        Value::from(manifest.local_schema_min),
    );
    object.insert(
        "local_schema_max".into(),
        Value::from(manifest.local_schema_max),
    );
    object.insert(
        "protocol_major".into(),
        Value::from(manifest.protocol_major),
    );
    object.insert("notes".into(), Value::String(manifest.notes.clone()));
    serde_json::to_vec(&Value::Object(object)).expect("canonical manifest JSON is serialisable")
}

pub fn parse_manifest(bytes: &[u8]) -> Result<Manifest, ErrorBody> {
    let value: Value =
        serde_json::from_slice(bytes).map_err(|_| ErrorBody::release_unverified())?;
    let object = value
        .as_object()
        .ok_or_else(ErrorBody::release_unverified)?;
    if !only_fields(object, MANIFEST_FIELDS) {
        return Err(ErrorBody::release_unverified());
    }

    let format_version =
        u64_field(object, "format_version").ok_or_else(ErrorBody::release_unverified)?;
    if format_version != MANIFEST_FORMAT_VERSION {
        return Err(ErrorBody::release_unverified());
    }
    let release_seq = u64_field(object, "release_seq")
        .filter(|value| *value > 0)
        .ok_or_else(ErrorBody::release_unverified)?;
    let channel = bounded_string(object, "channel", 16, |character| {
        character.is_ascii_lowercase()
    })
    .ok_or_else(ErrorBody::release_unverified)?;
    let version = bounded_string(object, "version", 64, version_character)
        .ok_or_else(ErrorBody::release_unverified)?;
    let target = bounded_string(object, "target", 40, target_character)
        .ok_or_else(ErrorBody::release_unverified)?;
    let archive = string_field(object, "archive").ok_or_else(ErrorBody::release_unverified)?;
    if !archive_name(archive) {
        return Err(ErrorBody::release_unverified());
    }
    let size_bytes = u64_field(object, "size_bytes").ok_or_else(ErrorBody::release_unverified)?;
    let sha256 = string_field(object, "sha256")
        .filter(|value| sha256_word(value))
        .ok_or_else(ErrorBody::release_unverified)?;
    let created_at = string_field(object, "created_at")
        .filter(|value| parse_rfc3339(value).is_some())
        .ok_or_else(ErrorBody::release_unverified)?;
    let expires_at = string_field(object, "expires_at")
        .filter(|value| parse_rfc3339(value).is_some())
        .ok_or_else(ErrorBody::release_unverified)?;
    let key_id = string_field(object, "key_id")
        .filter(|value| key_id_word(value))
        .ok_or_else(ErrorBody::release_unverified)?;
    let local_schema_min = i64_field(object, "local_schema_min")
        .filter(|value| *value >= 0)
        .ok_or_else(ErrorBody::release_unverified)?;
    let local_schema_max = i64_field(object, "local_schema_max")
        .filter(|value| *value >= 0)
        .ok_or_else(ErrorBody::release_unverified)?;
    if local_schema_min > local_schema_max {
        return Err(ErrorBody::release_unverified());
    }
    let protocol_major = u64_field(object, "protocol_major")
        .filter(|value| *value > 0)
        .ok_or_else(ErrorBody::release_unverified)?;
    let notes = string_field(object, "notes").ok_or_else(ErrorBody::release_unverified)?;
    if notes.len() > MAX_NOTES
        || notes
            .chars()
            .any(|character| character.is_control() && !matches!(character, '\n' | '\t' | '\r'))
    {
        return Err(ErrorBody::release_unverified());
    }

    Ok(Manifest {
        format_version,
        release_seq,
        channel,
        version,
        target,
        archive: archive.to_owned(),
        size_bytes,
        sha256: sha256.to_owned(),
        created_at: created_at.to_owned(),
        expires_at: expires_at.to_owned(),
        key_id: key_id.to_owned(),
        local_schema_min,
        local_schema_max,
        protocol_major,
        notes: notes.to_owned(),
    })
}

pub fn parse_trust_store(bytes: &[u8]) -> Result<TrustStore, ErrorBody> {
    let value: Value = serde_json::from_slice(bytes).map_err(|_| release_invalid())?;
    let object = value.as_object().ok_or_else(release_invalid)?;
    if !only_fields(object, TRUST_STORE_FIELDS) {
        return Err(release_invalid());
    }
    let format_version = u64_field(object, "format_version").ok_or_else(release_invalid)?;
    if format_version != TRUST_FORMAT_VERSION {
        return Err(release_invalid());
    }
    let rotation_seq = u64_field(object, "rotation_seq").ok_or_else(release_invalid)?;
    let entries = object
        .get("keys")
        .and_then(Value::as_array)
        .ok_or_else(release_invalid)?;
    let mut keys = Vec::with_capacity(entries.len());
    for entry in entries {
        keys.push(parse_trust_key(entry)?);
    }
    ensure_unique_key_ids(&keys)?;
    let mut revoked = Vec::new();
    if let Some(values) = object.get("revoked").and_then(Value::as_array) {
        for value in values {
            let key_id = value.as_str().ok_or_else(release_invalid)?;
            if !key_id_word(key_id) {
                return Err(release_invalid());
            }
            revoked.push(key_id.to_owned());
        }
    }
    Ok(TrustStore {
        format_version,
        rotation_seq,
        keys,
        revoked,
    })
}

pub fn parse_rotation(bytes: &[u8]) -> Result<Rotation, ErrorBody> {
    let value: Value = serde_json::from_slice(bytes).map_err(|_| release_invalid())?;
    let object = value.as_object().ok_or_else(release_invalid)?;
    if !only_fields(object, ROTATION_FIELDS) {
        return Err(release_invalid());
    }
    let format_version = u64_field(object, "format_version").ok_or_else(release_invalid)?;
    if format_version != ROTATION_FORMAT_VERSION {
        return Err(release_invalid());
    }
    let rotation_seq = u64_field(object, "rotation_seq")
        .filter(|value| *value > 0)
        .ok_or_else(release_invalid)?;
    let mut add_keys = Vec::new();
    if let Some(entries) = object.get("add_keys").and_then(Value::as_array) {
        for entry in entries {
            add_keys.push(parse_trust_key(entry)?);
        }
    }
    let mut revoke_keys = Vec::new();
    if let Some(values) = object.get("revoke_keys").and_then(Value::as_array) {
        for value in values {
            let key_id = value.as_str().ok_or_else(release_invalid)?;
            if !key_id_word(key_id) {
                return Err(release_invalid());
            }
            revoke_keys.push(key_id.to_owned());
        }
    }
    Ok(Rotation {
        format_version,
        rotation_seq,
        add_keys,
        revoke_keys,
    })
}

/// Apply a signed rotation to a pinned store. The rotation must be signed by a
/// currently trusted, unexpired, unrevoked key and carry a strictly newer
/// `rotation_seq`.
fn apply_rotation(
    store: &mut TrustStore,
    rotation_bytes: &[u8],
    signature_bytes: &[u8],
) -> Result<(), ErrorBody> {
    let rotation = parse_rotation(rotation_bytes)?;
    let signature =
        SshSig::from_pem(signature_bytes).map_err(|_| ErrorBody::release_unverified())?;
    let now = now_seconds();
    let mut signed_by_trusted_key = false;
    for key in &store.keys {
        if store.revoked.iter().any(|revoked| revoked == &key.key_id) {
            continue;
        }
        if key_not_yet_valid(key, now) || key_expired(key, now) {
            continue;
        }
        let Ok(public_key) = PublicKey::from_openssh(&key.public_key) else {
            continue;
        };
        if public_key
            .verify(RELEASE_NAMESPACE, rotation_bytes, &signature)
            .is_ok()
        {
            signed_by_trusted_key = true;
            break;
        }
    }
    if !signed_by_trusted_key {
        return Err(ErrorBody::release_unverified());
    }
    if rotation.rotation_seq <= store.rotation_seq {
        return Err(ErrorBody::release_replay());
    }
    for new_key in rotation.add_keys {
        match store.keys.iter().find(|key| key.key_id == new_key.key_id) {
            // An installer of a later release brought it.
            Some(known) if same_key(known, &new_key) => {}
            Some(_) => return Err(ErrorBody::release_unverified()),
            None => store.keys.push(new_key),
        }
    }
    for revoked in rotation.revoke_keys {
        if !store.revoked.contains(&revoked) {
            store.revoked.push(revoked);
        }
    }
    store.rotation_seq = rotation.rotation_seq;
    Ok(())
}

fn same_key(one: &TrustKey, other: &TrustKey) -> bool {
    let data = |key: &TrustKey| {
        let key = PublicKey::from_openssh(&key.public_key).ok()?;
        Some(key.key_data().clone())
    };
    data(one).is_some_and(|key| data(other) == Some(key))
}

/// Apply a rotation that the store does not have yet. The file stays on the
/// mirror for computers that still need it, so one that was applied before is
/// passed over: the store already says what it says.
///
/// A computer that was set up after the replacement knows only the new key and
/// cannot check who signed the file. It is passed over there too, as if the
/// mirror did not have it, when the store trusts every key that it would add.
pub fn apply_pending_rotation(
    store: &mut TrustStore,
    rotation_bytes: &[u8],
    signature_bytes: &[u8],
) -> Result<(), ErrorBody> {
    let rotation = parse_rotation(rotation_bytes)?;
    if rotation.rotation_seq <= store.rotation_seq {
        return Ok(());
    }
    let needless = !rotation.add_keys.is_empty()
        && rotation.add_keys.iter().all(|new_key| {
            !store.revoked.contains(&new_key.key_id)
                && store
                    .keys
                    .iter()
                    .any(|key| key.key_id == new_key.key_id && same_key(key, new_key))
        });
    match apply_rotation(store, rotation_bytes, signature_bytes) {
        Err(error) if needless && error.code == "release_unverified" => Ok(()),
        applied => applied,
    }
}

/// Read and verify one release. Missing input files are `not_found` (3); a bad
/// signature, size or hash is `release_unverified` (8); expired metadata is
/// `release_expired` (8); a wrong target, version, schema or protocol is
/// `release_incompatible` (2); an equal or lower `release_seq` without
/// `--allow-downgrade` is `release_replay` (6).
pub fn verify_release(options: &VerifyOptions) -> Result<VerificationReport, ErrorBody> {
    verify_with_archive(options, true)
}

/// Verify metadata already held in memory, applying an optional signed rotation
/// to the pinned store first. Used by the updater's pre-check and by
/// `self update --check` so a release signed by a newly rotated key is accepted
/// without staging or downloading the archive.
pub fn verify_metadata_bytes_with_rotation(
    manifest_bytes: &[u8],
    signature_bytes: &[u8],
    trust_store: &Path,
    install_root: Option<&Path>,
    allow_downgrade: bool,
    rotation: Option<(&[u8], &[u8])>,
) -> Result<VerificationReport, ErrorBody> {
    let manifest = parse_manifest(manifest_bytes)?;
    let signature =
        SshSig::from_pem(signature_bytes).map_err(|_| ErrorBody::release_unverified())?;
    let mut store = parse_trust_store(&read_bytes(trust_store)?)?;
    if let Some((rotation_bytes, rotation_signature)) = rotation {
        apply_pending_rotation(&mut store, rotation_bytes, rotation_signature)?;
    }
    let options = VerifyOptions {
        install_root: install_root.map(Path::to_path_buf),
        allow_downgrade,
        ..VerifyOptions::default()
    };
    let downgrade = verify_with_store(
        &manifest,
        manifest_bytes,
        &signature,
        &store,
        &options,
        false,
    )?;
    Ok(VerificationReport {
        version: manifest.version,
        release_seq: manifest.release_seq,
        target: manifest.target,
        channel: manifest.channel,
        key_id: manifest.key_id,
        downgrade,
    })
}

fn verify_with_archive(
    options: &VerifyOptions,
    check_archive: bool,
) -> Result<VerificationReport, ErrorBody> {
    let manifest_bytes = read_bytes(&options.manifest)?;
    let manifest = parse_manifest(&manifest_bytes)?;
    let signature_bytes = read_bytes(&options.signature)?;
    let signature =
        SshSig::from_pem(&signature_bytes).map_err(|_| ErrorBody::release_unverified())?;

    let mut store = match (&options.trust_store, &options.trust_key) {
        (Some(store_path), None) => parse_trust_store(&read_bytes(store_path)?)?,
        (None, Some(key_path)) => {
            let key_bytes = read_bytes(key_path)?;
            let key_text = String::from_utf8(key_bytes).map_err(|_| release_invalid())?;
            PublicKey::from_openssh(&key_text).map_err(|_| release_invalid())?;
            TrustStore {
                format_version: TRUST_FORMAT_VERSION,
                rotation_seq: 0,
                keys: vec![TrustKey {
                    key_id: manifest.key_id.clone(),
                    algorithm: "ssh-ed25519".to_owned(),
                    public_key: key_text.trim().to_owned(),
                    not_before: None,
                    not_after: None,
                }],
                revoked: Vec::new(),
            }
        }
        _ => return Err(release_invalid()),
    };

    match (&options.rotation, &options.rotation_signature) {
        (Some(rotation), Some(signature_path)) => {
            let rotation_bytes = read_bytes(rotation)?;
            let rotation_signature = read_bytes(signature_path)?;
            apply_pending_rotation(&mut store, &rotation_bytes, &rotation_signature)?;
        }
        (None, None) => {}
        _ => return Err(release_invalid()),
    }

    let downgrade = verify_with_store(
        &manifest,
        &manifest_bytes,
        &signature,
        &store,
        options,
        check_archive,
    )?;
    Ok(VerificationReport {
        version: manifest.version,
        release_seq: manifest.release_seq,
        target: manifest.target,
        channel: manifest.channel,
        key_id: manifest.key_id,
        downgrade,
    })
}

fn verify_with_store(
    manifest: &Manifest,
    manifest_bytes: &[u8],
    signature: &SshSig,
    store: &TrustStore,
    options: &VerifyOptions,
    check_archive: bool,
) -> Result<bool, ErrorBody> {
    let now = now_seconds();
    let key = store
        .keys
        .iter()
        .find(|key| key.key_id == manifest.key_id)
        .ok_or_else(ErrorBody::release_unverified)?;
    if store
        .revoked
        .iter()
        .any(|revoked| revoked == &manifest.key_id)
    {
        return Err(ErrorBody::release_unverified());
    }
    if key_not_yet_valid(key, now) {
        return Err(ErrorBody::release_unverified());
    }
    if key_expired(key, now) {
        return Err(ErrorBody::release_expired());
    }
    let public_key =
        PublicKey::from_openssh(&key.public_key).map_err(|_| ErrorBody::release_unverified())?;
    public_key
        .verify(RELEASE_NAMESPACE, manifest_bytes, signature)
        .map_err(|_| ErrorBody::release_unverified())?;

    let expires_at =
        parse_rfc3339(&manifest.expires_at).ok_or_else(ErrorBody::release_unverified)?;
    if expires_at <= now {
        return Err(ErrorBody::release_expired());
    }
    if manifest.channel != STABLE_CHANNEL {
        return Err(ErrorBody::release_incompatible());
    }
    if manifest.target != env!("POSTQUAY_TARGET") {
        return Err(ErrorBody::release_incompatible());
    }
    let expected_archive = format!("postquay-{}-{}.tar.gz", manifest.version, manifest.target);
    if manifest.archive != expected_archive {
        return Err(ErrorBody::release_incompatible());
    }
    if check_archive
        && options
            .archive
            .file_name()
            .and_then(|name| name.to_str())
            .is_none_or(|name| name != manifest.archive)
    {
        return Err(ErrorBody::release_incompatible());
    }
    if manifest.protocol_major != PROTOCOL_VERSION {
        return Err(ErrorBody::release_incompatible());
    }
    let local_schema = current_local_schema()?;
    if local_schema < manifest.local_schema_min || local_schema > manifest.local_schema_max {
        return Err(ErrorBody::release_incompatible());
    }

    if !check_archive {
        return downgrade_decision(manifest, options, false);
    }

    let metadata = fs::metadata(&options.archive).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            release_not_found()
        } else {
            ErrorBody::release_unverified()
        }
    })?;
    if metadata.len() != manifest.size_bytes {
        return Err(ErrorBody::release_unverified());
    }
    if sha256_file(&options.archive)? != manifest.sha256 {
        return Err(ErrorBody::release_unverified());
    }

    downgrade_decision(manifest, options, true)
}

/// `last_release_seq` replay protection. A check (`strict=false`) reports a
/// downgrade instead of refusing it; an install refuses an equal or lower
/// sequence unless `--allow-downgrade` was given.
fn downgrade_decision(
    manifest: &Manifest,
    options: &VerifyOptions,
    strict: bool,
) -> Result<bool, ErrorBody> {
    let install_root = options
        .install_root
        .clone()
        .or_else(crate::self_update::managed_install_root);
    let Some(root) = install_root else {
        return Ok(false);
    };
    let state_path = root.join(crate::self_update::UPDATE_STATE);
    if !state_path.exists() {
        return Ok(false);
    }
    let state_bytes = read_bytes(&state_path)?;
    let state: Value = serde_json::from_slice(&state_bytes).map_err(|_| release_invalid())?;
    let last_release_seq = state
        .get("last_release_seq")
        .and_then(Value::as_u64)
        .ok_or_else(release_invalid)?;
    if manifest.release_seq > last_release_seq {
        return Ok(false);
    }
    if strict && !options.allow_downgrade {
        return Err(ErrorBody::release_replay());
    }
    Ok(options.allow_downgrade && manifest.release_seq < last_release_seq)
}

fn current_local_schema() -> Result<i64, ErrorBody> {
    let state = crate::service::state_dir().map_err(|_| release_invalid())?;
    let path = state.join(crate::ipc::JOURNAL_FILE);
    if !path.exists() {
        return Ok(journal::SCHEMA_VERSION);
    }
    match journal::diagnose(&path) {
        Ok(diagnosis) => {
            if diagnosis.complete {
                Ok(diagnosis.version)
            } else {
                Err(release_invalid())
            }
        }
        Err(journal::JournalError::UnsupportedSchema { found, .. }) => Ok(found),
        Err(_) => Err(release_invalid()),
    }
}

fn parse_trust_key(value: &Value) -> Result<TrustKey, ErrorBody> {
    let object = value.as_object().ok_or_else(release_invalid)?;
    if !only_fields(object, TRUST_KEY_FIELDS) {
        return Err(release_invalid());
    }
    let key_id = string_field(object, "key_id")
        .filter(|value| key_id_word(value))
        .ok_or_else(release_invalid)?;
    let algorithm = string_field(object, "algorithm").ok_or_else(release_invalid)?;
    if algorithm != "ssh-ed25519" {
        return Err(release_invalid());
    }
    let public_key = string_field(object, "public_key").ok_or_else(release_invalid)?;
    PublicKey::from_openssh(public_key).map_err(|_| release_invalid())?;
    let not_before = optional_timestamp(object, "not_before")?;
    let not_after = optional_timestamp(object, "not_after")?;
    if let (Some(not_before), Some(not_after)) = (&not_before, &not_after) {
        let before = parse_rfc3339(not_before).ok_or_else(release_invalid)?;
        let after = parse_rfc3339(not_after).ok_or_else(release_invalid)?;
        if before >= after {
            return Err(release_invalid());
        }
    }
    Ok(TrustKey {
        key_id: key_id.to_owned(),
        algorithm: algorithm.to_owned(),
        public_key: public_key.to_owned(),
        not_before,
        not_after,
    })
}

fn optional_timestamp(object: &Map<String, Value>, key: &str) -> Result<Option<String>, ErrorBody> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => {
            let value = value.as_str().ok_or_else(release_invalid)?;
            if parse_rfc3339(value).is_none() {
                return Err(release_invalid());
            }
            Ok(Some(value.to_owned()))
        }
    }
}

fn ensure_unique_key_ids(keys: &[TrustKey]) -> Result<(), ErrorBody> {
    for (index, key) in keys.iter().enumerate() {
        if keys[index + 1..]
            .iter()
            .any(|other| other.key_id == key.key_id)
        {
            return Err(release_invalid());
        }
    }
    Ok(())
}

fn key_not_yet_valid(key: &TrustKey, now: i64) -> bool {
    key.not_before
        .as_deref()
        .and_then(parse_rfc3339)
        .is_some_and(|not_before| not_before > now)
}

fn key_expired(key: &TrustKey, now: i64) -> bool {
    key.not_after
        .as_deref()
        .and_then(parse_rfc3339)
        .is_some_and(|not_after| not_after <= now)
}

pub(crate) fn read_bytes(path: &Path) -> Result<Vec<u8>, ErrorBody> {
    fs::read(path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            release_not_found()
        } else {
            ErrorBody::release_unverified()
        }
    })
}

pub(crate) fn sha256_file(path: &Path) -> Result<String, ErrorBody> {
    let mut file = fs::File::open(path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            release_not_found()
        } else {
            ErrorBody::release_unverified()
        }
    })?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|_| ErrorBody::release_unverified())?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

pub(crate) fn version_character(character: char) -> bool {
    character.is_ascii_alphanumeric() || matches!(character, '.' | '+' | '-')
}

pub(crate) fn target_character(character: char) -> bool {
    character.is_ascii_alphanumeric() || matches!(character, '-' | '_')
}

pub(crate) fn version_word(value: &str) -> bool {
    !value.is_empty() && value.len() <= 64 && value.chars().all(version_character)
}

pub(crate) fn target_word(value: &str) -> bool {
    (10..=40).contains(&value.len()) && value.contains('-') && value.chars().all(target_character)
}

pub(crate) fn sha256_word(value: &str) -> bool {
    value.len() == 64
        && value
            .chars()
            .all(|character| character.is_ascii_digit() || ('a'..='f').contains(&character))
}

pub(crate) fn parse_rfc3339(value: &str) -> Option<i64> {
    let bytes = value.as_bytes();
    if bytes.len() != 20
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || bytes[13] != b':'
        || bytes[16] != b':'
        || bytes[19] != b'Z'
    {
        return None;
    }
    for &idx in &[0, 1, 2, 3, 5, 6, 8, 9, 11, 12, 14, 15, 17, 18] {
        if !bytes[idx].is_ascii_digit() {
            return None;
        }
    }
    let year: i64 = value.get(0..4)?.parse().ok()?;
    let month: i64 = value.get(5..7)?.parse().ok()?;
    let day: i64 = value.get(8..10)?.parse().ok()?;
    let hour: i64 = value.get(11..13)?.parse().ok()?;
    let minute: i64 = value.get(14..16)?.parse().ok()?;
    let second: i64 = value.get(17..19)?.parse().ok()?;
    if !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
        return None;
    }
    if !(0..=23).contains(&hour) || !(0..=59).contains(&minute) || !(0..=59).contains(&second) {
        return None;
    }
    Some(days_from_civil(year, month, day) * 86_400 + hour * 3_600 + minute * 60 + second)
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        2 => 28,
        _ => 0,
    }
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let day_of_year = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn now_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

fn u64_field(object: &Map<String, Value>, key: &str) -> Option<u64> {
    object.get(key)?.as_u64()
}

fn i64_field(object: &Map<String, Value>, key: &str) -> Option<i64> {
    object.get(key)?.as_i64()
}

fn string_field<'a>(object: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    object.get(key)?.as_str()
}

fn bounded_string(
    object: &Map<String, Value>,
    key: &str,
    max: usize,
    allowed: impl Fn(char) -> bool,
) -> Option<String> {
    let value = string_field(object, key)?;
    if value.is_empty() || value.len() > max || !value.chars().all(allowed) {
        return None;
    }
    Some(value.to_owned())
}

fn archive_name(value: &str) -> bool {
    value.len() <= MAX_ARCHIVE_NAME
        && value.starts_with("postquay-")
        && value.ends_with(".tar.gz")
        && !value.contains(['/', '\\'])
        && !value.contains("..")
}

fn only_fields(object: &Map<String, Value>, allowed: &[&str]) -> bool {
    object.keys().all(|key| allowed.contains(&key.as_str()))
}

fn key_id_word(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_KEY_ID
        && value.chars().all(|character| {
            character.is_ascii_alphanumeric()
                || matches!(character, '.' | '_' | '-' | ':' | '+' | '/' | '=')
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The updater refuses a release that says it cannot read this schema.
    #[test]
    fn the_release_script_names_the_current_schema() {
        let script = include_str!("../scripts/release.py");
        let line = format!(
            "\nDEFAULT_LOCAL_SCHEMA_MAX = {}\n",
            crate::journal::SCHEMA_VERSION
        );
        assert!(script.contains(&line), "scripts/release.py is out of date");
    }

    #[test]
    fn canonical_manifest_is_sorted_and_stable() {
        let manifest = Manifest {
            format_version: 1,
            release_seq: 7,
            channel: "stable".into(),
            version: "0.1.0".into(),
            target: "x86_64-unknown-linux-gnu".into(),
            archive: "postquay-0.1.0-x86_64-unknown-linux-gnu.tar.gz".into(),
            size_bytes: 123,
            sha256: "a".repeat(64),
            created_at: "2026-01-01T00:00:00Z".into(),
            expires_at: "2026-04-01T00:00:00Z".into(),
            key_id: "test-key".into(),
            local_schema_min: 1,
            local_schema_max: 19,
            protocol_major: 1,
            notes: "synthetic".into(),
        };
        let bytes = canonical_manifest(&manifest);
        let text = String::from_utf8(bytes.clone()).expect("UTF-8");
        assert!(text.starts_with(r#"{"archive":"#));
        assert!(!text.contains(' '));
        assert_eq!(parse_manifest(&bytes).expect("manifest"), manifest);
        assert_eq!(canonical_manifest(&manifest), bytes);
    }

    #[test]
    fn manifest_parser_refuses_malformed_fields() {
        let valid = br#"{"format_version":1,"release_seq":1,"channel":"stable","version":"0.1.0","target":"x86_64-unknown-linux-gnu","archive":"postquay-0.1.0-x86_64-unknown-linux-gnu.tar.gz","size_bytes":1,"sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","created_at":"2026-01-01T00:00:00Z","expires_at":"2026-04-01T00:00:00Z","key_id":"test","local_schema_min":1,"local_schema_max":19,"protocol_major":1,"notes":""}"#;
        assert!(parse_manifest(valid).is_ok());
        for tampered in [
            br#"{"format_version":2}"#.as_slice(),
            br#"{"format_version":1,"release_seq":0}"#.as_slice(),
            br#"{"format_version":1,"release_seq":1,"channel":"stable","version":"0.1.0","target":"x86_64-unknown-linux-gnu","archive":"../evil.tar.gz","size_bytes":1,"sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","created_at":"2026-01-01T00:00:00Z","expires_at":"2026-04-01T00:00:00Z","key_id":"test","local_schema_min":1,"local_schema_max":19,"protocol_major":1,"notes":""}"#.as_slice(),
        ] {
            assert!(parse_manifest(tampered).is_err());
        }
        let mut extra = valid.to_vec();
        extra.pop();
        extra.extend_from_slice(br#","extra":1}"#);
        assert!(
            parse_manifest(&extra).is_err(),
            "unknown fields are refused"
        );
    }

    #[test]
    fn rfc3339_parser_matches_known_epochs() {
        assert_eq!(parse_rfc3339("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339("2026-01-01T00:00:00Z"), Some(1_767_225_600));
        assert_eq!(parse_rfc3339("2024-02-29T23:59:59Z"), Some(1_709_251_199));
        for invalid in [
            "not-a-date",
            "2026-01-01T00:00:00",
            "2026-01-01T00:00:00Zjunk",
            "2026-01-01T00:00:00+01:00",
            "2026-13-01T00:00:00Z",
            "2026-02-30T00:00:00Z",
            "2025-02-29T00:00:00Z",
            "2026-01-01T24:00:00Z",
        ] {
            assert_eq!(parse_rfc3339(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn metadata_only_verification_refuses_bad_bytes_without_an_archive() {
        // The check path has no archive argument at all: malformed metadata is
        // refused before a trust store or archive could be read.
        let error = verify_metadata_bytes_with_rotation(
            b"{}",
            b"not-an-ssh-signature",
            Path::new("/nonexistent/postquay-trust.json"),
            None,
            false,
            None,
        )
        .expect_err("malformed metadata must be refused");
        assert_eq!(error.code, "release_unverified");
        assert!(!error.retryable);
    }

    #[test]
    fn cycle42_parse_rfc3339_rejects_signed_and_invalid_dates() {
        for invalid in [
            "2026-01-01T-9:-9:-9Z",
            "2026-+1-+1T+0:+0:+0Z",
            "2026-01-01T-1:00:00Z",
            "+026-01-01T00:00:00Z",
            "2026-01-01T00:00:00+09:00",
            "2026-02-31T00:00:00Z",
        ] {
            assert_eq!(parse_rfc3339(invalid), None, "{invalid}");
        }
        assert_eq!(parse_rfc3339("2026-01-01T00:00:00Z"), Some(1_767_225_600));
    }
}
