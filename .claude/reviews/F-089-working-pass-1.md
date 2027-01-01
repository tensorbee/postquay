# F-089 working review, pass 1

Reviewed the F-089 working diff based on cb94ad9 against the tenant and storage boundaries. The original settings-table approach failed the loopback policy update because that table accepts only the public origin. Server migration 041 now gives organisation and project rules separate foreign-key scopes. The previous migrations stay intact. Policy writes require a human organisation administrator or a project owner.

Reviewed the workstation journal migration and retry path. Journal schema 034 records the last authenticated channel policy with its sign-in and verification time. The sign-in trigger removes stale snapshots on sign-out, reauthentication or a credential reference change. Online sends fetch policy first. Offline queue consent can use a recent verified snapshot, and the worker rechecks current tenant rules before transmission.

Verdict: clean
