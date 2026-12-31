//! Compact review queue entries and selected-pass evidence export.
use super::{Actor, Error, decode};
use rusqlite::{Connection, params};
use serde_json::{Value, json};

const PAGE_SQL: &str =
        "WITH requests(review_id) AS (
            SELECT review_id FROM review_threads INDEXED BY review_threads_requester_seek
             WHERE channel_id = ?1 AND requester_id = ?2 AND visibility_seq >= ?3 AND review_id > ?4
             ORDER BY review_id LIMIT 17
         ), assignments(review_id) AS (
            SELECT review_id FROM review_threads INDEXED BY review_threads_reviewer_seek
             WHERE channel_id = ?1 AND reviewer_id = ?2 AND visibility_seq >= ?3 AND review_id > ?4
             ORDER BY review_id LIMIT 17
         ), page(review_id) AS (
            SELECT review_id FROM requests UNION SELECT review_id FROM assignments
            ORDER BY review_id LIMIT 17
         )
         SELECT t.review_id, t.active_pass, p.target_json, p.verdict_json, p.thread_id,
            EXISTS(SELECT 1 FROM review_events e WHERE e.channel_id = t.channel_id
                AND e.review_id = t.review_id AND e.pass = p.pass AND e.event_kind = 'target_blocked')
         FROM page JOIN review_threads t ON t.channel_id = ?1 AND t.review_id = page.review_id
         JOIN review_passes p ON p.channel_id = t.channel_id AND p.review_id = t.review_id
            AND p.pass = t.active_pass
         ORDER BY t.review_id";

pub fn page(db: &Connection, actor: &Actor<'_>, after: Option<&str>) -> Result<Value, Error> {
    let mut query = db.prepare_cached(PAGE_SQL)?;
    let rows = query.query_map(
        params![
            actor.channel,
            actor.agent,
            actor.visible_from,
            after.unwrap_or("")
        ],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, bool>(5)?,
            ))
        },
    )?;
    let entries = rows
        .map(|row| {
            let (id, pass, target, verdict, thread, blocked) = row?;
            let target = decode(&target)?;
            let verdict = verdict.as_deref().map(decode).transpose()?;
            Ok(json!({
                "review_id":id,"pass":pass,"thread_id":thread,
                "repository":target["revision"]["repository"],
                "base":target["revision"]["base"],"head":target["revision"]["head"],
                "working_tree":target["revision"]["working_tree"].is_object(),
                "status":status(pass, verdict.as_ref(), blocked && verdict.is_none()),
            }))
        })
        .collect::<Result<Vec<_>, Error>>()?;
    Ok(page_response(entries))
}

pub fn page_response(mut entries: Vec<Value>) -> Value {
    let after = if entries.len() > 16 {
        entries.truncate(16);
        entries
            .last()
            .and_then(|entry| entry["review_id"].as_str())
            .map(str::to_owned)
    } else {
        None
    };
    json!({"reviews":entries,"next_after":after})
}

pub fn status(pass: i64, verdict: Option<&Value>, blocked: bool) -> &'static str {
    if blocked {
        return "blocked";
    }
    match verdict.and_then(|value| value["result"].as_str()) {
        Some("clean") => "clean",
        Some("changes_requested") => "changes_requested",
        _ if pass > 1 => "awaiting_re_review",
        _ => "review_requested",
    }
}

pub fn label(status: &str) -> &str {
    match status {
        "review_requested" => "Review requested",
        "changes_requested" => "Changes requested",
        "awaiting_re_review" => "Awaiting re-review",
        "blocked" => "Blocked",
        "clean" => "Clean",
        _ => "Unknown",
    }
}

fn markdown_text(text: &str) -> String {
    let mut escaped = String::new();
    for character in text.chars().filter(|c| !c.is_control() || *c == '\n') {
        match character {
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '&' => escaped.push_str("&amp;"),
            '\\' | '`' | '*' | '_' | '{' | '}' | '[' | ']' | '(' | ')' | '#' | '!' | '|' => {
                escaped.push('\\');
                escaped.push(character);
            }
            _ => escaped.push(character),
        }
    }
    escaped
}

