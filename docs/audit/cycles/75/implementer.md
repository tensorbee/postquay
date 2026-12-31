# Cycle 75 implementer follow-up

The independent clean-round count remains 0 of 2.

The daemon processes lease expiry in bounded pages after readiness and rechecks an individual lease before an authorised command or recovery renewal uses it. Interrupted effects are still marked uncertain before readiness so they cannot be replayed by a new claim. The focused tests cover the page boundary, clock-skew handling, effect promotion and channel detach.
