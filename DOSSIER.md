# Technical dossier: query.engine

Prepared for the independent review. It records what exists, how it was verified, what was
measured and what was not, with no claim that cannot be traced to a command in this repository.
Measurements are at the commit named in the "Measurement record" section.

## 1. Product purpose and use cases
query.engine is an analytical SQL database that runs embedded in a Rust program, from a command
line client, or as a network server with Rust and Python clients. It targets single machine
workloads where a small, auditable, dependency-light database is wanted: scans, joins and
aggregations over data larger than memory (operators spill to disk), with ACID transactions,
crash recovery and snapshot readers that do not block the writer. It is not a distributed
system, has one writer at a time, and has no production history. It is proprietary (LICENSE).

## 2. Languages and components
Rust 2024 edition (built with 1.97, declared minimum 1.89), a Python 3 standard library client,
Python test harness, Bash and Python tooling. Components (docs/ARCHITECTURE.md): SQL front end
(lexer, parser), binder, logical optimizer, cost based planner, vectorised executor with
spilling, storage engine (checksummed pages, WAL pager, B+tree, catalog, statistics), embedded
API, network server with token authentication, Rust and Python clients, `qe` and `qe-server`.

## 3. Size (tools/loc.py; lines are total and non-blank)
```
application, Rust (src/, excluding unit tests)     14264 total   13431 non-blank    38 files   692 fn  169 types
application, Python client                           158 total     123 non-blank     1 files    22 fn    3 types
tests, Rust unit tests inside src/                   315 total     288 non-blank     7 files    27 fn    0 types
tests, Rust integration tests (tests/)              2399 total    2270 non-blank    14 files   120 fn    3 types
tests, Python (differential harness, client tests)     967 total     866 non-blank     2 files    51 fn    5 types
benchmark program (bench/)                           494 total     470 non-blank     1 files    19 fn    2 types
Rust modules (source files under src/): 38
test functions: 24 unit, 79 integration, 6 Python client tests
```

## 4. Tests and methodology
`cargo test -j1`: 103 Rust tests at the closeout; after the Round IV independent review 112 Rust
tests (24 unit, 88 integration) plus 6 Python client tests that run
inside the network test, 0 failures. The Round IV review (docs/REVIEW.md) added a `--persist` differential
mode (SIGKILL, reopen, forced checkpoints; 300 seeds, 0 divergences) and found no wrong query results.
The size table in section 3 is from the closeout commit and was NOT remeasured after the review or
after the cross version tests (`tests/legacy_format.rs`, 2 tests, added after the 112 test run). SQLite differential evidence beyond the 2 wrapped tests: seeds
2000:2120 (24,675 statements), 5000:5600 (123,360 statements) and 3000:3012 at large scale
(2,233 statements) all gave 0 divergences in Round III; `cargo test` runs seeds 0:12 and one large
seed. Clippy: no warnings (`cargo clippy --all-targets`). Documentation link check: ok (25 files).
See docs/TESTING.md for the strategy and known gaps. docs/EVOLUTION.md indexes every documented defect with its fixing commit and test, the design changes visible in the commit log, and the open engineering problems.

## 5. Coverage
Measured with `cargo llvm-cov -j1` (LLVM 20 tools) over the whole test suite after the Round IV review
changes, at commit `4fbe988` (all 112 Rust tests passing under instrumentation): **lines 91.87% (861 of 10584 lines missed), functions 90.77%, regions 89.68%**.
At the closeout commit `6bb56c7` the figures were 91.08%, 90.51% and 88.97%.
Per file table: docs/coverage/summary.txt. Branch coverage is not measured: it needs a nightly
compiler. The CLI interactive prompt, the Docker image and the CI workflow are not exercised.

## 6. Benchmarks
Full 500,000 row run (`tools/measure.sh`), 2 vCPU Intel Xeon 2.10 GHz virtual machine, 7.8 GiB RAM,
ext4 on a virtual disk, Linux 6, load average 1.30 at start (3.21 over 5 minutes, shared host);
results are single runs: bulk load 53,000 rows/s in one transaction; scans 2.8 to 6.3 M rows/s;
hash join of 500,000 x 10,000 rows with aggregation 195 ms; full sort 610 ms (565 ms under an 8 MB
budget, 27 MB spilled); point lookup by primary key 6,800/s; autocommit commits 3,300/s with fsync;
batched 65,000 rows/s; recovery of a 203 MiB log in 489 ms; network round trip 200 us median;
process peak memory 272 MiB. No comparison with other engines.
Full tables, method and caveats: docs/BENCHMARKS.md.

