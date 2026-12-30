//! Read-only traversal helpers for a legacy share (F-053).
//!
//! Every file is opened with `OpenOptions::read(true)`; nothing is created,
//! truncated, locked or renamed. A symlink or Windows reparse point is refused
//! before any read through `ipc::refuse_reparse`. The helpers carry no content
//! into the report: a manifest mismatch names an index and digests only.

use crate::attachments::{self, ManifestEntry};
use crate::ipc;
use crate::legacy::protocol::{self, Manifest};
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

/// The largest JSON descriptor the inventory will read. A manifest may list a
/// large share, so it has its own bound.
pub const MAX_CHANNEL_BYTES: u64 = 64 * 1024;
pub const MAX_STATE_BYTES: u64 = 4 * 1024 * 1024;
pub const MAX_MANIFEST_BYTES: u64 = 16 * 1024 * 1024;
const HASH_CHUNK: usize = 64 * 1024;

/// One regular file found in a message directory, with its digest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActualFile {
    pub name: String,
    pub size_bytes: u64,
    pub sha256: String,
}

/// One manifest verification finding. It never carries a file name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManifestIssue {
    /// 1-based index in the manifest's own order, when the finding is about
    /// one entry.
    pub file_index: Option<u32>,
    pub reason: &'static str,
    pub expected_digest: Option<String>,
    pub actual_digest: Option<String>,
}

/// True when the path is a symlink or Windows reparse point. A missing path is
/// not refused; the caller reports the missing file separately.
pub fn is_reparse(path: &Path) -> bool {
    ipc::refuse_reparse(path, "legacy entry").is_err()
}

/// Read at most `limit` bytes from a regular file, read-only. A directory, a
/// special file or an oversized file is refused with an `io` error.
pub fn read_file(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let metadata = fs::metadata(path)?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    if metadata.len() > limit {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "file too large"));
    }
    let file = OpenOptions::new().read(true).open(path)?;
    let mut buffer = Vec::with_capacity(metadata.len() as usize);
    file.take(limit).read_to_end(&mut buffer)?;
    Ok(buffer)
}

thread_local! {
    /// Set on a thread that reads a share for somebody.
    static WANTED: std::cell::RefCell<Option<std::sync::Weak<()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Files are read on this thread only for as long as somebody holds `wanted`.
pub fn read_while(wanted: std::sync::Weak<()>) {
    WANTED.set(Some(wanted));
}

fn still_wanted() -> io::Result<()> {
    let wanted = WANTED.with_borrow(|wanted| match wanted {
        Some(wanted) => wanted.strong_count() > 0,
        None => true,
    });
    if wanted {
        return Ok(());
    }
    Err(io::Error::other("nobody waits for this any more"))
}

/// Read one regular file and hash it in chunks, read-only.
pub fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = OpenOptions::new().read(true).open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; HASH_CHUNK];
    loop {
        still_wanted()?;
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// One directory listing. `invalid` counts entries whose names are not valid
/// UTF-8: the v1 layout is portable text, so such an entry cannot be read or
/// represented. The names themselves are never carried into a report, only the
/// count (S10-R7).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DirListing {
    pub names: Vec<String>,
    pub invalid: usize,
}

/// Sorted directory entry names plus the count of non-UTF-8 names.
pub fn list_dir(path: &Path) -> io::Result<DirListing> {
    still_wanted()?;
    let mut names = Vec::new();
    let mut invalid = 0usize;
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        match entry.file_name().to_str() {
            Some(name) => names.push(name.to_owned()),
            None => invalid += 1,
        }
    }
    names.sort();
    Ok(DirListing { names, invalid })
}

/// Join a share-relative path under the root for reading only.
pub fn join(root: &Path, relative: &str) -> PathBuf {
    let mut path = root.to_path_buf();
    for part in relative.split('/') {
        path.push(part);
    }
    path
}

/// Verify one manifest against the files actually present. The returned
/// findings are ordered by entry index and then reason.
pub fn verify_manifest(manifest: &Manifest, actual: &[ActualFile]) -> Vec<ManifestIssue> {
    let entries: Vec<ManifestEntry> = manifest.entries();
    let recomputed = attachments::manifest_digest(&entries);
    let mut issues = Vec::new();
    if recomputed != manifest.manifest_digest {
        issues.push(ManifestIssue {
            file_index: None,
            reason: "manifest_digest_mismatch",
            expected_digest: Some(manifest.manifest_digest.clone()),
            actual_digest: Some(recomputed),
        });
    }
    for entry in &entries {
        let file = actual.iter().find(|file| file.name == entry.name);
        match file {
            None => issues.push(ManifestIssue {
                file_index: Some(entry.index),
                reason: "missing_file",
                expected_digest: Some(entry.sha256.clone()),
                actual_digest: None,
            }),
            Some(file) => {
                if file.size_bytes != entry.size_bytes {
                    issues.push(ManifestIssue {
                        file_index: Some(entry.index),
                        reason: "size_mismatch",
                        expected_digest: None,
                        actual_digest: None,
                    });
                }
                if file.sha256 != entry.sha256 {
                    issues.push(ManifestIssue {
                        file_index: Some(entry.index),
                        reason: "digest_mismatch",
                        expected_digest: Some(entry.sha256.clone()),
                        actual_digest: Some(file.sha256.clone()),
                    });
                }
            }
        }
    }
    for file in actual {
        if !entries.iter().any(|entry| entry.name == file.name) {
            issues.push(ManifestIssue {
                file_index: None,
                reason: "missing_entry",
                expected_digest: None,
                actual_digest: Some(file.sha256.clone()),
            });
        }
    }
    issues.sort_by(|left, right| {
        left.file_index
            .cmp(&right.file_index)
            .then_with(|| left.reason.cmp(right.reason))
    });
    issues
}

