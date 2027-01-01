# F-090 working review, pass 1

Reviewed the working diff on 8c8fb10 for database boundaries. Migration 042 adds decision rows with durable ordering, scoped operation receipts and one successor per predecessor. The server retains author and source provenance, and the immutability trigger refuses updates. Write transactions couple the supersession check and insertion. The loopback race committed one successor and returned a conflict to the other caller.

Verified that server sessions are scoped to their channel, project-wide decisions additionally require a live role fence, and listing uses current membership and retained source visibility. The channel and project views returned distinct rulings.

Verdict: clean
