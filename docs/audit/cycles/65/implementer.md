# Cycle 65 implementer follow-up

Independent reviewers inspected the read-only export of `847bd7c`. The reports in this directory retain the reviewers’ individual scope and evidence. Review uncovered new actionable defects. The clean-round count remains 0 of 2.

## Changes on the audit branch

- The owner selected PID-directed SIGINT for an ordinary session launcher. The agent runs in a separate process group, receives terminal Ctrl+C in the foreground, and receives interrupts sent directly to the launcher through forwarding. A wake launch stays in the group owned by its wake supervisor so that cleanup still covers the tree. The Linux lifecycle test exercises both PID-directed SIGINT and terminal Ctrl+C. Native macOS job control remains unverified.
- The owner confirmed there are no existing installs. Both supported uninstall paths keep the update lock reachable until the install record is removed. Delegation to a historical binary that does not acquire the update lock is outside this initial rollout.
- The review queue keeps its cursor and selection if a page read fails. The selected-pass output includes the local diff fingerprint, finding identity and attribution, and a recorded block reason. The web refresh ignores stale responses. The HTML operator guide reflects the queue controls and exported fingerprint.
- Local review commands bypass the remote worker limit. Review assessments store the same finding ID form used by the finding projection and historical lookup.
- Replay scans advance beyond ineligible shared publication and update windows. Cleanup acknowledgement attempts defer the examined row even if its binding is unavailable. Retirement clears every local agent projection of the task before the device can confirm and guards against a delayed page repopulating the cache.

The complete gate, mutation checks, and the remaining independent reports are separate evidence. See the findings ledger for open review and recovery issues.

## Follow-up

All thirteen reports validated against the audit schema. Their reviewed revision remains `847bd7c`. The current candidate incorporates additional remediations.

- Local and shared reviews now commit the pass, notice, thread link and receipt together. A complete receipt returns its original thread before resolving the current reviewer name or linked task. Shared notices use a new conversation when an existing conversation now belongs to another worker. A shared assignment requires an active human-owned reviewer. Local and loopback integration tests reject a synthetic notice write and confirm that it leaves no pass or receipt before the successful retry.
- Shared-memory publications and updates are held together with ordinary drafts on profile logout and revocation. A closed cached session is invalidated so an initial publication can retry. Fresh retirement observations refresh acknowledgement routing, and a known archived task refuses a new append. Offline readers explicitly distinguish their cache from the full visible history. A selected-task read uses the task-specific server index.
- The shared web queue shows the full base and head and the reviewer’s recorded block reason. Markdown export also labels an unavailable linked task. Both offline HTML guides describe the updated behavior.
- Lease expiration checks read bounded pages of the active lease index. The remaining startup snapshot of pending renewals and effects still needs a bounded design.

An initial full test run was interrupted and two of its new SQLite fixtures used an invalid short channel ID. Both use valid UUIDs now. A subsequent targeted run passed all 1,763 unit tests and both task/review integration targets. A later focused run passed all six guide tests, all eight onboarding tests and all six local task tests, including both notice failure regressions. The 93 web tests and build passed with the expanded review queue. The full Rust run passed all 1,763 unit tests and all 77 integration targets. The corrected operational and guide tests passed again on the settled tree. The earlier candidate passed Windows cross-Clippy, the 57-step walkthrough, the networkless QEMU reboot test and the Chromium accessibility checks. The latest candidate also passed Windows GNU cross-Clippy, the networkless QEMU reboot, and the 57-step CLI and terminal walkthrough. Chromium with axe-core reported zero page errors and zero accessibility or overflow findings. Both HTML guides and the shared review queue passed keyboard and accessibility checks at mobile and desktop widths. The macOS cross-check could not build a dependency with the Linux C compiler. Native macOS and Windows runtime checks remain open.

Further work remains in the findings ledger, including daemon responsiveness, restore handling, incomplete replay barriers and retention. Clean rounds credited remain 0 of 2.

The concurrent operational drill reached the end of its workload and measured its slowest TUI snapshot at 445 ms against a 250 ms target. During teardown its hard-kill fixture left the isolated session agent holding the output pipe. The fixture now deliberately uses the process group reserved for supervised hard cleanup. A fresh operational drill on the corrected fixture passed. Its slowest TUI snapshot was 243 ms, channel list was 59 ms and service status was 30 ms. Backup recovery was 3,309 ms against a 60,000 ms target. The guides now explain terminal interrupts and PID-directed cancellation.