fn text(value: &Value) -> String {
    markdown_text(value.as_str().unwrap_or_default())
}

pub fn markdown(view: &Value) -> String {
    use std::fmt::Write;
    let mut result = String::new();
    let target = &view["target"]["revision"];
    let _ = writeln!(
        result,
        "# Review {} · pass {}\n\n- Repository {}\n- Base `{}`\n- Head `{}`\n- Status {}",
        text(&view["review_id"]),
        view["pass"],
        text(&target["repository"]),
        text(&target["base"]),
        text(&target["head"]),
        label(view["status"].as_str().unwrap_or_default()),
    );
    if let Some(fingerprint) = view["target"]["fingerprint"].as_str() {
        let _ = writeln!(
            result,
            "- Local working-tree diff `{}`",
            markdown_text(fingerprint)
        );
    }
    if view["status"] == "blocked"
        && let Some(reason) = view["blocked_reason"].as_str()
    {
        let _ = writeln!(result, "- Blocked reason {}", markdown_text(reason));
    }
    if view["task_reference"] == "unavailable" {
        let _ = writeln!(result, "- Linked task unavailable");
    }
    let _ = writeln!(result, "\n## Scope\n\n{}", text(&target["scope"]));
    if let Some(checks) = target["checks"].as_array()
        && !checks.is_empty()
    {
        let _ = writeln!(result, "\n## Requester check evidence\n");
        for check in checks {
            let _ = writeln!(result, "- {}", text(check));
        }
    }
    if view["findings"]
        .as_array()
        .is_some_and(|findings| !findings.is_empty())
    {
        let _ = writeln!(result, "\n## Findings\n");
    }
    for finding in view["findings"].as_array().into_iter().flatten() {
        let _ = writeln!(
            result,
            "- **{}** ({})",
            text(&finding["details"]["summary"]),
            text(&finding["state"])
        );
        let _ = writeln!(
            result,
            "  - Finding `{}` by {} (pass {})",
            text(&finding["finding_id"]),
            text(&finding["author"]["name"]),
            finding["opened_pass"]
        );
        if let Some(path) = finding["details"]["path"].as_str() {
            let _ = writeln!(
                result,
                "  - Location {} {} {}",
                markdown_text(path),
                text(&finding["details"]["side"]),
                finding["details"]["line"]
                    .as_u64()
                    .map(|line| format!("line {line}"))
                    .unwrap_or_default()
            );
        }
        if !finding["assessment"].is_null() {
            let _ = writeln!(
                result,
                "  - Assessment by {} (pass {}) · {}",
                text(&finding["assessment"]["author"]["name"]),
                finding["assessment"]["pass"],
                text(&finding["assessment"]["evidence"])
            );
        }
    }
    let _ = writeln!(result, "\n## Reviewer verdict\n");
    let verdict = &view["verdict"];
    if verdict.is_null() {
        let _ = writeln!(result, "Awaiting a verdict.");
    } else {
        let _ = writeln!(
            result,
            "{} by {} at `{}`\n\n{}",
            label(verdict["result"].as_str().unwrap_or_default()),
            text(&verdict["author"]["name"]),
            text(&verdict["head"]),
            text(&verdict["evidence"])
        );
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_continued_review_page_seeks_past_its_cursor() {
        let journal = crate::journal::Journal::open_in_memory().expect("journal");
        let mut statement = journal
            .connection()
            .prepare(&format!("EXPLAIN QUERY PLAN {PAGE_SQL}"))
            .expect("plan");
        let plan = statement
            .query_map(params!["channel", "agent", 1, "cursor"], |row| {
                row.get::<_, String>(3)
            })
            .expect("explain")
            .collect::<rusqlite::Result<Vec<_>>>()
            .expect("read plan");
        for role in ["requester", "reviewer"] {
            assert!(
                plan.iter()
                    .any(|step| step.contains(&format!("review_threads_{role}_seek"))
                        && step.contains("review_id>?")),
                "{plan:?}"
            );
        }
    }
}
