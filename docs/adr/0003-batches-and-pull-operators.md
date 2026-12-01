# ADR 0003: Column-major batches and pull based operators

Status: accepted, implemented in `src/batch.rs`, `src/exec/`, `src/plan/eval.rs`.

## Decision
Operators implement `next() -> Option<Batch>` where a batch is up to 1024 rows stored column by
column. Expressions are evaluated per column by a vectorised interpreter. A scalar row
interpreter also exists and the unit tests assert that both produce identical results.

## Alternatives considered
Row at a time (Volcano) execution is simpler but pays an interpretive call per row. Push based
pipelines compile better but make spilling and early termination (LIMIT, timeouts) harder.

## Consequences
* Per-call overhead is amortised over the batch; LIMIT and timeouts work naturally because the
  consumer controls the pace.
* Two evaluators must stay in agreement; this is tested (unit tests and the differential
  harness, which also runs a tiny batch size configuration).
* No parallel query execution: a query runs on one thread. This is a recorded limitation.
