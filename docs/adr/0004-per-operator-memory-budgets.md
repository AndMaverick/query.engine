# ADR 0004: Per operator memory budgets with spill to temporary files

Status: accepted. Evidence: tests/spill.rs, differential harness large scale runs.

## Context
A first version used one budget per query. Under load the first buffering operator consumed the
whole budget and the others starved (found by the differential harness in Round II).

## Decision
Every query has a memory budget (`memory_limit`). Each buffering operator receives a share as a
child tracker. When the share is exhausted the operator spills sorted runs (sort), partitions
(hash aggregate, hash join, distinct, set operations) or blocks (nested loop) to files in a
per-query directory, and merges or repartitions recursively. The directory is removed when the
result set is dropped.

## Consequences
* Queries complete under tiny budgets with results identical to the unconstrained run
  (tests/spill.rs compares them for every buffering operator).
* The accounting is an estimate of row sizes, not a hard allocator limit. The tests assert
  that measured peaks stay within 3x the configured budget; they do not claim an exact bound.
* Three structures are not spillable: one window partition, an IN-subquery result, and the
  sets of a DISTINCT aggregate. The first two fail with a RESOURCE error; the third can exceed
  its budget. See docs/LIMITATIONS.md.
