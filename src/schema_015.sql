-- Postquay journal schema 15 (F-048). Retention controls and automation.
--
-- `retention_policies` is the owner-approved periodic local cleanup for one
-- remote channel on this device. It is a separate row, command and audit from
-- the server policy: it never calls the server and is never promoted to server
-- scope. Defaults when the row is absent are disabled, a ninety-day minimum
-- age, a hundred-thread and 512 MiB batch bound, and a weekly interval. The
-- scheduler reads only enabled, unpaused, due rows and runs at most one local
-- trim per missed slot.
--
-- `retention_policy_audit` records enable, update, disable, run and pause with
-- IDs, integers, state words and timestamps only. The local operator is the
-- literal `local_operator`; there is no account or agent identity on a local
-- journal. The table has no foreign key to `channels` so a local trim's audit
-- survives a later channel detach or purge.
--
-- `local_trims.trigger` already accepts `schedule` (schema 13). No other table
-- changes. A failed migration leaves schema 14 intact; this file runs inside
-- the one migration transaction in src/journal.rs. Local 16 stays unused.

CREATE TABLE retention_policies (
    channel_id TEXT PRIMARY KEY REFERENCES channels(channel_id) ON DELETE CASCADE,
    enabled INTEGER NOT NULL CHECK(enabled IN (0, 1)),
    older_than_seconds INTEGER NOT NULL CHECK(older_than_seconds >= 86400),
    interval_seconds INTEGER NOT NULL CHECK(interval_seconds >= 3600),
    max_batch_threads INTEGER NOT NULL CHECK(max_batch_threads >= 1),
    max_batch_bytes INTEGER NOT NULL CHECK(max_batch_bytes >= 1),
    last_run_at TEXT,
    next_due_at TEXT NOT NULL,
    last_trim_id TEXT,
    last_outcome TEXT CHECK(last_outcome IS NULL OR last_outcome IN
        ('completed', 'failed', 'cancelled', 'paused')),
    pause_reason TEXT,
    last_report_json TEXT NOT NULL DEFAULT '{}'
        CHECK(length(last_report_json) BETWEEN 2 AND 8192),
    updated_at TEXT NOT NULL
) STRICT;

CREATE TABLE retention_policy_audit (
    channel_id TEXT NOT NULL,
    audit_id TEXT PRIMARY KEY CHECK(length(audit_id) = 36),
    actor TEXT NOT NULL CHECK(actor = 'local_operator'),
    action TEXT NOT NULL CHECK(action IN
        ('policy_enable', 'policy_update', 'policy_disable',
         'policy_run', 'policy_pause')),
    detail_json TEXT NOT NULL CHECK(length(detail_json) BETWEEN 2 AND 8192),
    created_at TEXT NOT NULL
) STRICT;

CREATE INDEX retention_policy_audit_by_channel
    ON retention_policy_audit(channel_id, created_at);
