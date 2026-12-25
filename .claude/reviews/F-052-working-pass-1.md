# F-052 working review, pass 1 (DeepSeek)

Reviewed: `sprint/s09` working tree (no F-052 commit; `c3995ac` is the latest
commit, `F-051 Notifications and wake receipts`). Scope: F-052 only, the
five-host compatibility pilot. Read `CLAUDE.md`, `.claude/WORKFLOW.md`,
`.claude/plans/F-052-design.md`, the S09 rulings (S9-O1, S9-R2, S9-R4, S9-R7,
S9-R8), the F-052 acceptance entry in `docs/hld/16-development-backlog.md`,
the existing F-049/F-050/F-051 code and tests, and the S09 sprint plan.

## Scope and diff

New files:

| Path | Lines | Purpose |
| --- | --- | --- |
| `scripts/host_pilot.py` | 578 | stdlib-only operator harness; prepares a disposable project, records versions, installed paths and digests, step outcomes and wake modes; only `<binary> --version` is ever executed |
| `scripts/test_host_pilot.py` | 482 | 15 stub-driven unittest cases: schema, redaction, refusals, `--version`-only, import side-effect freedom |
| `docs/host-pilot.md` | 227 | operator runbook, six steps, refusal table, wake evidence, results schema, residual gaps |
| `tests/exit_s09.rs` | 1852 | Linux exit demonstration: five synthetic host profiles on one channel, one server, one issuer, two homes |
| `tests/support/host.rs` | 191 | fixed POSIX shell driver launched through `postquay session launch` (Unix only) |

Tracked edits: `README.md`, `docs/agents.md`, `docs/coordination.md`,
`docs/delivery.md`, `docs/hld/16-development-backlog.md`, and
`tests/support/mod.rs` (`#[cfg(unix)] pub mod host;`). `docs/sprints/BACKLOG.md`
and `docs/sprints/CURRENT_SPRINT.md` were already modified before this story;
this pass did not touch them. No product source, CLI verb, IPC name,
`Cargo.toml`, `Cargo.lock` or migration changed. Server schema stays 15 and
local schema 16.

## Requirements checked

- S9-O1: `tests/exit_s09.rs` never launches codex, claude, antigravity, opencode
  or omp. Both drivers are fixed `/bin/sh` scripts run through the approved
  session path; the only host-like binary is the synthetic launcher. The
  harness invokes `<binary> --version` only; `scripts/test_host_pilot.py` proves
  the stub host is called once with `--version` and never with a pilot step.
- S9-R2: results are written inside the operator-named project (atomic 0600);
  a host stays `local_notification` until `wake status` reports `mode:"host"`,
  the matching host label and `verified:true`; `unsupported` is recorded from
  the content-free `unsupported_host` failure class; POSIX drivers go through
  `postquay session launch`.
- S9-R4: every automated skill install uses a `tempfile` project; this
  repository is never a `--project`.
- S9-R7: one test channel, one server, one issuer and the same pair of homes;
  each profile gets its own temp project and bindings. The test never prints
  `SKIPPED` (a missing disposable Secret Service panics with a named tool
  requirement). Runtime is 6.5 s in the full verify run, well under 120 s.
  Service guards and explicit `stop` calls end both daemons; the server is
  stopped gracefully; the keyring child is waited.
- S9-R8: no hooks and no content. The test sweeps captured stdout/stderr,
  `wake status`, the snapshot, every wake row and both databases for synthetic
  bodies, subjects, the launcher path and tokens, and asserts no
  `CARGO_MANIFEST_DIR` path leaks. The results schema carries only versions,
  project-relative paths, digests, step outcomes and wake modes.

## Five-profile evidence

For each of codex, claude-code, antigravity, opencode and omp the test:

1. installs the bundled skill through F-050 into the host's project root and
   asserts the four managed files, their digests and the project manifest;
2. runs a context-only session and checks `protocol`, `commands`, `limits` and
   `features.wake {mode:"local", enabled:false}`;
3. triages the addressed inbox, sends one synthetic question, reads the receipt
   and checks the handler's adopted membership and inbox;
