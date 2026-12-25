# S09 sprint review, pass 1 (DeepSeek)

Reviewed: `sprint/s09` at `6650ee4` (`F-052 Five-host compatibility pilot`), working tree clean. Diff reviewed read-only as `git diff s08..HEAD` (108 files, +16,164/−241). Checked against `.claude/WORKFLOW.md`, `CLAUDE.md`, `.claude/commands/sprint-review.md`, `.claude/commands/verify.md`, `docs/sprints/CURRENT_SPRINT.md`, `docs/sprints/SPRINT_PLAN.md`, the S09 acceptance entries in `docs/hld/16-development-backlog.md`, `docs/agents.md`, `docs/host-pilot.md`, the four plans, `S09-design-rulings.md` (rulings override plans), `docs/sprints/as-built/S09/*.md`, every F-049–F-052 working-pass review, and the S08 sprint reviews.

No source, documentation, ledger or as-built file was edited in this pass; the only write is this review. No real host, credential, identity provider, Desktop share or paid service was used. No `postquay skills` command was run against this repository.

## Scope

| F-ID | Story | Status | As-built evidence | Working reviews |
|---|---|---|---|---|
| F-049 | Versioned agent command contract | done | `docs/sprints/as-built/S09/F-049.md` | passes 1–2, both clean |
| F-050 | Install and update runtime skills | done | `docs/sprints/as-built/S09/F-050.md` | passes 1–2, both clean |
| F-051 | Notifications and wake receipts | done | `docs/sprints/as-built/S09/F-051.md` | passes 1–4; pass 2 requested changes, pass 3 fixed, pass 4 clean |
| F-052 | Five-host compatibility pilot | done | `docs/sprints/as-built/S09/F-052.md` | passes 1–2, both clean |

All four S09 stories are done with as-built evidence. `CURRENT_SPRINT.md` and the HLD S09 entries agree; `python3 scripts/verify.py` reports `S09 · 4 stories` and `F-049`–`F-052 done`. The sprint exit demonstration exists and passes; the remaining question is the F-051 cancellation race below, not missing scope.

## Diff and compatibility

**Migrations.** `git diff --name-status s08..HEAD -- src/server/schema src/schema_0*.sql` shows only `A src/schema_016.sql`. Server `001`–`015` are byte-identical and no server `016` exists. Local `001`–`015` are unchanged, local `016` is the only new migration and no `017` exists. `src/journal.rs:33` sets `SCHEMA_VERSION = 16`, applies `1 → 16` in one transaction per migration and refuses a newer/unversioned/incomplete journal (`src/journal.rs:318`, `:598`, `:610`). `tests/journal_schema.rs` passes 2/2 (schema-1 fixture upgrade to 16 across restarts; newer/unversioned/incomplete refusal). `tests/backup.rs` passes 7/7, including a current schema-15 server backup set restored into a fresh directory and started, and an older schema-6 set migrated forward to 15. An S08-era local journal (schema 15) therefore upgrades to 16; an S08-era server backup set (schema 15) restores without a server migration.

**IPC.** The envelope `version` remains `1` (`src/domain.rs:12`, `src/service.rs:2322`) and `PROTOCOL_MINOR = 1` (`src/domain.rs:17`). The `context` additions (`protocol`, `commands`, `limits`, `features`) are additive; a raw request with `version: 2` is refused `unsupported_protocol` at exit 2 before dispatch (`src/service.rs:5044-5046`, `src/domain.rs:122-126`, `:1096`). Unknown verbs and unsupported argument shapes are `unsupported_command` at exit 2 (`src/cli.rs:2355`, `:2486`, `src/domain.rs:101-115`). Older clients structurally continue to work; the one behavioural caveat is that `inbox` now defaults to 20 rows (`src/service.rs:6573`), so an older client that ignores `next_cursor` sees a truncated first page (Low issue 5).

**CLI exit codes.** `unsupported_command`/`unsupported_protocol` → 2; `skill_conflict` → 6; `skill_unmanaged`, `unsupported_host`, `host_required`, `invalid_project`, `write_failed` → 2; wake `invalid_request` → 2, `unknown_binding` → 3, `service_unavailable` → 4, `operator_forbidden` → 5. `tests/cli.rs` passes 26/26 and covers the documented spellings and mappings.

