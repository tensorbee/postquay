# F-023 working review, pass 3 (owner)

Reviewer: deepseek (owner). Reviewed: the uncommitted working tree on `sprint/s04` over `ac545cc`, containing the pass-1 implementation and the pass-2 fix pass. No commit, merge or deploy was performed.

## Scope

F-023 "Atomic publish and durable receipts". Binding design: `.claude/plans/F-023-design.md`; rulings S4-R1 (bounded retry and uncertain outcomes), S4-R7 (no message encryption), S4-R8 (fixed migration numbers) and S4-R9. This pass addresses every finding in `.claude/reviews/F-023-working-pass-2.md` and re-runs the full checks.

## Findings resolved

### High 1: an outcome that may have committed is recorded as `failed`

- `workers::reconcile_publish` now returns `WorkerFailure::Uncertain` for every lookup failure (a 401 whose refresh fails, a locked store, a 5xx, an invalid response) and for every non-definitive re-post outcome. A server refusal with a code from a re-post is still a definitive failure.
- `workers::attempt_publish` treats a 5xx response without a parseable `error.code` as ambiguous and enters the S4-R1 procedure. Only a 4xx with a code, or the documented 503 `queue_full` that means the writer never took the request, is a definitive refusal; any other 5xx (including a coded `internal_error`) is ambiguous because it may follow a commit.
- The `DeferredKind::Publish` arm in `src/service.rs` maps `WorkerOutcome::Panicked` to `uncertain_outcome`, marks the outbox `uncertain` and exits 7; it no longer reports `reauth_required`.
- Worker tests cover a lookup 401 with a failed refresh, a lookup 500, a re-post 502, a re-post 500 with a code, and a re-post 401 whose refresh fails. Each leaves the send `Uncertain`, whose `failure_code` is `uncertain_outcome` (exit 7). Daemon tests `publish_failures_that_may_have_committed_leave_the_row_uncertain` and `a_publish_panic_records_uncertain_and_exits_seven` assert the `uncertain` outbox row and the `uncertain_outcome` response.

### High 2: a same-digest replay is refused after a recipient or parent change

- The server digest now covers exactly the submitted fields: `message_id`, `kind`, the recipient name as sent or empty, `reply_to` or empty, `subject` and `body`, through `server::messages::digest_fields`.
- The receipt is read immediately after sender authorisation (organisation membership, channel, session, agent and membership) and before recipient resolution, parent resolution and the lifecycle/generation checks. A byte-identical replay therefore returns the original `message_id` and `seq` with `replayed: true` after a rename, reassignment or generation change.
- The client's remote outbox digest calls the same `digest_fields` helper, including the client `message_id`, so local staging and server replay agree.
- In-process tests cover every submitted field changing the digest, a replay after a recipient rename and reassignment, a changed body under the same operation ID returning `operation_conflict`, and a reply replay after the thread gains an event and the channel is archived at a new generation.

### Medium 3: a cached session closed on the server fails every send until the next heartbeat

- `SessionCache` is keyed by `(remote channel, agent)`. Two local agents of one profile in one remote channel keep independent sessions.
- A 409 `session_closed` from a publish drops the cached entry, creates one fresh session and re-posts the identical body once with the same `operation_id` and `message_id`.
- `end_session` ends every cached session for the channel, one per agent, and removes an entry only after the server accepts or reports it already gone; a transport or server error leaves it for a later stop or heartbeat.
- Tests cover the closed-session replacement and the multi-agent end path, plus the `SESSION_RENEW_AFTER < SESSION_HEARTBEAT` threshold.

### Medium 4: the docs still require encrypted payloads, and the schema 6 summary is wrong

- `docs/system.md` § Durable records now says the server stores message bodies and subjects unencrypted (S4-R7) and that encryption at rest is an optional future feature that, if built, is off by default and enabled per deployment. It keeps the directory/WAL/cache/backup protection sentence and adds an attachment note.
- The server schema 6 summary in `docs/system.md` now lists the built columns: `messages(channel_id, message_id, thread_id, parent_id, sender_agent_id, recipient_agent_id, kind, requires_response, subject, body, created_at)` and `message_receipts(channel_id, sender_agent_id, operation_id, digest, message_id, seq, created_at)`. It no longer lists `actor_*` columns in `messages`.
- `docs/digitalocean.md` § Server data layout carries the same column summary and the unencrypted/optional-encryption wording; `docs/retention.md` states that retention must not assume content is encrypted and that a receipt carries the channel, sender agent, operation ID, digest, message ID and sequence.
- The 20 s session reuse wording is corrected in `docs/system.md` and `README.md`.

### Medium 5: the acceptance demonstration is simulated, not real

