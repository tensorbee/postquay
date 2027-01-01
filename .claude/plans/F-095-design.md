# F-095 · Touched-file sync registry and overlap warnings

## Scope

Follow [the touched-file registry](../../docs/hld/19-fleet-coordination.md#multi-repo-coordination-registries-and-searchable-audit-trail) and the [F-095 checks](../../docs/hld/16-development-backlog.md#f-095-touched-file-sync-registry-and-overlap-warnings).

## Design

Add an additive per-project registry keyed by repository, role, lease epoch and relative path. Each checked report atomically replaces that role's active set and returns exact overlaps on the same repository from other live roles. Derive the repository and fence from the binding. Carry branch names as context. Empty or completed reports clear the set, and readers exclude released or superseded holders. Derive changed paths from local Git only when requested and require safe relative paths. Reuse the S18 sync-check CLI and MCP contract.

## Tests

Use three disposable roles in two repositories with overlap and non-overlap fixtures. Check identical results through CLI and MCP and clearance after role and branch transitions. Refuse stale fences and paths that escape a checkout.

## Risks

Worktree aliases and case handling vary by filesystem. Preserve exact repository-relative Git path spelling, normalise separators and prohibit ambiguous traversal components.

## Documentation

Explain overlap semantics and when registration clears.
