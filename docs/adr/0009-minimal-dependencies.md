# ADR 0009: Four runtime dependencies

Status: accepted. Inventory: NOTICE.md and sbom.cdx.json.

## Decision
Runtime dependencies are `crc32fast` (page checksums), `serde_json` (CLI JSON output and the
wire protocol), `sha2` and `subtle` (authentication). `proptest` is a development dependency.
Everything else (lexer, parser, storage, executor, TCP server) is in this repository. All
dependencies are permissively licensed (MIT or Apache-2.0 or both).

## Consequences
* Small supply chain surface to audit and a short bill of materials.
* More first-party code to maintain: for example the parser and the server loop are written
  here instead of using a parser generator or an async framework.
* No dependency advisory scanner was available in the build environment, so no automated
  advisory audit has been run (docs/SECURITY.md).
