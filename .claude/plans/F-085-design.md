# F-085 · One-command server Docker/binary setup and harness onboarding

## Scope

Follow [Retiring the TUI and easy onboarding](../../docs/hld/19-fleet-coordination.md#retiring-the-tui-and-easy-onboarding) and the [F-085 checks](../../docs/hld/16-development-backlog.md#f-085-one-command-server-dockerbinary-setup-and-harness-onboarding). Deliver setup and project/role intent. Server lease registration depends on F-086.

## Design

- Route `serve --init` through `src/cli/server_admin.rs` and existing server config, directory checks and setup-link issuance. Create a restricted config without overwriting an existing one. Use loopback by default and an explicit public address behind TLS. Re-enter safely after a partial init and emit single-use link material only to the invoking operator.
- Build the same locked binary in `packaging/Dockerfile` for amd64/arm64. Provide `deploy/docker-compose.yml` with one volume for config and SQLite/files, loopback host publishing and a local health check. Keep the existing install-script path and external reverse-proxy support.
- Extend `src/cli/onboard.rs` so `here --project NAME --role NAME` validates the pair, adopts a matching binding and records explicitly supplied intent on the local checkout. Use the F-086 registration API once available. During F-085 report project/role metadata as local intent and require a real existing channel membership for any remote channel binding.
- Use existing harness descriptors in `src/skills.rs`, the local `agent mcp` entry point and scoped session machinery. Write project-specific config idempotently while preserving unrelated keys. Detect a supported harness from unambiguous local evidence or require `--harness`. Print actionable setup state for an offline server or failed configuration write. Keep agent and coordinator product skills separate.

The operator selected the Antigravity ACP adapter after local probing showed that the installed CLI reads per-user MCP configuration. The adapter supplies the managed Postquay stdio server to ACP requests for the approved workspace. It uses the existing local session launcher and its descendant authorization.

## Tests

Run disposable loopback init, restart, repeated setup and config validation. Validate Compose and Docker build when available using local inputs. Exercise Claude Code, Codex and Antigravity plus descriptors for the other supported harnesses through synthetic homes, repeated installs, existing configs and conflict cases. Prove normal single-repo `here` still works. Run the full gate on Linux and separately report macOS, Docker/architecture and actual harness coverage.

## Risks

Config and onboarding can fail after one file is written. Make file replacement atomic and reruns safe. Keep deployment and invite use synthetic. Recovery from a failed bootstrap uses existing setup against the same volume. Roll back by switching binaries while preserving the volume and the original project config.

## Documentation

Document binary and Compose quick starts, volume/backup paths, TLS, two-command onboarding and how to inspect existing config. Identify the F-086 activation point for leases.
