-- Index rows use stable source keys even after VACUUM or restore.
CREATE TABLE fleet_audit_catalog (
    doc_id INTEGER PRIMARY KEY,
    kind TEXT NOT NULL CHECK(kind IN ('message', 'decision', 'handoff', 'lease', 'topic')),
    project_id TEXT NOT NULL REFERENCES projects(project_id) ON DELETE CASCADE,
    scope_id TEXT NOT NULL,
    source_key TEXT NOT NULL,
    channel_id TEXT REFERENCES channels(channel_id) ON DELETE CASCADE,
    thread_id TEXT,
    source_channel_id TEXT REFERENCES channels(channel_id) ON DELETE CASCADE,
    source_thread_id TEXT,
    created_at TEXT NOT NULL,
    UNIQUE (kind, scope_id, source_key)
) STRICT;

CREATE INDEX fleet_audit_by_project ON fleet_audit_catalog(project_id);
CREATE INDEX fleet_audit_by_channel ON fleet_audit_catalog(channel_id);
CREATE INDEX fleet_audit_by_provenance
    ON fleet_audit_catalog(source_channel_id, source_thread_id);

-- Literal term searches need field membership but no positional posting lists.
CREATE VIRTUAL TABLE fleet_audit_text USING fts5(org, project, title, body, detail=column);
INSERT INTO fleet_audit_text(fleet_audit_text, rank) VALUES ('secure-delete', 1);

CREATE TRIGGER fleet_audit_catalog_delete
AFTER DELETE ON fleet_audit_catalog
BEGIN
    DELETE FROM fleet_audit_text WHERE rowid = OLD.doc_id;
END;

INSERT INTO fleet_audit_catalog
    (kind, project_id, scope_id, source_key, channel_id, thread_id,
     source_channel_id, source_thread_id, created_at)
SELECT 'message', c.project_id, m.channel_id, m.message_id, m.channel_id, m.thread_id,
       NULL, NULL, m.created_at
FROM messages m JOIN channels c ON c.channel_id = m.channel_id
WHERE c.project_id IS NOT NULL AND NOT EXISTS (
        SELECT 1 FROM message_retirements r
        WHERE r.channel_id = m.channel_id AND r.message_id = m.message_id
    );

INSERT INTO fleet_audit_text(rowid, org, project, title, body)
SELECT d.doc_id, replace(p.org_id, '-', ''), replace(p.project_id, '-', ''), m.subject, m.body
FROM messages m JOIN channels c ON c.channel_id = m.channel_id
JOIN fleet_audit_catalog d
  ON d.kind = 'message' AND d.scope_id = m.channel_id AND d.source_key = m.message_id
JOIN projects p ON p.project_id = d.project_id;

CREATE TRIGGER fleet_audit_message_index
AFTER INSERT ON messages
BEGIN
    INSERT INTO fleet_audit_catalog
        (kind, project_id, scope_id, source_key, channel_id, thread_id,
         source_channel_id, source_thread_id, created_at)
    SELECT 'message', c.project_id, m.channel_id, m.message_id, m.channel_id, m.thread_id,
           NULL, NULL, m.created_at
    FROM messages m JOIN channels c ON c.channel_id = m.channel_id
    WHERE m.channel_id = NEW.channel_id AND m.message_id = NEW.message_id
      AND c.project_id IS NOT NULL AND NOT EXISTS (
            SELECT 1 FROM message_retirements r
            WHERE r.channel_id = m.channel_id AND r.message_id = m.message_id
        );

    INSERT INTO fleet_audit_text(rowid, org, project, title, body)
    SELECT d.doc_id, replace(p.org_id, '-', ''), replace(p.project_id, '-', ''), m.subject, m.body
    FROM messages m JOIN channels c ON c.channel_id = m.channel_id
    JOIN fleet_audit_catalog d
      ON d.kind = 'message' AND d.scope_id = m.channel_id AND d.source_key = m.message_id
    JOIN projects p ON p.project_id = d.project_id
    WHERE m.channel_id = NEW.channel_id AND m.message_id = NEW.message_id;
END;

CREATE TRIGGER fleet_audit_message_delete
AFTER DELETE ON messages
BEGIN
    DELETE FROM fleet_audit_catalog
    WHERE kind = 'message' AND scope_id = OLD.channel_id AND source_key = OLD.message_id;

    DELETE FROM fleet_audit_catalog
    WHERE OLD.parent_id IS NULL
      AND source_channel_id = OLD.channel_id AND source_thread_id = OLD.message_id;
END;

INSERT INTO fleet_audit_catalog
    (kind, project_id, scope_id, source_key, channel_id, thread_id,
     source_channel_id, source_thread_id, created_at)
SELECT 'decision', m.project_id, COALESCE(m.channel_id, m.project_id), m.decision_id, m.channel_id, NULL,
       m.source_channel_id, m.source_thread_id, m.created_at
