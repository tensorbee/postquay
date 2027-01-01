//! Review transitions are applied inside the caller's authorised writer transaction.
use super::{Actor, Error, decode, digest, encode, replay};
use crate::review_target::Target;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Mutation {
    pub operation_id: String,
    pub review_id: String,
    pub pass: i64,
    pub pass_id: String,
    pub action: Action,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    Finding {
        summary: String,
        path: Option<String>,
        line: Option<u32>,
        side: Option<Side>,
    },
    Assess {
        finding_id: String,
        state: Assessment,
        evidence: String,
    },
    Verdict {
        head: String,
        result: Verdict,
        evidence: String,
    },
    Block {
        reason: String,
    },
    Rerequest {
        target: Target,
        evidence: Option<String>,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    Base,
    Head,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    ChangesRequested,
    Clean,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Assessment {
    Verified,
    Open,
    Waived,
}

impl Action {
    pub(crate) fn validate_content(
        &self,
        policy: &crate::content_guard::Policy,
    ) -> Result<(), crate::content_guard::Violation> {
        use crate::content_guard::Field;
        match self {
            Self::Finding { summary, path, .. } => {
                policy.scan(Field::Body, summary, None)?;
                if let Some(path) = path {
                    policy.scan(Field::Body, path, None)?;
                }
            }
            Self::Assess { evidence, .. } | Self::Verdict { evidence, .. } => {
                policy.scan(Field::Decision, evidence, None)?;
            }
            Self::Block { reason } => policy.scan(Field::Decision, reason, None)?,
            Self::Rerequest { evidence, .. } => {
                if let Some(evidence) = evidence {
                    policy.scan(Field::Decision, evidence, None)?;
                }
            }
        }
        Ok(())
    }
}

pub struct Observation<'a> {
    pub now: &'a str,
    pub origin_binding: Option<&'a str>,
    pub fingerprint: Option<&'a str>,
    pub available: bool,
}

fn uuid(text: &str) -> Result<Uuid, Error> {
    Uuid::parse_str(text).map_err(|_| Error::Invalid)
}

fn bounded(text: &str) -> bool {
    !text.trim().is_empty()
        && text.len() <= 768
        && !text
            .chars()
            .any(|c| c.is_control() && c != '\n' && c != '\t')
}

fn author(actor: &Actor<'_>) -> Value {
    json!({"agent_id":actor.agent,"name":actor.label,"device_id":actor.device})
}

fn target(view: &Value) -> Result<Target, Error> {
    serde_json::from_value(view["target"]["revision"].clone()).map_err(|_| Error::Store)
}

pub fn replay_mutation(
    db: &Connection,
    actor: &Actor<'_>,
    input: &Mutation,
) -> Result<Option<Value>, Error> {
    replay(
        db,
        actor,
        &uuid(&input.operation_id)?.to_string(),
        &digest(input)?,
    )
}

pub fn mutate(
    db: &Connection,
    actor: &Actor<'_>,
    input: &Mutation,
    observation: &Observation<'_>,
) -> Result<Value, Error> {
    let operation = uuid(&input.operation_id)?.to_string();
    let id = uuid(&input.review_id)?;
    let review_id = id.to_string();
    let digest = digest(input)?;
    if let Some(receipt) = replay(db, actor, &operation, &digest)? {
        return Ok(receipt);
    }
    let view = super::pass_header(db, actor, id, Some(input.pass))?;
    // A restore can reuse a display pass number. The request identifier
    // persists with the exact immutable target the caller inspected.
    let pass_id = uuid(&input.pass_id)?.to_string();
    if view["pass_id"] != pass_id {
        return Err(Error::StalePass);
    }
    let is_reviewer = view["reviewer_id"].as_str() == Some(actor.agent);
    let is_requester = view["requester_id"].as_str() == Some(actor.agent);
    let is_current = view["active_pass"] == input.pass;
    let scope = params![actor.channel, review_id, input.pass];
    let mut receipt = json!({
        "review_id":review_id, "pass": input.pass, "pass_id":pass_id, "operation_id":operation, "replayed":false,
    });
    let mut event_pass = input.pass;
    let mut event_payload = serde_json::to_value(&input.action).map_err(|_| Error::Store)?;
    let event = match &input.action {
        Action::Finding {
            summary,
            path,
            line,
            side,
        } => {
            if !is_reviewer {
                return Err(Error::Unavailable);
            }
            if !is_current || !view["verdict"].is_null() {
                return Err(Error::StalePass);
            }
            if !bounded(summary)
                || path
                    .as_ref()
                    .is_some_and(|p| !crate::review_target::relative_path(p))
                || line.is_some_and(|l| l == 0 || path.is_none() || side.is_none())
                || side.is_some() && path.is_none()
            {
                return Err(Error::Invalid);
            }
            let count: u32 = db.query_row(
                "SELECT json_array_length(p.carried_findings_json) + (
                    SELECT COUNT(*) FROM review_findings f WHERE f.channel_id = p.channel_id
                      AND f.review_id = p.review_id AND f.opened_pass = p.pass)
                 FROM review_passes p WHERE p.channel_id = ?1 AND p.review_id = ?2 AND p.pass = ?3",
                scope,
                |row| row.get(0),
            )?;
            if count >= 16 {
                return Err(Error::PassFull);
            }
            let id = Uuid::new_v4().to_string();
            db.execute(
                "INSERT INTO review_findings (channel_id, review_id, finding_id, opened_pass, actor_json, details_json, state)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'open')",
                params![actor.channel, review_id, id, input.pass, encode(author(actor))?, encode(&input.action)?],
            )?;
            receipt["finding_id"] = json!(id);
            "finding"
        }
        Action::Assess {
            finding_id,
            state,
            evidence,
        } => {
            if !is_reviewer {
                return Err(Error::Unavailable);
            }
            if !is_current || !view["verdict"].is_null() {
                return Err(Error::StalePass);
            }
            if !bounded(evidence) || !observation.available {
                return Err(Error::Invalid);
            }
            let finding_id = uuid(finding_id)?.to_string();
            let state = match state {
                Assessment::Verified => "verified",
                Assessment::Open => "open",
                Assessment::Waived => "waived",
            };
            if db.execute(
                "UPDATE review_findings SET state = ?4
                 WHERE channel_id = ?1 AND review_id = ?2 AND finding_id = ?3
                   AND (opened_pass = ?5 OR EXISTS (
                        SELECT 1 FROM review_passes p, json_each(p.carried_findings_json) carried
                        WHERE p.channel_id = ?1 AND p.review_id = ?2 AND p.pass = ?5 AND carried.value = ?3))",
                params![actor.channel, review_id, finding_id, state, input.pass],
            )? != 1 {
                return Err(Error::Unavailable);
            }
            event_payload["finding_id"] = json!(finding_id);
            "assessment"
        }
        Action::Verdict {
            head,
            result,
            evidence,
        } => {
            if !is_reviewer {
                return Err(Error::Unavailable);
            }
            if !view["verdict"].is_null() {
                return Err(Error::Conflict);
            }
            if !target(&view)?.head.eq_ignore_ascii_case(head) || !bounded(evidence) {
                return Err(Error::Invalid);
            }
            if !observation.available {
                return Err(Error::TargetUnavailable);
            }
            if matches!(result, Verdict::Clean) {
                let outstanding = if is_current {
                    db.query_row(
                        "SELECT EXISTS(SELECT 1 FROM review_findings
                         WHERE channel_id = ?1 AND review_id = ?2 AND opened_pass <= ?3
                           AND state IN ('open', 'awaiting_verification'))",
                        scope,
                        |row| row.get::<_, bool>(0),
                    )?
                } else {
                    findings(
                        db,
                        actor,
                        &review_id,
                        input.pass,
                        view["active_pass"].as_i64().ok_or(Error::Store)?,
                    )?
                    .iter()
                    .any(|finding| {
                        matches!(
                            finding["state"].as_str(),
                            Some("open" | "awaiting_verification")
                        )
                    })
                };
                if outstanding {
                    return Err(Error::Conflict);
                }
            }
            let verdict = json!({"result":result,"head":head,"evidence":evidence,
                "author":author(actor),"recorded_at":observation.now});
            db.execute(
                "UPDATE review_passes SET verdict_json = ?4 WHERE channel_id = ?1 AND review_id = ?2 AND pass = ?3",
                params![actor.channel, review_id, input.pass, encode(verdict)?],
            )?;
            receipt["historical"] = json!(!is_current);
            "verdict"
        }
        Action::Block { reason } => {
            if !is_reviewer {
                return Err(Error::Unavailable);
            }
            if !is_current || !view["verdict"].is_null() {
                return Err(Error::StalePass);
            }
            if !bounded(reason) || observation.available {
                return Err(Error::Invalid);
            }
            "target_blocked"
        }
        Action::Rerequest {
            target: next,
            evidence,
        } => {
            if !is_requester {
                return Err(Error::Unavailable);
            }
            if !is_current {
                return Err(Error::StalePass);
            }
            if !next.valid(observation.origin_binding.is_none())
                || target(&view)?.repository != next.repository
                || next.working_tree.is_some() != observation.fingerprint.is_some()
                || evidence.as_deref().is_some_and(|text| !bounded(text))
            {
                return Err(Error::Invalid);
            }
            event_pass = input.pass.checked_add(1).ok_or(Error::Invalid)?;
            let next = json!({
                "revision":next,
                "origin_binding": observation.origin_binding.filter(|_| next.working_tree.is_some()),
                "fingerprint": observation.fingerprint,
            });
            db.execute(
                "INSERT INTO review_passes (channel_id, review_id, pass, target_json, request_operation_id,
                    created_at, carried_findings_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, (
                    SELECT json_group_array(finding_id) FROM review_findings
                    WHERE channel_id = ?1 AND review_id = ?2 AND state IN ('open', 'awaiting_verification')
                 ))",
                params![actor.channel, review_id, event_pass, encode(next)?, operation, observation.now],
            )?;
            db.execute(
                "UPDATE review_threads SET active_pass = ?3 WHERE channel_id = ?1 AND review_id = ?2",
                params![actor.channel, review_id, event_pass],
            )?;
            db.execute(
                "UPDATE review_findings SET state = 'awaiting_verification'
                 WHERE channel_id = ?1 AND review_id = ?2 AND state IN ('open', 'awaiting_verification')",
                params![actor.channel, review_id],
            )?;
            receipt["pass"] = json!(event_pass);
            receipt["notice_id"] = json!(Uuid::new_v4().to_string());
            receipt["pass_id"] = json!(operation);
            "rerequest"
        }
    };
    db.execute(
        "UPDATE review_threads SET updated_at = ?3 WHERE channel_id = ?1 AND review_id = ?2",
        params![actor.channel, review_id, observation.now],
    )?;
    db.execute(
        "INSERT INTO review_events (channel_id, review_id, pass, operation_id, actor_json, event_kind, event_json, recorded_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![actor.channel, review_id, event_pass, operation, encode(author(actor))?, event, encode(event_payload)?, observation.now],
    )?;
    db.execute(
        "INSERT INTO review_receipts (channel_id, review_id, operation_id, actor_id, device_id, request_digest, receipt_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![actor.channel, review_id, operation, actor.agent, actor.device, digest, encode(&receipt)?],
    )?;
    Ok(receipt)
}

