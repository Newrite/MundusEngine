---
name: rust-stable
license: Apache-2.0
description: "Write and review Rust code with sound ownership, borrowing, lifetimes, traits, error handling, and standard-library use. Use for Rust implementation, compiler errors, or toolchain-sensitive APIs; read only references relevant to the task."
---

# Rust Stable Language Semantics

> Modified for this project bundle from [full-stack-skills/rust-skills](https://github.com/full-stack-skills/rust-skills/tree/b8a6af74af28ee86b8cbbbc3075cde0b31a5155e) (Apache-2.0): Narrowed description and removed mandatory routes to absent skills. Replaced blanket validation gates with project-supported scope and feature/target policy. Removed architectural, collection, and unsafe-use blanket preferences while retaining safety obligations. Corrected toolchain/MSRV file locations and replaced stale release pin with official verification.

Use this skill for language semantics and ordinary Rust implementation. Start from the project's actual toolchain, edition, targets, and Minimum Supported Rust Version (MSRV).

## Establish the Context

1. Inspect `rust-toolchain.toml` or `rust-toolchain` for the toolchain selection, and `Cargo.toml` for `edition`, `rust-version`, features, and workspace configuration.
2. Use `rustc --version --verbose` and `cargo --version` when the installed toolchain matters.
3. Distinguish the installed toolchain, project MSRV, and current upstream stable release.
4. Check official API documentation or release notes for version-sensitive APIs. A dated skill snapshot is not a toolchain probe.

## Workflow

1. Identify the narrow ownership, type, API, or compiler problem.
2. Read only the relevant local reference and actual project code.
3. Choose a clear implementation with explicit ownership and error propagation.
4. Validate the affected behavior using the project's supported feature and target matrix.
5. If the declared MSRV cannot support the chosen API, select a supported API or explicitly update the toolchain requirement as appropriate to the task. This is a compiler compatibility decision, not a policy for retaining old application schemas.

## Design Guidance

- Borrow for observation; move, copy, or clone when that best expresses ownership and lifetime requirements. Measure cloning costs where they matter.
- Use types to express meaningful invariants without requiring a wrapper type for every field.
- Preserve useful error causes and add context at suitable boundaries.
- Select standard or third-party collections, allocators, and libraries according to semantics, workload, maintenance, and measurements. Standard-library use is not mandatory.
- Use loops or iterators according to clarity and generated behavior.
- For unsafe code, document and uphold the safety invariants; use `rust-unsafe-ffi` when available.
- Library forks, replacement implementations, data-layout changes, and architectural refactoring remain valid options when justified by the task.
- Verify API stabilization claims against official documentation.

## Validation

Use the repository's existing checks and scope them to the changed behavior. Typical commands are:

```bash
cargo fmt --all --check
cargo check
cargo test
cargo clippy
```

Add packages, targets, and feature combinations supported by the project. Use `--all-features` only when the features are compatible and the combination is meaningful. Enforce `-D warnings` only if it is the project's policy; report unrelated pre-existing failures without requiring unrelated cleanup. Use Miri for relevant supported unsafe code and the declared minimum toolchain when validating MSRV.

## On-Demand References

- [Toolchain and API Verification](references/release-current.md)
- [Ownership and Lifetimes](references/ownership-lifetimes.md)
- [Traits and Generics](references/traits-generics.md)
- [Patterns and Idioms](references/patterns.md)
- [Style Guide](references/style-guide.md)
- [Standard Library Index](references/std-index.md)
- [Quick Start Workflows](examples/quickstart-workflows.md)
- [Ownership Examples](examples/ownership-patterns.md)
- [Collection Examples](examples/collections-patterns.md)
- [Trait Examples](examples/trait-design-patterns.md)
- [Error Examples](examples/error-handling-patterns.md)
- `examples/golden-basic/`: small upstream Cargo example.

Code snippets in references may be independent API illustrations; check their imports, surrounding types, features, target, and toolchain before reuse.

## Related Skills

Use `rust-performance` for measurement and optimization, `rust-concurrency` for task ownership and synchronization, and `rust-unsafe-ffi` for memory and ABI invariants, **if installed**. For other domains, use an available relevant skill or the official documentation. No additional skill is a required dependency.

## Official Sources

- [Rust Release Notes](https://doc.rust-lang.org/stable/releases.html)
- [The Rust Programming Language](https://doc.rust-lang.org/book/)
- [Standard Library](https://doc.rust-lang.org/std/)
- [Rust Reference](https://doc.rust-lang.org/reference/)
- [Rust by Example](https://doc.rust-lang.org/rust-by-example/)
- [Edition Guide](https://doc.rust-lang.org/edition-guide/)
- [Cargo Book](https://doc.rust-lang.org/cargo/)
