# lena-adapter-rust

Rust language adapter for [Leña](https://github.com/yeajustmars/lena). Uses `rust-analyzer` (`ra_ap_*`) crates to extract Rust modules, symbols, containers, docstrings, and call sites, streaming UIR ND-EDN facts to `stdout` and progress/diagnostics to `stderr`.

## Installation

```bash
cargo install lena-adapter-rust
```

> _TIP_: See `--locked` install below.

### Note on possible issues

Work has been done to try to _pin_ specific versions for the dependencies that `lena-adapter-rust`
uses. However, it's possible a standard cargo-install fails with dependency issues. In this case,
simply lock the build to guarantee it installs with the proper dependencies.

```bash
cargo install --locked lena-adapter-rust
```

## Basic Usage

Usually invoked automatically by `lena`:

```bash
lena index -a rust .
```

Can also be run standalone to inspect emitted ND-EDN facts:

```bash
lena-adapter-rust /path/to/rust/project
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
