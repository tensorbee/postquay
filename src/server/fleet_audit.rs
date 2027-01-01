//! Tenant-authorised search and standalone thread export.

use super::{context::AuthContext, error::AuthError, membership};
use crate::content_guard::{Field, Policy};
use crate::terminal_text::{controls_the_screen, sanitize};
use rusqlite::{Connection, Transaction, params};
use serde::Deserialize;
use serde_json::{Value, json};
use std::fmt::Write;

const DEFAULT_HITS: usize = 30;
const MAX_HITS: usize = 100;
const MAX_EXPORT_BYTES: usize = 256 * 1024;

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Request {
    Search {
        query: String,
        project: Option<String>,
        limit: Option<usize>,
    },
    Export {
        thread_id: String,
    },
}

fn db<T>(result: rusqlite::Result<T>) -> Result<T, AuthError> {
    result.map_err(|_| AuthError::Internal)
}

pub(crate) fn read(
    connection: &Connection,
    context: &AuthContext,
    request: Request,
) -> Result<Value, AuthError> {
    let snapshot = db(connection.unchecked_transaction())?;
    membership::require_active_member(&snapshot, context)?;
    match request {
        Request::Search {
            query,
            project,
            limit,
        } => search(
            &snapshot,
            context,
            &query,
            project.as_deref(),
            limit.unwrap_or(DEFAULT_HITS),
        ),
        Request::Export { thread_id } => export(&snapshot, context, &thread_id),
    }
}

fn match_expression(org: &str, project: Option<&str>, query: &str) -> Result<String, AuthError> {
    if query.len() > 256 || query.chars().any(controls_the_screen) {
        return Err(AuthError::InvalidPayload);
    }
    Policy::default().scan(Field::Body, query, None)?;
    let terms: Vec<_> = query
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|term| !term.is_empty())
        .collect();
    if terms.is_empty() || terms.len() > 12 {
        return Err(AuthError::InvalidPayload);
    }
    let mut expression = format!("org : \"{}\"", org.replace('-', ""));
    if let Some(project) = project {
        write!(
            expression,
            " AND project : \"{}\"",
            project.replace('-', "")
        )
        .map_err(|_| AuthError::Internal)?;
    }
    for term in terms {
        write!(expression, " AND {{title body}} : \"{term}\"").map_err(|_| AuthError::Internal)?;
    }
    Ok(expression)
}

const VISIBLE_CHANNELS: &str = "
    WITH visible_channels AS MATERIALIZED (
        SELECT c.channel_id, c.name, c.project_id, m.visible_from_seq
        FROM channel_memberships m
        JOIN channels c ON c.channel_id = m.channel_id
        JOIN projects p ON p.project_id = c.project_id
        LEFT JOIN channel_lifecycle l ON l.channel_id = c.channel_id
        WHERE c.org_id = ?1 AND p.org_id = ?1 AND m.account_id = ?2 AND m.state = 'active'
          AND COALESCE(l.phase, 'open') <> 'purging'
          AND (p.kind = 'implicit' OR EXISTS (
              SELECT 1 FROM project_memberships pm
              WHERE pm.project_id = p.project_id AND pm.account_id = ?2
          ))
    )";

