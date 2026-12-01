# query.engine status

Round III checkpoint (stopped early on a usage limit). New software developed in 2026. No production use, no external users, no third party review. Proprietary, see LICENSE.

## Verified (cargo test -j1: 96 Rust tests plus 6 Python client tests, all passing)
- Unit tests in src (24), tests/storage_btree.rs (5), tests/e2e.rs (19), tests/crash.rs (6), tests/fuzz.rs (3): as in the previous checkpoint.
- tests/concurrency.rs (11): uncommitted writes invisible, repeatable read, stale snapshot write rejected, abandoned write transaction frees the writer, writer wait bounded by statement_timeout, blocked writer proceeds, 12 connections inserting without loss, bank transfer invariant with 4 writers and 3 readers (600 commits, retries counted), long reader across checkpoints, concurrent DDL and queries, reopen after load.
- tests/spill.rs (5): every buffering operator (sort, aggregate, distinct, three join algorithms, semi/anti, set operations, window) compared with an unlimited run under a 512 KB limit, real spill asserted, peak asserted within 3x the limit, closed form check, spill files removed on error and on abandoned results, 4 KB starvation fails cleanly, EXPLAIN ANALYZE reports spill.
- tests/network.rs (12): in-process server with the Rust client (types, parameters, injection strings, error classes), authentication (wrong, missing, skipped, replayed proof, per connection nonce), protocol abuse (bad JSON, oversize line, row cap), connection limit and memory ceiling, per connection transactions, idle transaction timeout, 8 concurrent clients, server stop, the real qe-server binary (refuses unsafe configs, SIGKILL then recovery, SIGTERM clean exit with checkpointed log) and the Python client tests (6) against the binary.
- tests/cli.rs (5): table/csv/tsv/json output, exit codes, files, stdin, settings, --check on healthy and corrupted files.
- tests/differential.rs (2): wraps the SQLite harness (seeds 0:12 small, one large spilling seed). Larger manual runs this round, all 0 divergences: seeds 2000:2120 (24675 statements), 5000:5600 (123360 statements), large 3000:3012 (2233 statements).
- tests/catalog_cache.rs (2) and tests/txn_scale.rs (2): regression tests for the defects below, each confirmed to fail without its fix.

## Coverage (cargo llvm-cov with LLVM 20 tools, before the CLI, catalog and savepoint tests were added)
Lines 89.86 percent, functions 89.39 percent, regions 87.61 percent over src. Table in docs/coverage/summary-123ebb5+.txt. Branch coverage is NOT measured (needs nightly). The measurement predates tests/cli.rs, catalog_cache.rs and txn_scale.rs; it has not been rerun.

## Benchmarks
bench/qe_bench.rs (`cargo bench --bench qe_bench`, `QE_BENCH_QUICK=1` for 50000 rows) covers load, scans, aggregates, sorts, windows, joins per algorithm, spill, index lookups, network round trips, transaction throughput with and without fsync, concurrent writers and recovery after abort. The full 500000 row run was NOT completed (an earlier attempt aborted on the catalog defect below; the rerun was stopped at this checkpoint). Recorded run: 50000 fact rows, 2 CPUs shared with other builders, load average 2.66 at start, ext4 on a VM disk, results in bench/results/quick-50k.log and quick-50k.json. Headline numbers from that run (noisy, single run, medians of 3):
- bulk load in one transaction with fsync: 43600 rows/s; CREATE INDEX 1.06 M rows/s
- count(*) scan 6.7 M rows/s; group by 1000 groups 3.7 M rows/s; sort of 50000 rows 22 ms; hash join of facts x dims with aggregation 17 ms; merge join 32 ms
- spilling under 8 MB: sort 27 ms, group by id 33 ms (327 KB spilled), self hash join 52 ms (1.3 MB spilled)
- point lookup by primary key 7300 per second (p50 118 us), by secondary index 5600 per second; full scan alternative 124 per second
- autocommit insert: 2900 commits/s with fsync, 29900 without; 1000 row transactions 65000 rows/s with fsync; concurrent writers do not scale (single writer)
- network, loopback, one client: 6600 requests/s, p50 130 us; 4 clients 11600 requests/s; 50000 row result 87 ms
- recovery after abort: 203 MiB WAL (5000 commits, 500000 rows) opened in 642 ms
- one transaction of 500000 rows loaded at 41000 rows/s in the aborted full run (after the savepoint fix)
No comparison with other engines was made.

