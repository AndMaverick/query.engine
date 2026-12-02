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
@LOC@

## 4. Tests and methodology
@TESTS@
See docs/TESTING.md for the strategy and known gaps.

## 5. Coverage
@COV@

## 6. Benchmarks
@BENCH@
Full tables, method and caveats: docs/BENCHMARKS.md.

## 7. Defects found and corrected
Complete list with fixes in CHANGELOG.md. Summary: seven correctness defects found by the SQLite
differential harness (null-rejection of NULLIF/COALESCE/LEAST/GREATEST, negative zero ordering,
ROUND on exact binary values, IN-subquery of only NULLs, memory starvation across operators,
aggregate spill level accumulation, NULL-key rows lost in hash join build), a parser stack
overflow found by fuzzing, a catalog cache keyed by a counter that checkpoints restart (lost
index definition, duplicate automatic row ids under concurrent writers), and savepoint cost
proportional to transaction size. Each has a regression test that fails without the fix.
In Round IV Clippy reported warnings in every target (library, binaries, tests, benchmark),
all fixed or locally allowed with a reason; the MSRV declaration was corrected from 1.85 to 1.89.

## 8. Security verification
docs/SECURITY.md has the model. Performed: authentication and replay tests, protocol abuse
tests, parser fuzzing, corruption and crash tests, constant time proof comparison, dependency
inventory with licences (NOTICE.md, sbom.cdx.json). Not performed: third party review or
penetration test, long fuzzing campaigns. Dependency vulnerability audit: @AUDIT@

## 9. Dependencies and licences
Direct runtime: crc32fast, serde_json, sha2, subtle. Development: proptest. 23 crates ship
(transitive and proc-macro build crates included), 62 including test-only crates. Licences are
permissive (MIT, Apache-2.0, BSD-3-Clause, Unlicense, Unicode-3.0 combinations); one development
only crate (`r-efi`) lists LGPL among alternatives and is not used on Linux. Full list with
versions and hashes: NOTICE.md and sbom.cdx.json (regenerate with `tools/sbom.py`; regenerated in
Round IV with no change because `Cargo.lock` did not change).

## 10. Provenance and engineering history
The software was written by an AI coding agent (Claude) working for AndMaverick LLC in
supervised sessions, in four rounds on 1 and 2 December 2026, in one repository whose commit log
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
- No Docker daemon: the image was never built or run.
- No CI service: the workflow never ran; its commands were run locally except `docker build`.
- Advisory database unreachable: see section 8.
- Benchmarks ran on a shared 2 vCPU virtual machine (see docs/BENCHMARKS.md for load).
