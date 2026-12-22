# lena-adapter-go

Go language adapter for [Leña](https://github.com/yeajustmars/lena). Uses Go's standard `go/parser` and `go/ast` packages to extract packages, functions, methods, types, and call sites, streaming UIR ND-EDN facts to `stdout` and progress/diagnostics to `stderr`.

## Installation

Requires a Go toolchain. Install via `lena`:

```bash
lena adapter install go
```

Or build directly from this directory:

```bash
go install .
```

## Basic Usage

Usually invoked automatically by `lena`:

```bash
lena index -a go .
```

Can also be run standalone to inspect emitted ND-EDN facts:

```bash
lena-adapter-go /path/to/go/project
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