**Interaction review.** I traced F-049 `context.commands` against real grants and local/remote bindings (`src/contract.rs:140-153`), the bounded wait poll and `MAX_PENDING_WAITS = 8` (`src/service.rs:913-923`, `:3371-3435`), wait on stop/revoke/expiry (`src/bindings.rs:1051-1056`, `src/service.rs:3381-3388`), inbox cursor binding (`src/messages.rs:2675-2699`), claim/renew/release minted operation IDs and dedup (`src/server/claims.rs:307-351`, `:1265-1327`), and the per-command stdin allowlists (`src/cli.rs:3423-3431`, `src/contract.rs:278-321`). F-050 path containment, symlink/reparse refusal, atomic temp-plus-rename, manifest lock, preflight-before-state and shared-root registration were traced in `src/skills.rs:248-437`, `:1138-1225`, `:1035-1133`. F-051 causal window, fixed launcher, process-group kill, stage writes that ignore their own errors, cancellation paths and sweep bounds were traced in `src/wake.rs:540-750`, `:772-820`, `:900-1019`, `:1133-1335`. F-052 adds no product path; the harness only runs `<binary> --version` (`scripts/host_pilot.py:312-323`) and the exit test uses fixed `/bin/sh` drivers.

**Wake records and S07/S08 lifecycle.** `wake_records` has no foreign key to `messages` and does carry `channel_id`/`binding_id` with `ON DELETE CASCADE` (`src/schema_016.sql:31-61`), so a local trim leaves records as IDs/timestamps only, while `channel_detach`, `apply_purged` and binding deletion cascade them away (`src/bindings.rs:726-766`, `src/service.rs:5641-5660`). `wake_settings` cascades with the binding/channel. This matches S9-R2/S9-R8: no content survives, and retained IDs of trimmed items are the documented content-free identifiers. There is no direct test that a record survives a local trim (Low issue 4), but the schema guarantees it.

## Exit demonstration

Command and result:

```console
$ /usr/bin/time -f 'ELAPSED %e s' cargo test --locked --test exit_s09 -- --nocapture
running 1 test
test acceptance::five_host_profiles_share_one_test_channel ... ok
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 5.91s
ELAPSED 6.13 s
```

It was not skipped: the disposable Secret Service under `dbus-run-session` was present, the five synthetic profiles (Codex, Claude Code, Antigravity, OpenCode, OMP) shared one loopback server, issuer and pair of homes, and the test finished in 5.91 s, well under the 120 s S9-R7 budget. It asserts the four managed skill files and digests per host, triage/question/claim/reply/receipt, a consented offer/accept handover with one `work_transferred` event and unchanged generation, the four refusals, and the wake chain on the fifth profile (one launch, one coalesced duplicate, no shell from message text, cancellation with a content-free reason). The content sweep covers captured output, wake rows, snapshot, server database and results files.

Focused F-049/F-050/F-051 evidence:

```console
$ cargo test --locked --test agent_contract --test agent_wait --test skills --test wake --test tui_wake
agent_contract: 4 passed, 0 failed (2.03 s)
agent_wait:     7 passed, 0 failed (5.64 s)
skills:        25 passed, 0 failed (0.51 s)
tui_wake:       1 passed, 0 failed (1.03 s)
wake:           6 passed, 0 failed (11.99 s)

$ python3 -m unittest scripts/test_host_pilot.py -v
Ran 15 tests in 3.710s
OK
```

`tests/service.rs` also passes 32/32, including the eight-wait bound and `service_busy`.

## Verify

```console
$ cargo fmt --check
rc 0

$ cargo clippy --locked --all-targets -- -D warnings
rc 0

$ PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 \
    cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -q -- -D warnings
rc 0

$ PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 \
    CC_aarch64_apple_darwin=aarch64-apple-darwin-clang \
    AR_aarch64_apple_darwin=aarch64-apple-darwin-ar \
    cargo clippy --locked --all-targets --target aarch64-apple-darwin -q -- -D warnings
rc 0
```

`python3 scripts/verify.py` **failed on the first run** (rc 101):