FROM pinned_decisions m
WHERE (m.source_thread_id IS NULL OR EXISTS (
        SELECT 1 FROM messages root
        WHERE root.channel_id = m.source_channel_id AND root.message_id = m.source_thread_id
          AND NOT EXISTS (
            SELECT 1 FROM message_retirements r
            WHERE r.channel_id = root.channel_id AND r.message_id = root.message_id
          )
    ));

INSERT INTO fleet_audit_text(rowid, org, project, title, body)
SELECT d.doc_id, replace(p.org_id, '-', ''), replace(p.project_id, '-', ''), 'Pinned decision', m.decision
FROM pinned_decisions m
JOIN fleet_audit_catalog d
  ON d.kind = 'decision' AND d.scope_id = COALESCE(m.channel_id, m.project_id) AND d.source_key = m.decision_id
JOIN projects p ON p.project_id = d.project_id;

CREATE TRIGGER fleet_audit_decision_index
AFTER INSERT ON pinned_decisions
BEGIN
    INSERT INTO fleet_audit_catalog
        (kind, project_id, scope_id, source_key, channel_id, thread_id,
         source_channel_id, source_thread_id, created_at)
    SELECT 'decision', m.project_id, COALESCE(m.channel_id, m.project_id), m.decision_id, m.channel_id, NULL,
           m.source_channel_id, m.source_thread_id, m.created_at
    FROM pinned_decisions m
    WHERE m.decision_id = NEW.decision_id
      AND (m.source_thread_id IS NULL OR EXISTS (
            SELECT 1 FROM messages root
            WHERE root.channel_id = m.source_channel_id AND root.message_id = m.source_thread_id
              AND NOT EXISTS (
                SELECT 1 FROM message_retirements r
                WHERE r.channel_id = root.channel_id AND r.message_id = root.message_id
              )
        ));

    INSERT INTO fleet_audit_text(rowid, org, project, title, body)
    SELECT d.doc_id, replace(p.org_id, '-', ''), replace(p.project_id, '-', ''), 'Pinned decision', m.decision
    FROM pinned_decisions m
    JOIN fleet_audit_catalog d
      ON d.kind = 'decision' AND d.scope_id = COALESCE(m.channel_id, m.project_id) AND d.source_key = m.decision_id
    JOIN projects p ON p.project_id = d.project_id
    WHERE m.decision_id = NEW.decision_id;
END;

CREATE TRIGGER fleet_audit_decision_delete
AFTER DELETE ON pinned_decisions
BEGIN
    DELETE FROM fleet_audit_catalog
    WHERE kind = 'decision' AND scope_id = COALESCE(OLD.channel_id, OLD.project_id) AND source_key = OLD.decision_id;
END;

INSERT INTO fleet_audit_catalog
    (kind, project_id, scope_id, source_key, channel_id, thread_id,
     source_channel_id, source_thread_id, created_at)
SELECT 'handoff', m.project_id, m.project_id, m.role_name || '/' || m.version, NULL, NULL,
       NULL, NULL, m.created_at
FROM fleet_handoffs m;

INSERT INTO fleet_audit_text(rowid, org, project, title, body)
SELECT d.doc_id, replace(p.org_id, '-', ''), replace(p.project_id, '-', ''), m.role_name || ' handoff', m.note
FROM fleet_handoffs m
JOIN fleet_audit_catalog d
  ON d.kind = 'handoff' AND d.scope_id = m.project_id AND d.source_key = m.role_name || '/' || m.version
JOIN projects p ON p.project_id = d.project_id;

CREATE TRIGGER fleet_audit_handoff_index
AFTER INSERT ON fleet_handoffs
BEGIN
    INSERT INTO fleet_audit_catalog
        (kind, project_id, scope_id, source_key, channel_id, thread_id,
         source_channel_id, source_thread_id, created_at)
    SELECT 'handoff', m.project_id, m.project_id, m.role_name || '/' || m.version, NULL, NULL,
           NULL, NULL, m.created_at
    FROM fleet_handoffs m
    WHERE m.project_id = NEW.project_id AND m.role_name = NEW.role_name AND m.version = NEW.version;

    INSERT INTO fleet_audit_text(rowid, org, project, title, body)
    SELECT d.doc_id, replace(p.org_id, '-', ''), replace(p.project_id, '-', ''), m.role_name || ' handoff', m.note
    FROM fleet_handoffs m
    JOIN fleet_audit_catalog d
      ON d.kind = 'handoff' AND d.scope_id = m.project_id AND d.source_key = m.role_name || '/' || m.version
    JOIN projects p ON p.project_id = d.project_id
    WHERE m.project_id = NEW.project_id AND m.role_name = NEW.role_name AND m.version = NEW.version;
END;

CREATE TRIGGER fleet_audit_handoff_delete
AFTER DELETE ON fleet_handoffs
BEGIN
    DELETE FROM fleet_audit_catalog
    WHERE kind = 'handoff' AND scope_id = OLD.project_id AND source_key = OLD.role_name || '/' || OLD.version;
END;

INSERT INTO fleet_audit_catalog
    (kind, project_id, scope_id, source_key, channel_id, thread_id,
     source_channel_id, source_thread_id, created_at)
