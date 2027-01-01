# F-088 working review, pass 1

Reviewed the F-088 working diff on c6b9f23 for project scope and delivery. Topic creation uses project administration. Subscription, send, read and acknowledgement use the approved role's current server fence. Publication commits one message and the distinct union of its subscribers and mentioned roles. A topic read checks membership in that audience or authorship. The durable cursors retain each role's own position.

The loopback drill posted once to `#releases` and retried the operation. The database held one message and two delivery rows despite an overlapping subscription and mention. Both receivers saw the same blocking flag, priority, mention and Git reference. After acknowledging and restarting a daemon, the role reached a clean wait timeout.

Verdict: clean
