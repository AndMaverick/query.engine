# ADR 0005: Snapshot isolation, stale snapshot writes fail

Status: accepted. Evidence: tests/concurrency.rs.

## Decision
`BEGIN` takes a read snapshot. The first modifying statement acquires the writer gate; if the
database has advanced since the snapshot, the statement fails with a `TXN` error and the
application retries. Reads inside a transaction are repeatable.

## Alternatives considered
* Silently re-reading the latest state (read committed): would allow lost updates inside
  read-modify-write transactions.
* Serializable isolation via predicate locks or validation: more machinery than the single
  writer design needs; with one writer at a time, write skew between two transactions that
  both read and then write is still prevented because the second writer's snapshot is stale.
  Read-only snapshots are not validated, which is the usual snapshot isolation behaviour.

## Consequences
* Transactions that read then write must be written with a retry loop (the bank transfer test
  shows the pattern and counts the retries).
* A connection holding the writer (open write transaction) blocks every other writer. The
  server bounds this with an idle transaction timeout (default 60 s), and `statement_timeout`
  bounds how long a statement waits for the writer.
