# Independent engineering review (Round IV)

Reviewer: independent of the original builder. Evidence only; every claim below was observed
by running the code or reading it.

## Scope and method
Starting point: commit `6bb56c7` (Round IV closeout). Focus areas: transaction isolation and
concurrent readers and writers; catalog cache correctness and any sibling cache keyed by a
counter that a checkpoint resets; SQLite differential testing with forced checkpoints and
reopen cycles; optimizer transformations around NULL, outer joins, empty aggregates,
DISTINCT, set operations, semi and anti joins and subqueries; spill correctness under tiny
memory budgets; WAL recovery and checkpoint interactions; `tools/measure.sh` and the
benchmark claims; documentation against implementation, including the network server.

Method: baseline run of `cargo test -j1` (103 Rust tests, all passing); read of the pager,
the transaction layer in `db.rs`, the server and the optimizer's null handling; hand written
adversarial corpora run against SQLite under seven planner and memory configurations (273
queries on NULL heavy data, 28 on null rejection of functions and outer joins, 24 on skewed
spilling joins, aggregates, windows and set operations at 10,000 rows); randomized B+tree
workloads with overflow values, deep trees and mass deletes through reopen cycles; every
suspected defect reproduced with a failing test before the change.

## Baseline commit
`6bb56c7`. Baseline suite: 103 Rust tests passing (24 unit, 79 integration).
After the review: 112 Rust tests (24 unit, 88 integration) plus 6 Python client tests inside the
network test, all passing with `cargo test -j1`; `cargo clippy --all-targets` has no warnings;
documentation link check ok.

## Confirmed defects
| Id | Severity | Cause and evidence |
| --- | --- | --- |
| R4-1 | medium | Recovery refused to open the database ("damaged but later commits exist") when a frame in the FINAL batch was damaged while later frames of the same batch, including its commit marker, were valid. That is what out of order write back of an unacknowledged commit looks like after power loss, not corruption, and the old rule made the database unopenable until an operator deleted the log (losing every commit still in it). Reproduced with a log whose last batch has one flipped middle frame. |
| R4-2 | medium | `COMMIT` while a result set from the same write transaction was still held returned an error AND left the connection outside the transaction (the transaction handle was dropped), so the retry reported "no transaction is active" and the work was lost. |
| R4-3 | medium | Server `memory_limit` ceiling was applied after a whole request, so a script `SET memory_limit='64gb'; <heavy statement>` ran with the raised limit. Reproduced with `PRAGMA settings` in the same script. |
| R4-4 | medium | Unauthenticated connections got the full idle timeout (600 s) and the full request line limit (16 MiB): 64 anonymous sockets could hold every connection slot for ten minutes, and trickled bytes defeated any deadline. |
| R4-5 | low | `tools/measure.sh`: an absolute `QE_MEASURE_OUT_DIR` made the benchmark output path invalid (`$PWD/$res`), failing the step; and `--quick` overwrote `bench/results/latest.json`, which the documentation describes as the full 500,000 row record. |
| R4-6 | low | A failed automatic checkpoint after a durable commit was returned as an error from `COMMIT` (the transaction had committed; a caller retry would duplicate it). Reproduced with an injected checkpoint failure. |
| R4-7 | low | docs/BENCHMARKS.md stated scan and aggregate throughput of "2 to 6 million rows per second" while its own recorded run shows 1.4 million (DISTINCT) to 6.3 million; DOSSIER stated 7.7 GB where the record says 7.8 GiB. |

No wrong query result was found in the optimizer, the executors, the spill paths or the
B+tree.

