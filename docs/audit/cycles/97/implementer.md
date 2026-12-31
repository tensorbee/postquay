# Cycle 97 implementer follow-up

The main guide wraps cells and reduces cell padding in its task-memory table at narrow widths. The operator guide wraps narrow prose and places the support matrix in a labelled, keyboard-scrollable region. Print mode expands the region and wraps cell text.

Both revised guides fit the page at 320 and 1,440 pixels in offline Chromium. The keyboard moved the support matrix without scrolling the page. Print mode made the full table visible. Whole-page axe checks passed at both sizes.

All 15 deployment tests and all six guide tests passed from a checkout with the reflow changes.
