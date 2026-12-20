# F-009 working review, pass 2

Reviewed the revised journal validation over a8811ae. Linux verification passed with nine journal tests. The checks now precede WAL configuration.

High, src/journal.rs line 142. In a disposable database with CREATE TABLE sqliteData(x) and default application ID, the nonempty query returned zero. SQL LIKE treats the underscore as a wildcard. Count every object when deciding whether the file is blank and test without setting application_id.

Verdict: changes requested
