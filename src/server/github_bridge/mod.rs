//! Opt-in, read-only provider polling and authenticated webhook ingestion.

mod feed;
mod settings;

use super::{AppState, config::ConfigError, error::AuthError, events, fleet_cockpit, membership};
use axum::{
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use feed::{Checkpoint, Notice, Retry};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use zeroize::Zeroizing;

pub(super) use settings::{Settings, validate};

pub(super) struct Source {
    settings: Settings,
    key: String,
    token: Zeroizing<String>,
    webhook: Option<Zeroizing<String>>,
}

impl Source {
    fn contains_credential(&self, value: &str) -> bool {
        let value = value.to_ascii_lowercase();
        let token = Zeroizing::new(self.token.to_ascii_lowercase());
        value.contains(token.as_str())
            || self.webhook.as_ref().is_some_and(|key| {
                let key = Zeroizing::new(key.to_ascii_lowercase());
                value.contains(key.as_str())
            })
    }
}

pub(super) fn load(settings: &[Settings]) -> Result<Vec<Arc<Source>>, ConfigError> {
    settings
        .iter()
        .map(|settings| {
            let token = self::settings::credential(&settings.token_file)?;
            let webhook = settings
                .webhook_secret_file
                .as_deref()
                .map(self::settings::credential)
                .transpose()?;
            if webhook
                .as_ref()
                .is_some_and(|key| key.as_str() == token.as_str())
            {
                return Err(ConfigError::Invalid(
                    "GitHub bridge credentials must be distinct.",
                ));
            }
            let key = format!(
                "{:x}",
                Sha256::digest(format!(
                    "{}\n{}\n{}",
                    settings.name, settings.api_origin, settings.repository
                ),)
            );
            Ok(Arc::new(Source {
                settings: settings.clone(),
                key,
                token,
                webhook,
            }))
        })
        .collect()
}

fn db<T>(result: rusqlite::Result<T>) -> Result<T, AuthError> {
    result.map_err(|_| AuthError::Internal)
}

fn unix(now: SystemTime) -> i64 {
    now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64
}

struct Scope {
    project: String,
    channel: String,
    generation: i64,
    actor: events::AttributionSnapshot,
}

fn scope(connection: &Connection, source: &Source) -> Result<Scope, AuthError> {
    let settings = &source.settings;
    let mut scope = db(connection
        .query_row(
            "SELECT p.project_id, c.channel_id, cm.account_id, cm.device_id, cm.agent_id,
                a.username, d.hostname_label, n.name
         FROM projects p
         JOIN channels c ON c.project_id = p.project_id AND c.org_id = p.org_id AND c.name = p.name
         JOIN channel_agent_names n ON n.channel_id = c.channel_id AND n.name = ?3
             AND n.retired_at IS NULL
         JOIN channel_agents ca ON ca.agent_id = n.agent_id AND ca.state = 'active'
         JOIN channel_memberships cm ON cm.channel_id = c.channel_id AND cm.agent_id = ca.agent_id
             AND cm.state = 'active' AND cm.role = 'admin'
         JOIN project_memberships pm ON pm.project_id = p.project_id
             AND pm.account_id = cm.account_id AND pm.can_admin = 1
         JOIN org_memberships om ON om.org_id = p.org_id AND om.account_id = cm.account_id
             AND om.kind = 'human' AND om.state = 'active'
         JOIN accounts a ON a.account_id = cm.account_id
         JOIN devices d ON d.device_id = cm.device_id AND d.revoked_at IS NULL
         WHERE p.org_id = ?1 AND p.name = ?2 AND p.kind = 'fleet'",
            params![settings.organisation, settings.project, settings.sender],
            |row| {
                Ok(Scope {
                    project: row.get(0)?,
                    channel: row.get(1)?,
                    generation: 0,
                    actor: events::AttributionSnapshot {
                        account_id: row.get(2)?,
                        device_id: row.get(3)?,
                        agent_id: row.get(4)?,
                        username: row.get(5)?,
                        hostname: row.get(6)?,
                        agent_name: row.get(7)?,
                        session_id: None,
                    },
                })
            },
        )
        .optional())?
    .ok_or(AuthError::NotFound)?;
    let channel = membership::resolve_channel(connection, &settings.organisation, &scope.channel)?
        .ok_or(AuthError::NotFound)?;
    if channel.state != membership::ChannelState::Open || channel.phase != "open" {
        return Err(AuthError::ChannelNotOpen);
    }
    scope.generation = channel.generation;
    Ok(scope)
}

#[derive(Default)]
struct PollState {
    checkpoint: Checkpoint,
    due: i64,
    failures: i64,
}

impl PollState {
    fn retry(&mut self, wait: Retry, interval: i64, now: i64) {
        self.failures = self.failures.saturating_add(1).min(12);
        let backoff = (interval * (1 << self.failures)).min(3600);
        self.due = now + wait.0.unwrap_or(backoff);
    }
}

fn poll_state(
    connection: &Connection,
    source: &Source,
    channel: &str,
) -> Result<PollState, AuthError> {
    let stored: Option<(String, i64, i64)> = db(connection
        .query_row(
            "SELECT checkpoint, due_unix, failures FROM github_bridge_poll
         WHERE channel_id = ?1 AND source_key = ?2",
            params![channel, source.key],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional())?;
    let Some((checkpoint, due, failures)) = stored else {
        return Ok(PollState::default());
    };
    Ok(PollState {
        checkpoint: serde_json::from_str(&checkpoint).map_err(|_| AuthError::Internal)?,
        due,
        failures,
    })
}

fn save_poll(
    tx: &Transaction<'_>,
    source: &Source,
    channel: &str,
    poll: &PollState,
) -> Result<(), AuthError> {
    let checkpoint = serde_json::to_string(&poll.checkpoint).map_err(|_| AuthError::Internal)?;
    db(tx.execute(
        "INSERT INTO github_bridge_poll VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(channel_id, source_key) DO UPDATE SET
         checkpoint = excluded.checkpoint, due_unix = excluded.due_unix, failures = excluded.failures",
        params![channel, source.key, checkpoint, poll.due, poll.failures],
    ))?;
    Ok(())
}

fn dispatch(
    tx: &Transaction<'_>,
    source: &Source,
    scope: &Scope,
    notices: Vec<Notice>,
    now: SystemTime,
) -> Result<Option<i64>, AuthError> {
    if notices.is_empty() {
        return Ok(None);
    }
    let policy =
        super::content_policy::channel_policy(tx, &source.settings.organisation, &scope.channel)?;
    let sender = scope.actor.agent_id.as_deref().ok_or(AuthError::Internal)?;
    let stamp = events::rfc3339_utc(now);
    let mut latest = None;
    for notice in notices {
        let key = format!("{:x}", Sha256::digest(notice.identity()));
        let title = notice.title();
        let body = notice.body(&source.settings.repository);
        if source.contains_credential(&body)
            || notice
                .provider_text()
                .is_some_and(|text| source.contains_credential(text))
        {
            continue;
        }
        policy.scan(crate::content_guard::Field::Subject, title, None)?;
        policy.scan(crate::content_guard::Field::Body, &body, None)?;
        let added = db(tx.execute(
            "INSERT OR IGNORE INTO github_bridge_deliveries VALUES (?1, ?2, ?3, ?4)",
            params![scope.channel, source.key, key, stamp],
        ))?;
        if added == 0 {
            continue;
        }
        let destination = match source.settings.topic.as_ref().filter(|_| !notice.review()) {
            Some(topic) => fleet_cockpit::Destination::Topic {
                name: topic.clone(),
            },
            None => fleet_cockpit::Destination::Role {
                name: source.settings.reviewer_role.clone(),
            },
        };
        let recipients = fleet_cockpit::targets(tx, &scope.project, &scope.channel, &destination)?;
        for (recipient, roles) in &recipients {
            let status = fleet_cockpit::Status {
                channel: &scope.channel,
                sender,
                recipient,
                roles,
                subject: title,
                body: &body,
                stamp: &stamp,
            };
            let (_, seq) = fleet_cockpit::publish_status(tx, &status, &scope.actor, "github")?;
            latest = Some(seq);
        }
    }
    Ok(latest)
}

type Hint = (String, i64, i64);

fn write(
    connection: &mut Connection,
    source: &Source,
    channel: Option<&str>,
    notices: Vec<Notice>,
    poll: Option<PollState>,
    now: SystemTime,
) -> Result<Option<Hint>, AuthError> {
    let tx = db(connection.transaction_with_behavior(TransactionBehavior::Immediate))?;
    let scope = scope(&tx, source)?;
    if channel.is_some_and(|expected| expected != scope.channel) {
        return Err(AuthError::NotFound);
    }
    let seq = dispatch(&tx, source, &scope, notices, now)?;
    if let Some(poll) = poll {
        save_poll(&tx, source, &scope.channel, &poll)?;
    }
    db(tx.commit())?;
    Ok(seq.map(|seq| (scope.channel, seq, scope.generation)))
}

fn hint(state: &AppState, source: &Source, hint: Option<Hint>) {
    if let Some((channel, seq, generation)) = hint {
        state
            .stream()
            .publish_hint(&source.settings.organisation, &channel, seq, generation);
    }
}

pub(super) async fn worker(state: AppState, source: Arc<Source>) {
    let client = feed::http_client();
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tick.tick().await;
        let Some(runtime) = state.auth() else {
            return;
        };
        let read_source = source.clone();
        let current = runtime
            .read(move |connection| {
                let scope = scope(connection, &read_source)?;
                Ok((
                    poll_state(connection, &read_source, &scope.channel)?,
                    scope.channel,
                ))
            })
            .await;
        let Ok((prior, channel)) = current else {
            continue;
        };
        let now = unix(state.clock().now());
        if prior.due > now {
            continue;
        }
        let failures = prior.failures;
        let poll_source = source.clone();
        let client = client.clone();
        let result = tokio::task::spawn_blocking(move || {
            feed::poll(&client, &poll_source, prior.checkpoint, now)
        })
        .await;
        let next = unix(state.clock().now());
        let write_source = source.clone();
        let applied = runtime
            .writer
            .run(
                move |connection, now| match result.unwrap_or(Err(Retry(None))) {
                    Ok(result) => {
                        let interval = write_source.settings.poll_seconds;
                        let mut poll = PollState {
                            checkpoint: result.checkpoint,
                            due: next + interval,
                            failures: 0,
                        };
                        if let Some(delay) = result.retry {
                            poll.failures = failures;
                            poll.retry(delay, interval, next);
                        }
                        write(
                            connection,
                            &write_source,
                            Some(&channel),
                            result.notices,
                            Some(poll),
                            now,
                        )
                    }
                    Err(delay) => {
                        let tx =
                            db(connection
                                .transaction_with_behavior(TransactionBehavior::Immediate))?;
                        let scope = scope(&tx, &write_source)?;
                        if scope.channel != channel {
                            return Err(AuthError::NotFound);
                        }
                        let mut poll = poll_state(&tx, &write_source, &channel)?;
                        poll.retry(delay, write_source.settings.poll_seconds, next);
                        save_poll(&tx, &write_source, &channel, &poll)?;
                        db(tx.commit())?;
                        Ok(None)
                    }
                },
            )
            .await;
        if let Ok(Ok(committed)) = applied {
            hint(&state, &source, committed);
        } else {
            tracing::warn!("GitHub bridge could not commit provider progress");
            tokio::time::sleep(Duration::from_secs(source.settings.poll_seconds as u64)).await;
        }
    }
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(value)
}

fn valid_signature(secret: &str, header: Option<&str>, body: &[u8]) -> bool {
    let Some(hex) = header.and_then(|value| value.strip_prefix("sha256=")) else {
        return false;
    };
    if hex.len() != 64 {
        return false;
    }
    let mut signature = [0; 32];
    let (pairs, _) = hex.as_bytes().as_chunks::<2>();
    for (target, pair) in signature.iter_mut().zip(pairs) {
        let (Some(high), Some(low)) = (
            char::from(pair[0]).to_digit(16),
            char::from(pair[1]).to_digit(16),
        ) else {
            return false;
        };
        *target = ((high << 4) | low) as u8;
    }
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, secret.as_bytes());
    ring::hmac::verify(&key, body, &signature).is_ok()
}

pub(super) async fn webhook(
    State(state): State<AppState>,
    Path(name): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, AuthError> {
    let source = state
        .github_bridge
        .iter()
        .find(|source| source.settings.name == name && source.webhook.is_some())
        .cloned()
        .ok_or(AuthError::NotFound)?;
    let secret = source.webhook.as_ref().ok_or(AuthError::NotFound)?;
    if !valid_signature(secret, header(&headers, "x-hub-signature-256"), &body) {
        return Err(AuthError::Forbidden);
    }
    let event = header(&headers, "x-github-event").ok_or(AuthError::InvalidPayload)?;
    let packet: feed::Hook =
        serde_json::from_slice(&body).map_err(|_| AuthError::InvalidPayload)?;
    let notices = packet
        .notices(&source.settings.repository, event)
        .ok_or(AuthError::NotFound)?;
    let runtime = state.auth().ok_or(AuthError::Internal)?;
    let write_source = source.clone();
    match runtime
        .writer
        .run(move |connection, now| write(connection, &write_source, None, notices, None, now))
        .await
    {
        Ok(result) => {
            hint(&state, &source, result?);
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        Err(error) => Ok(super::http::writer_error_response(error)),
    }
}
