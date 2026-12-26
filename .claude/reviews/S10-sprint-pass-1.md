# S10 sprint review, pass 1 (DeepSeek)

Reviewed: `sprint/s10` at `4079c50` (`F-056 Cutover and rollback rehearsal`), working tree clean. Diff reviewed read-only as `git diff s09..HEAD` (66 files, +23,430/−1,116). Checked against `.claude/WORKFLOW.md`, `CLAUDE.md`, `.claude/commands/sprint-review.md`, `.claude/commands/verify.md`, `docs/sprints/CURRENT_SPRINT.md`, `docs/sprints/SPRINT_PLAN.md`, the S10 entries in `docs/hld/16-development-backlog.md`, `docs/legacy-protocol.md`, `docs/system.md`, `docs/delivery.md`, the four plans (`F-053-design.md`–`F-056-design.md`), `.claude/plans/S10-design-rulings.md` (rulings override plans), `docs/sprints/as-built/S10/F-053.md`–`F-056.md`, every F-053–F-056 working-pass review, and the S09 sprint reviews.

No source, documentation, ledger, plan or as-built file was edited in this pass; the only write is this review. No real Desktop/comms share or `~/Desktop` path was read. No real credential, keyring, identity provider, agent message, coding host, model credit or paid service was used. All fixtures are synthetic and disposable under `/tmp/opencode`. No `postquay skills` command was run against this repository. No `scripts/sprint_workflow.py start/complete/advance/sync/close` command was run. No background job was left running.

## Scope

| F-ID | Story | Status | As-built evidence | Working reviews |
|---|---|---|---|---|
| F-053 | Read-only legacy inventory | done | `docs/sprints/as-built/S10/F-053.md` | passes 1–2, both clean |
| F-054 | Legacy share adapter | done | `docs/sprints/as-built/S10/F-054.md` | passes 1–3; pass 2 requested changes, pass 3 clean |
| F-055 | Idempotent history import | done | `docs/sprints/as-built/S10/F-055.md` | passes 1–3; pass 2 requested changes, pass 3 clean |
| F-056 | Cutover and rollback rehearsal | done | `docs/sprints/as-built/S10/F-056.md` | passes 1–3; pass 2 requested changes, pass 3 clean |

All four S10 stories are done with as-built evidence. `CURRENT_SPRINT.md` and the HLD S10 entries agree; `python3 scripts/verify.py` reports `S10 · 4 stories · 65 total`, 58 done, 7 pending and no ready queue. The sprint exit demonstration exists and passes. The remaining question is the F-054/F-055/F-056 live-ingest interaction below, plus the S10-R3 conformance of the exit test, not missing scope.

## Diff and compatibility

**Migrations.** `git diff --name-status s09..HEAD -- src/server/schema src/schema_0*.sql src/schema.sql` shows only `A src/schema_017.sql`, `A src/schema_018.sql` and `A src/schema_019.sql`. Server `001`–`015` are byte-identical and no server `016` exists. Local `001`–`016` are unchanged; local `017`, `018` and `019` are the only new local migrations. `src/journal.rs:37` sets `SCHEMA_VERSION = 19`, applies `1 → 19` in order and refuses a newer, unversioned or incomplete journal. `src/journal.rs` tests pass 63/63, including 16→17, 17→18, 18→19 and a failed migration that leaves the prior schema intact. `tests/journal_schema.rs` passes 2/2: the checked-in schema-1 fixture upgrades through the same chain to 19 across restarts, and newer/unversioned/incomplete journals are refused. `tests/backup.rs` passes 7/7, including an older schema-6 server set migrated forward. The unit tests cover 16→17, 17→18 and 18→19 individually, so a schema-16 S09-era local journal follows that chain; an S09-era server backup set (schema 015) restores unchanged. No server migration is added.

**IPC and contract.** The envelope `version` remains `1` (`src/domain.rs:12`) and `PROTOCOL_MINOR = 1` (`src/domain.rs:17`). `src/contract.rs:170` returns `features.legacy = {"enabled": false}` by default; `src/legacy/adapter.rs:1355-1367` overrides it on an attached channel with `{enabled, role, protocol_version, capabilities, unsupported}`. The legacy additions are additive to the context block. `unsupported_legacy` (exit 2) is a new documented refusal for capabilities the adapter does not implement. `tests/cli.rs` passes 30/30, including the exact `legacy` spellings, budgets and exit mapping (`src/domain.rs:1224-1246`).

