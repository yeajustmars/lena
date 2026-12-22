# lena-core

Core library for [Leña](https://github.com/yeajustmars/lena). Provides the MesoDB database wrapper (`LenaDb`), streaming ND-EDN ingestion with cross-chunk FQSN deduplication, batched call-graph skeleton traversal, LLM prompt exporting, static documentation generation, and hierarchical configuration loading.

## Features

* `default = []`: Embedded MesoDB backend only (no HTTP/gRPC network stack).
* `remote`: Enables `RemoteClient` and `LenaDb::connect_remote` for connecting to a remote `mesodb-server` via REST and Apache Arrow Flight.

## Basic Usage

```rust
use std::sync::Arc;
use lena_core::{
    db::{LenaDb, QueryOptions},
    skeleton::{SkeletonFormat, generate_skeleton},
};

# async fn run() -> anyhow::Result<()> {
let db = Arc::new(LenaDb::open(".lena/db")?);
let skeleton = generate_skeleton(
    &db,
    "rust:crate::main::main",
    3,
    SkeletonFormat::Indented,
    false,
    false,
).await?;
println!("{skeleton}");
db.shutdown().await?;
# Ok(())
# }
```

## Documentation

* API reference: <https://docs.rs/lena-core>
* Project repository: <https://github.com/yeajustmars/lena>

## License

Licensed under either of:

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or http://www.apache.org/licenses/LICENSE-2.0)
- MIT license ([LICENSE-MIT](LICENSE-MIT) or http://opensource.org/licenses/MIT)

at your option.

This license does not grant permission to use the `Leña` name or logo to brand third-party forks or hosted services.

## Contribution

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in the work by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.