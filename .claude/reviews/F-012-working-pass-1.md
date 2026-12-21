# F-012 working review, pass 1

Working changes over a66da84. Traced CLI, binding, membership, transaction and recovery. Author and recipient scoping, stable parent references and transactional writes are present. The worker reports Linux tests passed.

High, src/messages.rs lines 144 and 220. Equal millisecond timestamps or clock reversal can put the answer first. Order inbox and thread by committed event sequence. Add a deterministic regression.

Medium, src/messages.rs lines 54, 110 and 367. The digest column duplicates message text. Store a digest of the validated payload with an established library.

Medium, src/cli.rs agent_message and src/service.rs request_with. Reserved fields such as cwd and command on stdin are silently overwritten. Reject these inputs before dispatch. The service also returns a generic service context instead of the binding on agent success. Map stale_generation to documented exit 6.

Medium, tests/service.rs near line 920. Reading the first receipt leaves the lost-response demonstration incomplete. Discard the initial stdout, restart abruptly and recover committed IDs by operation and inbox. Check the other channel remains stopped. Document runnable local stdin field examples, since the proposed remote examples contain unsupported fields.

Verdict: changes requested
