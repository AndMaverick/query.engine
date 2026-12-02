# Changelog

Version 0.1.0 is the only version and has never been released: there are no tagged releases, no
deployments and no users. This log records the development history from the commit log, in order,
so a reviewer can map each change to a commit. The database file format is version 1 and has not
changed.

## After the Round IV review (December 2026)
No engine change. Coverage remeasured; `docs/EVOLUTION.md` added; `tests/legacy_format.rs` and a
fixture written by commit `481128a` check that an earlier database and log open with the current build.

## Round IV independent review (December 2026, from `6bb56c7`)
Full report: docs/REVIEW.md. Each fix has a regression test that was seen to fail first.
Fixed
- Recovery no longer refuses to open after a power loss that persisted the tail of an
  unacknowledged commit (damaged frame followed by valid frames of the same final batch is a
  torn tail); damage followed by a later batch is still `CORRUPTION`.
- `COMMIT` with an open result set no longer destroys the transaction.
- The server memory ceiling is enforced on every `SET`, including inside one multi statement request.
- Unauthenticated connections: 10 s deadline (`--auth-timeout`) and a 4096 byte line limit.
- A failed automatic checkpoint after a durable commit is counted (`checkpoint_failures` in
  `PRAGMA stats`) instead of failing the `COMMIT`.
- `tools/measure.sh`: absolute `QE_MEASURE_OUT_DIR` works; `--quick` no longer overwrites `latest.json`.
- Documentation: throughput range, RAM figure, recovery rules, new options.
Added
- `tests/diff/diff.py --persist`: differential run through SIGKILL, reopen and forced checkpoints.
- Tests: crash during checkpoint (five states), checkpoint stress with a tiny pool, network and
  script regressions (9 tests, 112 Rust tests in total).

## Round IV closeout (December 2026)
- Dossier, testing, benchmark and deployment documents written; documentation link checker
  (`tools/check_links.py`) with a test and a CI step. Feature freeze.
- All Clippy warnings fixed; `rust-version` raised from 1.85 to 1.89 because Clippy showed the
  file locking API (`File::try_lock`, `unlock`) is stable only since 1.89. No behaviour change.
- `tools/measure.sh` rewritten: failed tests and failed benchmarks now make the script exit
  non-zero (the previous version piped them through `grep` and swallowed the status). Test:
  `tests/measure_script.rs`.
- Dependency audit, coverage and the full 500,000 row benchmark re-run; results in
  docs/TESTING.md and docs/BENCHMARKS.md.

## Round III (`9a3f518` to `10c26e4`)
Added
- Network server `qe-server` (line delimited JSON over TCP, challenge response token
  authentication, connection, size, row and memory limits, idle timeouts, clean shutdown on
  SIGINT/SIGTERM), Rust client, Python client (`clients/python`).
- Writer lock wait now honours `statement_timeout`.
- Tests: concurrency and isolation (11), spill under constrained memory (5), network (12),
  CLI (5), cargo wrapper for the SQLite differential harness (2), regression tests (4).
- Benchmark program `bench/qe_bench.rs`, `tools/measure.sh`, `tools/loc.py`, `tools/sbom.py`.
- Architecture, API, security, limitations, operations, troubleshooting and development
  documents, nine ADRs, Dockerfile, CI workflow, SBOM, NOTICE.
Fixed
- Catalog cache was keyed by the commit sequence number alone. A checkpoint restarts that
  number, so a later statement could be given a catalog from before the checkpoint. Observed
  effects: an index definition lost from the catalog after `ANALYZE` (orphaned pages reported by
  `integrity_check`) and duplicate automatic row ids under concurrent autocommit writers. The
  cache key is now (checkpoint epoch, sequence). Found by the benchmark; regression tests in
  `tests/catalog_cache.rs`, each confirmed to fail without the fix.
- Statement savepoints inside an explicit transaction copied the whole dirty page map, so the
  cost of a statement grew with the size of the transaction (300,000 single row inserts in one
  transaction: 20.9 s before, 8.5 s after). Replaced by an undo log of first images.
  Regression test in `tests/txn_scale.rs`.
- A racy assertion in the concurrent DDL test.

## Round II (`77e338e` to `123ebb5`)
Added
- SQLite differential harness (`tests/diff/diff.py`), end to end SQL tests, crash tests (process
  aborts at 12 byte offsets inside a WAL commit, `kill -9`, corruption), parser fuzz tests.
Fixed (found by the harness and fuzzing)
- `NULLIF`, `COALESCE`, `LEAST`, `GREATEST` wrongly treated as null-rejecting by the optimizer.
- Negative zero ordering and index key encoding.
- `ROUND` on the exact binary value.
- `IN (subquery)` containing only NULLs.
- Memory starvation across operators (one budget per query replaced by per operator budgets).
- Aggregate spill level accumulation.
- Rows with NULL keys lost from the hash join build side.
- Stack overflow on very long left-associative chains (20,000 terms); the parser now bounds chain
  depth and returns a `PARSE` error.

## Round I (`de62f28` to `4ab07b9`, `29fa1d3`)
- Storage: 4 KiB checksummed pages, write-ahead log pager with snapshots, B+tree with overflow
  pages, catalog, statistics, integrity check.
- SQL: lexer, parser, binder, rule based optimizer, cost based planner with dynamic programming
  join ordering, EXPLAIN and EXPLAIN ANALYZE.
- Executor: scans, filter, projection, external merge sort, top-N, hash aggregate with
  partitioned spill, joins (hash with Grace spill, merge, block nested loop) in all six join
  types, window functions, set operations, per operator memory budgets, statement timeout.
- Embedded API, `qe` command line client.
