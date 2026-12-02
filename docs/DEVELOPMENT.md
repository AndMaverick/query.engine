# Development guide

## Requirements
Rust 1.97 (what the project is built and tested with; declared minimum 1.89), a C linker, Linux x86_64. For the
differential tests and the Python client tests: Python 3 with the standard `sqlite3` module.
Optional: `cargo-llvm-cov` and LLVM 19 or newer tools for coverage, `cargo-audit` for advisories.

## Build and run
```
cargo build --release                      # target/release/qe and target/release/qe-server
target/release/qe my.qdb -c "SELECT 1"
target/release/qe-server my.qdb --listen 127.0.0.1:7878 --no-auth
```

## Test
```
cargo test -j1                  # everything, about 50 seconds on 2 CPUs
cargo test -j1 --test spill     # one file
QE_DIFF_SEEDS=0:200 cargo test -j1 --test differential   # deeper differential run
python3 tests/diff/diff.py --qe target/release/qe --seeds 0:100 [--scale large]
```
Use `-j1` on shared machines: the suite is not CPU bound and parallel compiles slow others.
The tests need `python3`; set `QE_SKIP_PYTHON=1` to skip the Python-based tests explicitly (they
fail loudly otherwise). See TESTING.md for what each file covers.

## Benchmarks and measurements
`tools/measure.sh` records hardware and load, runs `cargo test` and the benchmark and writes
`bench/results/`; it exits non-zero if either fails. `QE_BENCH_QUICK=1 cargo bench --bench qe_bench` is a 50,000 row
smoke run. BENCHMARKS.md explains every workload.

## Coverage
```
cargo install cargo-llvm-cov --locked
LLVM_COV=/usr/lib/llvm-20/bin/llvm-cov LLVM_PROFDATA=/usr/lib/llvm-20/bin/llvm-profdata \
  cargo llvm-cov -j1 --no-report -- --test-threads=2
cargo llvm-cov report --summary-only
```
The LLVM tools must be at least as new as the compiler's LLVM profile format (Rust 1.97 writes
raw profile version 10; LLVM 18's `llvm-profdata` cannot read it, LLVM 20's can).

## Conventions
* `cargo build` must be warning free. Public items have doc comments where behaviour is not
  obvious; module headers (`//!`) describe design and limits.
* A bug fix comes with a regression test that fails without the fix. Harness-found failures
  are saved by `diff.py` as reproducing SQL scripts under `tests/diff/failures/`
  (ignored by git); turn the minimal case into a test in `tests/e2e.rs`.
* New SQL features need: parser test, e2e test with hand-written expected results, differential
  coverage if SQLite supports the feature, and a line in docs/API.md.
* No new dependencies without an entry in NOTICE.md and `sbom.cdx.json` (regenerate with
  `tools/sbom.py`) and an ADR if the choice is architectural.
* Documents must describe implemented and verified behaviour only. Unmeasured things are
  stated as unmeasured.

## Layout
See ARCHITECTURE.md, section "Source layout".

## Adding things
* *A scalar function*: `ScalarFn` in `src/plan/expr.rs`, binder arm in `src/plan/binder.rs`,
  kernel in `src/plan/eval.rs`; the vectorised and scalar paths must agree (unit test).
* *A physical operator*: variant in `src/plan/physical.rs`, planner rule with a cost in
  `src/plan/planner.rs`, operator in `src/exec/`, memory budget through `ExecCtx::with_budget`
  if it buffers, spill test in `tests/spill.rs`.
* *A server request type*: `handle` in `src/server.rs`, client methods in `src/client.rs` and
  `clients/python/qeclient.py`, section in API.md, test in `tests/network.rs`.