- `tests/support/proxy.rs` adds a standard-library TCP proxy. It forwards HTTP/1.1 requests, rewrites `Connection: close`, reads the upstream response fully, and can drop exactly one message POST either after the server processed it (lost response) or before forwarding it (lost request).
- `tests/server_messages.rs::proxy_acceptance::dropped_first_response_is_settled_by_the_receipt_or_replay` drives the real `postquay serve` behind the proxy, through the real daemon, client and worker path. It signs in through the proxy origin and runs inside a disposable `dbus-run-session`/`gnome-keyring-daemon`, like the F-022 profile flow; it never touches the developer keyring and uses synthetic data only.
- Variant A drops the first POST response after the server commits. The receipt lookup settles the send with the original `message_id` and `seq` and `replayed: true`, and the test asserts one `messages` row, one `message_published` event and one receipt.
- Variant B drops the first POST before forwarding. The lookup 404s, the identical re-post commits with `replayed: false`, and a later identical send returns the original IDs with `replayed: true`. The test asserts one row, one event and one receipt after the re-post and no second row after the replay.

### Low 6: the heartbeat cadence can let the roster flap to `stale`

- `SESSION_RENEW_AFTER` is 20 s while the daemon tick remains `SESSION_HEARTBEAT` at 30 s. A worker test asserts both constants and that the renewal threshold is below the tick, so a session renewed at the threshold is younger than one tick.

### Low 7: invalid synthetic UUIDs in the worker unit tests

- The worker tests now use valid hex UUIDs for message, operation, session, channel and agent IDs. No `...m1`/`o1`/`s1` identifiers remain.

### Low 8: the check order differs from the plan

- For a new message, `channel_not_open` is checked before `stale_generation`. `refuses_an_archived_channel_before_a_stale_generation` covers an archived channel at a stale generation and expects `ChannelNotOpen`.

### Note: the receipt route is scoped by account

- `docs/digitalocean.md` now states beside `GET /v1/operations/{operation_id}` that the lookup is scoped by organisation and account (the token identifies an account and device), not by agent, and that another account or organisation gets the uniform 404. The code was not changed.

## Additional correction found during pass 3

Re-reading High 1 showed two residual non-definitive paths in `reconcile_publish`:

- a re-post whose 401 forces a refresh that then fails returned `Err(ReauthRequired)`, which the service recorded as `failed`;
- a re-post 5xx that carried a server code was treated as a refusal, although it may follow a commit.

`attempt_publish` now classifies only a 4xx with a code, or 503 `queue_full`, as a definitive refusal; every other 5xx is ambiguous. `reconcile_publish` returns `Uncertain` for a non-`Remote` refusal from a re-post and `Err(Remote(code))` only for a coded server refusal. Two worker tests cover a 500 `internal_error` re-post and a 401-with-failed-refresh re-post; both stay `Uncertain`.

## Checks and results

- `cargo fmt --check`: pass.
- `cargo clippy --locked --all-targets -- -D warnings`: pass.
- `cargo test --locked --tests`: 415 unit tests and 127 unique integration tests across 14 targets, 542 unique tests, all passing, 0 failed, 0 ignored. The output records 545 test executions because three targets re-exec themselves inside a disposable Secret Service (credential store, profiles and the proxy acceptance).
- `python3 scripts/verify.py`: exit 0, including `sprint_workflow.py check`, the Python tests, `cargo fmt --check`, strict Clippy, `cargo build --locked`, `cargo test --locked`, the skill sync check and `git diff --check`.
- Windows cross-target strict Clippy (`x86_64-pc-windows-gnu`, Zig wrappers, `LIBSQLITE3_SYS_USE_PKG_CONFIG=1`): pass.
- macOS cross-target strict Clippy (`aarch64-apple-darwin`, Zig clang/ar wrappers): pass.
- Focused evidence: `server::messages` 13 passed; worker unit tests 14 passed; `tests/server_messages.rs` 5 passed; `tests/service.rs` 27 passed; `tests/profiles.rs` 1 passed; `tests/credential_store.rs` 1 passed.

## Acceptance demonstration

- "Return the same ID for the same bytes and reject mismatched content": the in-process server tests and `tests/server_messages.rs::publish_replay_conflict_receipt_and_single_commit` prove a byte-identical replay is 200 with the original `message_id`/`seq` and `replayed: true`, while changed content is 409 `operation_conflict` with no second row, one event and one receipt.
- "Drop a successful response and retry": the real-server proxy test above drops the first response after the commit and settles it with the receipt, and separately drops the first request so the identical re-post commits and a later send replays the original IDs. Both variants assert one message row, one `message_published` event and one receipt.
- The worker unit tests and daemon tests additionally prove that a lookup that cannot be settled, an unparseable or coded-5xx re-post, a failed re-post refresh and a publish panic all leave the outbox `uncertain` with exit 7 `uncertain_outcome`, never `failed`.

## Platform limits

- Linux native: full process, session, profile, server and daemon evidence, including the real-server TCP-proxy acceptance.
- macOS ARM64 and Windows x64: static strict Clippy only with the Zig cross toolchains; no native lifecycle, session, profile or server acceptance was run. Tracked in F-065.
- The disposable Secret Service tests print `SKIPPED: no disposable Secret Service` when `dbus-run-session`/`gnome-keyring-daemon` are absent; they never touch the developer keyring.
- No live channel, deployment, TLS endpoint, real identity provider or agent message was contacted. All data is synthetic.

## Residual gaps

- Remote `inbox` and `thread` remain `unsupported_remote` for a later story.
- No message encryption by ruling S4-R7; bodies and subjects are plaintext at rest.
- F-065 native macOS and Windows acceptance.
- S08 session-row retention.

Verdict: clean
