# ADR 0006: Line delimited JSON protocol on std threads, no async runtime

Status: accepted. Implemented in `src/server.rs`, `src/wire.rs`, `src/client.rs`.

## Decision
One JSON object per line over TCP, one operating system thread per connection with blocking
I/O, standard library only (serde_json for the encoding).

## Alternatives considered
A binary protocol is faster and more compact. An async runtime scales to many thousands of idle
connections. Both add dependencies and code that must be tested, and the engine's own
concurrency limit (one writer) and the 64 connection default make them poor value for the
current scope.

## Consequences
* Any language can speak the protocol in an afternoon; the Python client is about 150 lines
  of standard library code.
* JSON costs CPU and bandwidth for large results (measured in docs/BENCHMARKS.md), integers
  beyond 2^53 are exact only in clients whose JSON decoder keeps 64-bit integers, and
  non-finite reals are sent as null.
* Results are materialised per request and capped (`--max-result-rows`); there is no streaming
  cursor protocol.
* Threads cost memory per connection, hence the connection limit.
