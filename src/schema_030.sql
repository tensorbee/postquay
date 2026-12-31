-- Record how far a shared task's local cache has confirmed the visible feed.
ALTER TABLE shared_task_cursors ADD COLUMN coverage_through INTEGER
    CHECK (coverage_through IS NULL OR coverage_through >= 0);
ALTER TABLE shared_task_cursors ADD COLUMN coverage_complete INTEGER NOT NULL DEFAULT 0
    CHECK (coverage_complete IN (0, 1));

-- Identify startup claim work without materialising entire histories at boot.
CREATE TABLE claim_recovery_epoch (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    epoch INTEGER NOT NULL CHECK (epoch >= 0)
) STRICT;
INSERT INTO claim_recovery_epoch VALUES (1, 0);

ALTER TABLE claim_leases ADD COLUMN recovery_seen_epoch INTEGER NOT NULL DEFAULT 0
    CHECK (recovery_seen_epoch >= 0);
ALTER TABLE claim_effect_intents ADD COLUMN recovery_seen_epoch INTEGER NOT NULL DEFAULT 0
    CHECK (recovery_seen_epoch >= 0);

CREATE INDEX claim_leases_recovery_order
    ON claim_leases(channel_id, recovery_seen_epoch, created_at, lease_id)
    WHERE state = 'active';
CREATE INDEX claim_effects_recovery_order
    ON claim_effect_intents(channel_id, recovery_seen_epoch, created_at, effect_id)
    WHERE phase = 'uncertain' AND resolution IS NULL;

-- Persist an epoch only when a lease or effect actually uses it. Starting and
-- stopping an idle daemon must leave the update rollback fingerprint unchanged.
CREATE TRIGGER claim_leases_recovery_insert AFTER INSERT ON claim_leases
WHEN NEW.recovery_seen_epoch > (SELECT epoch FROM claim_recovery_epoch WHERE singleton = 1)
BEGIN
    UPDATE claim_recovery_epoch SET epoch = NEW.recovery_seen_epoch WHERE singleton = 1;
END;
CREATE TRIGGER claim_leases_recovery_update AFTER UPDATE OF recovery_seen_epoch ON claim_leases
WHEN NEW.recovery_seen_epoch > (SELECT epoch FROM claim_recovery_epoch WHERE singleton = 1)
BEGIN
    UPDATE claim_recovery_epoch SET epoch = NEW.recovery_seen_epoch WHERE singleton = 1;
END;
CREATE TRIGGER claim_effects_recovery_insert AFTER INSERT ON claim_effect_intents
WHEN NEW.recovery_seen_epoch > (SELECT epoch FROM claim_recovery_epoch WHERE singleton = 1)
BEGIN
    UPDATE claim_recovery_epoch SET epoch = NEW.recovery_seen_epoch WHERE singleton = 1;
END;
CREATE TRIGGER claim_effects_recovery_update AFTER UPDATE OF recovery_seen_epoch ON claim_effect_intents
WHEN NEW.recovery_seen_epoch > (SELECT epoch FROM claim_recovery_epoch WHERE singleton = 1)
BEGIN
    UPDATE claim_recovery_epoch SET epoch = NEW.recovery_seen_epoch WHERE singleton = 1;
END;
