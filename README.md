# query.engine

An analytical SQL database in Rust: embedded library, command line client (`qe`) and a network server (`qe-server`) with Rust and Python clients. Write-ahead log with snapshot readers, checksummed pages, cost based optimizer, vectorised execution with spilling to disk. New software (2026), no production use. Proprietary, see LICENSE.

## Quick start
```
cargo build --release
target/release/qe demo.qdb -c "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT); INSERT INTO t (name) VALUES ('ann'); SELECT * FROM t"
head -c 24 /dev/urandom | base64 > token
target/release/qe-server demo.qdb --listen 127.0.0.1:7878 --token-file token
```
Python: `import qeclient; db = qeclient.connect("127.0.0.1", 7878, token=open("token").read().strip())` (see clients/python).

## Documents
docs/ARCHITECTURE.md, docs/API.md, docs/SECURITY.md, docs/LIMITATIONS.md, docs/OPERATIONS.md, docs/TROUBLESHOOTING.md, docs/DEVELOPMENT.md, docs/adr, docs/TESTING.md, docs/BENCHMARKS.md, docs/DEPLOYMENT.md, CHANGELOG.md, docs/EVOLUTION.md (defect index, design history, open problems, reproducibility), DOSSIER.md (measured size, tests, coverage, benchmarks), STATUS.md (current state).
Tests: `cargo test -j1`. Benchmarks: `QE_BENCH_QUICK=1 cargo bench --bench qe_bench`.
