//! Portable attachment names, manifests and digests (F-028).
//!
//! Names are compared after NFC normalization and Unicode lowercase folding.
//! NFC comes from `unicode-normalization` 0.1 (Unicode 16.0.0); the lowercase
//! fold is the Rust standard library's Unicode case mapping, which is fixed by
//! the toolchain that built the binary. Both hosts of a message must run the
//! same Postquay build, which pins both. A collision is refused, never renamed,
//! so two hosts cannot disagree about which file a manifest entry means.

use crate::domain::ErrorBody;
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use unicode_normalization::UnicodeNormalization;

pub const MAX_NAME_BYTES: usize = 255;
pub const MAX_PATH_BYTES: usize = 4096;
pub const MAX_ATTACHMENTS: usize = crate::contract::ATTACHMENTS_MAX;

/// The private client cache and quarantine roots under the state directory.
pub const CACHE_DIR: &str = "cache";
pub const ATTACHMENTS_DIR: &str = "attachments";
pub const QUARANTINE_DIR: &str = "quarantine";
pub const CACHE_TMP_DIR: &str = "tmp";

/// The four documented verification states (F-030). A state is never inferred
/// from a message body, an acknowledgement or a cached path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VerificationState {
    Remote,
    Hydrating,
    Verified,
    Corrupt,
}

impl VerificationState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Remote => "remote",
            Self::Hydrating => "hydrating",
            Self::Verified => "verified",
            Self::Corrupt => "corrupt",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "remote" => Some(Self::Remote),
            "hydrating" => Some(Self::Hydrating),
            "verified" => Some(Self::Verified),
            "corrupt" => Some(Self::Corrupt),
            _ => None,
        }
    }
}

/// The documented corrupt reasons. Any other recorded string is still shown as
/// the row's error, but only these three describe a local or digest failure.
pub const MISSING_LOCAL_FILE: &str = "missing_local_file";
pub const DIGEST_MISMATCH: &str = "digest_mismatch";
pub const SIZE_MISMATCH: &str = "size_mismatch";

/// One explicit evidence reference on a resolution (S5-R5). The file ID is the
/// 1-based attachment index of the referenced message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvidenceRef {
    pub message_id: String,
    pub file_id: i64,
}

impl EvidenceRef {
    pub fn new(message_id: String, file_id: i64) -> Self {
        Self {
            message_id,
            file_id,
        }
    }
}

/// One attachment row read for a verification decision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachmentRow {
    pub origin: String,
    pub name: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub spool_id: Option<String>,
    pub cache_path: Option<String>,
    pub state: String,
    pub error: Option<String>,
    /// The informational download progress of a hydrating remote row.
    pub download_offset: u64,
}

impl AttachmentRow {
    pub fn download_offset(&self) -> u64 {
        self.download_offset
    }
}

/// Load one attachment row scoped to its channel and message.
pub fn load_attachment(
    connection: &Connection,
    channel_id: &str,
    message_id: &str,
    file_id: i64,
) -> Result<Option<AttachmentRow>, ErrorBody> {
    connection
        .query_row(
            "SELECT origin, name, size_bytes, sha256, spool_id, cache_path,
                    verification_state, error, download_offset
             FROM message_attachments
             WHERE channel_id = ?1 AND message_id = ?2 AND attachment_index = ?3",
            params![channel_id, message_id, file_id],
            |row| {
                Ok(AttachmentRow {
                    origin: row.get(0)?,
                    name: row.get(1)?,
                    size_bytes: row.get::<_, i64>(2)? as u64,
                    sha256: row.get(3)?,
                    spool_id: row.get(4)?,
                    cache_path: row.get(5)?,
                    state: row.get(6)?,
                    error: row.get(7)?,
                    download_offset: row.get::<_, i64>(8)? as u64,
                })
            },
        )
        .optional()
        .map_err(|_| journal_error())
}

