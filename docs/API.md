# API reference

Four interfaces: the SQL dialect, the embedded Rust API, the network protocol (with the Rust
and Python clients), and the command line tools. Everything listed here is exercised by the
test suite (see TESTING.md).

## 1. SQL

The dialect follows SQLite semantics for NULL handling and operator precedence, with stricter
typing. Anything not listed returns a `PARSE`, `SEMANTIC` or `UNSUPPORTED` error; it never
silently does something else.

### Types
`INTEGER` (64 bit; aliases INT, BIGINT, SMALLINT, TINYINT), `REAL` (64 bit float; FLOAT, DOUBLE),
`TEXT` (UTF-8; VARCHAR, CHAR, STRING), `BOOLEAN` (BOOL). Values are checked against the column
type on insert and update: inserting text into an INTEGER column is a `TYPE` error. Comparing
TEXT with a number is a `TYPE` error. Integer overflow is a `RUNTIME` error. Integer division
truncates toward zero; division by zero yields NULL. `CAST` follows prefix parsing rules
(`CAST('12abc' AS INTEGER)` is 12). `LIKE` is case sensitive (`%` and `_`, no `ESCAPE`).
`ROUND` rounds half away from zero.

### Statements
```
SELECT [DISTINCT] expr [AS alias], ... FROM source [, source ...] [WHERE e] [GROUP BY e, ...]
       [HAVING e] [ORDER BY e [ASC|DESC] [NULLS FIRST|LAST], ...] [LIMIT n] [OFFSET n]
WITH name [(cols)] AS (query), ... SELECT ...
query UNION [ALL] | INTERSECT | EXCEPT query          VALUES (...), (...)
source:  table [AS a] | (query) AS a | source [INNER|LEFT|RIGHT|FULL|CROSS] JOIN source ON e | USING (cols)
INSERT INTO t [(cols)] VALUES (...), ... | SELECT ...
UPDATE t SET c = e, ... [WHERE e]            DELETE FROM t [WHERE e]
CREATE TABLE [IF NOT EXISTS] t (col type [NOT NULL] [PRIMARY KEY] [UNIQUE] [DEFAULT literal], ...,
       [PRIMARY KEY (cols)], [UNIQUE (cols)])
CREATE [UNIQUE] INDEX [IF NOT EXISTS] i ON t (cols)       DROP TABLE|INDEX [IF EXISTS] name
BEGIN | COMMIT | ROLLBACK                                   ANALYZE [table]
EXPLAIN [ANALYZE] SELECT|INSERT|UPDATE|DELETE ...           (ANALYZE only for SELECT)
SET name = value        SHOW TABLES | SHOW INDEXES        DESCRIBE table
PRAGMA integrity_check | checkpoint | stats | settings | table_info(t)
```
Statement parameters are `?` placeholders bound by position. An `INTEGER PRIMARY KEY` column
is an alias for the row id (auto-assigned when omitted). Other primary keys create a unique
index.

### Expressions
Arithmetic `+ - * / %`, concatenation `||`, comparison, `AND OR NOT`, `IS [NOT] NULL`,
`IS [NOT] DISTINCT FROM`, `[NOT] BETWEEN`, `[NOT] IN (list | subquery)`, `[NOT] LIKE`, `CASE`
(simple and searched), `CAST`, scalar subqueries, `EXISTS`.

Scalar functions: `abs length lower upper substr/substring trim ltrim rtrim replace round
coalesce/ifnull nullif instr` and multi-argument `min`/`max`.
Aggregates: `count(*) count sum avg min max`, each with `DISTINCT` for `count/sum/avg`.
Window functions (`OVER ([PARTITION BY ...] [ORDER BY ...] [ROWS frame])`): `row_number rank
dense_rank ntile lag lead first_value last_value` and the aggregates above. Window output
columns are named like `sum#0`.

