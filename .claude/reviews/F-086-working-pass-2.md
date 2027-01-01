# F-086 working review, pass 2

Reviewed the F-086 working diff on 1da65fa for migrations, durability and recovery. Server schema 38 backfills implicit projects without changing channel identifiers. The upgrade fixture proved an implicit project follows its channel through deletion. Concurrent device registration produced one winning lease and one conflict. The backup and restore test recovered that same lease, machine, epoch and verbatim resume command. The older backup and journal migration tests passed after their fixtures were aligned with schemas 38 and 33.

The daemon scopes its cache to a project and sign-in and drops it on loss of that sign-in. The restart fixture proved a fresh read after server and daemon restarts, then recovered the same timestamped stale view with the server stopped. The lease mutation still requires an outbound server call.

Verdict: clean
