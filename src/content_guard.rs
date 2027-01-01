//! Shared, deterministic outbound content validation.

use crate::domain::ErrorBody;
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::net::IpAddr;
use std::path::Path;
use std::sync::OnceLock;

pub const MAX_TEXT_BYTES: usize = 1024 * 1024;
pub const MAX_RULES: usize = 16;
const RULE_BYTES: usize = 256;
const MAX_POLICY_BYTES: u64 = 16 * 1024;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Field {
    Subject,
    Body,
    Handoff,
    Decision,
    AttachmentName,
    Attachment,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Location {
    pub field: Field,
    pub line: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attachment_index: Option<u32>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Violation {
    pub rule_id: String,
    pub location: Location,
}

impl Violation {
    fn new(rule_id: &str, field: Field, line: usize, attachment_index: Option<u32>) -> Self {
        Self {
            rule_id: rule_id.to_owned(),
            location: Location {
                field,
                line: u32::try_from(line).unwrap_or(u32::MAX),
                attachment_index,
            },
        }
    }

    pub fn details(&self) -> Value {
        json!(self)
    }

    pub fn error(&self) -> ErrorBody {
        ErrorBody::new(
            "content_policy_rejected",
            false,
            "This content was refused by the pre-send policy.",
        )
        .with_details(self.details())
    }

    pub fn from_reply(value: &Value) -> Option<Self> {
        let parsed: Self = serde_json::from_value(value.clone()).ok()?;
        let attachment = matches!(
            parsed.location.field,
            Field::Attachment | Field::AttachmentName
        );
        (crate::names::is_valid_short_name(&parsed.rule_id)
            && parsed.location.line > 0
            && attachment == parsed.location.attachment_index.is_some()
            && parsed
                .location
                .attachment_index
                .is_none_or(|index| (1..=16).contains(&index)))
        .then_some(parsed)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    id: String,
    pattern: String,
    field: Option<Field>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Rules {
    #[serde(default)]
    pub rules: Vec<Rule>,
}

#[derive(Clone, Debug, Default)]
pub struct Policy {
    rules: Vec<(String, Option<Field>, Regex)>,
}

pub fn invalid_policy() -> ErrorBody {
    ErrorBody::new(
        "content_policy_invalid",
        false,
        "The content policy contains an invalid rule or exceeds its limits.",
    )
}

pub fn unavailable_policy() -> ErrorBody {
    ErrorBody::new(
        "content_policy_unavailable",
        true,
        "The current content policy could not be verified.",
    )
}

impl Rules {
    pub fn compile(&self) -> Result<Policy, ErrorBody> {
        if self.rules.len() > MAX_RULES {
            return Err(invalid_policy());
        }
        let mut rules = Vec::with_capacity(self.rules.len());
        let mut names = std::collections::HashSet::new();
        for rule in &self.rules {
            if !crate::names::is_valid_short_name(&rule.id)
                || !names.insert(&rule.id)
                || rule.pattern.is_empty()
                || rule.pattern.len() > RULE_BYTES
            {
                return Err(invalid_policy());
            }
            if stock().iter().any(|(_, detector)| {
                detector.is_match(&rule.id) || detector.is_match(&rule.pattern)
            }) || contains_internal_ip(&rule.pattern)
            {
                return Err(invalid_policy());
            }
            let regex = RegexBuilder::new(&rule.pattern)
                .size_limit(256 * 1024)
                .dfa_size_limit(128 * 1024)
                .nest_limit(16)
                .build()
                .map_err(|_| invalid_policy())?;
            if regex.is_match("") {
                return Err(invalid_policy());
            }
            rules.push((rule.id.clone(), rule.field, regex));
        }
        Ok(Policy { rules })
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ScopedRules {
    pub organisation: Rules,
    pub project: Rules,
}

impl ScopedRules {
    pub fn compile(&self) -> Result<Policy, ErrorBody> {
        let mut policy = self.organisation.compile()?;
        policy.extend(self.project.compile()?);
        Ok(policy)
    }
}

fn stock() -> &'static [(&'static str, Regex)] {
    static RULES: OnceLock<Vec<(&'static str, Regex)>> = OnceLock::new();
    RULES.get_or_init(|| [
        ("aws-access-key", r"\b(?:AKIA|ASIA|AIDA|AROA|AIPA|ANPA|ANVA|ASCA)[A-Z0-9]{16}\b"),
        ("aws-arn", r"\barn:aws(?:-[a-z0-9-]+)?:[a-z0-9-]+:[a-z0-9-]*:[0-9]*:[^\s|,;]+"),
        ("aws-account-id", r"\b[0-9]{12}\b"),
        ("aws-secret-key", r#"(?i)\baws[_ -]secret[_ -]access[_ -]key\b\s*[:=]\s*["']?[A-Za-z0-9/+=]{32,}"#),
        ("private-key", r"-----BEGIN (?:[A-Z0-9]+ )*PRIVATE KEY(?: BLOCK)?-----"),
        ("bearer-token", r"(?i)\bBearer[ \t]+[A-Za-z0-9._~+/=-]{20,}"),
        ("api-token", r"\b(?:gh[pousr]_[A-Za-z0-9]{25,}|github_pat_[A-Za-z0-9_]{24,}|xox[baprs]-[A-Za-z0-9-]{16,}|sk-(?:proj-)?[A-Za-z0-9_-]{24,})\b"),
        ("jwt-token", r"\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{16,}\b"),
        ("assigned-token", r#"(?i)\b(?:api[_ -]?key|access[_ -]?token|auth[_ -]?token)\b\s*[:=]\s*["']?[A-Za-z0-9_~+/-]{24,}"#),
        ("clinical-identifier", r"(?i)\b(?:mrn|medical record (?:number|no\.?)|patient (?:id|identifier))\s*[:=#]\s*[A-Z0-9-]{4,}\b"),
        ("patient-name", r"(?i)\bpatient[ _-]+(?:full[ _-]+)?name\s*[:=]\s*\p{L}[\p{L}'-]+[ \t]+\p{L}"),
        ("date-of-birth", r"(?i)\b(?:dob|date of birth)\s*[:=]\s*\d{1,4}[-/]\d{1,2}[-/]\d{1,4}\b"),
    ].into_iter().map(|(name, pattern)| (name, Regex::new(pattern).expect("built-in content rule"))).collect())
}

fn contains_internal_ip(line: &str) -> bool {
    static IPV4: OnceLock<Regex> = OnceLock::new();
    let ipv4 = IPV4.get_or_init(|| Regex::new(r"\b(?:[0-9]{1,3}\.){3}[0-9]{1,3}\b").unwrap());
    if ipv4.find_iter(line).any(|matched| {
        matched
            .as_str()
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|ip| ip.is_private() || ip.is_link_local())
    }) {
        return true;
    }
    line.split(|ch: char| !(ch.is_ascii_hexdigit() || matches!(ch, ':' | '.')))
        .map(|candidate| candidate.trim_matches('.'))
        .filter(|candidate| candidate.contains('.') || candidate.contains(':'))
        .any(|candidate| match candidate.parse::<IpAddr>() {
            Ok(IpAddr::V4(ip)) => ip.is_private() || ip.is_link_local(),
            Ok(IpAddr::V6(ip)) => {
                ip.is_unique_local()
                    || ip.is_unicast_link_local()
                    || ip
                        .to_ipv4_mapped()
                        .is_some_and(|ipv4| ipv4.is_private() || ipv4.is_link_local())
            }
            Err(_) => false,
        })
}

impl Policy {
    pub fn extend(&mut self, other: Self) {
        self.rules.extend(other.rules);
    }

    pub fn scan(&self, field: Field, text: &str, attachment: Option<u32>) -> Result<(), Violation> {
        for (index, line) in text.lines().enumerate() {
            for (id, regex) in stock() {
                if regex.is_match(line) {
                    return Err(Violation::new(id, field, index + 1, attachment));
                }
            }
            if contains_internal_ip(line) {
                return Err(Violation::new("internal-ip", field, index + 1, attachment));
            }
        }
        for (id, target, pattern) in &self.rules {
            if target.is_none_or(|target| target == field)
                && let Some(matched) = pattern.find(text)
            {
                let line = text.as_bytes()[..matched.start()]
                    .iter()
                    .filter(|&&byte| byte == b'\n')
                    .count()
                    + 1;
                return Err(Violation::new(id, field, line, attachment));
            }
        }
        Ok(())
    }

    pub fn git_ref(&self, reference: &Value) -> Result<(), Violation> {
        for key in ["repo", "branch", "pr_url", "ci_status"] {
            if let Some(text) = reference[key].as_str() {
                self.scan(Field::Body, text, None)?;
            }
        }
        Ok(())
    }

    pub fn message(&self, value: &Value) -> Result<(), ErrorBody> {
        for (key, field) in [
            ("subject", Field::Subject),
            ("title", Field::Subject),
            ("merge_ref", Field::Body),
            ("body", Field::Body),
            ("handoff", Field::Handoff),
            ("note", Field::Handoff),
            ("decision", Field::Decision),
            ("summary", Field::Body),
            ("path", Field::Body),
            ("evidence", Field::Decision),
            ("reason", Field::Decision),
        ] {
            if let Some(text) = value[key].as_str() {
                self.scan(field, text, None).map_err(|why| why.error())?;
            }
        }
        self.git_ref(&value["git_ref"]).map_err(|why| why.error())?;
        Ok(())
    }

    pub fn attachment_chunk(
        &self,
        name: &str,
        bytes: &[u8],
        index: u32,
        offset: u64,
        total: u64,
    ) -> Result<(), Violation> {
        if text_name(name) || (offset == 0 && looks_text(bytes)) {
            if total > MAX_TEXT_BYTES as u64 {
                return Err(Violation::new(
                    "text-attachment-too-large",
                    Field::Attachment,
                    1,
                    Some(index),
                ));
            }
            if offset != 0 || bytes.len() as u64 != total {
                return Err(Violation::new(
                    "text-attachment-incomplete",
                    Field::Attachment,
                    1,
                    Some(index),
                ));
            }
            let text = std::str::from_utf8(bytes).map_err(|_| {
                Violation::new(
                    "text-attachment-encoding",
                    Field::Attachment,
                    1,
                    Some(index),
                )
            })?;
            self.scan(Field::Attachment, text, Some(index))?;
        }
        Ok(())
    }
}

pub fn text_name(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "txt"
                    | "md"
                    | "csv"
                    | "tsv"
                    | "log"
                    | "json"
                    | "yaml"
                    | "yml"
                    | "toml"
                    | "xml"
                    | "html"
                    | "ini"
                    | "conf"
                    | "rst"
                    | "sql"
            )
        })
}

pub fn looks_text(bytes: &[u8]) -> bool {
    let prefix = &bytes[..bytes.len().min(4096)];
    let valid = |text: &str| {
        text.chars()
            .all(|ch| !ch.is_control() || matches!(ch, '\t' | '\r' | '\n'))
    };
    match std::str::from_utf8(prefix) {
        Ok(text) => valid(text),
        Err(error) if error.error_len().is_none() => {
            std::str::from_utf8(&prefix[..error.valid_up_to()]).is_ok_and(valid)
        }
        Err(_) => false,
    }
}

pub fn workspace(root: &Path) -> Result<Policy, ErrorBody> {
    let file = root.join(".postquay").join("policy.toml");
    let meta = match std::fs::symlink_metadata(&file) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Policy::default()),
        Ok(meta) => meta,
        Err(_) => return Err(invalid_policy()),
    };
    crate::ipc::refuse_reparse(&file, "workspace content policy").map_err(|_| invalid_policy())?;
    let bytes = crate::file_io::read_small_regular(&file, &meta, MAX_POLICY_BYTES)
        .map_err(|_| invalid_policy())?;
    let rules: Rules = toml::from_str(std::str::from_utf8(&bytes).map_err(|_| invalid_policy())?)
        .map_err(|_| invalid_policy())?;
    rules.compile()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stock_and_layered_blocks_report_a_structural_location() {
        let policy = Policy::default();
        for (rule, sample) in [
            ("aws-access-key", format!("{}{}", "AKIA", "Z".repeat(16))),
            ("aws-account-id", "123456789012".into()),
            ("aws-arn", "arn:aws:iam::123456789012:role/Fixture".into()),
            ("private-key", "-----BEGIN OPENSSH PRIVATE KEY-----".into()),
            ("bearer-token", format!("Bearer {}", "r".repeat(24))),
            ("internal-ip", "endpoint 10.23.5.9".into()),
            ("clinical-identifier", "MRN: FIXTURE1234".into()),
        ] {
            let violation = policy
                .scan(Field::Body, &format!("heading\n{sample}"), None)
                .unwrap_err();
            assert_eq!(violation.rule_id, rule);
            assert_eq!(violation.location.line, 2);
            assert!(!violation.details().to_string().contains(&sample));
        }
        let org: Rules = serde_json::from_value(
            json!({"rules": [{"id":"org-style", "pattern":"restricted[ ]word"}]}),
        )
        .unwrap();
        let project: Rules = serde_json::from_value(
            json!({"rules": [{"id":"repo-style", "pattern":"retired term"}]}),
        )
        .unwrap();
        let policy = ScopedRules {
            organisation: org,
            project,
        }
        .compile()
        .unwrap();
        assert_eq!(
            policy
                .scan(Field::Subject, "restricted word", None)
                .unwrap_err()
                .rule_id,
            "org-style"
        );
        assert_eq!(
            policy
                .scan(Field::Subject, "retired term", None)
                .unwrap_err()
                .rule_id,
            "repo-style"
        );
        assert!(
            policy
                .scan(
                    Field::Body,
                    "Use port 8787 and an example public host",
                    None
                )
                .is_ok()
        );
    }
}
