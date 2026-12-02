# query.engine status

Round IV closeout complete, independent review (docs/REVIEW.md) plus a final acceptance review of the executors and cost model (same file). Feature frozen. New software developed in 2026. No production use, no external users, no third party review. Proprietary, see LICENSE. The dossier (DOSSIER.md) is the authoritative record of measurements; this file is the short form.

## Verified
- Final acceptance run: `cargo test -j1` 115 Rust tests (24 unit, 91 integration in 16 files: the 88 of the review, 2 in `tests/legacy_format.rs`, 1 in `tests/review_final.rs`) plus the Python client test inside the network test, all passing; `cargo clippy --all-targets` no warnings. One low severity defect fixed (R5-1, ROWS frame offsets near i64::MAX); join fan-out memory not charged to the budget is documented in docs/LIMITATIONS.md. Differential seeds 9000:9040 small and 9100:9102 large on the rebuilt release binary: 0 divergences. Full 500,000 row rerun recorded in docs/BENCHMARKS.md (machine was busier, most figures slower, no isolated rerun).
- `cargo test -j1` after the review (before the final acceptance run): 112 Rust tests (24 unit, 88 integration in 15 files), all passing; at closeout it was 103 (24 unit, 79 integration in 14 files) plus 6 Python client tests run inside the network test, all passing, also under coverage instrumentation. Differential harness: 0 divergences in every run (seeds 0:12 plus a large seed inside `cargo test`; manual runs of 24,675, 123,360 and 2,233 statements in Round III).
- `cargo clippy --all-targets`: no warnings. `python3 tools/check_links.py`: ok (25 Markdown files; also a test and a CI step).
- `tools/measure.sh` now exits non-zero when tests or the benchmark fail, through its pipes (proof tests in tests/measure_script.rs).
- Coverage (cargo llvm-cov -j1, LLVM 20 tools, all 112 tests, measured at `4fbe988` after the review changes): lines 91.87 percent, functions 90.77 percent, regions 89.68 percent (closeout `6bb56c7`: 91.08, 90.51, 88.97); table in docs/coverage/summary.txt. Branch coverage NOT measured (needs nightly).
- Extra verification (docs/EVOLUTION.md, section 5): differential seeds 7000:7100 (20,625 statements), large 7500:7506 (1,106) and `--persist` 9000:9020 (4,170): 0 divergences. Database and log written by commit `481128a` open and read correctly with the current build; 2 new tests in `tests/legacy_format.rs` (run alone, passing).
- Size (tools/loc.py): application Rust 14,264 lines (13,431 non-blank) in 38 files, 692 fn, 169 types; Python client 158; Rust unit tests inside src 315; Rust integration tests 2,399; Python tests 967; benchmark program 494.
- Full 500,000 row benchmark run once, load average 1.30 at start (3.21 over 5 minutes): bulk load 53,000 rows/s, hash join 500,000 x 10,000 with aggregation 195 ms, sort 610 ms, point lookup 6,800/s, 3,300 fsync commits/s, 203 MiB log recovered in 489 ms. Details and caveats: docs/BENCHMARKS.md, raw in bench/results/.

## Independent review (docs/REVIEW.md)
Found and fixed, each with a regression test seen failing first: torn final commit with out of order write back made the database unopenable (medium); COMMIT with an open result set destroyed the transaction (medium); server memory ceiling bypass inside one script request (medium); unauthenticated connections held slots for 600 s with a 16 MiB line limit (medium); measure.sh absolute output dir and quick run overwriting latest.json (low); failed auto checkpoint reported as failed COMMIT (low); two documentation figures (low). No wrong query result found. No open confirmed defects.
Final acceptance review read exec/agg.rs, exec/join.rs, exec/window.rs, exec/sort.rs and plan/cost.rs in full (one low defect fixed, R5-1); still not read: most of plan/planner.rs, optimizer.rs, binder.rs, eval.rs, exec/mod.rs, memory.rs, scan.rs, misc.rs (details in docs/REVIEW.md). Coverage was remeasured at 4fbe988 (not after R5-1). The benchmark rerun was made under contention and is not a reproducibility comparison. cargo audit, Docker and CI remain unexecuted.

## Defects fixed (CHANGELOG.md has the full history)
Round IV: none new in the engine. Clippy warnings fixed (no behaviour change); rust-version corrected 1.85 to 1.89; measure.sh swallowing failures fixed. Round III: catalog cache keyed by a counter that checkpoints restart (lost index definition, duplicate automatic row ids), savepoint cost proportional to transaction size.

## Not executed (environment)
- `cargo audit`: advisory database (github.com) returns HTTP 403 through the sandbox proxy; no dependency vulnerability scan has been done.
- Dockerfile never built (no Docker daemon); CI workflow never run (no CI service); the same commands were run locally except `docker build`.
- Branch coverage; builds on a 1.89 toolchain (built with 1.97); non-Linux platforms.

## Known limitations
docs/LIMITATIONS.md. Main: correlated subqueries only as top level WHERE conjuncts, no parallel execution, one writer, window partition and IN-subquery results must fit in memory, no TLS, one shared token and role, no VACUUM, online backup or format migration, Linux only.

## Run
- Defect index, design history, open problems: docs/EVOLUTION.md
- Tests: `cargo test -j1`; lint: `cargo clippy --all-targets`; links: `python3 tools/check_links.py`
- Differential: `python3 tests/diff/diff.py --qe target/release/qe --seeds 0:100` (add `--scale large`)
- Measurement: `tools/measure.sh` (add `--quick`, `--no-tests`); benchmark alone: `cargo bench --bench qe_bench`
- Server: `target/release/qe-server my.qdb --listen 127.0.0.1:7878 --token-file token`; CLI: `target/release/qe my.db -c "SELECT 1"`
