# Findings

Status is one of: open, in progress, fixed pending review, independently verified, rejected with evidence, optional deferred, blocked. Severity follows the [reviewer brief](reviewer-brief.md).

| ID | Severity | Finding | Source | Status | Fix and test |
|---|---|---|---|---|---|
| PQ-001 | P2 | A stop signal just after `server ready` killed the server without its ordered shutdown, because it began listening for signals only after saying it was ready | baseline: `serve_sigterm_exits_cleanly` failed once in 77 programs | fixed pending review | `src/server/shutdown.rs`, `src/server/mod.rs`; `tests/server.rs::a_signal_right_after_the_ready_line_still_exits_cleanly` fails before, passes after |
| PQ-002 | P3 | Test helpers failed at random when a command exited before reading its input | baseline: CI on pull request 4 | fixed pending review | 21 test files; commit `Let test commands exit before reading their input` |
| PQ-003 | P2 | Two skills installs at once: the second gave up after 2 seconds and reported that a file could not be written | baseline: CI on `main`, Intel Mac | fixed pending review | `src/skills.rs` waits 30 s and says another command is running; `tests/skills.rs::an_install_waits_for_another_one_to_finish` |
| PQ-004 | P1 | Files sent to another person never appeared for them. Normal sync ignored the server's file list, so neither side saw the files or could open them | lead L7 | fixed pending review | `src/sync.rs`; `tests/onboard.rs::files_sent_to_another_computer_arrive` and two `sync::tests` |
| PQ-005 | P1 | When one file of a message finished uploading, all were marked finished. A restart then sent the message without the others, or left it retrying for ever | lead L3 | fixed pending review | `src/messages.rs::complete_progress`; `finishing_one_file_leaves_the_others_to_upload` fails before, passes after |
| PQ-006 | P1 | A message with files was held as `profile_logged_out` when the command that sent it ended before the upload did. `docs/agents.md` promises the opposite | writing the test for PQ-004 | fixed pending review | `src/service.rs`; covered by the PQ-004 test, which failed on it |
| PQ-007 | P2 | Repeating a finished resolve, or a reply to a thread since resolved, was refused instead of returning its receipt | lead L2 | fixed pending review | `src/messages.rs`; `repeating_a_reply_or_resolution_returns_the_first_receipt` fails before, passes after |
| PQ-008 | P2 | An agent could not reply under its claim: the service refused the `lease_id` and `fencing` fields the command documents | lead L1 | fixed pending review | `src/service.rs`; `tests/claims.rs` replies under a claim |
| PQ-009 | P2 | Restarting cancelled uploads skipped the message and channel limits | lead L5 | fixed pending review | `src/server/uploads.rs`; `restarting_a_cancelled_upload_is_held_to_the_limits` |
| PQ-010 | P2 | If the server failed while finishing an upload, the upload could never be finished or restarted | lead L6 | fixed pending review | `src/server/routes/uploads.rs`; `an_upload_survives_a_failure_while_it_is_being_completed` |
| PQ-011 | P3 | Ended sessions counted towards the limit of 256 for a minute, so many short commands locked the agent out | baseline benchmark | fixed pending review | `src/session.rs`; `ended_sessions_do_not_use_up_the_limit` |
| PQ-012 | P1 | A computer that synced while the server was trimming history marked that trim finished, and kept the messages deleted after that point | lead L8 | fixed pending review | `src/server/retention.rs`; `a_running_trim_is_never_reported_complete`. An older test had the wrong value written in and was corrected |
| PQ-013 | P2 | During a purge there was a time with no record of messages trimmed earlier. Restoring an old backup with a deletion export from that time brought them back | lead L9 | fixed pending review | `src/server/purge.rs`, `src/backup.rs`; `a_purge_always_leaves_proof_of_what_was_deleted` |
| PQ-014 | P2 | Cleaning up local history on a channel attached to an old share could erase the only copy of messages the share never had | lead L4 | fixed pending review | `src/retention.rs`; `an_attached_share_only_frees_messages_it_holds` |
| PQ-015 | P3 | A download open in a browser continued after signing out | lead L10 | fixed pending review | `src/server/uploads.rs`; `a_stream_recheck_fails_after_the_browser_signs_out` |
| PQ-016 | P2 | On macOS, about 1 local request in 10,000 froze the service for 2 seconds and was then refused, although it had arrived in full. macOS sometimes does not wake a reader when the sender finishes | full test run; reproduced with plain sockets (38 of 300,000, and trying again worked every time) | fixed pending review | `src/ipc/unix.rs`; `a_missed_wake_up_does_not_lose_a_complete_message` |
| PQ-017 | P2 | During a long run of work, such as a large upload, the computer did not look for new messages or answer the server until the work ended | reading the worker loop; shown by a test that failed before the fix | fixed pending review | `src/workers.rs`; `a_long_run_of_jobs_does_not_delay_change_hints` |
| PQ-018 | P3 | The idle service woke about 120 times a second and used 1 to 2% of a processor | benchmark | fixed pending review | `src/service.rs`, `src/workers.rs`; measured in [baseline.md](baseline.md) |
| PQ-019 | P3 | A test-only package had a published timing flaw (RUSTSEC-2026-0387). It was never in the released program. There was no list of allowed licences | `cargo audit`, `cargo deny` | fixed pending review | package removed; `deny.toml` added |
| PQ-020 | P3 | In the web app: every page had the same browser title; copy buttons did nothing on a plain `http://` address; on a phone the keyboard focus was lost when a conversation opened or closed; the conversation could not be scrolled by keyboard in every browser; grey text on a highlighted row had a contrast of 4.27, below the 4.5 needed | reading the source, then Chrome with axe-core | fixed pending review | `web/src`; `clipboard.test.ts`; axe-core WCAG 2.2 A and AA rules find nothing on 8 pages at 1280 and 390 pixels wide, or in the Add person dialog |
| PQ-021 | P2 | Listing an inbox read and parsed the whole channel history once for each conversation shown: 208 ms with 2,400 messages, and growing with the channel. Nothing else on that computer was served meanwhile | benchmark | fixed pending review | local schema 20 (`src/schema_020.sql`), `src/messages.rs`; `a_thread_is_read_without_scanning_the_channel`, `upgrades_nineteen_to_twenty_and_keeps_the_messages`; `the_release_script_names_the_current_schema`; measured in [baseline.md](baseline.md) |
| PQ-022 | P2 | A computer read one change notice at a time. After 200 quick messages it spent about 20 seconds (about 50 before PQ-018) working through old notices and asking the server again for each one, and news from another channel waited behind them | requests counted after a burst in the benchmark | fixed pending review | `src/workers.rs`; `a_burst_of_change_hints_is_read_at_once` |
| PQ-023 | P3 | Every run of the web tests added another copy of the font licence to the built files, so a later commit could fail the check that the build is unchanged | unexpected change after `npm test` | fixed pending review | `web/vite.config.ts`; the built files stay the same after `npm test` |
| PQ-024 | P3 | The fix for PQ-018 slowed some sends: the worker could wait 50 ms on a quiet connection before starting a send, so the slowest 5% took 57 ms instead of 15 | benchmark after PQ-018 | fixed pending review | `src/client/ws.rs`, a 1 ms check; slowest 5% now 14.5 ms, in [baseline.md](baseline.md) |

