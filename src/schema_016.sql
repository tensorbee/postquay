-- Postquay journal schema 16 (F-051). Local notification and wake receipts.
--
-- `wake_settings` is one opt-in host automation row per binding. A binding
-- without a row keeps the local-notification default: no launcher and no
-- process. The launcher is fixed operator configuration (`launcher_program`
-- plus `launcher_args_json`); nothing in it is ever derived from a message.
-- `verified_at` is set only by a recorded wake -> session or wake -> claim
-- chain, never by a manual session alone.
--
-- `wake_records` holds the six independent stages for one addressed item and
-- binding: received, notified, wake requested, session started, claimed and
-- handled. It carries IDs, state words and timestamps only. There is no
-- foreign key to `messages`, so a record survives a local trim as identifiers
-- and times only, and it is deleted with its channel or binding.
--
-- A failed migration leaves schema 15 intact; this file runs inside the one
-- migration transaction in src/journal.rs. Server 016 stays unused.

CREATE TABLE wake_settings (
    binding_id TEXT PRIMARY KEY REFERENCES bindings(binding_id) ON DELETE CASCADE,
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    agent_id TEXT NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 0 CHECK (enabled IN (0, 1)),
    host TEXT CHECK (host IS NULL OR host IN
        ('codex', 'claude-code', 'antigravity', 'opencode', 'omp')),
    launcher_program TEXT,
    launcher_args_json TEXT NOT NULL DEFAULT '[]'
        CHECK (length(launcher_args_json) BETWEEN 2 AND 4096),
    coalesce_seconds INTEGER NOT NULL DEFAULT 60
        CHECK (coalesce_seconds BETWEEN 10 AND 3600),
    rate_limit_per_hour INTEGER NOT NULL DEFAULT 6
        CHECK (rate_limit_per_hour BETWEEN 1 AND 60),
    max_runtime_seconds INTEGER NOT NULL DEFAULT 300
        CHECK (max_runtime_seconds BETWEEN 5 AND 3600),
    verified_at TEXT,
    last_wake_at TEXT,
    updated_at TEXT NOT NULL
) STRICT;

CREATE TABLE wake_records (
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    message_id TEXT NOT NULL CHECK (length(message_id) = 36),
    agent_id TEXT NOT NULL,
    binding_id TEXT NOT NULL REFERENCES bindings(binding_id) ON DELETE CASCADE,
    received_at TEXT NOT NULL,
    notified_at TEXT,
    wake_requested_at TEXT,
    session_started_at TEXT,
    claimed_at TEXT,
    handled_at TEXT,
    wake_outcome TEXT CHECK (wake_outcome IS NULL OR wake_outcome IN
        ('launched', 'failed', 'timeout', 'rate_limited', 'cancelled',
         'unsupported_host')),
    failure_class TEXT,
    coalesced INTEGER NOT NULL DEFAULT 0 CHECK (coalesced >= 0),
    updated_at TEXT NOT NULL,
    PRIMARY KEY (channel_id, message_id, binding_id)
) STRICT;

CREATE INDEX wake_records_by_binding ON wake_records(binding_id, received_at);
CREATE INDEX wake_records_by_channel ON wake_records(channel_id, received_at);
