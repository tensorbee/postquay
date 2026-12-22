# F-022 working review, pass 4 (coordinator)

Reviewer: Claude (coordinator). Reviewed: uncommitted working tree on sprint/s03 over 6e95014 after DeepSeek pass 3 (new src/workers.rs, deferred remote IPC in src/service.rs, `unsafe impl Send` for the Windows `Connection`).

## Scope

The pass-2 findings, the worker architecture, the deferred-reply path, and the Windows send safety.

## Pass-2 findings

- High (network I/O on the service thread): fixed. One worker per signed-in profile; workers never open the journal; the accept thread only forwards connections; reconcile runs after the ready line; `catch_unwind` contains worker panics. Tests `daemon_ready_with_black_hole_origin`, the local-responsiveness tests and `worker_panic_pauses_only_its_profile` cover it.
- Low (wrong counts): fixed; 434 passed, matching my run.
- Windows `unsafe impl Send for Connection`: sound. The struct holds only the pipe handle and a flag, overlapped events are created per call, and only the service thread does I/O after the hand-off.

## New finding

### Medium: the CLI gives up on a remote command after 2 s, while the daemon keeps working for up to 75 s

- The daemon defers remote create and join for up to `WORKER_RESULT_TIMEOUT` (75 s), but the client connection keeps `ipc::IO_TIMEOUT` (2 s) as its read timeout (src/ipc/unix.rs `connect`, src/ipc/windows.rs `overlapped_read`). The test comment in `local_responsiveness` acknowledges this ("the client gives up after the 2 s IPC timeout").
- Result: any remote create or join that takes more than 2 s (TLS setup plus a token refresh against a real droplet can) reports an I/O timeout to the user, while the worker then completes the operation and the journal row becomes active. The command looks failed but succeeded. For join, the user may re-run it with an invitation that is already used.

Required:
1. Commands the daemon may defer (remote channel create and join, and any other remote command answered by a worker) wait on the client side for longer than `WORKER_RESULT_TIMEOUT`, for example 80 s. Local commands keep the 2 s budget. Add a portable per-connection read-timeout setter on both IPC backends (unix: `set_read_timeout`; Windows: a timeout field that `overlapped_read` uses instead of the constant).
2. If the client still times out, the message tells the user the operation may complete in the background and how to check (for example `postquay channels`), not a bare I/O error.
3. Tests: a remote create against an injected API that answers after 3 s reaches the CLI as success; a local `status` keeps the 2 s budget. Windows is compile-checked with the cross-target clippy.

## Evidence

`cargo fmt --check` pass; `cargo clippy --locked --all-targets -- -D warnings` pass; `cargo test --locked` 434 passed, 0 failed; `python3 scripts/verify.py` exit 0.

Verdict: changes requested
