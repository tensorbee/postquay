# Audit progress

An implementer (Claude) fixes; an independent reviewer (Codex CLI 0.173.0, model `gpt-6.3-astra`, high effort, read-only sandbox, new session each pass) reviews. The owner chose Astra on 2026-12-27 in place of Antigravity with the Carbon model. Later that day the owner moved the remaining reviews to Antigravity (`agy` 1.6.4) with Gemini Neon, high effort. It gets a read-only copy of one commit, cannot run commands or write, and starts a new project each pass. On 2026-12-28, after the first pass of cycle 5, the owner moved the reviews to Codex with `gpt-6.2-sol`, medium effort: a read-only sandbox on the same kind of copy, and a new session each pass. Later that day, after cycle 5, the owner moved the reviews to Claude subagents: a new one for each pass, without the implementer's conversation, on the same kind of copy, told to only read. They are of the same model family as the implementer, so they are less independent than the reviewers before.

Read this file first after an interruption. Findings are in [findings.md](findings.md), module coverage in [coverage.md](coverage.md), measurements in [baseline.md](baseline.md), and reviewer output in [cycles](cycles).

| Step | State |
|---|---|
| Baseline commit | `6cfe5ac`; product code is the same as `main` at `93b0cc0` |
| Cycle 1 passes | 8 of 8 finished, in [cycles/1](cycles/1). Server security (15 findings) and server messaging (17) by Astra on `b1be06b`: fixed, PQ-026 to PQ-056. The other six by Neon on `87531c3`: 75 findings under the reviewer's own ids in [findings.md](findings.md), all fixed, joined to another, or answered with a reason; one deferred (ARCH-01) |
| Cycle 2 passes | On `b4218e0` by Neon, 8 of 8 finished, in [cycles/2](cycles/2). 65 findings and three of our own, all fixed or answered with a reason; PQ-079 is deferred |
| Cycle 3 passes | On `f4b879a` by Neon, 8 of 8 finished, in [cycles/3](cycles/3). The findings and one of our own are in [findings.md](findings.md), all fixed or answered with a reason |
| Cycle 4 passes | On `1cc6297` by Neon, 8 of 8 finished, in [cycles/4](cycles/4). 30 findings and one of our own, all fixed or answered with a reason |
| Cycle 5 passes | On `40fdc1a`, 7 of 8 finished, in [cycles/5](cycles/5): local core by Neon, the others by Sol. 52 findings, all fixed. The pass on server security was refused by Sol's provider ("flagged for possible cybersecurity risk") and is still missing |
| Cycle 6 passes | On `52e7bbe` by Claude subagents, 8 of 8 finished, in [cycles/6](cycles/6). 58 findings, all fixed; one is fixed in part, with the reason beside it. Two reviewers reported small slips of the rules: one listed a folder of Cargo in the home folder and threw the output away, one named that folder in a search that matched nothing |
| Cycle 7 passes | On `86eb2f5` by Claude subagents, 8 of 8 finished, in [cycles/7](cycles/7). 40 findings, none P0 or P1, all fixed |
| Cycle 8 passes | On `c82d776` by Claude subagents, 8 of 8 finished, in [cycles/8](cycles/8). 30 findings, one P1 (C8-OPS-001), all fixed |
| Cycle 9 passes | On `660ccc5` by Claude subagents, 8 of 8 finished, in [cycles/9](cycles/9). 27 findings, none P0 or P1, all fixed |
| Cycle 10 passes | On `dcf7168` by Claude subagents, 8 of 8 finished, in [cycles/10](cycles/10). 26 findings, two of them reported twice, none P0 or P1, all fixed |
| Cycle 11 passes | On `e3a00be` by Claude subagents, 9 of 9 finished (local core in two parts), in [cycles/11](cycles/11). 27 findings, one of them reported twice, none P0 or P1, all fixed |
| Cycle 12 passes | On `7ccaf8b` by Claude subagents, 9 of 9 finished, in [cycles/12](cycles/12). 16 findings, one P2 (C12-OPS-001), the others P3 or P4, all fixed |
| Cycle 13 passes | On `5d7768e` by Claude subagents, 9 of 9 finished, in [cycles/13](cycles/13). 25 findings, one P2 (SC13-001), the others P3 or P4, all fixed |
| Cycle 14 passes | On `63aa924` by Claude subagents, 9 of 9 finished, in [cycles/14](cycles/14). 12 findings, one P2 (C14-OPS-001), three P3, eight P4, all fixed. Three of the nine reviews had none |
| Cycle 15 passes | On `52d581c` by Claude subagents, 9 of 9 finished, in [cycles/15](cycles/15). 16 findings, one P2 (C15-OPS-001), five P3, ten P4, all fixed. One review had none. The reviewers called at least four of the 16 gaps in fixes of earlier cycles |
| Cycle 16 passes | On `6ece9d9` by Claude subagents, 9 of 9 finished, in [cycles/16](cycles/16). 12 findings, one P2 (WT16-01), three P3, eight P4. LC16-01 and 3SM16-01 are the same. Eleven are fixed; 4SS16-001 is answered by documenting the limit, because refusing would break the public API |
| Cycle 17 passes | On `475a23a` by Claude subagents, 9 of 9 finished, in [cycles/17](cycles/17). 21 findings, one P2 (SC17-001), the others P3 and P4, all fixed. The review of server messaging found nothing |
| Cycle 18 passes | On `613703c` by Claude subagents, 9 of 9 finished, in [cycles/18](cycles/18). 20 findings, one P2 (3SM18-01), the others P3 and P4, all fixed |
| Cycle 19 passes | On `fc22830` by Claude subagents, 9 of 9 finished, in [cycles/19](cycles/19). 14 findings, 13 of them different, nine P3 and five P4, all fixed |
| Cycle 20 passes | On `2b897a7` by Claude subagents, 9 of 9 finished, in [cycles/20](cycles/20). 17 findings, one P2, ten P3 and six P4, all fixed |
| Cycle 21 passes | On `c27f66d` by Claude subagents, 10 of 10 finished, in [cycles/21](cycles/21). 17 findings, eight P3 and nine P4, all fixed. The pass over architecture and tests read only a part of its area, so its empty list proves little |
| Cycle 22 passes | On `c38dea8` by Claude subagents, 13 of 13 finished, in [cycles/22](cycles/22). 28 findings, five P3 and 23 P4, all fixed. Five of them name one gap and two another, and eleven are only about tests. Not read: the older schema files, parts of the service by the pass over architecture, lines 6480 to 8060 of `src/cli.rs`, and some test helpers |
| Cycle 23 passes | On `730f7e4` by Claude subagents, 13 of 13 finished, in [cycles/23](cycles/23). 22 findings, 9 P3 and 13 P4, all fixed. Three parts had none: the local files, the sync client and the messages of the server. Six are only about tests. The full run then found PQ-084. |
| Cycle 24 passes | On `0e8287d` by Claude subagents, 13 of 13 finished, in [cycles/24](cycles/24). 21 findings, 7 P3 and 14 P4, all fixed. Three parts had none: the messages of the server, operations, and architecture with performance. Seven are only about tests. |
| Cycle 25 passes | On `960dced` by Claude subagents, 13 of 13 finished, in [cycles/25](cycles/25). 22 findings, 6 P3 and 16 P4, all fixed. One part had none: the files of the local service. Four are only about tests. Seven are about fixes of earlier cycles. |
| Next | Cycle 26: a full review by Claude subagents of the commit after the fixes of cycle 25. Two clean rounds in a row on the same commit are needed |
| Partial notes | The first cut-off passes left ten leads, all real: PQ-004, 005, 007 to 010 and 012 to 015 in [findings.md](findings.md). The passes cut off at 15:59 left L11 to L21: nine confirmed and fixed (PQ-062 to PQ-071), L13 partly explained, L14 is LC-002 |
| Own walkthrough | [walk.py](workflows/walk.py) goes through 57 steps as three people and their agents. All pass; the screens and commands are in [workflows/cycle-1](workflows/cycle-1). It found PQ-057 to PQ-059. All 57 pass again on the product code of `d809a76`, and so do the browser checks, which also open a page with 180 channels and 61 agents and, since cycle 21, a conversation with words of 300 letters at 375 px and, since cycle 22, five pages with names of 64 letters. In cycle 7 one step was changed: a single Esc now leaves the join form |
| Between cycles | The new logo, and PQ-075 and PQ-076, two slowdowns that came from cycle 1 fixes and were found by measuring again |
| Clean passes in a row | 0 of 2 |

Rules: work on the local branch `audit`, commit often, and do not push it without the owner's permission. Never start the client by hand on the owner's Mac, because it would use the real login keychain. Run it in a Linux container.
