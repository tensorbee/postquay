# F-010 working review, pass 1

Reviewed the working delta over 27a620f. The process lock precedes socket cleanup and SQLite open. Worker tests cover duplicate start, stop, invalid frames and restart. The sandbox blocks Unix sockets, so verification needs the host environment.

High, src/service.rs lines 322–353. A status response with the wrong version or request ID and ok set to true still reports success. Validate both fields and the response shape before forwarding.

Medium, src/service.rs lines 127–160 and 242. A relative XDG_STATE_HOME or HOME selects a directory inside the current checkout. Require absolute paths and create private directories with owner-only permissions from creation. Refuse symlink lock and journal files.

Low, README.md lines 7 and 78, docs/system.md and src/domain.rs still describe the daemon as absent. Update these, keep service errors sanitized and ensure Windows builds do not report dead journal code under strict Clippy.

Verdict: changes requested
