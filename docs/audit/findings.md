# Findings

Status is one of: open, in progress, fixed pending review, independently verified, rejected with evidence, optional deferred, blocked. Severity follows the [reviewer brief](reviewer-brief.md).

| ID | Severity | Finding | Source | Status | Fix and test |
|---|---|---|---|---|---|
| PQ-001 | P2 | A stop signal just after `server ready` killed the server without its ordered shutdown, because it began listening for signals only after saying it was ready | baseline: `serve_sigterm_exits_cleanly` failed once in 77 programs | independently verified | `src/server/shutdown.rs`, `src/server/mod.rs`; `tests/server.rs::a_signal_right_after_the_ready_line_still_exits_cleanly` fails before, passes after |
| PQ-002 | P3 | Test helpers failed at random when a command exited before reading its input | baseline: CI on pull request 4 | independently verified | 21 test files; commit `Let test commands exit before reading their input` |
| PQ-003 | P2 | Two skills installs at once: the second gave up after 2 seconds and reported that a file could not be written | baseline: CI on `main`, Intel Mac | independently verified | `src/skills.rs` waits 30 s and says another command is running; `tests/skills.rs::an_install_waits_for_another_one_to_finish` |
| PQ-004 | P1 | Files sent to another person never appeared for them. Normal sync ignored the server's file list, so neither side saw the files or could open them | lead L7 | independently verified | `src/sync.rs`; `tests/onboard.rs::files_sent_to_another_computer_arrive` and two `sync::tests` |
| PQ-005 | P1 | When one file of a message finished uploading, all were marked finished. A restart then sent the message without the others, or left it retrying for ever | lead L3 | independently verified | `src/messages.rs::complete_progress`; `finishing_one_file_leaves_the_others_to_upload` fails before, passes after |
| PQ-006 | P1 | A message with files was held as `profile_logged_out` when the command that sent it ended before the upload did. `docs/agents.md` promises the opposite | writing the test for PQ-004 | independently verified | `src/service.rs`; covered by the PQ-004 test, which failed on it |
| PQ-007 | P2 | Repeating a finished resolve, or a reply to a thread since resolved, was refused instead of returning its receipt | lead L2 | independently verified | `src/messages.rs`; `repeating_a_reply_or_resolution_returns_the_first_receipt` fails before, passes after |
| PQ-008 | P2 | An agent could not reply under its claim: the service refused the `lease_id` and `fencing` fields the command documents | lead L1 | independently verified | `src/service.rs`; `tests/claims.rs` replies under a claim |
| PQ-009 | P2 | Restarting cancelled uploads skipped the message and channel limits | lead L5 | independently verified | `src/server/uploads.rs`; `restarting_a_cancelled_upload_is_held_to_the_limits` |
| PQ-010 | P2 | If the server failed while finishing an upload, the upload could never be finished or restarted | lead L6 | independently verified | `src/server/routes/uploads.rs`; `an_upload_survives_a_failure_while_it_is_being_completed` |
| PQ-011 | P3 | Ended sessions counted towards the limit of 256 for a minute, so many short commands locked the agent out | baseline benchmark | independently verified | `src/session.rs`; `ended_sessions_do_not_use_up_the_limit` |
| PQ-012 | P1 | A computer that synced while the server was trimming history marked that trim finished, and kept the messages deleted after that point | lead L8 | independently verified | `src/server/retention.rs`; `a_running_trim_is_never_reported_complete`. An older test had the wrong value written in and was corrected |
| PQ-013 | P2 | During a purge there was a time with no record of messages trimmed earlier. Restoring an old backup with a deletion export from that time brought them back | lead L9 | independently verified | `src/server/purge.rs`, `src/backup.rs`; `a_purge_always_leaves_proof_of_what_was_deleted` |
| PQ-014 | P2 | Cleaning up local history on a channel attached to an old share could erase the only copy of messages the share never had | lead L4 | independently verified | `src/retention.rs`; `an_attached_share_only_frees_messages_it_holds` |
| PQ-015 | P3 | A download open in a browser continued after signing out | lead L10 | independently verified | `src/server/uploads.rs`; `a_stream_recheck_fails_after_the_browser_signs_out` |
| PQ-016 | P2 | On macOS, about 1 local request in 10,000 froze the service for 2 seconds and was then refused, although it had arrived in full. macOS sometimes does not wake a reader when the sender finishes | full test run; reproduced with plain sockets (38 of 300,000, and trying again worked every time) | independently verified | `src/ipc/unix.rs`; `a_missed_wake_up_does_not_lose_a_complete_message` |
| PQ-017 | P2 | During a long run of work, such as a large upload, the computer did not look for new messages or answer the server until the work ended | reading the worker loop; shown by a test that failed before the fix | independently verified | `src/workers.rs`; `a_long_run_of_jobs_does_not_delay_change_hints` |
| PQ-018 | P3 | The idle service woke about 120 times a second and used 1 to 2% of a processor | benchmark | independently verified | `src/service.rs`, `src/workers.rs`; measured in [baseline.md](baseline.md) |
| PQ-019 | P3 | A test-only package had a published timing flaw (RUSTSEC-2026-0387). It was never in the released program. There was no list of allowed licences | `cargo audit`, `cargo deny` | independently verified | package removed; `deny.toml` added |
| PQ-020 | P3 | In the web app: every page had the same browser title; copy buttons did nothing on a plain `http://` address; on a phone the keyboard focus was lost when a conversation opened or closed; the conversation could not be scrolled by keyboard in every browser; grey text on a highlighted row had a contrast of 4.27, below the 4.5 needed | reading the source, then Chrome with axe-core | independently verified | `web/src`; `clipboard.test.ts`; axe-core WCAG 2.2 A and AA rules find nothing on 8 pages at 1280 and 390 pixels wide, or in the Add person dialog |
| PQ-021 | P2 | Listing an inbox read and parsed the whole channel history once for each conversation shown: 208 ms with 2,400 messages, and growing with the channel. Nothing else on that computer was served meanwhile | benchmark | independently verified | local schema 20 (`src/schema_020.sql`), `src/messages.rs`; `a_thread_is_read_without_scanning_the_channel`, `upgrades_nineteen_to_twenty_and_keeps_the_messages`; `the_release_script_names_the_current_schema`; measured in [baseline.md](baseline.md) |
| PQ-022 | P2 | A computer read one change notice at a time. After 200 quick messages it spent about 20 seconds (about 50 before PQ-018) working through old notices and asking the server again for each one, and news from another channel waited behind them | requests counted after a burst in the benchmark | independently verified | `src/workers.rs`; `a_burst_of_change_hints_is_read_at_once` |
| PQ-023 | P3 | Every run of the web tests added another copy of the font licence to the built files, so a later commit could fail the check that the build is unchanged | unexpected change after `npm test` | independently verified | `web/vite.config.ts`; the built files stay the same after `npm test` |
| PQ-024 | P3 | The fix for PQ-018 slowed some sends: the worker could wait 50 ms on a quiet connection before starting a send, so the slowest 5% took 57 ms instead of 15 | benchmark after PQ-018 | independently verified | `src/client/ws.rs`, a 1 ms check; slowest 5% now 14.5 ms, in [baseline.md](baseline.md) |
| PQ-025 | P2 | The limit on password guesses counted only the first person a typed name could mean. With a shared display name, or one account in two organisations, someone who knew one of the passwords could keep clearing the count while guessing the other | automated security check of the password change, before any release | independently verified | `src/server/web/passwords.rs`; `one_known_password_does_not_clear_guesses_at_another` fails before, passes after |
| PQ-026 | P1 | A purge could be certified complete while folders it could not read still held files | cycle 1, 4SS-001 | independently verified | `src/server/purge.rs`; purge tests in `tests/server_purge.rs` |
| PQ-027 | P1 | Adding a passkey that was already under way could bring access back after an administrator had reset or removed it | cycle 1, 4SS-002 | independently verified | `src/server/web/sessions.rs`, `passwords.rs`; tests there |
| PQ-028 | P1 | An administrator who had just lost the role could still finish a change that was waiting its turn, such as giving an agent to someone else | cycle 1, 4SS-003, 3SM-04 | independently verified | `src/server/agents.rs`; `a_change_waiting_its_turn_is_refused_after_losing_the_right_to_make_it` |
| PQ-029 | P1 | A failed history clean-up could continue under a revision that computers had already read, so they kept deleted messages | cycle 1, 4SS-004 | independently verified | `src/server/retention.rs`; tests there |
| PQ-030 | P1 | Restoring with a deletion log that disagreed about the owner could delete a different conversation | cycle 1, 4SS-005 | independently verified | `src/backup.rs`; `deletion_records_that_disagree_about_the_owner_are_refused` |
| PQ-031 | P1 | Approving a retention rule did not fix the end date the person had seen | cycle 1, 4SS-006 | independently verified | `src/server/retention.rs`; tests there |
| PQ-032 | P2 | A restore brought back used invitations and second approvals | cycle 1, 4SS-007 | independently verified | `src/backup.rs`; `restore_applies_revocations_ends_sessions_and_expires_uploads` |
| PQ-033 | P2 | A form left open in one browser tab acted for whoever had since signed in from another tab | cycle 1, 4SS-008 | independently verified | `web/src/lib/session.ts`, `main.tsx`; `session.test.ts`, and a check in Chrome |
| PQ-034 | P2 | Someone who left a channel and joined again could see it but not read it | cycle 1, 4SS-009 | independently verified | `src/server/membership.rs`; `leaving_and_joining_again_gives_access_from_the_new_start` |
| PQ-035 | P2 | People joining an open channel could take the name or place kept for someone invited | cycle 1, 4SS-010 | independently verified | `src/server/membership.rs`; `an_invitation_keeps_its_name_and_place_from_people_joining_directly` |
| PQ-036 | P2 | A channel stayed on the screen with its messages after access to it was taken away | cycle 1, 4SS-011 | independently verified | `web/src/pages/channels.tsx`, `lib/api.ts`; `session.test.ts`, and a check in Chrome |
| PQ-037 | P2 | With accounts in several organisations, a right password could be refused, and one sign-in could block another | cycle 1, 4SS-012 | independently verified | `src/server/web/passwords.rs`; tests there |
| PQ-038 | P2 | Cancelled sign-ins could make more password checks run at once than the memory limit allows | cycle 1, 4SS-013 | independently verified | `src/server/web/passwords.rs`; tests there |
| PQ-039 | P2 | Anyone could open passkey sign-ins without limit and fill the write queue | cycle 1, 4SS-014 | independently verified | `src/server/limiter.rs`; `opening_sign_in_pages_has_its_own_higher_limit`, `one_ipv6_network_counts_as_one_source` |
| PQ-040 | P3 | Cancelling a clean-up told outsiders whether another organisation's purge existed | cycle 1, 4SS-015 | independently verified | `src/server/retention.rs`; outsider cases in the cancel test |
| PQ-041 | P1 | A queued message could be marked sent because of the receipt of a different message, and was then lost | cycle 1, 3SM-01 | independently verified | `src/server/messages.rs`, `src/workers.rs`, `src/service.rs`; `a_receipt_is_found_by_channel_and_sender_not_by_its_number_alone` |
| PQ-042 | P1 | With two agents in one channel, a message could name the wrong one for ever | cycle 1, 3SM-02 | independently verified | `src/server/sessions.rs`, `messages.rs`; `a_message_names_the_agent_that_sent_it` |
| PQ-043 | P1 | A claim or an unfinished action on a reply did not protect the whole conversation, so two agents could do the same work | cycle 1, 3SM-03 | independently verified | `src/server/claims.rs`, `messages.rs`; `an_unsettled_action_on_a_reply_holds_the_whole_thread`, `a_claim_anywhere_in_a_thread_holds_every_reply_to_it` |
| PQ-044 | P1 | Repeating an old request that had changed nothing could undo a later change of owner | cycle 1, 3SM-05 | independently verified | `src/server/agents.rs`; `a_late_retry_of_a_change_that_changed_nothing_still_changes_nothing` |
| PQ-045 | P1 | Consent given before a channel was archived could move work after it was restored | cycle 1, 3SM-06 | independently verified | `src/server/transitions.rs`, `lifecycle.rs`; `nothing_agreed_before_an_archive_can_be_completed_after_it` |
| PQ-046 | P1 | People who had left could still be given work, and their old consent still counted | cycle 1, 3SM-07 | independently verified | `src/server/membership.rs`, `transitions.rs`; `consent_ends_with_the_person_who_gave_it`, `a_question_to_somebody_who_left_the_organisation_is_refused` |
| PQ-047 | P1 | A question could be handed to an agent that is not allowed to answer it. The asker can take a question back only once another agent has answered it, because it cannot answer or close it before that. Tests that handed back an unanswered question now have another agent ask, or answer it first | cycle 1, 3SM-08 | independently verified | `src/server/transitions.rs`; `work_goes_only_to_somebody_who_can_answer_it` |
| PQ-048 | P2 | An agent holding more than about 25 questions could not leave | cycle 1, 3SM-09 | independently verified | `src/server/transitions.rs`; `leaving_works_however_much_is_held_and_replays_exactly` |
| PQ-049 | P2 | In a busy channel the coordination view left out notices without saying so, and read the whole history each time | cycle 1, 3SM-10 | independently verified | `src/server/coordination.rs`, server migration 018; `a_crowded_view_shows_what_needs_doing_and_counts_the_rest` |
| PQ-050 | P2 | Reading one conversation, or an empty page, marked unseen notices as delivered | cycle 1, 3SM-11 | independently verified | `src/server/coordination.rs`; `a_page_without_a_notice_never_marks_it_delivered` |
| PQ-051 | P2 | When the file list could not be read, a message was sent on as if it had no files | cycle 1, 3SM-12 | independently verified | `src/server/sync.rs`; `a_page_fails_when_its_files_cannot_be_read` |
| PQ-052 | P2 | The regular clean-up could delete the bytes of an upload that had just been started again | cycle 1, 3SM-13 | independently verified | `src/server/uploads.rs`; `an_upload_started_again_keeps_its_bytes_from_an_older_sweep` |
| PQ-053 | P2 | A crash at the wrong moment left a file on the disk that nothing ever removed | cycle 1, 3SM-14 | independently verified | `src/server/uploads.rs`; `a_file_without_a_record_is_reclaimed_after_the_grace_period_only` |
| PQ-054 | P2 | A peer that stopped reading could hold its connection open past its sign-in | cycle 1, 3SM-15 | independently verified | `src/server/stream.rs`; `a_peer_that_stops_reading_cannot_hold_a_send_open` |
| PQ-055 | P2 | A short database fault on the server signed computers out until someone signed in again | cycle 1, 3SM-16 | independently verified | `src/server/stream.rs`; `a_fault_of_the_servers_own_never_asks_for_a_new_sign_in` |
| PQ-056 | P2 | Channel lists and rosters of an allowed size were too big for the client to accept | cycle 1, 3SM-17 | independently verified | `src/client/http.rs`, `src/server/roster.rs`; `the_largest_channel_list_and_roster_are_accepted` |
| PQ-057 | P2 | The first message after joining a channel could take 30 seconds to appear | walkthrough | independently verified | `src/server/stream.rs`, `db.rs`; `a_channel_joined_while_connected_gets_hints_at_once` |
| PQ-058 | P3 | At a terminal, refusals were one line of JSON, `COMMAND --help` was refused, and a wrong message field was not named | walkthrough | independently verified | `src/cli.rs`, `src/messages.rs`; `a_refusal_reads_as_a_sentence_for_a_person`, `every_command_explains_itself`, `a_wrong_field_is_named_without_its_value` |
| PQ-059 | P3 | The guide still said there are no passwords | walkthrough | independently verified | `docs/guide/index.html` |
| PQ-060 | P3 | The web app titled a note "No subject" although it had one | Chrome check | independently verified | `web/src/lib/threads.ts`; `threads.test.ts` |
| PQ-061 | P3 | On macOS an install could stop at random. A helper process that ended late interrupted a progress line, and the installer stops on any error. Seen once in a full test run; a small script showed one interrupted print in about 30,000 | full test run | independently verified | `packaging/install.sh`; `an_install_finishes_when_its_progress_cannot_be_printed` fails before, passes after |
| PQ-062 | P2 | A remote job was handed to its worker before the capacity check, so a caller could be told `service_busy` for work that still happened | L11 | independently verified | refused before anything starts; `a_full_service_refuses_before_it_starts_remote_work` |
| PQ-063 | P2 | A message discarded while a resubmit asked the server was written back and sent | L12 | independently verified | `a_message_discarded_during_a_resubmit_stays_discarded` |
| PQ-064 | P2 | Discarding a queued message that was already being sent reported success, and the message still arrived | L17 | independently verified | refused as `being_sent`; `a_message_on_its_way_cannot_be_discarded` |
| PQ-065 | P3 | Discarding a queued message with files kept the file copies for good | L13 | independently verified | `discarding_a_queued_message_removes_its_attachment_copies` |
| PQ-066 | P2 | Local history cleanup did not see a waiting reply, so it could remove the thread being answered. The test used the same wrong name | L15 | independently verified | `the_local_adapter_selects_a_resolved_thread_and_counts_one_unique_file` now uses the stored name |
| PQ-067 | P2 | When one channel of a profile was ready before another, the later one kept its queued messages until the next reconnect | L16 | independently verified | `a_channel_that_is_ready_later_still_gets_its_queue_sent` |
| PQ-068 | P3 | The result of a sign-out or queue pass that took too long was thrown away, although it had happened on the server | L17 | independently verified | awaited once more; `a_late_queue_result_is_awaited_once_more_but_a_late_read_is_not` |
| PQ-069 | P2 | The documented backup and restore could not run: `--deletions` was missing and the service account may not write in `/var/lib`. Reproduced on Linux | L18, L19 | independently verified | commands corrected and run on Linux; `test_every_documented_restore_can_run` |
| PQ-070 | P2 | An update that changes the local journal took no copy first, so going back to the old version was impossible | L20 | independently verified | copied once the service has stopped; `an_update_that_may_change_the_journal_copies_it_first` |
| PQ-071 | P2 | `service start` could finish an interrupted update and then keep serving with the old program | L21 | independently verified | it continues as the new program; `a_start_that_finishes_an_update_runs_the_new_program` |
| PQ-072 | P2 | A failed update or rollback left the local service off | own check | independently verified | `a_failed_update_starts_the_previous_service_again` (update path) |
| PQ-073 | P3 | The program was replaced even when the old service had not stopped within ten seconds | own check | independently verified | refused after 30 seconds; `a_service_that_holds_its_lock_counts_as_running` |
| PQ-074 | P4 | One password test depended on how busy the computer was | full test run | fixed pending review | the test now decides when the work ends |
| PQ-075 | P2 | The fix for LC-013 and PERF-01 made listing an inbox of 2,600 messages take about 120 ms instead of 5 ms. Only the query plan had been checked, not the time | own measurements | independently verified | the search direction now follows how much mail the agent has (`addressed_from`); snapshots go through events, newest first. `an_inbox_stays_cheap_in_a_busy_channel` counts SQLite steps for an agent with much mail and one with little; it failed with each of the three single forms |
| PQ-076 | P3 | The check that an operation ID is new read every earlier send, so sending got slower as the history grew (0.1 ms for 2,800 sends) | own measurements | independently verified | an index on the outbox; `an_operation_id_is_checked_without_reading_every_send` failed without it |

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
| L11 | local core, sync | A remote job is started before the daemon checks its capacity, so the caller can be told `service_busy` for work that happens | confirmed, PQ-062 |
| L12 | local core | A delayed resubmit can recreate a queued message that was discarded | confirmed, PQ-063 |
| L13 | local core | Attachment resubmission has a fault (no detail given) | one fault found, PQ-065; the note gave no detail, so the reviewer may mean another |
| L14 | local core | Attachment cache removal has a fault (no detail given) | confirmed, LC-002 |
| L15 | local core | Retention looks for pending replies under `parent_id`, but queued messages store `reply_to`; a test uses the wrong name too | confirmed, PQ-066 |
| L16 | sync | A profile's replay flag can be cleared while some of its channels still wait for checks | confirmed, PQ-067 |
| L17 | sync | Queue discard and logout can report failure for a request that succeeded on the server | confirmed, PQ-064 and PQ-068 |
| L18 | operations | The documented restore commands omit a required deletion-history choice | confirmed, PQ-069 |
| L19 | operations | A restore needs to create a folder beside the data folder, which the service account may not do | confirmed, PQ-069 |
| L20 | operations | A real schema upgrade can run without a rollback snapshot; the tests reuse one program under several versions | confirmed, PQ-070 |
| L21 | operations | Update recovery can switch the `current` link while the old process keeps serving | confirmed, PQ-071 |

## Reported by Gemini Neon on `87531c3`

These six passes finish cycle 1. The table keeps the reviewer's own ids and severities. Each row was checked against the code before anything changed, and the result says what was done. Where a test is named, it was run with the old fault put back and failed, except in these rows, whose tests were only run on the fixed code: LC-004, LC-012, SYNC-010, OPS-03, CLI-006, CLI-007, WT-01, WT-03, WT-04, WT-06 (the readers), WT-07 and WT-12 (the headers).