pub(super) fn findings(
    db: &Connection,
    actor: &Actor<'_>,
    review_id: &str,
    pass: i64,
    active: i64,
) -> Result<Vec<Value>, Error> {
    let mut statement = db.prepare_cached(
        "WITH selected(finding_id) AS (
            SELECT finding_id FROM review_findings
             WHERE channel_id = ?1 AND review_id = ?2 AND opened_pass = ?3
            UNION ALL
            SELECT carried.value FROM review_passes p, json_each(p.carried_findings_json) carried
             WHERE p.channel_id = ?1 AND p.review_id = ?2 AND p.pass = ?3
         )
         SELECT f.finding_id, f.opened_pass, f.actor_json, f.details_json, f.state
         FROM selected s JOIN review_findings f ON f.channel_id = ?1 AND f.review_id = ?2
            AND f.finding_id = s.finding_id
         ORDER BY f.opened_pass, f.finding_id",
    )?;
    let rows = statement.query_map(params![actor.channel, review_id, pass], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
        ))
    })?;
    let mut findings = Vec::new();
    for row in rows {
        let (id, opened, author, details, current) = row?;
        let result: Option<(i64, String, String)> = db
            .prepare_cached(
                "SELECT pass, actor_json, event_json FROM review_events
                 WHERE channel_id = ?1 AND review_id = ?2 AND pass <= ?3
                   AND event_kind = 'assessment' AND json_extract(event_json, '$.finding_id') = ?4
                 ORDER BY pass DESC, event_order DESC LIMIT 1",
            )?
            .query_row(params![actor.channel, review_id, pass, id], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .optional()?;
        let mut historical = if opened == pass {
            "open"
        } else {
            "awaiting_verification"
        };
        let assessment = if let Some((assessed, assessor, action)) = result {
            let action = decode(&action)?;
            historical = match action["state"].as_str() {
                Some("verified") => "verified",
                Some("waived") => "waived",
                Some("open") if assessed == pass => "open",
                _ => "awaiting_verification",
            };
            Some(
                json!({"pass":assessed,"author":decode(&assessor)?,"evidence": action["evidence"]}),
            )
        } else {
            None
        };
        findings.push(json!({
            "finding_id":id,"opened_pass":opened,"author":decode(&author)?,"details":decode(&details)?,
            "state":if pass == active { &current } else { historical },
            "assessment":assessment,
        }));
    }
    Ok(findings)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review::{self, Request, ResolvedRequest};

    #[test]
    fn a_previous_review_backfills_only_findings_applicable_to_each_pass() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE channels(channel_id TEXT PRIMARY KEY); INSERT INTO channels VALUES ('channel');").unwrap();
        db.execute_batch(include_str!("../schema_029.sql")).unwrap();
        db.execute_batch(
            "INSERT INTO review_threads (channel_id, review_id, requester_id, reviewer_id,
                active_pass, visibility_seq, created_at, updated_at)
                VALUES ('channel', 'review', 'author', 'reviewer', 3, 1, 'time', 'time');
             INSERT INTO review_passes (channel_id, review_id, pass, target_json, request_operation_id, created_at)
                VALUES ('channel', 'review', 1, '{}', 'one', 'time'),
                       ('channel', 'review', 2, '{}', 'two', 'time'),
                       ('channel', 'review', 3, '{}', 'three', 'time');
             INSERT INTO review_findings (channel_id, review_id, finding_id, opened_pass, actor_json, details_json, state)
                VALUES ('channel', 'review', 'fixed', 1, '{}', '{}', 'verified'),
                       ('channel', 'review', 'outstanding', 1, '{}', '{}', 'awaiting_verification');",
        ).unwrap();
        db.execute(
            "INSERT INTO review_events (channel_id, review_id, pass, operation_id, actor_json,
                event_kind, event_json, recorded_at)
             VALUES ('channel', 'review', 2, 'assessment', '{}', 'assessment', ?1, 'time')",
            [
                json!({"finding_id": "fixed", "state": "verified", "evidence": "Checked on B"})
                    .to_string(),
            ],
        )
        .unwrap();
        db.execute_batch(include_str!("../schema_031.sql")).unwrap();
        let carried = |pass| {
            let value: String = db
                .query_row(
                    "SELECT carried_findings_json FROM review_passes WHERE pass = ?1",
                    [pass],
                    |row| row.get(0),
                )
                .unwrap();
            serde_json::from_str::<Value>(&value).unwrap()
        };
        assert_eq!(carried(1), json!([]));
        assert_eq!(carried(2).as_array().unwrap().len(), 2);
        assert_eq!(carried(3), json!(["outstanding"]));
    }

    #[test]
    fn a_new_pass_can_record_findings_after_sixteen_were_resolved() {
        let journal = crate::journal::Journal::open_in_memory().unwrap();
        let db = journal.connection();
        let now = "2026-12-31T12:00:00Z";
        let channel = "00000000-0000-4000-8000-000000000017";
        db.execute(
            "INSERT INTO channels (channel_id, name, created_at, updated_at)
             VALUES (?1, 'synthetic', ?2, ?2)",
            params![channel, now],
        )
        .unwrap();
        let actor = |agent| Actor {
            channel,
            agent,
            label: agent,
            device: "disposable",
            visible_from: 1,
        };
        let author = actor("author");
        let reviewer = actor("reviewer");
        let target = |head: &str| Target {
            repository: "synthetic".into(),
            base: "a".repeat(40),
            head: head.repeat(40),
            scope: "Check the change".into(),
            branch: None,
            checks: Vec::new(),
            working_tree: None,
        };
        let opened = review::request(
            db,
            &author,
            &Request {
                operation_id: Uuid::new_v4().to_string(),
                reviewer: "reviewer".into(),
                task_id: None,
                target: target("b"),
            },
            &ResolvedRequest {
                reviewer_id: "reviewer",
                visibility: 1,
                now,
                origin_binding: None,
                fingerprint: None,
            },
        )
        .unwrap();
        let review_id = opened["review_id"].as_str().unwrap();
        let review_uuid = Uuid::parse_str(review_id).unwrap();
        let submit = |actor: &Actor<'_>, pass: &Value, action| {
            let tx = db.unchecked_transaction()?;
            let receipt = mutate(
                &tx,
                actor,
                &Mutation {
                    operation_id: Uuid::new_v4().to_string(),
                    review_id: review_id.into(),
                    pass: pass["pass"].as_i64().unwrap(),
                    pass_id: pass["pass_id"].as_str().unwrap().into(),
                    action,
                },
                &Observation {
                    now,
                    origin_binding: None,
                    fingerprint: None,
                    available: true,
                },
            )?;
            tx.commit()?;
            Ok::<_, Error>(receipt)
        };
        let report = |number: usize| Action::Finding {
            summary: format!("Synthetic finding {number}"),
            path: None,
            line: None,
            side: None,
        };
        let ids = (1..=16)
            .map(|number| {
                submit(&reviewer, &opened, report(number)).unwrap()["finding_id"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect::<Vec<_>>();
        assert!(matches!(
            submit(&reviewer, &opened, report(17)),
            Err(Error::PassFull)
        ));
        let next = submit(
            &author,
            &opened,
            Action::Rerequest {
                target: target("c"),
                evidence: None,
            },
        )
        .unwrap();
        let clean = || Action::Verdict {
            head: "c".repeat(40),
            result: Verdict::Clean,
            evidence: "Checked the fix".into(),
        };
        assert!(matches!(
            submit(&reviewer, &next, clean()),
            Err(Error::Conflict)
        ));
        for finding_id in ids {
            submit(
                &reviewer,
                &next,
                Action::Assess {
                    finding_id,
                    state: Assessment::Verified,
                    evidence: "Verified on the selected target".into(),
                },
            )
            .unwrap();
        }
        submit(&reviewer, &next, clean()).unwrap();
        let third = submit(
            &author,
            &next,
            Action::Rerequest {
                target: target("d"),
                evidence: None,
            },
        )
        .unwrap();
        submit(&reviewer, &third, report(17)).unwrap();
        let first_view = review::show(db, &reviewer, review_uuid, Some(1)).unwrap();
        let second_view = review::show(db, &reviewer, review_uuid, Some(2)).unwrap();
        let current = review::show(db, &reviewer, review_uuid, None).unwrap();
        assert_eq!(first_view["findings"].as_array().unwrap().len(), 16);
        assert!(
            first_view["findings"]
                .as_array()
                .unwrap()
                .iter()
                .all(|finding| finding["state"] == "open")
        );
        assert_eq!(second_view["findings"].as_array().unwrap().len(), 16);
        assert!(second_view["findings"].as_array().unwrap().iter().all(|finding| finding["state"] == "verified" && finding["assessment"]["pass"] == 2));
        assert_eq!(current["findings"].as_array().unwrap().len(), 1);
        assert_eq!(current["findings"][0]["opened_pass"], 3);
        assert!(current["verdict"].is_null());
    }
}
