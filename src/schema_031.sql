-- The same pass projection is used by the local and shared review journals.
ALTER TABLE review_passes ADD COLUMN carried_findings_json TEXT NOT NULL DEFAULT '[]'
    CHECK (json_valid(carried_findings_json) AND json_type(carried_findings_json) = 'array'
        AND json_array_length(carried_findings_json) <= 16);

CREATE INDEX review_findings_by_pass
    ON review_findings(channel_id, review_id, opened_pass, finding_id);
CREATE INDEX review_findings_outstanding
    ON review_findings(channel_id, review_id, finding_id)
    WHERE state IN ('open', 'awaiting_verification');
CREATE INDEX review_events_by_assessment
    ON review_events(channel_id, review_id, json_extract(event_json, '$.finding_id'), pass, event_order)
    WHERE event_kind = 'assessment';

CREATE INDEX review_threads_requester_seek ON review_threads(channel_id, requester_id, review_id);
CREATE INDEX review_threads_reviewer_seek ON review_threads(channel_id, reviewer_id, review_id);

-- Prior writers allowed at most sixteen findings in the whole thread. An older
-- finding belongs to a later pass if it was open when that pass began or if
-- that pass already recorded evidence about it.
UPDATE review_passes AS p
SET carried_findings_json = (
    SELECT json_group_array(f.finding_id)
    FROM review_findings f
    WHERE f.channel_id = p.channel_id AND f.review_id = p.review_id AND f.opened_pass < p.pass
      AND (
        COALESCE((SELECT json_extract(e.event_json, '$.state') FROM review_events e
            WHERE e.channel_id = f.channel_id AND e.review_id = f.review_id
              AND e.event_kind = 'assessment' AND e.pass < p.pass
              AND json_extract(e.event_json, '$.finding_id') = f.finding_id
            ORDER BY e.pass DESC, e.event_order DESC LIMIT 1), 'open') = 'open'
        OR EXISTS (SELECT 1 FROM review_events e
            WHERE e.channel_id = f.channel_id AND e.review_id = f.review_id
              AND e.event_kind = 'assessment' AND e.pass = p.pass
              AND json_extract(e.event_json, '$.finding_id') = f.finding_id)
      )
);
