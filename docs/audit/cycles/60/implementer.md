# Cycle 60 implementer audit

Baseline `0a7b4f5` includes S13–S16. Cycle 59 remains a partial independent round. Codex carried out the Cycle 60 checks and applied the fixes. These checks do not count as independent specialist reports.

| Finding | Severity | Confirmed behaviour | Fix and regression |
|---|---|---|---|
| C59-OPS-002 | P2 | A committed in-place journal update can leave row counts, highest row IDs and timestamps unchanged, allowing rollback to restore a pre-update snapshot without that update. | Hash one consistent SQLite snapshot with a new digest domain and typed row values. Persist only the digest. `the_fingerprint_detects_in_place_writes_without_exposing_content` changes a setting while leaving row counts and timestamps intact. |
| CLI59-001 | P2 | When the local daemon commits a login and its acknowledgement is lost, the CLI can revoke the credential now stored in the profile. | Revoke only after a definitive local refusal. `connect_only_revokes_after_a_confirmed_local_refusal` distinguishes a lost acknowledgement from a refusal. |
| WT59-001 | P3 | A message refresh error sits in the hidden list while the mobile reader is inside a conversation. | Render the error in the shared channel header. `a refresh error stays visible while reading a conversation on mobile` checks that the error stays in the visible region and keeps the last loaded message. |
| 3SM60-001 | P2 | Re-review persists a numbered pass before asking the inbox to deliver a clarification. A resolved or removed conversation can refuse the clarification, leaving every retry with the same undeliverable notice. | Use the existing conversation when it accepts a clarification. Otherwise address a new inbox notice to the same reviewer, using the same review ID and stable notice operation. The local and two-home tests resolve the original inbox discussion, open the next pass, and retry it without a second notice. |
| WT60-001 | P3 | A refresh of the old channel list can clear keyboard focus intent before navigation reaches the chosen channel. | Consume focus intent only when the destination link is present. The focus regression forces a list refresh between clicking and switching channels. |

The audit walkthrough completed all 57 synthetic CLI and terminal steps. Chromium reported zero page errors and zero accessibility or overflow findings. See the [findings ledger](../../findings.md) for unresolved Cycle 59 items.

## Verification evidence

- The local fingerprint and credential regressions and both closed-conversation regressions passed on the corrected tree. Each failed at its expected assertion or protocol error when the corresponding fix was removed in a disposable checkout. The mobile regression also failed against the original page.
- Strict Windows GNU cross-Clippy passed using an extracted MinGW toolchain. Native Windows execution remains outside that check.
- Cargo Deny passed advisories, bans, licences and sources against the cached advisory revision `79da0be55` dated 2026-12-17. The npm public registry reported zero advisories for the locked web packages on 2026-12-31.

All 1,752 Rust unit tests and all 77 integration targets passed. The consolidated run caught the channel focus race in the web suite. After that web-only fix, all 93 web tests and the generated build passed. The Python suite separately passed with temporary ShellCheck and Caddy, leaving only the opt-in QEMU reboot check skipped.