fn search(
    tx: &Transaction<'_>,
    context: &AuthContext,
    query: &str,
    project: Option<&str>,
    limit: usize,
) -> Result<Value, AuthError> {
    if !(1..=MAX_HITS).contains(&limit) {
        return Err(AuthError::InvalidPayload);
    }
    let project = project
        .map(|name| super::fleet::project_access(tx, context, name).map(|(id, _)| id))
        .transpose()?;
    let expression = match_expression(&context.org.org_id, project.as_deref(), query)?;
    let mut statement = db(tx.prepare(&format!(
        "{VISIBLE_CHANNELS}
        SELECT d.kind, d.source_key, p.name, COALESCE(d.channel_id, d.source_channel_id),
               COALESCE(d.thread_id, d.source_thread_id), d.created_at,
               substr(fleet_audit_text.title, 1, 240),
               substr(snippet(fleet_audit_text, 3, '', '', ' … ', 16), 1, 512)
        FROM fleet_audit_text
        JOIN fleet_audit_catalog d ON d.doc_id = fleet_audit_text.rowid
        JOIN projects p ON p.project_id = d.project_id
        LEFT JOIN visible_channels scope ON scope.channel_id = d.channel_id
        WHERE fleet_audit_text MATCH ?3 AND p.org_id = ?1
          AND (p.kind = 'implicit' OR EXISTS (
              SELECT 1 FROM project_memberships pm
              WHERE pm.project_id = d.project_id AND pm.account_id = ?2
          ))
          AND (d.channel_id IS NULL OR scope.channel_id IS NOT NULL)
          AND (d.kind <> 'message' OR EXISTS (
              SELECT 1 FROM messages m
              JOIN message_receipts r ON r.channel_id = m.channel_id AND r.message_id = m.message_id
              WHERE m.channel_id = d.channel_id AND m.message_id = d.source_key
                AND r.seq >= scope.visible_from_seq
                AND NOT EXISTS (
                    SELECT 1 FROM message_retirements retired
                    WHERE retired.channel_id = m.channel_id AND retired.message_id = m.message_id
                )
          ))
          AND (d.source_thread_id IS NULL OR EXISTS (
              SELECT 1 FROM visible_channels source
              JOIN messages root ON root.channel_id = source.channel_id
                AND root.message_id = d.source_thread_id AND root.parent_id IS NULL
              JOIN message_receipts r ON r.channel_id = root.channel_id AND r.message_id = root.message_id
              WHERE source.channel_id = d.source_channel_id AND source.project_id = d.project_id
                AND r.seq >= source.visible_from_seq
                AND NOT EXISTS (
                    SELECT 1 FROM message_retirements retired
                    WHERE retired.channel_id = root.channel_id AND retired.message_id = root.message_id
                )
          ))
          AND (d.kind <> 'topic' OR EXISTS (
              SELECT 1 FROM fleet_topic_messages t
              JOIN role_leases l ON l.project_id = t.project_id AND l.status = 'active'
              WHERE t.project_id = d.project_id AND t.message_id = d.source_key
                AND l.account_id = ?2 AND l.device_id = ?4
                AND (l.role_name = t.sender_role OR EXISTS (
                    SELECT 1 FROM fleet_topic_deliveries delivery
                    WHERE delivery.project_id = t.project_id AND delivery.seq = t.seq
                      AND delivery.role_name = l.role_name
                ))
          ))
        ORDER BY d.created_at DESC, d.doc_id DESC
        LIMIT ?5"
    )))?;
    let rows = db(statement.query_map(
        params![
            context.org.org_id,
            context.account_id,
            expression,
            context.device_id,
            limit as i64 + 1
        ],
        |row| {
            let title: String = row.get(6)?;
            let snippet: String = row.get(7)?;
            Ok(json!({
                "kind": row.get::<_, String>(0)?,
                "id": row.get::<_, String>(1)?,
                "project": row.get::<_, String>(2)?,
                "channel_id": row.get::<_, Option<String>>(3)?,
                "thread_id": row.get::<_, Option<String>>(4)?,
                "created_at": row.get::<_, String>(5)?,
                "title": sanitize(&title, 240),
                "snippet": sanitize(&snippet, 512),
            }))
        },
    ))?;
    let mut hits = db(rows.collect::<rusqlite::Result<Vec<_>>>())?;
    let has_more = hits.len() > limit;
    hits.truncate(limit);
    Ok(json!({"hits": hits, "has_more": has_more}))
}

