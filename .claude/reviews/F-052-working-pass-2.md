# F-052 working review, pass 2 (Claude, coordinator microscope)

Reviewed: the uncommitted F-052 working diff on `sprint/s09` over c3995ac (`tests/exit_s09.rs`, `tests/support/host.rs`, `scripts/host_pilot.py`, `scripts/test_host_pilot.py`, `docs/host-pilot.md`, `tests/support/mod.rs` and docs). Checked against `.claude/plans/F-052-design.md`, S9-O1, S9-R2, S9-R4, S9-R7 and S9-R8.

Confirmed:

- S9-O1: `scripts/host_pilot.py` has one `subprocess.run`, called with `[path, "--version"]` and a timeout, and no flag that launches a host with a prompt or credentials. Antigravity and OMP are recorded `blocked`; their synthetic profiles still run.
- S9-R7: `tests/exit_s09.rs::acceptance::five_host_profiles_share_one_test_channel` runs all five profiles on one channel with one server, issuer and pair of homes; question, answer, consented handover, the four refusals and wake evidence per profile. It finished in 6.0 s with `--nocapture` and printed no `SKIPPED`. Its keyring is a disposable `gnome-keyring-daemon` under `dbus-run-session` with a temp HOME. No new `postquay serve`, `postquay service` or keyring process remained afterwards.
- S9-R4: every skills install targets a temp project; the repository's skill trees are unchanged.
- No product source, migration or Cargo change; no hooks or content (S9-R8).

Evidence: `python3 scripts/verify.py` rc 0 with 1413 passed and 0 failed; Windows and macOS strict cross Clippy rc 0.

Platform limits: live host runs are the operator runbook `docs/host-pilot.md`; native macOS and Windows host acceptance remains F-065.

Verdict: clean
