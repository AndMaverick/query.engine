# Operations runbook

For running `qe-server` (or the embedded library) in a deployment. Install and container
instructions are in DEPLOYMENT.md; symptoms and fixes are in TROUBLESHOOTING.md.

## Start, stop, files
```
qe-server /var/lib/qe/main.qdb --listen 127.0.0.1:7878 --token-file /etc/qe/token \
          --temp-dir /var/lib/qe/tmp
```
* Files: `main.qdb` (pages) and `main.qdb-wal` (write-ahead log) must stay together. Never
  delete the `-wal` file of a database that was not shut down cleanly: it holds committed
  transactions.
* SIGTERM and SIGINT stop the server cleanly: new connections stop, open connections are
  closed, open transactions are rolled back, the log is checkpointed and the process exits
  with status 0 (verified in tests/network.rs). SIGKILL, power loss and OOM kills are also
  safe: committed transactions survive and uncommitted ones vanish (tests/crash.rs and the
  `server_process_survives_sigkill` test). The next start replays the log, which takes time
  proportional to its size (BENCHMARKS.md, recovery: 203 MiB of log recovered in under a second
  on the benchmark machine).
* Only one process may open a database file. A second start fails with `locked by another
  process`.

## Configuration reference
| Option | Default | Notes |
| --- | --- | --- |
| `--listen` | `127.0.0.1:7878` | bind to loopback unless a tunnel or proxy fronts it |
| `--token-file` / `QE_TOKEN` | none | at least 16 characters; required unless `--no-auth` on loopback |
| `--max-connections` | 64 | each connection is a thread |
| `--max-memory` | 1gb | ceiling on any connection's `memory_limit` |
| `--max-result-rows` | 1000000 | per statement |
| `--idle-timeout` | 600 s | connections with no open transaction |
| `--txn-idle-timeout` | 60 s | connections with an open transaction are rolled back and closed |
| `--auth-timeout` | 10 s | a connection that has not authenticated by then is closed; before authentication a request line may be at most 4096 bytes |
| `--temp-dir` | system temp directory | spill files; needs free space for the largest sort or join |
| `--no-sync` | off | skips fsync: faster, loses recent commits on power loss |
Per connection settings (`SET memory_limit`, `statement_timeout`, ...) are described in API.md.
Total memory budget: roughly `max_connections` times the per query `memory_limit`, plus
the buffer pool (4096 pages, 16 MiB, per database) plus connection threads. Size
`--max-memory` and `--max-connections` so that product fits the machine.

## Health and monitoring
There is no metrics endpoint and no log. Use SQL:
* Liveness: `{"op":"ping"}` (or `Client::ping`) answers `PONG`.
* `PRAGMA stats`: `page_count`, `free_pages`, `wal_frames`, `commit_seq`, `active_readers`,
  `checkpoint_failures`, `buffer_pool_hits`, `buffer_pool_misses`, `statements_executed`.
  * `checkpoint_failures` counts automatic checkpoints that failed after their commit was
    already durable (the commit is reported as successful and the next commit retries); a
    non zero value means the data file could not be written, check disk space and errors.
  * `wal_frames` should return to near zero after checkpoints. If it grows without bound,
    a long running reader (`active_readers` greater than zero) is blocking checkpoints.
  * A low hit ratio of buffer pool hits to misses means the working set exceeds the pool.
* `PRAGMA settings`: the connection's effective settings.
* Query level: `EXPLAIN ANALYZE SELECT ...` prints per operator rows and time, peak memory
  and bytes spilled. Responses to `SELECT` also carry `stats` (elapsed, peak memory, spilled).
* Supervisors can watch the process, the listening port, the free space of the data and
  temp directories, and the size of the `-wal` file.

## Routine tasks
* **Statistics**: run `ANALYZE` after large loads or changes of data shape so the optimizer
  has current row counts, most common values and histograms. Without it fixed heuristics are
  used.
* **Integrity check**: `PRAGMA integrity_check` over a connection (not inside a transaction)
  returns `ok` or a list of problems; it reads every page and verifies every checksum. With the
  server stopped: `qe main.qdb --check` (exit status 0 means healthy). Schedule it after
  restores and periodically; on the 500,000 row benchmark database it took under a second
  (BENCHMARKS.md).
* **Checkpoint**: automatic every 2048 log frames (about 8.5 MiB) when no reader is active.
  `PRAGMA checkpoint` forces one (`deferred` is returned while readers are active).
* **Backup**: there is no online backup. Stop the server (clean stop leaves the page file
  complete and the log empty), copy `main.qdb`, start again. A copy of the page file taken
  while the server runs is not guaranteed consistent. Verify a backup by opening the copy with
  `qe copy.qdb --check`.
* **Restore**: replace the file, delete any stale `-wal` belonging to the old file, start,
  run `--check`.
* **Space**: the file never shrinks (no VACUUM). Deleted rows free pages that later inserts
  reuse. To reclaim space, create a new database and copy the tables with `INSERT ... SELECT`
  through two connections or a script.
* **Upgrades**: the file format is version 1 and there is no migration tool. Keep a backup before
  installing a new build and read CHANGELOG.md for format changes.

## Capacity guidance (measured on the benchmark machine, see BENCHMARKS.md)
Throughput numbers depend on the hardware; treat them as order of magnitude. Commit rate with
fsync is bounded by the disk's flush latency (one fsync per commit); batching rows into
transactions of hundreds or thousands of rows is the way to load data fast.
