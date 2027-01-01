# F-085 working review, pass 2

Reviewed the approved Antigravity route on the F-085 working diff against 2bdc1b4. `here` saves the workspace settings and selects the ACP launch command. The adapter reads the daemon's bound root, supplies only the managed Postquay command and refuses a cwd outside that root. Other configured MCP servers pass through. A conflicting or duplicate Postquay entry is refused. The managed executable path follows the existing installation's current link.

The synthetic ACP test invoked the real CLI, SDK protocol input and local daemon. Its child closed inherited descriptors when starting the injected MCP command. The local launcher authorized the descendant and the MCP tool list was returned. A second workspace was refused. The prototype file-only approach from pass 1 is replaced by the ACP route. No per-user Antigravity MCP settings are changed.

Linux strict Clippy passed after the adapter and safety checks. The final integration gate is recorded in the third pass.

Verdict: clean
