# F-087 working review, pass 2

Reviewed the F-087 working diff on e7c5dc0 for coordinator failover and lock durability. The expiry check records the offline transition and increments the coordinator revision together. A stale coordinator revision is refused. Deputy promotion compares that revision, and standby recovery additionally requires opt-in, elapsed grace, a live eligible deputy and no active build. Recovery uses an outbound request from the operator or agent.

The synthetic expiry drill recorded one durable alert while the spoke continued sending and acquiring another lock. The previous holder's key remained excluded and appeared as `holder_offline`. Explicit reclaim wrote the old role, epoch, actor and reason in its audit row. The separate standby regression tested default or premature refusal, active build refusal, deputy order and revision fencing after promotion.

Verdict: clean
