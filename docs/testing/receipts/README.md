# Archived receipts

Long receipts whose raw artifacts live under the (gitignored) `artifacts/` tree are archived here
as committed records: the exact command, the fixture's gate lines, the host and software versions,
and the SHA-256 of the raw log. A receipt in this directory is the durable evidence for the claim
that cites it, and where the raw output is small enough to commit it ships beside the receipt so the
recorded hash can be checked from the repository alone; anything not archived here is, by policy,
treated as unverified.

| Receipt | Claim it evidences |
| --- | --- |
| [`soak-7200.md`](soak-7200.md) + [`soak-7200.out.gz`](soak-7200.out.gz) | the M5 multi-hour soak: a 2-hour `test_m5_soak` run, 26.77 M iterations, **0.57 MiB** growth against a 64 MiB bound, no device removal, clean exit — reproducible (a second run measured 0.50 MiB) |