4. claims and answers the question in one session (fencing 1, lease, answer
   receipt);
5. asks a fresh takeover question that creates a requester-held work item, then
   commits a standalone `status` handover reference and completes a consented
   offer/accept: `state:"committed"`, one `work_transferred` event, work
   revision 2, unchanged channel generation, distinct work IDs across profiles;
6. runs the four refusals: unknown verb `unsupported_command` exit 2, raw IPC
   `{"version":2,...}` `unsupported_protocol` exit 2 before dispatch, operator
   `channel stop` inside a session `operator_forbidden` exit 5, and
   `history preview` inside a session `operator_forbidden` exit 5, none opening
   another surface or changing the channel.

The fifth profile (codex) then proves the F-051 wake chain: one fixed launcher
with fixed argv, one launch for the first addressed message, a duplicate that
coalesces (`coalesced=1`, no second launch), a session that sets
`session_started` and verifies the binding, a second message whose body carries
`$(touch …)`, backticks and newlines and still launches with the exact fixed
argv and creates no file, and a launched-but-unanswered wake cancelled with the
content-free `channel_stopped` class after the device grant is revoked and the
channel is stopped. No third launch follows and a refused session never revives
the cancelled wake.

## Issues found and fixed during the pass

- The coalescing assertion raced the service thread: the second wake row can be
  visible after the ingest transaction commits but before the coalesce stage
  lands. The test now waits up to 20 s for `coalesced=1` and an unrequested
  duplicate before asserting the single launch. Six consecutive focused runs
  and the full suite are green.
- The harness read `installed_digest` from `skills install`, but install returns
  `digest` (`installed_digest` is the `plan` shape). Fixed to `digest`, matching
  `tests/exit_s09.rs` and `src/skills.rs::skill_values_with_actions`.
- The harness expected `roster` to return `memberships` with `origin`. A remote
  pilot channel returns `agents` (the server roster with local binding counts),
  and `bind` is the real locality check. The harness now accepts `agents` or
  `memberships`, requires two members, and lets `bind` refuse `unknown_agent`.
- The harness summary named the default results file even with `--record`; it
  now prints the actual path.
- The runbook's disposable setup now redeems the invitation from the second
  agent's own home, names the remote `roster` invocation, and adds `--json` to
  the operator refusal commands.

## Retests and evidence

- `cargo test --locked --test exit_s09` → 1 passed, 6/6 consecutive focused runs
  green, 6.5 s in the full suite.
- `python3 -m unittest discover -s scripts` → 25 tests OK (15 harness tests plus
  the existing preview tests); the second discovery → 12 tests OK.
- `python3 scripts/verify.py` → exit 0 (`/tmp/opencode/verify_s09_final.log`):
  88 `test result: ok` lines, 1413 passed, 0 failed, no `FAILED` line; `cargo
  fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`,
  `cargo build --locked`, `git diff --check` and `git diff --cached --check`
  clean.
- Strict cross Clippy: `x86_64-pc-windows-gnu` and `aarch64-apple-darwin` both
  exit 0 with the Zig wrappers and `LIBSQLITE3_SYS_USE_PKG_CONFIG=1`.
- `python3 scripts/sprint_workflow.py check` is unaffected by this story (no
  ledger edits); the pre-existing ledger modifications were left alone.

## Residual gaps (documented, not defects)

- Antigravity and OMP binaries are not installed on this machine, so their live
  runs are `blocked`; their automated synthetic profiles still run.
- Every live run is operator-owned and recorded as an external gap; no
  automated test invokes a real host.
- The synthetic server's admin device revocation surfaces on the client as
  `invalid_token` (a reauthentication pause), not `grant_revoked`; the exit test
  therefore cancels the pending wake through the documented channel-stop path
  and records `channel_stopped`, while F-051's `grant_revoked` class remains
  covered by its unit path. `docs/host-pilot.md` records this precisely.
- Native macOS and Windows host acceptance is deferred to F-065; the POSIX
  driver is gated to Unix and both cross targets pass strict Clippy.

No blocking or correctness issue remains. The story meets the F-052 acceptance
clauses, the S9 rulings and the plan's exclusions.

Verdict: clean
