# F-094 working review, pass 1

Reviewed exclusion under the existing immediate writer transaction and the project role fence. A held key reports the winning role and current health. The winning role releases its key with a dated audit and a replay receipt. A repeated release leaves a subsequent holder in place. Project-only sequence counters and reservations share a transaction, with bounded counts and overflow checks before a write.

The initial process test exposed missing registration for the new agent CLI operations. Corrected the route and the supported operation list. The rerun passed with two disposable homes and real CLI, daemon, MCP and loopback server processes.

Verdict: clean
