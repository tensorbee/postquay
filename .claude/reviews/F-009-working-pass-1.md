# F-009 working review, pass 1

Reviewed the working changes over a8811ae. The Linux gate passed including migration, rollback, foreign key and deduplication checks.

High, src/journal.rs lines 55–67. Opening an unrelated SQLite file containing a table named unrelated at user_version 0 changes its journal mode, installs seven tables and stamps it as Postquay. The design permits blank databases only. Refuse nonempty unversioned databases, negative versions and incomplete version 1 journals before changing their settings. Add a regression proving that unrelated data and metadata survive.

Verdict: changes requested
