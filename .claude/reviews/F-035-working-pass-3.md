# F-035 working review, pass 3 (DeepSeek microscope)

Reviewed: the working tree on `sprint/s06` over `9fa927e` (F-034), uncommitted, after the pass-2 findings were fixed. The story diff is 28 tracked files (+1857/−108 over `9fa927e`) plus the new files `src/server/schema/010_transitions.sql` (161 lines), `src/server/transitions.rs` (4104), `src/server/duties.rs` (588), `src/server/routes/transitions.rs` (316), `tests/server_transitions.rs` (1385) and `tests/transitions.rs` (596). The pass-3 delta is confined to `src/server/transitions.rs`, `src/server/schema/010_transitions.sql`, `tests/server_transitions.rs`, `docs/coordination.md`, `docs/system.md` and `docs/hld/16-development-backlog.md`. This pass did not edit any ledger, `AS_BUILT.md`, `docs/sprints/as-built/`, `.claude/plans/` or the earlier review files. Schema 010 is uncommitted, so the new `proposal_items.holder_agent_id` column was edited in place; server 011 and local 11 remain unused.

Scope: both pass-2 findings (accept revision binding and `handover_ref` scope), then every F-035 acceptance clause, S6-R1, S6-R3, S6-R6 and S6-R8, R1, plus stale state, concurrent writes, failed operations, crash recovery, redaction and unsupported platforms across the full diff.

## Findings fixed in this pass

1. **Medium (pass-2 finding 1): accepting a proposal never compared the proposal's expected revisions.** The accept preview rebuilt items from `load_proposal_items` and `reload_item`, keeping only the *current* revision, so `apply` compared the preview snapshot with itself and always matched; `proposal_outgoing` also derived the outgoing side from current holders. A work, duty or coordinator item that changed after proposal creation could therefore still be accepted, and a party that acquired an item later became its outgoing approver.
   Fix: `src/server/transitions.rs` now compares each item's current revision with `proposal_items.expected_revision` in the accept preview branch and again in `apply` for `accept`; a mismatch is 409 `stale_preview {reason:"revision_changed"}` and writes nothing. Decline and cancel skip that check, so they can still close a drifted proposal. `proposal_items` gained `holder_agent_id` (recorded at creation) and `proposal_outgoing` reads that recorded holder, so a party that acquired the item later is 403 `forbidden` rather than the outgoing approver. `mark_expired`, `party_authority` and the read view's `can_accept` use the same recorded holder.
   Tests: `an_accept_is_refused_when_a_bound_work_revision_changed` (apply and a fresh accept preview are both `stale_preview`; state stays `pending`, one approval), `an_accept_is_refused_when_the_role_revision_changed` (role revision advanced; the incoming accept is `stale_preview` and the new holder is `forbidden`), `a_holder_that_changed_after_creation_cannot_approve_the_outgoing_side` (new holder `forbidden`, recorded holder still accepts), `decline_still_closes_a_proposal_whose_revision_drifted`, and the integration `an_accept_is_refused_when_the_proposal_revision_changed`.
2. **Low (pass-2 finding 2): `handover_ref` accepted any committed `status` in the channel.** `is_committed_status` checked only `kind = 'status'`, so a status reply in an unrelated thread cleared the warning for a work transfer.
   Fix: `is_committed_status` now reads `parent_id` and `thread_id` and accepts a standalone status (`parent_id IS NULL`) or a status reply whose `thread_id` is one of the selected work IDs. The preview computes those IDs from the selected work items. A reply outside the selected work threads still adds `handover_missing`.
   Tests: `a_status_reference_must_be_standalone_or_in_a_selected_work_thread` (selected thread, one of several selected threads, unrelated thread, standalone) and the integration `a_status_reply_clears_the_handover_warning_only_in_a_selected_work_thread` (a real `status` reply posted through the messages route).

## Acceptance trace through the full diff

