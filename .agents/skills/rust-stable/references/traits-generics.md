# Traits and Generics

> Modified for this project bundle from [full-stack-skills/rust-skills](https://github.com/full-stack-skills/rust-skills/tree/b8a6af74af28ee86b8cbbbc3075cde0b31a5155e) (Apache-2.0): Completed malformed associated-type guidance. Removed unconditional all-features and semver compatibility gate. Separated optional published-API policy from owned schema lifecycle.

## Model Selection

- Compile-time polymorphism with performance priority: use generic `T: Trait`.
- Runtime heterogeneous collections or plugin boundaries: use `dyn Trait`.
- Use an associated type when each trait implementation selects one result type.
- Multiple result types are needed for the same implementation: use generic parameters.
- Composing multiple independent capabilities requires small traits + blanket impls.

## API Rules

- Place constraints as close to their usage points as possible, avoiding overly broad bounds.
- Keep public traits minimal; utility methods can provide default implementations.
- Consider impacts on SemVer and expressiveness before exposing `impl Trait`.
- Use newtypes to comply with the orphan rule and encapsulate external type semantics.
- trait objects require object safety; generic methods or those returning `Self` typically need a `where Self: Sized` clause or refactoring.
- Unstable language features must be explicitly targeted at nightly builds and cannot appear in stable examples.

## Common Validation

```bash
cargo check
cargo test --doc
```

Use the project's supported package/target/feature matrix. A SemVer compatibility checker is relevant only when the project intentionally promises compatibility for a published API; it does not require retaining obsolete application protocols or schemas.

Official sources:

- https://doc.rust-lang.org/book/ch10-02-traits.html
- https://doc.rust-lang.org/reference/items/traits.html
- https://rust-lang.github.io/api-guidelines/
