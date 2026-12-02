# Troubleshooting

| Symptom | Cause | Action |
| --- | --- | --- |
| `TXN: database '...' is locked by another process` on start | another process (or a leftover server) has the file open | stop it; the lock is released when the process exits, even after a crash |
| `TXN: another writer committed since this transaction began; roll back and retry` | snapshot isolation: your transaction read an older snapshot than the current one | `ROLLBACK`, then repeat the whole transaction; keep read-modify-write transactions short |
| a write statement hangs | another connection holds an open write transaction (single writer) | commit or roll it back; find idle sessions; set `SET statement_timeout = 5000` so writers fail instead of waiting; the server rolls back idle transactions after `--txn-idle-timeout` |
| `TXN: timed out waiting for the writer lock held by another transaction` | `statement_timeout` expired while waiting for the writer | as above |
| `RESOURCE: ... needs more than the N byte query memory limit` | a window partition, an `IN (subquery)` result, a merge join group of equal keys, or a hash join key with extreme skew does not fit | raise `SET memory_limit = '1gb'`, filter earlier, or rewrite (join instead of `IN`) |
| `RESOURCE: statement timeout exceeded` | `statement_timeout` reached | increase it, add indexes, run `ANALYZE`, check `EXPLAIN ANALYZE` |
| `RESOURCE: result exceeds the server limit of N rows` | `--max-result-rows` | add `LIMIT`, aggregate, or raise the server option |
| `RESOURCE: transaction modifies more than 65536 pages` | one transaction dirtied about 256 MiB | commit in batches |
| `RESOURCE: too many connections` | `--max-connections` reached | close idle clients, raise the limit |
| `RESOURCE: idle transaction timed out and was rolled back` | the server closed a session that kept a transaction open | keep transactions short; reconnect and retry |
| `AUTH: authentication required or proof invalid` | wrong or missing token, or the client does not speak protocol 1 | check the token file contents (first line, trailing newline is stripped), use the bundled clients |
| `qe-server: no token configured` | secure default | pass `--token-file`, set `QE_TOKEN`, or `--no-auth` on loopback for development |
| `CORRUPTION: checksum mismatch` | disk or memory fault, or a file edited outside the engine | restore the last backup; do not delete the `-wal` file; run `qe file --check` on the copy |
| `CORRUPTION` naming a WAL frame | a damaged frame followed by frames of a later commit (damage inside the final, unacknowledged batch is treated as a torn tail and dropped) | restore from backup; the engine refuses to guess which commits to drop |
| `UNSUPPORTED: correlated subqueries are only supported as top level conjuncts of WHERE` | see LIMITATIONS.md | rewrite as a join or move the predicate into `WHERE` as `EXISTS` / `IN` |
| `PARSE: ... nesting` or `chain` | input exceeds parser caps | split the statement |
| `TYPE: cannot compare TEXT with INTEGER` | strict typing | `CAST` explicitly |
| `RUNTIME: integer overflow` | 64-bit arithmetic overflowed | `CAST(x AS REAL)` or reduce the range |
| queries slow after a large load | no statistics | `ANALYZE` |
| the `-wal` file keeps growing | a long running reader prevents checkpoints | end the reader's transaction or connection, then `PRAGMA checkpoint` |
| disk fills in the temp directory | big spilling queries | point `--temp-dir` at a larger volume; lower concurrency; spill files are removed when the query ends and stale ones at the next open |
| Python client `Error: PROTOCOL: connection closed by the server` | idle or transaction timeout, server shutdown, oversize request | reconnect; check the server's stderr |
| a large integer arrives rounded in another language | JSON numbers decoded as doubles | decode with 64-bit integer support, or send the value as text and `CAST` |
