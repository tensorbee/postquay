# F-099 working review, pass 1

Working diff fingerprint: `9dbde84240360c7893eeb3bc377c64b141b1e96b33e9bf4e9800e9058616186a`.

Reviewed opt-in configuration, transport scope and credential handling. The configuration selects a tenant, fleet project, repository, active human sender and role or topic. The source revalidates the fleet channel and sender at commit time. The HTTP client uses the configured origin, bounded time and response size, and disabled redirects. A signed webhook verifies one signature over the received bytes before parsing and checks the repository scope. The secret reader verifies regular files, owner-only permissions and symbolic-link refusal on Linux.

The local process fixture refused tampered and wrong-repository webhook requests. Webhook, response and durable database checks used synthetic credentials. Those markers were absent from server logs, responses and persisted rows, including when the provider returned them in ignored fields.

Verdict: clean
