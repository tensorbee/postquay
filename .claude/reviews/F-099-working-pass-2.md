# F-099 working review, pass 2

Working diff fingerprint: `9dbde84240360c7893eeb3bc377c64b141b1e96b33e9bf4e9800e9058616186a`.

Reviewed polling restart, retry and normalised delivery. Conditional requests preserve pull and check checkpoints across restart. A PR-list 304 continues checking known open heads. A failed check refresh can defer its retry while the server commits the new PR notice. The single writer commits messages and their delivery receipts together. Polling and webhooks use the same identity for each PR, reviewer or check result. A hint is published after commit, and a role reads its durable delivery through outbound wait.

The process fixture exercised 304 handling on both feeds, rate-limit backoff through a restart, reviewer wait exit 10, PR open and merge, CI green and red, review requested, and idempotency between polling and signed webhook delivery.

Verdict: clean
