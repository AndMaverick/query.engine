# ADR 0008: SQLite as the correctness oracle for differential testing

Status: accepted. Implemented in `tests/diff/diff.py`, wrapped by `tests/differential.rs`.

## Decision
A seeded generator produces random schemas, data, queries (joins of every type, aggregates,
windows, set operations, CTEs, subqueries) and DML. Each statement runs on SQLite (Python's
`sqlite3`) and on `qe` under several configurations (hash, merge, nested loop and naive plans,
spilling memory limits, tiny batches). Results are compared with SQLite semantics for NULL
ordering and numeric equality. Disagreements are saved as reproducing SQL scripts.

## Consequences
* It found seven real defects (docs/TESTING.md, CHANGELOG.md).
* The oracle is only as good as the intersection of what both engines support. qe answers
  UNSUPPORTED to correlated subqueries outside top-level WHERE conjuncts, so those are not
  compared (the harness counts them).
* SQLite is an oracle, not a specification: where this engine deliberately differs (for
  example strict typing of inserted values) the generator avoids the construct.
