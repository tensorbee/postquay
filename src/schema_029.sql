-- Review projections may be replayed independently of ordinary message reads.
CREATE TABLE review_threads (
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    review_id TEXT NOT NULL,
    requester_id TEXT NOT NULL,
    reviewer_id TEXT NOT NULL,
    active_pass INTEGER NOT NULL CHECK (active_pass > 0),
    visibility_seq INTEGER NOT NULL CHECK (visibility_seq > 0),
    task_id TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (channel_id, review_id)
) STRICT;

CREATE INDEX review_threads_requester ON review_threads(channel_id, requester_id, updated_at DESC, review_id);
CREATE INDEX review_threads_reviewer ON review_threads(channel_id, reviewer_id, updated_at DESC, review_id);

CREATE TABLE review_passes (
    channel_id TEXT NOT NULL,
    review_id TEXT NOT NULL,
    pass INTEGER NOT NULL CHECK (pass > 0),
    target_json TEXT NOT NULL,
    verdict_json TEXT,
    request_operation_id TEXT NOT NULL,
    thread_id TEXT,
    created_at TEXT NOT NULL,
    PRIMARY KEY (channel_id, review_id, pass),
    FOREIGN KEY (channel_id, review_id) REFERENCES review_threads(channel_id, review_id) ON DELETE CASCADE
) STRICT;

CREATE TABLE review_findings (
    channel_id TEXT NOT NULL,
    review_id TEXT NOT NULL,
    finding_id TEXT NOT NULL,
    opened_pass INTEGER NOT NULL,
    actor_json TEXT NOT NULL,
    details_json TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('open', 'awaiting_verification', 'verified', 'waived')),
    PRIMARY KEY (channel_id, review_id, finding_id),
    FOREIGN KEY (channel_id, review_id, opened_pass) REFERENCES review_passes(channel_id, review_id, pass) ON DELETE CASCADE
) STRICT;

CREATE TABLE review_events (
    event_order INTEGER PRIMARY KEY AUTOINCREMENT,
    channel_id TEXT NOT NULL,
    review_id TEXT NOT NULL,
    pass INTEGER NOT NULL CHECK (pass > 0),
    operation_id TEXT NOT NULL,
    actor_json TEXT NOT NULL,
    event_kind TEXT NOT NULL,
    event_json TEXT NOT NULL,
    recorded_at TEXT NOT NULL,
    FOREIGN KEY (channel_id, review_id, pass) REFERENCES review_passes(channel_id, review_id, pass) ON DELETE CASCADE
) STRICT;

CREATE INDEX review_events_by_pass ON review_events(channel_id, review_id, pass, event_order);

CREATE TABLE review_receipts (
    channel_id TEXT NOT NULL,
    review_id TEXT NOT NULL,
    operation_id TEXT NOT NULL,
    actor_id TEXT NOT NULL,
    device_id TEXT NOT NULL,
    request_digest TEXT NOT NULL,
    receipt_json TEXT NOT NULL,
    PRIMARY KEY (channel_id, operation_id),
    FOREIGN KEY (channel_id, review_id) REFERENCES review_threads(channel_id, review_id) ON DELETE CASCADE
) STRICT;
