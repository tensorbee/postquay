# F-023 working review, pass 1 (owner)

Reviewer: deepseek (owner). Reviewed: `sprint/s04` at `ac545cc` plus the uncommitted F-023 working-tree diff. No commit, merge or deploy was performed.

## Scope

F-023 "Atomic publish and durable receipts" on branch `sprint/s04`. Binding design: `.claude/plans/F-023-design.md`; rulings S4-R1 (bounded retry), S4-R7 (no encryption), S4-R8 (fixed migration numbers) and S4-R9. The diff adds server schema 006 and message routes, local schema 5, remote client send/reply/receipt with uncertain-send recovery, worker-owned server sessions (the S03 gap), deferred-command budgets, exit 7 `uncertain_outcome`, and documentation. Server schema 006 and local schema 5 were not renumbered.

Files in the reviewed diff:

- New: `src/server/schema/006_messages.sql`, `src/server/messages.rs`, `src/server/routes/messages.rs`, `src/schema_005.sql`, `tests/server_messages.rs`.
- Modified server: `src/server/migrate.rs`, `src/server/db.rs`, `src/server/http.rs`, `src/server/error.rs`, `src/server/mod.rs`, `src/server/routes/mod.rs`.
- Modified client/service: `src/client/http.rs`, `src/workers.rs`, `src/service.rs`, `src/messages.rs`, `src/bindings.rs`, `src/journal.rs`, `src/domain.rs`, `src/cli.rs`.
- Modified tests: `tests/auth.rs`, `tests/journal_schema.rs`, `tests/profiles.rs`, `tests/server.rs`, `tests/service.rs`, `tests/session.rs`, `tests/support/server.rs`.
- Modified docs: `README.md`, `docs/system.md`, `docs/digitalocean.md`, `docs/agents.md`, `docs/experience.md`, `docs/retention.md`.

`docs/sprints/BACKLOG.md` and `docs/sprints/CURRENT_SPRINT.md` were already modified before this work and are not part of the F-023 diff.

## Issues found and fixed during the pass

1. **Remote publish targeted the local channel ID.** `submit_publish` passed `staged.channel_id` (the local journal UUID) to `PublishRequest`, so the worker posted to `/v1/channels/<local-id>/messages` and the real server returned the uniform 404. Fixed to send `staged.remote_channel_id` to the worker while `DeferredKind::Publish` keeps the local ID for outbox updates. Caught by the real-binary `profiles_and_channels_end_to_end` flow.
2. **Dispatch result mixing.** `dispatch_async` mixed `(Envelope, bool)` and `DispatchResult` in the new arms. Fixed with a `pending_result` slot and a `DispatchResult::ReplyThenBackground` arm for the synchronous dispatcher.
3. **Cross-target dead code.** The Linux-only remote-send daemon tests left `seed_remote_channel`, `PublishingRemote`, `DroppingRemote` and `outbox_row` unconstructed on macOS, failing strict Clippy. Gated the helpers with `#[cfg(target_os = "linux")]`; the Windows and macOS cross-target Clippy runs now pass.
4. **Reply assertion mismatch.** A remote reply has no local `messages` row until the event arrives, so `parent_id` is null in the receipt response. Corrected the end-to-end assertion to check `operation_id`, `state`, `remote_seq` and a UUID `message_id`.
5. **Stopped ops channel.** The profile flow had stopped the joined channel under ops before the reply. The test now starts it again before the session-bound reply, matching the documented `channel_stopped` guard.

## Retests

- `cargo fmt --check`: pass.
- `cargo clippy --locked --all-targets -- -D warnings`: pass.
- `cargo test --locked --tests`: 531 test runs passed, 0 failed, 0 ignored (403 unit tests in `src/main.rs` plus 128 integration tests across 16 binaries).
- `python3 scripts/verify.py`: exit 0.
- Strict Clippy `--target x86_64-pc-windows-gnu` with the Zig wrappers and `LIBSQLITE3_SYS_USE_PKG_CONFIG=1`: pass.
- Strict Clippy `--target aarch64-apple-darwin` with `CC_aarch64_apple_darwin=aarch64-apple-darwin-clang` and `AR_aarch64_apple_darwin=aarch64-apple-darwin-ar`: pass.

## Evidence

