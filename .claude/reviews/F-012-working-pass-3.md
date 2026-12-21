# F-012 working review, pass 1

Reviewed the working changes over a66da84 including src/messages.rs, src/cli.rs, tests/service.rs and documentation.

Reviewed event ordering, payload digest, agent context, CLI routing, help and README recovery steps. Linux tests discarded initial output, killed and restarted the daemon, matched inbox and receipt, rejected altered replay and a foreign parent, and recovered a two-message thread with stable IDs. Limits are 100 inbox and 200 thread entries, subject to the response byte cap.

Linux, python3 scripts/verify.py passed. No outstanding findings within scope. Check stopped channels and foreign parents. No remote publishing, leases, encryption or attachments in this synthetic local exercise. macOS and Windows untested.

Verdict: clean
