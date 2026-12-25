# F-050 working review, pass 1 (DeepSeek, working diff)

Reviewed: the uncommitted F-050 diff on `sprint/s09` at HEAD `fc0d612` (`F-049 Versioned agent command contract`). New files `src/skills.rs` and `tests/skills.rs`; edits to `src/cli.rs`, `src/domain.rs`, `src/main.rs`, `tests/cli.rs`, `README.md`, `docs/agents.md`, `docs/installation.md`, `docs/system.md` and `docs/hld/16-development-backlog.md`. The `docs/sprints/BACKLOG.md` and `docs/sprints/CURRENT_SPRINT.md` edits in the tree are the coordinator's ownership reservation for F-050, not part of this pass. No migration, no Cargo.toml or Cargo.lock change, no product-skill text change under `skills/`.

Scope: every clause of `.claude/plans/F-050-design.md` and the S09 rulings S9-R2 (F-050 open decisions as recommended), S9-R4 (never run `postquay skills` against this repository or a real project; temp `--project` only; never touch a user-global host path) and S9-R8 (no hooks, no content), plus the S03-R1/S8-R11 no-hook rules.

## Trace of the acceptance clauses

**Generated paths in isolated host fixtures.** `src/skills.rs` embeds the four files with `include_str!` and computes SHA-256 at runtime. The fixed map is `.agents/skills` for codex/antigravity/opencode (one shared copy), `.claude/skills` for claude-code and `.omp/skills` for omp; `--host all` targets the three roots. `tests/skills.rs::each_host_writes_the_documented_paths_with_the_embedded_bytes` checks all five hosts: exactly the four paths, the embedded bytes, the manifest digests, no other root and no duplicate copy. `install_host_all_writes_the_three_distinct_roots` checks the three roots and their host lists and that `.opencode/skills` is not created.

**Plan writes nothing.** `plan` only reads: `load_manifest`/`safe_path`/`inspect_root` call no create. `plan_on_an_empty_project_writes_nothing` compares a recursive tree snapshot before and after and asserts no `.postquay`. `missing_escaped_or_non_directory_projects_are_refused` also proves a refused plan leaves no `.postquay`.

**Preserve unrelated user edits and avoid duplicate registrations.** `unrelated_files_are_never_touched` keeps `.agents/skills/other/SKILL.md` and `.claude/skills/lld-discipline.md` across install, update and uninstall. `a_shared_root_registers_once_without_a_duplicate_copy` proves `--host codex` then `--host antigravity` keeps one `.agents/skills` entry with both hosts and does not rewrite the shared copy (mtime equality). `uninstall_keeps_a_shared_root_while_another_host_is_registered` proves a shared root's files stay while a host remains. `an_edited_file_blocks_update_and_is_preserved_on_uninstall`, `an_unmanaged_target_is_never_overwritten_without_force` and `a_missing_or_corrupt_manifest_makes_update_and_uninstall_unmanaged` cover conflicts, `--force`, and ownership loss.

**Commands.** `plan` returns the documented `roots`/`skills`/`files` shape with `state`, `installed_digest`, `bundled_digest` and a bounded diff only for `modified`/`update_available`; `install` writes missing files, leaves unchanged files byte-identical, refuses `skill_conflict` (exit 6) with project-relative paths and writes nothing, adopts with `--force`, and reports `installed`/`unchanged`; `update` rewrites only changed managed files, skips unmanaged ones and refuses a modified managed file without `--force`; `uninstall` removes only digest-matching files, preserves edited/unmanaged files, removes empty skill and `agents` folders, leaves the root, keeps a shared root while a host remains, drops the host and deletes the manifest only when no entry remains. `install`/`plan` without `--host` use the roots present in the project and refuse `host_required`; `update`/`uninstall` use the manifest roots and refuse `skill_unmanaged` when it is missing or corrupt.

**Safety.** The project root is canonicalised once; every component is re-checked after canonicalisation with `attachments::validate_relative_path`, `ipc::refuse_reparse` and containment. A symlinked root, a symlinked target, a non-directory component, an absolute/`..` target and a `--project` containing `..` are refused `invalid_project` before any state or skill write. Writes are temp-plus-rename in the target directory with the temp removed on failure (`write_failed`, exit 2). No environment variable changes behaviour.

**Errors and exits.** `src/domain.rs` adds `skill_conflict` (6), `skill_unmanaged`, `unsupported_host`, `host_required`, `invalid_project`, `write_failed` (2), and reuses `operator_forbidden` (5) and `json_required` (2); the exit-code unit test covers them. `src/cli.rs` adds the top-level `skills` route, `skills` to the `route` `has_session` list (refused before parsing), `--json`/duplicate/unknown-flag handling and the help text. `skills_are_refused_inside_an_approved_session` proves exit 5 with a sealed memfd and no write.

## Issues found and fixed in this pass

1. **A refused install/update left `.postquay` behind.** `run` created `.postquay` and the lock before the target inspection and conflict check, so a symlinked root or an unmanaged target still created state, contradicting "refused before any write" and "a refused run writes nothing". Added `preflight`, which resolves the selection, validates every target and detects conflicts before any state is created; the mutation re-checks under the lock. Retested by `an_unmanaged_target_is_never_overwritten_without_force` and `symlinked_roots_and_targets_are_refused_before_any_write`, both asserting no `.postquay`.

