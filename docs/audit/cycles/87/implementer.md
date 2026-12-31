# Cycle 87 implementer follow-up

Postquay backup restore writes a new server publication marker with the restored data. The client records the authenticated marker before attempting to publish a local task. A retry with an older marker fails after authorisation and before writing task events. This covers a restore where channel history cannot reveal the loss of an earlier task share. Ordinary messaging does not need the marker.

The focused unit check verified that a queued share cannot replace its recorded marker. The backup unit verified that a restore creates a new marker. The server messaging and onboarding suites passed in a pinned Linux build. The combined gate includes a real backup and restore scenario for a publication committed after the restored backup. The independent clean-round count remains 0 of 2.
