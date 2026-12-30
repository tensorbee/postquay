-- Postquay journal schema 22 (ARCH58-001). Indexes only. The service looks for
-- the leases that are still active every 30 seconds, and for the open effects of
-- a lease each time one ends. Finished rows stay in both tables, so without
-- these each look read all of them. The indexes hold only the open rows.
CREATE INDEX claim_leases_active
    ON claim_leases(created_at, lease_id) WHERE state = 'active';
CREATE INDEX claim_effects_open_by_lease
    ON claim_effect_intents(lease_id)
    WHERE phase IN ('intent','started') AND resolution IS NULL;
CREATE INDEX claim_effects_uncertain
    ON claim_effect_intents(channel_id, message_id, created_at, effect_id)
    WHERE phase = 'uncertain' AND resolution IS NULL;
