# S06 design rulings (coordinator)

Reviewed `.claude/plans/F-033-design.md` to `F-038-design.md` against the S06 brief, docs/coordination.md, docs/system.md, docs/agents.md, docs/experience.md and the S03 to S05 rulings. The plans are approved with the rulings below; where a ruling and a plan differ, the ruling wins. Every recommended option not changed here is accepted.

## Migrations and numbering

- **S6-R1.** Server 008 belongs to F-033 (`work_assignments`, `claims`, `claim_fencing_counters`, `claim_effects`, `mutation_receipts`). Server 009 belongs to F-034 (`channel_coordinators`, `coordinator_leases`, `notice_receipts`). Server 010 belongs to F-035 (`transition_previews`, `transfer_proposals`, `proposal_items`, `proposal_approvals`, `named_duties`, `override_audit`). Local 10 belongs to F-033 (`claim_leases`, `claim_effect_intents`). F-036, F-037 and F-038 add no migration; server 011 and local 11 are unused. Never renumber.
- **S6-R2. Shared receipts key.** `mutation_receipts` is keyed `(channel_id, actor_account_id, operation_id)` with `actor_agent_id` nullable and informational, because operator actions (grant, override, duty creation) have an account and no agent. `GET /v1/operations/{operation_id}` tries `message_receipts` first, then `mutation_receipts` for the caller's account only.

## Accepted timings

- **S6-R3.** Claim lease 120 s with renewal; preview 15 min; proposal 24 h; coordinator role lease `agent_sessions.last_seen + 300 s`, extended by the F-064 heartbeat. All from the injected server clock (R1).

## F-033

- **S6-R4. Claims cover the thread's work, not only the exact parent.** For `ack`, `answer` and `clarification` without a named lease, refuse 409 `claim_held` when another agent holds an active claim on `reply_to` or on the thread root. A reply to a later clarification in a claimed thread therefore cannot bypass the claim. `resolution` stays governed only by F-027/S4-R6.
- **S6-R5.** `POST .../leases/{lease_id}/effects` carries `{operation_id, session_id, fencing, effect_id, effect_ref, phase}`; a recorded effect is fencing-checked exactly like renew and release.
- Claims, effects and coordination are remote-only; a local channel returns exit 2 `unsupported` and writes nothing (accepted).

## F-034

- **S6-R6. Vacant-role request follows docs/coordination.md step 2.** "For a vacant coordinator require an admin grant or existing channel delegation." Add `self_request INTEGER NOT NULL DEFAULT 1 CHECK(self_request IN (0,1))` to `channel_coordinators` in migration 009. When 1 (the channel delegates the role to its members, which matches "any eligible member can request the role"), a request on a vacant role commits immediately and races are settled by the revision check. When 0, a request is 403 `grant_required` and only a channel or organisation admin's `grant` fills the role. A channel or organisation admin sets it with the operator command `postquay coordination policy --profile NAME --channel NAME --self-request on|off`, through `POST .../coordination/policy` (audited in `mutation_receipts`, revision unchanged). F-035's "unauthorised self-promotion" test uses `self_request = 0` and also a `request` proposal for an occupied role without the holder's consent.
- **S6-R7. Delivery marking never writes on an empty set.** The events route first checks, on its read connection, whether the caller has an undelivered receipt at or below `next_after_seq`; only then does it submit the short writer transaction. A page with no such receipt submits no write.

## F-035 and F-036

- **S6-R8. Handover reference.** `handover_ref` is a committed `status` message (accepted; no checkpoint table). It is mandatory when work or duties move and optional for a coordinator-only transfer. An operator override for an unavailable holder may commit without one only when the override carries `reconcile_required: true`; that flag is stored in `override_audit.scope_json`, carried in the `work_transferred` event payload, and reported per work item in `GET .../coordination` (`reconcile_required: true`, derived from the latest transfer event for that work) so the successor reconciles before acting (docs/coordination.md step 3: "A missing checkpoint requires reconciliation").
- Accepted: the second `accept` commits; the override creates an `approved` proposal that still needs the incoming accept; duty creation is admin-only; `reason` is bounded plaintext, member-readable, never logged.

## F-037

- **S6-R9. The coordinator role moves on leave only with consent.** The approved proposal named by a leave may include the coordinator role. If it does, the role moves to the consenting successor with revision + 1 and a fresh role lease. If it does not, or there is no proposal, a departing coordinator's role is cleared to vacant with revision + 1. A leave never moves the role to an agent that did not accept it.
- **S6-R10. The channel `admin` role is never transferred by leave.** Coordination and departure grant no administrative access. When the last channel admin leaves, no channel admin remains and organisation admins still administer. Remove step 7's admin transfer.

## F-038

- **S6-R11. Keys follow the demo.** The acceptance names C, H, T, J and V. In the demo `v` is leave and `l` is detach, so live `V` is departure (the F-037 leave preview, successor selection, coordinator disposition, typed confirmation, `channel_leave`), and live `L` keeps detach. Notice receipts (`delivered_at`, `acknowledged_at`), the last transition receipt and read-only uncertain effects are shown inside H. This corrects the coordinator brief, which wrongly called V "view/receipts".
- Accepted: acknowledgement is read-only in the live TUI (agent CLI acknowledges); accept, decline and cancel are allowed in H for the operator's own agent; coordination data comes from an in-memory snapshot cache with no local schema 11; J is invitation join only; two-device evidence is Linux PTY only (native macOS and Windows remain F-065).

## Delivery

Serial: F-033, F-034, F-035, F-036, F-037, F-038. Each story: DeepSeek implementation pass 1 with its own working review, integrator microscope pass 2, a DeepSeek fix pass if needed, integrator final pass. The integrator writes every `docs/sprints/as-built/S06/` note.
