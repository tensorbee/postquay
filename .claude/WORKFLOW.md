# Postquay development workflow

This is the shared process for humans and coding agents. The development commands are adapted from the AML Cleanroom workflow at revision `d5f475dae`. Postquay uses native Rust, an optional Python UI reference and one set of Markdown delivery records. All commands run at the repository root. Examples use Python 3.10+ as `python3`. On Windows use `py -3` or the active environment's Python.

## Start here

1. Inspect the current branch and existing changes. Read [CURRENT_SPRINT](../docs/sprints/CURRENT_SPRINT.md) and run `python3 scripts/sprint_workflow.py status`. Respect other contributors' edits. For an in-progress F-ID, read its plan, review, scratch notes and actual diff before deciding what remains.
2. Invoke `/run-sprint` in Claude or `$run-sprint` in Codex for the full active sprint. Run `python3 scripts/sprint_workflow.py init` to create or reopen the local run record. Update its phase, decisions, blockers, verification head and review count as work proceeds. It is a local checkpoint. Reconcile it against Git and the ledgers on resume.
3. Design every unfinished story first. Gather genuine decisions once. Follow existing product decisions where they settle the question. Implement dependency-ready work, integrate, verify and review, with three review passes by default. Continue until clean, genuinely blocked or the user requests a stop. Never invent a pass or mark skipped evidence as complete.
4. A clean review leaves the sprint ready to close. The explicit `/close-sprint S01 --next S02` operation handles branch integration, tag and rollover. No default remote is assumed. Publish only when requested.

## Single feature

Use `/design`, `/start-feature`, `/implement-feature`, `/microscope --working`, `/verify` and `/complete-feature`. Keep one writer per worktree and per story. The integrator may select `/claim-feature` instead of a serial start and consume a prepared branch with `/integrate-feature`. Only schedule independent changes in parallel with permission to delegate. Keep approval and access boundaries independent of workflow automation.

Use the canonical sprint branch `sprint/sNN`. Reserve the owner with the ledger before implementation. An in-progress story retains its owner until completion or an explicitly recorded handoff. Record changed paths, checks, outstanding decisions and next steps in `.claude/scratch/F-ID-progress.md` before stopping. For a worker, publish the same handoff facts in `.claude/handoffs/F-ID-ready.md` on its branch. Never copy credentials or channel payloads into these files.

## Records and scripts

| Authority | Path and rule |
|---|---|
| Milestones, goal, exit, ordered scope | `docs/sprints/SPRINT_PLAN.md`. Maintain a section per sprint and one bullet per F-ID. |
| Execution state | `docs/sprints/BACKLOG.md`. Keep F-ID, title, sprint, estimate, status, owner and dependencies in plan order. Split new work into unused IDs and order prerequisites first. |
| Detailed scope | `docs/hld/16-development-backlog.md`. Each F-ID needs explicit acceptance evidence. |
| Design | `.claude/plans/F-ID-design.md`. Use headings Scope, Design, Tests, Risks, Documentation. Cite exact design sections and define exclusions and recovery. |
| Review | `.claude/reviews/F-ID-working-pass-N.md` and `.claude/reviews/SNN-sprint-pass-N.md`. Record reviewed revision or diff, scope, issues, retests, evidence and a final line `Verdict: clean` or `Verdict: changes requested`. Use new numbered passes. |
| Completion | `docs/sprints/as-built/SNN/F-ID.md`. One per completed story. Follow the S00 examples. Preserve evidence and append any correction. |
| Derived views | `CURRENT_SPRINT.md`, `SPRINT_TRACKER.md` and `AS_BUILT.md`. Regenerate with `python3 scripts/sprint_workflow.py sync`. Review the diff before committing. |
| Agent discovery | Edit `.claude/commands/*.md` and `.claude/skills/*.md`. Run `python3 scripts/sync_agent_skills.py`. Check in source and generated adapters together. |
| Local state | `.claude/scratch/` is ignored. Never depend on its survival for authoritative status. |

Use `python3 scripts/sprint_workflow.py check` to verify consistency. The active sprint ID lives in the first CURRENT_SPRINT heading. Only `advance SNN` changes it in normal use. After a manual plan change, update the plan, backlog and acceptance catalogue together before running sync. The script guards dependencies, ownership, evidence and review files. A contributor must still review the substance and check that evidence matches the actual diff. Only one integrator may mutate the ledgers. If interrupted between file replacements, inspect the backlog and regenerate the views.

## Verification and Git

Use focused `cargo test --locked NAME` while coding. `python3 scripts/verify.py` checks ledger integrity, skill drift, workflow unit tests, Python preview tests, Rust formatting, Clippy, build and tests. Install the reference dependency in a virtual environment with `python3 -m pip install textual==7.5.0`. Use the same interpreter for verification. Add migration, remote, operating-system and live-host evidence as each story requires. CI supplements local results. A missing platform check remains unverified. Never use the real Desktop share or a paid host for an automatic test.

Commit only within an authorised workflow or explicit request, using reviewed paths, for example `git commit --only -m "F-008 separate demo startup" -- src/main.rs`. Include tests and migration impact in the message body when applicable. Avoid global stash, destructive resets, remote publication and automatic worktree deletion. Leave unrelated edits and staged files alone. Recheck the actual integration diff and test the settled tree before closure.

## Command index

- Prepare with `/bootstrap`, `/review-sprint-plan`, `/sync-status`, `/impact` and `/design`.
- Deliver with `/run-sprint`, `/start-feature`, `/claim-feature`, `/implement-feature`, `/verify`, `/microscope`, `/complete-feature` and `/integrate-feature`.
- Consolidate with `/sprint-review`, `/close-sprint` and `/sync-sprint`.

Subject guidance lives in `.claude/skills/`. Read the matching file for storage, terminal, protocol, risk or review work. Use the same command names prefixed with a dollar sign in Codex.