## 7. Defects found and corrected
Complete list with fixes in CHANGELOG.md. Summary: seven correctness defects found by the SQLite
differential harness (null-rejection of NULLIF/COALESCE/LEAST/GREATEST, negative zero ordering,
ROUND on exact binary values, IN-subquery of only NULLs, memory starvation across operators,
aggregate spill level accumulation, NULL-key rows lost in hash join build), a parser stack
overflow found by fuzzing, a catalog cache keyed by a counter that checkpoints restart (lost
index definition, duplicate automatic row ids under concurrent writers), and savepoint cost
proportional to transaction size. Each has a regression test that fails without the fix.
In the Round IV independent review (docs/REVIEW.md) six further defects were fixed: a recovery rule that refused to open after a torn final commit, COMMIT with an open result set discarding the transaction, a server memory ceiling bypass inside one request, unauthenticated connections holding slots for 600 s, two measure.sh faults and a failed automatic checkpoint reported as a failed commit. In Round IV Clippy reported warnings in every target (library, binaries, tests, benchmark),
all fixed or locally allowed with a reason; the MSRV declaration was corrected from 1.85 to 1.89.

## 8. Security verification
docs/SECURITY.md has the model. Performed: authentication and replay tests, protocol abuse
tests, parser fuzzing, corruption and crash tests, constant time proof comparison, dependency
inventory with licences (NOTICE.md, sbom.cdx.json). Not performed: third party review or
penetration test, long fuzzing campaigns. Dependency vulnerability audit: **not run.** `cargo audit` could not be used: the RustSec advisory database is fetched from
github.com, which returned HTTP 403 from the sandbox proxy (checked with an HTTPS request), and
the cargo-audit installation was abandoned for that reason. No advisory scan of Cargo.lock has
been done; run `cargo audit` where the database is reachable (CI job `audit` does this).

## 9. Dependencies and licences
Direct runtime: crc32fast, serde_json, sha2, subtle. Development: proptest. 23 crates ship
(transitive and proc-macro build crates included), 62 including test-only crates. Licences are
permissive (MIT, Apache-2.0, BSD-3-Clause, Unlicense, Unicode-3.0 combinations); one development
only crate (`r-efi`) lists LGPL among alternatives and is not used on Linux. Full list with
versions and hashes: NOTICE.md and sbom.cdx.json (regenerate with `tools/sbom.py`; regenerated in
Round IV with no change because `Cargo.lock` did not change).

## 10. Provenance and engineering history
The software was developed for and is owned by AndMaverick LLC, in four rounds on 1 and 2 December 2026, in one repository whose commit log
(13 commits before the Round IV closeout) is the complete record and is unedited. Commits are
authored as AndMaverick. Round I built the storage engine, SQL front end, planner and
executor; Round II added the SQLite differential harness, end to end, crash and fuzz tests;
Round III added concurrency, spill and network tests, the server and clients, benchmarks and
documentation; Round IV (this closeout) added the remaining documents, link checking, Clippy
cleanliness, a corrected measurement script and re-measurement. There has been no deployment,
no customer use and no third party use. The ADRs in docs/adr were written after the decisions
they record, from the code and test evidence.

## 11. Known limitations and remaining work
docs/LIMITATIONS.md is authoritative. Principal items: correlated subqueries only as top level
WHERE conjuncts; a window partition, an IN-subquery result and DISTINCT aggregate sets must fit
in memory; one writer; no parallel query execution; no TLS and one shared token role; no VACUUM,
online backup or file format migration; Linux x86_64 only; branch coverage not measured; the
Dockerfile and CI workflow have never been run.

## 12. Environment limits of this closeout
- The independent review ended early (usage limit): the size table was not redone; coverage was remeasured afterwards (section 5). A final acceptance review then read `exec/agg.rs`, `exec/join.rs`, `exec/window.rs`, `exec/sort.rs` and `plan/cost.rs` in full, and two branches of `plan/planner.rs`; the rest of the planner, the optimizer, binder and evaluator were not read line by line (docs/REVIEW.md, 'Final acceptance review of executors and cost model'). It found and fixed one low severity defect (R5-1) and confirmed that join fan-out memory is not charged to the memory budget (docs/LIMITATIONS.md). Final acceptance suite: 115 Rust tests passing, Clippy clean; coverage was not remeasured after it, the figures above are those of `4fbe988`.
- Later verification (docs/EVOLUTION.md, section 5): differential runs on new seeds (7000:7100 small, 20,625 statements; 7500:7506 large, 1,106; `--persist` 9000:9020, 4,170) gave 0 divergences; a database and log written by an earlier commit (`481128a`) open and read correctly with the current build (`tests/legacy_format.rs`).
- No Docker daemon: the image was never built or run.
- No CI service: the workflow never ran; its commands were run locally except `docker build`.
- Advisory database unreachable: see section 8.
- Benchmarks ran on a shared 2 vCPU virtual machine (see docs/BENCHMARKS.md for load).
