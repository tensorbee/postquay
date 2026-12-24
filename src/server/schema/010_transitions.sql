-- Server schema 010 (F-035). Transfer previews, proposals, side-specific
-- consent, named project duties and the audited operator override.
--
-- A preview is an expiring, actor-bound plan. It stores the exact selected
-- items and their current revisions, so a later apply can refuse a plan whose
-- scope drifted (`stale_preview`). `body_digest` binds the preview to the
-- request that produced it; `consumed_at` makes one offer/request/override
-- preview create exactly one proposal. Accept, decline and cancel previews are
-- never consumed. `target_agent_id`, `include_coordinator`, `handover_ref`,
-- `reconcile_required` and `proposal_id` are the fields the apply route needs
-- without trusting a second caller-supplied payload. The preview expires after
-- 15 minutes (S6-R3).
--
-- A proposal is a durable, side-specific consent record. `state` starts at
-- `pending` for an offer or request and at `approved` for an operator override
-- (S6-R8: the operator approval is recorded and the incoming consent is still
-- required). Both sides are stored in `proposal_approvals`, one row per side,
-- so one party can never approve the other's side. Pending consent never moves
-- ownership or advances a revision; F-036 commits the transfer. A proposal
-- expires after 24 hours (S6-R3) and reads `expired` without a write; a later
-- mutating route marks it `expired`, appends one `proposal_closed` event and
-- writes receipts to the parties.
--
-- `proposal_items` carries the exact work, duty and coordinator items with the
-- revision observed when the proposal was created and the holder recorded at
-- that moment. The recorded holder fixes the outgoing consent side, so a party
-- that acquires the item later is never treated as the outgoing approver. A
-- coordinator item uses the channel ID as its item ID because a channel has at
-- most one coordinator.
--
-- `named_duties` gives release reviewer, build lead and similar duties their
-- own holder and revision. `name_key` is the NFC plus lowercase fold, and the
-- partial unique index makes the active name unique per channel. Retired duties
-- keep their row so a later story can preserve history.
--
-- `override_audit` is the operator-only record. `scope_json` carries the exact
-- scope and `reconcile_required`; the reason is bounded plaintext, readable to
-- administrators and never logged. The override creates an approved proposal
-- that still needs the incoming accept. No `handover_checkpoints` table is
-- added: the handover reference is a committed `status` message (S6-R1, S6-R8).
--
-- Server 011 remains unused.

CREATE TABLE transition_previews (
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    preview_id TEXT NOT NULL CHECK(length(preview_id) = 36),
    actor_agent_id TEXT REFERENCES channel_agents(agent_id),
    actor_account_id TEXT NOT NULL REFERENCES accounts(account_id),
    action TEXT NOT NULL CHECK(action IN
        ('offer', 'request', 'accept', 'decline', 'cancel', 'override')),
    body_digest TEXT NOT NULL CHECK(length(body_digest) = 64),
    items_json TEXT NOT NULL CHECK(length(items_json) BETWEEN 2 AND 16384),
    required_approvals_json TEXT NOT NULL
        CHECK(length(required_approvals_json) BETWEEN 2 AND 512),
    target_agent_id TEXT REFERENCES channel_agents(agent_id),
    include_coordinator INTEGER NOT NULL CHECK(include_coordinator IN (0, 1)),
    handover_ref TEXT CHECK(handover_ref IS NULL OR length(handover_ref) = 36),
    reconcile_required INTEGER NOT NULL CHECK(reconcile_required IN (0, 1)),
    proposal_id TEXT,
    created_at TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    consumed_at TEXT,
    PRIMARY KEY (channel_id, preview_id),
    FOREIGN KEY (channel_id, proposal_id)
        REFERENCES transfer_proposals(channel_id, proposal_id)
) STRICT;

CREATE INDEX transition_previews_by_actor
    ON transition_previews(channel_id, actor_account_id, created_at);
CREATE INDEX transition_previews_by_expiry
    ON transition_previews(expires_at);

