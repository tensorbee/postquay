# F-032 working review, pass 4 (integrator final)

Checked the pass 3 fixes against pass 2 in the code.

1. **Medium, fixed.** `uploads::apply_sweep` re-reads `active_leases` at the plan timestamp immediately before unlinking and skips all blob deletion when any lease is unexpired (an unparseable timestamp fails closed). Test `a_lease_acquired_after_the_sweep_plan_still_preserves_the_blob` covers a lease created between plan and apply. The "sub-millisecond residual race" pass 3 records does not exist: `backup create` writes its lease before the online snapshot, so a lease the re-read misses was written after the re-read, which is after the plan commit, so that snapshot no longer references the reclaimed blob. Lease-before-snapshot ordering is the invariant; it holds in `create`.
2. **Low, fixed.** Every recorded `create_set` failure removes the partial set (`remove_partial_set`); test `a_failed_create_removes_the_partial_set`. `deploy/README.md` and `docs/digitalocean.md` require a local owner-only `--output` and say a set without `manifest.json` is incomplete and may be deleted.
3. **Nit, fixed.** The `backup_source_corrupt` description now covers missing data.

Checks I ran: `python3 scripts/verify.py` exit 0, 880 passed 0 failed; cross Clippy for x86_64-pc-windows-gnu and aarch64-apple-darwin clean.

Residual: S5-O1 live off-host restore is operator-run (external gap); real `age` is operator-run; native macOS/Windows evidence is F-065.

Verdict: clean
