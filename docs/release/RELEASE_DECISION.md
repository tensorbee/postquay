# Postquay release decision (S11)

**Decision:** `conditional`
**Sprint:** S11
**Candidate version:** `0.1.0`
**Date:** 2026-12-26
**Shipping:** false
**Tag:** none
**Publish:** none
**Deploy:** none

**Since this record:** the server schema is now 39 and the local journal schema 33 (see [system.md](../system.md)). The numbers below are those of the candidate that was checked on the date above.

This record is the release decision, kept separate from shipping. It does not claim that a release was shipped. It records that the S11 candidate is conditionally acceptable on the evidence available locally, and that the operator decides shipping only after the external conditions below are recorded.

The decision follows S11-R10: the release decision is `conditional` with `shipping:false`, no tag, publish or deploy; the version stays `0.1.0`; the guide has no images; and there is one Windows-not-supported statement.

## Evidence

- [RELEASE_CANDIDATE.md](RELEASE_CANDIDATE.md) records the support matrix, residual risks, upgrade notes, migration gate, release verification checklist and reproduction results.
- Linux x86-64 is passed locally by the guide test, the fresh-deployment reproduction, the F-062 exit drill, the installer, self-update, doctor and release verification suites.
- The local journal stays at schema 19 and the server stays at schema 015. F-060 adds no migration (S11-R2).
- The guide at [docs/guide/index.html](../guide/index.html) is self-contained, offline and printable, and `tests/guide.rs` proves every copyable command matches the real CLI verb path and flags.
- No tag, release upload, deployment, DNS change, real key, notarisation or live host was produced by this sprint (S11-O3).

## External gaps

| Gap | Owner | Why it blocks unconditional approval |
|---|---|---|
| S5-O1: live DigitalOcean pilot | Operator | TLS, private listeners, restart, WebSocket reconnect, replacement-host restore and the full-disk guard are unverified on a real Droplet. |
| S9-O1: live coding hosts | Operator | Codex, Claude Code, Antigravity, OpenCode and OMP were not launched; no model credits were spent. |
| S10-O1: real legacy layout | Operator | The Desktop/comms protocol is an assumption; the real share must be inventoried by the operator. |
| S11-O3: key ceremony and URL | Operator | The production signing key, stable HTTPS URL and DNS ownership are not done. |
| S11-O4: macOS CI | Operator/CI | Apple silicon local verification passed on 2026-12-31; Intel macOS, the `macos-native` CI job, `launchctl` reboot login, second-account isolation and remote HTTPS server testing remain pending. |
| S11-O1: Windows | Operator/F-065 | Windows x64/arm64 is deferred and is not a supported target. |

## Conditions

Approval for shipping becomes possible only when all of the following are recorded:

1. The `macos-native` CI job passes on `macos-15-intel` and `macos-15`, or the operator records the equivalent native macOS run on both architectures (Apple silicon local passed 2026-12-31; Intel, CI, reboot login and remote HTTPS remain pending under S11-O4).
2. The production key ceremony is completed and the pinned trust store is updated by a signed rotation; no private key is committed (S11-O3).
3. Withdrawn by the operator on 2026-12-26: Apple signing and notarisation are not required, because installs go through `curl` (see [publishing](../publishing.md)).
4. The stable HTTPS URL and DNS ownership are verified, and the installer is exercised from that URL with the production trust key (S11-O3).
5. The live DigitalOcean pilot and the live coding-host pilot are recorded by the operator (S5-O1, S9-O1).
6. The operator records the real legacy-share inventory and accepts or replaces the assumed v1 layout (S10-O1).
7. The release verification checklist is re-run against the shipping artefacts and every row is `passed` or explicitly accepted as an operator gap.

Until those conditions are met, the candidate remains conditional. This decision does not create a tag, publish a release, deploy infrastructure or contact a real release host.