/// The thread of one committed message, scoped to the channel. `None` is an
/// unknown or foreign message and never reveals another channel.
pub fn message_thread(
    connection: &Connection,
    channel_id: &str,
    message_id: &str,
) -> Result<Option<String>, ErrorBody> {
    connection
        .query_row(
            "SELECT thread_id FROM messages WHERE channel_id = ?1 AND message_id = ?2",
            params![channel_id, message_id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|_| journal_error())
}

/// Move a remote attachment to `hydrating` in one short transaction. A verified
/// row is never reset by a concurrent read.
pub fn mark_hydrating(
    connection: &Connection,
    channel_id: &str,
    message_id: &str,
    file_id: i64,
) -> Result<bool, ErrorBody> {
    let changed = connection
        .execute(
            "UPDATE message_attachments
             SET verification_state = 'hydrating', error = NULL, verified_at = NULL,
                 download_offset = 0
             WHERE channel_id = ?1 AND message_id = ?2 AND attachment_index = ?3
               AND origin = 'remote' AND verification_state IN ('remote','corrupt')",
            params![channel_id, message_id, file_id],
        )
        .map_err(|_| journal_error())?;
    Ok(changed > 0)
}

/// Record a verified local or downloaded attachment with its cache reference.
pub fn mark_verified(
    connection: &Connection,
    channel_id: &str,
    message_id: &str,
    file_id: i64,
    cache_path: Option<&str>,
) -> Result<(), ErrorBody> {
    connection
        .execute(
            "UPDATE message_attachments
             SET verification_state = 'verified', error = NULL,
                 verified_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
                 cache_path = COALESCE(?4, cache_path)
             WHERE channel_id = ?1 AND message_id = ?2 AND attachment_index = ?3",
            params![channel_id, message_id, file_id, cache_path],
        )
        .map_err(|_| journal_error())?;
    Ok(())
}

/// Record a corrupt attachment and its recorded error. A corrupt row is never
/// exposed as a valid reference.
pub fn mark_corrupt(
    connection: &Connection,
    channel_id: &str,
    message_id: &str,
    file_id: i64,
    error: &str,
    cache_path: Option<&str>,
) -> Result<(), ErrorBody> {
    connection
        .execute(
            "UPDATE message_attachments
             SET verification_state = 'corrupt', error = ?4, verified_at = NULL,
                 cache_path = COALESCE(?5, cache_path)
             WHERE channel_id = ?1 AND message_id = ?2 AND attachment_index = ?3",
            params![channel_id, message_id, file_id, error, cache_path],
        )
        .map_err(|_| journal_error())?;
    Ok(())
}

/// Restart reconciliation: an interrupted hydration never claims `verified`.
/// Every `hydrating` row returns to `remote` so a later read can retry it.
pub fn reconcile_hydrations(connection: &Connection) -> Result<usize, ErrorBody> {
    connection
        .execute(
            "UPDATE message_attachments
             SET verification_state = 'remote', error = NULL, verified_at = NULL,
                 download_offset = 0
             WHERE origin = 'remote' AND verification_state = 'hydrating'",
            [],
        )
        .map_err(|_| journal_error())
}

/// Return one interrupted hydration to `remote` when a local detach discarded
/// its in-flight result (F-039). Only a `hydrating` row is touched; a settled
/// or already-removed row stays as it is.
pub fn reset_hydration(
    connection: &Connection,
    channel_id: &str,
    message_id: &str,
    file_id: i64,
) -> Result<(), ErrorBody> {
    connection
        .execute(
            "UPDATE message_attachments
             SET verification_state = 'remote', error = NULL, verified_at = NULL,
                 download_offset = 0
             WHERE channel_id = ?1 AND message_id = ?2 AND attachment_index = ?3
               AND origin = 'remote' AND verification_state = 'hydrating'",
            params![channel_id, message_id, file_id],
        )
        .map_err(|_| journal_error())?;
    Ok(())
}

/// Append the explicit evidence list to the shared request digest. An empty
/// list keeps the F-027 digest byte for byte, so an S04 resolution replays.
pub fn evidence_digest(base: &str, evidence: &[EvidenceRef]) -> String {
    if evidence.is_empty() {
        return base.to_owned();
    }
    let mut hasher = Sha256::new();
    hasher.update(base.as_bytes());
    for item in evidence {
        hasher.update([0]);
        hasher.update(item.message_id.as_bytes());
        hasher.update([0]);
        hasher.update(item.file_id.to_string().as_bytes());
    }
    format!("{:x}", hasher.finalize())
}

/// The ordered evidence JSON recorded on a local resolution event and on a
/// remote outbox payload.
pub fn evidence_json(evidence: &[EvidenceRef]) -> Value {
    Value::Array(
        evidence
            .iter()
            .map(|item| {
                json!({
                    "message_id": item.message_id,
                    "file_id": item.file_id,
                })
            })
            .collect(),
    )
}

/// Parse an explicit evidence array. Unknown fields, non-integer file IDs and
/// duplicate references are refused.
pub fn parse_evidence(value: &Value) -> Result<Vec<EvidenceRef>, ErrorBody> {
    let array = value.as_array().ok_or_else(invalid_payload)?;
    if array.len() > MAX_ATTACHMENTS {
        return Err(invalid_payload());
    }
    let mut seen = HashSet::new();
    let mut evidence = Vec::with_capacity(array.len());
    for item in array {
        let object = item.as_object().ok_or_else(invalid_payload)?;
        if object.len() != 2
            || !object.contains_key("message_id")
            || !object.contains_key("file_id")
        {
            return Err(invalid_payload());
        }
        let message_id = object
            .get("message_id")
            .and_then(Value::as_str)
            .ok_or_else(invalid_payload)?;
        if uuid::Uuid::parse_str(message_id).is_err() {
            return Err(invalid_payload());
        }
        let file_id = object
            .get("file_id")
            .and_then(Value::as_i64)
            .ok_or_else(invalid_payload)?;
        if !(1..=MAX_ATTACHMENTS as i64).contains(&file_id) {
            return Err(invalid_payload());
        }
        if !seen.insert((message_id.to_owned(), file_id)) {
            return Err(invalid_payload());
        }
        evidence.push(EvidenceRef::new(message_id.to_owned(), file_id));
    }
    Ok(evidence)
}

/// `<state>/cache/attachments/<channel>/<message>/<file_id>`.
pub fn cache_file(state_dir: &Path, channel_id: &str, message_id: &str, file_id: i64) -> PathBuf {
    state_dir
        .join(CACHE_DIR)
        .join(ATTACHMENTS_DIR)
        .join(channel_id)
        .join(message_id)
        .join(file_id.to_string())
}

/// `<state>/cache/quarantine/<channel>/<message>/<file_id>.<nonce>`.
pub fn quarantine_file(
    state_dir: &Path,
    channel_id: &str,
    message_id: &str,
    file_id: i64,
    nonce: &str,
) -> PathBuf {
    state_dir
        .join(CACHE_DIR)
        .join(QUARANTINE_DIR)
        .join(channel_id)
        .join(message_id)
        .join(format!("{file_id}.{nonce}"))
}

/// `<state>/cache/tmp/<channel>/<nonce>`.
///
/// The channel segment keeps one channel's in-flight hydration out of another
/// channel's cache removal (F-039): a detach can clear its own temp files
/// without deleting a different channel's partial download.
pub fn cache_temp_file(state_dir: &Path, channel_id: &str, nonce: &str) -> PathBuf {
    state_dir
        .join(CACHE_DIR)
        .join(CACHE_TMP_DIR)
        .join(channel_id)
        .join(nonce)
}

/// Create one channel's owner-only cache temp directory (F-039).
pub fn prepare_cache_channel(state_dir: &Path, channel_id: &str) -> io::Result<()> {
    let directory = state_dir
        .join(CACHE_DIR)
        .join(CACHE_TMP_DIR)
        .join(channel_id);
    std::fs::create_dir_all(&directory)?;
    private_dir(&directory)
}

/// Create the cache roots owner-only (0700). Every cache file is created 0600
/// by the file pool; no server path or portable name is used as a disk name.
pub fn prepare_cache(state_dir: &Path) -> io::Result<()> {
    let cache = state_dir.join(CACHE_DIR);
    for directory in [
        cache.clone(),
        cache.join(ATTACHMENTS_DIR),
        cache.join(QUARANTINE_DIR),
        cache.join(CACHE_TMP_DIR),
    ] {
        std::fs::create_dir_all(&directory)?;
        private_dir(&directory)?;
    }
    Ok(())
}

#[cfg(unix)]
fn private_dir(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    let mode = std::fs::metadata(path)?.permissions().mode();
    if mode & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the attachment cache directory is not owner-only",
        ));
    }
    Ok(())
}

