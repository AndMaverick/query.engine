# query.engine status

Checkpoint of an in-progress build. New software, developed 2026. No production use, no benchmarks run, no coverage measured.

## Verified (cargo test, 28 tests, all passing)
- 23 unit tests: value ordering and casts, row and key codecs, SQL lexer, parser (precedence, params, error positions, nesting limit, unsupported syntax), catalog serialisation, expression evaluation (LIKE, SUBSTR, 3-valued logic, overflow, vectorized vs scalar agreement), optimizer rules (folding, De Morgan, null-rejection), cost model (histogram and MCV selectivity, join estimate).
- 5 integration tests (tests/storage_btree.rs): B+tree vs BTreeMap model over 6000 random ops with overflow values and structural check, range scans, WAL commit durability across reopen with snapshot isolation, rollback leaves no trace, freed-page reuse.

## Implemented (compiles, partially tested)
- Storage: 4 KiB pages with CRC32, pager with write-ahead log (full page images, commit marker, salt, torn-tail truncation, mid-log corruption detection, checkpoint when no reader is active), single writer plus snapshot readers, sharded CLOCK buffer pool, file lock, free list, statement savepoints, B+tree with overflow pages and integrity checker, persistent catalog, row and index maintenance, ANALYZE statistics (NDV, MCV, 32-bucket histogram, sampling).
- SQL: lexer, AST, parser (SELECT with joins, set ops, CTEs, subqueries, windows, DML, DDL, EXPLAIN, PRAGMA, SET).
- Planning: binder (name resolution, type inference, aggregates, windows, parameters, correlated EXISTS/IN markers), logical optimizer (decorrelation to semi/anti joins, folding, simplification, predicate pushdown with outer-join simplification, projection merge and pruning, CSE), cost model, cost-based planner (index and rowid access paths, DP join ordering, hash/merge/nested-loop choice), EXPLAIN renderer.
- Executor: only exec/memory.rs (memory accountant, spill files) exists.

## Not started
- Executor operators (scan, filter, project, hash/merge/NL join, aggregate with spill, sort with spill, window, set ops), Database/Connection/Statement API, DML execution, CLI (src/bin/qe.rs is an empty stub), TCP server with auth, Python client.
- SQLite differential harness, parser fuzzer, crash and kill -9 tests, concurrency tests, benchmarks, coverage.
- Docs (README, ARCHITECTURE, etc.), ADRs, Dockerfile, CI, NOTICE.md, dependency inventory, DOSSIER.md, tools/ measurement script.
- The planner and binder have no end-to-end tests yet (nothing executes plans), so their correctness is unverified.

## Next steps, in order
1. Executor: exec/mod.rs (ctx, Operator trait, build, subquery init), scan.rs, misc.rs, sort.rs, agg.rs, join.rs, window.rs.
2. db.rs: Database, Connection, prepared statements, DML and DDL execution, transactions, SET options.
3. CLI (src/bin/qe.rs) with JSON batch mode; first end-to-end tests.
4. tests/diff/ SQLite differential harness (Python sqlite3 oracle, seeded), fix divergences.
5. Crash/corruption tests, parser fuzzer, concurrency and spill tests.
6. Server, auth, Python client; Dockerfile, compose, CI.
7. Benchmarks under bench/, coverage, docs, ADRs, NOTICE.md, tools/ metrics script, DOSSIER.md.

## Run
- Tests: `cargo test -j1`
- Benchmarks: none yet.
