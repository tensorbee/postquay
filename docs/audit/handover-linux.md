# Postquay Audit Handover (macOS -> Linux)

This document hands over the ongoing independent audit of Postquay from macOS to a Linux machine so Round 40+ can continue natively without Docker.

## 1. Current State

- **Repository / branch:** `audit` (pushed to `origin/audit`; `main` untouched).
- **Latest verified product commit:** `3794513` (`PQ-086 fix what the reviews of cycle 39 found`).
  - This handover doc + `progress.md` update is a docs-only commit immediately on top of `3794513` (no product, test, or `web/dist` changes since `3794513`).
- **Clean rounds in a row:** `0 of 2`.
- **Next round:** **Round 40** (13 specialist passes against `HEAD`, or `3794513` — product code is identical).
- **Next free own finding ID:** `PQ-093`.
- **Deferred findings (with written rationale in [findings.md](findings.md)):** `ARCH-01`, `PQ-079`.
- **Unproven items (GitHub Actions / CI only):** `C6-OPS-003`, `TESTB33-001`, `TESTB35-001`.
- **Server schema version:** `20` (`src/server/schema/020_upload_retired.sql`, `deploy/pilot-check.sh` `EXPECTED_SCHEMA=20`).
- **Local journal schema version:** `19`.
- **Platform verification matrix at `3794513`:**
  - **macOS arm64:** 77/77 Rust test suites, Clippy (`-D warnings`), `scripts/verify.py`, 88 web Vitest tests, `web/dist` parity, Chrome + axe-core WCAG 2.2 AA (`problems 0`), zero leftover processes.
  - **Linux arm64:** 77/77 Rust test suites, Clippy (`-D warnings`), 57/57 CLI+TUI walkthrough (`docs/audit/workflows/walk.py`, `failed 0 of 57`).
  - **Windows x86-64 (`x86_64-pc-windows-gnu`):** Compiled and Clippy-linted (`windows lint 0`), **not executed**.
  - **Linux x86-64, Intel Mac, Windows runtime:** Untested until run on Linux x86-64 / GitHub Actions CI.

## 2. Hard Limits & Rules

Follow `AGENTS.md`, `CLAUDE.md`, `.claude/WORKFLOW.md`, and the audit rules (archived on the Mac at `~/Downloads/postquay-review-loop.md`):

- Never push, open a PR, publish, or deploy without explicit user approval.
- Ask before breaking public API changes, scope changes, destructive operations, or major architectural replacements.
- Use only synthetic messages and throwaway stores. Never touch real mailboxes, production servers, real credentials, or the operator's real keyring. On Linux, run client tests inside a disposable `dbus-run-session` + `gnome-keyring-daemon` or throwaway `POSTQUAY_HOME`.
- Keep the TUI: fix bugs only, add no features. No Apple signing. Licences name only `TENSORBEE Limited`. Do not change git author settings.
- Keep `skills/postquay` and `skills/postquay-coordinator` separate (product assets; dev tasks must work without installing Postquay).
- Never weaken a test or invent a result. Report untested platforms and GitHub-only items precisely.

## 3. Verification Evidence at `3794513` (for `review-context/evidence.md`)

On product commit `3794513`, all passing:
- Full Rust test suite on Linux arm64 (`77 of 77`) and macOS arm64 (`77 of 77`), Clippy (`--all-targets -- -D warnings`) on both, `scripts/verify.py` (including `web/dist` parity and Python tests), and 88 web Vitest tests (including axe checks).
- Windows cross-compile lint (`cargo clippy --locked --target x86_64-pc-windows-gnu --all-targets -- -D warnings`): `0`.
- Full 57-step Linux CLI + TUI walkthrough (`docs/audit/workflows/walk.py`): `failed 0 of 57`.
- Real Chrome + axe-core WCAG 2.2 AA browser checks (including 180 channels / 61 agents, 300-char words at 375 px, 64-char names across 5 pages at 320/375/1280 px, multi-org password picker): `browser 0`, `problems 0`.
- **Cycle 39 mutation proofs:** All new/extended Cycle 39 tests were proven to fail cleanly when their fixes were removed in a scratch copy (`LC39B-001`/`ARCH39-001`, `LC39B-002`, `LC39-01`, `LC39C-01..03`, `LC39D-01..04`, `SC39-001..002`, `3SM39-01..02`, `C39-OPS-001..003`, `CLI39-001`, `WT39-01`, `ARCH39-002`, `TESTB39-003`; `TESTA39-001`/`TESTB39-001` migrated 265 live SQLite `Connection::open` sites across 52 test files to 5 s `busy_timeout`; `TESTB39-002` added `ChildGuard`/`SentinelFile` in `tests/self_update.rs` and `Drop for PtyRun` in `tests/profiles.rs`).
- Earlier cycles (1–38): See [findings.md](findings.md), [progress.md](progress.md), and [baseline.md](baseline.md). Performance benchmarks were last reliably measured after cycle 7 (`baseline.md`) and must be re-run at the end of the audit on an idle machine.

