# Toolchain and API Verification

> Modified for this project bundle from [full-stack-skills/rust-skills](https://github.com/full-stack-skills/rust-skills/tree/b8a6af74af28ee86b8cbbbc3075cde0b31a5155e) (Apache-2.0): Replaced dated release assertions with project-based version verification; no prescribed Rust version.

This bundle does not prescribe a Rust release or MSRV.

1. Inspect the project's toolchain selection in `rust-toolchain.toml` or `rust-toolchain`.
2. Inspect `Cargo.toml` for `edition`, `rust-version`, workspace settings, and features.
3. When needed, run:

```bash
rustc --version --verbose
cargo --version
rustup show active-toolchain
```

4. Check official documentation for the API's stabilization version and target support.
5. Validate against the actual toolchain or declared MSRV when the change depends on it.

Latest online documentation may contain APIs absent from an older project toolchain. Conversely, an old skill snapshot is not evidence that a newer API is unavailable. Update a toolchain requirement deliberately when the task calls for it.

## Official Sources

- https://doc.rust-lang.org/stable/releases.html
- https://blog.rust-lang.org/releases/
- https://doc.rust-lang.org/edition-guide/
- https://doc.rust-lang.org/cargo/reference/rust-version.html
- https://rust-lang.github.io/rustup/overrides.html
