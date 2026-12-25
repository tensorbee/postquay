# S09 design rulings (coordinator)

Plans reviewed: `.claude/plans/F-049-design.md`, `F-050-design.md`, `F-051-design.md`, `F-052-design.md` (DeepSeek). All four are accepted with the rulings below. Rulings override plan text where they differ. All earlier rulings (S03 to S08) stay binding.

## Operator decisions

- **S9-O1. Live five-host pilot is an operator runbook.** Coordinator default, consistent with S5-O1; the operator may override. Automated tests and scripts never launch a real coding host (codex, claude, opencode, antigravity, omp) or spend model credits. The harness may run `<binary> --version` only. Antigravity and OMP are not installed on this machine; their live runs are recorded `blocked`.

## Rulings

- **S9-R1. Migrations.** F-049: none. F-050: none. F-051: local 16 only. F-052: none. Server 016 and local 17 are unused. Server 001-015 and local 001-015 stay byte-identical.
- **S9-R2. Open decisions.** Every recommended option in the four plans is accepted:
  - F-049: extend `context` (no `capabilities` verb); keep `--stdin` (the brief's `--stdin-json` is withdrawn); claim, renew and release take an optional body with a CLI-minted, echoed `operation_id`; `wait` is 1-300 s with a `SECS + 5 s` client budget; `--after-seq` defaults to the head at call time; `inbox --open` excludes only `resolved`; `context.commands` is the documented verbs intersected with the grant and the binding's capability.
  - F-050: `.agents/skills` for opencode; `.postquay/skills.json` sidecar manifest only; a bounded diff in `plan`; uninstall with a user edit is exit 0 `partial`; install without `--host` uses the roots already present, else `host_required`; `skill_conflict` is exit 6; refused inside a session with `operator_forbidden`.
  - F-051: launcher stored in `wake_settings`; local notification is the durable `notified_at` record, the `W` view and a terminal bell (OS notifications are a recorded residual gap); fixed launcher arguments only; terminal confirmation or `--yes` to enable; a wake-only activity view; no server receipts; keep the newest 500 records per binding, for 30 days.
  - F-052: operator-run live pilot; results file in the operator-named project directory; `local_notification` until verified; a POSIX shell driver through `postquay session launch`; Antigravity and OMP recorded `blocked`, but their automated profiles still run.
- **S9-R3. A verified wake needs a causal window.** `session_started_at` is written only from a real `authorize_session` for that binding. It counts toward `wake_settings.verified_at` only when the session authenticates within `max_runtime_seconds` of that record's `wake_requested_at` and while the launched child is still running or has just exited (its supervisor report is not yet older than `max_runtime_seconds`). A session for the binding outside that window still sets `session_started_at` on any pending record, but never `verified_at`. Document it as "a session for this binding started while its wake was in flight". A test proves that a manual session started long after a failed or timed-out wake does not verify.
- **S9-R4. Never install into this repository.** No test, script or fixture runs `postquay skills install|update|uninstall` against `/data/projects/postquay` or any path inside it. Use temp projects only. The repository's own `.claude/skills/`, `.agents/skills/` and `skills/` trees are sources or development workflow, never targets. Every test passes an explicit temp `--project`.
- **S9-R5. The launcher process is never a shell interpreter of message data.** It is spawned with `std::process::Command` (no shell), fixed program and arguments, null stdio, `cwd` set to the canonical binding root, the daemon's environment unchanged, and killed with its process group (Unix) or the job object or `Child::kill` (Windows) after `max_runtime_seconds`. Configuring the launcher as `/bin/sh` with fixed arguments is the operator's choice; no message-derived value ever reaches it.
- **S9-R6. Wake stages never block delivery.** A stage write that fails rolls back only the stage, never the message commit or the ingest page. If both cannot be split cleanly inside one transaction, write the stage in a separate short transaction right after the commit. Delivery must never fail because of wake bookkeeping.
- **S9-R7. Exit test budget.** `tests/exit_s09.rs` must run in under 120 s on this machine. Share one server, issuer and pair of homes across the five profiles, and give each profile only its own temp project and bindings. It must never print `SKIPPED` here; the tools exist.
- **S9-R8. No hooks, no content (carried).** No environment-gated hooks and no clock overrides (S3-R1, S8-R11). Wake records, `wake status`, results files, fixtures and logs carry IDs, integers, state words, digests, project-relative paths and timestamps only.

## Delivery order

F-049, F-050, F-051, F-052, delivered serially with one DeepSeek implementer per story.