## Corrected defects
All corrected in this review; each regression test was run and seen to fail before the change.
| Id | Regression test |
| --- | --- |
| R4-1 | `tests/crash.rs` `reordered_write_back_of_the_last_unacknowledged_commit_is_a_torn_tail_not_corruption` (the existing `damage_before_a_later_commit_is_reported_as_corruption` still passes: damage followed by a later batch remains `CORRUPTION`) |
| R4-2 | `tests/review_round4.rs` `commit_with_an_open_result_set_does_not_destroy_the_transaction` |
| R4-3 | `tests/network.rs` `memory_ceiling_holds_inside_one_script_request` |
| R4-4 | `tests/network.rs` `unauthenticated_connections_are_cut_off_quickly_and_cheaply` (new `--auth-timeout`, default 10 s, and a 4096 byte pre-authentication line limit) |
| R4-5 | `tests/measure_script.rs` `a_quick_smoke_run_must_not_replace_the_full_size_latest_record` |
| R4-6 | `tests/review_round4.rs` `failed_automatic_checkpoint_does_not_fail_a_durable_commit` (counted as `checkpoint_failures` in `PRAGMA stats`) |
| R4-7 | documentation corrected |

## Areas attacked with no defect found
* Catalog cache: the key is (checkpoint epoch, sequence). No other cache is keyed by the
  sequence number; the buffer pool is keyed by WAL frame number and is cleared by every
  checkpoint, and a failed append never populates it. Stress test
  `frequent_checkpoints_tiny_pool_ddl_and_pinned_readers` (checkpoint after nearly every
  commit, 16 page pool, DDL churn, a thread forcing checkpoints, repeatable readers, bank
  invariant, unique automatic row ids, reopen and integrity check) passes repeatedly.
* Isolation: snapshot readers register before a checkpoint can run (the two take the state
  lock in a consistent order); the writer gate serialises checkpoints with commits; lock order
  has no cycle. Stale snapshot writes are rejected by comparing (epoch, sequence).
* Crash in the middle of a checkpoint: five reconstructed on disk states (half copied pages,
  torn pages, main file complete with the log intact, log truncated, log header only) all
  recover to the committed state (`crash_in_the_middle_of_a_checkpoint_recovers_the_committed_state`).
* Differential testing with reopen cycles: new `--persist` mode of `tests/diff/diff.py` runs
  the DML phase against a file database that is closed cleanly or SIGKILLed between small
  chunks, with `PRAGMA checkpoint` injected at random and uncommitted transactions killed
  with the process. 300 small seeds (about 25,000 statements) and 4 large seeds: 0 divergences.
* Spill: with 16 KB to 64 KB budgets every sort, hash aggregate, hash and merge join (inner,
  left, right, full, semi, anti, null aware) and window query that completed matched SQLite;
  those that cannot fit (heavy key skew, one window partition) fail with `RESOURCE`, never with
  a wrong answer, as documented.

## Register items not reached or only partly reached
This review stopped early on a usage limit. Not done:
* Coverage was NOT remeasured after the Round IV review changes (the figure in DOSSIER.md is
  from the closeout commit `6bb56c7`).
* The executors (`exec/join.rs`, `exec/agg.rs`, `exec/window.rs`, `exec/sort.rs`) and the cost
  model were read in the final acceptance review below; the rest of the planner and optimizer
  were not read line by line, and rest on the differential and adversarial runs listed above.
* Differential runs with `--persist` at large scale covered 4 seeds only; no run with more than
  one SIGKILL inside a single transaction chunk beyond the generated mix.
* The quick benchmark rerun for reproducibility was started but not evaluated against the
  recorded full run; no reproducibility comparison is claimed. Its raw record is
  `bench/results/measurement-20261202T050323Z.txt` (quick, 50,000 rows, shared machine).
* Auto-checkpoint failure handling (R4-6) is tested through an injected failure only.
* Idle server transactions pinning the log, and byte-size result limits, were reviewed in
  code but not load tested.

Follow-up after the review (not part of the independent review): coverage was remeasured at
`4fbe988` (lines 91.87 percent, functions 90.77, regions 89.68; docs/coverage/summary.txt), and
extra differential seeds were run with 0 divergences; see docs/EVOLUTION.md, section 5.