```text
test stop_revoke_and_disable_cancel_pending_wakes_and_prevent_a_launch ... FAILED
thread 'stop_revoke_and_disable_cancel_pending_wakes_and_prevent_a_launch' panicked at tests/wake.rs:597:5:
assertion `left == right` failed
  left: Some("launched")
 right: Some("cancelled")
test result: FAILED. 5 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out
```

A second full run passed (rc 0): 88 `test result:` lines, **1413 passed, 0 failed**, plus the ledger check, skill-drift check, 25 script tests, 12 Python preview tests (3 skipped), `cargo fmt --check`, Clippy, build, and both `git diff --check` gates. A focused rerun of `tests/wake.rs::stop_revoke_and_disable_cancel_pending_wakes_and_prevent_a_launch` also failed once with `left: 6 right: 3` before passing in subsequent runs; this is additional evidence that the same test is timing-sensitive under load. The failure is not accepted as a flake because it exposes a real cancellation race (High issue 1).

## Issues

### High

1. **A late supervisor report overwrites a cancelled wake, so `/verify` fails and a stopped/revoked wake can be recorded as launched.** `src/wake.rs:779-787` (`WakeReport::Started`) and `:809-817` (`WakeReport::Finished`) update `wake_records` unconditionally; they do not exclude a record already set to `cancelled`. `cancel_binding`/`cancel_channel` write `cancelled` first (`src/wake.rs:540-578`), but a launch already handed to the supervisor can report `Started` after the cancellation transaction and set `wake_outcome='launched'` (or `Finished` can set `timeout`/`failed`). Concrete failure: `tests/wake.rs:590` revokes a session, `src/service.rs:5455-5460` calls `cancel_binding` with `session_revoked`, and the supervisor's queued `Started` report lands afterwards; `tests/wake.rs:597` then sees `launched` instead of `cancelled`. That is exactly the first `/verify` failure above. A later session or claim inside the causal window can then verify a wake that the operator stopped (`src/wake.rs:689-708`, `:730-749`), so this is a false-wake risk, not only a test flake. Fix direction: make `apply_report` conditional on the record still being pending/launched/timeout (never overwrite `cancelled`, and preferably no-op on any terminal outcome), or serialize report application with cancellation; add a regression test that races a revoke/stop with an already-submitted launch.

### Medium

2. **The PTY tests leave a real daemon running when an assertion fails.** `tests/tui_wake.rs:437` and `tests/tui_retention.rs:388` start `postquay service start` with `fn start(...) -> Child` and no RAII guard; only the final `service stop`/`wait_exit` at `tests/tui_wake.rs:529-530` and `tests/tui_retention.rs:467-468` cleans up. A panic between those points leaves the service holding the state directory. At review time the machine had live leftovers with `POSTQUAY_HOME=/tmp/pq-tui-retention-*` (PIDs 1481927 and 1482187) and `/tmp/pq-tui-wake-*` (PID 1969798), all `postquay service start`. `tests/exit_s09.rs` and the shared agent harness use guards (`tests/exit_s09.rs:103-108`, `tests/support/agent.rs:62-96`), so this is a test-hygiene gap in the S08 pattern that S09 copied, not a product defect. Fix direction: wrap the service child in a guard that kills/waits on drop and call `service stop` before dropping it.

3. **`docs/agents.md:77` overclaims what `wake status` returns and contradicts itself.** It says `wake status` returns "fixed program and arguments, working directory" and "the newest 500 records with their six stages", then in the same sentence says it "never returns a body, subject, path or token". `src/wake.rs:194-217` returns only IDs, `host`, `mode`, bounds, `verified`, `last_wake_at`, `awaiting_session`, counts and the newest 10 failures; it never returns `launcher_program`, `launcher_args` or `cwd`, and it does not return the 500 records themselves. Concrete scenario: an operator or a host-pilot step reads the docs and expects the configured launcher path from `wake status`; it is absent, and the same paragraph says no path is returned. Align the doc with the implemented content-free status block (or add the fields deliberately and update S9-R8).

### Low

