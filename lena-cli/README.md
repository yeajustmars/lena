# lena (`lena-cli`)

Command-line interface for [Leña](https://github.com/yeajustmars/lena). Orchestrates language adapters, indexes codebases into MesoDB, and exposes graph queries, call-graph skeletons, LLM prompt exports, directory snapshots, and static documentation generation.

## Installation

```bash
# Default slim build (embedded MesoDB only)
cargo install lena

# With opt-in remote mesodb-server support (REST + Arrow Flight)
cargo install lena --features remote
```

## Basic Usage

```bash
# Index with all installed adapters (or specific ones via -a rust -a python)
lena index -A .
lena index -a rust --dry-run .

# Discover symbols
lena list --limit 50
lena list --filter "^rust:.*::test_"

# Trace call graphs
lena callers "rust:crate::db::LenaDb::open"
lena callees "rust:crate::main::main" --direct
lena skeleton "rust:crate::main::main" --depth 3 --format mermaid

# Export LLM context or directory snapshots
lena prompt "rust:crate::exporter::export_prompt" --format md --depth 2
lena snapshot src/ --format xml --out snapshot.xml

# Generate static docs
lena doc --format book --out docs/

# Query via Datalog (add --explain to inspect the query plan)
lena query '[:find ?fqsn :where [?e :symbol/fqsn ?fqsn]]'
```

When built with `--features remote`, pass `--db-url`, `--flight-url`, and optionally `--api-key` (or set `MESODB_API_KEY`) to target a remote `mesodb-server`.

## Documentation

* Full CLI reference: `lena --help`
* Project repository: <https://github.com/yeajustmars/lena>

## License

Licensed under either of:

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or http://www.apache.org/licenses/LICENSE-2.0)
- MIT license ([LICENSE-MIT](LICENSE-MIT) or http://opensource.org/licenses/MIT)

at your option.

This license does not grant permission to use the `Leña` name or logo to brand third-party forks or hosted services.

## Contribution

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in the work by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.