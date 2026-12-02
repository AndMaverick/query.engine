# Known limitations

Everything below was observed or follows directly from the implementation. None of it is
hidden by the tests: where a limit is enforced there is a test for the failure mode, and the
SQLite differential harness counts the statements it cannot compare.

## Maturity
* New software developed in 2026. No production deployment, no external users, no
  third-party security review, no long soak test. All evidence is the repository's own tests
  and measurements (TESTING.md, BENCHMARKS.md).
* Tested on Linux x86_64 only. The pager uses Unix file APIs (`pread`/`pwrite`, `flock`), so
  other platforms do not build.
* Built and tested with Rust 1.97. `rust-version = "1.89"` in `Cargo.toml` is the declared
  minimum (file locking needs it, as Clippy reported); it has not been verified by building
  with a 1.89 toolchain.
* Coverage: line, function and region coverage are measured. Branch coverage is not measured
  (the instrumentation needs a nightly compiler, which was not available).
* No comparative benchmarks against other database engines have been run, so no claim is made
  about relative performance.

## SQL surface
* Correlated subqueries are supported only as top level conjuncts of `WHERE`: `EXISTS`,
  `NOT EXISTS` and positive `IN`. Elsewhere (select list, `HAVING`, `NOT IN`, under `OR`) the
  answer is an `UNSUPPORTED` error. In the differential harness this is the largest category
  of uncompared statements (2.2 to 2.5 percent of generated statements in the runs recorded in TESTING.md).
* Not implemented: `ALTER TABLE`, views, triggers, foreign keys, `CHECK` constraints,
  `ON CONFLICT` and `RETURNING`, `WITH RECURSIVE`, `NATURAL JOIN`, `LIKE ... ESCAPE`, `USING`
  with `FULL JOIN`, `DISTINCT` inside window functions, `RANGE` frames with offsets, date and
  time functions, `random()`, `group_concat`, hexadecimal literals, collations.
* Strict typing: comparing `TEXT` with a number, or storing text in an `INTEGER` column, is an
  error rather than an implicit conversion.
* `UPDATE` applies row by row, so an update that creates transient unique conflicts (for
  example `SET id = id + 1` on a unique column) can fail even where the final state is valid.
* Parser caps: nesting depth 128, operator chain 1000, set operation or join chain about 250.
  Deeper input returns a `PARSE` error.
* Window output columns have generated names such as `sum#0`.

## Memory and spilling
* A single window partition, an `IN (subquery)` result set and the per-group sets of a
  `DISTINCT` aggregate must fit in memory. The first two fail with `RESOURCE` when they exceed
  the budget; the `DISTINCT` aggregate sets can exceed it (measured: 2.5 MB held under a
  512 KiB limit in tests/spill.rs).
* A single join key with very many rows on the build side can raise `RESOURCE` ("heavy key
  skew") even after recursive repartitioning.
* Memory accounting is an estimate of row sizes charged by each operator. It is not an
  allocator limit and not a guarantee on process resident memory. Tests assert peaks stay
  within 3 times the budget; they do not prove a bound.
* The pairs a join produces for one input batch are not charged to the memory budget: the nested
  loop join holds every pair of one left batch and the hash join every pair of one probe batch
  before emitting them. A join with a large fan-out (a cross join of two large tables, or one
  key repeated many times on both sides) can use far more memory than `memory_limit` says
  (measured: 6,000 by 6,000 rows under a 1 MB limit, peak accounted 176 bytes, about 150 MB
  resident).
* `ORDER BY ... LIMIT n` uses a bounded top-N heap only when the planner estimates it fits
  in half the budget; its memory is not tracked.

## Concurrency and transactions
* One writer at a time. A connection with an open write transaction blocks every other
  writer until it commits, rolls back, is dropped, or (server only) times out after the idle
  transaction timeout.
* No parallel query execution: each query runs on one thread.
* Isolation is snapshot isolation. A transaction that read data and then writes after another
  writer committed fails with `TXN` and must be retried by the application.
* One database file is opened by one process at a time (exclusive file lock).
* `BEGIN` takes the writer gate at the first modifying statement, not at `BEGIN`.

## Storage
* B+tree deletion does not rebalance or merge pages. Empty leaves stay linked and are skipped
  by scans; freed overflow and index pages are reused through the free list, but the file
  never shrinks and there is no `VACUUM`.
* Keys are limited to 400 bytes; a row value larger than 800 bytes moves to overflow pages.
* The database file format is version 1 with no migration path yet.
* No online backup. Back up by stopping the server (a clean stop checkpoints the log) and
  copying the database file, or by `SELECT`ing the data out.
* A transaction may dirty at most 65536 pages (256 MiB); larger transactions fail with
  `RESOURCE` and must be committed in batches.
* Page checksums detect corruption; there is no repair tool beyond restoring a backup.
* Recovery cannot tell a torn final commit from bit rot inside the final, newest commit of the log: both are dropped (the commit was either never acknowledged or is the newest one). Damage followed by a later commit is reported as `CORRUPTION`.
* A failed automatic checkpoint (disk full, I/O error) is not reported by the COMMIT that triggered it; it is counted in `PRAGMA stats` as `checkpoint_failures` and retried by the next commit.

## Network server
* No encryption. Use loopback, an SSH tunnel, a VPN or a TLS terminating proxy.
* One shared secret token and one role: any authenticated client can run any statement,
  including `DROP TABLE`, and can lower (not raise past the server cap) its own memory limit.
* Results are materialised per request and capped at 1,000,000 rows by default; there is no
  streaming cursor, and no prepared statement handle on the wire (parameters are bound per
  request).
* JSON carries integers as numbers: clients that decode JSON numbers as doubles lose precision
  above 2^53 (the Rust and Python clients do not). NaN and infinities are sent as null.
* One thread per connection; the default limit is 64 connections.
* The server does not log. Operators who need an audit trail must log at a proxy.

## Not measured
* Behaviour on databases larger than the benchmark size (500,000 fact rows, about 40 MiB).
* Behaviour on spinning disks or network file systems.
* Performance with more than 2 CPUs.