### Settings (`SET name = value`, per connection; see `PRAGMA settings`)
| Name | Default | Meaning |
| --- | --- | --- |
| `memory_limit` | 256mb | per query memory budget; buffering operators spill beyond it. Accepts `kb`, `mb`, `gb`. Quote sizes: `SET memory_limit = '64mb'` |
| `join_algo` | auto | `auto`, `hash`, `merge`, `nested_loop` |
| `use_indexes` | on | allow index range scans |
| `join_reorder` | on | cost based join ordering |
| `optimizer` | on | logical rewrite rules |
| `batch_size` | 1024 | rows per batch, 1 to 65536 |
| `statement_timeout` | 0 | milliseconds; 0 means none. Also bounds the wait for the writer lock |

### Error classes
`PARSE` (with line and column), `SEMANTIC`, `TYPE`, `CONSTRAINT`, `CATALOG`, `UNSUPPORTED`,
`RUNTIME`, `RESOURCE`, `CORRUPTION`, `TXN`, `AUTH`, `PROTOCOL`, `IO`. The class is stable;
messages are not.

## 2. Embedded Rust API (`query_engine::db`)

```rust
use query_engine::db::{Config, Database};
use query_engine::value::Value;

let db = Database::open("my.qdb", Config::default())?;     // ":memory:" for a private temporary database
let mut conn = db.connect();                                // cheap; one per thread
conn.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT)")?;
conn.execute_params("INSERT INTO t (name) VALUES (?)", &[Value::text("ann")])?;
let rows = conn.query("SELECT id, name FROM t")?;           // Vec<Vec<Value>>
let stmt = conn.prepare("SELECT name FROM t WHERE id = ?")?;
let out = conn.run(&stmt, &[Value::Int(1)])?;               // Output::Rows(ResultSet) | Affected(n) | Done(msg)
```

* `Database::open(path, Config)` opens or creates a database and runs crash recovery. The file
  is locked for the life of the `Database`; a second open (same or other process) fails
  with a `TXN` error. `Config { sync, pool_pages, checkpoint_frames, max_dirty_pages,
  temp_dir, settings }`. `sync: false` skips fsync and is not crash safe.
* `Database::connect()` returns a `Connection`. Connections are independent: separate
  settings, separate transaction state. Share the `Arc<Database>` across threads, not a
  `Connection`.
* `Connection::execute(sql)`, `execute_params`, `prepare` + `run`, `script` (several
  statements, collects outputs), `script_with` (callback per statement), `query` (rows).
* `ResultSet` is lazy: `next_batch()`, `next_row()`, `collect()`, `stats()` (rows, elapsed,
  peak memory, bytes spilled). Dropping it removes its spill files. Within an explicit write
  transaction results are materialised first.
* `Database::checkpoint()`, `integrity_check()`, `pager()`.
* Do not hold two `Connection`s on one thread when one has an open write transaction and the
  other writes: the second waits for the first forever (set `statement_timeout` to bound
  the wait).
* Errors are `query_engine::error::Error`; `err.code()` gives the stable class string.

## 3. Network protocol (version 1)

Transport: TCP, UTF-8, one JSON object per line (`\n`), request and response strictly
alternating. Maximum request line 16 MiB (server option). Not encrypted (SECURITY.md).

**Greeting** (server to client, on connect):
`{"server":"query.engine","protocol":1,"version":"0.1.0","auth":"required","nonce":"<64 hex>"}`
(`"auth":"none"` and no nonce when the server runs without authentication).

**Authentication** (when required; must be the first request):
`{"auth":"<proof>"}` with `proof = hex(sha256(nonce + ":" + hex(sha256(token))))`.
Response `{"ok":"AUTH"}`; on failure `{"error":{"code":"AUTH",...}}` after a short delay and
the server closes the connection.

**Requests**
| Request | Response |
| --- | --- |
| `{"sql":"SELECT ...","params":[1,"x",null,2.5,true]}` | result object (below) |
| `{"script":"stmt; stmt; ..."}` | `{"results":[result, ...]}`; on failure an error object with `"completed":n` (earlier statements stay applied unless in an open transaction) |
| `{"op":"ping"}` | `{"ok":"PONG"}` |
| `{"op":"close"}` | `{"ok":"CLOSE"}` then the server closes |

