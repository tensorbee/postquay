-- Server schema 015 (F-048). Retention controls and automation.
--
-- `retention_policies` is the per-channel, revocable standing policy for
-- unattended server cleanup. There is at most one policy per channel, and a
-- channel row deletion (a purge) removes it through the foreign key. The
-- grantor is recorded so every run can re-check the same human administrator
-- (S8-R4). Defaults when the row is absent are: disabled, a ninety-day minimum
-- age, a hundred-thread and 512 MiB batch bound, a weekly interval and a
-- thirty-day expiry from the grant time. The scheduler only reads rows that
-- are enabled, unrevoked, unpaused and due.
--
-- `last_report_json` is the content-free report of the last job. It carries
-- counts, IDs, state words and timestamps only and is bounded to 8192 bytes,
-- exactly like `trim_jobs.report_json`. `pause_reason` is one of the documented
-- state words (`volume_exceeded`, `grant_expired`, `operator_revoked`,
-- `legal_hold`, `run_failed`); a paused policy never resumes without an
-- administrator update or a new grant. An archived or purging channel is
-- skipped and its slot advanced rather than paused.
--
-- Audit rows use the F-044 `retention_audit` table with the reserved
-- `policy_grant`, `policy_update`, `policy_revoke`, `policy_run` and
-- `policy_pause` actions. This migration adds no trigger: a grant, update or
-- revoke writes the row inside its own one immediate transaction.
--
-- A failed 015 leaves schema 14 intact; this file runs inside the one migration
-- transaction in src/server/migrate.rs. Server 016 stays unused.

CREATE TABLE retention_policies (
    channel_id TEXT PRIMARY KEY REFERENCES channels(channel_id) ON DELETE CASCADE,
    org_id TEXT NOT NULL REFERENCES organisations(org_id),
    enabled INTEGER NOT NULL CHECK(enabled IN (0, 1)),
    min_age_seconds INTEGER NOT NULL CHECK(min_age_seconds >= 86400),
    max_batch_threads INTEGER NOT NULL CHECK(max_batch_threads >= 1),
    max_batch_bytes INTEGER NOT NULL CHECK(max_batch_bytes >= 1),
    interval_seconds INTEGER NOT NULL CHECK(interval_seconds >= 3600),
    granted_by_account_id TEXT NOT NULL REFERENCES accounts(account_id),
    granted_at TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    revoked_at TEXT,
    revoked_by_account_id TEXT REFERENCES accounts(account_id),
    last_run_at TEXT,
    next_due_at TEXT NOT NULL,
    last_job_id TEXT,
    last_outcome TEXT CHECK(last_outcome IS NULL OR last_outcome IN
        ('completed', 'failed', 'cancelled', 'paused')),
    pause_reason TEXT,
    last_report_json TEXT NOT NULL DEFAULT '{}'
        CHECK(length(last_report_json) BETWEEN 2 AND 8192),
    updated_at TEXT NOT NULL
) STRICT;

CREATE INDEX retention_policies_by_due
    ON retention_policies(enabled, next_due_at);
CREATE INDEX retention_policies_by_org
    ON retention_policies(org_id, channel_id);
