# F-096 working review, pass 2

Reviewed the trim, purge and backup boundaries. Retirement and deletion triggers remove index entries in the source transaction. Retiring a pinned decision's source also removes its index entry. Export uses a read snapshot, escapes content through inert Markdown blocks and refuses oversized results without returning a partial document.

The focused process suites passed. They verified removal after trim, absence in both the original purged database and a restore of a pre-purge backup with an independent deletion log, and index backfill after an old-schema restore. Real CLI runs verified a decision's source link, Markdown export and search of handoff and lease history.

The first full gate caught extra trim work from FTS5's positional index. The column-level index retains secure deletion and supports the literal term queries. The trim regression test compares otherwise identical workloads with and without index maintenance, preserves the pre-index budget and checks that unrelated history does not magnify the new cost. The focused cost test passed.

Verdict: clean