| Id | Reported | Finding | Pass | Result |
|---|---|---|---|---|
| LC-001 | P1 | Profile pause/resume unconditionally overwrites purged, revoked, archived, detached, and provisioning channel states | local core | fixed pending review: `src/profiles.rs`; `signing_in_again_never_revives_a_channel_that_is_gone` |
| LC-002 | P1 | bindings::detach unconditionally deletes all on-disk attachment cache files even when --remove-cache is false | local core | fixed pending review: `src/bindings.rs`: the files are removed only with `--remove-cache`; read in code, no test of its own |
| LC-003 | P1 | PendingUpload permanently wedges on auth/keychain failure in UploadPhase::Chunk and busy-loops every 250ms in other phases | local core | fixed pending review: `src/service.rs`; `an_upload_waits_for_a_new_sign_in_instead_of_trying_on` |
| LC-004 | P1 | check_resolution_evidence and start_hydration synchronously block the single-threaded daemon loop on large file hashing | local core | fixed pending review: checksums run on the file threads; `files_are_checked_away_from_the_thread_that_answers` |
| LC-005 | P1 | Timed-out DeferredKind::Publish is dropped without marking the outbox row uncertain or scheduling reconciliation | local core | fixed pending review: `a_send_whose_answer_never_came_is_uncertain_and_checked_again` |
| LC-006 | P2 | start_hydration and daemon_loop service_busy checks mutate DB and spawn jobs before enforcing bounds or preconditions | local core | fixed pending review: capacity is checked before the row changes; read in code, no test of its own |
| LC-007 | P2 | bindings::roster swaps origin and binding_count in its JSON output | local core | fixed pending review: `only_this_computers_agent_stands_for_a_remote_channel` |
| LC-008 | P2 | DeferredKind::Roster queries local bindings with remote_channel_id, always returning binding_count: 0 | local core | fixed pending review: the roster looks the channel up by its local id; read in code, no test of its own |
| LC-009 | P2 | bindings::detach --discard-pending wipes spool files and upload progress for unsettled sync_quarantine rows (and export_pending omits them) | local core | fixed pending review: `a_quarantined_send_is_exported_and_discarded_with_the_channel`, `tests/exit_s07.rs` |
| LC-010 | P2 | resume_uploads compares total pending_uploads length against remaining-slot limit, stalling resumes at >= 8 active uploads | local core | fixed pending review: the limit counts what is really running; read in code, no test of its own |
| LC-011 | P2 | ipc::unix::fallback_dir uses a predictable /tmp path vulnerable to local multi-user squatting DoS | local core | fixed pending review: a second folder private to the user is tried when the name in `/tmp` is taken; `a_taken_name_in_tmp_does_not_keep_the_service_from_starting` |
| LC-012 | P2 | Daemon stop exits immediately without draining, recording unfinished operations, replying to waiting clients, or joining worker threads | local core | fixed pending review: waiting callers get an answer and unanswered sends become `uncertain`; `local_status_keeps_the_two_second_budget_while_a_remote_create_waits` |
| LC-013 | P3 | Hot inbox and wait queries omit SQLite unary +m.message_id required to use schema-20 events_by_message index | local core | the first fix was wrong and made a full inbox slower; replaced by PQ-075 |
| SYNC-001 | P1 | PendingUpload bypasses purge/retirement gates, respawns stopped workers, and tight-loops every 250ms on ReauthRequired/Locked | sync | same cause as LC-003, fixed there |
| SYNC-002 | P1 | download_attachment never refreshes expired access tokens on 401 and streams non-2xx error bodies into temp files | sync | fixed pending review: `a_download_renews_a_token_that_ran_out`; an error body is no longer written to the file |
| SYNC-003 | P1 | remote_session_target and running_remote_targets omit origin = 'remote_self', heartbeating and selecting remote peers | sync | fixed pending review: `only_this_computers_agent_stands_for_a_remote_channel` |
| SYNC-004 | P1 | queue_reconcile permanently fails queued messages and wipes payloads on session_closed instead of renewing session | sync | fixed pending review: `a_waiting_message_outlives_a_session_the_server_closed` |
| SYNC-005 | P1 | PendingRemote 75s timeout drops Publish and other mutations, stranding outbox rows in queued and diverging local state | sync | same as LC-005 |
| SYNC-006 | P1 | reconcile_publish can report definitive failure after an ambiguous re-post may have committed on the server | sync | fixed pending review: `a_refused_repeat_is_checked_against_the_receipt_before_it_counts` |
| SYNC-007 | P1 | Single per-profile worker thread is head-of-line blocked for up to 600s during DownloadAttachment | sync | fixed pending review: downloads have their own thread and share one token; `transfers_do_not_queue_with_the_other_work_of_a_profile`, `two_threads_of_a_profile_renew_a_refused_token_once` |
| SYNC-008 | P1 | Synchronous hash_spool_file blocks the single daemon event loop on up to 4 GiB of disk I/O | sync | same as LC-004 |
| SYNC-009 | P2 | WorkerEvent::DownloadProgress filters by remote_channel_id with a local channel_id, so hydration progress never updates | sync | fixed pending review: matched by the local id; read in code, no test of its own |
| SYNC-010 | P2 | start_hydration strands rows in hydrating on busy/prep errors and PendingHydration ignores concurrent message retirement | sync | fixed pending review: `a_download_that_ends_after_the_message_was_deleted_is_thrown_away`; the busy part is LC-006 |
| SYNC-011 | P2 | sync_quarantine loses held_drafts staged_files, is ignored by spool::unreferenced_staged, and breaks channel detach export/discard | sync | fixed pending review: `a_held_send_keeps_its_files_through_quarantine`, and LC-009 |
| SYNC-012 | P2 | bindings::roster swaps origin and binding_count in tuple destructuring, emitting wrong JSON types and values | sync | same as LC-007 |
| SYNC-013 | P2 | HistoryRetrieve silently truncates threads beyond 32 pages and rehydrate_thread resurrects server-retired messages as live blanks | sync | fixed pending review: `a_message_the_server_removed_stays_a_placeholder_after_a_retrieve`; up to 500 pages, and more is refused instead of cut |
| SYNC-014 | P2 | Parse/protocol errors on background Tombstone and Retirements jobs permanently deadlock channel sync and queue replay | sync | fixed pending review: tried again after 30 seconds; read in code, no test of its own |
| OPS-01 | P1 | postquay doctor reads install.json and update.json from state_dir instead of the managed install root, blinding install and updater diagnostics | operations | fixed pending review: `doctor_reads_the_record_of_the_installed_release` |
| OPS-02 | P1 | self_update::doctor_check_bounds parses top-level JSON instead of data.*, bypassing protocol_major, schema_version, and checks validation | operations | fixed pending review: `the_new_version_must_report_that_it_is_healthy` |
| OPS-03 | P1 | self_update::update returns "current" before verifying manifest signature, revocation, or expiry (freeze-attack bypass under --yes) | operations | fixed pending review: `old_metadata_never_passes_for_being_up_to_date` |
| OPS-04 | P1 | service install-at-login pins the versioned releases/<ver>/postquay path instead of current/postquay, breaking upgrades on reboot | operations | fixed pending review: `a_login_item_follows_the_current_release` |
| OPS-05 | P1 | legacy::adapter::peer_role_of always returns "INFRA", breaking INFRA-authored status delivery and legacy import/cutover | operations | fixed pending review: `a_status_from_either_role_goes_to_the_other` |
| OPS-06 | P2 | packaging/install.sh breaks path_edit preservation and replay-floor checks after self_update, and leaves --base-url unescaped in JSON | operations | fixed pending review: `tests/installer.rs`: an older release is refused after an update; the address may hold only plain URL characters |
| OPS-07 | P2 | self_update::rollback uses a stale InstallRecord after recover_pending_locked() | operations | fixed pending review: the record is read again after recovery; read in code, no test of its own |
| OPS-08 | P2 | backup::create has an unbounded Busy/Locked spin loop and performs 3x fsync lease renewals every 10 ms or 512 KiB | operations | fixed pending review: gives up after 30 seconds of a locked database and renews once a minute; read in code, no test of its own |
| OPS-09 | P2 | deploy/pilot-check.sh and server --check-config hardcode stale schema version 7 (actual: 18), causing pilot checks to fail unconditionally | operations | fixed pending review: the check uses the schema constant; the pilot script expects 18 |
| OPS-10 | P2 | Release workflow uses unpinned actions, images, and floating curl/sh Rust toolchain; self_update falls back to unowned get.postquay.dev | operations | fixed pending review: actions and images are pinned by digest, Rust by version and checksum; the default address is the project's own pages |
| OPS-11 | P3 | server::migrate::validate_objects omits schema-18 index events_work_transferred | operations | fixed pending review: the index is in the list that is checked |
| OPS-12 | P3 | Cargo dependency graph duplicates security-critical crates and pulls C libdbus-sys alongside zbus via keyring features | operations | fixed in part: partly fixed, partly rejected. `tungstenite` is now one version. `libdbus-sys` is not in the Linux build (`cargo tree`). The other duplicates come from other crates and wait for their updates |
| CLI-001 | P1 | Agent session boundary bypass allows `device set-label`, `agent rename`, and `agent assign` inside an agent session | command line | fixed pending review: `an_agent_session_cannot_change_computers_or_owners` |
| CLI-002 | P1 | `postquay roster --json` swaps `origin` and `binding_count` fields and types in local roster output | command line | same as LC-007 |
| CLI-003 | P2 | Bundled `skills/postquay-coordinator/SKILL.md` instructs agents to call non-existent `agent join-preview` / `action: "join"` and rejected `operation_id` field | command line | fixed pending review: `skills_name_only_commands_that_exist` |
| CLI-004 | P2 | `postquay skills update` and `uninstall` without `--host` fail with `skill_unmanaged` when any other host's skill directory exists | command line | fixed pending review: `update_and_uninstall_leave_another_programs_folder_alone`; the first fix missed one place and this test found it |
| CLI-005 | P2 | `postquay self update --json` without `--yes` prints plain text to stdout before JSON output | command line | fixed pending review: asks for `--yes` instead of printing text; read in code, no test of its own |
| CLI-006 | P2 | `service_exit_code()` in `src/cli.rs` diverges from `ErrorBody::exit_code()` and documented exit codes for multiple daemon errors | command line | fixed pending review: one table for both; `every_error_exits_the_same_way_wherever_it_was_found` |
| CLI-007 | P2 | `postquay run` launched from a subdirectory silently moves the child process working directory to the parent binding root | command line | fixed pending review: `tests/onboard.rs`: `postquay run` starts where the person is |
| CLI-008 | P3 | `job status`, `history status`, and `history cancel` return misleading `json_required` for malformed UUIDs | command line | fixed pending review: answers `invalid_payload`; the test for `job status` was corrected |
| CLI-009 | P3 | `parse_command_args()` silently overwrites duplicate flags and consumes `--flag` tokens as values, while `for_a_person()` inspects raw argv including child args | command line | fixed pending review: `a_flag_is_given_once_and_never_swallows_the_next_one` |
| CLI-010 | P3 | `postquay connect --key-stdin` conflates distinct organisations on the same origin and `checked_profiles()` stalls 5s on non-revocation `web_link` errors | command line | fixed pending review: waits only when the server refused the code; organisations stay separate profiles. Read in code, no test of its own |
| CLI-011 | P3 | `read_masked_line()` silently truncates interactive invitations past 512 bytes instead of returning `input_too_large` | command line | fixed pending review: one byte more is kept so that the limit refuses it; read in code, no test of its own |
| CLI-012 | P3 | Factual drift across `docs/agents.md`, `src/cli.rs::help()`, `README.md`, and `server approve` link parsing | command line | fixed pending review: `docs/agents.md`, `docs/coordination.md`, `docs/installation.md`, the help text and the approval link |
| WT-01 | P1 | TUI mutation gate bypassed by local history deletion (`F`), self-update, and rollback | web and terminal | fixed pending review: `every_change_waits_for_a_settled_view` |
| WT-02 | P1 | `GET /web/api/state` ignores database-saved `public_origin`, breaking `ElsewhereNotice` and causing opaque 403s on sign-in and join links | web and terminal | fixed pending review: `the_web_app_knows_an_address_that_was_set_later` |
| WT-03 | P2 | TUI `Start`, `Stop`, and `Bind` drop the selected channel's profile, failing on duplicate channel names across profiles | web and terminal | fixed pending review: `channel_actions_name_the_profile_of_the_selected_channel` |
| WT-04 | P2 | TUI Departure view (`V`) skips loading eligible successors and mis-indexes the successor list | web and terminal | fixed pending review: `tests/tui_coordination.rs`: the person chooses who takes over, then previews |
| WT-05 | P2 | Web Channels mislabels threads older than 200 events as `"Note"`/`"No subject"` and refetches full history on routine non-message events | web and terminal | fixed pending review: `one_conversation_can_be_read_on_its_own`, `web/src/lib/threads.test.ts` |
| WT-06 | P2 | Web SSE `/web/api/live` opens a new SQLite connection on every org-wide event per tab with no connection cap | web and terminal | fixed pending review: readers are used again (0.746 ms became 0.002 ms); `a_reader_is_used_again_until_the_server_stops`, `one_account_cannot_hold_every_connection` |
| WT-07 | P2 | TUI roster overlay (`I`) does not intercept keys: `Esc` quits the TUI and hotkeys fire or trap the popup over other views | web and terminal | fixed pending review: `the_open_roster_takes_every_key` |
| WT-08 | P2 | TUI channel sidebar truncates visible rows to half height and clips the selected channel's metadata line | web and terminal | fixed pending review: row height; seen on screen |
| WT-09 | P3 | TUI confirmation modals (`draw_coord_form`) under-allocate height, clipping footers and wrapped fields/errors | web and terminal | fixed pending review: `a_confirmation_shows_its_phrase_error_and_keys` |
| WT-10 | P3 | Web Setup traps users after a bad setup code and shared `useAction()` leaks stale errors across People/Computers dialogs | web and terminal | fixed pending review: `welcome.tsx`, `people.tsx`, `computers.tsx`; to be seen in the browser check |
| WT-11 | P3 | Web accessibility and status defects: premature `"Live"` indicator, missing `<h1>` on empty/mobile Channels, and `aria-describedby=""` on Dialog | web and terminal | fixed pending review: `live.ts`, `channels.tsx`, `dialog.tsx`; to be seen in the browser check |
| WT-12 | P3 | Browser attachment download endpoint omits `Content-Disposition: attachment` and `X-Content-Type-Options: nosniff` | web and terminal | fixed pending review: `tests/server_uploads.rs`, `a_file_name_cannot_change_the_header` |
| WT-13 | P3 | TUI History footer falsely claims `"Preview only · nothing is removed"` and Channels help advertises unimplemented `Enter detail` | web and terminal | fixed pending review: the footer says what happens and Enter opens the details |
| CONC-01 | P1 | Synchronous IPC I/O on the single daemon thread with resetting per-chunk timeout allows any local client to freeze the daemon | architecture | fixed pending review: a whole request must arrive within two seconds; `a_request_sent_byte_by_byte_cannot_hold_up_the_service` |
| CONC-02 | P1 | `hash_spool_file` and `files.quarantine` synchronously block the single daemon thread on `FilePool` I/O during `resolve` and `attachment` | architecture | same as LC-004 |
| CONC-03 | P1 | Single blocking worker thread per profile head-of-line blocks WebSocket keepalives and all profile RPCs during large transfers | architecture | same as SYNC-007 |
| PERF-01 | P2 | Local journal expression index `events_by_message` (schema 20) is bypassed in five hot inbox, wait, and snapshot queries | architecture | same as LC-013, replaced by PQ-075 |
| PERF-02 | P2 | `UreqRemoteApi` constructs a new `ureq::Agent` on every HTTP call, disabling TCP keep-alive and TLS session reuse | architecture | fixed pending review: `a_connection_is_kept_only_for_a_short_pause` |
| PERF-03 | P2 | Server opens 2–4 fresh SQLite connections per HTTP request and `/web/api/live` opens a fresh DB connection per org-wide hint with full-window web re-fetches | architecture | fixed pending review: with WT-06; the web app reads a conversation again only when it changed |
| CONC-04 | P2 | Server purge/trim workers run blocking SQLite and filesystem I/O on Tokio async threads; background tasks and streams lack shutdown tracking and connection caps | architecture | fixed pending review: reads moved off the async threads. The part about shutdown was rejected at first and is fixed with 3SM2-07 in cycle 2. The reason given then: the runtime waits for blocking work that has begun, and every write goes through the writer, which is stopped last |
| PERF-04 | P2 | Local `daemon_loop` runs four SQLite queries every 100 ms when idle (10 ms when busy), and `LegacyRuntime` wakes every 50 ms with no adapters | architecture | fixed pending review: statements are kept, the targets are read once per round, and the old-folder worker sleeps when it has no folder. The 100 ms round stays: it also watches the clock for sends and pauses |
| ARCH-01 | P2 | Extreme monolithic file concentration (`src/service.rs` at 29,296 lines) and six-layer duplicated untyped JSON dispatch boilerplate | architecture | optional, deferred: true, but splitting a 29,000-line file that works is a large replacement with its own risk and changes nothing for a user. It should be its own story |
| TEST-01 | P2 | `scripts/verify.py` skips web tests and `web/dist` drift checks; web UI lacks component/a11y tests and no performance benchmark exists | architecture | fixed pending review: `scripts/verify.py` runs the web tests and compares the build. Accessibility is checked with axe in the browser check; numbers are in `baseline.md` |
| BUILD-01 | P2 | Tag release workflow skips test and `web/dist` gates, uses unpinned `stable` Rust without `SOURCE_DATE_EPOCH`, and release docs lag behind S12 schemas | architecture | fixed pending review: with OPS-10; the release waits for every check, and the release notes name the current schemas |

## Cycle 2, reported by Gemini Neon on `b4218e0`

| ID | Severity | What was wrong | Source | Status | Fix and test |
|---|---|---|---|---|---|
| LC2-01 | P1 | Resubmitting a queued message with files forgot the files, and the send then failed | local core | independently verified | `a_resubmitted_upload_keeps_its_files` |
| LC2-02 | P1 | A busy disk queue made an upload fail and deleted its files | local core | independently verified | it waits and tries again; `a_busy_disk_delays_an_upload_instead_of_losing_it` |
| LC2-03 | P1 | Uploads skipped the check for deleted channels and removed threads, and could start a worker for a signed-out profile | local core | independently verified | `an_upload_waits_until_the_channel_was_checked`, `signing_out_during_an_upload_starts_no_new_worker` |
| LC2-04 | P1 | A send reported as uncertain stayed `queued` for ten more minutes, so `agent receipt` did not ask the server | local core | independently verified | `a_send_reported_as_uncertain_is_recorded_as_uncertain`. The part about a race with the queue pass is rejected: one worker thread runs the jobs of a profile in order |
| LC2-05 | P2 | A message could be discarded while its files were still being sent | local core | independently verified | the upload ends when its message leaves the queue, instead of refusing the discard; `discarding_a_message_ends_its_upload` |
| LC2-06 | P2 | Files of messages settled by a receipt or a queue pass were never freed | local core | independently verified | `every_way_to_settle_an_upload_frees_its_files` |
| LC2-07 | P2 | Starting or stopping a channel forgot that the server had archived or deleted it | local core | independently verified | the state is kept, but an archived channel can still be started, because that is how a restore is learned; `stopping_and_starting_keeps_what_the_server_said_about_a_channel` |
| LC2-08 | P2 | Checksum work had no time limit and answered with a wrong request ID | local core | independently verified | `files_are_checked_away_from_the_thread_that_answers` |
| LC2-09 | P2 | Slow server requests blocked commands of local channels | local core | independently verified | `a_hung_server_does_not_stop_a_local_channel` |
| PQ-077 | P2 | After about a minute without a server, an upload failed and its files were deleted, even if the sender had agreed to queueing | own check of LC2-02 | independently verified | it tries for about three minutes and then waits in the queue; `a_long_outage_keeps_a_message_that_may_be_queued` |
| SC2-001 | P1 | A refused upload (channel or thread gone) deleted the files instead of holding them; a late refusal deleted the files of a held message | sync client | independently verified | the same rules as for a message without files; an upload the server forgot starts again once. `a_refused_upload_keeps_the_files_for_the_sender_to_decide`, `an_upload_the_server_forgot_starts_again_once`. Its other parts are LC2-03 and LC2-05 |
| SC2-002 | P1 | Threads of a stopped worker could use or overwrite the secret of a newer sign-in, which signs the computer out | sync client | independently verified | `a_stopped_worker_leaves_the_stored_secret_of_a_newer_sign_in_alone`; the worker is stopped before a secret is stored or deleted |
| SC2-003 | P1 | A revoked computer or disabled account looked like an expired sign-in, so waiting messages went out after the next sign-in | sync client | independently verified | they are held for the person; `a_renewal_refused_by_an_administrator_is_not_an_expired_sign_in` |
| SC2-004 | P1 | Same as LC2-04 | sync client | independently verified | with LC2-04. The state is not set back to `queued` later: the receipt check settles it |
| SC2-005 | P2 | Same as LC2-08 | sync client | independently verified | with LC2-08 |
| SC2-006 | P2 | A download that found the sign-in lost blamed the file, and asking again after a timeout started a second download of the same file | sync client | independently verified | `a_remote_download_outcome_settles_the_attachment_state`; the first download goes on and asking again shows its progress |
| SC2-007 | P3 | The thread that starts agents woke 20 times a second with nothing to do | sync client | independently verified | it sleeps until there is work; measured in [baseline.md](baseline.md) |
| 3SM2-01 | P2 | Renaming or assigning an agent without changing anything answered 500 for an operation ID that is not a UUID | server messaging | independently verified | the receipt key is made from the operation ID, so no caller has to change; `a_late_retry_of_a_change_that_changed_nothing_still_changes_nothing` |
| 3SM2-02 | P1 | An upload could be completed in an archived channel, and chunks were accepted from somebody who had just been removed | server messaging | independently verified | `a_finished_file_is_only_accepted_while_the_channel_and_the_person_are_active` |
| 3SM2-03 | P2 | A chunk that raced with completing or cancelling left a file nobody deleted | server messaging | independently verified | the state is checked again under the lock. Checked by reading; the race has no test of its own |
| 3SM2-04 | P1 | Closing a session left its claims active for up to two minutes, and its interrupted effects were not marked uncertain | server messaging | independently verified | `a_closed_session_ends_its_claims_and_holds_its_effects` |
| 3SM2-05 | P2 | The coordination view of a crowded channel could be larger than a client reads | server messaging | independently verified | every part counts towards the limit and the answer says what was left out; `a_crowded_view_still_fits_what_a_client_reads` |
| 3SM2-06 | P2 | The receipt of a large leave lost its revisions, and a person with about 100 agents could not leave | server messaging | independently verified | `leaving_works_however_much_is_held_and_replays_exactly`, `a_person_with_many_agents_can_leave` |
| 3SM2-07 | P2 | Open sockets and background workers went on while the server closed its database. This replaces the part of CONC-04 that was rejected in cycle 1 | server messaging | independently verified | workers are stopped first and sockets are closed with a restart code; `a_stopping_server_says_goodbye_to_open_sockets` |
| 3SM2-08 | P3 | The live feed of the web app had no limit for a slow reader and asked the database about every hidden channel each time | server messaging | independently verified | `an_open_page_only_hears_about_visible_channels`. The limit for slow readers has no test |
| 3SM2-09 | P3 | Completing an upload too early threw away what had been sent | server messaging | independently verified | it is refused and nothing is lost; `an_upload_survives_a_failure_while_it_is_being_completed` |
| 4SS2-001 | P2 | The second of two people with the same name could not sign in with it, and their attempts counted against the first | server security | independently verified | short and display names are looked up together; `people_with_the_same_name_can_each_sign_in_with_it` |
| 4SS2-002 | P2 | Cancelling a trim halfway did not tell the clients what was already deleted. The same was true for one that failed halfway (own check) | server security | independently verified | both announce it once under the next revision; `a_trim_that_resumes_after_another_uses_a_new_revision` covers both |
| 4SS2-003 | P2 | Made-up refresh secrets went through the queue of the single writer | server security | independently verified | a reader refuses unknown secrets first; `a_made_up_secret_never_reaches_the_writer`. The proposed limit per address is not added: these secrets cannot be guessed, and people behind one address would lock each other out |
| 4SS2-004 | P3 | Answers of the web app relied on the proxy for `no-store` and the other security headers | server security | independently verified | `no_cache_keeps_what_the_web_app_was_told` |
| OPS2-01 | P2 | A start from the old program that finished an interrupted update kept running the old version | operations | independently verified | the start hands over to the new program; `a_start_that_finishes_an_update_runs_the_new_program` |
| OPS2-02 | P2 | The installer did not tell the updater what it had installed, so a rollback could choose the wrong release | operations | independently verified | the updater follows the installer's record, and the installer refuses a rolled-back release number under another version; `the_updater_knows_what_the_installer_did` |
| OPS2-03 | P2 | `doctor` did not see an update that was interrupted | operations | independently verified | `doctor_reads_the_record_of_the_installed_release` |
| OPS2-04 | P2 | `self rollback` refused while an update was unfinished, instead of settling it first | operations | independently verified | `an_interrupted_update_can_be_rolled_back` |
| OPS2-05 | P2 | A backup wrote its lease to disk again for every file | operations | independently verified | it renews at most once a minute; the lease test covers it |
| OPS2-06 | P2 | A rollback replaced the journal with a copy it had not checked, and left the service stopped when that failed | operations | independently verified | the checksum is compared before the journal is touched; `only_an_intact_copy_replaces_the_journal`, `a_rollback_without_its_copy_leaves_the_service_running`. A second integrity check is not added: the checksum proves the same |
| OPS2-07 | P2 | Removing the program with its data did not wait for the service to end | operations | independently verified | it waits. The race has no test of its own. The part about a paused service is rejected: it reports itself as running, so it was already stopped |
| OPS2-08 | P2 | An export for a rollback could hold a reply without the message it answers | operations | independently verified | `a_reply_leaves_after_its_parent_or_not_at_all` |
| OPS2-09 | P3 | CI used a floating compiler version, set no build date and ran no licence or advisory check | operations | independently verified | the version is pinned, the date is set and a job runs `cargo deny`. CI has not run on this branch |
| PQ-078 | P2 | After a rollback, `self update` refused the release that was rolled back from | own check of OPS2-02 | independently verified | it may be installed again; `the_updater_knows_what_the_installer_did` |
| CLI2-001 | P2 | Two `skills install` runs at once refused each other's files as strange | CLI and agents | independently verified | the check is repeated under the lock; `an_install_waits_for_another_one_to_finish` |
| CLI2-002 | P2 | A key without `--profile` was refused when any profile of the same server existed | CLI and agents | independently verified | the server says which organisation the key is for; `a_key_connects_to_its_own_organisation` |
| CLI2-003 | P2 | Some commands asked a question although `--json` was given | CLI and agents | independently verified | they refuse. Checked by reading; there is no terminal test |
| CLI2-004 | P2 | `--help` was not found for commands of three words, and `--json` for a launched program changed our own errors | CLI and agents | independently verified | `help_is_found_for_commands_of_three_words` |
| CLI2-005 | P1 | Ctrl-C or a request to end killed `postquay run` before its program, and the session stayed open | CLI and agents | independently verified | the program gets the signal and the session is closed when it ends; `a_launcher_outlives_its_program` |
| CLI2-006 | P3 | Some commands took the next flag for a value, or took a flag twice | CLI and agents | independently verified | one shared check; `a_flag_is_given_once_and_never_taken_for_a_value`. Most of the commands named already refused repeats |
| CLI2-007 | P3 | Typing an invitation could leave the terminal in raw mode, and a long one was cut | CLI and agents | independently verified | the mode always goes back and a long one is refused. No test: it needs a real terminal |
| CLI2-008 | P3 | Agent guidance named an exit code, a feature flag and commands wrongly | CLI and agents | independently verified | the texts are corrected |
| CLI2-009 | P2 | `legacy cutover activate` gave up after two seconds while the service went on | CLI and agents | independently verified | every deferred command is in the timeout test |
| WT2-01 | P2 | A refused sign-in made a page act for whoever another tab had signed in | web and TUI | independently verified | only an answer that changes the sign-in counts, and the server marks it; four cases in `session.test.ts` |
| WT2-02 | P2 | The channel summary cut off folders and the notice that something is missing | web and TUI | independently verified | `windows_and_the_channel_summary_make_room_for_wrapped_lines` |
| WT2-03 | P3 | The roster and form windows cut off their last lines | web and TUI | independently verified | all windows share one size rule; same test |
| WT2-04 | P3 | After leaving a channel, its failed read replaced the notice | web and TUI | independently verified | `a_channel_that_was_left_goes_and_the_notice_stays` |
| WT2-05 | P3 | Same as 4SS2-004 | web and TUI | independently verified | with 4SS2-004 |
| WT2-06 | P3 | A cookie planted by a neighbouring site could take the place of ours | web and TUI | independently verified | `the token only the server can set comes first` |
| WT2-07 | P3 | An old problem stayed on the next setup question and in a reopened dialog | web and TUI | independently verified | two tests in `pages.test.tsx` |
| WT2-08 | P3 | After a failed first load, a page read the whole history of a channel | web and TUI | independently verified | `a channel that failed to load starts with its newest messages` |
| WT2-09 | P3 | The guide named old schema versions | web and TUI | independently verified | corrected, from the output of the real program |
| ARCH2-001 | P1 | One silent or slow local client could stop the service for two seconds. Replaces the fix of CONC-01 | architecture | independently verified | requests are read and answers written on threads of their own, at most 32 each; `a_slow_client_keeps_nobody_else_waiting` |
| ARCH2-002 | P1 | Uploads and long history reads held up everything else of a profile | architecture | independently verified | they have a thread of their own and share the session record; `transfers_do_not_queue_with_the_other_work_of_a_profile`, `two_threads_of_a_profile_start_one_session`. The pass over the send queue stays on the main thread: its order with new sends matters |
| ARCH2-003 | P1 | Shutdown and file work on async threads | architecture | independently verified | the shutdown part was already fixed with 3SM2-07, after the commit this pass read. The folder and disk checks of uploads moved off the async threads |
| ARCH2-004 | P2 | Same as LC2-08 | architecture | independently verified | with LC2-08 |
| ARCH2-005 | P2 | Same as CLI2-009 | architecture | independently verified | with CLI2-009 |
| ARCH2-006 | P2 | Every open page woke once a second and asked about hidden channels | architecture | independently verified | the second part was already fixed with 3SM2-08. A page now wakes only for a change, a stop, or the check of its sign-in; `an_open_page_only_hears_about_visible_channels` also stops the server |
| ARCH2-007 | P2 | Same as SC2-007 | architecture | independently verified | with SC2-007 |
| ARCH2-008 | P2 | The benchmark needed a file that was not in it, and a fixed folder | architecture | independently verified | it is one file and takes a folder |
| ARCH2-009 | P3 | No tests of web pages in CI, floating compiler version | architecture | independently verified | pages are rendered and checked with axe in `npm test`; the version is pinned with OPS2-09. Skipped web checks were already announced. Build paths in the program are left: reproducible builds are not promised |
| PQ-079 | P4 | RUSTSEC-2026-0724 in `zbus`, which stores secrets on Linux | own check | optional, deferred | each use opens a new connection, so only another program of the same person could break one attempt. The repaired version needs `keyring` 5, which is still a preview |

## Cycle 3

A full review of `f4b879a` by Neon, eight passes. The reports are in [cycles/3](cycles/3).

| ID | Severity | What was wrong | Source | Status | Fix and test |
|---|---|---|---|---|---|
| LC3-01 | P1 | Same as SC3-003 and SC3-004 | local core | independently verified | with those two |
| LC3-02 | P1 | Repeating a settled send without files sent it again and changed its receipt | local core | independently verified | only a queued send goes out, an uncertain one is looked up, a settled one returns its receipt; `a_repeated_send_never_goes_out_again_once_it_is_settled`, `an_accepted_message_stays_accepted` |
| LC3-03 | P2 | Same as SC3-005 | local core | independently verified | with SC3-005. Not taken over: treating every server fault as offline, because a fault is not a missing connection |
| LC3-04 | P2 | A channel could be detached while one of its messages was on its way | local core | independently verified | the detach is refused until the answer is there; `a_channel_is_not_detached_while_its_message_is_on_its_way` |
| LC3-05 | P2 | Starting or stopping a channel answered with its old state | local core | independently verified | the answer is what was stored; `stopping_and_starting_keeps_what_the_server_said_about_a_channel` |
| LC3-06 | P3 | The operation ID of a quarantined send could be used again | local core | independently verified | it counts as used; `a_quarantined_operation_id_is_not_free_for_another_send` |
| SC3-001 | P1 | Drafts queued before a revocation were sent after the next sign-in, and a disabled account did not end the sign-in on every route | sync client | independently verified | drafts are held as `grant_revoked`, and every route treats a disabled account alike; `a_revoked_sign_in_holds_its_queue_and_an_expired_one_does_not`, `signing_in_again_sends_nothing_that_was_queued_before_a_revocation`, `a_disabled_account_ends_the_sign_in_whatever_was_asked` |
| SC3-002 | P1 | A late sign-out could end a newer sign-in | sync client | independently verified | `a_late_sign_out_does_not_end_a_newer_sign_in`, `a_stopped_worker_does_not_sign_out_a_newer_sign_in` |
| SC3-003 | P1 | Repeating a send with files started a second upload | sync client | independently verified | `a_repeated_send_does_not_start_a_second_upload` |
| SC3-004 | P1 | An uncertain send with files could be sent again without its receipt | sync client | independently verified | its receipt decides; `an_uncertain_send_with_files_is_left_to_its_receipt` |
| SC3-005 | P2 | After twelve failures an upload began again at once, without a break | sync client | independently verified | it rests for a minute, and the service sleeps meanwhile; `a_waiting_upload_rests_between_attempts_after_a_long_outage`. Same rejected part as LC3-03 |
| SC3-006 | P2 | Two threads could each replace a refused session, and one being started was not ended | sync client | independently verified | `two_threads_replace_a_refused_session_once`, `a_session_that_is_being_started_is_ended_with_its_channel` |
| SC3-007 | P2 | Deleting a channel left the program it was starting running | sync client | independently verified | `deleting_a_channel_stops_what_it_was_starting` |
| SC3-008 | P3 | A refused session renewal did not hold the rest of the queue | sync client | independently verified | one place decides for every refusal; `a_refused_session_renewal_holds_the_rest_of_the_channel_queue` |
| SC3-009 | P3 | A reconnect during a fetch waited for the next regular check | sync client | independently verified | `a_reconnect_during_a_fetch_asks_for_another_one_at_once` |
| 3SM3-01 | P3 | An accepted operation ID of 36 bytes that is no UUID gave an internal error | server messaging | independently verified | `any_accepted_operation_id_can_be_remembered` |
| 3SM3-02 | P3 | Renaming an agent that left gave an internal error | server messaging | independently verified | it is refused as `membership_revoked`; `an_agent_that_left_keeps_its_name` |
| 3SM3-03 | P2 | A person with several agents in a channel saw and settled only what belongs to the oldest | server messaging | independently verified | `the_view_covers_every_agent_the_account_runs`, `any_agent_of_an_account_resolves_what_it_recorded_itself` |
| 3SM3-04 | P2 | Sessions and claims could still change in an archived channel, and an archive left them open | server messaging | independently verified | an archive ends them, and nothing changes afterwards; `a_session_in_a_closed_channel_is_left_alone`, `a_claim_in_an_archived_channel_is_not_released`, the archive test in `tests/server_lifecycle.rs`. A message sent before still gets its receipt; `a_replay_answers_after_a_generation_change` |
| 3SM3-05 | P2 | A silent session was revived and could take a role with a lease that had run out | server messaging | independently verified | it is ended and replaced; `a_silent_session_is_replaced_and_a_live_one_keeps_its_new_tool`, `a_silent_session_cannot_take_the_role`. One older test had expected the fault and was corrected |
| 3SM3-06 | P2 | An agent could leave while an action it recorded on an open question was unsettled | server messaging | independently verified | `an_agent_settles_its_own_actions_before_it_leaves`, and for accounts in `tests/server_account_leave.rs` |
| 3SM3-07 | P3 | Leaving with very much work made events and answers too large to read | server messaging | independently verified | events name at most 500 items and the client reads larger answers; `leaving_works_however_much_is_held_and_replays_exactly` |
| 3SM3-08 | P3 | A stopping server waited for a browser that did not read | server messaging | independently verified | `a_stopping_server_does_not_wait_for_a_slow_browser` |
| 4SS3-001 | P2 | Deleting a channel left its open approvals, with its name | server security | independently verified | `deletion_removes_agent_rows_with_every_reference` |
| 4SS3-002 | P2 | Secrets that were revoked or had expired still reached the single writer | server security | independently verified | a reader answers them; `a_secret_that_is_over_never_reaches_the_writer` |
| 4SS3-003 | P3 | An administrator with a second agent could be refused a trim | server security | independently verified | `an_administrator_with_another_agent_still_qualifies` |
| OPS3-01 | P1 | After a change of signing keys, later updates and an uninstall after a failed update were refused | operations | independently verified | a change that was applied is passed over, and keys are kept only with a release that works; `a_failed_update_with_new_keys_can_be_repeated_and_uninstalled`, `a_signed_rotation_is_persisted_and_used_for_the_next_release` |
| OPS3-02 | P2 | A restored backup left claims and role leases of ended sessions active | operations | independently verified | they end with the sessions; the restore test in `src/backup.rs` |
| OPS3-03 | P2 | The uninstall without the program erased data under a running service, and asked for `--yes` only after removing files | operations | independently verified | `fallback_uninstall_erases_data_only_when_it_may_and_can`, `fallback_uninstall_waits_for_the_service_to_end` |
| OPS3-04 | P3 | An install could remove the login item of another one whose folder begins alike | operations | independently verified | the exact program is compared; `only_the_install_that_registered_it_removes_the_login_item`, `fallback_uninstall_keeps_the_login_item_of_another_install` |
| OPS3-05 | P3 | The help of the pilot check named an old schema | operations | independently verified | corrected |
| CLI3-001 | P2 | Channel commands with `--json` still asked questions in a terminal | CLI and agents | independently verified | one function decides whether anybody may be asked; `json_output_never_waits_for_somebody_at_a_terminal` uses a real terminal |
| CLI3-002 | P3 | Some commands ignored flags that they do not have, or took them twice | CLI and agents | independently verified | `flags_that_mean_nothing_or_contradict_each_other_are_refused` |
| CLI3-003 | P3 | `history policy --enable --interval off` turned the policy off | CLI and agents | independently verified | it is refused; same test |
| CLI3-004 | P3 | With a name of 32 characters, the other name to suggest was the same one | CLI and agents | independently verified | `names_from_folders_and_organisations_are_always_valid` |
| CLI3-005 | P3 | Old schema versions and planned features in the guides | CLI and agents | independently verified | corrected |
| WT3-01 | P1 | The terminal app asked for a policy phrase with this computer's channel ID, which the server refuses | web and TUI | independently verified | it uses the server's ID; `a_server_policy_form_shows_the_exact_phrase_and_updates_an_existing_grant`. The test had used one ID for both |
| WT3-02 | P1 | In the terminal app, Esc during a preview said that nothing changed, yet the local history was still removed | web and TUI | independently verified | an answer that nobody waits for starts nothing; `a_preview_that_nobody_waits_for_starts_nothing` |
| WT3-03 | P2 | An update could be confirmed in a window too small to show the question | web and TUI | independently verified | one size check for every change; same test |
| WT3-04 | P3 | The detach screen said that nothing is written | web and TUI | independently verified | corrected |
| WT3-05 | P3 | The channels page had no heading when its list failed to load | web and TUI | independently verified | `a list of channels that failed to load still has a heading` |
| ARCH3-001 | P2 | Said that finding the newest message of a busy agent reads the whole channel | architecture | rejected with evidence | measured: the same number of steps for 4,000 and 16,000 messages, because SQLite stops at the newest match. The limits of `an_inbox_stays_cheap_in_a_busy_channel` are fixed numbers now and cover this query |
| ARCH3-002 | P2 | A queue asked a server that did not answer again for each message, up to 30 seconds each | architecture | independently verified | it asks once and keeps the rest; `a_queue_asks_an_unreachable_server_only_once`. Rejected: a limit on fetching history behind an upload, since files are limited to 256 MiB |
| ARCH3-003 | P2 | Each batch of a trim read the whole channel, and so did the removal of each thread, which cost far more (1,287,000 steps for a batch among 2,100 messages, now 23,900) | architecture | independently verified | only the batch is read, and messages are found by the index; restoring deletions uses the same code; `a_batch_of_a_trim_reads_only_its_own_threads` |
| ARCH3-004 | P2 | Each live connection kept a database connection open | architecture | independently verified | it borrows one for each check; `quiet_sockets_keep_no_database_open`. Rejected: a limit for the whole server, since accounts are invited and each may have at most 100 |
| ARCH3-005 | P3 | A send with files read them before it was refused because too many were waiting | architecture | independently verified | it is refused first; `a_full_service_refuses_before_it_starts_remote_work` |
| PQ-081 | P2 | After one update on a computer where the service never ran, every later update failed its health check | own test of OPS3-01 | independently verified | a folder that holds only the notes of an update counts as new, and the updater makes it private; `doctor_accepts_a_computer_that_was_only_updated` |

