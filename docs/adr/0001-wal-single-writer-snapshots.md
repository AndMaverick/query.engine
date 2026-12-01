# ADR 0001: Write-ahead log of full page images, one writer, snapshot readers

Status: accepted, implemented in `src/storage/pager.rs`.

## Context
The engine needs atomic, durable commits, crash recovery, and readers that are never blocked by
the writer (analytical queries run for a long time).

## Decision
Commits append full 4 KiB page images to a write-ahead log and a commit marker, then fsync the
log. The page file changes only at a checkpoint. Readers pin a commit sequence number and read
pages through an in-memory WAL index at that number. One writer at a time, enforced by a gate.

## Alternatives considered
* Shadow paging / copy-on-write tree: simpler recovery, but every commit rewrites a path of the
  tree and the file grows without a reclamation step.
* Undo/redo log with in-place updates: smaller log records, but readers need locks or version
  chains and recovery needs an undo phase.
* Multiple writers with page level locking: more write concurrency, much more complexity, and
  the target workload is read heavy.

## Consequences
* Recovery is a forward scan of the log; torn tails are discarded and a damaged frame followed
  by a valid commit is reported as corruption (tests/crash.rs).
* Write amplification: a commit writes whole pages. Small commits cost 4 KiB per touched page.
* A long-lived reader defers checkpoints, so the WAL can grow while a reader is open.
* Write throughput is bounded by one fsync per commit and by the single writer
  (docs/BENCHMARKS.md records the measured numbers).
