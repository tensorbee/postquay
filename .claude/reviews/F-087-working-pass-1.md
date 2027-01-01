# F-087 working review, pass 1

Reviewed the F-087 working diff on e7c5dc0 for handover authorization and continuity. The writer checks the expected epoch and records the replacement device and operation receipt in the same transaction. A replay with the same operation and expected epoch returns the original receipt. The new device inherits the role's acknowledged sequence. Project, role, device and restore identity all constrain the fleet capability.

The Linux drill used two disposable device sign-ins and an independent spoke. The old active waiter returned `lease_revoked` with exit 13. The new home observed the next message from the saved cursor and did not receive it after acknowledgement. Retrying the handover returned the same epoch. The final drill also checked a role-bound operation through a live approved agent session.

Verdict: clean
