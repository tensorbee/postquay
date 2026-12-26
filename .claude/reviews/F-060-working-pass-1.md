# F-060 working review, pass 1

**Reviewed revision:** working tree at `68ac7cb` (`sprint/s11`) with the uncommitted F-060 changes. No production code, migration, `Cargo.toml` or `Cargo.lock` change is part of this story.

**Reviewed files**

- New: `docs/guide/index.html`, `tests/guide.rs`, `tests/release_reproduction.rs`, `docs/release/RELEASE_CANDIDATE.md`, `docs/release/RELEASE_DECISION.md`
- Updated: `README.md`, `docs/installation.md`, `docs/delivery.md`, `docs/experience.md`, `docs/agents.md`, `docs/digitalocean.md`, `docs/host-pilot.md`, `docs/hld/16-development-backlog.md`
- Records: `.claude/reviews/F-060-working-pass-1.md`, `.claude/scratch/F-060-progress.md`
- Not edited: `docs/sprints/BACKLOG.md` and `docs/sprints/CURRENT_SPRINT.md` (pre-existing integrator changes), `docs/sprints/SPRINT_PLAN.md`, `docs/sprints/SPRINT_TRACKER.md`, `docs/sprints/AS_BUILT.md`, `docs/sprints/as-built/` and `.claude/plans/`.

## Scope

F-060 delivers the S11-O2 offline HTML operator guide, the guide drift and self-containment test, the release candidate record, the separate conditional release decision, the Linux reproduction of a fresh local deployment plus the two-machine handover and retention recovery, and the supporting documentation updates. It adds no server migration (015) and no local migration (19) (S11-R2), produces no tag, upload, deployment, production key, notarisation or live-host contact (S11-O3), and does not edit the ledger status.

## Acceptance trace

- **Guide is one self-contained offline HTML file with inline CSS, TOC, print styling and sections 1–11.** `docs/guide/index.html` carries `<!doctype html>`, inline `<style>`, a skip link, semantic headings, a `class="toc"` table of contents, a `@media print` stylesheet and sections for overview/support matrix, server setup, client install, login startup, accounts/channels, TUI, coding agents, updates/recovery, legacy migration, troubleshooting/exit codes and release status/gaps.
- **Every guide command is real.** `tests/guide.rs` extracts each `postquay` line from `<code class="cmd">` and `<pre class="cmd">` blocks, parses `postquay --help` into literal verb paths and flags, and fails on any unknown verb or flag. It requires coverage of `serve`, `backup`, `login`, `channel`, `bind`, `tui`, `demo`, `doctor`, `self update`, `self rollback`, `self snapshot`, `service`, `session launch`, the agent contract verbs, `skills install`, `wake configure`, the legacy inventory/import/cutover commands, `queue list` and `sync status`. The guide was updated to include `agent wait`, and every command in the final file matches the shipped help surface.
- **Self-containment and Windows boundary.** The test asserts no `<script>`, no external `href`/`src`, no `url(http...)`, no `@import`, no `@font-face`, no `<img>`, no Windows command term (`install.ps1`, `powershell`, `pwsh`, `cmd.exe`, `.exe`, `winget`, `choco`, `setx`, `%localappdata%`, `programdata`, `system32`) and exactly the one statement “Windows is not supported in this release” (S11-O1). It also checks `sh -n packaging/install.sh` and that the guide shows the POSIX installer entry point without Bash-only syntax in command blocks.
- **README entry point.** `README.md` links the guide and records the 0.1.0 support matrix plus links to the release candidate and decision.
- **Release candidate.** `docs/release/RELEASE_CANDIDATE.md` contains the support matrix (Linux x86-64 passed locally; Linux arm64 and macOS pending F-065 CI; Windows deferred by S11-O1), residual risks, upgrade notes, the migration gate (server 015, local 19, no F-060 migration), the `docs/installation.md` § Release evidence checklist with exact commands and latest local results, the evidence table and every external gap with its owner: S5-O1, S9-O1, S10-O1, S11-O3, S11-O4 and S11-O1.
- **Release decision.** `docs/release/RELEASE_DECISION.md` records S11-R10: `decision: conditional`, `shipping:false`, `tag:none`, `publish:none`, `deploy:none`, version `0.1.0`, kept separate from shipping, with the conditions that must be recorded before approval.
- **Guide reproduction.** `tests/release_reproduction.rs` starts one real `postquay serve` on loopback and one real `postquay service start` in disposable directories, runs `serve --check-config` (proving it creates no database), creates and binds a local channel, starts and stops it, and runs `doctor --json` at schema 19 with all ten checks `ok`. Both children are stopped by drop guards. `tests/exit_s09.rs` reproduces the two-home ask/answer/consented handover; `tests/exit_s08.rs` reproduces retention recovery with the returning laptop, the exported deletion log and a restored backup. All three are under the 120 s budget (S9-R7) and recorded in the release candidate.
- **Documentation updates.** `docs/installation.md`, `docs/delivery.md` (§ Platforms and drills 1, 2, 8, 9 and 11), `docs/experience.md`, `docs/agents.md`, `docs/digitalocean.md` (§ Backup and restore runbook), `docs/host-pilot.md` (§ Residual gaps) and `docs/hld/16-development-backlog.md` § S11 F-060 now point at the guide, the release candidate and the decision and record the platform status.

## Issues found and fixed