#[cfg(not(unix))]
fn private_dir(path: &Path) -> io::Result<()> {
    // The owner-only state directory's inheritable ACL protects the cache.
    let _ = path;
    Ok(())
}

/// The cache temp files are not durable records; a restart removes every temp
/// file because no in-flight hydration survives it. F-039 nests them under a
/// channel directory, so the walk reads one level down.
pub fn cache_temp_files(state_dir: &Path) -> io::Result<Vec<PathBuf>> {
    let directory = state_dir.join(CACHE_DIR).join(CACHE_TMP_DIR);
    let entries = match std::fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut files = Vec::new();
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        if path.is_dir() {
            match std::fs::read_dir(&path) {
                Ok(children) => files.extend(
                    children
                        .filter_map(Result::ok)
                        .map(|child| child.path())
                        .filter(|child| child.is_file()),
                ),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        } else {
            files.push(path);
        }
    }
    Ok(files)
}

/// Files found under the channel's cache roots and whether every directory was
/// read successfully. The caller can remove the files already found if a walk
/// is incomplete.
pub fn channel_cache_files(state_dir: &Path, channel_id: &str) -> (Vec<PathBuf>, bool) {
    let mut files = Vec::new();
    let mut complete = true;
    for root in [ATTACHMENTS_DIR, QUARANTINE_DIR, CACHE_TMP_DIR] {
        complete &= collect_files(
            &state_dir.join(CACHE_DIR).join(root).join(channel_id),
            &mut files,
        );
    }
    (files, complete)
}

/// The startup cache sweep (F-045). A cache or quarantine file whose row is
/// missing, evicted or no longer names it is unreferenced; the caller hands the
/// returned paths to the file pool. A restart mid-trim therefore leaves no
/// orphan. The walk reads directory entries, never file content.
pub fn orphan_cache_files(
    connection: &Connection,
    state_dir: &Path,
) -> Result<Vec<PathBuf>, ErrorBody> {
    let mut referenced = HashSet::new();
    {
        let mut statement = connection
            .prepare(
                "SELECT ma.cache_path
                 FROM message_attachments ma
                 JOIN messages m ON m.channel_id = ma.channel_id
                               AND m.message_id = ma.message_id
                 WHERE ma.cache_path IS NOT NULL AND m.evicted_at IS NULL",
            )
            .map_err(|_| journal_error())?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|_| journal_error())?;
        for row in rows {
            referenced.insert(row.map_err(|_| journal_error())?);
        }
    }
    let mut files = Vec::new();
    for root in [ATTACHMENTS_DIR, QUARANTINE_DIR] {
        let _ = collect_files(&state_dir.join(CACHE_DIR).join(root), &mut files);
    }
    Ok(files
        .into_iter()
        .filter(|path| !referenced.contains(&path.to_string_lossy().to_string()))
        .collect())
}

fn collect_files(directory: &Path, files: &mut Vec<PathBuf>) -> bool {
    match std::fs::symlink_metadata(directory) {
        Ok(metadata) if metadata.is_dir() => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return true,
        _ => return false,
    }
    let Ok(entries) = std::fs::read_dir(directory) else {
        return false;
    };
    let mut complete = true;
    for entry in entries {
        let Ok(entry) = entry else {
            complete = false;
            continue;
        };
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => complete &= collect_files(&entry.path(), files),
            Ok(_) => files.push(entry.path()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => complete = false,
        }
    }
    complete
}

/// Cache files and orphaned spool rows that remain after the caller clears
/// channel references. The caller handles physical deletion after committing.
pub struct ChannelCacheRows {
    pub cache_files: Vec<PathBuf>,
    pub spool_ids: Vec<String>,
}

