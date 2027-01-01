# HZR 0.13.2

Busy workspaces could lose command execution for up to an hour after 1,000
recent results, even with ample space left. HZR now accepts bursts up to
4,096 live records within the 128 MiB result budget. Expired results remain
eligible for background compaction. Long-lived replay receipts have their
own 256 MiB budget and no longer consume the result allowance.

The one-hour grace period, pending approvals, active jobs and operation ID
bindings are preserved. No configuration change or data migration is needed.
If either live limit is reached, the capacity error now reports both limits
and current usage. Wait for room before starting a new operation.

## Upgrade

Run `hzr update` and check `hzr daemon status --json` for version
`0.13.2`. Never delete replay receipts to free space.