CREATE TABLE transfer_proposals (
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    proposal_id TEXT NOT NULL CHECK(length(proposal_id) = 36),
    action TEXT NOT NULL CHECK(action IN ('offer', 'request', 'override')),
    created_by_agent_id TEXT REFERENCES channel_agents(agent_id),
    created_by_account_id TEXT NOT NULL REFERENCES accounts(account_id),
    target_agent_id TEXT NOT NULL REFERENCES channel_agents(agent_id),
    include_coordinator INTEGER NOT NULL CHECK(include_coordinator IN (0, 1)),
    handover_ref TEXT CHECK(handover_ref IS NULL OR length(handover_ref) = 36),
    reason TEXT CHECK(reason IS NULL OR length(reason) BETWEEN 1 AND 512),
    state TEXT NOT NULL CHECK(state IN
        ('pending', 'approved', 'declined', 'cancelled', 'expired', 'committed',
         'superseded')),
    override_id TEXT,
    created_at TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    resolved_at TEXT,
    PRIMARY KEY (channel_id, proposal_id),
    FOREIGN KEY (channel_id, override_id)
        REFERENCES override_audit(channel_id, override_id)
) STRICT;

CREATE INDEX transfer_proposals_by_channel
    ON transfer_proposals(channel_id, state, expires_at);
CREATE INDEX transfer_proposals_by_target
    ON transfer_proposals(channel_id, target_agent_id, state);

CREATE TABLE proposal_items (
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    proposal_id TEXT NOT NULL CHECK(length(proposal_id) = 36),
    item_kind TEXT NOT NULL CHECK(item_kind IN ('work', 'duty', 'coordinator')),
    item_id TEXT NOT NULL CHECK(length(item_id) = 36),
    expected_revision INTEGER NOT NULL CHECK(expected_revision >= 0),
    holder_agent_id TEXT REFERENCES channel_agents(agent_id),
    PRIMARY KEY (channel_id, proposal_id, item_kind, item_id),
    FOREIGN KEY (channel_id, proposal_id)
        REFERENCES transfer_proposals(channel_id, proposal_id)
) STRICT;

CREATE TABLE proposal_approvals (
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    proposal_id TEXT NOT NULL CHECK(length(proposal_id) = 36),
    side TEXT NOT NULL CHECK(side IN ('outgoing', 'incoming')),
    agent_id TEXT REFERENCES channel_agents(agent_id),
    account_id TEXT NOT NULL REFERENCES accounts(account_id),
    kind TEXT NOT NULL CHECK(kind IN ('self', 'override')),
    approved_at TEXT NOT NULL,
    PRIMARY KEY (channel_id, proposal_id, side),
    FOREIGN KEY (channel_id, proposal_id)
        REFERENCES transfer_proposals(channel_id, proposal_id)
) STRICT;

CREATE TABLE named_duties (
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    duty_id TEXT NOT NULL CHECK(length(duty_id) = 36),
    name TEXT NOT NULL CHECK(length(name) BETWEEN 1 AND 64),
    name_key TEXT NOT NULL CHECK(length(name_key) BETWEEN 1 AND 64),
    holder_agent_id TEXT REFERENCES channel_agents(agent_id),
    revision INTEGER NOT NULL CHECK(revision >= 1),
    state TEXT NOT NULL CHECK(state IN ('active', 'retired')),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (channel_id, duty_id)
) STRICT;

CREATE UNIQUE INDEX named_duties_unique_active
    ON named_duties(channel_id, name_key) WHERE state = 'active';
CREATE INDEX named_duties_by_channel
    ON named_duties(channel_id, state, name_key);

CREATE TABLE override_audit (
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    override_id TEXT NOT NULL CHECK(length(override_id) = 36),
    actor_account_id TEXT NOT NULL REFERENCES accounts(account_id),
    actor_agent_id TEXT REFERENCES channel_agents(agent_id),
    reason TEXT NOT NULL CHECK(length(reason) BETWEEN 1 AND 512),
    scope_json TEXT NOT NULL CHECK(length(scope_json) BETWEEN 2 AND 4096),
    preview_id TEXT NOT NULL CHECK(length(preview_id) = 36),
    proposal_id TEXT CHECK(proposal_id IS NULL OR length(proposal_id) = 36),
    created_at TEXT NOT NULL,
    PRIMARY KEY (channel_id, override_id),
    FOREIGN KEY (channel_id, preview_id)
        REFERENCES transition_previews(channel_id, preview_id),
    FOREIGN KEY (channel_id, proposal_id)
        REFERENCES transfer_proposals(channel_id, proposal_id)
) STRICT;

CREATE INDEX override_audit_by_channel
    ON override_audit(channel_id, created_at);