## Final acceptance review of executors and cost model
This section completes the item listed above as "No exhaustive reading of the executors or the
planner/cost model". It was written at the final acceptance run on the commit that follows
`21296db`, under a short time box, so its coverage is stated exactly.

What was read, in full, line by line: `src/exec/agg.rs` (hash aggregation, DISTINCT aggregates, DISTINCT,
set operations), `src/exec/join.rs` (hash join with partition spilling, sort merge join,
block nested loop join), `src/exec/window.rs`, `src/exec/sort.rs` (external merge sort, top-N)
and `src/plan/cost.rs` (selectivity, join cardinality, sort cost). From `src/plan/planner.rs`
only the `Limit`/top-N branch (about lines 196 to 215) and the `window` function (about lines
254 to 292) were read.

What was NOT read: the rest of `planner.rs`, `optimizer.rs`, `binder.rs`, `eval.rs`,
`exec/mod.rs`, `exec/memory.rs`, `exec/scan.rs` and `exec/misc.rs`. Nothing is claimed about
them beyond the earlier differential and adversarial runs.

Method: reading for NULL handling, empty inputs, duplicate keys, outer and semi/anti join
semantics, integer and floating point overflow, DISTINCT aggregates, window frames, sort
stability, spill file cleanup, memory accounting and cost estimate arithmetic; then a run of 48
hand written queries on NULL heavy data (399 and 299 rows, plus an empty table) against SQLite in
ten configurations (default, `join_algo` hash, merge and nested_loop, `memory_limit` 200kb
and 64kb, each join algorithm at 64kb, and `optimizer=false`): inner, left, right and full
joins with equality, composite, residual and non-equi conditions; IN, NOT IN, EXISTS and NOT
EXISTS against tables with NULLs and an empty table; grouped and ungrouped aggregates including
DISTINCT ones on empty input; DISTINCT; UNION, INTERSECT and EXCEPT; window ranking, offset,
frame and NTILE functions with NULL partition and order keys; NULLS FIRST and LAST ordering;
LIMIT with OFFSET. Result: no row differences. The only non-matching outcomes were `RESOURCE`
errors for window partitions that do not fit the 200kb and 64kb budgets, which is the documented
limitation (the INTERSECT ALL and EXCEPT ALL queries have no SQLite reference and were not
compared). The query corpus was a throwaway script and is not kept in the repository.

### Defects found
| Id | Severity | Cause and evidence |
| --- | --- | --- |
| R5-1 | low | `ROWS` window frame offsets were added to the row index with plain `i64` arithmetic. An offset near `i64::MAX` (for example `ROWS BETWEEN CURRENT ROW AND 9223372036854775807 FOLLOWING`) panicked when overflow checks are on and wrapped to a negative bound otherwise, so frames came back empty or wrong (release build: `sum` NULL for every row where 100, 90, 70, 40 were expected; `1 FOLLOWING AND 9223372036854775807 FOLLOWING` returned count 0 for every row). Fixed in `exec/window.rs` `frame_of` with saturating arithmetic. |

Regression test: `tests/review_final.rs` `rows_frame_with_a_huge_offset_does_not_overflow`. It was
run before the change and failed (panic `attempt to add with overflow` at `window.rs:142`), and
passes after it.

### Limitations confirmed and left as they are (documented, not fixed)
* Join fan-out is not charged to the memory budget. The nested loop join builds all pairs for one
  left batch before emitting them, and the hash join builds all pairs of one probe batch, so
  memory is about batch size times the matching rows on the other side. Measured with
  `memory_limit=1mb`, `join_algo=nested_loop`, 6,000 by 6,000 rows (`a.id >= 0`): the
  statement completed (36,000,000 pairs counted) while `peak_memory_bytes` reported 176 and the
  process resident set reached about 150 MB. A correct bound needs a resumable join cursor, which
  is a redesign, not a minimal fix. Recorded in docs/LIMITATIONS.md.
