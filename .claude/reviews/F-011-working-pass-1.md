# F-011 working review, pass 1

Reviewed changes over 86f3c82. Channel creation and membership writes share transactions, worktree tests cover deepest resolution and restart. No database upgrade.

High, src/service.rs bind_path near line 856. Binding the identical channel, agent and canonical root twice generates two IDs and permanent ambiguity. Reuse the ID without changing enabled state. Preserve ties across distinct bindings.

High, tests/cli.rs line 6. The old unavailable-service test now sends context to the default service if running. Always point these tests at disposable missing state. Check non-Unix expectations too.

Medium, src/service.rs resolve_context and bind_path. Reject relative paths at the service boundary so requests cannot select the service working directory. Require a directory for context.

Verdict: changes requested
