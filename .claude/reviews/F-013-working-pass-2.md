# F-013 working review, pass 2

Reviewed updated diff over 91e68c7. Windows x64 and macOS ARM64 all-target Clippy passed with LIBSQLITE3_SYS_USE_PKG_CONFIG=1. Traced invalid handle checks, ACL output flags and inheritance, cancellation completion, read acknowledgement, listener replacement, peer identity checks and Unix client fallback checks. The first review's transport fixes are present.

High, src/ipc/unix.rs around 315–352 and src/ipc/windows.rs around 864. Tests recursively delete predictable paths before setup. A parallel test or previous run may own those paths. Use unique UUID-based locations and exclusive creation, remove only fixtures created by this run. Make the long state test in tests/service.rs unique too.

Medium, src/ipc/windows.rs around 225. Creating a state directory then changing its ACL permits an interval of inherited permissions and may reset an existing concurrent creator's ACL. Use Windows directory creation with a private security descriptor and verify an already-existing directory without modifying it. Keep test paths disposable. Ensure the pipe client uses message read mode, with complete response and size checks.

Medium, docs/agents.md opening and README platform evidence. Distinguish native tests from static checks, and remove any suggestion that real denied-peer results are already recorded. Supply a practical native acceptance procedure with disposable state and no live channels.

The native evidence gap remains. A unit comparison against a different ID does not demonstrate a real cross-account connection. macOS and Windows require native hosts.

Verdict: changes requested
