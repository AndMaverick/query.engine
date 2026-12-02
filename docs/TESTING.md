# Testing

Everything here was run; results are in the "Results" section at the end, with the commit they
were measured at. What was not run is listed there too.

## Strategy
The engine is checked from five directions. Each test file states its own purpose in its header.

| Layer | Files | What it proves |
| --- | --- | --- |
| Unit | `src/**` (`#[cfg(test)]`) | value ordering and casts, row and key codecs, lexer, parser (precedence, positions, nesting limits), catalog serialisation, expression evaluation (vectorised and scalar agree), optimizer rules, cost model |
| Storage | `tests/storage_btree.rs` | B+tree against a `BTreeMap` model over thousands of random operations, range scans, WAL durability across reopen, snapshot isolation, rollback, freed page reuse |
| SQL end to end | `tests/e2e.rs`, `tests/cli.rs` | results written by hand from SQL semantics: DDL/DML, constraints and statement atomicity, NULL logic, every join type under every join algorithm, aggregates, windows, set operations, subqueries, CTEs, transactions, EXPLAIN, `qe` output formats and exit codes |
| Differential | `tests/diff/diff.py`, `tests/differential.rs` | seeded random schemas, queries and DML run on SQLite (oracle) and on `qe` under hash, merge, nested loop, naive, spilling and tiny batch configurations; any divergence fails. `--persist` (Round IV) runs the DML phase against a file that is closed cleanly or SIGKILLed, reopened (recovery) and checkpointed with `PRAGMA checkpoint` between small chunks, with killed uncommitted transactions mixed in, and checks `integrity_check` after the final reopen |
| Concurrency | `tests/concurrency.rs`, `tests/txn_scale.rs`, `tests/catalog_cache.rs` | snapshot isolation, repeatable read, stale snapshot rejection, single writer, abandoned transactions, bank transfer invariant under concurrent readers and writers, DDL during reads, checkpoints under readers; regressions for the two defects the benchmark found |
| Resource limits | `tests/spill.rs` | every buffering operator under a 512 KB limit gives the same rows as an unlimited run, really spills, stays within 3x the limit, removes spill files on error and abandonment, fails cleanly (RESOURCE) when starved |
| Crash and corruption | `tests/crash.rs` | real process aborts at 12 byte offsets inside a WAL commit, `kill -9` of the CLI during autocommit inserts, flipped page byte, garbage after the last commit, damaged frame followed by later commits, out of order write back of the final batch, five states of a crash in the middle of a checkpoint (half copied pages, torn pages, log intact or reset) |
| Robustness | `tests/fuzz.rs` | 12,000 mutated SQL statements and 8,000 random inputs (no panic), pathological shapes (deep nesting, 30,000 term chains, 20,000 way UNION, 5,000 way JOIN, 1 MB literal) |
| Network | `tests/network.rs`, `clients/python/test_qeclient.py` | Rust client and the real `qe-server` binary: types, parameters, injection strings, error classes, authentication (wrong, missing, skipped, replayed), protocol abuse, limits, per connection transactions, idle transaction timeout, SIGKILL recovery, SIGTERM clean shutdown, Python client |
| Round IV review | `tests/review_round4.rs` | commit with an open result set keeps the transaction, a failed automatic checkpoint does not fail a durable commit, a stress workload with a checkpoint after almost every commit, a 16 page buffer pool, DDL churn and pinned repeatable readers |
| Backward compatibility | `tests/legacy_format.rs`, `tests/fixtures/legacy_481128a/` | a database and uncheckpointed log written by the binary of commit `481128a` open under the current build, recover, give the values read from the old binary, accept new writes, DDL and a checkpoint, and reopen |
| Tooling | `tests/measure_script.rs`, `tests/doc_links.rs` | `tools/measure.sh` exits non-zero when tests or benchmarks fail (also through pipes); documentation references all resolve and the checker catches a broken one |

Principles: expected values are written independently of the engine (by hand, from a model, or
from SQLite); every defect fix has a regression test that was confirmed to fail without the fix;
nothing is skipped silently (tests that need `python3` fail unless `QE_SKIP_PYTHON=1` is set).

## Defects found by testing
Listed with their fixes in CHANGELOG.md: seven by the differential harness, one stack overflow
by fuzzing, and two (lost catalog entry and duplicate row ids across checkpoints, quadratic
savepoint cost) by the benchmark program.

## Running
`cargo test -j1` (about 1 minute on 2 CPUs). Deeper differential runs:
`python3 tests/diff/diff.py --qe target/release/qe --seeds 0:600` (add `--scale large` for spilling).
Static checks: `cargo clippy --all-targets`, `python3 tools/check_links.py`.

## Known gaps in testing
- The differential harness cannot compare statements this engine rejects as UNSUPPORTED
  (correlated subqueries outside top level WHERE conjuncts: 2.2 to 2.5 percent of generated
  statements) and does not checkpoint mid run, which is why it missed the catalog cache defect;
  that case has its own regression tests.
- No long soak test, no multi-day fuzzing, no multi-process tests beyond lock exclusion, no
  tests on disks that lie about fsync, no non-Linux platform.
- The REPL (interactive mode of `qe`), the Docker image and the CI workflow are untested.
- Branch coverage is not measured (needs a nightly compiler).
