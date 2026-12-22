# lena-bench

Benchmark suite for [Leña](https://github.com/yeajustmars/lena). Uses [Criterion](https://github.com/bheisler/criterion.rs) to measure performance across `lena-core` ingestion, graph traversal, and query pipelines.

## Basic Usage

Run the benchmark suite from the workspace root:

```bash
cargo bench -p lena-bench
```

To run a specific benchmark filter:

```bash
cargo bench -p lena-bench -- <filter>
```

## Documentation

* Project repository: <https://github.com/yeajustmars/lena>

## License

Licensed under either of:

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or http://www.apache.org/licenses/LICENSE-2.0)
- MIT license ([LICENSE-MIT](LICENSE-MIT) or http://opensource.org/licenses/MIT)

at your option.

This license does not grant permission to use the `Leña` name or logo to brand third-party forks or hosted services.

## Contribution

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in the work by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.