1. **Guide parser missed wrapped signatures.** The first test pass failed on `backup restore --deletions` because continuation lines are indented at 16, 25 or 34 spaces and flags can be wrapped in `(` or `[`. Fixed by treating shallow continuations (16–31 spaces) as signature text and deep continuations (32+ spaces) only when the trimmed line starts with `(`, `[` or `|`, and by trimming bracket characters from flag tokens.
2. **`--version` signature had no path.** The parser treated a leading flag-only signature as an empty path, so the required `postquay --version` coverage failed. Fixed by using the first flag token as the path for `--version` and `--help`.
3. **Mixed-case placeholder broke wrapped flags.** `OWNER=AGENT,INFRA=AGENT` was mistaken for an inline description and stopped flag collection before `--json`. Fixed by restricting the description stop to purely alphabetic mixed-case words such as `Read`.
4. **Installer POSIX check scanned prose.** The Bash-only assertion flagged the word “local” in ordinary prose. Fixed to scan only the extracted command blocks.
5. **Missing `agent wait` in the guide.** The required verb coverage failed; added the real `postquay agent wait --timeout 30 --after-seq 10 --json` command and `agent inbox --limit` to the worked example.
6. **Per-host worked-example reference.** Added an explicit sentence that section 7.9 applies to every host, satisfying the per-host subsection requirement without duplicating the long example five times.
7. **Unused import in the reproduction test.** Removed `std::io::Write`.
8. **Parallel test flake observed.** `tests/journal_schema.rs` failed once when run in parallel with `tests/release.rs` and passed on three isolated re-runs and in the final `verify.py` run. No F-060 code touches the journal or update state; the observation is recorded in the release candidate rather than hidden.

## Retests and evidence

| Command | Result |
|---|---|
| `cargo test --locked --test guide` | 2 passed, 0 failed, 0.01 s |
| `cargo test --locked --test release_reproduction` | 1 passed, 0 failed, 0.72 s |
| `cargo test --locked --test exit_s11` | 1 passed, 0 failed, 83.13 s |
| `cargo test --locked --test exit_s09` | 1 passed, 0 failed, 6.28 s inner / 6.88 s wall |
| `cargo test --locked --test exit_s08` | 1 passed, 0 failed, 4.75 s inner / 5.14 s wall |
| `cargo test --locked --test installer` | 15 passed, 0 failed, 2.37 s |
| `cargo test --locked --test self_update` | 8 passed, 0 failed, 60.81 s |
| `cargo test --locked --test doctor` | 7 passed, 0 failed, 0.59 s |
| `cargo test --locked --test release` | 14 passed, 0 failed, 50.01 s |
| `cargo test --locked --test journal_schema` | 5 passed, 0 failed, 0.64 s |
| `cargo fmt --check` | clean |
| `cargo clippy --locked --all-targets -- -D warnings` | clean |
| `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -q -- -D warnings` | clean |
| `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 CC_aarch64_apple_darwin=aarch64-apple-darwin-clang AR_aarch64_apple_darwin=aarch64-apple-darwin-ar cargo clippy --locked --all-targets --target aarch64-apple-darwin -q -- -D warnings` | clean |
| `python3 scripts/verify.py` | exit 0; 103 `test result: ok` suites; ledger, skill drift, Python preview, formatting, Clippy, build, full tests and diff checks passed |

The manual fresh local deployment from the guide also produced `livez:{"status":"ok"}`, `readyz:{"status":"ready"}`, a local channel with one binding, `doctor --json` with schema 19 and all checks `ok`, a stopped channel and a stopped service; no server or client process remained. The commands and results are recorded in the release candidate.

## Recovery, stale state, concurrency, redaction and unsupported platforms

- **Stale state:** the guide documents `STALE` coordination reads older than 30 seconds, stale/consumed previews, stale or overflowing snapshots, the pinned confirmation IDs and the resize/mutation gates. The guide test keeps the command surface from drifting.
- **Concurrent writes:** the release candidate records the concurrent-updater and lock tests; the guide documents `update_in_progress` and the receipt-based recovery for uncertain sends.
- **Failed operations:** the guide’s troubleshooting section lists the exit-code contract and the frequent error codes; the release candidate records tampered, expired, replayed, low-disk, locked-executable and failed-health-check results.
- **Crash recovery:** the guide documents the fsynced restart journal phases and recovery by `self update` or `service start`; `tests/exit_s11.rs` interrupts an updater and recovers it.
- **Redaction:** the guide uses placeholders and generic paths, and the release candidate records only versions, targets, counts, timings and test names. No body, subject, attachment name, token, key, header or real local path is recorded. `tests/guide.rs` asserts no external resource loads.
- **Unsupported platforms:** the guide has one Windows-not-supported statement and no Windows command; macOS is recorded pending until F-065’s CI runs (S11-O4); Linux arm64 is pending CI/cross-build; Windows is deferred by S11-O1. Strict cross-Clippy for both targets is clean.

## Platform limits

- Native execution and the fresh-deployment, handover, retention and update drills are Linux x86-64 only.
- macOS native evidence is pending F-065’s `macos-native` CI job; only strict cross-Clippy for `aarch64-apple-darwin` was run here.
- Windows native evidence is deferred by S11-O1; only strict cross-Clippy for `x86_64-pc-windows-gnu` was run here.
- The live DigitalOcean pilot (S5-O1), live coding hosts (S9-O1), the real legacy share (S10-O1), the key ceremony, notarisation and stable URL (S11-O3) remain external operator gaps.

Verdict: clean
