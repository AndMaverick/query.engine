# Architecture decision records

These records describe decisions that are visible in the implemented system. The decisions were
taken while the software was being built; the records themselves were written afterwards, in
Round III, from the code and the test evidence. Each record states the context, the decision,
the alternatives that were considered and the consequences, including the costs.

| ADR | Decision |
| --- | --- |
| [0001](0001-wal-single-writer-snapshots.md) | Write-ahead log of full page images, one writer, snapshot readers |
| [0002](0002-own-storage-engine.md) | Own pager and B+tree instead of embedding an existing engine |
| [0003](0003-batches-and-pull-operators.md) | Column-major batches and pull based operators |
| [0004](0004-per-operator-memory-budgets.md) | Per operator memory budgets with spill to temporary files |
| [0005](0005-snapshot-isolation-first-writer-wins.md) | Snapshot isolation, stale snapshot writes fail |
| [0006](0006-json-lines-protocol-std-threads.md) | Line delimited JSON protocol on std threads, no async runtime |
| [0007](0007-challenge-response-auth.md) | Shared token challenge response authentication, no built-in TLS |
| [0008](0008-sqlite-differential-testing.md) | SQLite as the correctness oracle for differential testing |
| [0009](0009-minimal-dependencies.md) | Four runtime dependencies |