## 4. Linux Host Setup (Native — No Docker Needed)

### 4.1 System Packages (Debian / Ubuntu)
```bash
sudo apt-get update
sudo apt-get install -y --no-install-recommends \
  build-essential pkg-config libssl-dev libsqlite3-dev sqlite3 \
  ca-certificates curl git rsync jq procps strace \
  dbus gnome-keyring python3 python3-venv \
  gcc-mingw-w64-x86-64 caddy nftables
```
Also install Node.js 20+ (with `npm`) and Chromium or Google Chrome (for the browser + axe-core WCAG 2.2 AA check).

### 4.2 Rust Toolchain & Cross-Lint Target
```bash
rustup component add clippy rustfmt
rustup target add x86_64-pc-windows-gnu
# Optional security/licence checks used in scripts/verify.py / final report:
cargo install --locked cargo-audit cargo-deny
```

### 4.3 Python Virtual Environment
Create a venv (e.g. `~/pq-audit/venv`) with the exact packages used on macOS:
```bash
python3 -m venv ~/pq-audit/venv
~/pq-audit/venv/bin/pip install \
  linkify-it-py==2.2.3 markdown-it-py==4.4.0 mdit-py-plugins==0.8.0 \
  mdurl==0.1.2 pillow==13.0.0 platformdirs==4.16.0 pyfiglet==1.0.4 \
  Pygments==2.21.1 pyte==0.8.2 PyYAML==6.0.5 rich==15.0.0 \
  textual==7.5.0 typing_extensions==4.16.0 wcwidth==0.9.6
```

### 4.4 Web Dependencies
```bash
cd web && npm ci
```

### 4.5 Verification Commands on Linux
- **Full local verification (`scripts/verify.py`):**
  ```bash
  ~/pq-audit/venv/bin/python3 scripts/verify.py
  ```
- **Rust Clippy (Linux + Windows cross-lint):**
  ```bash
  cargo clippy --locked --all-targets -- -D warnings
  cargo clippy --locked --target x86_64-pc-windows-gnu --all-targets -- -D warnings
  ```
- **Full 77 Rust suites (with disposable D-Bus keyring for `profiles` / `credential_store`):**
  ```bash
  dbus-run-session -- cargo test --locked
  ```
  (Note: `tests/native_macos.rs` is macOS-only `#[cfg(target_os = "macos")]` and compiles as 0 tests on Linux.)
- **57-step CLI + TUI walkthrough:**
  ```bash
  cargo build --locked
  ~/pq-audit/venv/bin/python3 docs/audit/workflows/walk.py --binary target/debug/postquay
  ```
- **Optional archive from macOS:** The original macOS scratchpad helper scripts (`cycle.sh`, `extra.py`, `half.txt`, `pw/walk.mjs`, `browser.mjs`) remain archived on the Mac at:
  `~/.claude/projects/-Users-atulsharma-Documents-dev-projects-tensorbee-postquay/audit-tools/scratchpad-tools.tgz`
  (24 MB) and the full audit rules at `~/Downloads/postquay-review-loop.md`. If you copy that archive to Linux, update the hardcoded `S=` / `R=` paths inside `cycle.sh` and `extra.py` to your Linux scratchpad and repo directories.

## 5. How to Run Round 40+

All 8 base briefs and the report JSON schema are already tracked in git at [briefs/](briefs/) (`c1-1-local-core.md` .. `c1-8-architecture-performance-tests.md` and `schema.json`).

### 5.1 Export Read-Only Snapshot & Generate 13 Briefs (Round N, starting at 40)
1. Ensure `git status --porcelain` is empty on branch `audit`.
2. Export a read-only copy of `HEAD` to `$S/neon` (excluding `docs/audit/cycles` and `docs/audit/workflows`):
   ```bash
   chmod -R u+w "$S/neon" 2>/dev/null || true
   rm -rf "$S/neon" && mkdir -p "$S/neon/review-context"
   git archive audit | tar -x -C "$S/neon" --exclude 'docs/audit/cycles' --exclude 'docs/audit/workflows'
   cp docs/audit/findings.md docs/audit/baseline.md docs/audit/coverage.md "$S/neon/review-context/"
   rm -f "$S/neon/docs/audit/findings.md" "$S/neon/docs/audit/progress.md" "$S/neon/docs/audit/coverage.md"
   git diff b1be06b..audit -- . ':!docs/audit' ':!web/dist' ':!web/package-lock.json' > "$S/neon/review-context/changes.diff"
   cp "$S/evidence.md" "$S/neon/review-context/evidence.md"
   chmod -R a-w "$S/neon"
   ```
