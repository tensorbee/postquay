# Cycle 92 implementer follow-up

Local policy status and configuration estimates now use the bounded read-only history worker. A busy worker refuses a configuration command before it changes policy. If the policy has already been saved and the estimate fails or times out, Postquay reports that the configuration was saved and explains how to refresh the estimate. The operator guide includes the refresh command.

The focused tests check the normal status entry point, its deferred work, the estimate and the busy-worker refusal. A disposable CLI integration enables a daily policy, starts the daemon with a due run, checks the resulting cache removal and reads the completion report. The independent clean-round count remains 0 of 2.
