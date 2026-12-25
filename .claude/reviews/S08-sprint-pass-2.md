# S08 sprint review, pass 2 (Claude)

Scope: `git diff s07..HEAD` on `sprint/s08` (F-044 to F-048), after DeepSeek
pass 1, checked in the code.

## DeepSeek findings, checked

1. **High, confirmed.** `retirements_feed` (src/server/retention.rs) never
   splits one revision group, and every retirement of one trim job shares one
   revision. A record serialises to about 150 bytes, so a job retiring roughly
   7,000 or more messages yields a page over the client's 1 MiB
   `MAX_PAGE_RESPONSE_BYTES`. The worker rejects it as `InvalidResponse`, the
   retirement barrier never advances and the channel stops ingesting and
   replaying. Nothing caps messages per trim job, so a manual trim of a large
   resolved backlog reaches this. The server also builds the whole group in
   memory.
2. **Low, confirmed.** `policy_revoked` is written as a trim job's
   `error_class` but appears in no doc.

## My own checks (no further findings)

- Purge (S07) covers every S08 table: `trim_items`, `trim_jobs` and
  `message_retirements` are in `DELETE_TABLES`; `channel_retention`,
  `retention_previews` and `retention_policies` cascade from `channels`;
  `retention_audit` intentionally survives like `lifecycle_audit`.
- Archive, restore and purge during a trim job: each retiring batch re-checks
  the channel phase and fails the job `channel_not_open`; generation fencing
  holds.
- New log lines carry no content, names, paths or tokens.
- Migrations: server 013-015 and local 13-15 only; shipped files unchanged.
- Exit demonstration `tests/exit_s08.rs` runs, and is not skipped, under a
  disposable Secret Service.

## Required fixes

1. Split oversized revision groups safely (see the fix brief).
2. Document `policy_revoked`, or record `operator_revoked` as the class.

Verdict: changes requested
