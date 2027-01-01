# F-088 working review, pass 2

Reviewed the F-088 working diff on c6b9f23 for the wait loop and job telemetry. The daemon uses the role lease from the approved session and refreshes it on a heartbeat schedule separate from polling. It retries transport failures within the invocation deadline and reports an unreachable server when that budget expires. Channel-only waits retain their existing cursor contract.

The loopback drill exercised message, approval, coordinator offline, timeout and unreachable results. It recorded job start and progress, aged a missing heartbeat to `stalled`, restored `building` through an outbound heartbeat and finished the job. The existing handover fixture covers `lease_revoked` from the old home.

Verdict: clean
