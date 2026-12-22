# lena-protocol

Protocol and schema crate for [Leña](https://github.com/yeajustmars/lena). Defines the Universal Intermediate Representation (UIR) attribute vocabulary, a `FactValidator` for checking emitted facts, and a lightweight `TransactionBuilder` for formatting ND-EDN transaction lines without depending on a database runtime.

## Components

* `schema`: Canonical UIR attribute, entity-type, symbol-kind, and language constants.
* `validate`: Strict and permissive validation for symbols, modules, and call sites.
* `emitter`: `TransactionBuilder` for constructing ND-EDN output from language adapters.

## Documentation

* API reference: <https://docs.rs/lena-protocol>
* Project repository: <https://github.com/yeajustmars/lena>

## License

Licensed under either of:

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or http://www.apache.org/licenses/LICENSE-2.0)
- MIT license ([LICENSE-MIT](LICENSE-MIT) or http://opensource.org/licenses/MIT)

at your option.

This license does not grant permission to use the `Leña` name or logo to brand third-party forks or hosted services.

## Contribution

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in the work by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.