**Interaction review.** I traced F-053's read-only inventory and share-relative report (`src/legacy/inventory.rs`, `src/legacy/share.rs`), F-054's attach/lock/ingest/publish path (`src/legacy/adapter.rs`, `src/legacy/writer.rs`), F-055's two-role scan, parent-first chunk commit and provenance (`src/legacy/import.rs`), and F-056's state machine, parity, activation and rollback export (`src/legacy/cutover.rs`, `src/service.rs`). The compatibility surface is additive and the migration chain is sound. The material interaction defect is the live-ingest/local-publish versus provenance versus parity path (High issue 1); the orphan-reply parity path is a separate Medium (issue 3).

## Exit demonstration

```console
$ cargo test --locked --test exit_s10 -- --nocapture
running 1 test
exit_s10 completed in 344.905951ms (never skipped)
test exit_s10_cutover_and_rollback_rehearsal ... ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.35s
```

It is Linux-native, never skipped and well under the 120 s budget (the test prints its own elapsed time; earlier runs were 0.46 s). It proves: a synthetic two-role share inventories cleanly; the same share imports twice with `inserted` 2 then 0 and an unchanged message set; plan and freeze are read-only; a peer delta is imported; parity is equal; a crash between freeze and activation resumes from the persisted state; activation retires the attachment; a rollback export writes a verified bundle outside the share; `quarantine.json` lists a seeded unrepresentable event; and the captured output carries no body, subject or attachment name.

It does not prove the ruling's stronger claim. `tests/exit_s10.rs:382` calls `attach(&node, &share, "exit")` before the first inventory, and `tests/exit_s10.rs:404` takes the first snapshot only after the first import. The attach takes the role lock with `create(true)` (`src/legacy/writer.rs:49-65`), so it creates `<role>/.lock` in the share. The exit test therefore does not prove the source share's whole tree is identical before the first inventory, and it does not exercise the adapter's live ingest or local publish path at all (the channel is attached but never started). The S10-R3 sentence is explicit: `tests/exit_s10.rs` never attaches the adapter to the source share, and the tree is compared before the first inventory and after the rollback export.

Focused evidence:

```console
$ cargo test --locked --test legacy_inventory --test legacy_adapter --test legacy_import --test legacy_cutover
legacy_adapter:  12 passed, 0 failed (1.99 s)
legacy_cutover:   5 passed, 0 failed (0.48 s)
legacy_import:   10 passed, 0 failed (17.11 s)
legacy_inventory: 10 passed, 0 failed (0.02 s)
```

`tests/service.rs` 33/33, `tests/wake.rs` 8/8 (including the live-ingest delivery record), `tests/local_trim.rs` 6/6 (including the repeat-import retirement), `tests/sync.rs` 4/4 and `tests/lifecycle_admin.rs` 1/1 also pass.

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

`python3 scripts/verify.py` exited 0 on this run:

```text
S10 · 4 stories · 65 total
pending 7
in-progress 0
done 58
Ready: none
sync_agent_skills: 22 skills in sync
Ran 25 tests in 3.296s
OK
Ran 12 tests in 7.779s
OK (skipped=3)
93 test result: ok suites, 1538 passed, 0 failed
+ git diff --check
+ git diff --cached --check
```

No flake occurred in this run (unlike the S09 pass-1 cancellation race). The Windows and macOS results are strict cross Clippy with the repository's Zig wrappers, not native runs.

## Issues

### High

