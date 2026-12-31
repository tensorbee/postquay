# Cycle 63 implementer audit

Baseline `c8143fd`. Codex ran the follow-up on Linux x86-64.

## LC59-001 · Membership changes while a hold is pending

A publish or queue response can reach a daemon that still has the originating worker. If journalling the refusal fails, the daemon waits before retrying. A worker replacement during that wait used to leave the retry with the authority it had when first queued. The retry could set aside the earlier message, then demote the newly established membership and hold unrelated queued work.

A queued worker refusal now retains its sign-in number. When that worker has been replaced, the retry moves only its draft into the local held queue. Upload retries and shutdown apply the same check and keep the draft’s staged files. When two observations for one operation are queued, the newer worker controls membership and archive effects.

The publish and queue regression distinguishes a stale initial response, a current response and a worker replacement after the initial journal failure. The upload regression retries a synthetic failure during both regular polling and shutdown, and checks the draft, spool and current agent membership. The merge regression checks both orders of two queued observations. All three tests and strict Clippy passed in a disposable checkout. All three tests failed at the expected assertions when their corresponding checks were removed.

## ARCH63-001 · The reboot harness could not unpack the debug build

The Linux guest’s initramfs could not unpack the complete debug executable. The test now removes debug sections from the temporary copy that goes into the guest. The host binary retains its symbols. The networkless QEMU test with the corrected harness completed both boots and verified that a manual stop and both saved channel states survive a reboot.

## LC59B-001 · Cleanup could report work that never happened

Detach now reports a cleared cache only after both directory enumeration and file removal succeed. The CLI explains when the channel was detached and cleanup remains incomplete. Unremoved spool entries keep their existing orphaned state so an explicit retry or daemon restart can find them. The regression blocks a cache root and a spool removal, verifies the empty completion timestamp, runs startup spool recovery while deletion is still blocked, and retries after clearing both failures.

Local trim records only the files and bytes it actually removed. A filesystem failure is recorded on the trim and pauses a scheduled policy. Startup still sweeps unreferenced cache files left after a committed trim. The regression uses one valid file, an already missing file and a directory that cannot be unlinked as a file. The recorded count includes only the valid file.

The cleanup regressions and the existing startup cache sweep regression passed. Strict Clippy passed on the combined Rust changes in the disposable checkout. The detach and trim regressions failed at their expected assertions when the result calculation was changed back to reporting planned deletions.

On the Cycle 63 build, the 57-step CLI and terminal walkthrough, the opt-in networkless Linux reboot test, and Windows GNU cross-Clippy passed. Chromium with axe-core reported zero page errors, accessibility findings or overflow. The shared review queue and offline guides passed keyboard and accessibility checks at 390 and 1,280 pixels.

All 77 Rust integration targets passed. The initial unit run exposed a fixture that expected its 100-byte journal estimate after unlinking a six-byte file. The fixture now checks both the estimate and the actual removal, and the complete 1,758-test unit rerun passed. The web rerun passed all 93 tests and reproduced the committed bundle. The consolidated command stopped at the original fixture assertion, so the unit and web results were collected separately.
