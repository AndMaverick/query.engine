# query.engine status

Checkpoint of an in-progress build. New software, developed 2026. No production use. No benchmarks run, no coverage measured (no coverage tool is installed in this environment).

## Verified (cargo test -j1: 57 tests, all passing)
- 24 unit tests in src: value ordering and casts, row and key codecs, SQL lexer, parser (precedence, params, error positions, nesting limits), catalog serialisation, expression evaluation (LIKE, SUBSTR, ROUND exactness, 3-valued logic, overflow, vectorized vs scalar agreement), optimizer rules, cost model.
- tests/storage_btree.rs (5): B+tree vs BTreeMap model over 6000 random ops, range scans, WAL durability across reopen with snapshot isolation, rollback, freed-page reuse.
- tests/e2e.rs (19): DDL/DML round trips, defaults, constraints and statement atomicity, NULL semantics, arithmetic and functions, all join types under every join algorithm, aggregation, ordering and top-N, set operations, window functions, subqueries and CTEs, prepared statements and injection safety, transactions and snapshot isolation, persistence across reopen, page reuse, index use and maintenance, EXPLAIN ANALYZE, parse error positions, statement timeout and settings.
- tests/crash.rs (6): real process aborts (child process) at 12 byte offsets inside a WAL commit (partial commits never visible, complete commit durable, earlier un-checkpointed commits survive, database stays writable); kill -9 of the qe CLI during 10 rounds of autocommit inserts (29565 rows survived in the last run, surviving rows always a gap-free prefix, index agrees, integrity ok); flipped byte in a data page detected; garbage after the last WAL commit discarded; damaged WAL frame followed by later commits reported as CORRUPTION.
- tests/fuzz.rs (3): 12000 seeded mutations of a valid SQL corpus parsed and executed with no panic (1389 parsed, 393 executed ok, rest classified errors); 8000 random inputs; pathological shapes (deep nesting, 30000-term operator chains, 20000-way UNION, 5000-way JOIN, 5000 columns, 50000-item IN list, 1 MB literal).
- SQLite differential harness (tests/diff/diff.py, Python sqlite3 as oracle, seeded random schemas, queries, DML, rollback checks, post-DML queries, integrity check; each query also run under hash/merge/nested-loop/naive/spill/tiny-batch configurations). Last run: seeds 0:40 small scale, 8190 statements, 0 divergences. Earlier runs: seeds 0:100 and 400:700 small, 1000:1006 large (spill), 0 divergences. Not yet wrapped as a cargo test; run it by hand (see Run).

## Defects found and fixed this session
- Differential harness: NULLIF/COALESCE/LEAST/GREATEST wrongly treated as null-rejecting in the optimizer; negative zero ordering and index key encoding; ROUND on exact binary value; IN-subquery containing only NULLs; memory starvation across operators (now per-operator budgets); aggregate spill level accumulation; NULL-key rows lost in hash join build.
- Fuzz test: stack overflow on long left-associative chains (20000-term `1+1+...`, long UNION and JOIN chains). The parser now bounds chain depth (MAX_CHAIN, relational nodes weighted) and returns a PARSE error.

## Implemented
- Storage: 4 KiB CRC32 pages, WAL pager, single writer plus snapshot readers, buffer pool, free list, savepoints, B+tree with overflow pages, catalog, ANALYZE statistics, PRAGMA integrity_check.
- SQL: lexer, parser (SELECT, joins, set ops, CTEs, subqueries, windows, DML, DDL, EXPLAIN [ANALYZE], PRAGMA, SET, SHOW, DESCRIBE).
- Planning: binder, logical optimizer (decorrelation, folding, pushdown, pruning), cost model, DP join ordering, algorithm choice.
- Executor: scans (table, rowid range, index), filter, project, limit, external merge sort, bounded top-N, hash aggregate with partitioned spill, distinct, set operations, Grace hash join with recursive repartition, merge join, block nested loop join with spill, streamed window functions, per-operator memory budgets, statement timeout.
- Database API (src/db.rs): connections, prepared statements, DML/DDL, autocommit and explicit transactions, settings, EXPLAIN ANALYZE.
- CLI (src/bin/qe.rs): REPL, -c/-f, table/csv/tsv/json output, JSON batch mode.

## Known limitations (documented, not defects)
- Correlated subqueries only as top-level WHERE conjuncts (EXISTS, NOT EXISTS, positive IN); elsewhere UNSUPPORTED.
- A window partition and IN-subquery result and DISTINCT-aggregate sets must fit in memory; a single heavily skewed join key can raise a RESOURCE error.
- RANGE frames with offsets unsupported. Window output columns are named like `sum#0`.
- UPDATE applies row by row (transient unique conflicts can fail). BEGIN holds the single writer gate on first DML.
- Parser caps: nesting 128, operator chain 1000, set operation or join chain about 250.
- No parallel query execution.

## Not started
- Concurrency stress test and dedicated spill-vs-unlimited cargo tests (spill is covered only through the differential harness), cargo wrapper for the differential harness.
- Benchmarks (bench/), coverage measurement, TCP server and auth, Python client, Dockerfile, CI.
- Docs (README, ARCHITECTURE, TESTING, supported SQL), ADRs (docs/adr), NOTICE.md with cargo tree inventory, tools/ measurement script, DOSSIER.md.

## Next steps, in order
1. tests/concurrency.rs (readers during a writer, stale-snapshot error, many connections) and tests/spill.rs (sort/aggregate/join under tiny memory vs unlimited); tests/differential.rs running diff.py for a fixed seed range.
2. Larger differential runs (large scale, more seeds), record exact counts.
3. Benchmarks under bench/ with reproducible workloads; try `rustup component add llvm-tools` for coverage.
4. Server, auth, Python client; Dockerfile, CI.
5. README, ARCHITECTURE, TESTING, ADRs, NOTICE.md, tools/ script, DOSSIER.md.

## Run
- Tests: `cargo test -j1`
- Differential: `cargo build --release && python3 tests/diff/diff.py --qe target/release/qe --seeds 0:100` (add `--scale large` for spill configs)
- CLI: `target/release/qe my.db -c "SELECT 1"`