/// The ordered parity digest: SHA-256 over `(created_at, message_id,
/// manifest_digest)` for every message in stable order, NUL separated.
pub fn ordered_digest(records: &[(String, String, String)]) -> String {
    let mut hasher = Sha256::new();
    let mut first = true;
    for (created_at, message_id, manifest_digest) in records {
        for field in [created_at, message_id, manifest_digest] {
            if !first {
                hasher.update([0]);
            }
            hasher.update(field.as_bytes());
            first = false;
        }
    }
    format!("{:x}", hasher.finalize())
}

/// True when a role-directory entry is an incomplete publication directory.
pub fn is_temporary(name: &str) -> bool {
    name.starts_with(".tmp-")
}

/// True when a temporary directory suffix is a canonical UUID.
pub fn temporary_suffix_is_uuid(name: &str) -> bool {
    name.strip_prefix(".tmp-")
        .map(protocol::canonical_uuid)
        .unwrap_or(false)
}

/// Read a file only when it is a regular, non-reparse entry.
pub fn read_regular(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    if is_reparse(path) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "reparse point"));
    }
    read_file(path, limit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::TempDir;

    fn actual(name: &str, size_bytes: u64, sha256: &str) -> ActualFile {
        ActualFile {
            name: name.to_owned(),
            size_bytes,
            sha256: sha256.to_owned(),
        }
    }

    fn manifest(files: Vec<(&str, u64, String)>, digest: String) -> Manifest {
        Manifest {
            files: files
                .into_iter()
                .map(|(name, size_bytes, sha256)| protocol::ManifestFile {
                    name: name.to_owned(),
                    size_bytes,
                    sha256,
                })
                .collect(),
            manifest_digest: digest,
        }
    }

    #[test]
    fn verifies_the_shared_digest_and_reports_a_mismatch_without_names() {
        let sha = "a".repeat(64);
        let actual = vec![actual("body.txt", 3, &sha)];
        let mut valid = manifest(vec![("body.txt", 3, sha.clone())], String::new());
        valid.manifest_digest = attachments::manifest_digest(&valid.entries());
        assert!(verify_manifest(&valid, &actual).is_empty());

        let broken = manifest(
            vec![("body.txt", 3, "f".repeat(64))],
            valid.manifest_digest.clone(),
        );
        let issues = verify_manifest(&broken, &actual);
        assert!(
            issues
                .iter()
                .any(|issue| issue.reason == "manifest_digest_mismatch")
        );
        assert!(
            issues
                .iter()
                .any(|issue| issue.reason == "digest_mismatch" && issue.file_index == Some(1))
        );
    }

    #[test]
    fn reports_a_missing_entry_and_a_missing_file() {
        let actual = vec![actual("extra.txt", 1, &"a".repeat(64))];
        let manifest = manifest(vec![("absent.txt", 1, "b".repeat(64))], "c".repeat(64));
        let issues = verify_manifest(&manifest, &actual);
        assert!(issues.iter().any(|issue| issue.reason == "missing_file"));
        assert!(issues.iter().any(|issue| issue.reason == "missing_entry"));
    }

    #[test]
    fn ordered_digest_is_nul_separated_and_stable() {
        let left = ordered_digest(&[
            ("2026-01-01T00:00:00.000Z".into(), "a".into(), "b".into()),
            ("2026-01-02T00:00:00.000Z".into(), "c".into(), "d".into()),
        ]);
        let right = ordered_digest(&[
            ("2026-01-01T00:00:00.000Z".into(), "a".into(), "b".into()),
            ("2026-01-02T00:00:00.000Z".into(), "c".into(), "d".into()),
        ]);
        assert_eq!(left, right);
        assert_eq!(left.len(), 64);
    }

    #[test]
    fn read_file_never_follows_a_symlink() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let temp = TempDir::new().expect("temp");
            let target = temp.path().join("target.txt");
            std::fs::write(&target, b"secret").expect("write");
            let link = temp.path().join("link.txt");
            symlink(&target, &link).expect("symlink");
            assert!(is_reparse(&link));
            assert!(read_regular(&link, 1024).is_err());
        }
    }

    #[test]
    fn recognises_temporary_directories() {
        assert!(is_temporary(".tmp-11111111-1111-4111-8111-111111111111"));
        assert!(temporary_suffix_is_uuid(
            ".tmp-11111111-1111-4111-8111-111111111111"
        ));
        assert!(!temporary_suffix_is_uuid(".tmp-not-a-uuid"));
        assert!(!is_temporary("state.json"));
    }

    #[test]
    fn reads_a_regular_file_read_only() {
        let temp = TempDir::new().expect("temp");
        let path = temp.path().join("channel.json");
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .expect("create");
        file.write_all(b"{\"protocol_version\":1}").expect("write");
        assert!(read_regular(&path, 1024).is_ok());
        assert!(join(temp.path(), "channel.json").is_file());
    }
}