## Cycle 4

A full review of `1cc6297` by Neon, eight passes. The reports are in [cycles/4](cycles/4).

| ID | Severity | What was wrong | Source | Status | Fix and test |
|---|---|---|---|---|---|
| LC4-01 | P1 | Same as the second part of SC4-001 | local core | independently verified | with SC4-001 |
| LC4-02 | P1 | Same as SC4-004 | local core | independently verified | with SC4-004 |
| LC4-03 | P2 | A receipt lookup that was refused held a message without consent | local core | independently verified | `a_refused_receipt_lookup_settles_nothing_without_consent` |
| LC4-04 | P3 | A refused detach had already cancelled pending wakes | local core | independently verified | they are cancelled after the detach; `a_refused_detach_leaves_pending_wakes_alone` |
| SC4-001 | P1 | A sign-in that the server ended was not remembered: an open connection did not hold the queue, and a restart forgot the reason | sync client | independently verified | `a_revoked_sign_in_holds_its_queue_and_an_expired_one_does_not`, `restore_remembers_that_the_server_ended_a_sign_in` |
| SC4-002 | P1 | A download did not notice a disabled account and gave up on a busy server | sync client | independently verified | `a_download_understands_why_it_was_refused` |
| SC4-003 | P2 | After a server restore, removals with reused numbers were missed | sync client | independently verified | `a_generation_regression_uses_the_generation_reason` |
| SC4-004 | P2 | A message with files that got no answer was called failed or stayed queued | sync client | independently verified | it is uncertain and keeps its files; `a_message_with_files_that_got_no_answer_may_have_arrived`. The stop of the service uses the same code but has no test of its own |
| 3SM4-01 | P1 | Work that was returned to nobody could be claimed and answered only by its first recipient | server messaging | independently verified | every active member may, except the one who asked; `returned_work_is_open_to_everybody_but_its_requester` |
| 3SM4-02 | P1 | An action left by a crashed agent was not shown and could not be settled until something else marked it | server messaging | independently verified | `an_abandoned_action_is_shown_and_settled_before_anyone_marks_it` |
| 3SM4-03 | P2 | A session that had gone silent could still act | server messaging | independently verified | one check for every action, and the client renews after a sleep; `a_session_that_went_silent_no_longer_acts`, `a_session_is_renewed_after_a_sleep_or_a_changed_clock` |
| 3SM4-04 | P2 | A page that fell behind was not checked before it was told to reload, and one organisation could push out the notices of another | server messaging | independently verified | one queue per organisation; `a_page_that_fell_behind_asks_about_its_session_first` |
| 3SM4-05 | P2 | Bytes of an upload were written before the channel was checked, and an upload in an archived channel could change | server messaging | independently verified | `an_upload_in_an_archived_channel_is_left_alone` |
| OPS4-01 | P2 | A service that finished an interrupted update stayed paused | operations | independently verified | `a_start_that_finishes_an_update_runs_the_new_program` |
| OPS4-02 | P2 | Moving back to the old program exported messages that were already on the share | operations | independently verified | the same evidence decides as for the check; `state_machine_parity_rollback_and_read_only_share` |
| OPS4-03 | P2 | An uninstall did not wait for a service that was starting, ending or stuck | operations | independently verified | its lock decides; `uninstall_purge_requires_confirmation` |
| OPS4-04 | P3 | An update kept the old end date of the signature | operations | independently verified | `a_start_that_finishes_an_update_runs_the_new_program` |
| OPS4-05 | P3 | Publishing a release removed the notice of changed keys | operations | independently verified | `DownloadSiteTests` in `tests/test_release.py` |
| CLI4-001 | P2 | `wake configure` refused to work without `--json` and asked a question with it | CLI and agents | independently verified | `local_notification_is_the_default_and_the_fixed_launcher_never_sees_message_text`, with a real terminal |
| CLI4-002 | P3 | Some flags without an effect were accepted | CLI and agents | independently verified | `an_argument_that_has_no_effect_is_refused` |
| CLI4-003 | P3 | Some agent commands took a flag for an ID or named the wrong mistake | CLI and agents | independently verified | same test |
| WT4-01 | P2 | The terminal app allowed changes in windows from 60x16 to 64x20, where nothing but a resize hint is shown | web and TUI | independently verified | one limit for drawing and changing; `a_window_that_hides_the_view_blocks_changes` |
| WT4-02 | P2 | In the terminal app, a late answer for one channel was shown, or offered for confirmation, in the view of another | web and TUI | independently verified | every read and preview is matched to its open view, and Esc forgets all of it; `an_answer_for_another_channel_is_dropped` |
| WT4-03 | P2 | In a transfer with more than eight items, Space selected another line than the marked one | web and TUI | independently verified | one numbering, and the lists scroll to the marked line; `a_long_transfer_list_selects_the_marked_line` |
| WT4-04 | P3 | A confirmed trim was refused when the policy had not been read | web and TUI | independently verified | `a_confirmed_trim_does_not_wait_for_the_policy` |
| WT4-05 | P3 | Changing the channel kept the reading position of the last one | web and TUI | independently verified | `another_channel_starts_at_its_first_message` |
| ARCH4-001 | P2 | An inbox, or the newest message of an agent, read much of a busy channel for some mixes of agents | architecture | independently verified | PQ-083: each message knows its place, and the indexes contain it; `an_inbox_stays_cheap_in_a_busy_channel` with quiet, early, late and busy agents, and the upgrade test of schema 20 |
| ARCH4-002 | P2 | Each old conversation on the channels page read the whole channel | architecture | independently verified | an index by thread; `a_thread_is_read_without_the_rest_of_the_channel`. Not taken over: a limit on requests at the same time, since each is cheap now |
| ARCH4-003 | P2 | A trim read all actions for each batch and all uploads for each removed file | architecture | independently verified | two indexes: 559,200 to 49,200 steps for 50 files, and 73,100 to below 42,000 for a batch among 2,100 messages; `a_batch_of_a_trim_reads_only_its_own_threads`. The proposed partial index was measured and is not used by SQLite, so it is a plain one |
| ARCH4-004 | P3 | Said that a snapshot is slow because it asks for the files of each message and for each thread | architecture | rejected with evidence | measured in a release build: 2.5 ms for a snapshot of 200 messages from a channel of 4,000, of which the files take 1.4 ms and each thread 0.03 ms |
| PQ-082 | P2 | A receipt lookup that was refused for another reason marked the message as failed | own check of LC4-03 | independently verified | `a_refused_receipt_lookup_settles_nothing_without_consent` |

## Cycle 5

A review of `40fdc1a` in seven of eight areas: local core by Neon, the others by Sol. Sol's provider refused the area server security, so that one is still missing. The reports are in [cycles/5](cycles/5).

| ID | Severity | What was wrong | Source | Status | Fix and test |
|---|---|---|---|---|---|
| LC5-01 | P2 | A local message with files was not counted as delivered or answered, and woke nobody | local core | independently verified | `tests/wake.rs` |
| LC5-02 | P2 | An action that could not be handed to the server left a record that nobody could settle | local core | independently verified | the record is taken back when nothing was sent (`forget_effect`) |
| LC5-03 | P2 | A signed-out profile still took remote work, and a download then called its file damaged | local core | independently verified | `a_signed_out_profile_takes_no_remote_work`. That a worker could not be started is checked too, but only a system without free threads gets there, so it has no test |
| LC5-04 | P3 | An export to the old program cancelled wakes before the channel had stopped, and left their programs running | local core | independently verified | `an_export_cancels_wakes_only_once_the_channel_stopped` |
| SC5-001 | P1 | While a trim still ran, a computer went past deletions it had not seen | sync client | independently verified | `the_next_deletion_pass_starts_from_what_was_recorded_as_applied` |
| SC5-002 | P2 | After a server restore whose copy had caught up, new deletions with reused numbers were missed | sync client | independently verified | a restore numbers on from the time, so no number comes again; `restore_applies_revocations_ends_sessions_and_expires_uploads` |
| SC5-003 | P1 | A late report of the old connection undid a remembered revocation, and what it had been sending was not held | sync client | independently verified | `a_late_report_does_not_undo_a_revocation`, `a_revoked_sign_in_holds_its_queue_and_an_expired_one_does_not` |
| SC5-004 | P2 | A download refused twice named the wrong reason | sync client | independently verified | `a_download_understands_why_it_was_refused` |
| SC5-005 | P1 | After a restart, a queued message with files could be given up as not sent | sync client | independently verified | `reconciliation_waits_until_every_attachment_entry_is_complete` |
| SC5-006 | P2 | A queue with many messages waited half a minute for each one that got no answer, and everything else of the profile with it | sync client | independently verified | a pass ends after 10 s or one unanswered send and goes on later; `a_queue_pass_ends_after_an_unanswered_send_or_its_time` |
| SC5-007 | P2 | Programs that a wake launcher left behind were never stopped | sync client | independently verified | `what_a_launcher_leaves_behind_is_stopped_with_it` |
| 3SM5-01 | P1 | An upload that timed out for its client could change while the server still finished it | server messaging | independently verified | `a_request_that_timed_out_keeps_its_upload_until_the_writer_answered` |
| 3SM5-02 | P2 | A reply to an agent that moved to another account was dropped if the thread began before that account could read it | server messaging | independently verified | an empty stand-in for what may not be read; `a_reply_to_an_unreadable_message_still_reaches_its_agent` |
| 3SM5-03 | P2 | After a handover, asking back went to the first recipient, and the new holder could not ask | server messaging | independently verified | `who_holds_the_work_now_asks_back_and_is_asked`, `returned_work_is_open_to_everybody_but_its_requester` |
| 3SM5-04 | P2 | In a crowded view, an abandoned action was neither shown nor counted | server messaging | independently verified | they come first, up to 100, oldest first, and the rest is counted; `a_crowded_view_still_fits_what_a_client_reads`. No separate page: settling some brings up the next |
| 3SM5-05 | P2 | Leaving with very much work gave answers too long for the client | server messaging | independently verified | lists end after 500 with exact counts beside them; the events name every item; `leaving_works_however_much_is_held_and_replays_exactly` |
| 3SM5-06 | P3 | A roster left out sessions beyond 1,000 without a word | server messaging | independently verified | it says so (`truncated`); `two_devices_with_the_same_hostname_are_disambiguated` |
| 3SM5-07 | P3 | The largest cursor caused an overflow | server messaging | independently verified | `the_largest_cursor_is_simply_past_the_end` |
| C5-OPS-001 | P1 | A rollback could discard a message accepted just before the service stopped | operations | independently verified | the journal is compared again under the lock of the service |
| C5-OPS-002 | P2 | An update went on although a running service gave no answer | operations | independently verified | the lock decides, and is held while programs are replaced |
| C5-OPS-003 | P2 | When an update in use could not be recorded, it was cleaned up as failed | operations | independently verified | `an_update_in_use_is_finished_later_when_it_cannot_be_recorded` |
| C5-OPS-004 | P2 | The updater could leave the service stopped or paused | operations | independently verified | it clears what it set itself; `tests/self_update.rs` |
| C5-OPS-005 | P2 | The health check of an update accepted an incomplete report | operations | independently verified | `doctor_check_bounds` |
| C5-OPS-006 | P2 | A service could start during an uninstall | operations | independently verified | the lock is held; the install script checks once more before it erases |
| C5-OPS-007 | P2 | Two backups could run at the same time | operations | independently verified | a lock file held for the whole run |
| C5-OPS-008 | P2 | Provisioning could replace the program before it had checked everything | operations | independently verified | the candidate is checked first and the old program kept; `tests/deploy.rs` |
| C5-OPS-009 | P1 | Publishing a release did not rebuild the download site, and could not be repeated | operations | independently verified | `DownloadSiteTests` in `tests/test_release.py` |
| C5-OPS-010 | P2 | The pilot check read the log of another run and compared numbers loosely | operations | independently verified | the log of this run only, and the exact number |
| CLI5-001 | P1 | In a folder whose name is not UTF-8, `here` connected another folder | CLI and agents | independently verified | it is refused; `tests/onboard.rs` |
| CLI5-002 | P2 | Flags meant for a wake launcher were taken as our own | CLI and agents | independently verified | tests of `own_words` |
| CLI5-003 | P2 | The guide asked a question before the second computer was connected | CLI and agents | independently verified | section 7.9 rewritten |
| CLI5-004 | P3 | A link in a folder that is not ours stopped the skill commands | CLI and agents | independently verified | `update_and_uninstall_do_not_look_at_folders_that_are_not_ours` |
| CLI5-005 | P2 | An interrupted first install of the skills could not be repeated | CLI and agents | independently verified | `an_interrupted_first_install_can_be_repeated` |
| CLI5-006 | P3 | A browser that did not open was not noticed | CLI and agents | independently verified | `a_browser_that_did_not_open_is_noticed` |
| CLI5-007 | P3 | Help and guide named flags that do not exist or left some out | CLI and agents | independently verified | help and docs corrected |
| CLI5-008 | P3 | Some wrong commands were answered with a hint about `--stdin` | CLI and agents | independently verified | tests in `src/cli.rs` |
| WT5-01 | P1 | A form stayed open for another person after a different tab had signed in | web and TUI | independently verified | `a form is not kept for another person, whoever finds out first` |
| WT5-02 | P2 | The terminal app took an unknown outcome for a plain failure | web and TUI | independently verified | `a_change_the_server_may_have_made_blocks_the_next_one` |
| WT5-03 | P2 | A deletion between two pages left deleted text on screen | web and TUI | independently verified | `a deletion between two pages leaves nothing of the first one` |
| WT5-04 | P2 | The channels page could say Live and miss a message from the moment it connected | web and TUI | independently verified | `a page catches up when it connects, and once for a burst of hints` |
| WT5-05 | P2 | In a window too small to show it, F could remove local text | web and TUI | independently verified | `a_hidden_view_does_not_arm_the_local_removal` |
| WT5-06 | P3 | A late receipt was shown in another view | web and TUI | independently verified | `a_receipt_is_shown_only_where_it_was_asked_for` |
| WT5-07 | P2 | The confirmation of a transfer did not name who gets what | web and TUI | independently verified | `a_transfer_preview_opens_a_typed_confirmation_and_an_apply_re_reads` |
| WT5-08 | P2 | A trim that needed an approval could not be sent again after it | web and TUI | independently verified | `an_approved_trim_is_sent_again_with_the_same_preview` |
| WT5-09 | P2 | The web app said that a deletion was done when it had only begun | web and TUI | independently verified | `isJob` in `approve.tsx` |
| WT5-10 | P3 | A late refusal appeared in the next dialog | web and TUI | independently verified | `a refusal that comes late does not appear in the next dialog` |
| WT5-11 | P3 | A long roster could not be read to its end in the terminal | web and TUI | independently verified | `a_long_roster_can_be_read_to_its_end` |
| ARCH5-001 | P2 | With 32 slow clients, answers were written by the thread that owns the journal, and open commands had no limit | architecture | independently verified | `answers_for_many_slow_clients_never_wait_in_the_caller`, `only_so_many_commands_are_open_at_once` |
| ARCH5-002 | P2 | Same as SC5-006 | architecture | independently verified | with SC5-006 |
| ARCH5-003 | P2 | Reading a long thread back held up uploads and had no limit in time or memory | architecture | independently verified | its own thread, 40 s and 32 MiB; `a_long_thread_is_read_in_full_or_not_at_all`, `transfers_do_not_queue_with_the_other_work_of_a_profile` |
| ARCH5-004 | P2 | The channels page asked for everything at once, and again for each hint | architecture | independently verified | four at a time, and one read for a burst |
| ARCH5-005 | P2 | The benchmark could count another message or a timeout as a delivery | architecture | independently verified | it looks for the message it sent, counts late ones apart and stops when a send fails |

## Cycle 6

A review of `52e7bbe` in all eight areas by Claude subagents. The reports are in [cycles/6](cycles/6). One more was found by a test of our own: the read that follows a change hid what the change did (`the_read_after_a_change_does_not_hide_its_result`).

| ID | Severity | What was wrong | Source | Status | Fix and test |
|---|---|---|---|---|---|
| LC6-01 | P2 | A journal that could not be written while an answer was applied left a channel without messages until a restart | local core | independently verified | the channel is freed first, and failed passes are repeated; `a_failed_pass_over_the_queue_is_made_again`. Each place where a write can fail has no test of its own |
| LC6-02 | P2 | An action whose record the server refused still could not be settled | local core | independently verified | `an_action_the_server_does_not_know_can_be_settled` |
| LC6-03 | P3 | A settled action kept its thread from being cleaned up for ever | local core | independently verified | `a_settled_action_does_not_protect_a_thread` |
| SC6-001 | P2 | A fetch that failed while the connection was up was not repeated | sync client | independently verified | `a_failed_fetch_is_repeated_less_and_less_often` |
| SC6-002 | P2 | A short fault of the server failed an upload and deleted its files | sync client | independently verified | tests of `is_passing` and of the upload in `src/service.rs` |
| SC6-003 | P2 | A queued message was given up when the server was only busy | sync client | independently verified | same |
| SC6-004 | P2 | A pass over the queue that met a fault was not repeated | sync client | independently verified | `a_failed_pass_over_the_queue_is_made_again` |
| SC6-005 | P3 | No live connection to a server with an IPv6 address | sync client | independently verified | `an_ipv6_address_can_be_reached` |
| SC6-006 | P3 | A message that came through a repair woke nobody | sync client | independently verified | `a_repair_wakes_an_agent_for_what_it_missed` |
| 3SM6-01 | P2 | After a handover, asking back on the earlier answer still went to the first recipient | server messaging | independently verified | tests in `src/threads.rs` |
| 3SM6-02 | P3 | An offer with the coordinator role could not be closed once the role was vacant | server messaging | independently verified | `a_proposal_can_be_closed_after_the_coordinator_left` |
| 3SM6-03 | P3 | Leaving depended on the order of the named items | server messaging | independently verified | `the_order_in_which_items_are_named_does_not_matter` |
| 3SM6-04 | P4 | A refusal listed every held item, too much for a client to read | server messaging | independently verified | at most 500 (`MAX_NAMED_ITEMS`) |
| 4SS6-001 | P2 | A failed cleanup went on deleting after its policy was revoked, and could not be cancelled | server security | independently verified | `a_job_removes_nothing_more_once_its_policy_has_ended`, `a_failed_trim_can_be_cancelled_before_it_is_tried_again` |
| 4SS6-002 | P2 | A restored server deleted again under a policy that may have been revoked | server security | independently verified | policies wait for an administrator; `a_restored_policy_waits_for_an_administrator` |
| 4SS6-003 | P3 | Many made-up names pushed out the count of wrong passwords for a real one | server security | independently verified | `invented_names_do_not_make_room_for_more_guesses`, `a_full_table_does_not_let_go_of_who_is_blocked` |
| 4SS6-004 | P3 | The default age of a server policy was 30 days, not the documented 90 | server security | independently verified | the constant |
| 4SS6-005 | P3 | Names and checksums of deleted files stayed in the database | server security | independently verified | `a_removed_file_leaves_neither_its_name_nor_its_checksum`; schema 18 clears the old ones |
| 4SS6-006 | P4 | Using an old invitation after leaving gave an internal error | server security | independently verified | `leaving_and_joining_again_gives_access_from_the_new_start` |
| C6-OPS-001 | P2 | A failed write of the update journal could keep the service from starting | operations | independently verified | `staged_files_outlive_a_journal_that_cannot_be_written`, `an_update_goes_on_only_over_the_release_it_knows` |
| C6-OPS-002 | P2 | A backup of a busy server could start again without end | operations | independently verified | `a_backup_ends_while_others_keep_writing` |
| C6-OPS-003 | P2 | The Linux release build would stop at `git log` | operations | independently verified | `safe.directory` in the workflow. Only a run on GitHub can prove it, and this branch has had none |
| C6-OPS-004 | P3 | An interrupted update went on over a newer release that the installer had put in place | operations | independently verified | `an_update_goes_on_only_over_the_release_it_knows`. Not done: a lock in the install script, because a portable shell has none |
| C6-OPS-005 | P3 | An uninstall left the line for PATH | operations | independently verified | `the_lines_of_the_installer_are_removed_from_every_file` |
| C6-OPS-006 | P3 | systemd killed the server just as its own time to finish ended | operations | independently verified | 45 s against 30 s and 2 s; `tests/deploy.rs` |
| C6-OPS-007 | P3 | The instructions for a restore were out of date | operations | independently verified | `deploy/README.md`, `deploy/rollback.md` |
| C6-OPS-008 | P3 | A download longer than 60 seconds was stopped | operations | independently verified | limits for connecting and for standing still. There is no limit in total, because the signed size already ends it. No test: it would take a minute |
| C6-OPS-009 | P4 | A full backup disk was reported as damaged data | operations | independently verified | `a_full_backup_disk_is_not_reported_as_damaged_data` |
| CLI6-009 | P2 | Same as 4SS6-004 | CLI and agents | independently verified | with 4SS6-004 |
| CLI6-001 | P3 | A server policy could not be updated from the command line | CLI and agents | independently verified | `--update`; `a_policy_can_be_updated_and_a_local_one_takes_no_server_options` |
| CLI6-002 | P3 | A local policy took server options and ignored them | CLI and agents | independently verified | same test |
| CLI6-003 | P3 | An unknown channel ended with exit code 2, not 3 | CLI and agents | independently verified | `tests/service.rs` |
| CLI6-004 | P3 | The skill told agents to claim every message, which fails on one computer | CLI and agents | independently verified | only where the channel offers claims |
| CLI6-005 | P3 | An argument that is not text crashed the program | CLI and agents | independently verified | `an_argument_that_is_not_text_is_refused` |
| CLI6-006 | P3 | Text of a server could control the terminal | CLI and agents | independently verified | `a_refusal_cannot_control_the_terminal` |
| CLI6-007 | P3 | `docs/agents.md` named commands that do not exist | CLI and agents | independently verified | corrected |
| CLI6-008 | P4 | `postquay history` and `postquay wake` alone did not show their help | CLI and agents | independently verified | `a_policy_can_be_updated_and_a_local_one_takes_no_server_options` |
| WT6-01 | P2 | A change that timed out was shown as a plain failure | web and TUI | independently verified | `a_change_that_timed_out_says_that_it_may_have_happened`, `a_change_that_timed_out_is_uncertain` |
| WT6-02 | P2 | A read that ended let the next change start while one was running | web and TUI | independently verified | `a_change_waits_for_the_change_before_it` |
| WT6-03 | P2 | Most confirmations did not say what they act on | web and TUI | independently verified | `a_confirmation_names_what_it_changes` |
| WT6-04 | P2 | The impact of a purge was cut off in a small window | web and TUI | independently verified | `a_long_view_scrolls_and_shows_the_preview_first` |
| WT6-05 | P2 | One key answered a proposal without saying what it is | web and TUI | independently verified | a typed word; `a_proposal_is_answered_by_name_and_keeps_its_mark` |
| WT6-06 | P2 | In the web app the open conversation was replaced when another got a message | web and TUI | independently verified | `a page catches up when it connects, and once for a burst of hints` |
| WT6-07 | P2 | The terminal joined the lines of a message | web and TUI | independently verified | `a_message_keeps_its_lines` |
| WT6-08 | P3 | A long result was cut, with the link for an approval | web and TUI | independently verified | `the_end_of_a_long_notice_is_visible` |
| WT6-09 | P3 | Whoever offered a transfer could not take it back in the terminal | web and TUI | independently verified | with WT6-05 |
| WT6-10 | P3 | After a join another channel was selected, or the joined one stayed hidden | web and TUI | independently verified | `a_join_selects_the_channel_that_was_joined` |
| WT6-11 | P3 | Esc said that nothing changed while a change was running | web and TUI | independently verified | `closing_a_view_says_nothing_about_a_change_that_is_not_settled` |
| WT6-12 | P3 | Q left in the middle of an update | web and TUI | independently verified | `nobody_leaves_in_the_middle_of_an_update` |
| WT6-13 | P3 | The lines of keys were cut in narrow windows | web and TUI | independently verified | `every_key_bar_fits_into_a_narrow_window` |
| WT6-14 | P3 | One click turned off a key or removed a passkey | web and TUI | independently verified | `what cannot be undone is asked first and says what stops` |
| WT6-15 | P3 | On plain http, a few tabs used every connection of the browser | web and TUI | independently verified | `a page that nobody sees gives its connection back` |
| WT6-16 | P3 | A role was reported as a transfer | web and TUI | independently verified | `a_role_is_not_reported_as_a_transfer` |
| WT6-17 | P4 | The page promised that a new link reconnects a browser | web and TUI | independently verified | wording for browsers of their own |
| ARCH6-001 | P1 | Behind a proxy, a short restart of the server deleted a message with files | architecture | independently verified | with SC6-002 |
| ARCH6-002 | P2 | Same as SC6-003 | architecture | independently verified | with SC6-003 |
| ARCH6-003 | P2 | Same as SC6-004 | architecture | independently verified | with SC6-004 |
| ARCH6-004 | P2 | One failed accept ended the local service | architecture | independently verified | `a_client_that_is_gone_does_not_end_the_listener` |

## Cycle 7

A review of `86eb2f5` in all eight areas by Claude subagents. The reports are in [cycles/7](cycles/7). One more was found by our own check for Windows: a function that only macOS and Linux use failed the lint there, which is an error in CI. And running the Caddyfile showed that Caddy 2.6, the version in Debian 12, refused it, before our change too: it now works with 2.6.2 and 2.11.9, and with the server down neither log of either version contains a join code or a sign-in header.