- **Server schema 010 and no local migration (S6-R1).** Schema 010 still adds `transition_previews`, `transfer_proposals`, `proposal_items`, `proposal_approvals`, `named_duties` and `override_audit`; `proposal_items` now carries `holder_agent_id` alongside `expected_revision`. `SCHEMA_VERSION` is 10, the schema-9 upgrade and the failed-10 rollback pass, and no server 011 or local migration is added.
- **Preview binding and expiry (S6-R3).** Previews remain actor-bound with the exact items and revisions, 15-minute expiry, `stale_preview` for unknown, expired, consumed or drifted plans, `successor_revoked`, `coordinator_vacant`, `predecessor_unavailable`, and `handover_missing` exactly for work or duty selections (S6-R8). The status scope now matches docs/system.md § Agent handling ("a standalone `status` message or a `status` reply in one selected work thread").
- **Consent and no ownership change.** Offer/request create one pending proposal and consume the preview; the initiating side is a `self` approval; accept derives the side from the target or the recorded outgoing holder; a revoked successor is refused for every accepting caller; a second accept sets `approved`. Accept now refuses a drifted scope before writing, while decline and cancel can still close it. Ownership, revisions and claims stay unchanged and no `work_transferred` event is appended.
- **Expiry and closure.** Reads derive `expired` without writing; a mutating route marks it `expired` with one `proposal_closed` event and receipts to the target and recorded outgoing holder. Decline and cancel set terminal states and preserve ownership.
- **Operator override (S6-R8).** Still admin-only, preview-bound, phrase-confirmed, audited with `scope_json`, refused inside an agent session, and its incoming side is still required. A work/duty override without `handover_ref` still needs `reconcile_required: true`.
- **Named duties.** Admin-only creation, NFC plus lowercase uniqueness, active-holder check, revision 1, and the bounded read entry.
- **Read route, client, daemon and CLI.** `pending_proposals`, `duties`, per-work `reconcile_required`, side-aware `can_offer`/`can_accept`, the four client calls, worker session/operation injection, deferred budget, local `unsupported`, and the operator-only CLI surfaces are unchanged by this pass.
- **Privacy, portability and R1.** No new free text is logged or exposed; the added column is an opaque agent ID. There is no environment-gated test hook in the production binary, and no platform-specific code.

## Issues found and fixed during this pass

- The pass-2 accept-binding gap and the status-scope gap above.
- **Self-review: an accept preview could still be created for a drifted proposal by the outgoing holder.** The revision check in the preview branch runs for every accepting caller (target or recorded outgoing), not only the target, so both sides see `stale_preview`. The role test exercises the incoming side; the unit and integration work tests exercise the apply path for both.
- **Self-review: decline could have been over-restricted.** The new expected-revision refusal is limited to `accept`; `decline_still_closes_a_proposal_whose_revision_drifted` proves a party can still close a drifted proposal and ownership is untouched.
- **Self-review: the recorded holder must not become stale itself.** Because the outgoing side now comes from `proposal_items`, `mark_expired` receipts, `party_authority`, `read_state` and `apply` all use one source of truth; no path re-derives it from current holders.

## Retests

Focused story tests:
- `cargo test --locked --bin postquay transitions::tests` — 19 passed, 0 failed.
- `cargo test --locked --bin postquay duties::tests` — 5 passed, 0 failed.
- `cargo test --locked --bin postquay migrate` — 38 passed, 0 failed.
- `cargo test --locked --test server_transitions` — 8 passed, 0 failed.
- `cargo test --locked --test server_coordination` — 3 passed, 0 failed.
- `cargo test --locked --test transitions` — 2 passed, 0 failed.
- `cargo test --locked --test backup` — 5 passed, 0 failed.

Regression and full gate:
- `cargo test --locked` — exit 0; 1001 test results passed, 0 failed across the unit and integration binaries (the main binary reports 787; the total includes nested Linux-gated acceptance runs).
- `cargo fmt --all -- --check` — clean.
- `cargo clippy --locked --all-targets -- -D warnings` — clean.
- `python3 scripts/verify.py` — exit 0 (ledger/skill checks, Python tests, fmt, native Clippy, build, all Rust tests and `git diff --check`).
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -q -- -D warnings` — exit 0.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 CC_aarch64_apple_darwin=aarch64-apple-darwin-clang AR_aarch64_apple_darwin=aarch64-apple-darwin-ar cargo clippy --locked --all-targets --target aarch64-apple-darwin -q -- -D warnings` — exit 0.
- Both cross targets are installed (`rustup target list --installed`).

## Platform limits and known limits

- Linux native tests, including the real-server/real-daemon acceptance inside a disposable Secret Service, are the evidence here. macOS ARM64 and Windows x64 are strict cross Clippy only; native lifecycle and coordination acceptance remains F-065. No real OIDC provider, real keyring, live channel or deployed infrastructure was contacted; all data is synthetic and disposable.
- Proposals remain non-committing: ownership, revisions and claims do not move until F-036, and F-035 appends no `work_transferred` event.
- The recorded outgoing holder relies on the invariant that every committed holder change advances the item revision (F-036 and the role routes do). If a future path ever changed a holder without advancing the revision, the recorded holder still prevents the new party from approving the outgoing side, but F-036's revision check is the final guard.
- The Linux remote acceptance test creates a duty and exercises worker preview/apply error paths; the two-agent consent path is covered by the server integration tests because creating a second remote agent needs an invitation flow with no CLI command.
- F-036–F-038, archive clearing, local-channel coordination, encryption and live-terminal consent display remain outside this story.

Verdict: clean