* `SUM` and `AVG` of REAL values whose running sum overflows to infinity return NULL (the engine
  maps every non finite REAL to NULL, `Value::real`), even when later values would bring the sum
  back into range; SQLite returns an infinity in that case. Consistent with how scalar REAL
  overflow behaves in this engine.
* An integer `SUM` that overflows transiently raises `integer overflow` even if a different
  input order would have stayed in range; with DISTINCT the order is sorted, otherwise it is
  the scan order.
* `ORDER BY` is stable only when the sort did not spill. After spilling, intermediate merge passes
  put the merged run after later runs, so rows with equal keys may come out in a different
  order than with an in memory sort, and `ORDER BY ... LIMIT` may then pick different rows among
  ties. SQL does not define the order of ties; no test depends on it.

### Areas with no defect found (within what was read)
* Aggregation: empty input (ungrouped yields one row, grouped none), NULL handling in COUNT, SUM,
  AVG, MIN, MAX, DISTINCT aggregates and group keys (NULLs group together), the spill rule (a key
  already in memory stays in memory, a new key goes to a partition, so no key is split between
  memory and a partition), recursion limit, set operation arithmetic for UNION, INTERSECT and
  EXCEPT with and without ALL, and the empty `SideLeft`/`SideRight` accumulators.
* Hash join: NULL keys never match; a NULL keyed build row owed to the join is emitted exactly once
  in memory and in partitioned mode, the row that failed to fit is repartitioned, probe rows with
  NULL keys land in partition 0 and are emitted as unmatched; repartition levels differ from the
  initial level; semi and anti with residual conditions; build left and build right variants.
* Merge join: NULL containing multi column keys, groups of equal keys, residuals with outer,
  semi and anti kinds, final flush ordering of the output buffer.
* Nested loop join: empty right input, right and full join matched bitmap, right side spilled to a
  run file, semi and anti early skipping.
* Window: peer groups, RANK and DENSE_RANK, NTILE bucket arithmetic (more buckets than rows
  included), LAG and LEAD with huge offsets, empty frames, growing frame incremental path
  (end bound is monotonic for every `ROWS` and `RANGE` end), partition boundaries with NULL keys,
  planner grouping of window calls by identical partition and order.
* Sort and top-N: NULL placement per key, DESC with NULLS FIRST or LAST, run fan-in, run files kept
  alive while merged, `LIMIT 0` and offset beyond the input.
* Spill file cleanup: `Drop` on `SpillDir`, `SpillWriter` and `SpillRun` removes files, covered by
  `tests/spill.rs` (`leftovers` checks after success, error and dropped result sets).
* Cost model (`cost.rs`): every division has a positive denominator (`max(1.0)`, `max(1e-9)`),
  selectivities are clamped to 0..1, row estimates are `f64` so products cannot overflow an
  integer, `log2` arguments are at least 2. Estimates can be inaccurate; none can panic from the
  code read. Whether the column index in `selectivity` is always in range depends on the
  planner call sites, which were not read.

## Unexecuted checks
* `cargo audit`: advisory database unreachable (HTTP 403 through the sandbox proxy); no
  dependency vulnerability scan was done.
* Docker image build and the CI workflow: inspected only, never executed (no daemon, no runner).
* Branch coverage; a build with the declared minimum Rust 1.89; non Linux platforms.
* The bounded 16 MiB request line and the per row (not per byte) result cap were reviewed,
  not load tested.

## Accepted architectural limitations (recorded in docs/LIMITATIONS.md)
* Recovery cannot distinguish a torn final commit from bit rot inside the newest commit; both
  are dropped. Damage followed by a later commit is reported.
* A long reader or an idle server transaction (60 s) blocks checkpoints and lets the log grow.
* The result size cap is a row count, not a byte count.
* Heavy single key skew in a hash or merge join build side stops with `RESOURCE` even for
  semi joins that would only need distinct keys.
* A captured nonce and proof permit an offline guess of the shared token; use a long random one.
