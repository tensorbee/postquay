# F-037 working review, pass 2 (Claude microscope and final)

Reviewed: the working tree on `sprint/s06` over `595c8b9` (21 tracked files plus `tests/leave.rs` and `tests/server_leave.rs`), against `.claude/plans/F-037-design.md`, S6-R1, R9 and R10, docs/coordination.md § Joining and leaving and docs/removal.md.

Confirmed sound:
- **Consent (S6-R9).** A handover on leave needs an unexpired F-035 proposal to the named successor whose incoming side has accepted and whose recorded outgoing holder is the leaver; the departure supplies the outgoing side. Without one, a named successor is `consent_required` and every held item returns to unassigned. The coordinator role moves only when the consenting proposal includes it; otherwise it is cleared to vacant with a revision bump, a role event and receipts.
- **No admin transfer (S6-R10).** The membership is revoked; no admin role moves to the successor; the last agent leaving leaves an open channel with no active member, coordinator or channel admin, which organisation admins can still manage.
- **One transaction.** Expected revisions and holders are re-checked, the handover reference is enforced when work or duties move, abandoned effects are promoted and any unreconciled effect in a held thread refuses the whole departure; the leaver's claims become `revoked` with unfinished effects promoted, every other active claim in moved threads is superseded, sessions end, the agent and its name retire and the membership is revoked, after the stand-down receipt is written.
- **Lost response.** The account-keyed `leave` receipt is consulted before the membership and session checks, so an identical retry after the departure replays without a second event; another organisation gets the uniform 404 and a changed payload `operation_conflict`.
- **Client.** Held drafts keep their spool manifests; local channels fail closed.

Accepted with a note: the leave preview is a stateless token whose 74 free bits are a truncated SHA-256 over the bound scope, because schema 010's action CHECK has no `leave` and S6-R1 allows no F-037 migration. It is not a secret MAC, so it proves the scope is unchanged and the preview is under 15 minutes old, not that this server issued it; forging one only reproduces the caller's own current scope, which a preview would return anyway. Documented here; no change required.

Observed: `tests/queue.rs::kill_during_and_before_a_send` failed once under the full verify load (the held draft's resubmit succeeded because the restarted daemon refreshed the channel generation before the resubmit). It passed 12 of 12 isolated runs and the rerun gate, and F-037 does not touch that path. It is carried to the S06 sprint review for a deterministic fix.

Retests by Claude: `python3 scripts/verify.py` exit 0 on rerun, 1039 passed, 0 failed; Windows `x86_64-pc-windows-gnu` and macOS `aarch64-apple-darwin` strict cross Clippy clean. Native macOS and Windows acceptance remains F-065.

Verdict: clean
