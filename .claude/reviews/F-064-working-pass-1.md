# F-064 working review

Reviewed revision: working tree on `sprint/s03` based on `77d7a9e` (uncommitted implementation diff), against `.claude/plans/F-064-design.md`, the S03 rulings R1–R12 and the F-064 acceptance clauses.

## Scope reviewed

- Server schema 005 adds only `agent_sessions`; migration 5 and V5 validation, with rollback and incomplete-schema tests. F-018's seven actor columns and all-row immutability trigger are reused, not altered.
- Session lifecycle: `POST /v1/sessions`, heartbeat and DELETE are tenant routes that derive organisation, account, device and hostname from the token and committed rows. Status is server-derived from the injected clock (active <=60s, stale <=300s, else offline); ended, revoked and device-revoked rows are always offline. Closed heartbeat is 409 `session_closed`.
- Attribution at commit: the shared append path re-reads membership, agent assignment and the active session in the same transaction; every new route rejects `sender`, `from`, `username`, `hostname`, `device_id`, `account_id`, `agent_id` and `agent_name` before any write. A direct SQL update of each actor column is refused.
- Roster: one row per open session with agent, kind, account, username, hostname, device, session, tool, status, last seen and retired; collisions gain a short device-ID suffix while JSON keeps full IDs; historical labels are sanitised; cross-tenant and non-member reads are the uniform 404.
- Rename and assign: admin-only, one transaction, agent ID preserved, retired names stay reserved, active-name and retired-name conflicts are 409, replay by `operation_id` with a changed body is `operation_conflict`, and earlier snapshots are unchanged.
- Device alias: owner or organisation admin only; labels validated and capped; applies to future sessions only; cross-tenant 404.
- Local schema 4: six immutable message attribution columns default `unknown`; migration 3→4, reopen twice, refuse version 5, incomplete v4 and failed-v4 rollback. New sends copy the validated grant snapshot in the existing transaction; inbox and thread JSON add `attribution` while keeping the legacy `sender`.
- TUI: `@agent · user@host`, roster view on `I`, collision suffix, offline never live, sanitised/capped labels, 80×24 and `NO_COLOR`; full IDs stay in JSON.
- CLI/worker: deferred remote roster, device alias, rename and assign through per-profile workers; PATCH/rename/assign API calls; long client budget for the new deferred commands; documented exit codes.
- Docs updated in README, system, experience, agents, digitalocean, coordination and removal.

## Issues

None found in this pass. Residual scope notes: session-row retention is deferred to S08; rename/assign are CLI/API only; remote roster display labels stay `unknown` until S04 because the daemon does not fetch the server roster in F-064; macOS/Windows native evidence is deferred to F-065.

## Retests and evidence

- `cargo test --locked`: 488 passed, 0 failed (baseline 441; new in-process and real-binary tests included).
- `cargo fmt --check`: clean.
- `cargo clippy --locked --all-targets -- -D warnings`: clean.
- Windows cross-target clippy `--target x86_64-pc-windows-gnu` with Zig wrappers: clean.
- macOS cross-target clippy `--target aarch64-apple-darwin` with Zig wrappers: clean.
- `python3 scripts/verify.py`: exit 0.
- New `tests/attribution.rs` covers two people on one host, one person on two hosts, session lifecycle and closed heartbeat, offline after restart, caller-identity rejection, device alias edit, rename/assign replay and snapshot preservation, cross-tenant 404 parity and NULL attribution reading `unknown`.

Verdict: clean
