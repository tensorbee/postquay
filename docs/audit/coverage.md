# Audit coverage

"Independent" means a finished report from the reviewer. **No area has one yet**, because the reviewer ran out of credits both times. The other columns are the implementer's own work and do not count towards a clean pass.

| Area | Brief | Independent review | What has been done so far |
|---|---|---|---|
| Local journal, messages, sessions | [1](briefs/c1-1-local-core.md) | cut off, partial notes | Each note reproduced and fixed. Queries measured with up to 100,000 messages |
| Sync and server client | [2](briefs/c1-2-sync-client.md) | not started | Two clients and a real server on Linux, including files |
| Server messaging, retention, purge | [3](briefs/c1-3-server-messaging.md) | cut off, partial notes | Each note reproduced and fixed |
| Server sign-in and access | [4](briefs/c1-4-server-security.md) | cut off, partial notes | Each note reproduced and fixed. Passwords were added later: rule tests, tests over HTTP, and the whole flow in Chrome |
| Operations, backup, update | [5](briefs/c1-5-operations.md) | not started | Existing tests only |
| Command line and agents | [6](briefs/c1-6-cli-agents.md) | not started | Existing tests only |
| Web app | [7](briefs/c1-7-web-tui.md) | not started | All pages read. axe-core on 8 pages at two widths, with made-up data |
| Terminal interface | [7](briefs/c1-7-web-tui.md) | not started | Existing tests only |
| Structure, speed, tests | [8](briefs/c1-8-architecture-performance-tests.md) | not started | [Benchmark](bench.py) before and after. Slow paths it showed were fixed |
| Dependencies and licences | [5](briefs/c1-5-operations.md) | not started | `cargo audit`, `cargo deny` and `npm audit` |

Platforms: macOS on Apple silicon and Linux on arm64 are tested here. Intel Mac, Linux on x86-64 and Windows are tested only by CI, which has not run on this branch.
