# F-008 working review, pass 1

Reviewed the working diff over b30da4b including the CLI and domain modules, tests, dependency additions and demo instructions. The demo is isolated behind an explicit command and the existing keyboard loop is intact.

Medium, src/domain.rs lines 58 and 66. Running postquay agent sample_marker --json echoes the supplied marker in the description. Unknown input may contain sensitive content. Use constant descriptions and test top-level and agent errors with and without --json. Retest before completion.

Verdict: changes requested
