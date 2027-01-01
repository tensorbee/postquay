use super::{Source, settings};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::time::Duration;

const MAX_BODY: u64 = 512 * 1024;
const MAX_ETAG: usize = 100;
const MAX_PULLS: usize = 30;

#[derive(Default, Deserialize, Serialize)]
pub(super) struct Checkpoint {
    pulls_etag: Option<String>,
    heads: BTreeMap<String, Option<String>>,
}

#[derive(Clone)]
pub(super) enum Notice {
    Opened(u64),
    Merged(u64),
    Review(u64, String),
    Check(u64, String, bool),
}

impl Notice {
    pub fn identity(&self) -> String {
        match self {
            Self::Opened(number) => format!("opened:{number}"),
            Self::Merged(number) => format!("merged:{number}"),
            Self::Review(number, reviewer) => format!("review:{number}:{reviewer}"),
            Self::Check(run, _, green) => format!("check:{run}:{green}"),
        }
    }

    pub fn title(&self) -> &'static str {
        match self {
            Self::Opened(_) => "GitHub PR opened",
            Self::Merged(_) => "GitHub PR merged",
            Self::Review(..) => "GitHub review requested",
            Self::Check(_, _, true) => "GitHub CI green",
            Self::Check(_, _, false) => "GitHub CI red",
        }
    }

    pub fn body(&self, repository: &str) -> String {
        match self {
            Self::Opened(number) | Self::Merged(number) | Self::Review(number, _) => {
                format!("{repository} pull request #{number}.")
            }
            Self::Check(_, sha, _) => {
                format!("{repository} commit {}.", &sha[..10])
            }
        }
    }

    pub fn provider_text(&self) -> Option<&str> {
        match self {
            Self::Review(_, reviewer) => Some(reviewer),
            Self::Check(_, sha, _) => Some(sha),
            _ => None,
        }
    }

    pub fn review(&self) -> bool {
        matches!(self, Self::Review(..))
    }
}

#[derive(Deserialize)]
pub(super) struct Pull {
    number: u64,
    state: String,
    merged_at: Option<String>,
    head: Head,
    #[serde(default)]
    requested_reviewers: Vec<Reviewer>,
}

#[derive(Deserialize)]
struct Head {
    sha: String,
}

#[derive(Deserialize)]
pub(super) struct Reviewer {
    login: String,
}

fn review(number: u64, reviewer: Reviewer) -> Option<Notice> {
    (number > 0 && settings::provider_name(&reviewer.login))
        .then(|| Notice::Review(number, reviewer.login.to_ascii_lowercase()))
}

#[derive(Deserialize)]
struct CheckRuns {
    check_runs: Vec<Check>,
}

#[derive(Deserialize)]
pub(super) struct Check {
    id: u64,
    head_sha: String,
    conclusion: Option<String>,
}

fn valid_sha(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

impl Check {
    pub fn notice(self) -> Option<Notice> {
        if self.id == 0 || !valid_sha(&self.head_sha) {
            return None;
        }
        let green = match self.conclusion.as_deref()? {
            "success" => true,
            "failure" | "timed_out" | "cancelled" | "action_required" | "startup_failure" => false,
            _ => return None,
        };
        Some(Notice::Check(self.id, self.head_sha, green))
    }
}

#[derive(Deserialize)]
struct Repository {
    full_name: String,
}

#[derive(Deserialize)]
pub(super) struct Hook {
    repository: Repository,
    #[serde(default)]
    action: String,
    pull_request: Option<Pull>,
    requested_reviewer: Option<Reviewer>,
    check_run: Option<Check>,
}

impl Hook {
    pub fn notices(self, repository: &str, event: &str) -> Option<Vec<Notice>> {
        if !self.repository.full_name.eq_ignore_ascii_case(repository) {
            return None;
        }
        let notice = match (event, self.action.as_str()) {
            ("pull_request", "opened" | "reopened") => self
                .pull_request
                .filter(|pull| pull.number > 0)
                .map(|pull| Notice::Opened(pull.number)),
            ("pull_request", "closed") => self
                .pull_request
                .filter(|pull| pull.number > 0 && pull.merged_at.is_some())
                .map(|pull| Notice::Merged(pull.number)),
            ("pull_request", "review_requested") => self
                .pull_request
                .zip(self.requested_reviewer)
                .and_then(|(pull, reviewer)| review(pull.number, reviewer)),
            ("check_run", "completed") => self.check_run.and_then(Check::notice),
            _ => None,
        };
        Some(notice.into_iter().collect())
    }
}

#[derive(Debug)]
pub(super) struct Retry(pub Option<i64>);

pub(super) fn http_client() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(5))
        .try_proxy_from_env(false)
        .redirects(0)
        .build()
}

enum Feed<T> {
    Unchanged,
    Unavailable,
    Updated(T, Option<String>),
}

