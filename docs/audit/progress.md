# Audit progress

An implementer (Claude) fixes; an independent reviewer (Codex CLI 0.173.0, model `gpt-6.3-astra`, high effort, read-only sandbox, new session each pass) reviews. The owner chose Astra on 2026-12-27 in place of Antigravity with the Carbon model.

Read this file first after an interruption. Findings are in [findings.md](findings.md), module coverage in [coverage.md](coverage.md), measurements in [baseline.md](baseline.md), and reviewer output in [cycles](cycles).

| Step | State |
|---|---|
| Baseline commit | `6cfe5ac`; product code is the same as `main` at `93b0cc0` |
| Cycle 1 passes | On `b1be06b`: server security (15 findings) and server messaging (17) are finished, in [cycles/1](cycles/1). All 32 are fixed, PQ-026 to PQ-056. **The other six are blocked: the ChatGPT workspace is out of credits** (last tried 2026-12-27 15:53 on `56462c2`: three started and were cut off at 15:59, none finished). They must run on the newest commit, one at a time |
| Added since | Sign-in with a name and password, at the owner's request on 2026-12-27. The next review must cover it: `src/server/web/passwords.rs`, `sessions.rs`, `api.rs`, server migration 017 and `web/src/components/password.tsx` |
| Partial notes | The first cut-off passes left ten leads, all real: PQ-004, 005, 007 to 010 and 012 to 015 in [findings.md](findings.md). The passes cut off at 15:59 left L11 to L21: nine confirmed and fixed (PQ-062 to PQ-071), L13 partly explained, L14 open |
| Own walkthrough | [walk.py](workflows/walk.py) goes through 57 steps as three people and their agents. All pass; the screens and commands are in [workflows/cycle-1](workflows/cycle-1). It found PQ-057 to PQ-059 |
| Clean passes in a row | 0 of 2 |

Rules: work on the local branch `audit`, commit often, and do not push it without the owner's permission. Never start the client by hand on the owner's Mac, because it would use the real login keychain. Run it in a Linux container.
