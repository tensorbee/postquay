# F-087 working review, pass 3

Reviewed the final F-087 working diff on e7c5dc0 for the CLI, daemon, server scheduler, migration and recovery instructions. The local grant pins the server lease fence from the approved binding at launch. The wake path checks it through the existing profile worker. Role, coordinator and lock operations retain their scopes after handover and restore. The onboarding replay returns the existing receipt and installs the destination workspace using the returned epoch.

The complete `python3 scripts/verify.py` gate passed on Linux x86-64. It included 1,645 Rust unit tests, all process integration suites, the twelve onboarding tests, the standby and historical backup tests and 95 Web tests. The embedded build matched. Native macOS and Windows, QEMU reboot, Caddy and ShellCheck remain unverified.

Verdict: clean
