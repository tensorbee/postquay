# Cycle 96 self-review

Reviewed candidate `15654a7` on Linux x86-64 with disposable homes and loopback services. This is an owner-requested self-review.

Zero actionable findings. This is the first consecutive clean self-review.

| Area | Evidence reviewed |
|---|---|
| Commands and contract | The 57-step walkthrough covered folder setup, local and remote messaging, invitations, offline queueing, recovery and access loss. Agent contract tests checked scope and machine-readable errors. |
| Message and task durability | The task-memory suite killed the local service and recovered recorded decisions. Backup integration covered task lifecycle and a changed restore marker. A stored receipt still settles a retry. Missing post-backup writes wait for review when the preceding event survived. |
| Identity and authorisation | Reviewed binding checks, event visibility, scoped membership and profile holds, and rejection of delayed replies to held operations. Server tenancy and two-home onboarding tests passed on this product build. |
| Agents and launcher | The lifecycle suite exercised PID-directed SIGINT and terminal Ctrl+C. The task-memory tests covered scoped MCP, checkpoint capture, manual recovery and the re-review target. The native-host pilot records its individual versions and gaps. |
| Recovery | Reviewed the supported backup restore and blocked stale publications or writes. The networkless guest reboot confirmed preservation of manual stop. Local policy completion preserved a newer policy. |
| Architecture | Checked that the daemon owns journal writes and runs preparation and file cleanup in bounded workers. The task views move server and Git waits off the keyboard thread. |
| Code and dependencies | Strict Linux and Windows GNU cross-Clippy passed. No dependency manifests changed. Advisory and licence checks passed against the cached 2026-12-17 advisory database with the repository's existing exceptions. |
| Performance and scale | The isolated benchmark stored all 2,496 concurrent writes at 55.4 writes/s and recovered 2,616 messages after a process kill. Both devices saw all 90 remote messages. The 60 timed arrivals had a 149 ms p95 and all arrived within 10 seconds. Local send p95 was 24 ms on an empty journal and 31 ms with the seeded history. The slower loaded benchmark overlapped the integration tests. |
| Resource lifecycle and concurrency | Reviewed one pending request per task view, selection by task ID, late-result handling and orderly cleanup. Keyboard fixtures deterministically held server and Git responses and still navigated back to their selected row. |
| CLI, terminal and web | Ran the live local task workflow from a real terminal and daemon. A worktree edit changed the saved check to needs rerun. Chromium verified keyboard navigation for the shared review queue at mobile and desktop widths. |
| Documentation and operations | Ran both HTML guides offline with keyboard and accessibility checks. The local doctor example matches schema 32 and 96 objects in a disposable running home. The deployment and guide suites passed after the migration-gate label was restored. |
| Build and test evidence | The 1,795 unit tests and all 77 integration targets passed across the product gate and the corrected deployment and guide retests. All 94 web tests passed and the build matched the embedded assets. A repeat of the full gate on the corrected candidate is underway for the next review. |

Native macOS and Windows runtime, live model providers, public deployment and physical power loss remain unverified. The independent historical review streak remains 0 of 2.
