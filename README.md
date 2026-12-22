# Leña

Leña is a code-to-graph toolset for indexing multi-language codebases into a [MesoDB](https://github.com/yeajustmars/mesodb) Datalog graph database. It extracts symbols, modules, and call relationships so you can inspect call graphs, generate static documentation, and export bounded context for LLMs.

## Workspace Packages

| Package | Description |
| :--- | :--- |
| [`lena`](lena-cli/) | CLI binary (`lena-cli`) for indexing, querying, and exporting |
| [`lena-core`](lena-core/) | Core library: MesoDB backend, ingestion, traversal, prompt export, and docgen |
| [`lena-protocol`](lena-protocol/) | Universal Intermediate Representation (UIR) schema, validator, and ND-EDN emitter |
| [`lena-adapter-rust`](lena-adapter-rust/) | Rust AST/HIR adapter |
| [`lena-adapter-clojure`](lena-adapter-clojure/) | Clojure adapter (`clj-kondo`) |
| [`lena-adapter-go`](lena-adapter-go/) | Go adapter (`go/parser` & `go/ast`) |
| [`lena-adapter-treesitter`](lena-adapter-treesitter/) | Tree-sitter adapter (Python, JS, TS, Java, PHP, Ruby, Bash) |

## Installation

```bash
cargo install lena
cargo install lena-adapter-rust
cargo install lena-adapter-clojure
cargo install lena-adapter-treesitter
```

To install the Go adapter:

```bash
lena adapter install go
```

By default, `lena` runs against a local embedded MesoDB database (`.lena/db`). To enable connecting to a remote `mesodb-server` over REST and Arrow Flight, build with the `remote` feature:

```bash
cargo install lena --features remote
```

## Basic Usage

```bash
# Index a project using all installed adapters
lena index -A .

# List indexed internal symbols matching a regex
lena list --filter "^rust:.*::main"

# Inspect transitive callers or callees (use --direct for 1-hop)
lena callers "rust:crate::db::LenaDb::open"
lena callees "rust:crate::main::main"

# Print a call-graph skeleton (indented, mermaid, or dot)
lena skeleton "rust:crate::main::main" --depth 3 --format indented

# Export LLM context for a symbol (xml, md, or template)
lena prompt "rust:crate::exporter::export_prompt" --format xml --depth 2

# Generate static HTML documentation (book, single-page, or mdbook)
lena doc --format book --out docs/

# Bundle a directory into a single Markdown or XML snapshot
lena snapshot lena-core/src --format xml --out snapshot.xml

# Run a Datalog query directly
lena query '[:find ?fqsn :where [?e :symbol/fqsn ?fqsn]]'
```

## Documentation

* Repository & guides: <https://github.com/yeajustmars/lena>
* Crate API docs: <https://docs.rs/lena-core> and <https://docs.rs/lena-protocol>
* CLI help: `lena --help` and `lena <subcommand> --help`

## License

Licensed under either of:

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or http://www.apache.org/licenses/LICENSE-2.0)
- MIT license ([LICENSE-MIT](LICENSE-MIT) or http://opensource.org/licenses/MIT)

at your option.

This license does not grant permission to use the `Leña` name or logo to brand third-party forks or hosted services.

## Contribution

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in the work by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.