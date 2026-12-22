# F-064 working review, pass 4 (coordinator)

Reviewer: Claude (coordinator). Reviewed: uncommitted working tree on sprint/s03 over 77d7a9e after DeepSeek pass 3.

## Scope

The three pass-2 findings, plus a recheck of the whole story's checks.

## Findings

- **Medium 1 (OS user and host in local snapshots): fixed.**
  - `Identity::local` now returns `local`/`local`/`unknown` with the deterministic local device ID, and it reads nothing from the environment.
  - The only remaining host environment read is F-019's suggested enrolment label, `client::suggested_hostname`, which the plan allows. Its test now uses a pure `hostname_label` mapping with synthetic input.
- **Medium 2 (remote roster claims the local identity): fixed.** Profile-bound channels build roster rows from `Identity::remote` using the profile's verified account and device IDs, with `unknown` labels.
- **Low 3 (assign device outside the organisation): fixed.**
  - `assign_agent` picks only an unrevoked device of the target account with an active `device_org_grants` row in this organisation, and returns `NoEligibleDevice` when there is none.
  - The membership update must touch exactly one row, otherwise the whole assign fails.
  - The role carry-over is documented in docs/coordination.md.

No new findings.

## Evidence

- `cargo fmt --check`: pass.
- `cargo clippy --locked --all-targets -- -D warnings`: pass.
- `cargo test --locked`: 496 test runs passed, 0 failed.
- `python3 scripts/verify.py`: exit 0.
- Strict Clippy for x86_64-pc-windows-gnu and aarch64-apple-darwin with the Zig wrappers: pass (static check only).

## Platform limits

Linux runs natively. Windows and macOS are compile-checked only; native runtime acceptance remains F-065. Session-row retention remains S08.

Verdict: clean
