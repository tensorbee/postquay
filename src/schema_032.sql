-- Preserve the approved share when private task memory changes before a retry.
ALTER TABLE task_publications ADD COLUMN preview_digest TEXT;
ALTER TABLE task_publications ADD COLUMN source_binding_id TEXT;
