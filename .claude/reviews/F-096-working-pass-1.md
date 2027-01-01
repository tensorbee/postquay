# F-096 working review, pass 1

Reviewed the SQLite FTS5 catalog, source triggers and visibility checks. The index uses stable source keys through backup and VACUUM. Search joins current project and channel memberships, message visibility floors and retained source threads before returning a hit. Topic results require the signed-in device to hold a role with access to the matching message.

The loopback test searched threads, pinned decisions and lease handovers across two organisations. It checked a private channel in the same organisation and verified that a late joiner's export included a visible reply and omitted its unavailable parent.

Verdict: clean