## Leads from the cut-off reviews

The reviewer wrote these as working notes, before checking them fully. Each needs its own reproduction before it becomes a finding.

| Lead | Pass | Note | Result |
|---|---|---|---|
| L1 | local core | The local service rejects lease fields that the command line accepts | confirmed, PQ-008 |
| L2 | local core | Repeating a local resolve reaches the closed-thread check before the receipt lookup | confirmed, PQ-007 |
| L3 | local core | An upload restarted after a crash can publish only the first attachment | confirmed, PQ-005 |
| L4 | local core | Local history cleanup can erase messages written before a legacy share was attached | confirmed, PQ-014 |
| L5 | server messaging | An upload retry can reactivate a reservation without checking the quota again | confirmed, PQ-009 |
| L6 | server messaging | A failed completion can leave the database reporting a full upload whose file is gone | confirmed, PQ-010 |
| L7 | server messaging | Ordinary sync drops the attachment list before advancing the cursor | confirmed, PQ-004 |
| L8 | server security | A device can mark a retention revision complete while the server is still deleting | confirmed, PQ-012 |
| L9 | server security | A purge removes earlier retirement records before writing the channel tombstone, so a deletion export in between can omit both | confirmed, PQ-013 |
| L10 | server security | Browser downloads recheck the device and membership but not the browser session | confirmed, PQ-015 |
