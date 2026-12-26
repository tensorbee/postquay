-- Postquay journal schema 19 (F-056). Cutover and rollback rehearsal state.
--
-- `legacy_cutovers` is one persisted cutover state machine per local channel:
-- planned -> frozen -> delta_imported -> parity_ok -> active, plus
-- rolled_back. Every transition is a compare-and-set on `state`. The row
-- carries content-free timestamps, watermark counts and digests, the batch
-- that imported the delta, the parity report, the rollback export directory
-- and its report, and the rollback reason. It never carries a body, subject,
-- attachment name or absolute message path; `share_root` is the canonical
-- read-only source root and `role_map_json` the two local agent names.
--
-- `legacy_quarantine` records one unrepresentable item for the operator's
-- decision: the item ID, its kind, one of the documented reasons, a bounded
-- content-free detail object and the recording time. It never carries a body,
-- subject, name or path.
--
-- A failed migration leaves schema 18 intact; this file runs inside the one
-- migration transaction in src/journal.rs. Server 001-015 and local 001-018
-- stay byte-identical (S10-R1).

CREATE TABLE legacy_cutovers (
    cutover_id TEXT PRIMARY KEY CHECK(length(cutover_id) = 36),
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    legacy_channel_id TEXT NOT NULL CHECK(length(legacy_channel_id) = 36),
    share_root TEXT NOT NULL,
    role TEXT NOT NULL CHECK(role IN ('OWNER','INFRA')),
    role_map_json TEXT NOT NULL CHECK(length(role_map_json) BETWEEN 2 AND 4096),
    state TEXT NOT NULL CHECK(state IN ('planned','frozen','delta_imported','parity_ok','active','rolled_back')),
    plan_at TEXT NOT NULL,
    plan_message_count INTEGER NOT NULL CHECK(plan_message_count >= 0),
    plan_ordered_digest TEXT NOT NULL CHECK(length(plan_ordered_digest) = 64),
    freeze_at TEXT,
    freeze_message_count INTEGER CHECK(freeze_message_count >= 0),
    freeze_ordered_digest TEXT CHECK(freeze_ordered_digest IS NULL OR length(freeze_ordered_digest) = 64),
    delta_batch_id TEXT REFERENCES legacy_import_batches(batch_id) ON DELETE RESTRICT,
    parity_at TEXT,
    parity_report_json TEXT CHECK(parity_report_json IS NULL OR length(parity_report_json) BETWEEN 2 AND 8192),
    activated_at TEXT,
    rolled_back_at TEXT,
    rollback_export_dir TEXT,
    rollback_report_json TEXT CHECK(rollback_report_json IS NULL OR length(rollback_report_json) BETWEEN 2 AND 8192),
    rollback_reason TEXT,
    updated_at TEXT NOT NULL
) STRICT;

CREATE UNIQUE INDEX legacy_cutover_one_open
    ON legacy_cutovers(channel_id) WHERE state <> 'rolled_back';

CREATE TABLE legacy_quarantine (
    cutover_id TEXT NOT NULL REFERENCES legacy_cutovers(cutover_id) ON DELETE CASCADE,
    item_id TEXT NOT NULL CHECK(length(item_id) = 36),
    item_kind TEXT NOT NULL,
    reason TEXT NOT NULL CHECK(reason IN ('unmapped_sender','unrepresentable_kind','unrepresentable_event','id_collision','missing_parent','outside_thread')),
    detail_json TEXT CHECK(detail_json IS NULL OR length(detail_json) BETWEEN 2 AND 4096),
    recorded_at TEXT NOT NULL,
    PRIMARY KEY (cutover_id, item_id, reason)
) STRICT;
