# F-013 working review, pass 1

Reviewed the IPC extraction and native transports over 91e68c7. Linux service tests exercise long and Unicode paths, stale endpoints and S01 exchange. macOS ARM64 static Clippy passed. Windows x64 cross-check initially exposed Windows bindings and warning failures. Recheck both with LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target TARGET -- -D warnings. This skips bundled C compilation and does not exercise either OS.

## Required changes

- High, src/ipc/windows.rs lines 136 and 317. A missing pipe returns INVALID_HANDLE_VALUE. Handle that sentinel for both open and creation and preserve the OS error before releasing descriptors. Check [CreateFileW](https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-createfilew).
- High, src/ipc/windows.rs lines 28, 72–92. Disconnecting immediately after writing can discard an unread response. Use bounded acknowledgement or another reliable completion mechanism. A rejected peer leaves no pending instance. Replenish it before retry and keep serving after a client goes away. See [DisconnectNamedPipe](https://learn.microsoft.com/en-us/windows/win32/api/namedpipeapi/nf-namedpipeapi-disconnectnamedpipe).
- High, src/ipc/windows.rs lines 572, 637 and 681. On timeouts drain outstanding operations before dropping OVERLAPPED, buffers or event handles. Check [cancellation guidance](https://learn.microsoft.com/en-us/windows/win32/fileio/canceling-pending-i-o-operations).
- High, src/ipc/windows.rs lines 182, 350–365. Supply the required output flag for [GetSecurityDescriptorDacl](https://learn.microsoft.com/en-us/windows/win32/api/securitybaseapi/nf-securitybaseapi-getsecuritydescriptordacl). Create private state with an inheritable directory ACL for the journal and sidecars. Preserve valid existing directories.
- Medium, src/ipc/unix.rs line 164. Verify the existing long-path fallback directory on client use too. Missing is an offline service. Refuse nonprivate and symlink directories.
- Medium, tests/cli.rs line 150. Update non-Unix unavailable assertions for the Windows implementation. Exercise long Windows paths and rejection through the production peer comparison. Include cross-platform restart and repeated status tests.

Native macOS and Windows peer and lifecycle results are pending. Do not claim completion from cross-checks.

Verdict: changes requested
