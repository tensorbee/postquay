# F-048 working review, pass 4 (Claude, fix verification)

Scope: the F-048 diff after DeepSeek fix pass 3, checked against my pass 2.

1. **Update vs `operator_revoked` pause: fixed.** `policy_change` update arm
   now re-checks the existing grantor with `operator_qualifies` and refuses
   `retention_blocked` reason `operator_revoked`, so the admin issues a new
   grant (which records them as grantor). Test added.
2. **Grant and update erasing the last report: fixed.** `upsert_policy`'s
   conflict branch no longer resets `last_run_at`, `last_job_id`,
   `last_outcome` or `last_report_json`; it still clears revocation and the
   pause. A running policy job's cancellation is recorded after an update, and a
   `volume_exceeded` report survives an update. Tests added.

Migrations: server 001-014 and local 001-014 unchanged; only server 015 and
local 15 are new.

Evidence (my runs): `python3 scripts/verify.py` exit 0, 1327 passed 0 failed;
Windows `x86_64-pc-windows-gnu` and macOS `aarch64-apple-darwin` strict cross
Clippy exit 0; `cargo test --locked --test exit_s08 -- --nocapture` passed and
was not skipped (pass 2). Native macOS and Windows remain F-065.

Verdict: clean