/// Delete one remote channel's local cache rows and reset its sync cursor. The
/// channel row, memberships, agents, bindings and server identity stay; F-042
/// reuses the same row-level clear once a purged channel's quarantine settles.
pub fn clear_channel_cache_rows(
    transaction: &Transaction<'_>,
    channel_id: &str,
) -> Result<ChannelCacheRows, ErrorBody> {
    let mut cache_files = Vec::new();
    {
        let mut statement = transaction
            .prepare(
                "SELECT cache_path FROM message_attachments
                 WHERE channel_id = ?1 AND cache_path IS NOT NULL",
            )
            .map_err(|_| journal_error())?;
        let rows = statement
            .query_map(params![channel_id], |row| row.get::<_, String>(0))
            .map_err(|_| journal_error())?;
        for row in rows {
            cache_files.push(PathBuf::from(row.map_err(|_| journal_error())?));
        }
    }
    let spool_ids: Vec<String> = {
        let mut statement = transaction
            .prepare("SELECT spool_id FROM spool_files WHERE channel_id = ?1 ORDER BY spool_id")
            .map_err(|_| journal_error())?;
        let rows = statement
            .query_map(params![channel_id], |row| row.get::<_, String>(0))
            .map_err(|_| journal_error())?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|_| journal_error())?
    };
    let visible_from_seq =
        crate::sync::first_visible(transaction, channel_id).map_err(|_| journal_error())?;

    // Row deletion runs in the caller's short transaction. Claims and effect
    // intents are local cache too, so no row keeps pointing at a deleted
    // message after a detach.
    for statement in [
        "DELETE FROM claim_effect_intents WHERE channel_id = ?1",
        "DELETE FROM claim_leases WHERE channel_id = ?1",
        "DELETE FROM upload_progress WHERE channel_id = ?1",
        "DELETE FROM outbox WHERE channel_id = ?1",
        "DELETE FROM held_drafts WHERE channel_id = ?1",
        "DELETE FROM message_attachments WHERE channel_id = ?1",
        "DELETE FROM messages WHERE channel_id = ?1",
        "DELETE FROM events WHERE channel_id = ?1",
        "UPDATE spool_files SET state = 'orphaned' WHERE channel_id = ?1",
    ] {
        transaction
            .execute(statement, params![channel_id])
            .map_err(|_| journal_error())?;
    }
    transaction
        .execute(
            "UPDATE sync_cursors
             SET last_seq = MAX(?2 - 1, 0), snapshot_head = NULL,
                 snapshot_generation = NULL, state = 'snapshot', drain_pending = 0,
                 last_error = NULL,
                 updated_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
             WHERE channel_id = ?1",
            params![channel_id, visible_from_seq],
        )
        .map_err(|_| journal_error())?;
    Ok(ChannelCacheRows {
        cache_files,
        spool_ids,
    })
}

fn invalid_payload() -> ErrorBody {
    ErrorBody::new(
        "invalid_payload",
        false,
        "The evidence list is invalid or contains unsupported fields.",
    )
}

fn journal_error() -> ErrorBody {
    ErrorBody::new("journal_error", false, "The journal operation failed.")
}

/// The Windows device names are reserved with or without an extension.
const RESERVED_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// One ordered manifest entry. The disk name is the opaque `spool_id`; the
/// portable `name` is only ever the source basename.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManifestEntry {
    pub spool_id: String,
    pub index: u32,
    pub name: String,
    pub size_bytes: u64,
    pub sha256: String,
}

impl ManifestEntry {
    pub fn new(
        spool_id: String,
        index: u32,
        name: String,
        size_bytes: u64,
        sha256: String,
    ) -> Self {
        Self {
            spool_id,
            index,
            name,
            size_bytes,
            sha256,
        }
    }
}

/// The last path segment under either separator. The caller has already
/// validated the relative path.
pub fn basename(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// Reject a workspace-relative path that is absolute, escapes the root or
/// carries a control character. This is lexical only; the file thread resolves
/// the canonical path and refuses a symlink escape.
pub fn validate_relative_path(path: &str) -> Result<(), ErrorBody> {
    if path.is_empty() || path.len() > MAX_PATH_BYTES || path.chars().any(char::is_control) {
        return Err(invalid_name());
    }
    let bytes = path.as_bytes();
    if bytes[0] == b'/' || bytes[0] == b'\\' {
        return Err(invalid_name());
    }
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(invalid_name());
    }
    for part in path.split(['/', '\\']) {
        if part.is_empty() || part == ".." {
            return Err(invalid_name());
        }
    }
    Ok(())
}

/// Validate one portable name and return it unchanged. The manifest name is
/// the source basename, never a path.
pub fn portable_name(path: &str) -> Result<String, ErrorBody> {
    let name = basename(path);
    if name.is_empty() || name == "." || name == ".." {
        return Err(invalid_name());
    }
    if name.len() > MAX_NAME_BYTES {
        return Err(invalid_name());
    }
    if name.contains('/') || name.contains('\\') {
        return Err(invalid_name());
    }
    if name.chars().any(char::is_control) {
        return Err(invalid_name());
    }
    if name.ends_with('.') || name.ends_with(' ') {
        return Err(invalid_name());
    }
    let stem = name.split('.').next().unwrap_or(name);
    if RESERVED_NAMES
        .iter()
        .any(|reserved| stem.eq_ignore_ascii_case(reserved))
    {
        return Err(invalid_name());
    }
    Ok(name.to_owned())
}

/// NFC plus Unicode lowercase folding. Two names that fold to the same string
/// collide on a case-insensitive filesystem and are refused.
pub fn folded(name: &str) -> String {
    name.nfc().collect::<String>().to_lowercase()
}