## Defects found and fixed this round
- Catalog cache keyed by commit sequence only; a checkpoint restarts the sequence, so a stale catalog could be reused. Effects reproduced: a CREATE INDEX lost from the catalog after ANALYZE (orphaned pages, integrity_check complaint) and duplicate automatic row ids across concurrent autocommit writers. Fixed with an (epoch, seq) version. Found by the benchmark.
- Statement savepoints copied the whole dirty page map, so statement cost grew with transaction size (300000 inserts in one transaction: 20.9 s before, 8.5 s after). Replaced by an undo log.
- Racy assertion in a new DDL test fixed.
- Writers waiting for the writer gate now honour statement_timeout (new capability, tested).

## Implemented this round
Network server (src/server.rs, src/bin/qe-server.rs): line JSON protocol, challenge response token auth, limits, idle timeouts, SIGINT/SIGTERM clean shutdown. Rust client (src/client.rs), Python client (clients/python/qeclient.py). Docs: ARCHITECTURE, API, SECURITY, LIMITATIONS, OPERATIONS, TROUBLESHOOTING, DEVELOPMENT, nine ADRs (docs/adr). Dockerfile and CI workflow written but NOT run (no Docker daemon, no CI here); clippy was NOT run, so the CI `-D warnings` step is unverified. SBOM (sbom.cdx.json) and NOTICE.md generated by tools/sbom.py from Cargo.lock. tools/measure.sh and tools/loc.py.

## Source measurement (tools/loc.py at this checkpoint)
Application Rust 14278 lines (13447 non-blank) in 38 files, 692 fn, 169 types; Python client 158 lines. Tests: Rust unit tests inside src 315 lines, Rust integration tests 2305 lines in 12 files, Python tests (harness and client) 967 lines. Benchmark program 493 lines.

## Known limitations
See docs/LIMITATIONS.md. Main ones: correlated subqueries only as top level WHERE conjuncts (2.2 to 2.5 percent of generated differential statements), no parallel execution, one writer, window partition and IN-subquery results must fit in memory, no TLS, single shared token and role, no VACUUM or online backup, Linux only.

## Not done (docs and measurements)
- README.md, CHANGELOG.md, docs/TESTING.md, docs/BENCHMARKS.md, docs/DEPLOYMENT.md, DOSSIER.md. Some docs reference them (TESTING.md, BENCHMARKS.md, CHANGELOG.md, DEPLOYMENT.md); those links are dangling until written.
- Full 500000 row benchmark rerun, coverage rerun, clippy, cargo audit, docker build.

## Next steps, in order
1. Run `tools/measure.sh` on a quiet machine (full benchmark), keep bench/results.
2. Rerun coverage (see docs/DEVELOPMENT.md) and replace docs/coverage.
3. Write TESTING.md, BENCHMARKS.md, DEPLOYMENT.md, CHANGELOG.md, README.md, DOSSIER.md from measured results only.
4. Run `cargo clippy --all-targets`, fix warnings; try `docker build`.
5. Consider a differential configuration with a tiny checkpoint threshold (the harness missed the catalog cache defect because it never checkpoints mid run).

## Run
- Tests: `cargo test -j1`
- Differential: `cargo build --release && python3 tests/diff/diff.py --qe target/release/qe --seeds 0:100` (add `--scale large`)
- Benchmark: `QE_BENCH_QUICK=1 cargo bench --bench qe_bench`; full: `tools/measure.sh`
- Server: `target/release/qe-server my.qdb --listen 127.0.0.1:7878 --token-file token`
- CLI: `target/release/qe my.db -c "SELECT 1"`