SELECT 'lease', m.project_id, m.project_id, m.role_name || '/' || m.lease_epoch, NULL, NULL,
       NULL, NULL, m.occurred_at
FROM fleet_handovers m;

INSERT INTO fleet_audit_text(rowid, org, project, title, body)
SELECT d.doc_id, replace(p.org_id, '-', ''), replace(p.project_id, '-', ''), m.role_name || ' lease handover', 'Role ' || m.role_name || ' moved to lease epoch ' || m.lease_epoch
FROM fleet_handovers m
JOIN fleet_audit_catalog d
  ON d.kind = 'lease' AND d.scope_id = m.project_id AND d.source_key = m.role_name || '/' || m.lease_epoch
JOIN projects p ON p.project_id = d.project_id;

CREATE TRIGGER fleet_audit_lease_index
AFTER INSERT ON fleet_handovers
BEGIN
    INSERT INTO fleet_audit_catalog
        (kind, project_id, scope_id, source_key, channel_id, thread_id,
         source_channel_id, source_thread_id, created_at)
    SELECT 'lease', m.project_id, m.project_id, m.role_name || '/' || m.lease_epoch, NULL, NULL,
           NULL, NULL, m.occurred_at
    FROM fleet_handovers m
    WHERE m.project_id = NEW.project_id AND m.role_name = NEW.role_name AND m.operation_id = NEW.operation_id;

    INSERT INTO fleet_audit_text(rowid, org, project, title, body)
    SELECT d.doc_id, replace(p.org_id, '-', ''), replace(p.project_id, '-', ''), m.role_name || ' lease handover', 'Role ' || m.role_name || ' moved to lease epoch ' || m.lease_epoch
    FROM fleet_handovers m
    JOIN fleet_audit_catalog d
      ON d.kind = 'lease' AND d.scope_id = m.project_id AND d.source_key = m.role_name || '/' || m.lease_epoch
    JOIN projects p ON p.project_id = d.project_id
    WHERE m.project_id = NEW.project_id AND m.role_name = NEW.role_name AND m.operation_id = NEW.operation_id;
END;

CREATE TRIGGER fleet_audit_lease_delete
AFTER DELETE ON fleet_handovers
BEGIN
    DELETE FROM fleet_audit_catalog
    WHERE kind = 'lease' AND scope_id = OLD.project_id AND source_key = OLD.role_name || '/' || OLD.lease_epoch;
END;

INSERT INTO fleet_audit_catalog
    (kind, project_id, scope_id, source_key, channel_id, thread_id,
     source_channel_id, source_thread_id, created_at)
SELECT 'topic', m.project_id, m.project_id, m.message_id, NULL, NULL,
       NULL, NULL, m.created_at
FROM fleet_topic_messages m;

INSERT INTO fleet_audit_text(rowid, org, project, title, body)
SELECT d.doc_id, replace(p.org_id, '-', ''), replace(p.project_id, '-', ''), m.subject, m.body
FROM fleet_topic_messages m
JOIN fleet_audit_catalog d
  ON d.kind = 'topic' AND d.scope_id = m.project_id AND d.source_key = m.message_id
JOIN projects p ON p.project_id = d.project_id;

CREATE TRIGGER fleet_audit_topic_index
AFTER INSERT ON fleet_topic_messages
BEGIN
    INSERT INTO fleet_audit_catalog
        (kind, project_id, scope_id, source_key, channel_id, thread_id,
         source_channel_id, source_thread_id, created_at)
    SELECT 'topic', m.project_id, m.project_id, m.message_id, NULL, NULL,
           NULL, NULL, m.created_at
    FROM fleet_topic_messages m
    WHERE m.message_id = NEW.message_id;

    INSERT INTO fleet_audit_text(rowid, org, project, title, body)
    SELECT d.doc_id, replace(p.org_id, '-', ''), replace(p.project_id, '-', ''), m.subject, m.body
    FROM fleet_topic_messages m
    JOIN fleet_audit_catalog d
      ON d.kind = 'topic' AND d.scope_id = m.project_id AND d.source_key = m.message_id
    JOIN projects p ON p.project_id = d.project_id
    WHERE m.message_id = NEW.message_id;
END;

CREATE TRIGGER fleet_audit_topic_delete
AFTER DELETE ON fleet_topic_messages
BEGIN
    DELETE FROM fleet_audit_catalog
    WHERE kind = 'topic' AND scope_id = OLD.project_id AND source_key = OLD.message_id;
END;

CREATE TRIGGER fleet_audit_retirement_delete
AFTER INSERT ON message_retirements
BEGIN
    DELETE FROM fleet_audit_catalog
    WHERE kind = 'message' AND scope_id = NEW.channel_id AND source_key = NEW.message_id;

    DELETE FROM fleet_audit_catalog
    WHERE NEW.message_id = NEW.thread_id
      AND source_channel_id = NEW.channel_id AND source_thread_id = NEW.message_id;
END;
