# Cycle 85 implementer follow-up

Local trim checks which selected cache paths still have references after its row transactions. A file stays cached if an untouched attachment in the same selected thread still references it. A partial trim checks the same set of candidate paths together.

Strict Clippy and all 67 retention unit tests passed. The exact Linux CLI ran all six local trim integration tests successfully. The independent clean-round count remains 0 of 2.
