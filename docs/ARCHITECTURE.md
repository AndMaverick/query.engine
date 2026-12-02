# Architecture

query.engine is an analytical SQL database written in Rust. It runs embedded (a library with a
`Database` and `Connection` API), from a command line client (`qe`), and as a network
server (`qe-server`) with Rust and Python clients. This document describes the system as
implemented; every statement here is covered by a test or by the code it names.

## 1. Layers

```
  clients                  qe (CLI)      Rust client      Python client (qeclient.py)
                              |               |                    |
                              |               +----- TCP, JSON lines, challenge response auth
                              |                                    |
  server           src/server.rs (thread per connection) <---------+
                              |
  API              src/db.rs   Database, Connection, Prepared, ResultSet
                              |
  SQL              src/sql/    lexer -> parser -> AST
                              |
  planning         src/plan/   binder -> logical plan -> optimizer -> cost based planner -> physical plan
                              |
  execution        src/exec/   pull based operators over column-major batches, per query memory budget, spill files
                              |
  storage          src/storage/  table/index layer -> B+tree -> pager (buffer pool, WAL, snapshots) -> files
```

Each layer only calls downwards. The network server is a thin adapter: it owns one
`Connection` per TCP connection and does no SQL processing of its own.

## 2. Statement life cycle

```
 SQL text
   |  sql::lexer      tokens with 1-based line and column
   |  sql::parser     recursive descent, bounded nesting (128) and chain length (1000)
   v
 AST (sql::ast)
   |  plan::binder    name resolution, type inference, parameter binding, function resolution
   v
 LogicalPlan (plan::logical)
   |  plan::optimizer decorrelation of EXISTS / IN into semi and anti joins, constant folding,
   |                  predicate pushdown with outer join simplification, projection merging,
   |                  column pruning, common subexpression elimination
   v
 LogicalPlan (optimised)
   |  plan::planner   access path choice (scan, rowid range, index range), join ordering
   |  plan::cost      (dynamic programming up to 10 relations, greedy above), join algorithm choice
   v
 PhysicalPlan (plan::physical)
   |  exec::build     operator tree
   v
 Operator::next() -> Batch ... -> ResultSet (db.rs)
```

`EXPLAIN` renders the physical plan with estimated rows and cost; `EXPLAIN ANALYZE` also runs
it and prints actual rows, time per operator, peak query memory and bytes spilled.

## 3. Storage

All persistent state is in two files: `<name>` (the page file) and `<name>-wal`.

* **Pages.** 4 KiB. Every page starts with a CRC32 of the rest of the page. A page that fails
  its checksum is reported as `CORRUPTION` when read.
* **Pager** (`storage/pager.rs`). Owns the file, a sharded buffer pool (default 4096 pages),
  the write-ahead log and the in-memory WAL index.
  * *Commit*: the pages a transaction changed are appended to the WAL as full page images
    followed by a commit marker (the last frame of the batch carries the database size), then
    fsynced. The page file is untouched.
  * *Checkpoint*: when the WAL reaches `checkpoint_frames` (default 2048) and no reader is
    active, the newest image of each page is copied into the page file, fsynced, and the WAL is
    reset with a fresh random salt so old frames can never be replayed. A clean close
    checkpoints too.
  * *Recovery* (on open): frames are replayed up to the last complete commit. A torn tail
    (partial commit, trailing garbage) is discarded, including a batch whose pages reached the
    disk out of order (a damaged frame followed by valid frames of the same final batch: that
    commit was never acknowledged). A damaged frame followed by a frame of a LATER batch proves
    the damaged batch was acknowledged, so it is not silently dropped: it is reported as
    `CORRUPTION`. A crash in the middle of a checkpoint is safe because the log is only reset
    after the page file is synced and replay is idempotent (tests/crash.rs).
  * *Snapshots*: a reader records the commit sequence number at its start and resolves every
    page through the WAL index at that sequence number, so it sees exactly the state of one
    commit regardless of concurrent writers. A checkpoint is deferred while any reader is active.
  * *Single writer*: one write transaction at a time, serialised by a gate. A second writer
    waits (bounded by `statement_timeout` when set).
  * File lock: the page file is locked exclusively while open; a second process gets a `TXN`
    error "locked by another process".
