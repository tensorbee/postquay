-- Partial indexes on `claim_effects` and `claims` for single-writer hot paths
-- (`promote_effects_on_lease_end`, `revoke_claims_for_agent`,
-- `unreconciled_effect_of_agent`, `end_claims_of_closed_sessions`, retention
-- `retire_batch`/`counts`/`ChannelStamp`) and bounded `coordination_view_with`
-- unsettled-effect reads without channel-wide scans or temp B-tree sorts
-- (ARCH56-001, ARCH56-002).

CREATE INDEX IF NOT EXISTS claim_effects_open_by_lease
    ON claim_effects(channel_id, lease_id)
    WHERE phase IN ('intent', 'started');

CREATE INDEX IF NOT EXISTS claim_effects_open_by_holder
    ON claim_effects(channel_id, holder_agent_id)
    WHERE phase IN ('intent', 'started');

CREATE INDEX IF NOT EXISTS claim_effects_unsettled_by_channel
    ON claim_effects(channel_id, created_at, effect_id)
    WHERE resolution IS NULL AND phase IN ('intent', 'started', 'uncertain');

CREATE INDEX IF NOT EXISTS claim_effects_unsettled_by_holder
    ON claim_effects(channel_id, holder_agent_id, created_at, effect_id)
    WHERE resolution IS NULL AND phase IN ('intent', 'started', 'uncertain');

CREATE INDEX IF NOT EXISTS claims_active_by_holder
    ON claims(channel_id, holder_agent_id, granted_at, lease_id)
    WHERE state = 'active';

CREATE INDEX IF NOT EXISTS claims_active_by_session
    ON claims(session_id)
    WHERE state = 'active';