fn etag(header: &str, source: &Source) -> Option<String> {
    let value = header.strip_prefix("W/").unwrap_or(header);
    let inner = value.strip_prefix('"')?.strip_suffix('"')?;
    if header.len() <= MAX_ETAG
        && !inner.is_empty()
        && inner
            .bytes()
            .all(|byte| byte == b'!' || (b'#'..=b'~').contains(&byte))
        && !source.contains_credential(header)
        && crate::content_guard::Policy::default()
            .scan(crate::content_guard::Field::Body, inner, None)
            .is_ok()
    {
        Some(header.to_owned())
    } else {
        None
    }
}

fn get<T: DeserializeOwned>(
    client: &ureq::Agent,
    source: &Source,
    path: &str,
    cached: Option<&str>,
    now: i64,
) -> Result<Feed<T>, Retry> {
    let url = format!(
        "{}/repos/{}{}",
        source.settings.api_origin, source.settings.repository, path
    );
    let mut request = client
        .get(&url)
        .set("Accept", "application/vnd.github+json")
        .set("X-GitHub-Api-Version", "2022-11-28")
        .set("User-Agent", "postquay")
        .set(
            "Authorization",
            &format!("Bearer {}", source.token.as_str()),
        );
    if let Some(tag) = cached {
        request = request.set("If-None-Match", tag);
    }
    let response = match request.call() {
        Ok(response) | Err(ureq::Error::Status(_, response)) => response,
        Err(_) => return Err(Retry(None)),
    };
    match response.status() {
        304 if cached.is_some() => Ok(Feed::Unchanged),
        200 => {
            let etag = response.header("etag").and_then(|tag| etag(tag, source));
            let mut bytes = Vec::new();
            response
                .into_reader()
                .take(MAX_BODY + 1)
                .read_to_end(&mut bytes)
                .map_err(|_| Retry(None))?;
            if bytes.len() as u64 > MAX_BODY {
                return Err(Retry(None));
            }
            let value = serde_json::from_slice(&bytes).map_err(|_| Retry(None))?;
            Ok(Feed::Updated(value, etag))
        }
        404 if path.starts_with("/commits/") => {
            // A fork commit may temporarily be unavailable in this repository.
            Ok(Feed::Unavailable)
        }
        403 | 429 => {
            let delay = response
                .header("retry-after")
                .and_then(|value| value.parse::<i64>().ok())
                .or_else(|| {
                    response
                        .header("x-ratelimit-reset")?
                        .parse::<i64>()
                        .ok()
                        .map(|reset| reset.saturating_sub(now))
                });
            Err(Retry(Some(delay.unwrap_or(60).clamp(1, 3600))))
        }
        _ => Err(Retry(None)),
    }
}

pub(super) struct PollResult {
    pub checkpoint: Checkpoint,
    pub notices: Vec<Notice>,
    pub retry: Option<Retry>,
}

pub(super) fn poll(
    client: &ureq::Agent,
    source: &Source,
    mut checkpoint: Checkpoint,
    now: i64,
) -> Result<PollResult, Retry> {
    let mut notices = Vec::new();
    let pulls = get::<Vec<Pull>>(
        client,
        source,
        "/pulls?state=all&sort=updated&direction=desc&per_page=30",
        checkpoint.pulls_etag.as_deref(),
        now,
    )?;
    if let Feed::Updated(pulls, etag) = pulls {
        let mut heads = BTreeSet::new();
        for pull in pulls
            .into_iter()
            .take(MAX_PULLS)
            .filter(|pull| pull.number > 0)
        {
            match pull.state.as_str() {
                "open" => {
                    notices.push(Notice::Opened(pull.number));
                    notices.extend(
                        pull.requested_reviewers
                            .into_iter()
                            .take(100)
                            .filter_map(|reviewer| review(pull.number, reviewer)),
                    );
                    if valid_sha(&pull.head.sha) && !source.contains_credential(&pull.head.sha) {
                        heads.insert(pull.head.sha.to_ascii_lowercase());
                    }
                }
                "closed" if pull.merged_at.is_some() => notices.push(Notice::Merged(pull.number)),
                _ => {}
            }
        }
        checkpoint.heads.retain(|sha, _| heads.contains(sha));
        for sha in heads {
            checkpoint.heads.entry(sha).or_default();
        }
        checkpoint.pulls_etag = etag;
    }
    // A PR-list 304 still allows check-run changes on its persisted open heads.
    // If a check feed is rate-limited, keep PR progress and the check tags
    // already fetched so the reviewer can receive the committed PR notices.
    let mut retry = None;
    for (sha, tag) in &mut checkpoint.heads {
        if !valid_sha(sha) {
            return Err(Retry(None));
        }
        let path = format!("/commits/{sha}/check-runs?filter=latest&per_page=100");
        match get::<CheckRuns>(client, source, &path, tag.as_deref(), now) {
            Ok(Feed::Updated(checks, etag)) => {
                *tag = etag;
                notices.extend(
                    checks
                        .check_runs
                        .into_iter()
                        .take(100)
                        .filter(|run| sha.eq_ignore_ascii_case(&run.head_sha))
                        .filter_map(Check::notice),
                );
            }
            Ok(Feed::Unavailable) => *tag = None,
            Ok(Feed::Unchanged) => {}
            Err(delay) => {
                retry = Some(delay);
                break;
            }
        }
    }
    Ok(PollResult {
        checkpoint,
        notices,
        retry,
    })
}