3. Split the 8 base briefs into the **13 specialist passes** (matching cycles 22–39):
   - `1-local-core`: `src/messages.rs` (non-test) + `src/service.rs` lines 1..~4000 (`LC{N}-`)
   - `1b-local-core-files`: `src/retention.rs`, `src/journal.rs`, `src/bindings.rs`, `src/spool.rs`, `src/file_io.rs`, `src/domain.rs`, `src/contract.rs`, `src/ipc/{mod,unix,windows}.rs` (`LC{N}B-`)
   - `1c-local-core-service`: `src/service.rs` lines ~4000..~12900 (`LC{N}C-`)
   - `1d-local-core-service`: `src/service.rs` lines ~12900..`mod tests` (`LC{N}D-`)
   - `2-sync-client`: (`SC{N}-`)
   - `3-server-messaging`: (`3SM{N}-`)
   - `4-server-security`: (`4SS{N}-`)
   - `5-operations`: (`C{N}-OPS-`)
   - `6-cli-agents`: (`CLI{N}-`)
   - `7-web-tui`: (`WT{N}-`)
   - `8-architecture-performance-tests`: structure, dependencies, performance, resource use (`ARCH{N}-`)
   - `8b-tests-server`: `tests/{server*,exit_*,web,sync,operational*,backup}.rs`, `tests/support/`, `web/src/**/*.test.*` (`TESTA{N}-`)
   - `8c-tests-client`: all other `tests/*.rs`, `scripts/`, `.github/workflows/` (`TESTB{N}-`)

### 5.2 Execute Review, Remediate, Prove, Verify, Commit
1. Give each brief to a **fresh, read-only reviewer** (subagent or separate session) with no knowledge of implementer history. Each writes one schema-valid JSON file (`docs/audit/briefs/schema.json`) to `$S/rev/claude/cN-<name>.json`. A missing or invalid report means the round is incomplete, not clean.
2. Verify every reported finding against real code before accepting. Record **all** findings (including rejected ones with reasons) in `docs/audit/findings.md`.
3. Fix every confirmed P0–P3 at its root cause with a regression test (P4s may be deferred only with written rationale, though all confirmed P4s through Cycle 39 have been fixed). Reread your full diff before running the full suite.
4. **Mutation-prove every new/extended test:** copy the working tree to a scratch directory, revert each fix cleanly, and verify each test fails without its fix; delete the scratch copy afterward.
5. After any `web/src/` change, run `cd web && npm run build` and commit `web/dist`.
6. Run `scripts/verify.py`, Clippy (Linux + Windows `x86_64-pc-windows-gnu`), full Rust suites (`dbus-run-session -- cargo test --locked`), 57-step walkthrough (`walk.py`), and Chrome + axe-core WCAG 2.2 AA check.
7. Copy all 13 reports to `docs/audit/cycles/N/<name>.json`, update `docs/audit/{findings,coverage,progress}.md`, and commit locally on `audit`.

## 6. Finish Criteria

1. Stop reviewing **only after two consecutive complete 13-pass rounds on the same unchanged commit** find no new or reopened actionable defects. Any production change resets clean passes in a row to `0 of 2`.
2. Once at `2 of 2` clean rounds:
   - Run the final walkthrough of web, CLI, and TUI, capture screenshots, and run WCAG 2.2 AA checks.
   - Rebuild comparison binaries `pq-base` (`6cfe5ac`) and `pq-c1`..`pq-c10` from their commits, run `docs/audit/bench.py` on an idle machine, and update `docs/audit/baseline.md`.
   - Write `docs/audit/final-report.md` with verdict `PASS` or `BLOCKED`, naming every model that reviewed each round:
     - Cycle 1 (server security & server messaging): Codex `gpt-6.3-astra`; rest of Cycle 1 & Cycles 2–4 & Cycle 5 local core: Antigravity (`agy`) Gemini Neon; rest of Cycle 5: Codex `gpt-6.2-sol` (server security refused by provider); Cycles 6–34: Claude subagents; Cycles 35–39: Antigravity Gemini Neon (high effort) read-only subagents; Cycle 40+: record the model used on Linux.
   - Explicitly list everything left unproven (`C6-OPS-003`, `TESTB33-001`, `TESTB35-001`, Windows runtime/CI, Intel Mac, and macOS/Linux arch coverage).
   - Commit locally and **ask the user before pushing or opening a PR**.