| ID | Severity | What was wrong | Source | Status | Fix and test |
|---|---|---|---|---|---|
| LC7-01 | P2 | A full disk during an upload ended the message and deleted its files | local core | independently verified | it waits with its files; `an_upload_waits_for_a_journal_that_cannot_be_written` |
| LC7-02 | P2 | An import failed for ever when one step had more files than the file workers take at once | local core | independently verified | the others follow when there is room; `an_import_with_many_small_files_finishes` |
| LC7-03 | P2 | A channel deleted on the server kept its name on a computer where it was stopped, so its successor could not be joined | local core | independently verified | the name goes to the channel that has it on the server, and one channel that cannot be stored does not stop the others; `a_new_channel_takes_the_name_of_a_deleted_one` |
| LC7-04 | P3 | After a resubmit, a repeated send delivered the message twice | local core | independently verified | the operation ID stays; `resubmit_keeps_the_payload_and_the_operation_id` |
| LC7-05 | P3 | A wait whose caller had gone kept its place | local core | independently verified | `a_client_that_left_is_told_from_one_that_still_listens`. That the wait asks this has no test of its own |
| LC7-06 | P3 | A failed export did not always say that the channel was stopped | local core | independently verified | both remaining places say so. No test: it needs a disk that fails in the middle |
| SC7-001 | P3 | A direct send that may be queued was given up when the sign-in was lost | sync client | independently verified | `a_message_that_may_wait_survives_a_lost_sign_in` |
| 3SM7-01 | P2 | Agents that left used up the places of a channel | server messaging | independently verified | only active agents and open invitations count, with a limit of 10,000 for all there ever were; `the_simple_bounds_apply_to_creation_and_joining` |
| 3SM7-02 | P3 | Without its writer thread the server stayed up and refused every change | server messaging | independently verified | it ends, and systemd starts it again; `a_writer_that_ends_by_itself_is_noticed` |
| 3SM7-03 | P3 | Follow-ups to a broadcast question that went back to the queue could not be answered | server messaging | independently verified | `what_was_added_for_an_agent_that_left_is_open_to_others` |
| 3SM7-04 | P4 | The test for 3SM6-03 could not fail | server messaging | independently verified | it now leaves with the items named in both orders, and fails without the fix |
| 4SS7-001 | P2 | A paused policy became active again when its old job ended | server security | independently verified | `a_job_removes_nothing_more_once_its_policy_has_ended`, `a_restored_policy_waits_for_an_administrator` |
| 4SS7-002 | P3 | A longer age did not hold back the job that had begun | server security | independently verified | `a_job_removes_nothing_more_once_its_policy_has_ended` |
| 4SS7-003 | P3 | The file sweep kept names and checksums of deleted messages | server security | independently verified | `a_reclaimed_complete_upload_is_expired_and_a_publish_is_refused` |
| 4SS7-004 | P3 | A link to connect a computer survived a new password | server security | independently verified | `changing_a_password_needs_the_old_one_and_signs_out_other_browsers` |
| 4SS7-005 | P3 | Same as 3SM7-01 | server security | independently verified | with 3SM7-01 |
| C7-OPS-001 | P2 | An interrupted rollback could not be repaired | operations | independently verified | `an_interrupted_rollback_is_recorded_at_the_next_start` |
| C7-OPS-002 | P2 | The installer broke a profile without a last line end | operations | independently verified | `same_version_path_repair_preserves_record_identity` |
| C7-OPS-003 | P3 | An update in use that no longer verifies kept the service from starting | operations | independently verified | `an_update_that_cannot_be_verified_any_more_ends` |
| C7-OPS-004 | P3 | Two error paths left the service stopped | operations | independently verified | both start it again. No test: they need a disk that fails in the middle |
| C7-OPS-005 | P3 | No uninstall when the profile is a link | operations | independently verified | `the_lines_of_the_installer_are_removed_from_every_file` |
| C7-OPS-006 | P3 | The firewall was gone after a restart, and nothing said so | operations | independently verified | `deploy/README.md`, `deploy/provision.sh` and the operator reference say how to keep it |
| C7-OPS-007 | P3 | Join codes could reach the error log of Caddy | operations | independently verified | that log leaves out address and headers; `tests/deploy.rs` checks the template, and both versions of Caddy were run with it |
| CLI7-001 | P3 | `postquay web` opened whatever the server named | CLI and agents | independently verified | only https, or http on this computer; `only_a_web_page_is_opened`. Not limited to the address of the profile, because a server may have a public one as well |
| CLI7-002 | P3 | `channel leave` and the approval link printed server text as it came | CLI and agents | independently verified | `an_approval_address_is_built_here`; `channel leave` has no test of its own for this |
| CLI7-003 | P3 | A change without an answer was called a read to repeat | CLI and agents | independently verified | `a_client_timeout_explains_background_completion_and_how_to_check` |
| CLI7-004 | P3 | The phrase for a server policy was not in the help | CLI and agents | independently verified | the help shows it, and the refusal points there |
| CLI7-005 | P4 | `server setup --address` was dropped without a word | CLI and agents | independently verified | `setup_refuses_an_address_that_the_configuration_overrides` |
| WT7-01 | P2 | A confirmation could name one recipient and send to another | web and TUI | independently verified | `a_transfer_is_confirmed_only_with_its_own_preview` |
| WT7-02 | P3 | After a failed join, pasting an invitation quit the program | web and TUI | independently verified | the field opens again; `a_failed_join_drops_the_invitation_and_preview` |
| WT7-03 | P3 | A read hid that a change had failed | web and TUI | independently verified | `a_change_that_may_have_happened_stays_told_until_a_key` |
| WT7-04 | P3 | The form for a local policy failed when two channels had one name | web and TUI | independently verified | `a_local_policy_names_its_channel_by_id` |
| WT7-05 | P3 | A channel added again from outside stayed hidden | web and TUI | independently verified | `a_channel_that_comes_back_is_shown_again` |
| WT7-06 | P3 | A page shown again said Live before it was connected | web and TUI | independently verified | `a page that nobody sees gives its connection back` |
| WT7-07 | P3 | The refusal to remove a passkey was dropped | web and TUI | independently verified | `a passkey that could not be removed is named after its dialog was closed` |
| WT7-08 | P4 | A new key was never shown when its dialog was closed | web and TUI | independently verified | `a new key is shown although its dialog was closed` |
| WT7-09 | P3 | Some changes that timed out were called a failed read | web and TUI | independently verified | the list has no default now; `a_change_that_timed_out_says_that_it_may_have_happened` |
| ARCH7-001 | P3 | A channel started while all slots were taken got no messages | architecture | independently verified | `a_job_that_finds_no_room_does_not_block_its_channel` |
| ARCH7-002 | P3 | A paused service with an upload used the processor | architecture | independently verified | `a_paused_upload_rests` |
| ARCH7-003 | P4 | A command not begun when the service stopped looked like a fault | architecture | independently verified | it is answered that nothing was changed. No test: the moment cannot be hit reliably |

## Cycle 8

A review of `c82d776` in all eight areas by Claude subagents. The reports are in [cycles/8](cycles/8).

| ID | Severity | What was wrong | Source | Status | Fix and test |
|---|---|---|---|---|---|
| LC8-01 | P3 | The name of a deleted channel stayed taken on a computer where it was archived | local core | independently verified | the server is asked when the name is wanted, and the answer frees it; `a_name_kept_by_an_archived_channel_is_asked_about` |
| LC8-02 | P3 | A full disk while a send was being held ended the upload | local core | independently verified | `an_upload_waits_for_a_journal_that_cannot_be_written` |
| LC8-03 | P3 | A copy that could not be read for a moment was given up as changed | local core | independently verified | `a_copy_that_cannot_be_read_for_a_moment_is_kept` |
| LC8-04 | P3 | An agent given to another person could not be used by them | local core | independently verified | `an_assigned_agent_belongs_to_its_new_person` |
| LC8-05 | P3 | A failed freeze left a stopped channel recorded as running | local core | independently verified | `a_freeze_that_failed_leaves_the_channel_recorded_as_stopped`. The time limit uses the same function and has no test of its own |
| SC8-001 | P2 | A lost answer to a renewal signed the computer out | sync client | independently verified | the same secret works again for an hour while nobody used what the answer carried; `a_renewal_whose_answer_was_lost_can_be_repeated` |
| SC8-002 | P2 | An upload that the server never took was tried for ever | sync client | independently verified | `a_status_without_progress_does_not_start_the_attempts_again` |
| SC8-003 | P2 | A locked keychain was recorded as a sign-in that the server ended | sync client | independently verified | `a_locked_store_found_by_the_open_connection_ends_no_sign_in` |
| SC8-004 | P3 | Retrieved history could bring back what the server had removed | sync client | independently verified | `a_message_the_server_removed_stays_a_placeholder_after_a_retrieve`. The check of the revision for an answer that was under way has no test of its own |
| 3SM8-01 | P2 | A clarification had nobody to go to although its author was still there | server messaging | independently verified | the test of `reply_recipient` in `src/threads.rs` |
| 3SM8-02 | P3 | The answer to a question of an earlier holder went to the wrong agent | server messaging | independently verified | the test of `reply_recipient` in `src/threads.rs` |
| 3SM8-03 | P4 | Other spellings of an ID ended as an internal error | server messaging | independently verified | `an_id_is_taken_only_as_the_tables_keep_it` |
| 4SS8-001 | P3 | A link to connect a computer survived the removal of a passkey and the sign-out of a browser | server security | independently verified | `the_last_passkey_cannot_be_removed` |
| 4SS8-002 | P3 | A running job went on after its policy had expired | server security | independently verified | `a_job_removes_nothing_more_once_its_policy_has_ended` |
| 4SS8-003 | P4 | Previews listed computers that were never connected to the organisation | server security | independently verified | `only_computers_that_were_connected_here_may_hold_a_copy`. The list for archiving has the same condition and no test of its own |
| C8-OPS-001 | P1 | On macOS an installed program did not know its own install, so it could not update or remove itself | operations | independently verified | `the_command_on_the_path_can_update_and_remove_its_install` |
| C8-OPS-002 | P2 | What the updater left behind kept a removed program from being installed again | operations | independently verified | with C8-OPS-001 |
| C8-OPS-003 | P2 | A first install that was cut off could not be run again | operations | independently verified | `a_first_install_that_was_cut_off_can_be_run_again` |
| C8-OPS-004 | P3 | A rollback cut off between its two records stayed half recorded | operations | independently verified | `an_interrupted_rollback_is_recorded_at_the_next_start` |
| C8-OPS-005 | P3 | A service that stopped too late stayed off | operations | independently verified | it may start again, and the message says so. No test: it needs a service that takes longer than the limit |
| CLI8-001 | P3 | Help and guides said that a resubmit gets a new operation ID | CLI and agents | independently verified | corrected in four places |
| CLI8-002 | P4 | Printed JSON could carry characters that control the terminal | CLI and agents | independently verified | `printed_json_cannot_control_the_terminal` |
| WT8-01 | P2 | A change that ended late moved the screen that was open by then | web and TUI | independently verified | `a_change_that_ends_elsewhere_only_tells_its_result` |
| WT8-02 | P3 | Pasting an invitation could still quit the program | web and TUI | independently verified | `a_mutation_block_on_join_confirm_keeps_the_question_open` |
| WT8-03 | P3 | A failed read hid that a change may have happened | web and TUI | independently verified | `a_change_that_may_have_happened_stays_told_until_a_key` |
| WT8-04 | P3 | The list of successors did not come back | web and TUI | independently verified | `the_successors_come_back_after_a_departure_was_called_off` |
| WT8-05 | P3 | Many channels or agents pushed the conversations off the page | web and TUI | independently verified | both lists have a limited height and scroll; `many agents are a number that opens the list`. The height is checked in a browser |
| WT8-06 | P3 | One click took away a person's own administration | web and TUI | independently verified | `an administrator is asked before giving up their own rights` |
| ARCH8-001 | P3 | Background requests to a server that hangs piled up in front of a person's own | architecture | independently verified | `only_a_background_read_becomes_overdue` |
| ARCH8-002 | P3 | Same as LC8-02 | architecture | independently verified | with LC8-02 |

## Cycle 9

A review of `660ccc5` in all eight areas by Claude subagents. The reports are in [cycles/9](cycles/9). The reviewer of server security broke two rules of its brief: it opened the report of cycle 8 on its area, and it wrote and deleted a scratch folder beside the reports. No finding came from either.

| ID | Severity | What was wrong | Source | Status | Fix and test |
|---|---|---|---|---|---|
| LC9-01 | P3 | A download whose end could not be written stayed under way until a restart | local core | independently verified | the end is written again every second until it is; the test of `a_remote_download_outcome_settles_the_attachment_state` |
| LC9-02 | P3 | Repeating a held send said that its ID was used for something else | local core | independently verified | `receipt` answers `held` or `quarantined`, a repeat answers `send_held`; `a_held_send_says_that_it_waits_for_a_person` |
| LC9-03 | P4 | A deleted channel that was only stopped here kept its name | local core | independently verified | `a_name_kept_by_a_channel_that_does_not_run_is_asked_about` |
| SC9-001 | P2 | A keychain locked for a moment stopped a sign-in until a restart, and its queue after that | sync client | independently verified | the service asks again, sooner when a command needs it; `everything_goes_on_once_the_credential_store_opens`, `restore_fails_closed_when_the_store_is_locked_or_the_secret_is_missing` |
| SC9-002 | P3 | A channel whose agents could not be read was stored without the person's own | sync client | independently verified | `a_channel_is_found_later_when_its_roster_cannot_be_read`, `a_channel_without_an_own_agent_is_asked_about_and_repaired` |
| SC9-003 | P3 | A channel rebuilt from a snapshot missed who its agents belong to now | sync client | independently verified | the snapshot names the caller's agents; `a_rebuilt_channel_learns_whose_agents_they_are`, `a_snapshot_names_the_agents_of_the_caller` |
| SC9-004 | P4 | Old history could stop a channel at an archive that was undone | sync client | independently verified | `an_archive_that_was_undone_does_not_stop_an_open_channel` |
| 3SM9-01 | P3 | An agent that works from another computer was listed as offline | server messaging | independently verified | one rule for all four places; `an_agent_counts_as_working_wherever_it_works` |
| 4SS9-001 | P3 | One member could fill the server's memory through the live connection | server security | independently verified | 4 KiB at most, and data ends the connection; `a_client_that_sends_data_is_disconnected` |
| 4SS9-002 | P3 | A browser left open could make a permanent way in | server security | independently verified | links, keys and passkeys need a sign-in of the last ten minutes; `a_link_or_key_needs_a_recent_sign_in` |
| 4SS9-003 | P4 | A workload account could purge a channel | server security | independently verified | `a_workload_administrator_cannot_purge`. Archiving stays open to it, and the documents say so |
| 4SS9-004 | P4 | The description of token renewal was out of date | server security | independently verified | corrected in two places |
| C9-OPS-001 | P2 | An update that failed left a program that no uninstall removed | operations | independently verified | tests in `tests/self_update.rs` and `tests/installer.rs` |
| C9-OPS-002 | P2 | The recovery guide said that no computer has to connect again | operations | independently verified | corrected in the guide and in `deploy/README.md` |
| C9-OPS-003 | P2 | The setup script could leave a log that Caddy cannot open | operations | independently verified | it checks the configuration as the user of Caddy. Run in a container with Caddy 2.6.2 and 2.11.9 |
| C9-OPS-004 | P3 | No update worked where only stop, pause or resume had been used | operations | independently verified | the test in `tests/doctor.rs` |
| C9-OPS-005 | P3 | A message published just before a crash was marked as failed | operations | independently verified | the test in `tests/legacy_adapter.rs` |
| C9-OPS-006 | P3 | Repeating a rollback that was cut off could go forward again | operations | independently verified | `an_interrupted_rollback_is_recorded_at_the_next_start` |
| CLI9-001 | P2 | The documented wake started a coding tool that could not read its message | CLI and agents | independently verified | all examples start `postquay session launch`; the parser test in `src/cli.rs` has the guide's command |
| CLI9-002 | P2 | Coding tools that close inherited handles lost their session | CLI and agents | independently verified | confirmed. The launcher also answers on a private socket, only to programs that descend from the one it started; `a_session_reaches_commands_of_programs_that_close_the_handle` |
| CLI9-003 | P3 | Help and guides asked for a new sign-in where the server asks for an approval | CLI and agents | independently verified | corrected in the help and five documents |
| WT9-01 | P3 | A request that found no room left its view waiting | web and TUI | independently verified | `a_read_that_finds_no_room_leaves_its_view_usable` |
| WT9-02 | P3 | The terminal still asked for a confirmation that was given | web and TUI | independently verified | `a_policy_form_outlives_the_read_it_was_filled_from` |
| WT9-03 | P3 | The scope in the policy form could be typed but never used | web and TUI | independently verified | with WT9-02 |
| WT9-04 | P3 | The policy form had to be finished within 30 seconds | web and TUI | independently verified | the form reads the policy again and keeps what was typed; with WT9-02 |
| ARCH9-001 | P3 | A failed read could send a message without its files | architecture | independently verified | `reconciliation_waits_until_every_attachment_entry_is_complete` |
| ARCH9-002 | P3 | A receipt was looked up without an index | architecture | independently verified | `a_receipt_is_found_without_reading_the_others` |

## Cycle 10

A review of `dcf7168` in all eight areas by Claude subagents. The reports are in [cycles/10](cycles/10).

| ID | Severity | What was wrong | Source | Status | Fix and test |
|---|---|---|---|---|---|
| LC10-01 | P3 | A background read that waited too long could be taken for a lost sign-in | local core | independently verified | the same as SC10-003 |
| LC10-02 | P3 | Agent commands on a locked keychain asked for a new link | local core | independently verified | the same as ARCH10-002 |
| LC10-03 | P4 | A failed journal read could end a send whose files were all there | local core | independently verified | it is read again, as in the checks before it. No test: the fault would have to fall between two statements |
| LC10-04 | P4 | Exported messages were not flushed before the originals were deleted | local core | independently verified | each file and the folder are flushed. No test: it shows only in a power cut |
| SC10-001 | P2 | Two renewed tokens that ran out one after the other ended a valid sign-in | sync client | independently verified | only the refusal of a token this thread renewed itself ends it; `a_token_that_another_thread_renewed_may_have_run_out_too` |
| SC10-002 | P2 | A long download was given up after a second token or three breaks | sync client | independently verified | both counts start again when bytes arrive; `a_download_that_gets_further_goes_on` |
| SC10-003 | P3 | A dropped background read left no answer, which looked like a lost sign-in | sync client | independently verified | `a_read_that_is_not_made_is_answered`; the state is also looked at again after a restart |
| 3SM10-01 | P3 | The error of the last write of a chunk could be lost | server messaging | independently verified | confirmed in the source of tokio 1.55; `a_chunk_that_was_not_written_is_an_error` |
| 3SM10-02 | P4 | One index was missing from the schema check | server messaging | independently verified | `every_index_belongs_to_the_schema_check` drops each index in turn |
| 4SS10-001 | P3 | An old sign-in could still make somebody an administrator | server security | independently verified | `a_link_or_key_needs_a_recent_sign_in`, and a test of the People page. Taking rights away needs no question |
| 4SS10-002 | P3 | Expired tokens and used secrets were kept for ever | server security | independently verified | removed a day after they ran out, at most 100 of each with a renewal; `what_ran_out_long_ago_is_removed` |
| 4SS10-003 | P4 | A new password from a join link left computer links open | server security | independently verified | `a_password_replaced_by_a_link_ends_what_the_old_one_opened` |
| C10-OPS-001 | P2 | A failed update could replace the journal under a service that still ran | operations | independently verified | nothing is put back then, and the update stays open; `a_failed_update_changes_nothing_under_a_service_that_still_runs` |
| C10-OPS-002 | P3 | The runbooks did not say that a restore brings removed access back | operations | independently verified | added to both |
| C10-OPS-003 | P4 | `backup deletions --out NAME` failed after it had written the file | operations | independently verified | the test in `tests/backup.rs` |
| CLI10-001 | P2 | The normal end of a session stopped the running wake of its folder | CLI and agents | independently verified | only a revoke by a person does; the test in `tests/wake.rs` |
| CLI10-002 | P2 | A wake whose tool failed was listed as revoked and did not count towards the limit | CLI and agents | independently verified | an error before anything was read is `launch_failed` and counts; `a_launcher_that_ends_with_an_error_is_reported`. A wake that a person cancels still does not count, which `tests/wake.rs` asks for |
| CLI10-003 | P3 | The wake examples named the tool without its path | CLI and agents | independently verified | whole paths in the help and guides, with the reason |
| CLI10-004 | P4 | A session's command counted as the operator's when its launcher could not be reached | CLI and agents | independently verified | `a_session_reaches_commands_of_programs_that_close_the_handle` |
| CLI10-005 | P4 | Some documents still asked for a new sign-in instead of an approval | CLI and agents | independently verified | corrected in five places |
| CLI10-006 | P4 | The guide did not say how to connect a folder to a private channel | CLI and agents | independently verified | added; the steps are run in `tests/onboard.rs` |
| WT10-01 | P3 | After a refused F the next preview could remove text at once | web and TUI | independently verified | `a_read_that_finds_no_room_leaves_its_view_usable` |
| WT10-02 | P4 | Applying a policy left the waiting mark of the read it replaced | web and TUI | independently verified | cleared; no test of its own |
| WT10-03 | P4 | Somebody with a password and a passkey could confirm only with the password | web and TUI | independently verified | `a passkey may confirm it as well, where there is one` |
| ARCH10-001 | P2 | A late report could mark a locked sign-in as connected without starting its channels | architecture | independently verified | `everything_goes_on_once_the_credential_store_opens` |
| ARCH10-002 | P3 | Two paths did not ask the keychain again | architecture | independently verified | the same test |

## Cycle 11

A review of `e3a00be` in all eight areas by Claude subagents. The reports are in [cycles/11](cycles/11).

| ID | Severity | What was wrong | Source | Status | Fix and test |
|---|---|---|---|---|---|
| LC11-01 | P4 | A failed read right after a stored send could delete the files of that send | local core | independently verified | `an_error_after_the_send_leaves_its_files_alone` |
| LC11-02 | P4 | A queue pass that failed on this computer was not made again | local core | independently verified | `a_queue_that_could_not_be_read_is_looked_at_again` |
| LC11-03 | P4 | The folders made for an export were not flushed | local core | independently verified | they are. No test: it shows only in a power cut |
| LC11B-01 | P3 | A relative export folder was looked for in the folder of the service | local core | independently verified | the command makes it absolute and the service refuses a relative one, also for the export to the old program; `tests/detach.rs` |
| LC11B-02 | P4 | Copies of an unfinished send could stay on disk after a crash | local core | independently verified | at the start nothing owns them, so all are removed; the sweep tests in `src/spool.rs` |
| SC11-001 | P2 | Joining a channel again did not lift what leaving had left behind | sync client | independently verified | `joining_again_lifts_what_leaving_left_behind` |
| SC11-002 | P3 | One agent that left barred the other agents of the same person | sync client | independently verified | `a_refused_agent_does_not_bar_another_one`, `a_channel_departure_holds_queued_rows_and_keeps_held_progress` |
| 3SM11-01 | P2 | A download whose reader stood still never ended and held up purges | server messaging | independently verified | it ends after two minutes, or when access is lost; `a_reader_that_stands_still_does_not_keep_its_download` |
| 4SS11-001 | P4 | Expired secrets of script keys were kept for ever | server security | independently verified | `a_script_leaves_no_expired_secrets_and_a_dead_key_is_shown_as_ended` |
| 4SS11-002 | P4 | A script key ended by reuse was still listed as working | server security | independently verified | the same test |
| 4SS11-003 | P4 | A browser session that a new sign-in replaced stayed valid | server security | independently verified | it ends with the new one; `a_link_or_key_needs_a_recent_sign_in` |
| 4SS11-004 | P4 | The design did not say that an administrator can join a private channel | server security | independently verified | stated |
| 4SS11-005 | P4 | Two documents named a route that is gone | server security | independently verified | corrected |
| C11-OPS-001 | P2 | An update left open could later put the old journal over newer messages | operations | independently verified | the new release stays then, with a message; `messages_written_since_an_update_are_not_given_up` |
| C11-OPS-002 | P3 | A channel moved over from the old program still refused other agents | operations | independently verified | `a_retired_attachment_takes_any_agent_and_queues_nothing`, which also tests the way back |
| C11-OPS-003 | P3 | Each update left a copy of all messages behind | operations | independently verified | only the one a rollback may need stays; `copies_made_for_updates_do_not_pile_up`. Documented |
| C11-OPS-004 | P4 | Running the setup script twice lost the version before | operations | independently verified | `a_repeated_setup_keeps_the_version_before` |
| CLI11-001 | P2 | A second coding tool could start beside the first in one folder | CLI and agents | independently verified | `a_launch_waits_for_the_one_before_it`, `an_agent_at_work_is_neither_doubled_nor_forgotten` |
| CLI11-002 | P3 | Stopping a channel did not stop a woken tool that had begun its work | CLI and agents | independently verified | the second of these tests |
| CLI11-003 | P4 | A woken tool was killed without a chance to end its session | CLI and agents | independently verified | `a_launcher_is_asked_to_end_before_it_is_killed` |
| CLI11-004 | P4 | The help said that turning a server policy off needs an approval, which it does not | CLI and agents | independently verified | corrected |
| WT11-01 | P3 | A page that could not reload went on showing the person before | web and TUI | independently verified | `a page that cannot learn whom it acts for stops showing the last person` |
| WT11-02 | P3 | A late or second question for a proof could drop an action | web and TUI | independently verified | `two actions that need the same proof both go on after it`, `a proof that comes late leaves the next question open` |
| ARCH11-001 | P2 | Each piece of a download was a write on the thread that answers local commands | architecture | independently verified | at most one a second; `progress_is_told_at_most_once_a_second` |
| ARCH11-002 | P3 | A slow launcher was taken for a refusal | architecture | independently verified | `a_session_reaches_commands_of_programs_that_close_the_handle` |
| ARCH11-003 | P4 | Same as LC11-02 | architecture | independently verified | with LC11-02 |
| ARCH11-004 | P4 | A test did not prove what it was named for | architecture | independently verified | `everything_goes_on_once_the_credential_store_opens` |

## Cycle 12

A review of `7ccaf8b` in all eight areas by Claude subagents. The reports are in [cycles/12](cycles/12).

| ID | Severity | What was wrong | Source | Status | Fix and test |
|---|---|---|---|---|---|
| LC12-01 | P3 | A message that may have arrived was given up after a day without asking the server | local core | independently verified | it is asked first and never sent late; `an_expired_message_that_may_have_arrived_is_asked_about`. That the start of the service marks them is not tested |
| LC12-02 | P4 | A failed read counted as a passed check for deleted channels and messages | local core | independently verified | `a_failed_read_does_not_pass_for_a_check_or_end_a_catch_up` |
| LC12B-001 | P3 | A busy server and several plain refusals were shown as an unexpected error | local core | independently verified | one table names them all; `every_refusal_of_the_server_is_named_and_agrees_with_its_exit_code` |
| LC12B-002 | P3 | Attaching a joined channel again without naming the agent was refused | local core | independently verified | the only own agent is used, and with several the error lists them; `tests/detach.rs` |
| SC12-001 | P3 | An own agent that joined or left on another computer was not followed here | sync client | independently verified | `an_own_agent_that_joins_or_leaves_elsewhere_is_followed`, `a_channel_departure_holds_queued_rows_and_keeps_held_progress` |
| 3SM12-01 | P3 | Removing a file or claim in a trim still read all uploads or actions | server messaging | independently verified | two indexes; `a_batch_of_a_trim_reads_only_its_own_threads` now removes files that exist |
| 3SM12-02 | P4 | One action ID could stand for a second action, which was then not recorded | server messaging | independently verified | refused on the server and here; `effects_move_forward_only_and_hold_the_work_until_resolved`, `a_signed_out_profile_takes_no_remote_work` |
| 4SS12-001 | P3 | Files of deleted messages stayed when the channel was archived soon after | server security | independently verified | `an_archive_loses_only_the_files_of_deleted_messages` |
| 4SS12-002 | P4 | The server document still named routes that do not exist | server security | independently verified | corrected; `the_documents_name_only_routes_that_exist` checks every one |
| C12-OPS-001 | P2 | Going back after a resumed update could put the old journal over newer messages | operations | independently verified | what is not known counts as newer; `going_back_over_an_unknown_journal_is_refused` |
| C12-OPS-002 | P3 | The service did not stop while many messages waited for the shared folder of the old program | operations | independently verified | `the_thread_ends_although_nobody_reads_its_events` |
| C12-OPS-003 | P4 | Programs of old releases were never removed | operations | independently verified | `programs_that_no_rollback_needs_are_removed`; the call after an update is not tested. Documented |
| CLI12-001 | P3 | Archiving or freezing a channel left its woken tool running | CLI and agents | independently verified | `a_channel_that_ended_in_any_way_stops_its_programs` |
| CLI12-002 | P4 | Stopping the service killed a woken tool at once | CLI and agents | independently verified | it is asked to end first; `a_launcher_is_asked_to_end_before_it_is_killed` |
| WT12-01 | P3 | Proving who you are broke off a download of the same browser | web and TUI | independently verified | `a_download_outlives_a_new_proof_but_not_the_end_of_the_session` |
| ARCH12-001 | P4 | A catch-up that could not be submitted was forgotten | architecture | independently verified | `a_failed_read_does_not_pass_for_a_check_or_end_a_catch_up` |

## Cycle 13

A review of `5d7768e` in all eight areas by Claude subagents. The reports are in [cycles/13](cycles/13).

