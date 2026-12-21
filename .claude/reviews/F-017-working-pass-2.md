# F-017 working review, pass 2

Guest acceptance and terminal integration over 4cd1dff. Pending retest of both passes.

High, tests/linux_reboot/guest/init lines 38–41 and guest/snapshot.c line 41. Use mode 0700 for the guest state root and a valid UUID request ID. The protocol rejects linux-reboot-probe. Test a full two-boot run.

High, tests/linux_reboot/test_linux_reboot.py lines 173–202 and 294–301. Service status is idempotent when stopped. Check the JSON state and expected status exit code instead of accepting arbitrary failure. Reject a nonzero QEMU exit, wait for an explicit completion marker from both boots, and allow disk flushes instead of cache=unsafe. Keep the two independent cold boots with a shared temporary disk and no host mounts.

Medium, src/ui.rs around 170–179. The action legend truncates Pause and Resume at supported widths. Use a shorter legend for narrow screens so both are discoverable at 80 columns. Ensure the live CLI help no longer calls the terminal read-only. Verify tests cover both forms, cancellation and visible action outcomes.

Verdict: changes requested
