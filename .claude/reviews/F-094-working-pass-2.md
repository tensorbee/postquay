# F-094 working review, pass 2

Reviewed membership, fencing and compatibility. Pool creation requires project administration. Reservation and release require the current live role and restore fence. The lock conflict passes only a validated role name, positive epoch and known status through the daemon. Existing offline-holder and audited reclaim paths remain in use.

The process fixture verified disjoint ranges, a holder-specific conflict, a replayed release through MCP, reservation replay across restart, rejection of changed counts and independent counters for identically named pools in different projects. The release audit recorded the winning role and actor.

Verdict: clean
