# F-011 working review, pass 1

Reviewed the working changes over 86f3c82 including src/bindings.rs, src/cli.rs, tests/service.rs and documentation.

Linux process tests exercised two Git worktrees, symlink replay with stable binding ID, tie rejection, inaccessible and relative paths and independent nested switches after restart. Checked service routing, docs, schema comment and disposable CLI state. F-012 exercises actual delivery.

Linux, python3 scripts/verify.py passed. No outstanding findings within scope. Reject inaccessible roots. No launcher capabilities until F-015. macOS and Windows untested.

Verdict: clean
