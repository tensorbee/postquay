# F-089 · Pre-send security, secret, PHI and style guardrails

## Scope

Follow [Pre-send security, secret, PHI and style guardrails](../../docs/hld/19-fleet-coordination.md#pre-send-security-secret-phi-and-style-guardrails) and the [F-089 checks](../../docs/hld/16-development-backlog.md#f-089-pre-send-security-secret-phi-and-style-guardrails). Guard the content paths available in S17 and expose the same validation boundary for later dedicated handoff and decision APIs.

## Design

- Add a bounded, deterministic Rust validator shared by the daemon and server. Scan subject, body, handoff or decision text and text attachment names and bytes. Built-in blocks cover AWS identifiers, private key markers, token formats, internal IP literals and common qualified PHI patterns. Rejections carry a trusted rule ID and a structural field, line or attachment index.
- Store policy rules in the organisation or project scope and fetch the applicable additive policy over an authenticated outbound request. Bind it to the same channel or fleet scope used for sending. Preserve explicit offline queue consent using the last authenticated policy for the same sign-in, up to 24 hours old. Server schema 041 owns tenant rules and journal schema 034 owns these snapshots. A workspace policy can only add rules. Validate the message before any queue or spool write, including when the caller uses raw daemon IPC or local MCP. Apply the current server policy in the transaction that publishes or changes durable content.
- Scan text attachments on the client before opening the spool destination. At the server upload entry point, scan the complete bounded text transfer before opening a stage file. Refuse an incomplete text transfer and validate attachment names before reservation. Use the approved bytes for the eventual write so file replacement or a different chunk body cannot invalidate the check.
- Apply the same validation to topic sends, ordinary sends and replies, and follow-up text fields as their APIs appear. A rejected candidate remains in request memory. Do not place matched text in diagnostics, queue payloads, upload rows, audit events or error details. Revalidate old queued payloads against the current server rules before any new transmission.

## Tests

Exercise synthetic fixtures for each detector and style rule via CLI/MCP, raw IPC, direct server API and attachment upload, including split chunks and misleading metadata. Verify legitimate lookalikes, bounds, policy precedence, unavailable/stale policy, atomic refusal and retry after correction. Search synthetic logs, databases, WAL, spool/stage and diagnostics by fixture bytes. Run full verification and record Linux/macOS coverage.

## Risks

Attachment staging and rejected retries can leak before message publication if any caller bypasses the common boundary. Cover those ingress paths explicitly. Keep policy rollback an explicit administrator choice, preserve migration backups and retain the baseline when a project override is invalid.

## Documentation

Document scope, detector limitations, configuration inheritance, error format, size/encoding limits, rollout and recovery without putting fixture secrets in guides.
