# F-044 working review, pass 2 (integrator microscope)

Scope: the uncommitted F-044 tree on sprint/s08 against `.claude/plans/F-044-design.md`
and `.claude/plans/S08-design-rulings.md` (S8-R1 to R5, R11, R12).

## Findings

1. **High: the server phrase omits the channel ID prefix (S8-R3).**
   `src/server/retention.rs:607` returns `TRIM <name> <count>`; the ruling is
   `TRIM <name> <id8> <count>`, where id8 is the first eight characters of the
   channel ID, as S07's lifecycle phrases are. `tests/server_retention.rs:460`
   pins the wrong text. Fix the phrase, the test, the TUI/CLI text and docs that
   quote it.

2. **High: the human-only check is missing (S8-R4, S8-R12).**
   `preview` calls `require_active_member`, `require_channel_admin` and
   `require_recent_sign_in`, but never checks `org_memberships.kind = 'human'`.
   A workload account that is a channel or org admin can mint a preview ticket.
   `status` has the same gap. Refuse a workload account with
   `operator_forbidden` (exit 5) on both routes before any channel lookup that
   could reveal content, and add server tests for a workload channel admin and
   a workload org admin on preview and status.

3. **Medium: the local cutoff can use the device clock (S8-R5).**
   `src/messages.rs` `publish` writes the local `messages.created_at` with
   `strftime(... 'now')` for a message authored on this device, including on a
   remote channel. `src/sync.rs:1344` then ingests the server copy with
   `INSERT OR IGNORE`, so the row keeps the device time, not the server time.
   The local adapter (`src/retention.rs` around line 479) compares that column.
   Without a local migration (S8-R1: F-044 has none), make the local adapter
   compare the server-assigned time for remote channels, for example the
   ingested server event's `created_at` for that message. A message with no
   server-confirmed time is never eligible. Add a test where a self-authored
   remote message has a device time older than the cutoff but a server time
   newer than it, and is not eligible. Record which columns hold the server
   value on each side in docs/retention.md, as the ruling requires.

4. **Medium: the server eligibility read is quadratic.**
   `load_input` joins `messages` to `events` on
   `json_extract(e.payload, '$.message_id') = m.message_id`. Only
   `events_by_kind (channel_id, kind)` helps, so every message scans the
   channel's `message_published` events inside the writer's immediate
   transaction. Read the `message_published` events once in seq order (bounded
   by the high-water mark) into a message_id to seq map, then read messages via
   `messages_by_thread`, or use another single-pass plan. Keep the result order
   and the tests unchanged.

5. **Low: `devices[].unconfirmed` is always true.**
   `last_seen_at < now_text` holds for every device seen before this instant.
   Make it mean what the plan says (a device that has not been seen within the
   presence window, or not since the current retention revision, whichever the
   plan names), and test one confirmed and one unconfirmed device.

## Checked and fine

- 013 matches S8-R1, has no local migration and keeps earlier migrations byte-identical.
- The preview ticket stores a digest and counts only. Audit rows carry IDs, integers and state words.
- The daemon refuses every non-agent command, including `history_preview`, inside an agent session with `operator_forbidden`.
- The route rejects caller-supplied identity fields, and the time selector is validated before lookup.
- No clock hooks were added (S8-R11).

Verdict: changes requested