* **B+tree** (`storage/btree.rs`). Byte-string keys in memcmp order, variable length values.
  Leaves are chained for range scans. Values above 800 bytes live in overflow page chains.
  The root page id never changes. Deletion does not rebalance (see LIMITATIONS).
* **Tables and indexes** (`storage/table.rs`, `catalog.rs`). A table is a B+tree keyed by a
  64-bit rowid (an `INTEGER PRIMARY KEY` column is the rowid). Secondary and unique indexes
  are B+trees whose keys are order-preserving encodings of the indexed values plus the rowid.
  The catalog is a B+tree from table name to its serialised definition, which embeds its
  indexes and optimizer statistics.
* **Statistics.** `ANALYZE` samples up to 200000 rows per table and stores, per column, the
  distinct count, null count, min and max, 8 most common values and a 32 bucket equi-depth
  histogram. The cost model uses them when present and fixed heuristics otherwise.

## 4. Execution

* **Data flow.** Operators implement `next() -> Option<Batch>`. A `Batch` is column-major with up
  to 1024 rows (`batch_size` setting). Expressions are evaluated by a vectorised interpreter
  over columns, with a scalar interpreter that is tested for agreement with it.
* **Operators.** Table scan, rowid range scan, index range scan, filter, projection, limit,
  sort (external merge sort), top-N (bounded heap), hash aggregate, distinct, set operations,
  hash join, merge join, block nested loop join, window functions.
* **Join types.** inner, left, right, full, semi, anti, each under all three algorithms.
* **Memory budget.** Each query has a budget (`memory_limit`, default 256 MiB) and each
  buffering operator gets its own share of it, so one operator cannot starve the others.
  Sort, hash aggregate, distinct, set operations, hash join, the sorts feeding a merge join and block nested loop
  join spill to temporary files in `temp_dir` when their share is exhausted. The Grace hash
  join and the hash aggregate repartition recursively. Spill files live in one directory per
  query that is removed when the result set is dropped, whether the query finished, failed or
  was abandoned.
* **Operators that do not spill**: a single window partition, the result set of an
  `IN (subquery)`, the sets of a `DISTINCT` aggregate. They fail with a `RESOURCE` error (or,
  for DISTINCT aggregate sets, exceed the budget) instead of growing without bound where the
  budget is enforced; see LIMITATIONS.
* **Timeouts.** `statement_timeout` is checked between batches and while waiting for the
  writer gate.

## 5. Transactions and concurrency

* Any number of connections read concurrently. An autocommit statement reads one snapshot.
* `BEGIN` takes a read snapshot. The transaction becomes the writer on its first modifying
  statement. If another writer committed since the snapshot, that statement fails with `TXN`
  ("another writer committed since this transaction began"), which prevents lost updates; the
  application rolls back and retries. This is snapshot isolation with first-writer-wins at
  transaction granularity.
* A failing statement inside a transaction is rolled back to a statement savepoint and the
  transaction stays usable. Constraint violations never leave partial rows.
* Dropping a `Connection` (or closing its TCP connection) with an open transaction rolls it
  back and releases the writer gate.

## 6. Network server

`src/server.rs`: a listener thread plus one thread per connection (blocking I/O, std only).
Line delimited JSON requests and responses, a per-connection nonce and challenge response
authentication, limits on connections, line size, result rows and per-connection memory, idle
and idle-transaction timeouts, and orderly shutdown on SIGINT/SIGTERM in `qe-server`.
Protocol details are in `docs/API.md`; threat model in `SECURITY.md`.

## 7. Source layout

| Path | Contents |
| --- | --- |
| `src/sql/` | lexer, AST, parser |
| `src/plan/` | binder, logical plan, optimizer, cost model, planner, physical plan, expression evaluation, EXPLAIN |
| `src/exec/` | operators, memory accounting and spill files |
| `src/storage/` | page format, pager, B+tree, table and index maintenance, catalog |
| `src/db.rs` | embedded API, DML, DDL, transactions, settings, PRAGMA |
| `src/server.rs`, `src/wire.rs`, `src/client.rs` | network server, protocol encoding, Rust client |
| `src/bin/qe.rs`, `src/bin/qe-server.rs` | command line client and server executables |
| `clients/python/` | Python client and its tests |
| `tests/` | integration, concurrency, spill, crash, fuzz, network, differential tests |
| `bench/` | benchmark program and recorded results |
| `tools/` | measurement script |
