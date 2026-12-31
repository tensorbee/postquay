//! Resolve declared review targets in an approved local checkout.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{path::Path, time::Instant};

const DIFF_LIMIT: u64 = 8 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Target {
    pub repository: String,
    pub base: String,
    pub head: String,
    pub scope: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checks: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_tree: Option<WorkingTree>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkingTree {
    #[serde(default)]
    pub include_untracked: Vec<String>,
}

fn single_line(text: &str, limit: usize) -> bool {
    !text.trim().is_empty() && text.len() <= limit && !text.chars().any(char::is_control)
}

pub(crate) fn relative_path(text: &str) -> bool {
    single_line(text, 512)
        && !text.contains(['\\', ':'])
        && text
            .split('/')
            .all(|part| !matches!(part, "." | ".." | ".git" | ""))
}

impl Target {
    pub fn valid(&self, shared: bool) -> bool {
        single_line(&self.repository, 128)
            && !self.repository.contains(['/', '\\', ':'])
            && crate::task_memory::valid_commit(&self.base)
            && crate::task_memory::valid_commit(&self.head)
            && !self.scope.trim().is_empty()
            && self.scope.len() <= 8192
            && self
                .branch
                .as_ref()
                .is_none_or(|name| single_line(name, 255))
            && self.checks.len() <= 8
            && self.checks.iter().all(|check| single_line(check, 512))
            && self.working_tree.as_ref().is_none_or(|tree| {
                !shared
                    && tree.include_untracked.len() <= 16
                    && tree
                        .include_untracked
                        .iter()
                        .all(|path| relative_path(path))
            })
    }

    pub fn commits_available_before(&self, root: &Path, deadline: Instant) -> bool {
        [&self.base, &self.head].into_iter().all(|commit| {
            crate::task_checkout::run_git_before(root, &["cat-file", "-t", commit], 32, deadline)
                .is_some_and(|kind| kind == b"commit\n")
        })
    }

    pub fn fingerprint_before(&self, root: &Path, deadline: Instant) -> Option<String> {
        let tree = self.working_tree.as_ref()?;
        let root = root.canonicalize().ok()?;
        let head = crate::task_checkout::run_git_before(
            &root,
            &["rev-parse", "--verify", "HEAD"],
            80,
            deadline,
        )?;
        if !std::str::from_utf8(&head)
            .ok()?
            .trim()
            .eq_ignore_ascii_case(&self.head)
        {
            return None;
        }
        // The superproject's patch can represent many different submodule
        // edits as the same "-dirty" marker. Committed gitlinks are exact;
        // require uncommitted submodule work to be reviewed in its own checkout.
        let status = crate::task_checkout::run_git_before(
            &root,
            &[
                "status",
                "--porcelain=v2",
                "-z",
                "--untracked-files=no",
                "--ignore-submodules=none",
            ],
            DIFF_LIMIT,
            deadline,
        )?;
        if has_dirty_submodule(&status) {
            return None;
        }
        let mut digest = Sha256::new();
        let mut remaining = DIFF_LIMIT;
        let mut include = |content: &[u8]| {
            remaining = remaining.checked_sub(content.len() as u64)?;
            digest.update((content.len() as u64).to_be_bytes());
            digest.update(content);
            Some(remaining)
        };
        for args in [
            &[
                "diff",
                "--binary",
                "--no-ext-diff",
                "--no-textconv",
                "--ignore-submodules=none",
                "--submodule=short",
                "--cached",
                "HEAD",
                "--",
            ][..],
            &[
                "diff",
                "--binary",
                "--no-ext-diff",
                "--no-textconv",
                "--ignore-submodules=none",
                "--submodule=short",
                "--",
            ][..],
        ] {
            let diff = crate::task_checkout::run_git_before(&root, args, DIFF_LIMIT, deadline)?;
            include(&diff)?;
        }
        let mut untracked = tree.include_untracked.iter().collect::<Vec<_>>();
        untracked.sort_unstable();
        untracked.dedup();
        for name in untracked {
            if !relative_path(name) {
                return None;
            }
            let listed = crate::task_checkout::run_git_before(
                &root,
                &[
                    "--literal-pathspecs",
                    "ls-files",
                    "--others",
                    "--exclude-standard",
                    "-z",
                    "--",
                    name,
                ],
                513,
                deadline,
            )?;
            if listed.strip_suffix(&[0]) != Some(name.as_bytes()) {
                return None;
            }
            let limit = include(name.as_bytes())?;
            let bytes = crate::file_io::read_source_bounded(&root, name, limit).ok()?;
            include(&bytes)?;
        }
        Some(format!("{:x}", digest.finalize()))
    }
}

// Porcelain v2 reports a four-character submodule state: S followed by
// commit, modified worktree, and untracked indicators. A rename/copy has a
// second NUL-delimited path that is not itself a status record.
fn has_dirty_submodule(status: &[u8]) -> bool {
    let mut entries = status.split(|byte| *byte == 0);
    while let Some(entry) = entries.next() {
        if matches!(entry.first(), Some(b'1' | b'2' | b'u'))
            && entry
                .split(|byte| *byte == b' ')
                .nth(2)
                .is_some_and(|field| matches!(field, [b'S', _, b'M', _] | [b'S', _, _, b'U']))
        {
            return true;
        }
        if entry.starts_with(b"2 ") {
            entries.next();
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn submodule_status_keeps_commits_and_refuses_ambiguous_dirty_contents() {
        assert!(!has_dirty_submodule(
            b"1 M. SC.. 160000 160000 160000 old new submodule\0"
        ));
        assert!(has_dirty_submodule(
            b"1 .M S.M. 160000 160000 160000 same same submodule\0"
        ));
        assert!(has_dirty_submodule(
            b"1 .M S..U 160000 160000 160000 same same submodule\0"
        ));
        assert!(!has_dirty_submodule(
            b"2 R. N... a b c old new R100 file\0              1 .M S.M. non-record path\0"
        ));
    }
}
