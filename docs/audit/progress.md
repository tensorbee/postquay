# Audit progress

An implementer (Claude) fixes; an independent reviewer (Codex CLI 0.173.0, model `gpt-6.3-astra`, high effort, read-only sandbox, new session each pass) reviews. The owner chose Astra on 2026-12-27 in place of Antigravity with the Carbon model.

Read this file first after an interruption. Findings are in [findings.md](findings.md), module coverage in [coverage.md](coverage.md), measurements in [baseline.md](baseline.md), and reviewer output in [cycles](cycles).

| Step | State |
|---|---|
| Baseline commit | `6cfe5ac`; product code is the same as `main` at `93b0cc0` |
| Cycle 1 passes | running: local core, server security, server messaging |
| Clean passes in a row | 0 of 2 |

Rules: work on the local branch `audit`, commit often, and do not push it without the owner's permission. Never start the client by hand on the owner's Mac, because it would use the real login keychain. Run it in a Linux container.
