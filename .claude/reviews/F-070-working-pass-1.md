# F-070 working review, pass 1

Reviewed the working changes on S13 base `24873ca`. Task memory routes through the normal approved CLI session, its immutable bound project and the journal writer. An operator can opt in by creating a task. Sharing, automatic capture and the worktree picker remain later stories.

Schema 23 adds the task brief and indexed append-only event history. Checked the same-transaction brief and event insert, idempotent receipt, project partition, unchanged payload comparison and error boundary. Resume uses a bounded exclusive sequence cursor. Requests cannot set task authorship, and no task payload is written to ordinary logs. Older binaries need a compatible pre-upgrade snapshot.

The real CLI fixture migrated a disposable schema 22 home containing two existing bound projects, forced an event write to fail after the transaction began, and verified the task row also rolled back. It then verified same-operation replay, changed-payload refusal, oversized input, cross-project read and write refusal, and acknowledgement durability after killing the daemon. The integration fixture verifies process-crash recovery on Linux with the existing WAL settings. Physical power loss and native macOS remain unverified.

The full Linux x86-64 gate passed. It ran all 78 Rust targets in three isolated D-Bus lanes with 1,749 unit tests and 33 updater tests. It also passed formatting, Clippy, the build, workflow and skill checks, Python checks and all 91 web tests with build parity. Four Python tests were skipped for missing ShellCheck and Caddy. The updated journal-count, capability and installation-reference assertions cover the new schema and command.

Verdict: clean
