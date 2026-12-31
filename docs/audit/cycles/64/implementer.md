# Cycle 64 implementer audit

Baseline `144e58c`. Codex ran the follow-up on Linux x86-64.

## ARCH59-001 · Local retention preview

A cutoff earlier than every potentially confirmed publication time can yield only recent-activity exclusions. That path now counts the local threads without loading message-published payloads, handovers or attachments. A timestamp in the same second as the cutoff still goes through the existing fractional comparison. The SQL authorizer regression refuses reads of the event payload column and checks the result digest, high-water sequence and exclusion count. A mixed-age preview still runs on the daemon and can scan a large channel.

## ARCH59-002 · Startup claim recovery

A saturated profile could make the daemon rescan the entire queue of lease renewals and effect reports on each turn. Each queue now examines at most 48 entries per turn and rotates entries that are waiting for worker capacity. The fixture puts jobs and later-settled records beyond the first scan budget and checks that the next turn reaches them. Startup still materialises the original lease and effect lists before serving IPC.

The targeted run passed 67 retention and startup recovery tests. Both regressions failed with the corresponding changes removed in a disposable copy. Strict Clippy passed on the targeted tree. These two changes reduce work within the daemon. The remaining performance work needs paged startup loading and off-thread retention preparation.

## CLI59-002 · Recovery of an interrupted project skill update

The update records the planned bytes and the previous digests in a private project-local record before changing any discovery file. The next mutating command finishes that update under the normal manifest lock. A later uninstall reads the completed ownership record. Recovery stops if a user edited a target after the interruption. Planning reports the pending update without modifying the project. One fixture simulates a write failure during replay and checks later uninstall and concurrent edits. A second fixture runs the normal update with a later target directory unwritable.

All seven focused skill tests and 29 CLI skill integration tests passed in disposable projects. The two new skill regressions failed when the durable intent or retry call was removed. The HTML guide now includes the operator recovery steps and passed offline keyboard and accessibility checks at 390 and 1,280 pixels.

The exact Cycle 64 binary passed the 57-step CLI and terminal walkthrough and the opt-in networkless reboot smoke. Windows GNU cross-Clippy passed. Chromium with axe-core reported zero page errors, accessibility findings or overflow. The shared review queue also passed its keyboard and accessibility checks at 390 and 1,280 pixels.

The full Linux gate passed with 1,761 Rust unit tests, all 77 integration targets and 93 web tests. Formatting, Clippy, Python and web bundle parity passed. The optional reboot smoke ran separately and passed.