Any request may carry `"id"`, which is echoed in the response.

**Results**
* rows: `{"columns":[{"name":"id","type":"INTEGER"}],"rows":[[1,"ann"]],"row_count":1,"stats":{"elapsed_ms":0.2,"peak_memory_bytes":0,"spilled_bytes":0}}`
* DML: `{"affected":3}`; other statements: `{"ok":"BEGIN"}`
* error: `{"error":{"code":"CONSTRAINT","message":"...","line":1,"column":8}}` (`line` and
  `column` only for `PARSE`).

Value mapping: SQL NULL, boolean, integer, real and text map to JSON null, boolean, number
without fraction, number with fraction and string. Reals always carry a decimal point so the
type survives. NaN and infinities have no JSON form and are sent as null. Integers use the
full signed 64-bit range; decoders that parse JSON numbers as doubles lose precision above 2^53.
Parameters are bound by the server, never spliced into the SQL text.

**Session semantics.** One TCP connection is one `Connection`: transactions, `SET` values and
temporary state live as long as the socket. Closing the socket rolls back an open transaction.
The server limits (defaults): 64 connections, 1,000,000 result rows per statement (larger
results fail with `RESOURCE`), `memory_limit` capped at 1 GiB per connection, 600 s idle
timeout, 60 s idle timeout while a transaction is open. Requests that are not valid JSON,
or lack `sql`/`script`/`op`, get a `PROTOCOL` error and the session continues; a request line
over the limit gets a `PROTOCOL` error and the session ends.

### Rust client (`query_engine::client`)
```rust
let mut c = Client::connect("127.0.0.1:7878", Some("token"))?;
c.execute("INSERT INTO t (name) VALUES (?)", &[Value::text("ann")])?;   // -> Response::Affected(1)
let rows = c.query("SELECT id, name FROM t", &[])?;
let results = c.script("BEGIN; ...; COMMIT")?;
c.ping()?; c.close();
```
Errors come back as the same `Error` variants as the embedded API (`Error::Parse` keeps its line
and column).

### Python client (`clients/python/qeclient.py`, standard library only)
```python
import qeclient
with qeclient.connect("127.0.0.1", 7878, token="...") as db:
    db.execute("INSERT INTO t (name) VALUES (?)", ["ann"])
    rows = db.query("SELECT id, name FROM t")        # list of lists
    res = db.execute("SELECT id AS ident FROM t")     # Result: columns, types, rows, stats, dicts()
    db.begin(); ...; db.commit()                      # or rollback()
```
Failures raise `qeclient.Error` with `.code`, `.message`, `.line`, `.column`, `.completed`.

## 4. Command line

`qe DATABASE [-c SQL]... [-f FILE]... [--format table|csv|tsv|json] [--json] [--set NAME=VALUE]
[--keep-going] [--timer] [--no-sync] [--check]`. With neither `-c` nor `-f` it reads a script from
standard input, or starts an interactive prompt on a terminal (`.help .tables .indexes
.schema NAME .settings .timer .quit`). Exit status: 0 success, 1 a statement failed (or
`--check` found problems), 2 usage error. In CSV and TSV output NULL is an empty field; in
the table format it is `NULL`; in JSON it is `null`. `--json` prints one JSON object per
statement (result, `{"affected":n}`, `{"ok":"..."}` or `{"error":...}`).

`qe-server DATABASE [--listen ADDR] [--token-file PATH | QE_TOKEN] [--no-auth]
[--max-connections N] [--max-memory SIZE] [--max-result-rows N] [--idle-timeout S]
[--txn-idle-timeout S] [--temp-dir DIR] [--no-sync]`. It prints `listening on ADDR` on
standard output when ready. SIGINT and SIGTERM stop it cleanly.
