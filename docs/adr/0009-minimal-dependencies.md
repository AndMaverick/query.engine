# ADR 0009: Four runtime dependencies

Status: accepted. Inventory: NOTICE.md and sbom.cdx.json.

## Decision
Runtime dependencies are `crc32fast` (page checksums), `serde_json` (CLI JSON output and the
wire protocol), `sha2` and `subtle` (authentication). `proptest` is a development dependency.
Everything else (lexer, parser, storage, executor, TCP server) is in this repository. The
resolved graph is 23 crates for the shipped binaries (the four plus their transitive and
proc-macro build crates) and 62 including test-only crates. All are under permissive licences
(MIT, Apache-2.0, BSD-3-Clause, Unlicense, Unicode-3.0 combinations); one development-only crate
(`r-efi`) lists LGPL among alternatives and is not used on Linux.

## Consequences
* Small supply chain surface to audit and a short bill of materials.
* More first-party code to maintain: for example the parser and the server loop are written
  here instead of using a parser generator or an async framework.
* No dependency advisory scanner was available in the build environment, so no automated
  advisory audit has been run (docs/SECURITY.md).
