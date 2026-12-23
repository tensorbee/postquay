//! Portable attachment names, manifests and digests (F-028).
//!
//! Names are compared after NFC normalization and Unicode lowercase folding.
//! NFC comes from `unicode-normalization` 0.1 (Unicode 16.0.0); the lowercase
//! fold is the Rust standard library's Unicode case mapping, which is fixed by
//! the toolchain that built the binary. Both hosts of a message must run the
//! same Postquay build, which pins both. A collision is refused, never renamed,
//! so two hosts cannot disagree about which file a manifest entry means.

use crate::domain::ErrorBody;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use unicode_normalization::UnicodeNormalization;

pub const MAX_NAME_BYTES: usize = 255;
pub const MAX_PATH_BYTES: usize = 4096;
pub const MAX_ATTACHMENTS: usize = 16;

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

pub fn unsupported_remote() -> ErrorBody {
    ErrorBody::new(
        "unsupported_remote",
        false,
        "Remote attachment sends are not available until F-029.",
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
}