/// Refuse duplicate portable names within one message after NFC and case
/// folding (`Report.txt` and `report.TXT` collide).
pub fn refuse_duplicate_names(names: &[String]) -> Result<(), ErrorBody> {
    let mut seen = HashSet::new();
    for name in names {
        if !seen.insert(folded(name)) {
            return Err(invalid_name());
        }
    }
    Ok(())
}

/// Validate every basename in one ordered attachment path list.
pub fn validate_names(paths: &[String]) -> Result<Vec<String>, ErrorBody> {
    if paths.len() > MAX_ATTACHMENTS {
        return Err(ErrorBody::new(
            "invalid_payload",
            false,
            "At most 16 attachments are allowed in one message.",
        ));
    }
    let mut names = Vec::with_capacity(paths.len());
    for path in paths {
        validate_relative_path(path)?;
        names.push(portable_name(path)?);
    }
    refuse_duplicate_names(&names)?;
    Ok(names)
}

/// The ordered `staged_files` JSON stored on the outbox row.
pub fn staged_files(entries: &[ManifestEntry]) -> String {
    let value = Value::Array(
        entries
            .iter()
            .map(|entry| {
                json!({
                    "spool_id": entry.spool_id,
                    "index": entry.index,
                    "name": entry.name,
                    "size_bytes": entry.size_bytes,
                    "sha256": entry.sha256,
                })
            })
            .collect(),
    );
    value.to_string()
}

/// The manifest digest: SHA-256 over index, NFC name, decimal size and hex
/// SHA-256 for every entry in order, NUL separated.
pub fn manifest_digest(entries: &[ManifestEntry]) -> String {
    let mut hasher = Sha256::new();
    let mut first = true;
    for entry in entries {
        let name = entry.name.nfc().collect::<String>();
        for field in [
            entry.index.to_string(),
            name,
            entry.size_bytes.to_string(),
            entry.sha256.clone(),
        ] {
            if !first {
                hasher.update([0]);
            }
            hasher.update(field.as_bytes());
            first = false;
        }
    }
    format!("{:x}", hasher.finalize())
}

/// Append the manifest digest to the existing message digest only when the
/// manifest is non-empty, so an S04 queued row without attachments keeps its
/// exact digest and still replays.
pub fn outbox_digest(base: &str, entries: &[ManifestEntry]) -> String {
    if entries.is_empty() {
        return base.to_owned();
    }
    let mut hasher = Sha256::new();
    hasher.update(base.as_bytes());
    hasher.update([0]);
    hasher.update(manifest_digest(entries).as_bytes());
    format!("{:x}", hasher.finalize())
}

pub fn invalid_name() -> ErrorBody {
    ErrorBody::new(
        "invalid_attachment_name",
        false,
        "An attachment path or portable name is invalid.",
    )
}

pub fn attachment_changed() -> ErrorBody {
    ErrorBody::new(
        "attachment_changed",
        false,
        "An attachment changed while it was being snapshotted; send it again.",
    )
}

pub fn attachment_too_large() -> ErrorBody {
    ErrorBody::new(
        "attachment_too_large",
        false,
        "An attachment exceeds the 256 MiB per-file limit.",
    )
}

pub fn quota_exceeded() -> ErrorBody {
    ErrorBody::new(
        "attachment_quota_exceeded",
        false,
        "The message or spool quota would be exceeded.",
    )
}

pub fn local_write_failed() -> ErrorBody {
    ErrorBody::new(
        "local_record_failed",
        false,
        "The attachment copy or local record could not be committed.",
    )
}

pub fn evidence_unverified() -> ErrorBody {
    ErrorBody::new(
        "evidence_unverified",
        false,
        "Every referenced attachment must be verified in this client's journal before a resolution can cite it.",
    )
}

pub fn attachment_not_verified() -> ErrorBody {
    ErrorBody::new(
        "attachment_not_verified",
        false,
        "The attachment is corrupt or not hydrated; retry `agent attachment MESSAGE_ID FILE_ID`.",
    )
}