| ID | Severity | What was wrong | Source | Status | Fix and test |
|---|---|---|---|---|---|
| LC13-01 | P3 | Repeating a stored local send started the recipient's agent again | local core | independently verified | a repetition says `replayed` and wakes nobody; `a_repeated_send_is_no_new_delivery`, `one_message_starts_an_agent_once` |
| LC13-02 | P4 | Repeating a finished resolution was refused when its evidence was gone | local core | independently verified | `a_repeated_resolution_is_answered_without_its_evidence` |
| LC13-03 | P4 | An operation ID in capital letters was not found by three commands | local core | independently verified | `a_message_on_its_way_cannot_be_discarded` covers discard and resubmit; the receipt command has no test of its own |
| LC13B-01 | P3 | A trim that stopped part of the way left files that nothing names, and wrong counts | local core | independently verified | `a_trim_that_stops_tells_what_it_removed`; the two callers have no test of their own |
| LC13B-02 | P4 | Attaching a channel again failed after its agent was renamed | local core | independently verified | `tests/detach.rs` |
| SC13-001 | P2 | A person who had left a channel could not join it again from this computer, and was told that all is ready | sync client | independently verified | the join is sent to the server; `a_person_who_left_a_channel_can_join_it_again` |
| SC13-002 | P3 | An agent renamed elsewhere kept its old name here | sync client | independently verified | `a_renamed_agent_is_known_by_its_new_name` |
| 3SM13-01 | P4 | The coordinator page was read in several steps and could mix two states | server messaging | independently verified | one read transaction; no test, because the moment between the reads cannot be hit on purpose |
| 4SS13-001 | P3 | A used invite or a revoked key asked again and again held up the writes of others | server security | independently verified | a reader answers first; `a_secret_that_is_over_never_reaches_the_writer`. The limit on starting a passkey from a link has no test |
| C13-OPS-001 | P3 | A file called `manifest.json` broke the export for the older client | operations | independently verified | such a message is left out with a reason; `a_reply_leaves_after_its_parent_or_not_at_all` |
| C13-OPS-002 | P3 | There was no way to replace the signing key | operations | independently verified | `scripts/release.py rotate` and a section in `docs/publishing.md`; `a_signed_rotation_is_persisted_and_used_for_the_next_release` uses it |
| C13-OPS-003 | P3 | The deployment page showed an old proxy file and options that are gone | operations | independently verified | removed, with links to the real ones |
| C13-OPS-004 | P4 | The proxy overwrote how long a browser may keep the app | operations | independently verified | only added where the server says nothing; run with Caddy 2.6.2 |
| C13-OPS-005 | P4 | `doctor --bundle NAME` was refused without a folder | operations | independently verified | `bundle_refuses_an_existing_file_and_symlink` |
| C13-OPS-006 | P4 | Nothing looked for known holes in the web packages | operations | independently verified | `npm audit` for what reaches a browser runs in CI |
| CLI13-001 | P3 | The document promised that a wake notices a tool started by hand, and two channels could wake two agents in one folder | CLI and agents | independently verified | the document says what happens; `two_bindings_of_one_folder_take_turns` |
| CLI13-002 | P3 | `legacy attach` and `legacy import` looked for a relative folder in the wrong place | CLI and agents | independently verified | made absolute, and a relative one is refused by the service; `a_relative_share_is_refused` |
| CLI13-003 | P4 | `channel reattach` without a folder was always refused | CLI and agents | independently verified | it takes the current folder and says so; `tests/detach.rs` |
| WT13-01 | P3 | The terminal could offer the role to another agent than the marked one | web and TUI | independently verified | `the_role_is_offered_to_the_marked_agent_and_no_other` |
| WT13-02 | P3 | The keyboard lost its place when some dialogs closed | web and TUI | independently verified | a web test |
| WT13-03 | P3 | An update could install another version than the one that was confirmed | web and TUI | independently verified | `an_update_takes_only_the_version_that_was_named` and a terminal test; that `self update` passes on the version it asked about has no test |
| WT13-04 | P4 | A server that did not answer was shown as a refused request or link | web and TUI | independently verified | a web test |
| ARCH13-001 | P3 | A command for a shared folder could wait for a thread that waited for the service | architecture | independently verified | `a_command_is_answered_although_the_event_line_is_full`, `a_stop_that_was_given_up_stops_nothing_later`, `long_work_makes_room_for_a_command` |
| ARCH13-002 | P4 | Calls that came while the service stopped got no answer | architecture | independently verified | no test of its own |
| ARCH13-003 | P4 | A queued message that was taken, with an unreadable answer or a crash, counted as not sent | architecture | independently verified | `a_send_that_was_taken_is_not_failed_for_an_unreadable_answer`, `a_pass_that_broke_off_may_have_sent_its_messages` |

## Cycle 14

A review of `63aa924` in all eight areas by Claude subagents. The reports are in [cycles/14](cycles/14).

| ID | Severity | What was wrong | Source | Status | Fix and test |
|---|---|---|---|---|---|
| LC14-01 | P4 | The receipt of a claim made with an operation ID in capital letters was not found | local core | independently verified | all commands use the usual form of the ID; no test of their own |
| LC14-02 | P4 | Repeating a stored send while offline was refused | local core | independently verified | `a_repeated_send_never_goes_out_again_once_it_is_settled`; a repetition with files has no test |
| LC14B-01 | P4 | An export made an existing folder private without saying so | local core | independently verified | only a new folder is made private; `a_quarantined_send_is_exported_and_discarded_with_the_channel` |
| 4SS14-001 | P4 | A proxy on the same machine was not recognised by a server that listens on `[::]` | server security | independently verified | `one_ipv6_network_counts_as_one_source` |
| C14-OPS-001 | P2 | After the signing key was replaced, computers set up with the new installer could not run `self update` | operations | independently verified | a replacement file whose key the computer already trusts is passed over; `a_computer_that_knows_the_new_key_updates_past_its_rotation` |
| C14-OPS-002 | P4 | `release.py rotate` failed in a relative folder and left an unsigned file there | operations | independently verified | signed before anything is written; `test_a_rotation_is_signed_for_every_target` |
| C14-OPS-003 | P4 | The guide promised older versions that the new installer refuses after a replacement | operations | independently verified | the guide says how to install them |
| CLI14-001 | P4 | Some printed JSON could still control the terminal | CLI and agents | independently verified | one function prints all of it; `tests/skills.rs`, `tests/web.rs`. The text form of `postquay server` has no test |
| CLI14-002 | P4 | A refused wake host was told to use `all`, and two lines of `docs/agents.md` were wrong | CLI and agents | independently verified | `configure_validates_host_launcher_and_bounds`; the lines are corrected |
| WT14-01 | P3 | The keyboard lost its place when the button that opened a dialog was switched off meanwhile | web and TUI | independently verified | a web test |
| WT14-02 | P3 | A channel was called empty while its messages were loading or could not be loaded | web and TUI | independently verified | a web test |
| WT14-03 | P3 | Reading again in the terminal dropped everything chosen for a transfer | web and TUI | independently verified | `reading_again_keeps_what_was_chosen_for_a_transfer` |

## Cycle 15

A review of `52d581c` in all eight areas by Claude subagents. The reports are in [cycles/15](cycles/15).

| ID | Severity | What was wrong | Source | Status | Fix and test |
|---|---|---|---|---|---|
| LC15-01 | P4 | Sending a message of a local channel again gave a journal error | local core | independently verified | `a_message_of_a_local_channel_cannot_be_resubmitted` |
| LC15-02 | P4 | The second of two overlapping resubmits gave a journal error | local core | independently verified | `a_receipt_settles_a_draft_that_another_resubmit_moved` |
| LC15B-001 | P4 | A folder could be given to a detached channel, which switched its working channel off | local core | independently verified | refused with `channel_detached`; `local_channels_and_already_detached_channels_fail_closed`. Reattaching also switches an existing folder on, without a test |
| SC15-001 | P3 | Rebuilding a channel with several own agents could skip older messages | sync client | independently verified | one function finds the start for all four places; `a_rebuild_starts_at_the_earliest_of_the_own_agents` |
| SC15-002 | P3 | Large rosters made the terminal view fail as a whole | sync client | independently verified | at most 50 agents of a channel, then ever shorter lists; `many_colleagues_never_make_the_snapshot_too_large`, `every_list_gives_way_when_the_snapshot_is_too_large` |
| 3SM15-01 | P3 | When an agent left, work that nobody had checked lost its mark | server messaging | independently verified | `work_to_be_checked_stays_so_when_its_new_holder_leaves` |
| 3SM15-02 | P4 | Applying a transition accepted a lease and a number and never looked at them | server messaging | independently verified | both are refused as unknown fields, by the service and the server; no test of its own |
| 4SS15-001 | P4 | A link or key that waited its turn was made after its sign-in had ended | server security | independently verified | the sign-in is read again in the same transaction, also for a change of rights; `a_sign_in_that_ended_while_a_request_waited_gives_nothing` |
| 4SS15-002 | P4 | Two spellings of one name showed whether that person has a password | server security | independently verified | `every_spelling_of_an_unknown_name_is_counted_together` |
| C15-OPS-001 | P2 | After the signing key was replaced, only `self update --yes` worked; an update that a person confirms was refused | operations | independently verified | all three places read the one replacement file beside the stable release; `a_signed_rotation_is_persisted_and_used_for_the_next_release` |
| C15-OPS-002 | P3 | The installer called a key different when only the comment after it differed | operations | independently verified | the type and data are compared; `rerun_merges_the_trust_store_and_never_unrevokes`. The keys built into the installer have no test of their own for this |
| CLI15-001 | P4 | `wake configure` asked to confirm a request that was already refused | CLI and agents | independently verified | `tests/wake.rs` |
| CLI15-002 | P4 | Giving a folder to another channel left the program of the old one running | CLI and agents | independently verified | `a_channel_or_folder_that_ended_in_any_way_stops_its_programs` |
| CLI15-003 | P4 | `postquay run` did not say that the program was not found | CLI and agents | independently verified | `a_new_person_needs_one_link_and_two_commands` |
| WT15-01 | P3 | After a transfer was offered its items stayed chosen for the next one | web and TUI | independently verified | `a_transfer_preview_opens_a_typed_confirmation_and_an_apply_re_reads` |
| WT15-02 | P4 | A question over a dialog left the keyboard behind that dialog | web and TUI | independently verified | a web test |

## Cycle 16

A review of `6ece9d9` in all eight areas by Claude subagents. The reports are in [cycles/16](cycles/16).

| ID | Severity | What was wrong | Source | Status | Fix and test |
|---|---|---|---|---|---|
| LC16-01 | P4 | The operator command for a transition still accepted a lease and a number that nothing reads | local core | independently verified | refused as unknown fields there and in the contract; no test of its own |
| LC16B-001 | P3 | Joining again under the same name after a server was restored gave a journal error and stopped the channel list | local core | independently verified | the earlier holder gives the name up; `a_name_that_the_server_gave_again_moves_to_the_new_agent` |
| SC16-001 | P4 | A late refusal for an old sign-in could end the new one | sync client | independently verified | the event names its sign-in and an older one is ignored; `a_locked_store_found_by_the_open_connection_ends_no_sign_in` |
| 3SM16-01 | P4 | The same as LC16-01 | server messaging | independently verified | see LC16-01 |
| 4SS16-001 | P3 | An administrator computer or script key can make somebody an administrator without a recent sign-in | server security | independently verified | documented, not refused: these are existing routes for programs, and refusing would break the public API. Now under Limits in docs/hld/17-keys-and-web-app.md, with what to check afterwards |
| 4SS16-002 | P4 | Two spellings of a name still showed whether that person has a password | server security | independently verified | the same rule as for WT16-02, also for the second person of a name after the first was removed; same test |
| C16-OPS-001 | P4 | Deleting files after a purge did not look for a backup that had started since | operations | independently verified | it waits while a backup holds the files; `a_restart_resumes_deleting_without_a_second_tombstone` |
| CLI16-001 | P4 | `postquay here` called a folder ready although its channel was stopped | CLI and agents | independently verified | it says how to start it; `a_new_person_needs_one_link_and_two_commands` |
| CLI16-002 | P4 | The coordinator skill left out fields that leaving and proposals need | CLI and agents | independently verified | text of the skill; no test |
| WT16-01 | P2 | The web app showed unknown as the sender for an agent that left, and the new name after a rename | web and TUI | independently verified | the page shows the name the message was written under, the server falls back to it; a web test and `leave_without_a_successor_returns_everything_to_unassigned` |
| WT16-02 | P4 | A sign-in name in another alphabet was not found in other capitals | web and TUI | independently verified | one rule finds a name and counts guesses at it; `a_name_in_any_alphabet_signs_in_in_any_capitals` |
| ARCH16-001 | P3 | Uploads to one server that does not answer took all places | architecture | independently verified | at most 4 of the 16 for one profile; `a_server_that_does_not_answer`, `a_repeated_send_does_not` |

## Cycle 17

A review of `475a23a` in all eight areas by Claude subagents. The reports are in [cycles/17](cycles/17).

| ID | Severity | What was wrong | Source | Status | Fix and test |
|---|---|---|---|---|---|
| LC17-01 | P3 | Repeating a send while the first attempt was on its way could record as failed what had arrived | local core | independently verified | refused as `being_sent`, and a refusal leaves a send in doubt alone; `a_send_is_not_repeated_while_it_is_on_its_way`, `accepted_and_failed_rows_do_not_keep_a_replay_payload` |
| LC17B-01 | P3 | The names and checksums of sent files stayed after their message was trimmed or deleted on the server | local core | independently verified | they go with it, also for those trimmed earlier; `a_trim_that_stops_tells_what_it_removed`, `apply_retirements_clears_content_holds_replies_and_keeps_events`, `upgrades_nineteen_to_twenty_and_keeps_the_messages` |
| LC17B-02 | P4 | A change of the local retention rules could be stored without its record | local core | independently verified | one transaction; `a_policy_change_and_its_record_go_together` |
| SC17-001 | P2 | A message with files failed for good when its session had been closed in between, as after an archive | sync client | independently verified | a new session is opened once, or tells the reason; `a_file_is_reserved_again_with_a_new_session` |
| SC17-002 | P3 | One conversation deleted on the server held back the other messages of the channel | sync client | independently verified | only that one is held; `a_refused_agent_does_not_bar_another_one` |
| SC17-003 | P4 | Polling did not wait as long as the server had asked | sync client | independently verified | it does; `polling_waits_as_long_as_the_server_asked` |
| 4SS17-001 | P4 | Which refusal a sign-in got could still tell whether a name exists | server security | independently verified | it depends on the typed name alone; `the_answers_never_tell_whether_a_name_exists` |
| 4SS17-002 | P4 | A sender that hung up during the password check was not counted | server security | independently verified | counted before the slow work and taken back if it was no guess; no test of its own for the hanging up |
| C17-OPS-001 | P3 | An update that stopped after it was recorded could go back to a release that cannot read the journal | operations | independently verified | the limits of the right release are used; `an_update_that_was_almost_recorded_knows_what_the_old_release_reads` |
| C17-OPS-002 | P3 | Trimming a published message made the comparison at the cutover fail for ever | operations | independently verified | compared by what is left, and counted as `trimmed`; `the_documented_runbook_order_with_live_traffic_reaches_parity` |
| C17-OPS-003 | P3 | The other side of the cutover seemed active because its lock file stays behind | operations | independently verified | the error and the runbook say when to delete it; `activate_rechecks_the_share_and_the_peer_lock` |
| CLI17-001 | P3 | `postquay here` called a folder ready although the person had left its channel | CLI and agents | independently verified | it says so and how to join again; `a_person_who_left_a_channel_can_join_it_again` |
| CLI17-002 | P4 | A local channel could not be started or stopped when a shared one has the same name | CLI and agents | independently verified | `--local`; `profiles_and_channels_end_to_end` and the suite `lifecycle` |
| CLI17-003 | P4 | The coordinator skill did not say what applying a leave needs | CLI and agents | independently verified | text of the skill; no test |
| CLI17-004 | P4 | The agent skill did not describe `evidence` | CLI and agents | independently verified | text of the skill; no test |
| WT17-01 | P3 | The terminal view hid a channel after one agent left although another own agent is still there | web and TUI | independently verified | the answer says whether one stays; `a_leave_tells_whether_another_own_agent_stays`, `a_channel_with_another_own_agent_stays_after_one_left` |
| WT17-02 | P3 | The confirmation of a departure did not name the agent that leaves | web and TUI | independently verified | it does; `a_confirmation_names_what_it_changes` |
| WT17-03 | P4 | Direction characters in a file name could hide its real ending | web and TUI | independently verified | left out where the web app shows the name and in the download; a web test and `a_file_name_cannot_change_the_header` |
| ARCH17-001 | P3 | One server that does not answer could take all places for background work and for commands | architecture | independently verified | at most 16 for one profile and 48 in all, and what found no place comes next time; `one_profile_leaves_places_for_the_others_and_for_commands`, `a_full_profile_keeps_its_catch_up_and_its_heartbeats_for_later`, `a_probe_without_an_answer_is_not_repeated_at_once` |
| ARCH17-002 | P4 | A late connection event of an old sign-in changed the state of the new one | architecture | independently verified | it names its sign-in; `a_locked_store_found_by_the_open_connection_ends_no_sign_in` |
| ARCH17-003 | P4 | The status of a purge did not say that it waits for a backup before it deletes files | architecture | independently verified | it says so; `a_restart_resumes_deleting_without_a_second_tombstone` |

## Cycle 18

A review of `613703c` in all eight areas by Claude subagents. The reports are in [cycles/18](cycles/18).

| ID | Severity | What was wrong | Source | Status | Fix and test |
|---|---|---|---|---|---|
| LC18-01 | P4 | IDs typed in capital letters were accepted but not found | local core | independently verified | used as they are stored; `typed_ids_are_used_as_they_are_stored` |
| LC18B-01 | P4 | The documents promised that files cited by a resolution are kept on a shared channel | local core | independently verified | they say what happens: only an attached legacy share keeps them, elsewhere the file can be fetched again; no test |
| LC18B-02 | P4 | Repeating the creation of a channel with another agent name lost the first request and blamed somebody else | local core | independently verified | the first request is kept, and `channel list --all` brings the channel here; `a_channel_that_was_made_before_is_not_called_somebody_elses` |
| SC18-001 | P3 | A message that was trimmed or deleted looked like an empty one | sync client | independently verified | `removed` says why, the terminal view shows it, and `inbox --open` leaves it out; `inbox_open_limit_cursor_and_head_are_session_bound`, `a_message_that_is_gone_says_so`, `a_message_that_is_gone_is_not_shown_as_empty` |
| SC18-002 | P3 | An agent was started for a message that had been deleted | sync client | independently verified | no longer; `a_repair_wakes_an_agent_for_what_it_missed` |
| SC18-003 | P3 | A send with files that an earlier run may have sent could be recorded as failed | sync client | independently verified | recorded as uncertain and asked about; `a_send_that_gives_up_says_when_an_earlier_run_may_have_sent_it` |
| 3SM18-01 | P2 | An administrator could not override an unavailable holder: no command made the preview that the override needs | server messaging | independently verified | `coordination override-preview`, for administrators only, whose answer has the phrase to confirm; `an_override_preview_names_what_it_moves`, `a_person_who_left_a_channel_can_join_it_again` |
| 3SM18-02 | P3 | When an override took work from several agents, none of them was told | server messaging | independently verified | all of them are, also when it expires; `an_override_tells_everyone_it_takes_work_from` |
| 4SS18-001 | P3 | When a computer connected again, its old credential stayed valid | server security | independently verified | the old ones are removed, so showing one cannot end the new sign-in either; `a_computer_that_connects_again_ends_its_old_credential` |
| 4SS18-002 | P4 | For a person who came back, the answer named the wrong kind and date | server security | independently verified | read from what is stored; `a_person_who_comes_back_is_shown_as_they_are` |
| C18-OPS-001 | P3 | When the journal could not be put back after a failed update, the old release came back alone and could not read it | operations | independently verified | the journal comes first, and without it the new release stays and is started again; `a_release_does_not_go_back_without_its_journal` |
| CLI18-001 | P3 | `postquay here` called a folder ready while the computer was signed out or the channel was archived | CLI and agents | independently verified | it says so and what to do; `a_new_person_needs_one_link_and_two_commands`, `a_folder_knows_that_its_channel_was_archived` |
| CLI18-002 | P3 | The coordinator skill did not say that moving work needs a handover message first | CLI and agents | independently verified | text of the skill; no test |
| CLI18-003 | P3 | `postquay here --agent NAME` in a folder with a local channel moved it to the server without a word | CLI and agents | independently verified | the channel stays where it is, and a local one is named as such; `a_new_person_needs_one_link_and_two_commands` |
| CLI18-004 | P4 | Two details of docs/agents.md were wrong | CLI and agents | independently verified | corrected; no test |
| WT18-01 | P4 | In the terminal view a local channel could not be started, stopped or bound when a shared one has the same name | web and TUI | independently verified | it says which one it means; no test of its own, the command behind it is tested in the suite `lifecycle` |
| WT18-02 | P3 | The end of long views and the warnings before a transfer or departure could not be seen | web and TUI | independently verified | Page Up and Page Down, with the number of rows left, and the warnings are in the confirmation; `every_view_shows_all_of_its_rows`, `a_confirmation_names_what_it_changes` |
| WT18-03 | P4 | The terminal view offered an older release as an update | web and TUI | independently verified | it says that it is older; `an_older_release_is_not_offered_as_an_update` |
| WT18-04 | P4 | The web app showed old dates without their year | web and TUI | independently verified | the year is there when it is not this one; a web test |
| ARCH18-001 | P3 | After a reconnect catching up could wait up to 60 seconds, because of the fix of SC17-003 | architecture | independently verified | the own wait is forgotten, the one that the server asked for is kept; `a_reconnect_forgets_the_own_wait_but_not_the_one_the_server_asked_for` |

## Cycle 19

A review of `fc22830` in all eight areas by Claude subagents. The reports are in [cycles/19](cycles/19).

| ID | Severity | What was wrong | Source | Status | Fix and test |
|---|---|---|---|---|---|
| LC19-01 | P3 | Every legacy command was refused for a local channel when a shared one has the same name | local core | independently verified | they mean the local one, since a legacy share belongs to no other; `activate_rechecks_the_share_and_the_peer_lock`, `attach_status_start_detach_keeps_history_and_never_writes_a_peer_role` |
| LC19-02 | P4 | IDs in capital letters were still not found for tickets, a session launch and a session revoke | local core | independently verified | used as they are stored; two tests of the suite `session`. The two ticket fields have no test of their own |
| LC19B-01 | P3 | A local trim that was cut off blocked every later legacy import of its channel | local core | independently verified | it is ended at the next start or import; `trim_offline_and_restart_while_another_device_keeps_its_history`, `a_chunk_refuses_to_commit_when_the_channel_is_no_longer_importable` |
| 3SM19-01 | P4 | The coordination view stayed as it was for up to 30 seconds after a person left the channel | server messaging | independently verified | read again at once, and the agents of that person are followed as well; `whoever_leaves_makes_the_coordination_view_old`, `an_own_agent_that_joins_or_leaves_elsewhere_is_followed` |
| 4SS19-001 | P3 | A cleanup that stopped because its grantor lost their rights went on by itself when the rights came back | server security | independently verified | what it had not reached is skipped, for a policy and for a manual trim; `a_job_removes_nothing_more_once_its_grantor_lost_their_rights` |
| C19-OPS-001 | P3 | A first update that was cut off did not know what the old release can read | operations | independently verified | the old release writes it down before anything changes, and for an update that an older release began the copy of the journal tells; `a_first_update_that_was_cut_off_knows_what_the_old_release_reads` |
| C19-OPS-002 | P3 | Running `provision.sh` again reset the settings of the server, including a legal hold | operations | independently verified | an existing configuration stays unless `--replace-config` is given; `a_repeated_setup_keeps_the_settings`. The whole script was not run on a host |
| CLI19-001 | P3 | `postquay here --channel` still said Ready for an archived channel | CLI and agents | independently verified | it says that the channel is archived and ends with an error; `a_name_kept_by_a_channel_that_does_not_run_is_asked_about`, `a_person_who_left_a_channel_can_join_it_again` |
| CLI19-002 | P3 | After an archived channel was restored, `postquay here` named no way on | CLI and agents | independently verified | it names the command that starts the channel, which is how this computer asks the server; `a_person_who_left_a_channel_can_join_it_again` |
| CLI19-003 | P3 | `postquay here` failed in a finished local folder when several servers are connected | CLI and agents | independently verified | the folder works as before and no server is offered; `a_key_connects_to_its_own_organisation` |
| CLI19-004 | P4 | The same as LC19-02, for the session commands | CLI and agents | independently verified | see LC19-02 |
| CLI19-005 | P4 | Two documents said that `inbox --open` leaves out only resolved threads | CLI and agents | independently verified | corrected; no test |
| WT19-01 | P4 | The Updates view of the terminal cut off its last rows without a sign | web and TUI | independently verified | it scrolls and says how many rows are left; `the_updates_view_shows_all_of_its_rows` |
| ARCH19-001 | P3 | After a restart, old leases could take all places for remote commands while one server did not answer | architecture | independently verified | leases that ran out long ago end on this computer, and the others wait for a place like other work; `a_lease_whose_time_is_long_over_ends_here`, `leases_from_before_the_start_leave_places_for_the_others` |

## Cycle 20

A review of `2b897a7` in all eight areas by Claude subagents. The reports are in [cycles/20](cycles/20).

| ID | Severity | What was wrong | Source | Status | Fix and test |
|---|---|---|---|---|---|
| LC20-01 | P3 | `history retrieve` put messages back into a detached channel, also after its local copy was removed | local core | independently verified | refused before the request and again when the answer arrives; `a_detached_channel_gets_no_history_back`. The second check has no test of its own |
| LC20B-01 | P3 | The history of a channel that was detached could not be removed any more when it had been purged or left | local core | independently verified | `detach --remove-cache` works on a detached channel; `a_revoked_membership_survives_detach_and_blocks_reattach` |
| LC20B-02 | P3 | After a cutover the old share still counted as a second copy, so a local cleanup could remove the only one | local core | independently verified | only a share that is in use counts, a policy that is left pauses, and no new one is taken; `an_attached_share_only_frees_messages_it_holds`, `a_local_policy_stops_when_its_share_is_out_of_use` |
| SC20-001 | P3 | A channel that a person left on one computer stayed running on their other one | sync client | independently verified | a refusal for a running channel starts the question that settles it; `a_running_channel_the_server_no_longer_finds_is_asked_about` |
| 3SM20-01 | P3 | A proposal that waits for the caller could be hidden behind newer ones, and old ones counted as pending for ever | server messaging | independently verified | what waits for the caller comes first, and one that ran out is listed for a day; `a_proposal_that_waits_for_the_caller_is_listed_first` |
| 3SM20-02 | P4 | The coordination view stayed old after an agent was given to another person or renamed | server messaging | independently verified | read again at once; `whoever_leaves_makes_the_coordination_view_old` |
| 4SS20-001 | P3 | A stopped cleanup of a former administrator paused the policy of their successor | server security | independently verified | a job changes only the grant it belongs to, and with nothing left to delete it ends; `a_job_removes_nothing_more_once_its_grantor_lost_their_rights` |
| 4SS20-002 | P4 | A member change that waited for its turn was still made after its computer was disconnected | server security | independently verified | the computer is checked again in the same transaction; `a_disconnected_computer_changes_no_member` |
| C20-OPS-001 | P3 | After an update the service ended with the terminal it was started from | operations | independently verified | one way to start it, in a process group of its own; `the_service_starts_in_a_process_group_of_its_own`. On Windows it gets no console window; that was only compiled |
| C20-OPS-002 | P4 | The rollback guide did not say that computers have to be connected again | operations | independently verified | added for a rollback and for a new host; no test |
| CLI20-001 | P2 | An agent that took over work could not read it, nor the handover message | CLI and agents | independently verified | in a shared channel an agent reads every thread it may see, and one without a recipient is for all; `a_member_of_a_shared_channel_reads_threads_it_takes_no_part_in` |
| CLI20-002 | P3 | `postquay here --agent` in a folder with two agents made a third channel and switched both off | CLI and agents | independently verified | only a channel settles which one is meant; `two_folders_with_one_name_are_two_agents` |
| CLI20-003 | P3 | Two folders with the same name became one agent without a word | CLI and agents | independently verified | the second gets a free name, and sharing an agent on purpose is said; `two_folders_with_one_name_are_two_agents` |
| CLI20-004 | P4 | Two more documents said that `inbox --open` leaves out only resolved threads | CLI and agents | independently verified | corrected; no test |
| CLI20-005 | P4 | The prompt for a handover asked for a status with a recipient, which is refused | CLI and agents | independently verified | it asks for a question, and the skill says that a status has no recipient; no test |
| WT20-01 | P4 | A view of the terminal could open scrolled down | web and TUI | independently verified | every view opens at its beginning; `a_view_opens_at_its_beginning` |
| ARCH20-001 | P3 | An agent could renew, release or use the claim of another agent of the same person, and settle its effect | architecture | independently verified | refused on the computer, and the server is told which agent asks; `an_agent_does_not_use_the_claim_of_another_agent`, `an_agent_does_not_resolve_what_its_sibling_recorded`. That the computer names the agent has no test of its own |

## Cycle 21

A review of `c27f66d` in all eight areas by Claude subagents. The reports are in [cycles/21](cycles/21).