1. **Parity cannot pass after the adapter has ingested or published anything, so the documented cutover runbook ends at `legacy_parity_failed` (exit 8) with no forward recovery.** F-055's `commit_chunk` treats an existing message as present and skips it without inserting a `legacy_import_messages` provenance row (`src/legacy/import.rs:451-470`). That is the documented behaviour for a message "already present from F-054's live ingest" (`docs/delivery.md` step 3; F-055 as-built). F-056's `compare` builds `matched` only from `provenance_rows` (`src/legacy/cutover.rs:1020-1024`), counts every other share message as `unmatched_share` (`:1030-1043`) and requires `unmatched_share == 0` in `counts_equal` (`:1141`). The adapter's live ingest inserts the `messages` row and the `legacy_ingest` row but no `legacy_import_messages` row (`src/legacy/adapter.rs:1857`, `:1942`), and the adapter's own local publishes are in its role directory and have no provenance either; `scan_share` scans both role directories (`src/legacy/import.rs:626-661`), so parity sees both. Concrete failure, reproduced with synthetic data in the documented order (import history first, then a peer delta, then attach/start as the freeze): `legacy cutover plan` rc 0, `freeze` rc 0, `import-delta` rc 0 with `inserted:0, skipped:2`, `parity` rc 8 with `{"counts":{"import":1,"share":2,"share_matched":1,"share_unmatched":1}}`; the state stays `delta_imported` and `activate` is refused. Re-running `import-delta` and `parity` cannot fix it because the skip path never inserts provenance; only `detach`/`rollback-export` remains. The attach-first variant (no import, adapter ingests the only peer message, then plan/freeze/import-delta) fails the same way with `share_unmatched:1, import:0`. The exit test avoids the path by attaching but never starting the adapter (`tests/exit_s10.rs:382`). Fix direction: in the skip path, insert `legacy_import_messages` for a peer message whose existing row matches the legacy digest and `created_at`; for a locally published message, exclude this device's own messages from the parity universe (for example filter `scan.scanned` to the peer role, or to IDs not already in `messages` with local provenance) or treat them as matched; add a test that starts the adapter, ingests a peer message and publishes a local message, then runs plan/freeze/import-delta/parity. This is a correctness defect, not only an evidence gap.

### Medium

2. **`tests/exit_s10.rs` violates binding S10-R3 by attaching the adapter to the source share, and its "unchanged share" baseline excludes the attach and the first import.** S10-R3 says the exit test "never attaches the adapter to the source share" and proves the tree identical "before the first inventory and after the rollback export". The test attaches at `tests/exit_s10.rs:382` and takes the first snapshot at `:404`, after the first import. `src/legacy/writer.rs:49-65` creates `<role>/.lock` with `create(true)`, so the share at the first snapshot is not the pre-attach tree. Concrete failure: a regression that makes inventory or the first import create a temp directory or write `.lock` would not be caught by the exit demonstration, because its baseline already includes attach and first import. The as-built's sentence "proves the share tree unchanged" overclaims relative to the ruling. Fix: snapshot before any attach and compare after the rollback export; use a separate temp share for the adapter/cutover (S10-R3 says adapter interop tests use a separate temp share), or restructure the cutover to a copy. `tests/legacy_inventory.rs` and `tests/legacy_import.rs` do hash the share around their own commands, but the ruling requires the exit test itself to carry the stronger proof.

3. **Parity reports `equal: true` and activation proceeds while a share message was never imported, when that message is an unresolved reply.** `compare` excludes unresolved replies from `matched` and counts them as `unresolved_share`, not `unmatched_share` (`src/legacy/cutover.rs:1030-1043`), and `counts_equal` compares `matched.len() == provenance.len()` rather than `scan.scanned.len() == provenance.len()` (`:1141`). `activation_check` only requires the persisted report's `equal` flag and the share message count/digest to match (`:646-677`). Concrete failure, reproduced with a synthetic share containing a root question and a reply whose parent is absent: import inserts the root, reports the reply in `unresolved` with `missing_parent`; parity returns `equal: true` with `share.messages: 2`, `import: 1`, `unmatched: 0`, `unresolved_replies: 1`; `activate` returns rc 0, state `active`, attachment `retired`, and the reply is never imported. The report exposes the count, but the state machine proceeds. Fix: include the total share count (or `unresolved_share == 0`) in `counts_equal`, or make `activate` refuse while `share.unresolved_replies > 0` and document the operator decision (quarantine the orphan in the rollback bundle or require an explicit acknowledgement). Add a test.