pub fn attachment_not_found() -> ErrorBody {
    ErrorBody::new(
        "attachment_not_found",
        false,
        "The message or attachment is unknown in this channel.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_documented_portable_names() {
        for name in [
            "Report.txt",
            "notes.txt",
            "a",
            "evidence-2026.tar.gz",
            "résumé.pdf",
            "a b c.txt",
            "UPPER.TXT",
        ] {
            assert_eq!(portable_name(name).unwrap(), name, "{name}");
        }
        assert_eq!(portable_name("docs/Report.txt").unwrap(), "Report.txt");
        assert_eq!(portable_name("docs\\Report.txt").unwrap(), "Report.txt");
        assert_eq!(portable_name("a/b").unwrap(), "b");
        assert_eq!(portable_name("/absolute").unwrap(), "absolute");
    }

    #[test]
    fn refuses_unsafe_or_ambiguous_names() {
        for name in [
            "",
            ".",
            "..",
            "control\u{7}.txt",
            "trailing.",
            "trailing ",
            "CON",
            "con",
            "Con.txt",
            "NUL.log",
            "COM1",
            "com9.tar.gz",
            "LPT9",
            "PRN.old",
            "AUX",
        ] {
            assert_eq!(
                portable_name(name).unwrap_err().code,
                "invalid_attachment_name",
                "{name:?}"
            );
        }
        let long = format!("{}.txt", "x".repeat(MAX_NAME_BYTES));
        assert_eq!(
            portable_name(&long).unwrap_err().code,
            "invalid_attachment_name"
        );
        let boundary = format!("{}.txt", "x".repeat(MAX_NAME_BYTES - 4));
        assert_eq!(boundary.len(), MAX_NAME_BYTES);
        assert!(portable_name(&boundary).is_ok());
    }

    #[test]
    fn refuses_absolute_and_escaping_paths() {
        for path in [
            "",
            "/etc/passwd",
            "\\server\\share",
            "C:\\Users\\file.txt",
            "../escape",
            "docs/../../escape",
            "..\\escape",
            "docs//file.txt",
            "docs/file.txt/",
            "bad\u{7}name",
        ] {
            assert_eq!(
                validate_relative_path(path).unwrap_err().code,
                "invalid_attachment_name",
                "{path:?}"
            );
        }
        for path in ["file.txt", "docs/file.txt", "./file.txt", "a/b/c.bin"] {
            assert!(validate_relative_path(path).is_ok(), "{path}");
        }
    }

    #[test]
    fn nfc_and_case_folding_collide() {
        let nfc = "caf\u{e9}.txt";
        let nfd = "cafe\u{301}.txt";
        assert_eq!(folded(nfc), folded(nfd));
        let names = vec!["Report.txt".to_owned(), "report.TXT".to_owned()];
        assert_eq!(
            refuse_duplicate_names(&names).unwrap_err().code,
            "invalid_attachment_name"
        );
        let names = vec![nfc.to_owned(), nfd.to_owned()];
        assert_eq!(
            refuse_duplicate_names(&names).unwrap_err().code,
            "invalid_attachment_name"
        );
        let names = vec!["Report.txt".to_owned(), "notes.txt".to_owned()];
        assert!(refuse_duplicate_names(&names).is_ok());
        let names = vec!["notes.txt".to_owned(), "notes.txt".to_owned()];
        assert_eq!(
            refuse_duplicate_names(&names).unwrap_err().code,
            "invalid_attachment_name"
        );
    }

    #[test]
    fn validate_names_checks_count_and_duplicates() {
        let paths = vec!["notes.txt".to_owned(), "notes.txt".to_owned()];
        assert_eq!(
            validate_names(&paths).unwrap_err().code,
            "invalid_attachment_name"
        );
        let many = (0..=MAX_ATTACHMENTS)
            .map(|index| format!("file-{index}.txt"))
            .collect::<Vec<_>>();
        assert_eq!(validate_names(&many).unwrap_err().code, "invalid_payload");
        let ok = vec!["a.txt".to_owned(), "docs/b.txt".to_owned()];
        assert_eq!(validate_names(&ok).unwrap(), vec!["a.txt", "b.txt"]);
    }

    fn entry(index: u32, name: &str, size: u64, sha: &str) -> ManifestEntry {
        ManifestEntry::new(
            format!("spool-{index}"),
            index,
            name.to_owned(),
            size,
            sha.to_owned(),
        )
    }

    #[test]
    fn manifest_is_ordered_and_digest_is_stable() {
        let entries = vec![
            entry(1, "Report.txt", 10, &"a".repeat(64)),
            entry(2, "notes.txt", 20, &"b".repeat(64)),
        ];
        let value: Value = serde_json::from_str(&staged_files(&entries)).unwrap();
        assert_eq!(value[0]["index"].as_u64(), Some(1));
        assert_eq!(value[0]["name"].as_str(), Some("Report.txt"));
        assert_eq!(value[1]["index"].as_u64(), Some(2));
        assert_eq!(manifest_digest(&entries).len(), 64);
        assert_eq!(manifest_digest(&entries), manifest_digest(&entries));
        let mut swapped = entries.clone();
        swapped.swap(0, 1);
        assert_ne!(manifest_digest(&entries), manifest_digest(&swapped));
    }

    #[test]
    fn empty_manifest_keeps_the_s04_digest() {
        let base = "0123456789abcdef".repeat(4);
        assert_eq!(outbox_digest(&base, &[]), base);
        let entries = vec![entry(1, "Report.txt", 10, &"a".repeat(64))];
        let with_manifest = outbox_digest(&base, &entries);
        assert_ne!(with_manifest, base);
        assert_eq!(with_manifest.len(), 64);
    }

    #[test]
    fn nfc_name_is_used_in_the_manifest_digest() {
        let nfc = entry(1, "caf\u{e9}.txt", 1, &"a".repeat(64));
        let nfd = entry(1, "cafe\u{301}.txt", 1, &"a".repeat(64));
        assert_eq!(manifest_digest(&[nfc]), manifest_digest(&[nfd]));
    }

    #[test]
    fn verification_states_round_trip_and_refuse_unknown_values() {
        for state in [
            VerificationState::Remote,
            VerificationState::Hydrating,
            VerificationState::Verified,
            VerificationState::Corrupt,
        ] {
            assert_eq!(VerificationState::parse(state.as_str()), Some(state));
        }
        assert_eq!(VerificationState::parse("downloaded"), None);
        assert_eq!(VerificationState::parse(""), None);
    }

    #[test]
    fn evidence_digest_is_stable_and_empty_keeps_the_base() {
        let base = "0123456789abcdef".repeat(4);
        assert_eq!(evidence_digest(&base, &[]), base);
        let evidence = vec![
            EvidenceRef::new("11111111-1111-4111-8111-111111111111".to_owned(), 1),
            EvidenceRef::new("22222222-2222-4222-8222-222222222222".to_owned(), 2),
        ];
        let digest = evidence_digest(&base, &evidence);
        assert_eq!(digest.len(), 64);
        assert_ne!(digest, base);
        assert_eq!(digest, evidence_digest(&base, &evidence));
        let mut reordered = evidence.clone();
        reordered.reverse();
        assert_ne!(digest, evidence_digest(&base, &reordered));
        assert_eq!(
            evidence_json(&evidence)[0]["file_id"].as_i64(),
            Some(1),
            "the evidence JSON carries the file index"
        );
    }

    #[test]
    fn evidence_parsing_refuses_unknown_fields_duplicates_and_bad_ids() {
        let ok = serde_json::json!([
            {"message_id": "11111111-1111-4111-8111-111111111111", "file_id": 1}
        ]);
        assert_eq!(
            parse_evidence(&ok).unwrap(),
            vec![EvidenceRef::new(
                "11111111-1111-4111-8111-111111111111".to_owned(),
                1
            )]
        );
        for bad in [
            serde_json::json!({"message_id": "11111111-1111-4111-8111-111111111111"}),
            serde_json::json!([{"message_id": "not-a-uuid", "file_id": 1}]),
            serde_json::json!([{"message_id": "11111111-1111-4111-8111-111111111111", "file_id": 0}]),
            serde_json::json!([{"message_id": "11111111-1111-4111-8111-111111111111", "file_id": 1, "name": "x"}]),
            serde_json::json!([
                {"message_id": "11111111-1111-4111-8111-111111111111", "file_id": 1},
                {"message_id": "11111111-1111-4111-8111-111111111111", "file_id": 1}
            ]),
        ] {
            assert_eq!(
                parse_evidence(&bad).unwrap_err().code,
                "invalid_payload",
                "{bad}"
            );
        }
        assert_eq!(
            parse_evidence(&serde_json::json!("x")).unwrap_err().code,
            "invalid_payload"
        );
    }

    #[test]
    fn cache_paths_are_opaque_portable_and_bounded() {
        let state = std::path::Path::new("/synthetic/state");
        let channel = "11111111-1111-4111-8111-111111111111";
        let message = "22222222-2222-4222-8222-222222222222";
        let final_path = cache_file(state, channel, message, 2);
        assert!(final_path.starts_with(state.join(CACHE_DIR).join(ATTACHMENTS_DIR)));
        assert_eq!(
            final_path.file_name().and_then(|name| name.to_str()),
            Some("2")
        );
        let quarantine = quarantine_file(state, channel, message, 2, "nonce");
        assert_eq!(
            quarantine.file_name().and_then(|name| name.to_str()),
            Some("2.nonce")
        );
        assert!(quarantine.starts_with(state.join(CACHE_DIR).join(QUARANTINE_DIR)));
        let temp = cache_temp_file(state, channel, "nonce");
        assert!(temp.starts_with(state.join(CACHE_DIR).join(CACHE_TMP_DIR)));
        assert_eq!(
            temp.parent()
                .and_then(|parent| parent.file_name())
                .and_then(|name| name.to_str()),
            Some(channel),
            "one channel's temp files stay out of another channel's cache removal"
        );
        // No portable name or server path is ever used as a disk name.
        assert!(!final_path.to_string_lossy().contains("Report.txt"));
        assert!(final_path.as_os_str().len() < MAX_PATH_BYTES);
    }

    fn synthetic_journal() -> (crate::journal::Journal, String, String, String) {
        let mut journal = crate::journal::Journal::open_in_memory().expect("journal");
        let channel_id = uuid::Uuid::new_v4().to_string();
        let agent_id = uuid::Uuid::new_v4().to_string();
        let message_id = uuid::Uuid::new_v4().to_string();
        let timestamp = "2026-01-01T00:00:00Z";
        let connection = journal.connection_mut();
        connection
            .execute(
                "INSERT INTO channels (channel_id, name, created_at, updated_at)
                 VALUES (?1, 'synthetic', ?2, ?2)",
                params![channel_id, timestamp],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO agents (agent_id, display_name, created_at)
                 VALUES (?1, 'alpha', ?2)",
                params![agent_id, timestamp],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO memberships (channel_id, agent_id, display_name, joined_at)
                 VALUES (?1, ?2, 'alpha', ?3)",
                params![channel_id, agent_id, timestamp],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO messages
                 (channel_id, message_id, thread_id, sender_agent_id, kind,
                  requires_response, subject, body, created_at)
                 VALUES (?1, ?2, ?2, ?3, 'status', 0, '', '', ?4)",
                params![channel_id, message_id, agent_id, timestamp],
            )
            .unwrap();
        (journal, channel_id, message_id, timestamp.to_owned())
    }

    fn insert_remote_attachment(
        journal: &crate::journal::Journal,
        channel_id: &str,
        message_id: &str,
        timestamp: &str,
    ) {
        journal
            .connection()
            .execute(
                "INSERT INTO message_attachments
                 (channel_id, message_id, attachment_index, origin, name, size_bytes,
                  sha256, blob_id, verification_state, created_at)
                 VALUES (?1, ?2, 1, 'remote', 'report.txt', 4, ?3, ?4, 'remote', ?5)",
                params![
                    channel_id,
                    message_id,
                    "a".repeat(64),
                    uuid::Uuid::new_v4().to_string(),
                    timestamp
                ],
            )
            .unwrap();
    }

    #[test]
    fn hydration_states_transition_reconcile_and_retry() {
        let (journal, channel_id, message_id, timestamp) = synthetic_journal();
        insert_remote_attachment(&journal, &channel_id, &message_id, &timestamp);
        let connection = journal.connection();

        // A remote row starts `remote`; a hydration moves it to `hydrating`.
        assert_eq!(
            load_attachment(connection, &channel_id, &message_id, 1)
                .unwrap()
                .unwrap()
                .state,
            "remote"
        );
        assert!(mark_hydrating(connection, &channel_id, &message_id, 1).unwrap());
        assert!(!mark_hydrating(connection, &channel_id, &message_id, 1).unwrap());
        assert_eq!(
            load_attachment(connection, &channel_id, &message_id, 1)
                .unwrap()
                .unwrap()
                .state,
            "hydrating"
        );

        // A restart never claims verified: hydrating returns to remote.
        assert_eq!(reconcile_hydrations(connection).unwrap(), 1);
        assert_eq!(
            load_attachment(connection, &channel_id, &message_id, 1)
                .unwrap()
                .unwrap()
                .state,
            "remote"
        );

        // Verified records the cache reference; corrupt records an error and
        // clears the verification time.
        mark_verified(
            connection,
            &channel_id,
            &message_id,
            1,
            Some("/synthetic/cache/1"),
        )
        .unwrap();
        let row = load_attachment(connection, &channel_id, &message_id, 1)
            .unwrap()
            .unwrap();
        assert_eq!(row.state, "verified");
        assert_eq!(row.error, None);
        assert_eq!(row.cache_path.as_deref(), Some("/synthetic/cache/1"));

        mark_corrupt(
            connection,
            &channel_id,
            &message_id,
            1,
            DIGEST_MISMATCH,
            None,
        )
        .unwrap();
        let row = load_attachment(connection, &channel_id, &message_id, 1)
            .unwrap()
            .unwrap();
        assert_eq!(row.state, "corrupt");
        assert_eq!(row.error.as_deref(), Some(DIGEST_MISMATCH));

        // A retry clears the recorded error and starts hydrating again.
        assert!(mark_hydrating(connection, &channel_id, &message_id, 1).unwrap());
        let row = load_attachment(connection, &channel_id, &message_id, 1)
            .unwrap()
            .unwrap();
        assert_eq!(row.state, "hydrating");
        assert_eq!(row.error, None);

        // An unknown message or file ID never loads a row.
        assert!(
            load_attachment(
                connection,
                &channel_id,
                &uuid::Uuid::new_v4().to_string(),
                1
            )
            .unwrap()
            .is_none()
        );
        assert_eq!(
            message_thread(connection, &channel_id, &message_id).unwrap(),
            Some(message_id.clone())
        );
        assert!(
            message_thread(connection, &channel_id, &uuid::Uuid::new_v4().to_string())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn the_startup_sweep_removes_unreferenced_cache_and_quarantine_files() {
        let directory = tempfile::tempdir().expect("state");
        prepare_cache(directory.path()).expect("cache");
        let (journal, channel_id, message_id, timestamp) = synthetic_journal();
        insert_remote_attachment(&journal, &channel_id, &message_id, &timestamp);
        let cache = cache_file(directory.path(), &channel_id, &message_id, 1);
        std::fs::create_dir_all(cache.parent().unwrap()).expect("cache dir");
        std::fs::write(&cache, b"cached").expect("cache file");
        let quarantine = quarantine_file(directory.path(), &channel_id, &message_id, 1, "nonce");
        std::fs::create_dir_all(quarantine.parent().unwrap()).expect("quarantine dir");
        std::fs::write(&quarantine, b"quarantined").expect("quarantine file");
        let orphan = cache_file(directory.path(), &channel_id, &message_id, 2);
        std::fs::create_dir_all(orphan.parent().unwrap()).expect("orphan dir");
        std::fs::write(&orphan, b"orphan").expect("orphan file");

        journal
            .connection()
            .execute(
                "UPDATE message_attachments SET cache_path = ?4
                 WHERE channel_id = ?1 AND message_id = ?2 AND attachment_index = ?3",
                params![channel_id, message_id, 1, cache.to_string_lossy()],
            )
            .expect("cache path");
        let files = orphan_cache_files(journal.connection(), directory.path()).expect("sweep");
        assert_eq!(files.len(), 2);
        assert!(files.contains(&quarantine));
        assert!(files.contains(&orphan));
        assert!(!files.contains(&cache));

        // An evicted message no longer references its file.
        journal
            .connection()
            .execute(
                "UPDATE messages SET evicted_at = ?2, eviction_reason = 'local_trim'
                 WHERE channel_id = ?1 AND message_id = ?3",
                params![channel_id, timestamp, message_id],
            )
            .expect("evicted");
        let files = orphan_cache_files(journal.connection(), directory.path()).expect("sweep");
        assert!(files.contains(&cache));
    }

    #[test]
    fn cache_directories_are_owner_only() {
        let directory = tempfile::tempdir().expect("state");
        prepare_cache(directory.path()).expect("cache");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            prepare_cache_channel(directory.path(), "11111111-1111-4111-8111-111111111111")
                .expect("channel cache");
            for relative in [
                CACHE_DIR,
                &format!("{CACHE_DIR}/{ATTACHMENTS_DIR}"),
                &format!("{CACHE_DIR}/{QUARANTINE_DIR}"),
                &format!("{CACHE_DIR}/{CACHE_TMP_DIR}"),
                &format!("{CACHE_DIR}/{CACHE_TMP_DIR}/11111111-1111-4111-8111-111111111111"),
            ] {
                let mode = std::fs::metadata(directory.path().join(relative))
                    .expect("metadata")
                    .permissions()
                    .mode()
                    & 0o777;
                assert_eq!(mode, 0o700, "{relative}");
            }
        }
    }
}