| ID | Severity | What was wrong | Source | Status | Fix and test |
|---|---|---|---|---|---|
| LC21-01 | P3 | A repeated send that an earlier run may have delivered was recorded as failed for good when the server could not be reached | local core | independently verified | it stays in doubt and its receipt decides; `a_send_the_last_run_may_have_made_is_not_given_up` |
| LC21-02 | P4 | Discarding a message that may have arrived said only that it was discarded | local core | independently verified | `may_have_arrived` in the answer and a sentence for the person; the mark also follows a held and a queued-again message; `a_discard_says_that_the_message_may_have_arrived`. The sentence has no test of its own |
| LC21B-01 | P3 | After a channel moved to another old share, a local cleanup counted what only the first share had as a second copy | local core | independently verified | each message remembers its share; `an_attached_share_only_frees_messages_it_holds`, `two_roles_interoperate_over_one_share_with_attachments` |
| LC21C-01 | P3 | An override or duty whose answer was lost was reported as not made | local core | independently verified | settled from its receipt or reported uncertain, and a rename, assignment or device label says that it may have happened; `a_dropped_override_or_duty_is_settled_from_its_receipt`, `a_change_that_timed_out_says_that_it_may_have_happened` |
| LC21C-02 | P4 | A repeated release or effect resolution was refused instead of answered from its receipt | local core | independently verified | both reach the server; `an_agent_does_not_use_the_claim_of_another_agent`, `a_resolution_can_be_repeated_but_not_changed` |
| 3SM21-01 | P3 | Renaming an agent sent no hint, so others kept the old name | server messaging | independently verified | sent like for an assignment; `a_channel_joined_while_connected_gets_hints_at_once` |
| 4SS21-001 | P4 | A browser change that waited for its turn was still made after that browser was signed out | server security | independently verified | the session is checked again in the same transaction, in all five places; `a_change_that_waited_behind_the_sign_out_is_not_made` |
| C21-OPS-001 | P3 | After a failed update the service could stay paused for good | operations | independently verified | the pause ends before the service is started, and with every update that is given up; `a_failed_update_leaves_no_pause_when_the_service_does_not_start`. An update given up by a later one, and a rollback whose service does not stop, have no test of their own |
| C21-OPS-002 | P4 | The deployment guide did not ask for a backup before a new binary | operations | independently verified | added; no test |
| C21-OPS-003 | P4 | A restore that could not take its place left a readable copy | operations | independently verified | removed, with a message that names the cause; `a_restore_that_cannot_take_its_place_leaves_no_copy` |
| CLI21-001 | P3 | `postquay connect` told scripts not to retry when the server was busy | CLI and agents | independently verified | busy and passing failures can be tried again; `a_busy_server_does_not_end_a_connect_for_good` |
| CLI21-002 | P3 | Connecting to a server moved a folder off its channel without saying so | CLI and agents | independently verified | it names the channel and asks; `connecting_another_server_asks_before_it_moves_the_folder` |
| CLI21-003 | P4 | The command help said that an agent reads only threads it takes part in | CLI and agents | independently verified | corrected; no test |
| CLI21-004 | P4 | The list of fields of `resolve` left out `evidence` | CLI and agents | independently verified | added; no test |
| WT21-01 | P3 | A long link or path widened a conversation instead of wrapping | web and TUI | independently verified | such words wrap in texts and subjects; looked at in a browser at 375 px, no test |
| WT21-02 | P4 | A late answer about a removed person asked about whatever name was in the form | web and TUI | independently verified | the answer keeps the person it is about; `a late answer about a removed person asks about that person` |
| WT21-03 | P4 | The activity list called every approval a deletion | web and TUI | independently verified | it says that a request was approved; no test |

## Cycle 22

A review of `c38dea8` in all eight areas by Claude subagents. The reports are in [cycles/22](cycles/22).

| ID | Severity | What was wrong | Source | Status | Fix and test |
|---|---|---|---|---|---|
| LC22-01 | P4 | Discarding a message that was set aside did not say that it may have arrived | local core | independently verified | the mark that it may have arrived follows a message that is set aside; `a_discard_of_a_message_set_aside_says_that_it_may_have_arrived` |
| LC22B-01 | P4 | A channel that was deleted for everybody could be attached again after a detach | local core | independently verified | the state and its reason survive a detach and a stop; `a_purged_channel_stays_purged_after_a_detach_and_a_stop` |
| LC22B-02 | P4 | Detaching a channel discarded messages that may have arrived without saying so | local core | independently verified | the answer counts them, the copy names each and the person reads a sentence; `a_quarantined_send_is_exported_and_discarded_with_the_channel`. The sentence has no test of its own |
| LC22C-01 | P4 | A message whose time ran out while it was on its way was recorded as failed for good | local core | independently verified | it stays in doubt and its receipt decides; `a_message_that_expired_on_its_way_is_asked_about` |
| LC22C-02 | P4 | One reply without its parent stopped the move from an old share for good | local core | independently verified | the import goes on, and the last step asks about such replies; `a_delta_with_an_unresolved_reply_goes_on_to_parity` |
| LC22C-03 | P4 | Discarding a message that was set aside did not say that it may have arrived | local core | independently verified | same cause as LC22-01: the mark now follows the message; `a_discard_of_a_message_set_aside_says_that_it_may_have_arrived` |
| LC22D-01 | P4 | Discarding a message that was set aside did not say that it may have arrived | local core | independently verified | same cause as LC22-01: the mark now follows the message; `a_discard_of_a_message_set_aside_says_that_it_may_have_arrived` |
| SC22-001 | P4 | Discarding a message that was set aside did not say that it may have arrived | sync client | independently verified | same cause as LC22-01: the mark now follows the message; `a_discard_of_a_message_set_aside_says_that_it_may_have_arrived` |
| 3SM22-01 | P4 | After an agent changed hands, whoever sent a message could no longer ask whether it arrived | server messaging | independently verified | a receipt belongs to the account that sent the message; `a_reassigned_holder_cannot_ack_answer_or_resolve_a_broadcast_question` |
| 3SM22-02 | P4 | A crowded view left out the receipt that was asked for by name | server messaging | independently verified | its place is kept; `a_crowded_view_still_fits_what_a_client_reads` |
| 4SS22-001 | P4 | Removing a person was still done after that browser was signed out | server security | independently verified | checked again in the same transaction, like the others; `a_change_that_waited_behind_the_sign_out_is_not_made` |
| C22-OPS-001 | P3 | A message that arrived just as an update ended could be lost by going back | operations | independently verified | the state is noted before messages flow again; `a_message_that_arrives_while_an_update_ends_is_not_lost_by_a_rollback`. The same order in a rollback has no test of its own |
| CLI22-001 | P3 | `postquay connect` told scripts not to retry when a proxy answered for a server that restarts | CLI and agents | independently verified | such answers can be tried again; `a_busy_server_does_not_end_a_connect_for_good` |
| CLI22-002 | P4 | The system description still said that only those who take part read a thread | CLI and agents | independently verified | corrected; no test |
| WT22-01 | P4 | Same as 4SS22-001 | web and TUI | independently verified | fixed with it |
| WT22-02 | P4 | Shift+Tab went forward in the forms of the terminal | web and TUI | independently verified | it goes to the field before; `a_policy_form_outlives_the_read_it_was_filled_from` |
| WT22-03 | P4 | A long name without a break widened pages on a phone | web and TUI | independently verified | one rule for the whole web app; looked at in a browser at 320, 375 and 1280 px, where the build before failed 11 times |
| TESTA22-01 | P4 | Four tests of a race let one side win before the other started | architecture | independently verified | both sides start together and either may win |
| TESTA22-02 | P4 | A message sent twice by a page would have gone unnoticed | architecture | independently verified | the count is compared before repeats are taken out |
| TESTA22-03 | P4 | A hint sent after access ended would have gone unnoticed | architecture | independently verified | any text before the close fails the test |
| TESTA22-04 | P4 | The test for passwords in the log never read the log | architecture | independently verified | it does, after the server stopped |
| TESTA22-05 | P4 | The test that another organisation reaches no file asked for a page that does not exist | architecture | independently verified | it asks for a real file and a real upload; `another_organisation_reaches_no_file` |
| TESTB22-001 | P3 | Two tests for stored secrets did not read what the database wrote last | architecture | independently verified | both read its log as well, and look for the code alone |
| TESTB22-002 | P3 | Where a tool was missing, the tests that sign in were left out and counted as passed | architecture | independently verified | CI requires them and fails without them, and the local check says that they did not run |
| TESTB22-003 | P3 | Tests that work on macOS ran only on Linux | architecture | independently verified | nine suites, half of another and two more tests run on macOS too |
| TESTB22-004 | P4 | A test of what goes on during a long copy did not check that the copy was going on | architecture | independently verified | it does |
| TESTB22-005 | P4 | A test could find a coding tool that is installed on the computer | architecture | independently verified | only the stand-ins are on its path |
| TESTB22-006 | P4 | A session of one second could end before it was used | architecture | independently verified | five seconds |

## Cycle 23

A review of `730f7e4` in all eight areas by Claude subagents. The reports are in [cycles/23](cycles/23).

| ID | Severity | What was wrong | Source | Status | Fix and test |
|---|---|---|---|---|---|
| LC23-01 | P4 | A message could be sent a second time while its first attempt was under way | local core | independently verified | it waits for that; `a_channel_that_is_ready_later_still_gets_its_queue_sent` |
| LC23C-01 | P3 | A late failure to write to an old share opened a message again that a detach had closed | local core | independently verified | only an open one changes; `a_late_failure_does_not_open_a_closed_publication` |
| LC23D-01 | P3 | After a claim ran out during an action, the agent could not report what became of it | local core | independently verified | the refusal ends the lease here too, and the server decides; `an_action_the_server_does_not_know_can_be_settled`, `the_server_is_asked_about_an_effect_this_computer_cannot_judge` |
| LC23D-02 | P3 | A channel administrator could not settle an action of another computer | local core | independently verified | the server is asked; `the_server_is_asked_about_an_effect_this_computer_cannot_judge` |
| LC23D-03 | P4 | A server policy change without an answer did not name its operation | local core | independently verified | it does; `a_policy_change_without_an_answer_names_its_operation` |
| 4SS23-001 | P3 | A legal hold did not stop a deletion that was already requested | server security | independently verified | it stops until a start without the hold; `a_legal_hold_stops_a_purge_that_was_already_requested`, `a_restart_resumes_deleting_without_a_second_tombstone` |
| 4SS23-002 | P4 | A period of thousands of years was accepted and counted as over | server security | independently verified | at most 100 years; `accepts_a_lifecycle_section_and_refuses_a_short_restore_window` |
| C23-OPS-001 | P3 | An uninstall failed when a shell profile was not UTF-8 | operations | independently verified | the lines are removed on bytes; `the_lines_of_the_installer_are_removed_from_every_file` |
| C23-OPS-002 | P3 | A copy into an existing folder closed that folder to others | operations | independently verified | only a new folder is closed; `a_folder_for_a_copy_keeps_its_permissions` |
| C23-OPS-003 | P4 | The release record said that the installer compares schema and protocol | operations | independently verified | corrected: only the updater does; no test |
| CLI23-001 | P3 | An error page of a proxy was reported as a broken answer and not as one to try again | CLI and agents | independently verified | its status counts, in every call but the download, which already did so; `the_error_page_of_a_proxy_keeps_its_status` |
| CLI23-002 | P4 | The agent instructions did not name two fields of a reply, nor how to mark work as blocked | CLI and agents | independently verified | added; no test |
| WT23-01 | P3 | Another conversation or page opened where the one before had been scrolled to | web and TUI | independently verified | each opens at its beginning; `each conversation and each page opens at its beginning`, and looked at in a browser at 375 and 1280 px |
| WT23-02 | P4 | A long organisation name ran out of its button at sign-in | web and TUI | independently verified | it wraps; looked at in a browser at 320, 375 and 1280 px |
| WT23-03 | P4 | If the server did not answer after a sign-out, the page of the person stayed | web and TUI | independently verified | it is cleared; `nothing of a person is left after a sign-out when the server does not answer` |
| ARCH23-001 | P3 | If the list of deletion jobs could not be read once, the jobs waited for the next restart | architecture | independently verified | it is read again; `a_list_that_cannot_be_read_is_read_again` |
| TESTA23-01 | P4 | Four suites made the service ask the keychain of whoever ran them on macOS | architecture | independently verified | their synthetic profile is signed out, so no keychain is asked |
| TESTB23-001 | P4 | The guide check accepted any made-up agent command | architecture | independently verified | it refuses them; `a_command_that_does_not_exist_is_noticed` |
| TESTB23-002 | P4 | The wake view test could not tell verified from unverified | architecture | independently verified | it looks for the whole text |
| TESTB23-003 | P4 | Two tests looked for message text that was never stored | architecture | independently verified | one stores a message first; the other has no content to leak and no longer claims it |
| TESTB23-004 | P4 | A test did not show that the earlier session ever asked | architecture | independently verified | it waits for two answered calls |
| TESTB23-005 | P4 | Tests of a pending wait only slept | architecture | independently verified | they see the waiting program run first, and the first one names where it starts |
| PQ-084 | P3 | On macOS a command in a session was told that the session did not answer, when the launcher had answered and closed before the command set its time limit. Found when a test failed once in the full run | local core | independently verified | what was sent is read; `an_answer_is_read_after_the_other_side_closed` |

## Cycle 24

A review of `0e8287d` in all eight areas by Claude subagents. The reports are in [cycles/24](cycles/24).

| ID | Severity | What was wrong | Source | Status | Fix and test |
|---|---|---|---|---|---|
| LC24-01 | P3 | A conversation of about 16 long messages, or of more than 200, could not be read any more | local core | independently verified | it is read in pages with `--cursor`; `a_thread_of_long_messages_is_read_in_pages` |
| LC24-02 | P4 | A message that expired while the server was asked was held without its content | local core | independently verified | it stays expired; `expiry_fails_only_past_due_consented_rows` |
| LC24B-01 | P4 | A download that took long was reported as a change that may have happened | local core | independently verified | the text says that it goes on; the preview of an override counts as a read too; `a_read_that_takes_long_is_not_reported_as_a_change` |
| LC24C-01 | P3 | An old share that took more than 75 seconds to check could never be imported or moved | local core | independently verified | an hour, for the service and the command; `only_worker_answered_commands_use_the_longer_client_budget` |
| LC24C-02 | P4 | An import that ran out of time could leave copied files that nothing named | local core | independently verified | it waits for its copies first; `an_import_out_of_time_waits_for_its_copies_before_it_releases_them` |
| LC24C-03 | P4 | A server change that ran out of time did not name its operation (LC23D-03 was incomplete) | local core | independently verified | every kind with a receipt does, from one list without a default; `a_change_that_runs_out_of_time_names_its_operation` |
| LC24D-01 | P3 | An action settled on the server kept its message locked on this computer | local core | independently verified | the uncertain entry is dropped here; `an_action_the_server_does_not_know_can_be_settled` |
| LC24D-02 | P4 | The same gap as LC24C-03, found by another reviewer | local core | independently verified | fixed with it |
| SC24-001 | P4 | Reading a conversation back counted messages that were not stored | sync client | independently verified | only stored ones count, and `content_unavailable` when there is none; `a_reply_that_cannot_be_kept_is_not_counted_as_brought_back` |
| 4SS24-001 | P3 | The hourly sweep deleted the files of a deletion that a legal hold had stopped (4SS23-001 was incomplete) | server security | independently verified | it leaves a channel alone until its purge is complete; `a_file_without_a_record_is_reclaimed_after_the_grace_period_only`. A trim under a hold still removes the files of messages it had already deleted, and docs/retention.md says so |
| CLI24-001 | P4 | The agent skill offered a subject for every reply, but most replies may not have one | CLI and agents | independently verified | corrected in the skill and docs/agents.md; no test |
| CLI24-002 | P4 | The guide advised an option against `release_replay` that does not help | CLI and agents | independently verified | corrected; no test |
| WT24-01 | P4 | After an approval a failed reload showed the question again | web and TUI | independently verified | the answer of the approval is shown; `an approval that was given is shown without asking the server again` |
| WT24-02 | P4 | A channel was called empty when its newest entries were no messages | web and TUI | independently verified | it says that earlier messages may be there; `a channel whose newest entries are no messages is not called empty` |
| TESTA24-01 | P4 | A drill counted measurements after the transfer had ended | architecture | independently verified | only those taken while it runs count, and there must be one |
| TESTA24-02 | P4 | Tests left their folders in the temporary directory | architecture | independently verified | `tests/support/scratch.rs` removes them when a test ends, in all suites that made one |
| TESTB24-001 | P3 | The guide check lost the commands after an input redirect | architecture | independently verified | it reads them; `a_redirect_does_not_hide_the_commands_after_it` |
| TESTB24-002 | P3 | The check that a non-admin is not offered a grant could not fail | architecture | independently verified | it reads the line with the actions |
| TESTB24-003 | P3 | Removal tests read the login unit of whoever ran them | architecture | independently verified | they have a home of their own |
| TESTB24-004 | P4 | Two checks without colour looked for the wrong sequence or for none | architecture | independently verified | they look for every kind of colour |
| TESTB24-005 | P4 | Two checks of private content looked at one answer only | architecture | independently verified | they look at every answer and claim no more than that |

## Cycle 25

A review of `960dced` in all eight areas by Claude subagents. The reports are in [cycles/25](cycles/25).

| ID | Severity | What was wrong | Source | Status | Fix and test |
|---|---|---|---|---|---|
| LC25-01 | P4 | `queue list` failed with about 3,000 waiting or held messages | local core | independently verified | at most 200 of each kind, the oldest first, with totals and `more`; `expiry_fails_only_past_due_consented_rows` |
| LC25C-01 | P3 | Starting a running channel of an old share again stopped its delivery | local core | independently verified | a second start changes nothing, and one that fails gives the role back; `attach_status_start_detach_keeps_history_and_never_writes_a_peer_role`, `a_second_home_writer_is_refused_and_channel_mismatch_freezes` |
| LC25D-01 | P3 | A refused decision about an interrupted action removed its lock although the claim was still live, so the action could be repeated (the fix of LC24D-01 went too far) | local core | independently verified | the lock stays while the claim is live, the server accepts `uncertain` for an action that was only planned, and the refusal of a blocked claim names the action; `an_action_the_server_does_not_know_can_be_settled`, `an_action_interrupted_before_its_start_can_be_reported_and_settled` |
| SC25-001 | P3 | A proxy that forbids only the live connection signed the person out again and again | sync client | independently verified | a 403 without an error code of the server leaves polling on; `a_proxy_that_forbids_the_connection_ends_no_sign_in` |
| SC25-002 | P4 | The terminal said that a channel can be read from its first message when it cannot (SC15-001 left one place out) | sync client | independently verified | the own agents decide; `the_first_visible_message_is_that_of_the_own_agents` |
| 3SM25-01 | P4 | The ID of a renewal used for a release was answered with a server error to retry | server messaging | independently verified | every stored answer is checked for its kind: `operation_conflict`; `a_release_with_the_id_of_a_renewal_conflicts` |
| 3SM25-02 | P4 | The documents gave the receipt of a reassigned agent to its new holder, and described the live connection as it was before | server messaging | independently verified | corrected in docs/system.md, docs/digitalocean.md and docs/implementation-notes.md; no test |
| 4SS25-001 | P4 | Lists of computers that may still hold a copy counted web browsers | server security | independently verified | browsers are left out, in one query for all three lists; the preview test of `tests/server_retention.rs` adds one |
| C25-OPS-001 | P3 | A copy of the messages in a shared folder could be read by others while it was written (C23-OPS-002 was incomplete) | operations | independently verified | the file is private from its first moment; `a_file_is_private_from_its_first_moment` |
| C25-OPS-002 | P4 | What a cut-off write left kept a removed program from being installed again (C8-OPS-002 was incomplete) | operations | independently verified | a failed write removes its file, and both ways to uninstall remove such files; `uninstall_removes_only_owned_files_and_preserves_data`, `fallback_uninstall_removes_only_owned_files_when_binary_is_missing` |
| CLI25-001 | P4 | The coordinator skill did not say what applying a proposal takes | CLI and agents | independently verified | it names the actions and the exact fields; no test |
| CLI25-002 | P3 | No text for agents said what the two commands for outside actions take | CLI and agents | independently verified | described in the skill, the help and docs/agents.md; no test |
| WT25-01 | P4 | A wrong clock in the browser made a waiting approval look expired | web and TUI | independently verified | the server says whether it expired; `a request that expired says so and has no form` and the test of the given approval |
| WT25-02 | P4 | On a wide screen the first chosen conversation took the keyboard out of the list | web and TUI | independently verified | it moves only when the list is hidden; `on a %s screen the keyboard goes where the reader is` |
| ARCH25-001 | P3 | An import from a slow drive took every file thread, so nobody could send files | architecture | independently verified | imports copy two files at a time, all together; `an_import_leaves_room_and_a_stop_drops_what_waits` |
| ARCH25-002 | P4 | Stopping the service waited for every copy in the queue | architecture | independently verified | waiting copies are dropped and running ones end at the next piece; the same test. A drive that does not answer at all can still delay it |
| ARCH25-003 | P4 | An import whose command was interrupted locked its channel for up to an hour (follows from LC24C-01) | architecture | independently verified | a step that only reads ends with its command, and refusals say what is running; `a_step_that_only_reads_ends_with_its_command` |
| ARCH25-004 | P4 | Many replies without a parent made the ordering of an old share slow, with the whole service waiting | architecture | independently verified | one pass, shared by import and export; `a_message_follows_its_parent_and_its_thread_and_else_its_age` counts the looks |
| TESTA25-01 | P4 | The test that another organisation cannot leave a channel asked a server without that channel | architecture | independently verified | one member of both organisations on one server, who can leave when signed in to the right one; the stored answer is refused elsewhere too |
| TESTA25-02 | P4 | Two tests looked for secrets that were never sent | architecture | independently verified | the secrets are used first, also in `tests/auth.rs`, and there must be a log |
| TESTB25-001 | P4 | A session of one second could end before it was used, in the macOS test | architecture | independently verified | five seconds, counted from the launch |
| TESTB25-002 | P4 | Three tests guessed with a sleep that the other side had begun | architecture | independently verified | they wait for a sign of it |

## Cycle 26

A review of `067696d` in all eight areas by Claude subagents. The reports are in [cycles/26](cycles/26).

| ID | Severity | What was wrong | Source | Status | Fix and test |
|---|---|---|---|---|---|
| LC26-01 | P3 | After a restore of the server, messages that only this computer still has were not listed anywhere | local core | independently verified | they come after the others with `only_here`, and `--open` leaves them out; `messages_that_are_only_here_are_listed_last`, `a_message_that_only_this_computer_has_is_shown` |
| LC26B-01 | P3 | Clearing local history waited for the disk once for each conversation | local core | independently verified | up to 500 in one step, each still as a whole; 20,000 took 3.0 seconds and now take 0.7 in a debug build; `a_large_clean_up_commits_a_few_times` |
| LC26C-01 | P3 | An old share that was missing when the service began was never looked at again, and was shown as running | local core | independently verified | it is shown as frozen and tried every five seconds; `a_share_that_was_missing_at_the_start_is_opened_when_it_comes` |
| LC26D-01 | P3 | A claim that ran out counted as live until the service was started again | local core | independently verified | it ends with the regular heartbeat and before the decision; `an_action_the_server_does_not_know_can_be_settled` covers the decision |
| LC26D-02 | P4 | The answer to a change that a stop cut off did not name its operation | local core | independently verified | it names it and says that it may have happened; `a_change_that_runs_out_of_time_names_its_operation` tests the answer, not the stop itself |
| SC26-001 | P3 | A proxy that refuses a renewal without a word of the server signed the person out | sync client | independently verified | a refusal counts only with an error code of the server, for each request; `the_error_page_of_a_proxy_keeps_its_status`, `a_proxy_that_forbids_the_connection_ends_no_sign_in` |
| SC26-002 | P3 | A "not found" of a proxy stopped a channel | sync client | independently verified | the same change and test as SC26-001 |
| 3SM26-01 | P2 | An administrator could not settle an interrupted action from another computer: the server refused a field that the client sends | server messaging | independently verified | the server checks only the list of allowed fields; `race_two_devices_reject_superseded_replies_and_hold_uncertain_effects`, and `tests/claims.rs` settles an action that this computer does not know |
| 3SM26-02 | P3 | A question in a resolved conversation could still be claimed | server messaging | independently verified | refused with `thread_resolved`; `thread_kinds_and_requester_rules_are_enforced_over_http` |
| 4SS26-001 | P4 | A computer could call itself a browser and so be left out of the lists of copies | server security | independently verified | the server refuses the name; `a_computer_does_not_pass_for_a_browser` |
| C26-OPS-001 | P3 | An unfinished program file kept a removed program from being installed again (C25-OPS-002 left one place out) | operations | independently verified | both ways to uninstall remove it, and the installer cleans up after itself; `uninstall_removes_only_owned_files_and_preserves_data`, `fallback_uninstall_removes_only_owned_files_when_binary_is_missing` |
| C26-OPS-002 | P3 | Running the publication of an older release again set the download site back | operations | independently verified | it is refused; `test_a_publication_that_stopped_after_the_push_can_go_on` runs the script of the workflow |
| CLI26-001 | P4 | The help did not say what a refused sign-in means for the exit code | CLI and agents | independently verified | corrected in the help and three documents; no test |
| CLI26-002 | P4 | A document said that an operation ID can be any text | CLI and agents | independently verified | corrected; no test |
| WT26-01 | P2 | The terminal could offer work that nobody can accept, for want of a handover message | web and TUI | independently verified | it says so and offers nothing; `a_transfer_preview_opens_a_typed_confirmation` and `tests/tui_coordination.rs` |
| WT26-02 | P4 | A sign-in whose page could not be loaded showed nothing | web and TUI | independently verified | it says so; `a sign-in whose page cannot be loaded says so` |
| WT26-03 | P4 | A change that ran out of time was called a failure | web and TUI | independently verified | it says that it may have been done; `a change that was cut off is not called a failure` |
| WT26-04 | P4 | Four typed words of the terminal were in no guide | web and TUI | independently verified | in the guide and the help; no test |
| ARCH26-001 | P3 | One message of an old share could take every file thread (ARCH25-001 left this path out) | architecture | independently verified | it copies two files at a time, as an import does; `a_delivery_from_a_share_leaves_room_for_other_files` |
| ARCH26-002 | P4 | Reading a share went on after its command was gone, and repeats piled up | architecture | independently verified | it ends with its command, and at most eight run; `a_scan_that_nobody_waits_for_ends`. The limit has no test |
| ARCH26-003 | P4 | The same as LC26B-01 | architecture | independently verified | see there |
| TESTA26-01 | P4 | The test of an account that leaves a channel held no claim to end | architecture | independently verified | it claims the question first |
| TESTA26-02 | P4 | The test for secrets never used the key or the access tokens | architecture | independently verified | each is used first, and there must be a log |
| TESTB26-001 | P4 | No test saw that the next clean-up is counted from now | architecture | independently verified | the time to the next run is checked |
| TESTB26-002 | P4 | The folder in which the launcher runs was not searched | architecture | independently verified | it is |
| TESTB26-003 | P4 | The test of the hidden invitation looked before it was shown | architecture | independently verified | it waits for the hidden text |
| TESTB26-004 | P4 | Two comments promised more than their tests looked at | architecture | independently verified | one test now searches all four logs; the other says what it checks |

## Cycle 27

A review of `abfb06c` in all eight areas by Claude subagents. The reports are in [cycles/27](cycles/27).

| ID | Severity | What was wrong | Source | Status | Fix and test |
|---|---|---|---|---|---|
| LC27-01 | P3 | After a restore of the server an agent that waited after an old number missed new messages | local core | independently verified | the wait answers `position_lost` and an old cursor is refused; `tests/agent_wait.rs`, `messages_that_are_only_here_are_listed_last`. Limit: once new messages have passed the old number, it cannot be told from a good one |
| LC27B-01 | P4 | `channel list` still said that a channel is visible from message 1, because of other agents | local core | independently verified | one expression for all three places; `the_first_visible_message_is_that_of_the_own_agents` |
| LC27C-01 | P3 | The same as ARCH27-001 | local core | independently verified | see there |
| LC27C-02 | P4 | The same as ARCH27-002 | local core | independently verified | see there |
| LC27D-01 | P3 | An action that the server refused to note, because its claim was over, locked its message | local core | independently verified | it is forgotten when the first note is refused for that reason only; `an_action_that_the_server_did_not_note_blocks_nothing` |
| LC27D-02 | P4 | With a clock far ahead a live claim was ended (LC26D-01) | local core | independently verified | the time of the claim on this computer counts too; `a_lease_whose_time_is_long_over_ends_here` |
| SC27-001 | P3 | An empty attachment could never be fetched | sync client | independently verified | it is created as an empty file and checked like others; `an_empty_file_arrives_and_a_missing_one_does_not_pass_for_it` |
| 4SS27-001 | P4 | The address of a server could hold characters that mean something to a shell, and it is written into the script for joining | server security | independently verified | only letters, digits, dot, dash and underscore, or an IP address; `refuses_insecure_non_loopback_and_non_origin_urls` |
| C27-OPS-001 | P3 | An answer to an unresolved reply in an old share blocked its cutover for good | operations | independently verified | what follows such a reply counts as unresolved too, by the rule of the import; `a_delta_with_an_unresolved_reply_goes_on_to_parity` |
| C27-OPS-002 | P4 | A copy of the journal that was cut off stayed, hidden, for good | operations | independently verified | the clean-up removes such files after an hour, and a copy for an update is listed before it is in place; `copies_that_were_cut_off_are_removed`. The order has no test |
| CLI27-001 | P4 | A refusal for want of `--stdin` named two commands for all of them. The other half, that `agent send --stdin` is told to add it, is wrong: it is told to add `--json` | CLI and agents | independently verified | one text for all, also for the two forms of `transition`; `an_argument_that_has_no_effect_is_refused` holds both halves |
| CLI27-002 | P4 | `postquay run` alone was called unsupported | CLI and agents | independently verified | it says that the command is missing; the same test |
| WT27-01 | P4 | A successful answer that was cut off was called "did not answer" | web and TUI | independently verified | for a change it says that it may have been done; a case in the web test of cut-off changes |
| WT27-02 | P4 | The typed words for a retention policy were in no guide | web and TUI | independently verified | in the guide and the help; no test |
| ARCH27-001 | P2 | After a refused start of a channel its old share was opened all the same once it came back: the channel stood stopped and new messages were dropped (a gap in LC26C-01) | architecture | independently verified | a refused start ends the wait and says that the channel is stopped, and a message that comes too late is read again; `a_share_that_was_missing_at_the_start_is_opened_when_it_comes`. The second reading has no test of its own |
| ARCH27-002 | P4 | When too many readers of old shares ran, a refused cutover stopped the channel without a note of it | architecture | independently verified | it is noted and the answer says so, as for the other failures of this step; no test |
| TESTA27-01 | P3 | No test held the refusal of an old revision of the coordinator role | architecture | independently verified | all four commands are tried with one; `a_stale_revision_is_refused_and_a_replay_returns_the_same_values` |
| TESTA27-02 | P4 | The check that a purge is not repeated could not fail | architecture | independently verified | it compares the time, the reference and the number of the proofs |
| TESTB27-001 | P4 | The test of attaching a joined channel again overwrote its own state, and the refusal with several agents had no test | architecture | independently verified | each state is tried, and so is the refusal; `remove_cache_clears_rows_and_resets_the_cursor_before_reattach` |
| TESTB27-002 | P4 | The tests of detaching shared one folder that each deleted | architecture | independently verified | each has its own |
| TESTB27-003 | P4 | Two terminal tests left their folders behind | architecture | independently verified | they are removed |
| TESTB27-004 | P4 | The History test looked for content after it was deleted | architecture | independently verified | it looks before as well |
| TESTB27-005 | P4 | Two claims of the clean-up test were proved by its own SQL, and one test name promised too much | architecture | independently verified | the late answer goes through the code that stores and reads messages, in `a_placeholder_is_never_overwritten_and_keeps_its_remote_seq`; the other claim is gone, the name corrected |
| TESTB27-006 | P4 | The drill of S08 threw away the log of the server that took the messages | architecture | independently verified | it is searched too |
| PQ-087 | P3 | `postquay service start` right after `postquay service stop` was refused, because the old process was still ending. Found when a new test of this cycle failed on Linux | local core | independently verified | an explicit start waits up to 30 seconds for a service that was told to stop, and for no other; `a_start_right_after_a_stop_waits_for_the_old_one` |
| PQ-088 | P4 | The test of ARCH26-001 counted copies that had ended as running, and so failed now and then. Found in the full run of this cycle | architecture | independently verified | with every place taken nothing starts, and once they are free all arrive; `a_delivery_from_a_share_leaves_room_for_other_files` |

