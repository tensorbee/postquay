-- Server schema 29 (ARCH51-002). Persist `reconcile_required` directly on
-- `work_assignments` so `commit_leave` (single writer) and
-- `coordination_view_with` (WAL reader) read it in O(1) without scanning
-- append-only `work_transferred` event JSON payloads via `LIKE`.

ALTER TABLE work_assignments
    ADD COLUMN reconcile_required INTEGER NOT NULL DEFAULT 0
    CHECK(reconcile_required IN (0, 1));

WITH latest AS (
    SELECT e.channel_id,
           json_extract(item.value, '$.id') AS work_id,
           COALESCE(json_extract(e.payload, '$.reconcile_required'), 0) AS reconcile_required,
           ROW_NUMBER() OVER (
               PARTITION BY e.channel_id, json_extract(item.value, '$.id')
               ORDER BY e.seq DESC
           ) AS rn
    FROM events e
    JOIN json_each(e.payload, '$.items') AS item
    WHERE e.kind = 'work_transferred'
      AND json_extract(item.value, '$.kind') = 'work'
)
UPDATE work_assignments
SET reconcile_required = 1
WHERE EXISTS (
    SELECT 1 FROM latest
    WHERE latest.channel_id = work_assignments.channel_id
      AND latest.work_id = work_assignments.work_id
      AND latest.rn = 1
      AND latest.reconcile_required = 1
);