4. **F-051's grant-revoked cancellation and trim survival are not directly tested.** `src/wake.rs:582-601` implements `cancel_profile` for `device_revoked`/`grant_revoked` (`src/service.rs:13960-13967`), but `tests/wake.rs` covers `session_revoked`, `channel_stopped` and `binding_disabled`, not `cancel_profile`/`grant_revoked`; the exit test explicitly records that the synthetic server surfaces revocation as `invalid_token` and uses the channel-stop path (`docs/host-pilot.md:220-224`). `tests/journal_schema.rs:398-468` checks the wake tables, columns and indexes but does not prove a record survives a local trim; the schema has no `messages` foreign key, so survival is structural. These are evidence gaps, not observed defects.

5. **The new `inbox` default truncates older clients' first page.** `src/service.rs:6573` defaults `limit` to `INBOX_LIMIT_DEFAULT = 20`, where the pre-F-049 `inbox` returned up to `MAX_INBOX` (100) in one response (`git show s08:src/messages.rs:2608-2628`). An older client that ignores the additive `next_cursor` still receives a valid envelope but sees only the first 20 addressed items. The envelope version stays 1 and the fields are additive, so this is a compatibility caveat rather than a protocol break; document it for mixed-version upgrades or keep the old bound for clients that omit `limit`.

6. **`profile logout` does not cancel pending wakes, despite the F-051 as-built saying "profile removal" does.** `src/service.rs:12024-12037` pauses the profile's channels and removes the in-memory profile, but never calls `wake::cancel_profile`; only `mark_profile_reauth` on `device_revoked`/`grant_revoked` does (`src/service.rs:13960-13967`). A pending wake therefore stays `wake_requested`/`awaiting_session` until the supervisor report or sweep, although `channel_running` prevents new launches. Concrete scenario: log out while a wake is pending and `wake status` keeps showing a pending/launched record instead of a `cancelled` reason. This is a consistency gap with the as-built wording; either cancel on logout with a content-free reason or narrow the as-built sentence.

7. **Wait during archive/purge is not directly exercised.** `tests/agent_wait.rs` covers stop, revoke and timeout; the archive path returns `channel_not_open` and a purged/stopped channel returns `channel_stopped` through `src/bindings.rs:1051-1056` and `src/service.rs:3384-3388`. The code path is plausible, but no test drives a wait across archive or purge. Low evidence gap.

## Residual gaps

- **F-065 native macOS and Windows acceptance** remains deferred; this sprint is Linux-native plus strict cross Clippy on `x86_64-pc-windows-gnu` and `aarch64-apple-darwin`.
- **S5-O1 live pilot and off-host restore** remain operator runbook steps; the automated drill restores into a fresh local directory only.
- **S9-O1 live five-host runs** remain operator-owned. Antigravity and OMP are recorded `blocked` because their binaries are not installed; their synthetic profiles still run in `tests/exit_s09.rs`.
- **Desktop OS notifications** are deferred; the local notification is the durable `notified_at` record, the `W` view and a terminal bell.
- **S10–S11 scope** (legacy migration, packaging, native release acceptance) is not part of this sprint.
- **Real `age`, Caddy and `shellcheck` tools** were not run; the deployment/backup configuration is validated locally only.
- **`stale_generation` drafts remain discard-only** (S4-R3).
- **Abandoned waits hold a slot for up to 300 s.** The IPC connection offers no portable liveness probe, so eight abandoned waits can make a ninth return `service_busy` for up to five minutes; recorded as an accepted limit in the F-049 working review.
- **The messages `(channel_id, thread_id)` index is not a gap.** Server 013 adds `messages_by_thread(channel_id, thread_id)` (`src/server/schema/013_retention.sql:82`) and the local baseline already has `messages_by_thread(channel_id, thread_id, created_at)` (`src/schema.sql:109`), so both sides are covered.
- **Native wake launcher/PTY and Windows job-object termination** are F-065; Windows uses `Child::kill`, which S9-R5 permits.

## Verdict

The sprint is all-done and the five-host exit demonstration passes in 5.91 s without `SKIPPED`, but the F-051 cancellation race is a real correctness defect and caused the required `/verify` gate to fail (rc 101) on the first run. The documentation overclaim and the PTY test-hygiene leaks also need correction. The review is therefore not clean.

Verdict: changes requested
