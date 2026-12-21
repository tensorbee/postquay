# F-014 working review, pass 2

Reviewed the revised Linux supervisor over ae16c5d. Lifecycle dispatch now blocks sends and replies while paused. Registration pins selected state and tests run systemd-analyze on the generated unit. Explicit start clears manual stop after successful journal open and bind.

Medium, src/supervisor.rs lines 387–415. The unit renders Environment=POSTQUAY_HOME="value" with dollars doubled using the ExecStart formatter. The installed systemd.exec(5) Environment section specifies whole-assignment quoting and literal dollars. A path with a dollar must reopen the same journal. Quote the entire assignment, retain literal dollars, escape percent specifiers, and test a path with spaces, dollars and percent signs. Keep ExecStart escaping separate.

Verdict: changes requested
