# F-044 working review, pass 4 (integrator final)

Checked DeepSeek's pass-3 fixes against `.claude/reviews/F-044-working-pass-2.md`.

1. Phrase: `TRIM <name> <id8> <count>` in `src/server/retention.rs`, tested from the returned channel ID. Fixed.
2. Human-only: `membership::require_human_member` reads `org_memberships.kind`, runs before channel resolution on preview and status, and is tested for workload org and channel admins with no ticket or audit row. Fixed.
3. Server time: a remote send's local message row is written only by sync ingest from the server copy (`messages::mark_accepted` updates the outbox only), so the device clock never reached a remote channel's row. The adapter now also compares the ingested event time and treats a message without one as never eligible. Defensive and correct.
4. Single pass: the published events are read once into a map, and messages are read once by channel. Fixed.
5. `unconfirmed` uses the 300 s presence window from the injected clock, and is tested. Fixed.

Integrator checks: `python3 scripts/verify.py` exit 0 (1239 passed, 0 failed); Windows and macOS strict cross-Clippy exit 0; no shipped migration edited; no clock hooks.

Verdict: clean
