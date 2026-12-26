# F-065 working review, pass 2 (Claude microscope)

Branch: sprint/s11. Reviewed the uncommitted F-065 diff against .claude/plans/F-065-design.md and .claude/plans/S11-design-rulings.md after DeepSeek pass 1 (clean).

Confirmed good: launchd plist is owner-only, XML-escaped, carries the managed marker, is written temp-then-rename, refuses unrelated or edited plists and never calls `launchctl`; the macos-native CI job covers macos-13 and macos-14; macOS evidence is stated as pending (S11-O4); Windows stays `unsupported_platform`; Linux paths are unchanged.

## Findings

1. **High: the macOS session handle can be read only once, so every agent command after the first fails.** On Linux `read_handle` uses `pread(HANDLE_FD, …, 0)` on a memfd (src/session.rs:356), so each `postquay agent …` subprocess the coding host starts re-reads the capability from offset 0. The new macOS path hands over an anonymous pipe and `read_handle` consumes it with `read` (src/session.rs, macOS `read_handle`). The first agent command (typically `agent context`) drains the pipe; the second command in the same session reads EOF and fails `session_required`. An approved macOS session is therefore unusable for any real workflow. It is not caught because no test runs two commands in one macOS session, and nothing macOS runs here.

   **Ruling:** replace the pipe with a re-readable, memory-only handle. Use POSIX shared memory: the parent `shm_open`s a random, unguessable name with `O_CREAT|O_EXCL|O_RDWR` and mode 0600, `ftruncate`s it, writes `postquay-session-v1:<capability>\n` through `mmap`, reopens the same name `O_RDONLY`, `shm_unlink`s the name immediately (so no name persists), closes the read-write descriptor and hands only the read-only descriptor to the child on fd 3 with `FD_CLOEXEC` cleared in `pre_exec`. macOS `read_handle` checks the descriptor with `fstat` (regular shared-memory object, size within bounds), maps it read-only, reads from offset 0 and unmaps, so any number of commands can read it. On every error path the name is unlinked and descriptors are closed. If `shm_open` is unavailable the launch fails closed. The capability still never appears in argv, environment, logs, files or snapshots. State the remaining difference from Linux (not sealed, but read-only and unnamed) in docs/native-macos.md and docs/agents.md.

   **Tests:** a `cfg(target_os = "macos")` test in tests/native_macos.rs launches a session whose program runs `postquay agent context` twice and a send, and asserts all three succeed; a unit test proves `read_handle` returns the same capability on repeated calls. Keep the Linux memfd path byte-for-byte unchanged. Add the two-command check to the docs/native-macos.md runbook as well.

Verdict: changes requested