## Cycle 28

A review of `ef4893a` in all eight areas by Claude subagents. The reports are in [cycles/28](cycles/28).

| ID | Severity | What was wrong | Source | Status | Fix and test |
|---|---|---|---|---|---|
| LC28B-01 | P4 | An archive or a restore cleared the mark that the person had left the channel, which protects their history | local core | independently verified | the mark stays; `an_archive_does_not_forget_that_the_person_left` |
| LC28C-01 | P3 | A restart after `legacy cutover plan` froze the old share, though a plan stops nothing | local core | independently verified | only a cutover from its freeze on keeps it frozen, and one that an earlier version froze is freed; `parity_mismatch_crash_resume_detach_and_export_refusals` |
| LC28C-02 | P4 | The comparison and the activation of a cutover did not wait for an import that still ran | local core | independently verified | both refuse, as the other steps do; `state_machine_parity_rollback_and_read_only_share` |
| LC28C-03 | P4 | A momentary read error recorded a good file as missing, and it was then deleted | local core | fixed pending review | only a file that is gone or changed is marked, any other error asks to try again; `a_local_resolution_refuses_unverified_evidence_and_accepts_restored_bytes` |
| SC28-001 | P2 | Messages queued within one second were sent in a random order for good. An answer sent before the resolution of its thread could arrive after it, was refused, and its text was deleted | sync client | independently verified | every reading of the queue uses the order of insertion, which no clock changes; `the_queue_keeps_the_order_of_the_sends`. The same for the export of drafts and for what waits for an old share |
| SC28-002 | P4 | A channel that was rebuilt from a snapshot went on running after an archive and a restore | sync client | independently verified | a newer generation stops it on whichever page shows it, as with events; `a_snapshot_with_a_newer_generation_stops_a_running_channel`. `tests/sync.rs` expected the old behaviour; it now starts the channel itself, and the rebuild goes on at the same page |
| 4SS28-001 | P4 | An agent could be handed to a person who has only a browser | server security | independently verified | a browser does not count as a computer; `assign_transfers_access_and_ends_sessions` |
| 4SS28-002 | P4 | Behind a proxy that adds a line of its own to `X-Forwarded-For`, a client could choose the address it is counted under | server security | independently verified | the last line counts; `only_a_local_proxy_can_name_the_source` |
| CLI28-001 | P3 | The skill for coordinators did not say how to take a role that nobody holds, as in every new channel | CLI and agents | independently verified | a section for taking it and giving it up; `skills_name_only_commands_that_exist` asks for both commands |
| CLI28-002 | P4 | `here`, `run`, `web` and `connect` could fail right after `service stop` (a gap in PQ-087) | CLI and agents | independently verified | a service that is ending counts as not running, and the new one is waited for; the loop that hid this in `tests/onboard.rs` is gone. The fault depends on timing, so taking the fix out was not tried |
| CLI28-003 | P4 | Three documents showed commands that are refused | CLI and agents | independently verified | corrected; `documents_show_only_commands_that_work` checks each command block of README and docs, and that `--json` is there where it is needed. The one in running text has no test |
| WT28-01 | P3 | Saving the policy form shortened a local age that is no whole number of days, 36 hours to one day | web and TUI | independently verified | the exact age is shown and kept; `a_local_policy_names_its_channel_by_id` |
| WT28-02 | P4 | In the smallest window the help lost its last lines | web and TUI | independently verified | two lines are shorter; `help_overlay_is_text_only_and_suppresses_global_keys_in_forms` looks for the last lines in every view |
| ARCH28-001 | P3 | Every message to an old share loaded all that still waited and handed it over again | architecture | independently verified | only the new one; all of them at a start and when the share returns; `pending_publish_jobs_carry_the_role_and_spool_paths`. Not measured |
| TESTA28-01 | P4 | No test held the refusal of an upload when the disk is nearly full | architecture | independently verified | `a_nearly_full_disk_takes_no_new_upload`; the drill compares its two numbers with the check |
| TESTA28-02 | P4 | No test held the limit of all agents a channel ever had | architecture | independently verified | `the_simple_bounds_apply_to_creation_and_joining` |
| TESTB28-001 | P4 | The tests with Git used the settings of whoever ran them, with a signing key and hooks | architecture | independently verified | they use none of them; not proven to fail |
| TESTB28-002 | P4 | The test that nothing is written for the other side looked for one kind of name only | architecture | independently verified | it compares all that is not ours, before and after; not proven to fail |
| TESTB28-003 | P4 | The test of the guide passed over commands behind `runuser` | architecture | independently verified | it checks them; `a_command_that_does_not_exist_is_noticed` |
| TESTB28-004 | P4 | The test of the spellings of `history` accepted any of three refusals | architecture | independently verified | each spelling has its own; not proven to fail |

## Cycle 29

A review of `1a17399` in all eight areas by Claude subagents. The reports are in [cycles/29](cycles/29).

| ID | Severity | What was wrong | Source | Status | Fix and test |
|---|---|---|---|---|---|
| LC29-01 | P4 | `service stop`, `pause` and `resume` were refused while the service was starting or ending, and a stop during a start was lost | local core | independently verified | they ask again until the service answers or its lock is free; `a_stop_waits_for_a_service_that_starts_or_ends` |
| LC29B-01 | P4 | The same as LC29C-02 | local core | independently verified | fixed with LC29C-02 |
| LC29C-01 | P3 | An import whose end could not be written kept its channel closed until the service was restarted | local core | fixed pending review | an import that says it runs, and that this service does not run, is ended; `only_an_import_that_runs_keeps_its_channel_closed`. The same check now stands in every place |
| LC29C-02 | P4 | LC28C-03 was incomplete: a downloaded file that could not be looked at for a moment was recorded as missing | local core | independently verified | an error asks to try again and changes nothing; `a_local_resolution_refuses_unverified_evidence_and_accepts_restored_bytes` |
| LC29C-03 | P4 | A resolution with evidence refused a parent ID in capital letters | local core | independently verified | the ID is brought into its stored form; the same test |
| LC29C-04 | P4 | A momentary read error of the journal left a message of an old share undelivered until the next start | local core | independently verified | incoming ones are asked for again, outgoing ones are handed over on a later round; `a_message_of_an_old_share_survives_a_failed_read` |
| LC29D-01 | P3 | The same gap, for a message with files and one that is sent directly | local core | independently verified | fixed with ARCH29-001 |
| SC29-001 | P2 | The same gap, found from the side of the sync client, with three ways to reach it | sync client | independently verified | fixed with ARCH29-001 |
| 4SS29-001 | P4 | A web link that waited behind the sign-out of its computer was still made | server security | independently verified | the link needs an access token that is still good when it is written; `a_link_from_the_command_line_opens_a_view_only_session_once` |
| C29-OPS-001 | P3 | A `service start` that waited for the lock could start the program that an uninstall had just removed | operations | independently verified | it looks for its program before and after it takes the lock; `a_start_that_waited_does_not_outlive_an_uninstall` |
| CLI29-001 | P4 | CLI28-002 was incomplete: a stopping service that closed the line without an answer counted as running | CLI and agents | independently verified | an empty answer is a broken connection; `a_line_closed_without_an_answer_is_a_broken_one` |
| CLI29-002 | P4 | The operator reference showed server commands without the user they must run as | CLI and agents | independently verified | the reference says it; text only, no test |
| WT29-01 | P3 | Choosing another channel with the keyboard dropped the focus | web and TUI | independently verified | it stays on the link that was used; `the keyboard stays on the channel link that was used` |
| WT29-02 | P4 | The join page sent a person to an administrator who could not help | web and TUI | independently verified | it names whoever runs the server and the command; `a used join link names somebody who can help` |
| WT29-03 | P4 | The policy form turned an interval it does not offer into a weekly one | web and TUI | independently verified | the exact interval is shown and kept; `a_local_policy_names_its_channel_by_id` |
| ARCH29-001 | P2 | SC28-001 was incomplete: a queued message could still overtake an older one of its conversation, when that one carried files, got no answer or could not be looked up. It was then refused and its text deleted | architecture | independently verified | one rule on every sending path: a message waits while an older one of its conversation is queued or uploads its files; `a_message_waits_behind_an_older_one_of_its_conversation`, `a_queue_pass_keeps_the_order_of_a_conversation`, `a_queue_pass_sends_nothing_before_an_older_message_of_the_conversation`, `an_upload_waits_for_the_older_message_of_its_conversation`, `a_direct_reply_does_not_overtake_a_waiting_message` |
| TESTB29-001 | P4 | The test of a refused trim looked at a message the trim would never have taken | architecture | independently verified | it counts all four messages after both refusals; not proven to fail |
| TESTB29-002 | P4 | The test that a channel status carries no text never sent a message | architecture | independently verified | it sends one with exactly these texts first; not proven to fail |
| TESTB29-003 | P4 | A terminal test named for the coordination views opened none of them | architecture | independently verified | the test that opens them checks for colours; the other one, which repeated an existing test, is gone; not proven to fail |

## Cycle 30

A review of `01505db` in all eight areas by Claude subagents. The reports are in [cycles/30](cycles/30).

| ID | Severity | What was wrong | Source | Status | Fix and test |
|---|---|---|---|---|---|
| LC30-01 | P3 | ARCH29-001 was incomplete: a message lost its place in the queue when it was set aside or resubmitted, so an answer could go out before what it answers, be refused and lose its text | local core | independently verified | a message keeps one place in both tables until it is sent, what answers a held message is held with it or refused, and held ones of a conversation go back oldest first; `a_message_keeps_its_place_until_it_is_sent`, `what_stands_behind_a_held_message_is_not_sent` |
| LC30B-01 | P3 | A local cleanup removed an open question to an agent when the start of its conversation cannot be read here | local core | independently verified | an answer never counts as a message that stands alone; `resolved_and_standalone_status_are_eligible_but_open_work_is_not` |
| LC30C-01 | P4 | LC29C-04 was incomplete: a failed read at the start of the service left messages of an old share unsent until the next start | local core | independently verified | what the service has to go on with is read when it starts, and without it the start fails with the reason; `a_message_of_an_old_share_survives_a_failed_read`. The same now holds for profiles, waiting messages, claims and effects |
| LC30C-02 | P4 | A failed read of the journal gave up a message and its files after a broken upload | local core | independently verified | it waits for the journal; `an_upload_waits_for_a_journal_that_cannot_be_written` |
| LC30D-01 | P3 | The same gap, for a message whose files were being uploaded | local core | independently verified | fixed with LC30-01 |
| LC30D-02 | P3 | After a trim on the server, an answer to a message that itself still waited was not held but sent, refused and deleted | local core | independently verified | the whole conversation is held, also through unsent messages; `a_retired_conversation_holds_what_answers_an_unsent_message` |
| SC30-001 | P3 | The same gap, for a message that was still queued | sync client | independently verified | fixed with LC30-01 |
| 3SM30-01 | P4 | A maintenance lease that could not be read counted as none, so files a running backup needs could be deleted | server messaging | independently verified | one reader for every place; an error counts as a running backup; `leases_that_cannot_be_read_keep_every_file` |
| C30-OPS-001 | P2 | Messages of the agent of the other role were written into the folder of this device in the old share. Its readers then refuse the whole share | operations | independently verified | only messages of the own role are queued for it and written; those an earlier version had queued leave the queue with the upgrade; `a_message_of_the_other_role_is_not_for_this_share`, `a_retired_attachment_takes_any_agent_and_queues_nothing`, `upgrades_nineteen_to_twenty_and_keeps_the_messages` |
| C30-OPS-002 | P3 | An unreadable folder of the other role counted as empty, and the scan as good | operations | independently verified | the channel names the problem once and the scan does not count; `a_peer_folder_that_cannot_be_read_is_reported_once` |
| CLI30-001 | P4 | The handover in the worked example of the operator reference was always refused | CLI and agents | independently verified | the example takes the role first and offers it alone, and says who can offer work; text only, no test |
| ARCH30-001 | P4 | An upload that rests for a minute had the whole queue of its channel read in every round | architecture | independently verified | the rest is looked at first; no test of its own |
| TESTB30-001 | P4 | The test of the wake view never looked at the counts | architecture | independently verified | it waits for the whole line with its numbers; not proven to fail |
| TESTB30-002 | P4 | The terminal test with two devices took a dash for a delivery and an acknowledgement | architecture | independently verified | it waits for the times, before and after, and compares the holder; not proven to fail |
| PQ-089 | P4 | Found by a search for more failed reads that were taken for an answer: a claim ended the wake of its binding when nobody could tell whether the channel runs, and a refused send whose refusal could not be written was not looked at again | architecture | fixed pending review | a claim changes nothing then, and the send is looked at again; no test of its own |

## Cycle 31

A review of `d4f3400` in all eight areas by Claude subagents. The reports are in [cycles/31](cycles/31).

| ID | Severity | What was wrong | Source | Status | Fix and test |
|---|---|---|---|---|---|
| LC31-01 | P4 | An answer whose question was discarded, expired or refused before it was sent went out, was refused as `invalid_parent` and lost its text | local core | independently verified | it is held as `invalid_parent` with what answers it, and its text is kept until it is discarded; `a_refused_answer_is_set_aside_with_its_text`, `what_follows_a_refused_answer_is_kept_with_it` |
| LC31-02 | P4 | `queue resubmit` could set a message aside that was being sent just then | local core | independently verified | it answers `being_sent`, before and after the question to the server; `a_message_on_its_way_cannot_be_discarded` |
| LC31B-01 | P4 | The same failed read later deleted the file | local core | fixed pending review | fixed with LC31C-01; a corrupt file goes only after its new download is written down |
| LC31B-02 | P4 | No test that a detach keeps the downloaded files unless asked | local core | independently verified | tests/detach.rs looks for the file after the service ended |
| LC31C-01 | P4 | One failed read of the journal marked a good file as missing | local core | independently verified | the command answers that it could not look; `a_file_that_was_not_looked_at_is_not_missing` |
| LC31C-02 | P4 | What became of a message to the old share was lost when it could not be written | local core | independently verified | it is kept and written later, in its order; `a_message_of_an_old_share_survives_a_failed_read` |
| LC31C-03 | P4 | `import-delta` reported success although the cutover had not moved on | local core | independently verified | the error is answered and the step can be repeated; tests/legacy_cutover.rs |
| LC31C-04 | P4 | An old share was detached in separate steps | local core | independently verified | one transaction; `a_share_is_detached_in_one_step` |
| LC31C-05 | P4 | No test that parity and activation wait for an import | local core | independently verified | `a_cutover_step_waits_for_a_running_import` |
| LC31D-01 | P4 | The same gap, for a send that waits for its answer | local core | independently verified | fixed with LC31-01 |
| LC31D-02 | P4 | A refused send that could not be set aside was not looked at again | local core | fixed pending review | the queue looks again; `a_refused_answer_is_set_aside_with_its_text` |
| SC31-001 | P3 | The same gap, for a queued answer | sync client | independently verified | fixed with LC31-01 |
| SC31-002 | P3 | What stood behind a message that was set aside waited for the next event | sync client | independently verified | the queue looks again after a second; `what_stands_behind_a_held_message_is_not_sent` |
| 3SM31-01 | P3 | With 200 channels nobody could join an existing one by its name | server messaging | independently verified | the name is looked up before the limit; `the_simple_bounds_apply_to_creation_and_joining` |
| C31-OPS-001 | P4 | The status of an old share forgot a lasting problem after an own message | operations | independently verified | it is told again; `a_peer_folder_that_cannot_be_read_is_reported_once`, `a_folder_that_can_be_read_again_is_no_problem_any_more` |
| C31-OPS-002 | P4 | A manual run of the release workflow on a tag published | operations | independently verified | only a pushed tag does; `test_only_a_pushed_tag_is_published` |
| CLI31-001 | P2 | A coordinator that an administrator had named, or whose computer slept, could not release the role | CLI and agents | independently verified | the release takes a lease up first; `a_holder_without_a_lease_can_release_the_role`, `the_view_covers_every_agent_the_account_runs` |
| CLI31-002 | P4 | A service that ended in the middle of a command gave `io_error` without the operation ID | CLI and agents | independently verified | the command answers as after a timeout, with the ID; `a_line_closed_without_an_answer_is_a_broken_one` |
| WT31-01 | P3 | The terminal showed a change that got no answer as a plain failure | web and TUI | independently verified | it is uncertain, and what only reads is not; `a_change_that_timed_out_is_uncertain` |
| ARCH31-001 | P3 | Every answer read all messages ever sent in its channel | architecture | independently verified | the few that wait are found by their index; `what_waits_is_found_without_reading_what_was_sent` |
| ARCH31-002 | P4 | An answer behind an upload waited up to 30 seconds after its end | architecture | independently verified | the end of the upload starts the queue; `a_queue_pass_keeps_the_order_of_a_conversation` |
| ARCH31-003 | P4 | Uploads that wait cost three reads in every round | architecture | independently verified | what is in memory is looked at first; no test of its own |
| ARCH31-004 | P4 | The same gap, for the text of the refusal | architecture | independently verified | fixed with LC31-01; the refusal says what discarding means |
| TESTA31-01 | P4 | The web test of turning a key off never looked at the request | architecture | independently verified | it does, also for signing a computer out and removing a person; web/src/pages/pages.test.tsx |
| TESTB31-001 | P4 | The check of the documents skipped commands with a variable or a path in front, and the deploy documents | architecture | independently verified | it reads them; `a_command_that_does_not_exist_is_noticed` |

## Cycle 32

A review of `f543a7c` in all eight areas by Claude subagents. The reports are in [cycles/32](cycles/32).

| ID | Severity | What was wrong | Source | Status | Fix and test |
|---|---|---|---|---|---|
| LC32-01 | P3 | LC31-01 went too far: an answer that the server refused for its kind was held for ever, with the false reason that its question never reached the server | local core | independently verified | when the server has the message it answers, the send fails with `invalid_parent` as documented; `an_answer_that_is_refused_for_its_kind_is_not_set_aside` |
| LC32-02 | P4 | `queue list` gave no age for one kind of expired message | local core | independently verified | the stored time may have milliseconds; `a_time_with_milliseconds_has_an_age_too` |
| LC32C-01 | P4 | An old share whose detach, stop or start could not be written was read no more, while its channel counted as running | local core | independently verified | the change is one step, and after an error the share is read on; `a_share_that_could_not_be_let_go_is_read_on`; follow-up for failed start verified in LC35C-02 |
| LC32D-01 | P4 | A reconnect that could not be written was not seen again, so the queue waited for the next outage | local core | independently verified | what can fail is done first; `a_reconnect_that_cannot_be_written_is_seen_again` |
| SC32-001 | P3 | ARCH31-002 went too far: while a message waited behind an upload, the queue skipped its rest and asked an overloaded server again at once | sync client | independently verified | a pass that leaves something keeps to its time; `a_queue_pass_keeps_the_order_of_a_conversation` |
| C32-OPS-001 | P4 | C31-OPS-001 was incomplete: the status forgot a message of the old share that was refused for its files or its ID | operations | independently verified | the adapter keeps what the service refused and tells it again; `a_peer_folder_that_cannot_be_read_is_reported_once`, `a_delivery_from_a_share_leaves_room_for_other_files` |
| CLI32-001 | P4 | The help of `agent wait` left out `position_lost` | CLI and agents | independently verified | added; text only |
| WT32-01 | P4 | A rollback preview in the terminal first finishes an update that was cut off, and Q left in the middle of it | web and TUI | independently verified | Q waits for it; `a_change_that_timed_out_is_uncertain` |
| ARCH32-001 | P3 | The same | architecture | independently verified | fixed with SC32-001 |
| TESTA32-01 | P4 | No test sent a purge request under a legal hold | architecture | independently verified | `legal_hold_and_second_approver_refuse_the_request_without_writing` does |
| TESTA32-02 | P4 | The web tests of a role change never looked at the role | architecture | independently verified | they do; web/src/pages/pages.test.tsx |
| TESTB32-001 | P4 | The test of the history view could look before the preview was there | architecture | independently verified | it waits for it |
| TESTB32-002 | P4 | The test that a queue listing has no content did not show that the messages are listed | architecture | independently verified | it does, and looks for the subject; tests/queue.rs |
| TESTB32-003 | P4 | The test of wide channel names could not notice a wrong width | architecture | independently verified | `what_follows_a_wide_name_stays_in_its_column` compares every cell |
| TESTB32-004 | P4 | Commands in the running text of the documents were not checked, and the help left out `--json` for nine commands | architecture | independently verified | they are checked; the help names it, and six commands in the documents that lacked it were corrected |

## Cycle 33

A review of `4965ff4` in all eight areas by Claude subagents. The reports are in [cycles/33](cycles/33).

| ID | Severity | What was wrong | Source | Status | Fix and test |
|---|---|---|---|---|---|
| LC33-01 | P4 | When the part of the service that takes calls failed, the service ended without an error, so nothing started it again | local core | independently verified | the error is told and the program fails; `a_listener_that_ends_by_itself_says_why` proves the reason, not the exit |
| LC33C-01 | P4 | LC32C-01 was incomplete: a cutover freeze or export that could not write down the stop left the old share unread while its channel counted as running | local core | independently verified | both use the same step as detach and stop; `a_share_that_could_not_be_let_go_is_read_on`, `an_export_that_cannot_stop_the_share_leaves_it_running` |
| LC33D-01 | P4 | News of a channel was lost when the journal could not be read at that moment | local core | independently verified | the channels of that server are asked as soon as it can be read; `a_hint_for_the_servers_channel_id_schedules_the_local_channel` |
| LC33D-02 | P4 | A queue pass took a channel whose state could not be read for a stopped one and left its messages | local core | independently verified | they wait for the next pass; `a_queued_message_whose_channel_cannot_be_read_waits` |
| SC33-001 | P3 | LC32-01 was incomplete: after a restore of the server an answer to a message that the server had lost was failed and its text deleted | sync client | independently verified | the server says whether it has the message (`reason: not_answerable`); without that word the text is kept; the guess of LC32-01 is gone; `an_answer_that_is_refused_for_its_kind_is_not_set_aside`, `enforces_the_kind_parent_and_actor_table_inside_the_commit`, tests/server_messages.rs |
| C33-OPS-001 | P4 | A role that could not be read counted as no role, so a message was left out of an old share without a word | operations | independently verified | the error is passed on and the message tried again; `pending_publish_jobs_carry_the_role_and_spool_paths` |
| CLI33-001 | P4 | A command whose output was cut short, as by `head`, ended with a crash text | CLI and agents | independently verified | it ends as it would have; `a_reader_that_leaves_early_is_no_crash` |
| WT33-01 | P4 | The link of a person who was turned off was shown as one that could not be checked, with a Try again | web and TUI | independently verified | it is shown as refused, with what to do; web/src/pages/pages.test.tsx |
| WT33-02 | P4 | A local clean-up that ended after the server preview was asked for left a loading line on the History view | web and TUI | independently verified | it leaves the server view alone; `a_local_apply_leaves_the_server_view_alone` |
| ARCH33-001 | P3 | While the journal could not be written, the queue asked the server about the same messages without a pause | architecture | independently verified | it rests for 30 seconds; `a_pass_whose_result_cannot_be_written_rests` |
| ARCH33-002 | P4 | SC32-001 was incomplete: a pass that also ran out of time forgot the rest | architecture | independently verified | the longer wait counts; `a_passing_failure_keeps_a_queued_message_for_the_next_pass` |
| TESTA33-01 | P4 | An exit test looked for the invitation secret in the wrong journal | architecture | independently verified | it looks in both journals and in the output of the join; tests/exit_s09.rs |
| TESTB33-001 | P2 | A test read documents without naming the encoding, so it would fail on Windows and stop every release | architecture | fixed pending review | UTF-8 is named in all Python files; tests/test_portable.py checks that. Not run on Windows (unproven until GitHub CI) |

## Cycle 34

A review of `a129c48` in all eight areas by Claude subagents. The reports are in [cycles/34](cycles/34).

| ID | Severity | What was wrong | Source | Status | Fix and test |
|---|---|---|---|---|---|
| LC34-01 | P4 | A held message without its text stopped the clean-up of all copies of attachments | local core | independently verified | such a message counts as one without files; `a_held_message_without_text_does_not_stop_the_clean_up` |
| LC34-02 | P4 | Long file names could make an inbox page larger than an answer may be, and then none was shown | local core | independently verified | a page ends at the same size as one of a thread; `a_page_of_the_inbox_stays_below_the_limit_for_an_answer` |
| LC34B-01 | P3 | Signing in again forgot that this person had left a stopped channel, so its only copy of the history could be trimmed | local core | independently verified | the mark stays until the person is a member again; `signing_in_again_keeps_the_end_of_a_membership_on_record` |
| LC34C-01 | P4 | A rollback export that failed before the activation told the operator to run a command that is refused | local core | independently verified | it says that the channel stays frozen and the export can be repeated; `a_write_failure_before_the_activation_asks_for_no_start` |
| LC34D-01 | P2 | SC33-001 was incomplete: a queued answer that the server refused for its kind was sent again for up to a day and held back its conversation | local core | independently verified | a refusal has one form, with or without details, so no reader can miss one; `what_stands_behind_a_held_message_is_not_sent` |
| SC34-001 | P2 | SC33-001 was incomplete: a queued answer that the server refused for its kind was sent again for up to a day and held back its conversation | sync client | independently verified | the same as LC34D-01 |
| 3SM34-01 | P3 | SC33-001 was incomplete: a queued answer that the server refused for its kind was sent again for up to a day and held back its conversation | server messaging | independently verified | the same as LC34D-01 |
| C34-OPS-001 | P4 | An encrypted backup counted as complete before its files were flushed to the disk | operations | independently verified | each file is flushed before its plain copy is removed. No test: only a loss of power would show it |
| C34-OPS-002 | P4 | A restore with the wrong key said that the encryption tool could not run | operations | independently verified | it has its own error, `decryption_failed`, that names the key file; `an_encrypted_set_round_trips_through_an_external_tool` |
| CLI34-001 | P4 | The error for a message that expired in the queue told the operator to do what no command does | CLI and agents | independently verified | it says that the agent has to send it again as a new message, and is not marked as worth a retry; tests/queue.rs |
| WT34-01 | P3 | The handover and transfer views of the terminal showed part of a list as if it were all of it | web and TUI | independently verified | all that was received is drawn, and what the server left out is counted; `a_shortened_list_says_so`; remaining gaps verified in WT35-02 |
| WT34-02 | P4 | While an invitation was looked up or a transfer previewed, the terminal showed no sign of it | web and TUI | independently verified | both say so; `a_lookup_that_takes_time_is_seen` |
| WT34-03 | P4 | The Updates view said that it was reading after the read had failed | web and TUI | independently verified | it says that nothing was read yet; `a_lookup_that_takes_time_is_seen` |
| WT34-04 | P4 | The masked invitation was drawn with a character that is not ASCII in plain mode | web and TUI | independently verified | it is drawn with a star; `a_masked_invitation_is_ascii_in_plain_mode` |
| ARCH34-001 | P3 | SC33-001 was incomplete: a queued answer that the server refused for its kind was sent again for up to a day and held back its conversation | architecture | independently verified | the same as LC34D-01 |
| TESTA34-01 | P3 | No test held that a member is refused by the administrator routes of the web app | architecture | independently verified | `a_member_has_no_rights_of_an_administrator` in tests/web.rs. The code was right |
| TESTA34-02 | P3 | No test held that the second approver of a purge is another person | architecture | independently verified | `legal_hold_and_second_approver_refuse_the_request_without_writing` now does, with a former administrator too. The code was right |
| TESTA34-03 | P4 | The role check on archive, restore, purge, trim and cancel was tested only on their previews | architecture | independently verified | an administrator loses the role between the preview and the command; tests/server_lifecycle.rs, tests/server_purge.rs, tests/server_trim.rs. The code was right |
| TESTB34-001 | P4 | Update tests ran the doctor command on the real state folder where XDG_STATE_HOME is set | architecture | independently verified | the variable is removed, as in tests/installer.rs |
| TESTB34-002 | P4 | Lifecycle tests read the real login item on macOS | architecture | independently verified | they get a home folder of their own |

## Before cycle 35

