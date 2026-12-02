# Evolution: defects, design changes, hard subsystems, open problems

Every entry below was checked against `git log`, `git show --stat` or the source at the commit
named. Commit hashes are abbreviated and are in `git log --oneline` of this repository. Where a
mapping could not be verified at line level, the entry says so. Dates are those of the commits
(1 and 2 December 2026).

## 1. Defect and correction index

Round IV review defects first (all fixed in `f86fda8`; report in docs/REVIEW.md), then the earlier
documented defects (CHANGELOG.md, DOSSIER.md section 7). The first twelve are the ones that were
hardest to find or reason about; the "why hard" column says what makes each of them hard.

| Id | Symptom | Root cause | Fix | Source | Regression test | Why this is hard |
| --- | --- | --- | --- | --- | --- | --- |
| R4-1 | Database refuses to open ("damaged but later commits exist") after a power loss that persisted only part of the last commit | Recovery treated a valid commit marker after a damaged frame as proof of corruption; out of order write back of the final, unacknowledged batch produces exactly that pattern | `f86fda8` | `src/storage/pager.rs` `Pager::recover` (rule: damage followed by frames of a later sequence number is corruption, damage followed only by frames of the same final batch is a torn tail) | `tests/crash.rs` `reordered_write_back_of_the_last_unacknowledged_commit_is_a_torn_tail_not_corruption`; the opposite rule is kept by `damage_before_a_later_commit_is_reported_as_corruption` | Crash recovery: the correct rule depends on the commit protocol (the next commit only starts after the previous fsync), so only one batch can be unacknowledged. Both over and under reporting lose data |
| R3-1 | Index definition lost after `ANALYZE`; duplicate automatic row ids under concurrent autocommit writers | Catalog cache keyed by commit sequence alone; a checkpoint restarts the sequence, so a later statement received a catalog from before the checkpoint | `b91c1ce` | `src/db.rs` `catalog_at` (key became (checkpoint epoch, sequence)); `src/storage/pager.rs` `epoch`, `Snapshot::version` | `tests/catalog_cache.rs` `index_created_after_an_automatic_checkpoint_survives_analyze`, `concurrent_writers_never_collide_on_automatic_row_ids_across_checkpoints` | Concurrency plus cache invalidation: the differential harness did not checkpoint mid run and missed it; found by the benchmark program. Effects surface far from the cause (orphaned pages in `integrity_check`) |
| R4-2 | `COMMIT` with a result set still held returned an error and also left the connection outside the transaction, so a retry reported "no transaction is active" and the work was lost | The transaction handle was dropped on the error path | `f86fda8` | `src/db.rs` (commit path) | `tests/review_round4.rs` `commit_with_an_open_result_set_does_not_destroy_the_transaction` | Error path atomicity: a failed operation must leave state that allows a correct retry |
| R4-6 | A failure of the automatic checkpoint after a durable commit was returned as a `COMMIT` error | Maintenance failure reported as transaction failure; a caller retry would duplicate a committed transaction | `f86fda8` | `src/storage/pager.rs` (`checkpoint_failures` counter), `src/db.rs` | `tests/review_round4.rs` `failed_automatic_checkpoint_does_not_fail_a_durable_commit` (uses an injected checkpoint failure) | Crash and error semantics: "durable but reported as failed" is the worst case for a caller |
| R4-3 | A script `SET memory_limit='64gb'; <heavy statement>` ran with the raised limit although the server has a ceiling | The ceiling was applied after the whole request, not per `SET` | `f86fda8` | `src/server.rs` (ceiling applied on every `SET`), `src/db.rs` | `tests/network.rs` `memory_ceiling_holds_inside_one_script_request` | Security and protocol framing: one request can contain many statements, so a check at request granularity is bypassable |
| R4-4 | 64 anonymous sockets could hold every connection slot for 600 s; trickled bytes defeated any deadline | Unauthenticated connections had the idle timeout and the 16 MiB line limit of authenticated ones | `f86fda8` | `src/server.rs`, `src/bin/qe-server.rs` (`--auth-timeout`, default 10 s, 4096 byte pre-authentication line limit) | `tests/network.rs` `unauthenticated_connections_are_cut_off_quickly_and_cheaply` | Security: resource exhaustion before authentication; needs a total deadline, not a per read timeout |
| R3-2 | Cost of each statement inside an explicit transaction grew with the transaction size (300,000 single row inserts in one transaction: 20.9 s before, 8.5 s after) | Statement savepoints cloned the whole dirty page map | `79cd85f` | `src/storage/pager.rs` `WriteTx::savepoint`, `rollback_to` (undo log of first page images) | `tests/txn_scale.rs` `savepoint_cost_is_proportional_to_the_statement_not_the_transaction`, `failed_statement_in_a_large_transaction_restores_exactly_its_own_changes` | Transaction layer: complexity bug with a correctness constraint (rollback must restore exactly the statement's changes) |
| R2-1 | Rows with a NULL join key lost from the hash join build side (outer, anti joins) | NULL key rows were stored in the hash table where they can never match, and never emitted when the join owes them | `77e338e` | `src/exec/join.rs` `emit_null_build` | Found and guarded by the differential harness (`tests/differential.rs`); no dedicated named test verified | Replay determinism against an oracle: only visible for particular join type, build side and NULL placement |
| R2-2 | NULLIF, COALESCE, LEAST, GREATEST wrongly treated as null-rejecting (the optimizer may then simplify outer joins and move filters) | `strict_null` returned true for functions that can return a non NULL value from a NULL argument, for example `NULLIF(x, NULL)` is `x` | `77e338e` | `src/plan/optimizer.rs` `strict_null` | Differential harness; unit test `null_rejection_analysis` in `src/plan/optimizer.rs` exists, whether it covers these four was not checked | Optimizer soundness: a rule that is valid for most functions and wrong for four |
| R2-3 | Spill level accumulated across partitions, so a hash aggregate could reach the maximum repartitioning level (`RESOURCE`) although each partition was shallow | The repartition level was held by the operator, not carried by each spilled partition | `77e338e` | `src/exec/agg.rs` (pending partitions carry their own level) | Differential harness at `--scale large`; `tests/spill.rs` | Spill correctness under a memory budget |
| R2-4 | Operators starved each other under one per query memory budget | One shared tracker for the whole query | `77e338e` | `src/exec/memory.rs` `MemTracker::child`, `src/exec/mod.rs` `weight` and `MIN_OP_BUDGET` | `tests/spill.rs`; differential harness with spilling configurations | Resource accounting across pull based operators that run at the same time |
| R2-5 | Parser stack overflow on a 20,000 term left associative chain | The expression tree is walked recursively by planner, evaluator and destructor | `123ebb5` | `src/sql/parser.rs` (`MAX_CHAIN`, `node`, `node_weighted`: joins and set operations weigh more) | `tests/fuzz.rs` `pathological_shapes_are_bounded` | Robustness: the bound has to cover every recursive consumer, not only the parser |

Remaining documented defects, verified at commit level only:

| Id | Symptom | Fix | Source | Test |
| --- | --- | --- | --- | --- |
| R2-6 | Negative zero ordered before zero and gave a different index key | `77e338e` | `src/value.rs` (comparison and key encoding normalise -0.0) | differential harness |
| R2-7 | `ROUND` disagreed with SQLite on values like 0.075 (decision must use the exact binary value) | `77e338e` | `src/plan/eval.rs` `round_decimal` | differential harness |
| R2-8 | `IN (subquery)` whose result holds only NULLs | `77e338e` (CHANGELOG, stated in the commit message) | `src/plan/eval.rs` (not checked at line level) | differential harness |
| R4-5 | `tools/measure.sh` failed with an absolute `QE_MEASURE_OUT_DIR`; `--quick` overwrote `bench/results/latest.json` | `f86fda8` | `tools/measure.sh` | `tests/measure_script.rs` `a_quick_smoke_run_must_not_replace_the_full_size_latest_record` |
| R4-7 | Two documentation figures disagreed with recorded measurements | `f86fda8` | `docs/BENCHMARKS.md`, `DOSSIER.md` | none (documentation) |
| C-1 | Clippy warnings in every target; `rust-version` 1.85 was wrong (file locking needs 1.89) | `b213666` | 20 files, `Cargo.toml` | `cargo clippy --all-targets` |
| C-2 | `tools/measure.sh` swallowed test and benchmark failures through pipes | `1cba5c5` | `tools/measure.sh` | `tests/measure_script.rs` |
| C-3 | A racy assertion in the concurrent DDL test | `79cd85f` | `tests/concurrency.rs` | the test itself |

Note on regression tests for the Round II defects: DOSSIER.md and CHANGELOG.md state that each
defect has a regression test that fails without the fix. For R2-1 to R2-8 the commit `77e338e`
adds only the differential harness (`tests/diff/diff.py`) and source changes; the guard is the
seeded differential runs (`tests/differential.rs`, which runs seeds 0:12 and one large seed). I
did not find a separately named test per defect and did not add any.

## 2. Architectural evolution (from `git log`)

| Change | Earlier | Later | Commits | Why |
| --- | --- | --- | --- | --- |
| Catalog cache key | `(u64)` commit sequence | `((u64, u64))` checkpoint epoch and sequence; `Snapshot::version()` replaces `seq()` in `src/db.rs` | `29fa1d3` to `b91c1ce` | A checkpoint resets the sequence (R3-1) |
| Statement savepoint | `Savepoint { pages: g.pages.clone(), header }` copied the dirty page map | Undo log of the first image of each page changed since the savepoint (`undo`, `undo_seen`, `sp_active` in `TxInner`) | `9a3f518` to `79cd85f` | Cost proportional to the statement, not the transaction (R3-2) |
| Memory budgeting | One query level `MemTracker` | Per operator child trackers that also report to the query tracker; plan weights (a merge join counts three shares); minimum operator budget 8 KiB | `4ab07b9` to `77e338e` | Concurrent operators starved each other (R2-4); ADR 0004 |
| Aggregate spill | Repartition level held by the operator | Level carried with each spilled partition | `29fa1d3` to `77e338e` | R2-3 |
| Recovery rule for damaged frames | Any later commit marker after a damaged frame is corruption | Only a frame of a later batch (`seq > last_seq + 1`) is corruption | `de62f28` to `f86fda8` | R4-1 |
| Post commit checkpoint | `checkpoint_locked` error propagated from `COMMIT` | Counted in `checkpoint_failures`, retried by the next commit | `de62f28` to `f86fda8` | R4-6 |
| Writer lock wait | Unbounded condvar wait | `begin_write_timeout` honours `statement_timeout` | `de62f28` to `9a3f518` | Server needs bounded waits |
| Parser nesting | Recursion without chain bound | `MAX_CHAIN` 1000 with weights | `481128a` to `123ebb5` | R2-5 |
| Differential harness | No checkpoint or reopen during a run (docs/TESTING.md, known gaps) | `--persist`: file database, clean close or SIGKILL, reopen and forced checkpoints between chunks | `9e3d81f` to `f86fda8` | The first harness did not checkpoint mid run and missed R3-1 |
| Authentication line limit | One limit for all connections | 4096 bytes and 10 s before authentication | `d227fc3` to `f86fda8` | R4-4 |

The database file format has not changed: `FORMAT_VERSION = 1`, magic `QENGDB01` and log magic
`QEWAL001` are identical at `de62f28`, `6bb56c7` and `HEAD` (checked with `git show`). Section 5
records a cross version test of that claim.

## 3. Distinctive material

Subsystems and interactions that exercise several layers at once. Useful as the basis for
evaluation tasks (find the defect, predict the result, explain the invariant).

| Area | Where | Exercised by |
| --- | --- | --- |
| WAL commit protocol and recovery: full page images, commit marker carrying database size, torn tail versus corruption, checkpoint only when no reader is active, checkpoint epoch | `src/storage/pager.rs` `recover`, `checkpoint_locked`, `Pager::snapshot` | `tests/crash.rs` (process abort at 12 byte offsets inside a commit, SIGKILL of the CLI, five on disk states of a crash in the middle of a checkpoint), `tests/storage_btree.rs` |
| Snapshot isolation with first writer wins; stale snapshot rejection by (epoch, sequence); writer gate serialising checkpoints with commits | `src/storage/pager.rs` `WriteTx`, `Snapshot`; `src/db.rs` `Connection` | `tests/concurrency.rs` (bank invariant under concurrent readers and writers), `tests/review_round4.rs` `frequent_checkpoints_tiny_pool_ddl_and_pinned_readers` |
| Per operator memory budgets and spill: Grace hash join, partitioned hash aggregate with levels, external merge sort, `RESOURCE` instead of a wrong answer when a build side cannot fit | `src/exec/join.rs`, `src/exec/agg.rs`, `src/exec/sort.rs`, `src/exec/memory.rs` | `tests/spill.rs`, differential harness `--scale large` |
| Optimizer null rejection and outer join simplification | `src/plan/optimizer.rs` `null_rejecting`, `strict_null` | differential harness with seven planner and memory configurations; unit tests in the same file |
| Cost based join ordering by dynamic programming over relation subsets (up to 10 relations, greedy above) | `src/plan/planner.rs` (`use_dp = n <= 10`), `src/plan/cost.rs` `join_rows`, `selectivity` | `tests/e2e.rs` (EXPLAIN), `tests/differential.rs` |
| Test oracle design: seeded SQL generator, SQLite as oracle, normalised result comparison, persistent mode with kill and reopen | `tests/diff/diff.py` | `tests/differential.rs`; manual runs in section 5 |
| Authentication: challenge response over a shared token, constant time comparison, pre authentication limits | `src/server.rs` `auth_proof`, `random_nonce` | `tests/network.rs`, `clients/python/test_qeclient.py` |
| Cross version file compatibility | `tests/fixtures/legacy_481128a/` | `tests/legacy_format.rs` |

## 4. Unresolved engineering challenges kept on purpose

Authoritative statement: docs/LIMITATIONS.md. Selected items with their references.

- Recovery cannot tell a torn final commit from bit rot inside the newest commit; both are
  dropped. Damage followed by a later commit is reported (docs/REVIEW.md, accepted limitations).
- A long reader or an idle server transaction (60 s) blocks checkpoints and lets the log grow
  (docs/LIMITATIONS.md, Concurrency and transactions).
- One writer at a time; no parallel query execution (docs/ARCHITECTURE.md, ADR 0001, ADR 0003).
- A window partition, an `IN (subquery)` result and a DISTINCT aggregate set must fit in memory;
  heavy single key skew on a hash or merge join build side stops with `RESOURCE`, even for semi
  joins that would only need distinct keys (docs/LIMITATIONS.md, Memory and spilling).
- Correlated subqueries only as top level `WHERE` conjuncts: 2.2 to 2.5 percent of generated
  statements are `UNSUPPORTED` and therefore not compared by the differential harness
  (docs/TESTING.md, known gaps). In the runs of section 5, 483 of 20,625 statements.
- The result size cap is a row count, not a byte count (docs/REVIEW.md).
- No TLS; one shared token and role; a captured nonce and proof permit an offline guess of the
  token (docs/SECURITY.md).
- No VACUUM, online backup or file format migration; Linux x86_64 only.
- Not executed: `cargo audit` (advisory database unreachable through the proxy), Docker image
  build, CI workflow, a build on the declared minimum Rust 1.89, branch coverage, a line by line
  review of the executors, the planner and the cost model (docs/REVIEW.md, "not reached").
- Largest files, refactoring candidates by size: `src/plan/binder.rs` (2,655 regions),
  `src/sql/parser.rs`, `src/plan/planner.rs`, `src/plan/optimizer.rs`, `src/db.rs`
  (docs/coverage/summary.txt). Lowest line coverage: `src/plan/physical.rs` (69.7 percent),
  `src/plan/explain.rs` (74.0), `src/bin/qe-server.rs` (75.8).
- The Round II defects have no individually named regression tests (section 1 note).

## 5. Reproducibility and results of this run

Commands (Linux, Rust 1.97, 2 shared CPUs; `-j1` throughout):

```
cargo build -j1 --release
cargo test -j1
cargo clippy --all-targets
python3 tools/check_links.py
python3 tests/diff/diff.py --qe target/release/qe --seeds 0:100          # add --scale large, --persist
LLVM_COV=/usr/lib/llvm-20/bin/llvm-cov LLVM_PROFDATA=/usr/lib/llvm-20/bin/llvm-profdata \
  cargo llvm-cov -j1 --no-report -- --test-threads=2
cargo llvm-cov report --summary-only > docs/coverage/summary.txt
tools/measure.sh                       # full 500,000 row benchmark; --quick for a smoke run
cargo bench --bench qe_bench
```

Results from this run (tree at `4fbe988` for coverage and differential runs):

| Check | Result |
| --- | --- |
| `cargo llvm-cov -j1 --no-report -- --test-threads=2` over all 112 Rust tests | all passing |
| Coverage after the Round IV review changes | lines 91.87 percent (861 of 10,584 missed), functions 90.77 percent (119 of 1,289 missed), regions 89.68 percent (2,660 of 25,770 missed). At the closeout commit `6bb56c7`: 91.08, 90.51, 88.97. Branch coverage not measured. Table: docs/coverage/summary.txt |
| Differential, small scale, seeds 7000:7100 (not used in earlier rounds) | 20,625 statements, 0 divergences; 483 `UNSUPPORTED`, 36 resource limited, 55 both errored |
| Differential, large scale, seeds 7500:7506 | 1,106 statements, 0 divergences; 43 resource limited |
| Differential, `--persist` (SIGKILL, reopen, forced checkpoints), seeds 9000:9020 | 4,170 statements, 0 divergences; 340 DML statements |
| Cross version open: files written by the binary built from `481128a` opened by `HEAD` | passes, below |

Cross version test. A worktree of `481128a` (earlier than the catalog cache fix, the savepoint
undo log and the Round IV recovery rule) was built, and its `qe` binary created a database with
a table, a secondary index, a unique index, a 20,000 byte overflow value, a 3,000 row
transaction, deletes and updates. Two files were examined:
1. A cleanly closed file (335,872 bytes). Opened by `HEAD`: `--check` reports ok; the query
   results and an `md5sum` of the full table dump are identical to the old binary's.
2. A file whose process was sent SIGKILL during autocommit inserts, leaving an uncheckpointed
   log (2,331,936 bytes, 191 rows in the second table after recovery). Opened by both the old and
   the current binary: recovery succeeded in both, `--check` ok in both, identical row counts
   and identical dumps. The current binary then wrote a row, built an index and checkpointed; the
   old binary opened that file again and `--check` was ok.

A smaller file produced the same way is checked in as a fixture (`tests/fixtures/legacy_481128a/`,
81,920 byte database and 527,376 byte log with 32 durable, never checkpointed commits) and used by
`tests/legacy_format.rs` (two tests, passing). Its expected values were read from the old binary.
This covers one format version and one earlier commit; no format migration exists or is claimed.

Not done in this run: a full benchmark re-run, a full `cargo test` after adding the new test file
(only `cargo test -j1 --test legacy_format` was run; the 112 tests passed under coverage
instrumentation before it was added), a reproducibility comparison of the quick benchmark,
`cargo audit`, Docker, CI.