2. **Concurrent creators could fail a legitimate install.** `ensure_dir` used `fs::create_dir` and mapped `AlreadyExists` to `write_failed`. Handled `AlreadyExists` and re-canonicalised the component. `concurrent_installs_keep_both_roots` proves two concurrent installs keep both roots; mutations also serialise on `.postquay/skills.lock` so the manifest read-modify-write cannot lose an entry.

3. **A regular file in an intermediate path component was treated as "missing".** With `.agents` as a regular file, `safe_path` joined past it and only failed later, after `.postquay` existed. `safe_path` now refuses a non-directory intermediate component as `invalid_project`; `a_non_directory_component_is_refused_before_any_write` covers it.

4. **`--project ..` was accepted.** `canonical_project` now refuses any `ParentDir` component, as the design's "`--project ..`-style escapes" require. Covered by `missing_escaped_or_non_directory_projects_are_refused`.

5. **Crash leftovers accumulated.** Stale `.postquay-tmp-*` files in a target directory and in `.postquay` are removed under the lock on the next mutation; `a_stale_temp_file_is_cleaned_by_the_next_install` covers both.

6. **The crash-window recovery was untested and one state was mislabelled.** A manifest whose recorded digest is stale while the file already holds the bundled bytes is now reported `update_available` (not `modified`) with no diff, and `update` completes it and records the digest. Covered by `a_crash_between_renames_is_reported_and_completed`.

7. **The operator-session test initially passed through.** The test's inherited fd 3 kept `FD_CLOEXEC` when the memfd happened to be fd 3, so the child saw no session. The harness now mirrors `session::spawn`: `dup2` to 3 and clear `FD_CLOEXEC`. This was a test defect, not a production defect; `skills_are_refused_inside_an_approved_session` now proves exit 5.

8. **`skill_unmanaged` named `skills install` without `--force`.** That command would itself refuse the unmanaged files; the description now names `postquay skills install --force`.

9. **`host_required` was missing from `postquay --help`.** Added, with the five host names and `all`; `tests/cli.rs` asserts the documented spellings and codes.

10. **`FILE_MODE` was unused on Windows.** Gated with `cfg_attr(not(unix), allow(dead_code))`; the Windows cross Clippy is clean.

## Deviations and residual risks (recorded, not defects)

- **Default host registration.** Without `--host`, `plan`/`install` target the roots already present; a present shared `.agents/skills` with no manifest is registered for all three hosts that discover it, because the copy is shared. Explicit `--host` records only that host. Documented in `docs/agents.md` and `README.md`.
- **`plan`'s diff carries the operator's own skill-file bytes.** The approved plan requires a bounded diff for managed `modified`/`update_available` files, so the "content-free apart from project-relative paths and digests" clause is read as no unrelated content, no absolute target paths and no credentials or messages. `mutation_outputs_carry_paths_and_digests_but_no_skill_content` proves install/update/uninstall output and the conflict error carry no unrelated or edited content and no absolute target path; the plan diff itself is the operator's own file.
- **A first install interrupted before the manifest exists leaves unmanaged files.** The plan's crash-recovery sentence ("the next plan reports the half-written files as `update_available` or `modified` and install completes them") holds when a manifest exists; for a first install the manifest is absent and the strict "an unmanaged file is never touched without `--force`" rule wins, so the documented recovery is `postquay skills install --force` (or removing the partial copy). This is the safe reading of the binding conflict rule and is recorded as a residual.
- **The advisory lock file `.postquay/skills.lock` remains after the last uninstall.** `.postquay/skills.json` is deleted when no entry remains; the empty lock file is our own state, not a skill file.
- **Path-race window.** Canonicalisation and containment are re-checked before every write, but a path swapped between the check and `fs::rename` is not eliminated (no `openat`/`O_NOFOLLOW` write path), matching the existing file-pool discipline. Native macOS and Windows path acceptance is deferred to F-065.
- **No migration** (S9-R1: server 001–015 and local 001–015 stay byte-identical). The as-built note `docs/sprints/as-built/S09/F-050.md` is the integrator's step; this pass must not write it.
- All fixtures are synthetic and disposable, every test passes an explicit temp `--project`, and no test or script runs `postquay skills` against this repository or a user-global host path (S9-R4). No hook, clock override or production content is added (S9-R8). No real coding host or model credit is used (S9-O1).

## Retests (this pass)

- `cargo fmt --check` clean.
- `cargo clippy --locked --all-targets -- -D warnings` clean.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -q -- -D warnings` exit 0.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 CC_aarch64_apple_darwin=aarch64-apple-darwin-clang AR_aarch64_apple_darwin=aarch64-apple-darwin-ar cargo clippy --locked --all-targets --target aarch64-apple-darwin -q -- -D warnings` exit 0.
- `cargo test --locked --test skills`: 25 passed, 0 failed.
- `cargo test --locked --test cli`: 26 passed, 0 failed.
- `cargo test --locked --bin postquay skills::`: 5 passed.
- `python3 scripts/verify.py` exit 0: ledger check, skill-drift check, 10 script tests and 12 Python preview tests OK (3 skipped), `cargo fmt --check`, Clippy, build, `cargo test --locked` with 1388 passed across 83 result lines and 0 failures, and both `git diff --check` gates.

Platform limits: Linux native for path, conflict, atomicity, ownership, concurrency and session refusal. Windows x64 and macOS ARM64 are strict cross Clippy only; their native path, permission and session acceptance remains F-065.

Verdict: clean
