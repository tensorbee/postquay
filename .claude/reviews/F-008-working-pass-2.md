# F-008 working review, pass 1

Reviewed the working changes over b30da4b including src/main.rs, src/cli.rs, src/domain.rs, tests/cli.rs and documentation.

All 12 preview tests, two envelope tests and eight CLI tests passed. Replayed the first review finding and verified constant error descriptions for unknown commands and agent input with or without --json. Only demo reaches App initialization.

Linux, python3 scripts/verify.py passed. No outstanding findings within scope. Old implicit demo invocations must use demo. No daemon yet. macOS and Windows untested.

Verdict: clean
