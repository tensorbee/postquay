# F-015 working review, pass 1

Reviewed the working changes over 189f87f. Scope includes session issuance, inherited handles, CLI routes, binding validation and the updated lifecycle and exchange tests.

High, src/session.rs near 245. Linux memfd creation needs MFD_ALLOW_SEALING for F_ADD_SEALS. Verify the handle is sealed and identifies a session before reading, without reading arbitrary unrelated fd 3. Test repeated calls with the same inherited handle.

High, src/cli.rs session_launch and src/bindings.rs binding_context. A binding can launch a tool in a different project. Check the launch working directory is inside the selected canonical root and respects the deepest registered root, including stopped nested roots, or explicitly launch in the approved root. Do not lose S01 nested isolation or change identity when an agent later changes cwd. Keep explicit disambiguation in one checkout.

Medium, src/service.rs around 758. Reject malformed TTL instead of silently granting the default. Reject unapproved agent fields. Test missing grants, stale generation, lost membership, expired grants, revocation and old grants after restart. No actual capability values in test diagnostics.

Verdict: changes requested