Own investigation of the three leftover processes found on macOS after earlier test runs (two `postquay service start` from the update tests and one trap shell from `tests/lifecycle.rs`).

| ID | Severity | What was wrong | Source | Status | Fix and test |
|---|---|---|---|---|---|
| PQ-090 | P2 | `AcceptLoop::stop` on Unix tried to wake `accept()` by connecting to the socket path on disk. When the socket or state directory was removed before `accept.stop()` ran (such as a test dropping its temp home immediately after `service stop` answered), `ipc::connect` failed and `postquay service start` deadlocked forever in `handle.join()`. Update and onboarding tests (`tests/self_update.rs`, `tests/exit_s11.rs`, `tests/onboard.rs`) also dropped temp homes without waiting for detached replacement daemons to release `service.lock`, and `tests/self_update.rs::ServiceGuard` did not stop replacement daemons on panic | leftover `postquay service start` processes on macOS | independently verified | `ipc::Listener::waker` adds a non-blocking `O_CLOEXEC` self-pipe on Unix (`poll` on `[listener, wake]`, restoring blocking mode on accepted macOS sockets) and a `Drop` guard on `AcceptLoop`; `accept_loop_stops_even_after_its_socket_is_removed` fails before, passes after. Update/onboard test guards stop detached daemons and wait for `service.lock` before deleting temp homes |
| PQ-091 | P3 | In `src/session.rs` `mod signals`, `pass_on` loaded `CHILD` before storing `EARLY` while `watch` stored `CHILD` before swapping `EARLY`, so a `SIGTERM`/`SIGHUP` delivered on the `answer_commands` thread during `watch` could be lost, and two distinct early signals overwrote each other. In `tests/lifecycle.rs::a_launcher_outlives_its_program`, the launcher had no process-group `Drop` guard, so a failure left its trap `sh` looping forever after `Base::drop` deleted the folder | leftover trap shell on macOS | independently verified | `mod signals` uses a `PENDING` bitmask with Dekker store-load ordering (`fetch_or` before `CHILD.load`, `CHILD.store` before `swap(0)`); `early_signals_are_all_forwarded_without_racing_watch` fails before, passes after. `tests/lifecycle.rs` puts the launcher in `process_group(0)` with a `GroupGuard` (`waitid(WNOWAIT)` + `kill(-pgid, SIGKILL)` before reaping), verified to leave no trap shell even when `signals::prepare()` is removed |

## Cycle 35

A review of `8ceadea` in all eight areas (13 specialist passes) by fresh read-only Antigravity subagents (Gemini Neon, high effort). The reports are in [cycles/35](cycles/35).

| ID | Severity | What was wrong | Source | Status | Fix and test |
|---|---|---|---|---|---|
| LC35-01 | P3 | LC30-01 incomplete: `messages::accept_held` inserted `NULL` for `outbox.rowid` after a concurrent discard, so SQLite auto-assigned a rowid that could collide with another row's `held_drafts.rowid` and wedge later resubmits | local core | independently verified | `accept_held` uses `COALESCE(?8, {NEXT_PLACE})` for `outbox.rowid`; `accept_held_after_concurrent_discard_does_not_collide_with_other_held_drafts` |
| LC35-02 | P4 | LC30C-01 incomplete: `run_daemon` and `mark_purge_checks` silently swallowed errors from startup purge/retirement gates and crash-recovery writes | local core | fixed pending review | `mark_purge_checks` returns `Result<(), ErrorBody>` (propagated in `run_daemon`, `login_complete`, `reopen_profile`, `set_profile_connected`), and `run_daemon` propagates `at_start(...)` on all six crash-recovery writes; `mark_purge_checks_reports_unreadable_tables`; ordering regression fixed in LC36-01/LC36D-01 |
| LC35B-001 | P3 | Local `--attachments-only` retention preview counted un-evicted messages and attachmentless threads and stayed non-empty when no cached remote attachments existed | local core | independently verified | `retention::local_preview_inner` retains only threads with verified cached remote attachments, zeros `counts.messages`, and recomputes `digest` and `empty`; `attachments_only_preview_excludes_attachmentless_threads_and_counts_zero_messages` |
| LC35B-002 | P3 | `domain::exit_code_for` mapped `invalid_token`, `token_expired`, `refresh_reuse`, `account_not_found`, and `member_ambiguous` to exit 2 instead of documented exits 5 and 3 | local core | independently verified | added all five codes to the documented exit 5 and exit 3 arms; `every_refusal_of_the_server_is_named_and_agrees_with_its_exit_code` |
| LC35C-01 | P2 | LC31B-01 reopened: async `FilePool::remove` in `start_hydration` raced with concurrent `DownloadAttachment` `finalize_cache` when a corrupt `cache_path` equalled `final_path` | local core | fixed pending review | `start_hydration` computes `final_path` first and unlinks `previous` synchronously when `previous == final_path` before submitting `DownloadAttachment`; `start_hydration_removes_corrupt_final_path_synchronously_before_download`; remaining async `files.remove` sites fixed in LC36C-01 |
| LC35C-02 | P4 | LC32C-01 incomplete: a failed `channel_start` write left `legacy_attachments.state` at `idle` while `Event::Frozen` and `Event::Resumed` only matched `running`/`frozen` | local core | independently verified | `apply_legacy_state_event` matches non-retired non-cutover rows whose channel has `desired_state = 'running'`; `legacy_frozen_and_resumed_events_update_idle_row_on_running_channel` |
| LC35D-01 | P3 | `service::barrier_body` omitted `thread_retired` and `channel_detached`, returning `not_resubmittable` instead of the documented error codes | local core | independently verified | added `thread_retired` and `channel_detached` arms to `barrier_body`; `barrier_body_preserves_thread_retired_and_channel_detached_codes` |
| LC35D-02 | P3 | `background_queue_reconcile` called `require_purge_check` and `require_retirement_check` instead of `want_replay`, wiping 30s backoffs and re-queuing in-flight checks | local core | independently verified | calls `sync_runtime.want_replay(channel_id)`; `background_queue_reconcile_preserves_purge_backoff_and_retirement_applied` |
| LC35D-03 | P3 | `messages::resubmit_commit` did not re-check `held_drafts.reason` (`thread_retired`/`invalid_parent`/`stale_generation`) or `outbox.expires_at` atomically after the async receipt lookup | local core | independently verified | `resubmit_commit` re-checks held reason and outbox expiry inside its SQLite transaction; `resubmit_commit_refuses_newly_retired_held_draft_and_expired_outbox_row` |
| LC35D-04 | P3 | `bindings::set_observed_lifecycle` overwrote `observed_state = 'detached'` on an already-detached channel | local core | fixed pending review | preserves `observed_state = 'detached'` when `detached_at IS NOT NULL`; `an_archive_does_not_forget_that_the_person_left`; `purged` and `mark_membership_revoked` follow-up fixed in LC36D-03 |
| LC35D-05 | P4 | `resolve_deferred` returned `reauth_required` without `operation_id` on `WorkerOutcome::Panicked` for non-Publish server mutations | local core | fixed pending review | all 15 non-Publish server-mutating deferred arms and `Resubmit` return `uncertain_outcome` with `operation_id` on `WorkerOutcome::Panicked`; `non_publish_mutations_return_uncertain_outcome_with_operation_id_on_worker_panic`; remaining arms fixed in LC36D-05 |
| SC35-001 | P2 | CLI7-002 incomplete: server-supplied `error.approval_url` bypassed client URL construction (and `download_attachment` did not strip `approval_url`), and `cli.rs` printed `approval_url` without control-character escaping | sync client | independently verified | `call_with_token` removes both top-level and `error.approval_url`, `remote_failure` reads only top-level `approval_url`, `download_attachment` strips `approval_url`, and `cli.rs` prints `shown(url)`; `an_approval_address_is_built_here` |
| SC35-002 | P2 | SC28-002 interaction: multi-page snapshot rebuild stalled permanently on page 1 after a generation increase stopped `desired_state`, and page 1 with `phase = archived` did not mark `observed_state = 'archived'` | sync client | fixed pending review | `ingest_snapshot` sets `observed_state = 'archived'` on any archived page; `sync::follow_up_target` and `snapshot_targets_in_progress` allow active `state = 'snapshot'` cursors to finish draining while still excluding manually stopped idle channels; `a_snapshot_with_a_newer_generation_stops_a_running_channel`; follow-ups in LC36D-02/SC36-001 and SC36-002 |
| 3SM35-01 | P3 | Non-requester channel members could not send `clarification` or `status` replies on open broadcast or returned-to-queue questions | server messaging | independently verified | `threads::validate_reply` includes `open_question` in `participant`; `non_requester_can_clarify_or_update_status_on_open_broadcast_question` |
| 4SS35-001 | P3 | `postquay web` sign-in link redeemed via `sessions::redeem_link` minted a 12-hour browser session even after the account was disabled or the issuing device/grant was revoked | server security | fixed pending review | `redeem_link` verifies active `people::org_context` and unrevoked device+grant, and `tenancy::end_account_sessions` deletes `web_links`; `redeem_link_refuses_disabled_account_and_revoked_device`; `web_sessions` follow-up in 4SS36-001 |
| C35-OPS-001 | P2 | `service start`/`run` recovering an interrupted update called `service::pause()` while holding `service.lock`, self-deadlocking for 30s | operations | independently verified | `run_update` calls `service::pause()` only when `spawn_service && prior == "running"`; `a_start_that_finishes_an_update_runs_the_new_program` in `tests/self_update.rs` now asserts completion in `< 15s` |
| C35-OPS-002 | P2 | Failed `write_pending(PHASE_REPLACED)` after `activate_release` dropped the service lock and restarted the unverified new binary, and a later resume passed `resumed = false` to `finish_replacement` | operations | fixed pending review | `run_update` tracks `already_active = resumed_with_target_active(...)`, restores `current` while `held` is owned via `restore_after_record_failure`, and passes `already_active` to `finish_replacement`; `resumed_replace_failure_preserves_newer_writes_on_higher_schema`; follow-up in C36-OPS-001 |
| WT35-01 | P3 | People admin menu offered join/reset links for disabled accounts and translated `account_disabled` into "Your access is turned off" for the active admin | web and TUI | fixed pending review | `web/src/pages/people.tsx` gates join/reset items on `person.state === 'active'` and translates concurrent `account_disabled` into `${person.name} is turned off...`; `web/src/pages/pages.test.tsx`; test gap fixed in TESTA36-01 |
| WT35-02 | P3 | WT34-01 incomplete: TUI Transfer target picker and Departure eligible list omitted server-truncated counts and preview "+N more of M items" indicators | web and TUI | independently verified | `src/ui.rs` renders target/eligible omitted counts and preview overflow lines; `a_shortened_list_says_so` in `src/tui.rs` |
| WT35-03 | P4 | TUI message pane passed `block.inner(area).width` to `Paragraph::line_count`, double-subtracting border/padding width and over-counting scroll range | web and TUI | rejected | false positive: verified in `ratatui-widgets-0.3.2/src/paragraph.rs:332-364` that `Paragraph::line_count(width)` passes `width` directly to `WordWrapper` and only adds `Block::vertical_space()`, never subtracting horizontal borders/padding. Passing `area.width` would under-count wrapped lines; kept `inner_width` with an explanatory comment (also confirmed in Cycle 36 `7-web-tui`) |
| WT35-04 | P4 | Settings Change/Set password dialog omitted `<NotPrivate />` unencrypted-HTTP warning shown on all other password forms | web and TUI | independently verified | `web/src/pages/settings.tsx` renders `<NotPrivate />` in `PasswordSection`; `web/src/pages/pages.test.tsx` |
| ARCH35-001 | P3 | `UploadLocks::lock` leaked per-upload mutex entries when a contending async waiter was cancelled before acquiring the lock, and `complete`/`cancel_upload` locked unvalidated `upload_id` paths | architecture | independently verified | `LockReservation` RAII guard cleans up cancelled waiters in `src/server/uploads.rs`, and `complete`/`cancel_upload` validate `Uuid::parse_str` first; `upload_locks_are_removed_when_a_contending_waiter_is_cancelled` |
| TESTA35-01 | P3 | CLI backup restore test never exercised `backup_target_not_empty` because it reused a backup whose `manifest.json` had already been deleted | architecture | independently verified | `tests/backup.rs::restore_refuses_a_corrupt_or_incomplete_set_and_a_non_empty_target` tests `backup_target_not_empty` against the intact backup first |
| TESTA35-02 | P3 | Vitest page tests leaked `window.history` pathname and `PublicKeyCredential` global stub across tests | architecture | fixed pending review | `web/src/pages/pages.test.tsx` resets `history.replaceState(null, '', '/')` in `beforeEach`/`afterEach` and calls `vi.unstubAllGlobals()` in `afterEach`; `vi.restoreAllMocks()` follow-up in TESTA36-04 |
| TESTB35-001 | P2 | Missing `*.sh text eol=lf` in `.gitattributes` and unguarded `bash -n`/`shellcheck` in `tests/test_deploy.py` would fail Windows CI in `python-reference` | architecture | fixed pending review | added `*.sh text eol=lf` to `.gitattributes`, guarded POSIX shell checks in `tests/test_deploy.py`, and added `test_gitattributes_pins_shell_scripts_to_lf`. Not run on Windows (unproven until GitHub CI) |

## Cycle 36

A review of `5603338` in all eight areas (13 specialist passes) by fresh read-only Antigravity subagents (Gemini Neon, high effort). The reports are in [cycles/36](cycles/36).

| ID | Severity | What was wrong | Source | Status | Fix and test |
|---|---|---|---|---|---|
| LC36-01 | P3 | LC35-02 regression (reopens LC32D-01): `mark_purge_checks?` ran after state transitions in `set_profile_connected`, `login_complete`, and `reopen_profile`, dropping reconnect queue reconciliation on transient DB error | local core | fixed pending review | `service.rs` splits `collect_purge_checks(journal, include_profile)` and `apply_purge_checks`, reading purge targets before mutating profile status or DB in all three functions; `set_profile_connected_keeps_offline_status_when_purge_check_read_fails` |
| LC36B-001 | P3 | Retention engine omitted status subject marker, making the documented `blocked` exclusion reason permanently 0 and misclassifying blocked threads | local core | fixed pending review | `RetentionMessage` adds `status_blocked: bool` populated in `src/retention.rs` and `src/server/retention.rs` via `kind = 'status' AND subject = 'blocked'` and mapped to `STATUS_BLOCKED`; `blocked_status_threads_are_excluded_as_blocked_and_fractional_cutoffs_are_strict` |
| LC36B-002 | P3 | `retention::evaluate` compared RFC3339 timestamps lexicographically against whole-second cutoffs, treating fractional-second messages up to 999 ms after the cutoff as eligible | local core | fixed pending review | `parse_utc_nanos` + `is_at_or_after_cutoff` compare exact `(unix_seconds, nanos)` and fail closed on unparseable timestamps; `blocked_status_threads_are_excluded_as_blocked_and_fractional_cutoffs_are_strict` |
| LC36C-01 | P2 | LC35C-01 incomplete: async `FilePool::remove` on deterministic `final_path` in `start_hydration`, `finish_local_trim`, and `PendingHydration::apply` still raced with concurrent `DownloadAttachment` `finalize_cache` | local core | fixed pending review | replaced async `files.remove(&path)` with synchronous `let _ = std::fs::remove_file(&path);` on deterministic cache paths in all three sites |
| LC36C-02 | P3 | `PendingUpload::poll` busy-spun `daemon_loop` at 100 Hz on journal read errors and treated a failed `channel_running` read as `UploadEnd::Settled` | local core | fixed pending review | `PendingUpload::poll` calls `self.wait_for_journal(); return true;` on `Err(_)` from `waiting_upload`, `barrier_for`, `channel_running`, and `queue_entry`; `pending_upload_poll_backs_off_on_journal_error_instead_of_spinning` |
| LC36C-03 | P3 | `history_policy_command` silently ignored malformed types or negative numbers for local policy parameters instead of returning `invalid_request` | local core | fixed pending review | strict validation of optional `action`, `profile`, `older_than_seconds`, `interval_seconds`, `max_batch_threads`, `max_batch_bytes`; `history_policy_command_rejects_malformed_and_negative_parameters` |
| LC36D-01 | P2 | Duplicate of LC36-01 (LC35-02 regression breaking LC32D-01 in `set_profile_connected` and `reopen_profile`) | local core | fixed pending review | fixed with LC36-01 |
| LC36D-02 | P2 | SC35-002 incomplete: `background_retirement_checks` used `sync::target` (`desired_state = 'running'`), permanently stalling stopped mid-snapshot drains if `retention_revision` advanced | local core | fixed pending review | `background_retirement_checks` uses `sync::follow_up_target`; `background_retirement_checks_drains_stopped_mid_snapshot_channel` |
| LC36D-03 | P3 | LC35D-04 incomplete: `messages::mark_membership_revoked` overwrote `detached`/`purged` `observed_state`, and `bindings::set_observed_lifecycle` overwrote `purged` `observed_state` and `last_error` | local core | fixed pending review | `mark_membership_revoked` excludes `observed_state = 'purged'` and preserves `detached` when `detached_at IS NOT NULL`; `set_observed_lifecycle` preserves `purged` and its `last_error`; `mark_membership_revoked_preserves_detached_and_purged_observed_state`, `an_archive_does_not_forget_that_the_person_left` |
| LC36D-04 | P3 | `DeferredKind::AccountLeave` and last-agent `TransitionApply` left `desired_state = 'running'`, `remote_self` membership, and pending wakes active | local core | fixed pending review | added `stop_departed_channel` (cancels wakes/launchers, demotes `remote_self` to `remote_peer`, sets `desired_state = 'stopped'`, marks purge held) called on both paths; `account_leave_stops_channel_clears_remote_self_and_cancels_wakes` |
| LC36D-05 | P4 | LC35D-05 incomplete: `resolve_deferred` still returned `reauth_required` on `WorkerOutcome::Panicked` for `Create`, `Join`, `Rename`, `Assign`, and `DeviceLabel`, and omitted `operation_id` on `Publish` uncertain/panic | local core | fixed pending review | `Rename`/`Assign` carry `operation_id` (and are in `operation_of`); all six arms return `uncertain_outcome` (with `operation_id` where applicable); `remaining_mutating_deferred_arms_return_uncertain_outcome_on_worker_panic` |
| LC36D-06 | P4 | `DeferredKind::Sync` called `continue_with` before `retry_fetch`, bypassing exponential backoff when a WebSocket hint arrived during a failing sync fetch | local core | fixed pending review | retries immediately on `ready` (reconnect), else calls `retry_fetch` on `failed` before `hinted`; `failed_sync_fetch_with_hint_keeps_exponential_backoff` |
| SC36-001 | P2 | Duplicate of LC36D-02 (`background_retirement_checks` using `sync::target` instead of `sync::follow_up_target`) | sync client | fixed pending review | fixed with LC36D-02 |
| SC36-002 | P2 | SC35-002 parallel gap: multi-page events catch-up stopped `desired_state` on page 1 when generation increased while leaving `sync_cursors.state = 'idle'`, causing `follow_up_sync` to abandon page 2+ and miss `channel_archived` | sync client | fixed pending review | `ingest_events_notifying` writes `state = 'catching_up'` while `page.has_more`, and `follow_up_target` / `snapshot_targets_in_progress` match `sc.state IN ('snapshot', 'catching_up')`; `multi_page_events_catch_up_continues_after_generation_increase_stops_page_1` |
| SC36-003 | P2 | Startup `background_reconcile` falsely marked offline and revoked profiles connected with `last_sync = now` without contacting the server, and swallowed replay auth/transport failures | sync client | fixed pending review | added `WorkerStatus::Unchanged` (no-op in `apply_worker_status`), merged replay failure statuses in `workers::reconcile`, returned `Unchanged` + `last_sync: None` when no remote call ran, and skipped empty incremental submits in `background_reconcile`; `empty_incremental_reconcile_leaves_status_unchanged_and_replay_failure_propagates` |
| SC36-004 | P3 | `claim_lease`, `coordination_transition`, `coordination_grant`, `transition_preview`, and `transition_apply` did not renew or evict cached sessions on `session_closed` | sync client | fixed pending review | added `with_session_retry` across all five worker operations; `claim_lease_renews_cached_session_on_session_closed` |
| SC36-005 | P3 | `queue_pass` skipped receipt lookup for non-consented uncertain rows after a channel-level `stale_generation` or `channel_not_open` refusal without scheduling another pass | sync client | fixed pending review | `queue_pass` only short-circuits `!entry.allow_queue` rows on `grant_revoked`/`membership_revoked`, allowing uncertain receipt lookup after `stale_generation`/`channel_not_open`; `queue_pass_checks_receipt_for_uncertain_row_after_stale_generation_block` |
| 3SM36-01 | P3 | `coordination_view_with` listed disabled and removed organisation members in `eligible_members` and `omitted.eligible_members` | server messaging | fixed pending review | joined active `org_memberships` (`om.state = 'active'`) in both queries; `coordination_view_excludes_disabled_org_members_from_eligible_members` |
| 3SM36-02 | P3 | `membership::join_channel` rejected idempotent replay for an account's non-primary active agent in a `team_open` channel | server messaging | fixed pending review | checks for an existing active membership matching `input.agent_name` across all active agents of `(channel_id, account_id)` before refusing a new name; `join_channel_replays_non_primary_active_agent_in_team_open_channel` |
| 4SS36-001 | P3 | Incomplete fix for 4SS35-001: `tenancy::end_account_sessions` did not revoke `web_sessions` when disabling a member | server security | fixed pending review | `end_account_sessions` revokes active `web_sessions` in the same transaction; `disabling_revokes_web_sessions_and_removed_members_cannot_be_patched` |
| 4SS36-002 | P3 | `tenancy::patch_member_if` allowed mutating and un-removing removed organisation members | server security | fixed pending review | `patch_member_if` rejects `current_state == MembershipState::Removed` with `AuthError::NotFound`; `disabling_revokes_web_sessions_and_removed_members_cannot_be_patched` |
| C36-OPS-001 | P2 | C35-OPS-002 incomplete: resumed `run_update` with target already active restarted unverified binary on snapshot error and `fail_pending` abandoned active release by marking failed and deleting staging | operations | fixed pending review | computes `already_active` before phase/snapshot writes, skips phase regression, snapshot, and prior-service restart when `already_active`, and returns early from `fail_pending` when `active_release(root) == Some(pending.to_version)`; `resumed_replace_failure_preserves_newer_writes_on_higher_schema` |
| C36-OPS-002 | P2 | `run_update` passed `spawn_service = false` to `finish_replacement` when the prior service was stopped, allowing failed-update rollback to replace `journal.sqlite` under a concurrently started daemon | operations | fixed pending review | passes `spawn_service` directly to `finish_replacement` (which already gates starting the daemon on `prior`); `a_failed_update_from_stopped_stops_a_concurrent_daemon_before_rollback` in `tests/self_update.rs` |
| CLI36-001 | P3 | CLI7-001 incomplete: `client::is_web_page` permitted userinfo, whitespace, and Unicode bidi controls, and `postquay web` printed URLs unsanitized | CLI and agents | fixed pending review | `is_web_page` rejects whitespace, userinfo, and `tui::controls_the_screen`, and `cli::onboard::web` prints `shown(&url)`; `only_a_web_page_is_opened` |
| CLI36-002 | P4 | `postquay --help` and `postquay web --help` omitted the supported `--profile NAME` option | CLI and agents | fixed pending review | updated `src/cli.rs::help()` to `postquay web [--profile NAME] [--print]` |
| WT36-01 | P3 | Computers Create key misattributed workload `account_disabled` to the active administrator and kept stale account selection across dialog reopens | web and TUI | fixed pending review | `web/src/pages/computers.tsx` resets `account` on dialog open, clamps stale `selectedAccount`, and translates concurrent workload `account_disabled` to `${target.name} is turned off...`; `web/src/pages/pages.test.tsx` |
| WT36-02 | P3 | WT23-01 incomplete on narrow viewports (< 768 px): `Frame` reset only `main.scrollTop` while `window` held the scroll position | web and TUI | fixed pending review | `web/src/components/layout.tsx::Frame` resets `main.current.scrollTop`, `documentElement`/`body` `scrollTop`, and `window.scrollTo?.(0, 0)` on route change; `web/src/pages/pages.test.tsx` |
| ARCH36-001 | P2 | Server upload reservation `check_quota` scanned all historical published uploads in the channel inside the single writer transaction | architecture | fixed pending review | added server migration `src/server/schema/019_upload_published.sql` (`uploads.published_at` + partial index `uploads_in_flight`, `SCHEMA_VERSION = 19`), updated `insert_published_attachments` and `check_quota`; `check_quota_uses_uploads_in_flight_partial_index` |
| ARCH36-002 | P3 | Server `purge::worker` head-of-line blocked independent channel purges behind one draining purge and polled the single writer 8 times/second during drains | architecture | fixed pending review | `purge::run_job` yields immediately on active drain and caches unchanged drain state off the writer in `DrainCache`; `draining_purge_yields_immediately_and_caches_unchanged_drain` |
| ARCH36-003 | P3 | Client `complete_upload` used `streaming_agent` with a 30 s read timeout, prematurely aborting slow 256 MiB completions and stacking detached server tasks | architecture | fixed pending review | added `COMPLETION_READ_TIMEOUT = 605 s` + `completion_agent()` in `src/client/http.rs`; `completion_read_timeout_covers_server_600s_budget` |
| ARCH36-004 | P4 | Web asset handler recomputed SHA-256 over the 406 KiB embedded JS bundle on a Tokio async thread on every request | architecture | fixed pending review | `StaticAsset` caches its `HeaderValue` ETag once in `OnceLock` in `src/server/web/mod.rs`; `static_asset_reuses_precomputed_etag_and_returns_304` |
| TESTA36-01 | P3 | WT35-01 regression test never exercised the disabled-account guard on "Make a new join link" | architecture | fixed pending review | `web/src/pages/pages.test.tsx` adds a disabled account (`Lee`) with no computer or sign-in and asserts "Make a new join link" is hidden |
| TESTA36-02 | P3 | `exit_s11` kill-point recovery tests raced `pending.json` via 1 ms polling and did not assert the post-kill phase or recovery branch | architecture | fixed pending review | `tests/exit_s11.rs` asserts the post-kill `pending.json["phase"]` and recovery branch |
| TESTA36-03 | P3 | Six integration test suites still reserved TCP ports via a racy bind-and-drop `free_port()` pattern | architecture | fixed pending review | removed `free_port()` in `tests/server_messages.rs`, `tests/server_transfers.rs`, `tests/exit_s07.rs`, `tests/exit_s08.rs`, `tests/exit_s09.rs`, and `tests/operational_drills.rs` using ephemeral port 0 binding and `DroppingProxy::from_listener` |
| TESTA36-04 | P4 | `pages.test.tsx` `afterEach` (TESTA35-02) did not restore `vi.spyOn` spies on `HTMLElement.prototype` and `document` | architecture | fixed pending review | added `vi.restoreAllMocks()` to `afterEach` in `web/src/pages/pages.test.tsx` |
| TESTA36-05 | P4 | `an_events_page_marks_only_the_callers_notices_delivered` asserted only `.iter().all(...)` without checking non-empty receipt counts | architecture | fixed pending review | `tests/server_messages.rs` asserts `member_before.len() == 1` and `admin_before.len() == 1` |
| TESTA36-06 | P4 | Revoked-device download test accepted HTTP 404 as equivalent to HTTP 401 and ignored error code | architecture | fixed pending review | `tests/server_uploads.rs` asserts `status == 401` and `error.code == "device_revoked"` |
| TESTB36-001 | P3 | `lifecycle_admin` restore test asserted coordinator stays vacant without ever appointing a coordinator | architecture | fixed pending review | `tests/lifecycle_admin.rs` appoints a coordinator via `agent transition request --json` before archiving and verifying restoration leaves coordinator vacant |
| TESTB36-002 | P3 | `local_trim` preview-reuse check kept the active claim barrier in place and never tested re-applying a succeeded preview | architecture | fixed pending review | `tests/local_trim.rs` asserts `reason == "changed"`, clears the claim barrier, re-applies the refused ticket, and verifies re-applying a succeeded preview fails `stale_preview` |
| TESTB36-003 | P3 | `journal_schema` incomplete-schema tests for versions 6, 7, 8, 10, and 18 used empty databases and mis-labelled v11 detach columns as v10 | architecture | fixed pending review | `tests/journal_schema.rs` starts from a migrated template DB and drops one version-N object for v6, v7, v8, v10, v11 (`held_drafts_by_channel`), and v18 |
| TESTB36-004 | P4 | `bind_form_stays_pinned_to_the_channel_id_across_a_rename` waited with a fixed 2.6 s sleep instead of polling for the rendered rename | architecture | fixed pending review | `tests/tui.rs` replaces the fixed sleep with `view.wait_text("renamed", Duration::from_secs(30))` |
| TESTB36-005 | P4 | `attribution` device-rename test claimed existing snapshots were untouched without creating or checking any pre-rename session snapshot | architecture | fixed pending review | `tests/attribution.rs` creates a pre-rename session, asserts `host-a`, and verifies `agent_sessions.hostname_label` remains `host-a` after device rename |
| PQ-092 | P4 | `tests/native_macos.rs::tui_pty_accepts_keys_narrow_resize_no_color_and_detaches` sent bare `Esc` (`\x1b`) and immediately called `TIOCSWINSZ` resize without waiting for the TUI to consume `Esc`, causing the unread `\x1b` to collide with `Viewport::Inline`'s `\x1b[6n` cursor-position query under load (found during Cycle 36 full run) | own full run on macOS | fixed pending review | `tests/native_macos.rs` waits for the TUI redraw after `Esc` before sending `pty.resize(40, 12)` |
