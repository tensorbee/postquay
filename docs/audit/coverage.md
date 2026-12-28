# Audit coverage

"Independent" means a finished report from the reviewer. Every area has had four, one in each cycle. The last column is the implementer's own work and does not count towards a clean pass.

| Area | Brief | Reports | Own checks |
|---|---|---|---|
| Local journal, messages, sessions | [1](briefs/c1-1-local-core.md) | [1](cycles/1/1-local-core.json), [2](cycles/2/1-local-core.json), [3](cycles/3/1-local-core.json), [4](cycles/4/1-local-core.json) | Queries measured with up to 100,000 messages |
| Sync and server client | [2](briefs/c1-2-sync-client.md) | [1](cycles/1/2-sync-client.json), [2](cycles/2/2-sync-client.json), [3](cycles/3/2-sync-client.json), [4](cycles/4/2-sync-client.json) | Two clients and a real server on Linux, including files |
| Server messaging, retention, purge | [3](briefs/c1-3-server-messaging.md) | [1](cycles/1/3-server-messaging.json), [2](cycles/2/3-server-messaging.json), [3](cycles/3/3-server-messaging.json), [4](cycles/4/3-server-messaging.json) | The same, and tests over HTTP |
| Server sign-in and access | [4](briefs/c1-4-server-security.md) | [1](cycles/1/4-server-security.json), [2](cycles/2/4-server-security.json), [3](cycles/3/4-server-security.json), [4](cycles/4/4-server-security.json) | Rule tests, tests over HTTP, and the whole flow in Chrome |
| Operations, backup, update | [5](briefs/c1-5-operations.md) | [1](cycles/1/5-operations.json), [2](cycles/2/5-operations.json), [3](cycles/3/5-operations.json), [4](cycles/4/5-operations.json) | Tests with a real installer, updates, rollbacks and backups |
| Command line and agents | [6](briefs/c1-6-cli-agents.md) | [1](cycles/1/6-cli-agents.json), [2](cycles/2/6-cli-agents.json), [3](cycles/3/6-cli-agents.json), [4](cycles/4/6-cli-agents.json) | [Walkthrough](workflows/walk.py) of 57 steps as three people and their agents |
| Web app | [7](briefs/c1-7-web-tui.md) | [1](cycles/1/7-web-tui.json), [2](cycles/2/7-web-tui.json), [3](cycles/3/7-web-tui.json), [4](cycles/4/7-web-tui.json) | axe-core on every page at two widths, with made-up data, and page tests |
| Terminal interface | [7](briefs/c1-7-web-tui.md) | [1](cycles/1/7-web-tui.json), [2](cycles/2/7-web-tui.json), [3](cycles/3/7-web-tui.json), [4](cycles/4/7-web-tui.json) | Screens drawn at several sizes, and a real terminal in the walkthrough |
| Structure, speed, tests | [8](briefs/c1-8-architecture-performance-tests.md) | [1](cycles/1/8-architecture-performance-tests.json), [2](cycles/2/8-architecture-performance-tests.json), [3](cycles/3/8-architecture-performance-tests.json), [4](cycles/4/8-architecture-performance-tests.json) | [Benchmark](bench.py) before and after |
| Dependencies and licences | [5](briefs/c1-5-operations.md) | [1](cycles/1/5-operations.json), [2](cycles/2/5-operations.json), [3](cycles/3/5-operations.json), [4](cycles/4/5-operations.json) | `cargo audit`, `cargo deny` and `npm audit` |

Platforms: macOS on Apple silicon and Linux on arm64 are tested here. Intel Mac, Linux on x86-64 and Windows are tested only by CI, which has not run on this branch.
