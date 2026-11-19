# Rust Style Guide

> Modified for this project bundle from [full-stack-skills/rust-skills](https://github.com/full-stack-skills/rust-skills/tree/b8a6af74af28ee86b8cbbbc3075cde0b31a5155e) (Apache-2.0): Removed unconditional all-features and warnings-as-errors gate. Scoped lint policy to the project. Corrected mislabelled link and optional routing.

## Naming Conventions

- Types and traits: `UpperCamelCase` (e.g., `MyType`, `MyTrait`)
- Functions, methods, modules, and variables: `snake_case` (e.g., `my_function`, `my_module_name`)
- Constants and statics: `SCREAMING_SNAKE_CASE` (e.g., `MY_CONSTANT`, `STATIC_VAR`)
  - Constructors typically use the keyword `new`.
  - Conversion methods follow patterns like `from_*`, `into_*`, `as_*`, or `to_*`.

## Modules and API Surface

- Organize modules by domain capability rather than splitting them into individual struct/trait/impl files.
- Default visibility is private; public APIs are limited to stable, intentionally maintained interfaces.
- Re-export major public types from the crate root to avoid deep internal paths in user dependencies.
- Write documentation for public errors, panics, unsafe code, and platform-specific limitations using rustdoc chapters.
- Prefer writing examples as executable doctests instead of inline comments or standalone test files.

## Formatting and Linting

```bash
cargo fmt --all --check
cargo clippy
```

Select the package, target, and feature combinations supported by the project. Use `-D warnings` only when it is project policy. Explain narrowly scoped lint exceptions when relevant; avoid unrelated cleanup.

For advanced lints or edition migration, consult the relevant installed skill or the official [Clippy documentation](https://doc.rust-lang.org/clippy/) and [Edition Guide](https://doc.rust-lang.org/edition-guide/).

Official source: https://doc.rust-lang.org/style-guide/
