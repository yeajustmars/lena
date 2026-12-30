# lena-adapter-treesitter

Tree-sitter language adapter for [Leña](https://github.com/yeajustmars/lena). Extracts symbols, containers, and call sites using Tree-sitter `.scm` queries and streams UIR ND-EDN facts to `stdout`.

## Supported Languages

* `python`
* `javascript` (`js`)
* `typescript` (`ts`)
* `java`
* `php`
* `ruby` (`rb`)
* `bash` (`sh`)

## How calls are matched

* **TypeScript and JavaScript** follow relative imports and re-exports to the file that defines a function. A call on an object (`cart.add()`) only matches methods and functions in objects. Where an import names a package or an alias such as `@/api`, and in files without any `import` or `export`, calls are matched by name.
* **Other languages** match calls by name: the only definition with that name, or else the one in the same file.

## Installation

```bash
cargo install lena-adapter-treesitter
```

## Basic Usage

Usually invoked automatically by `lena`:

```bash
lena index -a python -a typescript .
```

Can also be run standalone (optionally with a custom `.scm` query via `--query`):

```bash
lena-adapter-treesitter --lang python /path/to/project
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