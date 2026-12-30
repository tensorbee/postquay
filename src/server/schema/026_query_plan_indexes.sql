-- Server schema 026 (ARCH48-001, ARCH48-002, ARCH48-003). Indexes for
-- per-account active channel listing/streaming, device-scoped active claim
-- and coordinator-lease revocation, and bounded approval expiry pruning.

CREATE INDEX channel_memberships_active_by_account
    ON channel_memberships (account_id, channel_id)
    WHERE state = 'active';

CREATE INDEX claims_active_by_device
    ON claims (device_id)
    WHERE state = 'active';

CREATE INDEX coordinator_leases_active_by_device
    ON coordinator_leases (device_id)
    WHERE state = 'active';

CREATE INDEX approvals_by_expiry
    ON approvals (expires_at);
