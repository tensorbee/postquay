//! Shared bounds and policy checks for a touched-file report.

use crate::content_guard::{Field, Policy, Violation};
use serde::{Deserialize, Serialize};

pub(crate) const MAX_PATHS: usize = 128;
pub(crate) const MAX_TOTAL_BYTES: usize = 32 * 1024;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Report {
    pub repo: String,
    pub branch: String,
    pub paths: Vec<String>,
}

impl Report {
    pub fn valid(&self) -> bool {
        valid_text(&self.repo, 256)
            && valid_text(&self.branch, 256)
            && self.paths.len() <= MAX_PATHS
            && self.paths.iter().all(|path| valid_path(path))
            && self.paths.iter().map(String::len).sum::<usize>() <= MAX_TOTAL_BYTES
    }

    pub fn check_content(&self, policy: &Policy) -> Result<(), Violation> {
        for value in [&self.repo, &self.branch].into_iter().chain(&self.paths) {
            policy.scan(Field::Body, value, None)?;
        }
        Ok(())
    }
}

fn valid_text(value: &str, limit: usize) -> bool {
    !value.trim().is_empty()
        && value.len() <= limit
        && !value
            .chars()
            .any(|ch| ch.is_control() || crate::server::sessions::is_bidi_control(ch))
}

fn valid_path(path: &str) -> bool {
    valid_text(path, 512)
        && !path.contains('\\')
        && !path
            .as_bytes()
            .get(..2)
            .is_some_and(|prefix| prefix[0].is_ascii_alphabetic() && prefix[1] == b':')
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
}