- **Server migration:** `src/server/migrate.rs` tests cover upgrade from a real version-5 database to 6, a failed 6 leaving 5 intact, refusal of an incomplete 6 and a newer version, and a maximal plaintext message plus the immutability triggers. Readiness assertions in `tests/server.rs`, `tests/auth.rs` and `tests/support/server.rs` expect `schema_version: 6`.
- **Atomic publish and replay:** `src/server/messages.rs` has ten in-process writer tests (membership, generation, archived channel, closed session, cross-tenant 404 parity, invalid recipient/parent, digest conflict, receipt replay after a generation change, failed append writes nothing). `tests/server_messages.rs` runs four real-binary tests: create/publish/replay/conflict/sender-scoped receipt/404 parity/thread derivation/event count/body redaction, specific refusals writing nothing, maximal 65 536-byte body with 512-character subject under the 128 KiB cap, and restart survival. `tests/server.rs::serve_enforces_the_request_body_limit` now sends 140 000 bytes and expects 413.
- **Local schema 5:** `src/journal.rs` tests cover upgrade from a real schema-4 journal, a failed 5 rollback and incomplete-journal refusal; `tests/journal_schema.rs` asserts schema 5 and refuses 6.
- **Uncertain send (S4-R1):** `src/workers.rs` tests prove a dropped publish response is settled by the receipt without a re-post, a missing receipt re-posts the identical request exactly once, and two exhausted re-posts stay `Uncertain` after three POSTs and one receipt lookup with no new operation ID. `src/service.rs` daemon tests prove a remote send defers, marks the outbox `accepted` with `remote_seq`, and that an exhausted send records `uncertain` and exits 7.
- **End-to-end:** `tests/profiles.rs::profiles_and_channels_end_to_end` now sends a remote question, reads its receipt, answers from the joined agent, and asserts the worker-created session appears in the server roster with tool `postquay`, a non-empty hostname/session and `active` status. `tests/session.rs` proves a local send still commits synchronously with `state: accepted`, a UUID `message_id`, null `remote_seq` and a stable receipt.
- **Exit codes:** `src/domain.rs` and `src/cli.rs` unit tests cover `uncertain_outcome` 7 and `channel_not_open`/`invalid_recipient`/`invalid_parent`/`message_too_large`/`invalid_payload` 2.
- **Plaintext storage:** schema 006 contains no key file, `channel_keys` table or crypto module; the migration test stores a maximal plaintext body and subject.

## Acceptance demonstration

- "Return the same ID for the same bytes and reject mismatched content": `tests/server_messages.rs::publish_replay_conflict_receipt_and_single_commit` proves a byte-identical replay is 200 with the original `message_id`/`seq` and `replayed: true`, and a changed body is 409 `operation_conflict` with no second row, one event and one receipt.
- "Drop the first response, then show the second attempt or the receipt lookup returns the original `message_id` and `seq`": the daemon tests inject a `RemoteApi` that fails after the commit point; `DroppedThenReceipt` settles via the receipt with the original IDs and `DroppedThenReplay` re-posts the identical request and gets the original IDs. This exercises the production worker path at the transport seam; the literal real-`serve`-behind-a-TCP-proxy harness described in the plan was not built, so the cross-check against a real server is the separate replay test rather than a single proxy run.

## Platform limits

- Linux native: full process, session, profile, server and daemon evidence as listed above.
- macOS ARM64 and Windows x64: static strict-Clippy only with the Zig cross toolchains; no native lifecycle, session, profile or server acceptance was run. Tracked in F-065.
- The real-binary profile test runs only inside a disposable `dbus-run-session` with a temporary `gnome-keyring-daemon`; it prints `SKIPPED: no disposable Secret Service` when absent. It never touches the developer keyring.
- No live channel, deployment, TLS endpoint, real identity provider or agent message was contacted. All data is synthetic.

## Residual gaps

- The literal TCP-proxy acceptance harness is not implemented; the recovery behaviour is demonstrated through injected transport failures plus the real-server replay test.
- Remote `inbox` and `thread` remain `unsupported_remote` for a later story.
- No message encryption by ruling S4-R7; bodies and subjects are plaintext at rest.
- F-065 native macOS and Windows acceptance.
- S08 session-row retention.

Verdict: clean
