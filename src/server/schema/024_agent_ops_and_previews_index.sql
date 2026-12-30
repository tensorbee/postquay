-- Server schema 24: bound org-admin agent rename/assign legacy replay lookups
-- (3SM44-002), open transition_previews lookups, and unresolved uncertain
-- claim_effects lookups during retention previews and trim batches (ARCH44-002).
CREATE INDEX events_agent_ops
    ON events(channel_id, kind, seq)
    WHERE kind IN ('agent_renamed', 'agent_assigned');

CREATE INDEX transition_previews_open
    ON transition_previews(channel_id, expires_at)
    WHERE consumed_at IS NULL;

CREATE INDEX claim_effects_uncertain_open
    ON claim_effects(channel_id, message_id)
    WHERE phase = 'uncertain' AND resolution IS NULL;
