# F-095 working review, pass 2

Reviewed cleanup against existing lease and job writers. Branch registration and handover update the lease row and invalidate stale paths through the schema 46 trigger. Job completion and explicit empty reports clear the corresponding role's paths. The overlap query requires a current matching epoch, live heartbeat, project membership and device grant.

The process fixture verified automatic clearance after a Git branch change and re-registration, job finish, explicit clear and role handover. A stale workspace could not publish another report. CLI and MCP returned identical overlap data for the same report.

Verdict: clean
