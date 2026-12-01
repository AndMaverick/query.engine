# ADR 0002: Own pager and B+tree instead of embedding an existing engine

Status: accepted.

## Context
The product is a database; the storage format, recovery behaviour and statistics feed the
optimizer and are part of what has to be understood, tested and reviewed.

## Decision
Implement the pager, WAL, buffer pool, B+tree, catalog and table/index layer in this repository
with a 4 KiB checksummed page format (`QENGDB01`, format version 1).

## Alternatives considered
Embedding an existing key-value or SQL engine would shorten the build and reduce defect risk in
the storage layer, at the price of the engine's design constraints on spilling, statistics,
and snapshot semantics, and of an external dependency that owns the on-disk format.

## Consequences
* Full control over checksums, recovery rules and snapshot behaviour, and every one of them is
  exercised by tests in this repository (storage_btree, crash, concurrency).
* The storage layer has had far less real world exposure than mature engines. The
  tests listed in docs/TESTING.md are the evidence; there is no production history.
* Known gaps are documented in docs/LIMITATIONS.md (no B+tree rebalancing on delete, no file
  format migration path yet, no online backup command).
