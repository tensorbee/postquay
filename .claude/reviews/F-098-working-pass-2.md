# F-098 working review, pass 2

Working diff fingerprint: `1a9dc232c6899c456363b3aa4ee2187568c8c9d0d6177719ca19bb18084c7325`.

Reviewed expected-revision deputy promotion, recipient mapping, guarded writes and delivery recovery. The writer checks the selected deputy and current offline revision. Role and topic filters select eligible mailboxes inside the transaction. Mailboxes shared by multiple roles receive one message with an explicit role audience for wait. The operator remains the event actor. The server enforces content policy before writing, and the receipt settles identical retries with the original recipients.

The loopback tests refused an early and stale deputy promotion, then granted the configured deputy with a higher revision. Direct, topic and broadcast sends passed, an identical operation replayed and a changed payload conflicted. The synthetic key marker was absent from the refusal and message store. A real waiting role returned exit 10 on browser delivery and read the message through its thread.

Verdict: clean