4. **The documented safety refusals `pending_publication` and `cutover_frozen` have no test.** `src/service.rs:10655-10657` refuses a local `history apply` while any `legacy_publish` row is `pending` or `held`; `src/service.rs:6590-6597` refuses `channel start` while the attachment is frozen for cutover. Neither refusal appears in `tests/` (the legacy adapter test covers the local-scope preview and policy availability, not the apply guard; the cutover tests cover held publications at freeze but not a start attempt while frozen). Concrete failure: a refactor drops either guard; a local trim evicts a message whose body is still in a pending or held publication, losing the body before publication, or `channel start` resumes the adapter into a share that is supposed to be read-only during a frozen cutover. Add focused tests for both refusals. This is an evidence gap for two safety invariants, not an observed defect.

### Low

5. **`legacy status` and `legacy cutover status` return absolute paths, contrary to S10-R7's "share-relative paths only".** `src/legacy/adapter.rs:2138` returns `share_root` as an absolute path; `src/legacy/cutover.rs:709-712` returns the absolute `share_root`, and `:744` returns the absolute `rollback.export_dir`. `legacy inventory` reports share-relative paths only, so the reads disagree. Concrete scenario: a status block copied into a ticket or log discloses the operator's absolute home path, which the ruling excludes from status blocks. Low because the path is not content and the operator supplied it; still a stated invariant. Fix: report a share-relative or redacted identifier, or record an explicit exception in the ruling and as-built.

6. **Non-UTF-8 share entries are silently skipped.** `src/legacy/share.rs:84-94` returns only names that are valid UTF-8, with the documented rationale that the v1 layout is portable text. A share with a non-UTF-8 message directory is invisible to inventory, import, the adapter and parity, and no problem is reported. This is the F-053 deferred Low; it remains a residual risk for a real share whose names are not portable text.

## Residual gaps

- **F-065 native macOS and Windows acceptance** remains S11. This sprint is Linux-native plus strict cross Clippy on `x86_64-pc-windows-gnu` and `aarch64-apple-darwin`; there is no native Windows or macOS run, no native lock/rename/PTY acceptance and no native notification test. Windows native acceptance is out of S10 scope by operator decision S11-O1.
- **S10-O1 real Desktop/comms layout** is a documented assumption reconstructed from `docs/system.md` and `docs/delivery.md`. No real share was read; running `postquay legacy inventory` against the real share remains an operator runbook step, and a mismatch is an external gap.
- **S5-O1 live pilot and off-host restore** remain operator runbook steps; the automated drill restores into a fresh local directory only.
- **S9-O1 live host runs** remain operator-owned; no live coding host or model credit was used.
- **Desktop OS notifications** are deferred; live ingest records the durable local notification and the TUI view, not an OS notification.
- **Real `age`, Caddy and `shellcheck` tools** were not run; deployment and backup configuration is validated locally only.
- **The messages `(channel_id, thread_id)` index is not a gap.** Local `src/schema.sql:109` has `messages_by_thread(channel_id, thread_id, created_at)` and server 013 has `messages_by_thread(channel_id, thread_id)` (`src/server/schema/013_retention.sql:82`); both sides are covered.
- **Bind-mount aliasing of the share is not detected** by `validate_target` (`src/legacy/cutover.rs:1707-1730`). The canonical prefix comparison catches symlinks, `..`, inside-share and contains-share targets, but a bind mount of the share at a different path canonicalizes to the different path. S10-R4 names canonical comparison and symlinks; bind mounts are a platform-specific alias left as a residual risk.
- **Non-UTF-8 share names** are skipped by design (F-053 Low), as above.
- **S11 scope** (release candidate, operator guide, native acceptance) is not part of this sprint.

## Verdict

The sprint is all-done and `verify.py` is clean (1538 passed, 0 failed, 93 suites), but the cutover path has a High interaction defect: parity cannot pass after the adapter has ingested a peer message or published a local message, so the documented "attach/start as the freeze, import the delta, parity" runbook fails with `legacy_parity_failed` (exit 8) and no forward recovery. The exit demonstration also deviates from binding S10-R3 by attaching to the source share and taking its baseline after attach and the first import, and it never exercises the adapter path that triggers the defect. Two Medium evidence gaps remain (parity-equal with an unimported orphan reply; untested `pending_publication`/`cutover_frozen` guards). The review is therefore not clean.

Verdict: changes requested
