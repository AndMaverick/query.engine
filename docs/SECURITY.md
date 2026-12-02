# Security model

Scope: the embedded library, the `qe` and `qe-server` executables and the clients in this
repository. This document records what is implemented and verified and what is not. It is not
a certification and no external party has reviewed the code.

## Assets and trust boundaries
* **Data file integrity.** Pages carry CRC32 checksums; the WAL frames are checksummed and
  salted. A damaged page or frame is reported as `CORRUPTION`, never returned as data
  (tests/crash.rs flips bytes in data pages, damages WAL frames and appends garbage).
* **SQL input is untrusted** (network clients, files). The lexer and parser are bounded (depth
  128, chain 1000) and fuzzed (tests/fuzz.rs: 12000 mutated statements, 8000 random inputs and
  pathological shapes, none panic). A stack overflow found by this fuzzing was fixed
  (CHANGELOG.md).
* **Parameters** are bound as values and are never parsed as SQL (tests: prepared statements
  and injection safety in tests/e2e.rs, over the network in tests/network.rs and the Python
  tests).
* **Network clients are authenticated, not authorised.** See below.

## Authentication
* Challenge response with a pre-shared token (ADR 0007). The server keeps SHA-256(token),
  sends a fresh 256-bit nonce from `/dev/urandom` on every connection, and accepts
  SHA-256(nonce ":" SHA-256(token)) compared in constant time (`subtle`).
* The token never travels on the network. A proof captured from one connection is useless on
  another (tests/network.rs replays one).
* Tokens must be at least 16 characters (enforced when the server starts). Use a random
  token (for example `openssl rand -hex 32`) in a file readable only by the service account
  (`--token-file`), or the `QE_TOKEN` environment variable.
* A failed attempt is delayed 250 ms and the connection is closed. There is no account
  lockout or rate limit per source address: put the server behind a firewall or proxy that
  provides one if it is reachable by untrusted networks.
* The server refuses to start without a token unless `--no-auth` is given, and `--no-auth`
  is refused on non-loopback addresses (tests/network.rs).
* A captured nonce and proof allow an offline guess of the token (the hash is fast), which is why the token must be long and random.
* Pass-the-hash: SHA-256(token) is sufficient to authenticate, so protect the process memory
  and any client that stores the hash. The token file is read once at start.

## Confidentiality in transit
**None.** Traffic is plain text JSON. Run the server on `127.0.0.1` and reach it through an SSH
tunnel or VPN, or terminate TLS in front of it (for example stunnel, a service mesh sidecar or
an nginx `stream` proxy). An attacker who can observe the connection can read all data, and
after authentication can inject statements.

## Authorisation
One role. Any authenticated client may execute any statement, including DDL and
`DROP TABLE`. Isolation between tenants must be done with separate databases and servers.
A client may change its own settings, but the server caps `memory_limit` (default 1 GiB).

## Denial of service controls (implemented and tested)
| Control | Default | Test |
| --- | --- | --- |
| concurrent connections | 64 | tests/network.rs connection_limit |
| request line size | 16 MiB (a line over the limit ends the session without being buffered) | malformed_and_oversized_requests |
| result rows per statement | 1,000,000 | same |
| memory per query | `memory_limit` capped at 1 GiB; the cap applies to every `SET` as it executes, including several statements in one request | tests/network.rs connection_limit_and_memory_ceiling and memory_ceiling_holds_inside_one_script_request, tests/spill.rs |
| statement timeout | off unless the client sets it | tests/concurrency.rs, tests/spill.rs |
| unauthenticated connection | 10 s to authenticate (trickled bytes do not extend it), request line at most 4096 bytes before authentication | tests/network.rs unauthenticated_connections |
| idle connection | 600 s | server code path, not separately tested |
| idle open transaction | 60 s then rolled back | idle_transaction_is_rolled_back |
| SQL nesting and chain length | 128 and 1000 | tests/fuzz.rs |
Not controlled: the size in bytes of a result (only the row count is capped, so wide rows can use far more memory than the row cap suggests), CPU time of a statement without a timeout, disk used by data (no quota), spill
file volume (bounded only by `temp_dir` free space), slow readers holding connections open
inside the idle timeout.

## Files and process
* Database files are created with the process umask. Run the service under a dedicated
  account and set restrictive permissions on the data directory.
* Spill files are created in `temp_dir`, one directory per query, and removed when the query
  ends; stale ones from a crashed process are removed at the next open. Spilled data is not
  encrypted. Point `--temp-dir` at a protected location.
* The page file is not encrypted at rest. Use disk or file system encryption.
* The server writes no log and never prints SQL text or parameters.
* The only `unsafe` code is the declaration and call of the C library `signal` function in
  `src/bin/qe-server.rs`, used to stop on SIGINT and SIGTERM.

## Verification performed
* Authentication unit and integration tests (tests/network.rs): wrong token, missing token,
  unauthenticated request, replayed proof, per-connection nonces, no-auth rules, token
  length rule.
* Protocol abuse tests: invalid JSON, wrong shapes, oversized lines, oversized results.
* Fuzzing of the SQL parser and executor (tests/fuzz.rs).
* Corruption and crash tests (tests/crash.rs).
* Dependency inventory with licences (NOTICE.md, sbom.cdx.json).

## Not performed
* No third-party penetration test or code review.
* No dependency vulnerability scan: `cargo audit` needs the RustSec advisory database from
  github.com, which returned HTTP 403 through the sandbox proxy, so no scan was done. Run
  `cargo audit` against `Cargo.lock` where the database is reachable (the CI `audit` job does).
* No static analysis beyond the compiler and `cargo clippy` (clean, see TESTING.md).
* No long running fuzzing campaign (the fuzz tests are seeded and bounded).
* No side channel analysis beyond constant time comparison of the authentication proof.

## Reporting
Report suspected vulnerabilities privately to the maintainers at AndMaverick LLC; do not open
public issues for them.
