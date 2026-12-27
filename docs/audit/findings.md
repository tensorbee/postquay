# Findings

Status is one of: open, in progress, fixed pending review, independently verified, rejected with evidence, optional deferred, blocked. Severity follows the [reviewer brief](reviewer-brief.md).

| ID | Severity | Finding | Source | Status | Fix and test |
|---|---|---|---|---|---|
| PQ-001 | P2 | A stop signal just after `server ready` killed the server without its ordered shutdown, because it began listening for signals only after saying it was ready | baseline: `serve_sigterm_exits_cleanly` failed once in 77 programs | fixed pending review | `src/server/shutdown.rs`, `src/server/mod.rs`; `tests/server.rs::a_signal_right_after_the_ready_line_still_exits_cleanly` fails before, passes after |
| PQ-002 | P3 | Test helpers failed at random when a command exited before reading its input | baseline: CI on pull request 4 | fixed pending review | 21 test files; commit `Let test commands exit before reading their input` |
| PQ-003 | P2 | Two skills installs at once: the second gave up after 2 seconds and reported that a file could not be written | baseline: CI on `main`, Intel Mac | fixed pending review | `src/skills.rs` waits 30 s and says another command is running; `tests/skills.rs::an_install_waits_for_another_one_to_finish` |

## Leads from the cut-off reviews

The reviewer wrote these as working notes, before checking them fully. Each needs its own reproduction before it becomes a finding.

| Lead | Pass | Note | Result |
|---|---|---|---|
| L1 | local core | The local service rejects lease fields that the command line accepts | open |
| L2 | local core | Repeating a local resolve reaches the closed-thread check before the receipt lookup | open |
| L3 | local core | An upload restarted after a crash can publish only the first attachment | open |
| L4 | local core | Local history cleanup can erase messages written before a legacy share was attached | open |
| L5 | server messaging | An upload retry can reactivate a reservation without checking the quota again | open |
| L6 | server messaging | A failed completion can leave the database reporting a full upload whose file is gone | open |
| L7 | server messaging | Ordinary sync drops the attachment list before advancing the cursor | open |
| L8 | server security | A device can mark a retention revision complete while the server is still deleting | open |
| L9 | server security | A purge removes earlier retirement records before writing the channel tombstone, so a deletion export in between can omit both | open |
| L10 | server security | Browser downloads recheck the device and membership but not the browser session | open |
