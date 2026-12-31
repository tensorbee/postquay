# F-089 · Pre-send security, secret, PHI and style guardrails

## Scope

Follow [Pre-send security, secret, PHI and style guardrails](../../docs/hld/19-fleet-coordination.md#pre-send-security-secret-phi-and-style-guardrails) and the [F-089 checks](../../docs/hld/16-development-backlog.md#f-089-pre-send-security-secret-phi-and-style-guardrails). Guard the content paths available in S17 and expose the same validation boundary for later dedicated handoff and decision APIs.

## Design

- Add one bounded deterministic Rust validator for subjects, body, notes, decisions and text attachments. Use built-in detector groups for AWS access keys, account IDs/ARNs, private-key markers, tokens, configured private networks and representative clinical/PHI patterns. Return only trusted rule IDs and structural locations such as body line or attachment index. Bound input length, regex compilation and rule counts. Treat configuration as privileged and version it.
- Compose enabled built-ins, org baseline, project rules and workspace constraints additively. Sync scoped policy through authenticated outbound requests. Require a current policy before remote queue/send and revalidate on replay. Reject when the daemon cannot establish the required policy. Apply local constraints to local-only sends. Recheck server-side under the applicable policy version before committing a write.
- Trace CLI, local MCP and raw daemon IPC through the shared egress boundary before journal/outbox/spool writes. Trace direct HTTP/Web write and upload paths through the server boundary. For text attachments buffer within a documented limit, scan the complete bytes before any persistent write, and reject incomplete or unsupported text framing. Sniff content rather than trusting extension or MIME alone. Keep validated bytes bound to publication to prevent a file replacement bypass.
- Ensure errors, structured tracing, receipts, caches and diagnostics cannot copy rejected content, rule regexes, filenames or values. Return `content_policy_rejected` with the rule ID and field/line/index. Preserve original-message operation deduplication for already accepted requests. Fence future retries if policy tightened.

## Tests

Exercise synthetic fixtures for each detector and style rule via CLI/MCP, raw IPC, direct server API and attachment upload, including split chunks and misleading metadata. Verify legitimate lookalikes, bounds, policy precedence, unavailable/stale policy, atomic refusal and retry after correction. Search synthetic logs, databases, WAL, spool/stage and diagnostics by fixture bytes. Run full verification and record Linux/macOS coverage.

## Risks

Attachment staging and rejected retries can leak before message publication if any caller bypasses the common boundary. Cover those ingress paths explicitly. Keep policy rollback an explicit administrator choice, preserve migration backups and retain the baseline when a project override is invalid.

## Documentation

Document scope, detector limitations, configuration inheritance, error format, size/encoding limits, rollout and recovery without putting fixture secrets in guides.