fn export(tx: &Transaction<'_>, context: &AuthContext, thread: &str) -> Result<Value, AuthError> {
    if !super::is_uuid(thread) {
        return Err(AuthError::InvalidPayload);
    }
    let mut statement = db(tx.prepare(&format!(
        "{VISIBLE_CHANNELS}
        SELECT m.channel_id, r.seq, m.message_id, m.subject, m.body, m.kind,
               m.parent_id, EXISTS (
                   SELECT 1 FROM messages parent
                   JOIN message_receipts pr
                     ON pr.channel_id = parent.channel_id AND pr.message_id = parent.message_id
                   WHERE parent.channel_id = m.channel_id AND parent.message_id = m.parent_id
                     AND pr.seq >= v.visible_from_seq AND NOT EXISTS (
                         SELECT 1 FROM message_retirements retired
                         WHERE retired.channel_id = parent.channel_id AND retired.message_id = parent.message_id
                     )
               ),
               COALESCE(e.actor_agent_name, 'Unknown'), m.created_at
        FROM visible_channels v
        JOIN messages m ON m.channel_id = v.channel_id AND m.thread_id = ?3
        JOIN message_receipts r ON r.channel_id = m.channel_id AND r.message_id = m.message_id
        LEFT JOIN events e ON e.channel_id = r.channel_id AND e.seq = r.seq
        WHERE r.seq >= v.visible_from_seq AND NOT EXISTS (
            SELECT 1 FROM message_retirements retired
            WHERE retired.channel_id = m.channel_id AND retired.message_id = m.message_id
        )
        ORDER BY m.channel_id, r.seq"
    )))?;
    let mut rows = db(statement.query(params![context.org.org_id, context.account_id, thread]))?;
    let mut markdown = format!("# Thread {thread}\n");
    let mut channel = None;
    while let Some(row) = db(rows.next())? {
        let current: String = db(row.get(0))?;
        if channel
            .as_ref()
            .is_some_and(|previous| previous != &current)
        {
            return Err(AuthError::NotFound);
        }
        let seq: i64 = db(row.get(1))?;
        let id: String = db(row.get(2))?;
        let subject: String = db(row.get(3))?;
        let body: String = db(row.get(4))?;
        let kind: String = db(row.get(5))?;
        let parent: Option<String> = db(row.get(6))?;
        let parent_visible: bool = db(row.get(7))?;
        let author: String = db(row.get(8))?;
        let stamp: String = db(row.get(9))?;
        writeln!(markdown, "\n## Message {seq} ({kind})\n").map_err(|_| AuthError::Internal)?;
        push_block(
            &mut markdown,
            &format!("{} · {stamp}", sanitize(&author, 128)),
        );
        if let Some(parent) = parent {
            if parent_visible {
                writeln!(markdown, "\nParent message `{parent}`.")
                    .map_err(|_| AuthError::Internal)?;
            } else {
                markdown.push_str("\nParent message unavailable.\n");
            }
        }
        if !subject.is_empty() {
            markdown.push('\n');
            push_block(&mut markdown, &subject);
        }
        if !body.is_empty() {
            markdown.push('\n');
            push_block(&mut markdown, &body);
        }
        for attachment in super::uploads::attachments_for_message(tx, &current, &id)? {
            markdown.push('\n');
            push_block(
                &mut markdown,
                &format!(
                    "Attachment {} ({} bytes)",
                    attachment.name, attachment.size_bytes
                ),
            );
        }
        if markdown.len() > MAX_EXPORT_BYTES {
            return Err(AuthError::ResponseTooLarge);
        }
        channel = Some(current);
    }
    let channel = channel.ok_or(AuthError::NotFound)?;
    Ok(json!({"thread_id": thread, "channel_id": channel, "markdown": markdown}))
}

fn push_block(markdown: &mut String, text: &str) {
    for line in text.lines() {
        markdown.push_str("    ");
        markdown.extend(
            line.chars()
                .filter(|ch| !controls_the_screen(*ch) || *ch == '\t'),
        );
        markdown.push('\n');
    }
}
